// Copyright (C) 2026 AnalyseDeCircuit
// SPDX-License-Identifier: GPL-3.0-only

use super::*;
use ironrdp_core::{Decode, ReadCursor};
use ironrdp_egfx::pdu::{Avc420BitmapStream, Avc444BitmapStream, WireToSurface1Pdu};
use openh264::{OpenH264API, decoder::Decoder, formats::YUVSource};

pub(super) struct SurfaceDecoder {
    // AVC444 carries two independent H.264 bitstreams (main luma/4:2:0 and auxiliary chroma)
    // with separate reference-frame DPBs; decoding both in one instance corrupts references.
    main_decoder: Decoder,
    aux_decoder: Decoder,
    // Chroma-only updates reuse the most recent main view, not the last reconstructed RGB pixels.
    main: Vec<[u8; 3]>,
}

impl SurfaceDecoder {
    pub(super) fn storage_bytes(&self) -> usize {
        self.main.len() * 3
    }

    fn new(area: usize) -> Result<Self, String> {
        let path = std::env::var_os(OPENH264_LIBRARY_PATH_ENV)
            .ok_or("Missing OpenH264 library for AVC444.")?;
        let main_api =
            OpenH264API::from_blob_path(std::path::Path::new(&path)).map_err(|e| e.to_string())?;
        let aux_api =
            OpenH264API::from_blob_path(std::path::Path::new(&path)).map_err(|e| e.to_string())?;
        let main_decoder =
            Decoder::with_api_config(main_api, Default::default()).map_err(|e| e.to_string())?;
        let aux_decoder =
            Decoder::with_api_config(aux_api, Default::default()).map_err(|e| e.to_string())?;
        Ok(Self {
            main_decoder,
            aux_decoder,
            main: vec![[0, 128, 128]; area],
        })
    }
}

impl EgfxRenderer {
    pub(super) fn apply_avc444(&mut self, packet: &WireToSurface1Pdu) -> Result<(), String> {
        let stream = Avc444BitmapStream::decode(&mut ReadCursor::new(&packet.bitmap_data))
            .map_err(|e| e.to_string())?;
        let surface = self
            .surfaces
            .get_mut(&packet.surface_id)
            .ok_or("AVC444 references a missing surface.")?;
        let area = usize::from(surface.width) * usize::from(surface.height);
        if surface.avc444.is_none() {
            let next = self.allocated_surface_bytes + area * 3;
            if next > EGFX_MAX_TOTAL_SURFACE_BYTES {
                return Err("AVC444 surface storage exceeds the graphics limit.".into());
            }
            surface.avc444 = Some(SurfaceDecoder::new(area)?);
            self.allocated_surface_bytes = next;
        }
        let state = surface.avc444.as_mut().unwrap();
        let mut dirty = None;
        let v2 = packet.codec_id == Codec1Type::Avc444v2;
        for (view, aux) in std::iter::once((&stream.stream1, stream.encoding.bits() == 2))
            .chain(stream.stream2.as_ref().map(|s| (s, true)))
        {
            state.paint(
                view,
                aux,
                v2,
                surface.width,
                surface.height,
                &mut surface.pixels,
                &mut dirty,
            )?;
        }
        if let Some(region) = dirty {
            self.composite_surface_region(packet.surface_id, region)?;
        }
        Ok(())
    }
}

