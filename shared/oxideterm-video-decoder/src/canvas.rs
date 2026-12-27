// Copyright (C) 2026 AnalyseDeCircuit
// SPDX-License-Identifier: GPL-3.0-only

//! Persistent opaque desktop represented by non-overlapping source views.
//! A scroll changes coordinates, not pixels. The only normal render target
//! is the host's leased BGRA slot; no intermediate desktop or CPU mirror.
use crate::{Error, Frame, platform};
use oxideterm_remote_desktop::{
    RemoteDesktopRect as Rect, RemoteDesktopSize as Size,
    graphics::{FrameStager, StagedFrame},
};
use std::{ffi::c_void, sync::Arc};

#[cfg(test)]
mod tests;

#[derive(Clone)]
pub struct Picture {
    rdp: bool,
    aux: Option<(Arc<platform::Image>, bool)>,
    image: Arc<platform::Image>,
    pub width: usize,
    pub height: usize,
}
impl Picture {
    pub(crate) fn new(image: platform::Image, width: usize, height: usize) -> Self {
        Self {
            image: Arc::new(image),
            width,
            height,
            rdp: false,
            aux: None,
        }
    }
    pub fn rdp(&self) -> Self {
        Self {
            rdp: true,
            ..self.clone()
        }
    }
    pub fn paired(&self, other: &Self, v2: bool) -> Option<Self> {
        if (self.width, self.height) != (other.width, other.height)
            || self.width % 16 != 0
            || self.height % 16 != 0
        {
            return None;
        }
        Some(Self {
            rdp: true,
            aux: Some((other.image.clone(), v2)),
            ..self.clone()
        })
    }
    pub fn read(&self) -> Result<Frame, Error> {
        self.image.read()
    }
    fn packed(&self, w: usize, h: usize, bgra: bool) -> Result<Vec<u8>, Error> {
        let main = self.read()?;
        if !self.rdp {
            return main.packed(w, h, bgra);
        }
        let aux = self
            .aux
            .as_ref()
            .map(|(other, v2)| other.read().map(|p| (p, *v2)))
            .transpose()?;
        main.rdp_pixels(aux, w, h, bgra)
    }
}
impl std::fmt::Debug for Picture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Picture")
            .field(&self.width)
            .field(&self.height)
            .finish()
    }
}
impl PartialEq for Picture {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.image, &other.image)
            && self.rdp == other.rdp
            && match (&self.aux, &other.aux) {
                (None, None) => true,
                (Some((x, a)), Some((y, b))) => a == b && Arc::ptr_eq(x, y),
                _ => false,
            }
    }
}
impl Eq for Picture {}

#[derive(Clone)]
enum Source {
    Video(Picture),
    Pixels(Arc<Vec<u8>>, u32),
    Fill([u8; 4]),
}

#[derive(Clone)]
struct Tile {
    rect: Rect,
    sx: u32,
    sy: u32,
    source: Source,
}
impl Tile {
    fn crop(&self, r: Rect) -> Self {
        Self {
            rect: r,
            sx: self.sx + (r.x - self.rect.x),
            sy: self.sy + (r.y - self.rect.y),
            source: self.source.clone(),
        }
    }
    fn layer(&self) -> Layer {
        let mut l = Layer {
            sample: std::ptr::null_mut(),
            pixels: std::ptr::null(),
            x: self.rect.x,
            y: self.rect.y,
            width: self.rect.width,
            height: self.rect.height,
            sx: self.sx,
            sy: self.sy,
            stride: 0,
            bgra: 0,
            aux: std::ptr::null_mut(),
            mode: 0,
        };
        match &self.source {
            Source::Video(p) => {
                l.sample = p.image.handle();
                if p.rdp {
                    l.mode = 1;
                }
                if let Some((aux, v2)) = &p.aux {
                    l.aux = aux.handle();
                    l.mode = if *v2 { 3 } else { 2 };
                }
            }
            Source::Fill(color) => l.bgra = u32::from_le_bytes(*color),
            Source::Pixels(bytes, stride) => {
                l.pixels = bytes.as_ptr();
                l.stride = *stride;
            }
        }
        l
    }
}

