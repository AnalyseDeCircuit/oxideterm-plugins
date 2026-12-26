// Copyright (C) 2006 Hitachi Systems & Services, Ltd.
// Copyright (C) 2026 AnalyseDeCircuit
// SPDX-License-Identifier: BSD-3-Clause
// Adapted from the ZYWRLE synthesis algorithm by Noriaki Yamazaki.

use super::RfbRect;

/// The nested ZRLE tile packs detail bands first, followed by the base band
/// and any untransformed edges. Pixels outside this tile belong to other updates.
pub(super) fn synthesize(frame: &mut [u8], stride: u16, tile: RfbRect, levels: u8) {
    let width = usize::from(tile.width);
    let height = usize::from(tile.height);
    let alignment = 1usize << levels;
    let w = width / alignment * alignment;
    let h = height / alignment * alignment;
    if w == 0 || h == 0 {
        return;
    }

    let pixel = |x: usize, y: usize| {
        ((y + usize::from(tile.y)) * usize::from(stride) + x + usize::from(tile.x)) * 4
    };
    const TILE_PIXELS: usize =
        super::VNC_ZRLE_TILE_SIZE as usize * super::VNC_ZRLE_TILE_SIZE as usize;
    let mut packed = [[0u8; 3]; TILE_PIXELS];
    for y in 0..height {
        for x in 0..width {
            let i = pixel(x, y);
            packed[y * width + x] = [frame[i], frame[i + 1], frame[i + 2]];
        }
    }
    let mut source = packed[..width * height].iter().copied();
    let mut bands = [[0i8; 3]; TILE_PIXELS];
    for level in 0..levels {
        let half = 1usize << level;
        let step = 2 * half;
        for band in [3, 2, 1, 0] {
            if band == 0 && level + 1 != levels {
                continue;
            }
            for y in ((if band & 2 != 0 { half } else { 0 })..h).step_by(step) {
                for x in ((if band & 1 != 0 { half } else { 0 })..w).step_by(step) {
                    bands[y * w + x] = source.next().unwrap().map(|v| v as i8);
                }
            }
        }
    }
    for level in (0..levels).rev() {
        let half = 1usize << level;
        for x in (0..w).step_by(half) {
            for y in (0..h).step_by(2 * half) {
                inverse_pair(&mut bands, y * w + x, (y + half) * w + x);
            }
        }
        for y in (0..h).step_by(half) {
            for x in (0..w).step_by(2 * half) {
                inverse_pair(&mut bands, y * w + x, y * w + x + half);
            }
        }
    }
    for y in 0..h {
        for x in 0..w {
            let [u, luma, v] = bands[y * w + x].map(i16::from);
            let green = luma + 128 - ((u + v) >> 1);
            let bgr = [green + u * 2, green, green + v * 2].map(|v| v.clamp(0, 255) as u8);
            let i = pixel(x, y);
            frame[i..i + 3].copy_from_slice(&bgr);
        }
    }
    for (xs, ys) in [(w..width, 0..h), (0..w, h..height), (w..width, h..height)] {
        for y in ys {
            for x in xs.clone() {
                let i = pixel(x, y);
                frame[i..i + 3].copy_from_slice(&source.next().unwrap());
            }
        }
    }
}

fn inverse_pair(bands: &mut [[i8; 3]], a: usize, b: usize) {
    for c in 0..3 {
        let (x, y) = (bands[a][c], bands[b][c]);
        let (low, high) = if (x ^ y) < 0 {
            let sum = x.wrapping_add(y);
            (
                sum,
                if (sum ^ y) >= 0 {
                    x.wrapping_sub(sum)
                } else {
                    x
                },
            )
        } else {
            let delta = x.wrapping_sub(y);
            (
                if (delta ^ x) >= 0 {
                    y.wrapping_add(delta)
                } else {
                    y
                },
                delta,
            )
        };
        bands[a][c] = low;
        bands[b][c] = high;
    }
}
