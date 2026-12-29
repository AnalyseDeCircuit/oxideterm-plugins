// Copyright (C) 2026 AnalyseDeCircuit
// SPDX-License-Identifier: GPL-3.0-only

use super::*;

pub(super) fn rfb_format(d: VncDepth) -> [u8; 16] {
    match d {
        VncDepth::Full => [32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0],
        VncDepth::Rgb565 => [16, 16, 0, 1, 0, 31, 0, 63, 0, 31, 11, 5, 0, 0, 0, 0],
        VncDepth::Rgb332 => [8, 8, 0, 1, 0, 7, 0, 7, 0, 3, 5, 2, 0, 0, 0, 0],
    }
}
pub(super) fn bpp(d: VncDepth) -> usize {
    usize::from(rfb_format(d)[0]) / 8
}
pub(super) fn wire_len(rect: RfbRect, d: VncDepth) -> Result<usize, String> {
    Ok(rect_byte_len(rect)? / 4 * bpp(d))
}
pub(super) fn bgra(s: &[u8], d: VncDepth) -> [u8; 4] {
    match d {
        VncDepth::Full => [s[0], s[1], s[2], s[3]],
        VncDepth::Rgb565 => {
            let n = u16::from_le_bytes([s[0], s[1]]);
            [
                ((n & 31) * 255 / 31) as u8,
                (((n >> 5) & 63) * 255 / 63) as u8,
                ((n >> 11) * 255 / 31) as u8,
                0,
            ]
        }
        VncDepth::Rgb332 => {
            let n = u16::from(s[0]);
            [
                ((n & 3) * 85) as u8,
                (((n >> 2) & 7) * 255 / 7) as u8,
                ((n >> 5) * 255 / 7) as u8,
                0,
            ]
        }
    }
}
pub(super) fn expand(data: Vec<u8>, d: VncDepth) -> Vec<u8> {
    if d == VncDepth::Full {
        return data;
    }
    let mut pixels = Vec::with_capacity(data.len() / bpp(d) * 4);
    for p in data.chunks_exact(bpp(d)) {
        pixels.extend(bgra(p, d));
    }
    pixels
}
pub(super) fn read(r: &mut impl Read, rect: RfbRect, d: VncDepth) -> Result<Vec<u8>, String> {
    Ok(expand(
        read_exact_vec(r, wire_len(rect, d)?).map_err(|e| e.to_string())?,
        d,
    ))
}
pub(super) fn read_one(r: &mut impl Read, d: VncDepth) -> Result<[u8; 4], String> {
    let mut bytes = [0; 4];
    r.read_exact(&mut bytes[..bpp(d)])
        .map_err(|e| e.to_string())?;
    Ok(bgra(&bytes, d))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reduced_wire_depth_decodes_primaries_without_consuming_the_next_message() {
        for (d, wire) in [
            (VncDepth::Rgb565, &[0, 248, 224, 7, 31, 0, 99][..]),
            (VncDepth::Rgb332, &[224, 28, 3, 99][..]),
        ] {
            let mut input = wire;
            let pixels = read(
                &mut input,
                RfbRect {
                    x: 0,
                    y: 0,
                    width: 3,
                    height: 1,
                },
                d,
            )
            .unwrap();
            assert_eq!(pixels, [0, 0, 255, 0, 0, 255, 0, 0, 255, 0, 0, 0]);
            assert_eq!(input, [99]);
        }
    }
}