// The native API borrows all pointers until the command buffer completes.
#[repr(C)]
pub(crate) struct Layer {
    pub sample: *mut c_void,
    pub pixels: *const u8,
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    pub sx: u32,
    pub sy: u32,
    pub stride: u32,
    pub bgra: u32,
    pub aux: *mut c_void,
    pub mode: u32,
}
fn overlap(a: Rect, b: Rect) -> Option<Rect> {
    let (x, y) = (a.x.max(b.x), a.y.max(b.y));
    let (right, bottom) = (
        (a.x + a.width).min(b.x + b.width),
        (a.y + a.height).min(b.y + b.height),
    );
    (right > x && bottom > y).then(|| Rect::new(x, y, right - x, bottom - y))
}

#[derive(Clone)]
pub struct Canvas {
    size: Size,
    tiles: Vec<Tile>,
}
impl Canvas {
    pub fn black(size: Size) -> Option<Self> {
        if !Frame::valid(size.width as _, size.height as _) {
            return None;
        }
        Some(Self {
            size,
            tiles: vec![Tile {
                rect: Rect::new(0, 0, size.width, size.height),
                sx: 0,
                sy: 0,
                source: Source::Fill([0, 0, 0, 255]),
            }],
        })
    }
    pub fn background(size: Size, bytes: Vec<u8>) -> Option<Self> {
        if !Frame::valid(size.width as _, size.height as _)
            || bytes.len() != size.width as usize * size.height as usize * 4
        {
            return None;
        }
        Some(Self {
            size,
            tiles: vec![Tile {
                rect: Rect::new(0, 0, size.width, size.height),
                sx: 0,
                sy: 0,
                source: Source::Pixels(Arc::new(bytes), size.width * 4),
            }],
        })
    }
    pub fn new(size: Size, picture: Picture) -> Option<Self> {
        if !Frame::valid(size.width as _, size.height as _)
            || size.width as usize > picture.width
            || size.height as usize > picture.height
        {
            return None;
        }
        Some(Self {
            size,
            tiles: vec![Tile {
                rect: Rect::new(0, 0, size.width, size.height),
                sx: 0,
                sy: 0,
                source: Source::Video(picture),
            }],
        })
    }
    pub fn size(&self) -> Size {
        self.size
    }

    // Bound fragmentation and driver-pool pressure. A rejected edit leaves
    // the previous checkpoint intact for an ordered software transition.
    fn replace(&mut self, r: Rect, mut incoming: Vec<Tile>) -> bool {
        if !r.fits_in(self.size) || incoming.is_empty() {
            return false;
        }
        for t in &self.tiles {
            let a = t.rect;
            if let Some(b) = overlap(a, r) {
                let x = b.x + b.width;
                let y = b.y + b.height;
                for rest in [
                    Rect::new(a.x, a.y, a.width, b.y - a.y),
                    Rect::new(a.x, y, a.width, a.y + a.height - y),
                    Rect::new(a.x, b.y, b.x - a.x, b.height),
                    Rect::new(x, b.y, a.x + a.width - x, b.height),
                ] {
                    if rest.width != 0 && rest.height != 0 {
                        incoming.push(t.crop(rest));
                    }
                }
            } else {
                incoming.push(t.clone());
            }
            if incoming.len() > 96 {
                return false;
            }
        }
        let mut owners = Vec::new();
        let mut bytes = 0;
        for t in &incoming {
            let (key, cost) = match &t.source {
                Source::Video(p) => (
                    Arc::as_ptr(&p.image).cast::<()>(),
                    p.width * p.height * if p.aux.is_some() { 4 } else { 2 },
                ),
                Source::Pixels(p, _) => (Arc::as_ptr(p).cast::<()>(), p.len()),
                Source::Fill(_) => continue,
            };
            if !owners.contains(&key) {
                owners.push(key);
                bytes += cost;
                if owners.len() > 12 || bytes > 128 * 1024 * 1024 {
                    return false;
                }
            }
        }
        self.tiles = incoming;
        true
    }