impl SurfaceDecoder {
    fn paint(
        &mut self,
        stream: &Avc420BitmapStream<'_>,
        aux: bool,
        v2: bool,
        width: u16,
        height: u16,
        rgba: &mut [u8],
        dirty: &mut Option<SurfaceRegion>,
    ) -> Result<(), String> {
        // Windows sends Annex B; the IronRDP server also supports length-prefixed NAL units.
        let mut annex_b = Vec::new();
        let data = if stream.data.starts_with(&[0, 0, 1]) || stream.data.starts_with(&[0, 0, 0, 1])
        {
            stream.data
        } else {
            ironrdp_egfx::pdu::avc_to_annex_b_into(stream.data, &mut annex_b);
            &annex_b
        };
        let decoder = if aux {
            &mut self.aux_decoder
        } else {
            &mut self.main_decoder
        };
        let picture = decoder
            .decode(data)
            .map_err(|e| e.to_string())?
            .ok_or("AVC444 did not produce a picture.")?;
        let (sw, sh) = (usize::from(width), usize::from(height));
        let (pw, ph) = picture.dimensions();
        if pw < sw || ph < sh || pw > sw.next_multiple_of(32) || ph > sh.next_multiple_of(16) {
            return Err("AVC444 picture dimensions do not match the surface.".into());
        }
        let (sy, su, sv) = picture.strides();
        let (yp, up, vp) = (picture.y(), picture.u(), picture.v());
        let sample = |plane: &[u8], stride: usize, x: usize, y: usize| -> Result<i32, String> {
            if x >= stride {
                return Err("Invalid AVC444 plane width.".into());
            }
            plane
                .get(y * stride + x)
                .copied()
                .map(i32::from)
                .ok_or_else(|| "Truncated AVC444 plane.".into())
        };
        // MS-RDPEGFX 3.3.8.3: B4/B5 occupy the auxiliary Y plane, with B6/B7
        // in its subsampled planes. V2 splits each decoded auxiliary row at pw / 2.
        let extra = |x: usize, y: usize| -> Result<[i32; 2], String> {
            if v2 {
                if x & 1 != 0 {
                    Ok([
                        sample(yp, sy, x / 2, y)?,
                        sample(yp, sy, pw / 2 + x / 2, y)?,
                    ])
                } else {
                    let (p, s) = if x & 2 == 0 { (up, su) } else { (vp, sv) };
                    Ok([
                        sample(p, s, x / 4, y / 2)?,
                        sample(p, s, pw / 4 + x / 4, y / 2)?,
                    ])
                }
            } else if y & 1 != 0 {
                let row = (y / 16) * 16 + (y % 16) / 2;
                Ok([sample(yp, sy, x, row)?, sample(yp, sy, x, row + 8)?])
            } else {
                Ok([sample(up, su, x / 2, y / 2)?, sample(vp, sv, x / 2, y / 2)?])
            }
        };
        let mut budget = sw * sh * 4;
        for r in &stream.rectangles {
            // RDPGFX_RECT16 right and bottom edges are exclusive on the wire.
            if r.left >= r.right
                || r.top >= r.bottom
                || usize::from(r.right) > pw
                || usize::from(r.bottom) > ph
            {
                return Err("Invalid AVC444 region.".into());
            }
            let right = r.right.min(width);
            let bottom = r.bottom.min(height);
            if r.left >= right || r.top >= bottom {
                continue;
            }
            let region = SurfaceRegion::new(r.left, r.top, right - r.left, bottom - r.top);
            budget = budget
                .checked_sub(region.pixel_count())
                .ok_or("AVC444 update exceeds the region budget.")?;
            for y in usize::from(r.top)..usize::from(bottom) {
                for x in usize::from(r.left)..usize::from(right) {
                    let i = y * sw + x;
                    let [luma, u, v] = if !aux {
                        let values = [
                            sample(yp, sy, x, y)?,
                            sample(up, su, x / 2, y / 2)?,
                            sample(vp, sv, x / 2, y / 2)?,
                        ];
                        self.main[i] = values.map(|c| c as u8);
                        values
                    } else {
                        let [luma, u, v] = self.main[i].map(i32::from);
                        let uv = if x & 1 == 0 && y & 1 == 0 {
                            let x1 = (x + 1).min(pw - 1);
                            let y1 = (y + 1).min(ph - 1);
                            let a = extra(x1, y)?;
                            let b = extra(x, y1)?;
                            let c = extra(x1, y1)?;
                            let restore = |avg: i32, sum: i32| {
                                let value = (4 * avg - sum).clamp(0, 255);
                                if (value - avg).abs() < 30 { avg } else { value }
                            };
                            [
                                restore(u, a[0] + b[0] + c[0]),
                                restore(v, a[1] + b[1] + c[1]),
                            ]
                        } else {
                            extra(x, y)?
                        };
                        [luma, uv[0], uv[1]]
                    };
                    let (u, v) = (u - 128, v - 128);
                    let component = |delta: i32| (luma + ((delta + 128) >> 8)).clamp(0, 255) as u8;
                    rgba[4 * i..4 * i + 4].copy_from_slice(&[
                        component(403 * v),
                        component(-48 * u - 120 * v),
                        component(475 * u),
                        255,
                    ]);
                }
            }
            let merged = if let Some(old) = *dirty {
                let left = old.x.min(region.x);
                let top = old.y.min(region.y);
                SurfaceRegion::new(
                    left,
                    top,
                    (old.x + old.width).max(right) - left,
                    (old.y + old.height).max(bottom) - top,
                )
            } else {
                region
            };
            *dirty = Some(merged);
        }
        Ok(())
    }
}
