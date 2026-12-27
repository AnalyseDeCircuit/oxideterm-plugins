// Copyright (C) 2026 AnalyseDeCircuit
// SPDX-License-Identifier: GPL-3.0-only

use crate::Error;
use openh264::formats::YUVSource;

pub struct Frame {
    pub width: usize,
    pub height: usize,
    pub y: Vec<u8>,
    pub u: Vec<u8>,
    pub v: Vec<u8>,
    pub full: bool,
    pub bt709: bool,
}

impl Frame {
    // Recovery for a retained desktop if presentation or the pool fails.
    // Reconstruct each block in registers rather than allocating 4:4:4 planes.
    pub(crate) fn rdp_pixels(
        &self,
        aux: Option<(Self, bool)>,
        w: usize,
        h: usize,
        bgra: bool,
    ) -> Result<Vec<u8>, Error> {
        if w > self.width || h > self.height {
            return Err(Error::Invalid);
        }
        let pitch = self.width;
        let mut dst = vec![0; w * h * 4];
        for y in (0..h).step_by(2) {
            for x in (0..w).step_by(2) {
                let i = y / 2 * pitch.div_ceil(2) + x / 2;
                let main = [self.u[i], self.v[i]];
                let mut colors = [main; 4];
                if let Some((a, v2)) = &aux {
                    if *v2 {
                        for j in 0..2 {
                            let k = (y + j) * pitch + x / 2;
                            colors[1 + 2 * j] = [a.y[k], a.y[k + pitch / 2]];
                        }
                        let line = if x % 4 == 0 { &a.u } else { &a.v };
                        let k = y / 2 * (pitch / 2) + x / 4;
                        colors[2] = [line[k], line[k + pitch / 4]];
                    } else {
                        let k = (y / 16 * 16 + y % 16 / 2) * pitch + x;
                        colors[1] = [a.u[i], a.v[i]];
                        colors[2] = [a.y[k], a.y[k + pitch * 8]];
                        colors[3] = [a.y[k + 1], a.y[k + 1 + pitch * 8]];
                    }
                    for c in 0..2 {
                        let avg = i32::from(main[c]);
                        let raw = (4 * avg
                            - i32::from(colors[1][c])
                            - i32::from(colors[2][c])
                            - i32::from(colors[3][c]))
                        .clamp(0, 255);
                        if (raw - avg).abs() >= 30 {
                            colors[0][c] = raw as u8;
                        }
                    }
                }
                for (n, [u, v]) in colors.into_iter().enumerate() {
                    let (x, y) = (x + n % 2, y + n / 2);
                    if x >= w || y >= h {
                        continue;
                    }
                    let (l, u, v) = (
                        i32::from(self.y[y * pitch + x]) * 256,
                        i32::from(u) - 128,
                        i32::from(v) - 128,
                    );
                    let sat = |i: i32| (i >> 8).clamp(0, 255) as u8;
                    let mut px = [
                        sat(l + 403 * v),
                        sat(l - 48 * u - 120 * v),
                        sat(l + 475 * u),
                        255,
                    ];
                    if bgra {
                        px.swap(0, 2);
                    }
                    let i = (y * w + x) * 4;
                    dst[i..i + 4].copy_from_slice(&px);
                }
            }
        }
        Ok(dst)
    }

    pub(crate) fn valid(w: usize, h: usize) -> bool {
        (1..=16384).contains(&w) && (1..=16384).contains(&h) && w * h <= 33_554_432
    }

    pub(crate) fn new(width: usize, height: usize) -> Result<Self, Error> {
        if !Self::valid(width, height) {
            return Err(Error::Invalid);
        }
        let chroma = width.div_ceil(2) * height.div_ceil(2);
        Ok(Self {
            width,
            height,
            y: vec![0; width * height],
            u: vec![0; chroma],
            v: vec![0; chroma],
            full: false,
            bt709: false,
        })
    }

    pub(crate) fn from_software(src: &impl YUVSource) -> Result<Self, Error> {
        let (w, h) = src.dimensions();
        let mut frame = Self::new(w, h)?;
        let (sy, su, sv) = src.strides();
        for (dst, input, stride, width) in [
            (&mut frame.y, src.y(), sy, w),
            (&mut frame.u, src.u(), su, w.div_ceil(2)),
            (&mut frame.v, src.v(), sv, w.div_ceil(2)),
        ] {
            if stride < width {
                return Err(Error::Invalid);
            }
            for (i, row) in dst.chunks_exact_mut(width).enumerate() {
                row.copy_from_slice(
                    input
                        .get(i * stride..i * stride + width)
                        .ok_or(Error::Invalid)?,
                );
            }
        }
        Ok(frame)
    }

    /// Decode directly into the cropped pixel order the protocol consumes.
    pub fn packed(&self, w: usize, h: usize, bgra: bool) -> Result<Vec<u8>, Error> {
        if !Self::valid(w, h) || w > self.width || h > self.height {
            return Err(Error::Invalid);
        }
        let c = self.width.div_ceil(2) as u32;
        let planes = yuv::YuvPlanarImage {
            y_plane: &self.y,
            y_stride: self.width as u32,
            u_plane: &self.u,
            u_stride: c,
            v_plane: &self.v,
            v_stride: c,
            width: w as u32,
            height: h as u32,
        };
        let mut pixels = vec![0; w * h * 4];
        let range = if self.full {
            yuv::YuvRange::Full
        } else {
            yuv::YuvRange::Limited
        };
        let matrix = if self.bt709 {
            yuv::YuvStandardMatrix::Bt709
        } else {
            yuv::YuvStandardMatrix::Bt601
        };
        let convert = if bgra {
            yuv::yuv420_to_bgra
        } else {
            yuv::yuv420_to_rgba
        };
        convert(&planes, &mut pixels, w as u32 * 4, range, matrix).map_err(|_| Error::Invalid)?;
        Ok(pixels)
    }
}