    pub fn video(&mut self, r: Rect, x: u32, y: u32, p: Picture) -> bool {
        if x.saturating_add(r.width) > p.width as u32
            || y.saturating_add(r.height) > p.height as u32
        {
            return false;
        }
        self.replace(
            r,
            vec![Tile {
                rect: r,
                sx: x,
                sy: y,
                source: Source::Video(p),
            }],
        )
    }
    pub fn upload(&mut self, r: Rect, bytes: Arc<Vec<u8>>) -> bool {
        if !r.fits_in(self.size) || bytes.len() != r.width as usize * r.height as usize * 4 {
            return false;
        }
        self.replace(
            r,
            vec![Tile {
                rect: r,
                sx: 0,
                sy: 0,
                source: Source::Pixels(bytes, r.width * 4),
            }],
        )
    }
    pub fn fill(&mut self, r: Rect, color: [u8; 4]) -> bool {
        color[3] == 255
            && self.replace(
                r,
                vec![Tile {
                    rect: r,
                    sx: 0,
                    sy: 0,
                    source: Source::Fill(color),
                }],
            )
    }
    pub fn overlay(&mut self, r: Rect, from: &Canvas, x: u32, y: u32) -> bool {
        let src = Rect::new(x, y, r.width, r.height);
        if !src.fits_in(from.size) || !r.fits_in(self.size) {
            return false;
        }
        self.replace(r, from.selection(src, r))
    }

    pub fn copy(&mut self, r: Rect, x: u32, y: u32) -> bool {
        let src = Rect::new(x, y, r.width, r.height);
        if !src.fits_in(self.size) || !r.fits_in(self.size) {
            return false;
        }
        self.replace(r, self.selection(src, r))
    }

    fn selection(&self, src: Rect, r: Rect) -> Vec<Tile> {
        let (x, y) = (src.x, src.y);
        self.tiles
            .iter()
            .filter_map(|t| {
                let b = overlap(t.rect, src)?;
                let mut tile = t.crop(b);
                tile.rect.x = r.x + (b.x - x);
                tile.rect.y = r.y + (b.y - y);
                Some(tile)
            })
            .collect()
    }

    pub fn stage(
        &self,
        stager: &FrameStager,
        epoch: u64,
        trace: Option<u64>,
    ) -> Option<StagedFrame> {
        stager.try_stage_gpu(self.size, epoch, trace, |target| {
            let mut render = |layers: &[Layer]| {
                platform::render(target, self.size.width, self.size.height, layers)
            };
            if let [tile] = self.tiles.as_slice() {
                return render(&[tile.layer()]);
            }
            let layers = self.tiles.iter().map(Tile::layer).collect::<Vec<_>>();
            render(&layers)
        })
    }
    pub fn pixels(&self, bgra: bool) -> Result<Vec<u8>, Error> {
        if let [
            Tile {
                source: Source::Video(p),
                sx: 0,
                sy: 0,
                ..
            },
        ] = self.tiles.as_slice()
        {
            return p.packed(self.size.width as usize, self.size.height as usize, bgra);
        }
        let stride = self.size.width as usize * 4;
        let mut out = vec![0; stride * self.size.height as usize];
        let mut cached: Option<(&Picture, Vec<u8>)> = None;
        for t in &self.tiles {
            let r = t.rect;
            let source = match &t.source {
                Source::Video(p) => {
                    if cached.as_ref().is_none_or(|(old, _)| *old != p) {
                        cached = Some((p, p.packed(p.width, p.height, true)?));
                    }
                    Some((&cached.as_ref().unwrap().1, p.width * 4))
                }
                Source::Pixels(bytes, pitch) => Some((bytes.as_ref(), *pitch as usize)),
                Source::Fill(_) => None,
            };
            for row in 0..r.height as usize {
                let start = (r.y as usize + row) * stride + r.x as usize * 4;
                let dst = &mut out[start..start + r.width as usize * 4];
                if let Some((bytes, pitch)) = source {
                    let off = (t.sy as usize + row) * pitch + t.sx as usize * 4;
                    dst.copy_from_slice(&bytes[off..off + dst.len()]);
                } else if let Source::Fill(color) = &t.source {
                    for px in dst.chunks_exact_mut(4) {
                        px.copy_from_slice(color);
                    }
                }
            }
        }
        if !bgra {
            for px in out.chunks_exact_mut(4) {
                px.swap(0, 2);
            }
        }
        Ok(out)
    }
}
