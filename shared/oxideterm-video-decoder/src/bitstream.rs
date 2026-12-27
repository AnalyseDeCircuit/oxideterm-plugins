// Copyright (C) 2026 AnalyseDeCircuit
// SPDX-License-Identifier: GPL-3.0-only

use crate::{Codec, Frame};
use std::borrow::Cow;

#[derive(Default)]
pub(crate) struct Parameters {
    pub sps: Vec<u8>,
    pub pps: Vec<u8>,
    pub size: Option<(usize, usize)>,
}

pub(crate) struct Unit<'a> {
    pub bytes: Cow<'a, [u8]>,
    pub key: bool,
    pub changed: bool,
    pub picture: bool,
    pub has_headers: bool,
}

// RDP servers send either Annex B or big-endian, four-byte length prefixes.
// Never interpret a truncated length as a slice of the next access unit.
fn lengths(data: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(data.len());
    let mut rest = data;
    while !rest.is_empty() {
        let len = u32::from_be_bytes(rest.get(..4)?.try_into().ok()?) as usize;
        if len == 0 {
            return None;
        }
        let nal = rest.get(4..4usize.checked_add(len)?)?;
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(nal);
        rest = &rest[4 + len..];
    }
    Some(out)
}

fn vp9_keyframe(data: &[u8]) -> bool {
    let [first, a, b, c, ref rest @ ..] = *data else {
        return false;
    };
    if first >> 6 != 2 {
        return false;
    }
    // Profile 3 inserts a reserved zero bit before show_existing_frame
    // and frame_type. Only a keyframe can restart the reference chain.
    if first & 0x30 == 0x30 {
        first & 0x0e == 0
            && [a & 0x7f, b, c] == [0x24, 0xc1, 0xa1]
            && rest.first().is_some_and(|next| next & 0x80 == 0)
    } else {
        first & 0x0c == 0 && [a, b, c] == [0x49, 0x83, 0x42]
    }
}

impl Parameters {
    pub fn parse<'a>(&mut self, codec: Codec, data: &'a [u8]) -> Option<Unit<'a>> {
        if data.is_empty() || data.len() > 64 * 1024 * 1024 {
            return None;
        }
        if codec != Codec::H264 {
            let key = match codec {
                Codec::Mjpeg => true,
                Codec::Vp8 => data[0] & 1 == 0 && data.get(3..6) == Some(&[0x9d, 0x01, 0x2a]),
                Codec::Vp9 => vp9_keyframe(data),
                _ => false,
            };
            return Some(Unit {
                bytes: Cow::Borrowed(data),
                key,
                changed: false,
                picture: true,
                has_headers: false,
            });
        }
        let bytes = if data.starts_with(&[0, 0, 0, 1]) {
            Cow::Borrowed(data)
        } else if data.starts_with(&[0, 0, 1]) {
            lengths(data).map_or(Cow::Borrowed(data), Cow::Owned)
        } else {
            Cow::Owned(lengths(data)?)
        };
        let mut key = false;
        let mut changed = false;
        let mut picture = false;
        let mut parameter_sets = 0u8;
        for nal in openh264::nal_units(&bytes) {
            let payload = nal
                .strip_prefix(&[0, 0, 0, 1])
                .or_else(|| nal.strip_prefix(&[0, 0, 1]))?;
            let payload = payload.strip_suffix(&[0]).unwrap_or(payload);
            match payload.first()? & 31 {
                1..=5 => {
                    picture = true;
                    key |= payload[0] & 31 == 5;
                }
                tag @ (7 | 8) => {
                    if !picture {
                        parameter_sets |= 1 << (tag - 7);
                    }
                    if payload.len() > 65535 {
                        return None;
                    }
                    let buf = if tag == 7 {
                        &mut self.sps
                    } else {
                        &mut self.pps
                    };
                    if payload != buf.as_slice() {
                        changed |= !buf.is_empty();
                        buf.clear();
                        buf.extend_from_slice(payload);
                        if tag == 7 {
                            self.size = dimensions(payload);
                        }
                    }
                }
                _ => {}
            }
        }
        Some(Unit {
            bytes,
            key,
            changed,
            picture,
            has_headers: parameter_sets == 3,
        })
    }

    pub fn with_headers(&self, bytes: &[u8]) -> Vec<u8> {
        let mut data = Vec::with_capacity(self.sps.len() + self.pps.len() + bytes.len() + 8);
        for parameter in [&self.sps, &self.pps] {
            if !parameter.is_empty() {
                data.extend_from_slice(&[0, 0, 0, 1]);
                data.extend_from_slice(parameter);
            }
        }
        data.extend_from_slice(bytes);
        data
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn avcc(bytes: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(bytes.len());
    for nal in openh264::nal_units(bytes) {
        let n = nal
            .strip_prefix(&[0, 0, 0, 1])
            .or_else(|| nal.strip_prefix(&[0, 0, 1]))?;
        let n = n.strip_suffix(&[0]).unwrap_or(n);
        if matches!(n.first()? & 31, 7 | 8 | 9) {
            continue;
        }
        out.extend_from_slice(&(n.len() as u32).to_be_bytes());
        out.extend_from_slice(n);
    }
    Some(out)
}

struct Bits {
    bytes: Vec<u8>,
    bit: usize,
}
impl Bits {
    fn read(&mut self, n: usize) -> Option<u32> {
        let mut value = 0;
        for _ in 0..n {
            value =
                (value << 1) | u32::from((self.bytes.get(self.bit / 8)? >> (7 - self.bit % 8)) & 1);
            self.bit += 1;
        }
        Some(value)
    }
    fn ue(&mut self) -> Option<u32> {
        let mut n = 0;
        while self.read(1)? == 0 {
            n += 1;
            if n > 24 {
                return None;
            }
        }
        Some((1 << n) - 1 + self.read(n)?)
    }
}

// Read only the 8-bit 4:2:0 SPS subset used by the native backends. Streams
// with unusual scaling lists remain the software decoder's responsibility.
fn dimensions(sps: &[u8]) -> Option<(usize, usize)> {
    let mut bits = Bits {
        bytes: Vec::new(),
        bit: 0,
    };
    let mut zeros = 0;
    for &b in sps.get(1..)? {
        if zeros >= 2 && b == 3 {
            zeros = 0;
            continue;
        }
        bits.bytes.push(b);
        zeros = if b == 0 { zeros + 1 } else { 0 };
    }
    let profile = bits.read(8)?;
    bits.read(16)?;
    bits.ue()?;
    if !matches!(profile, 66 | 77 | 88) {
        if bits.ue()? != 1 || bits.ue()? != 0 || bits.ue()? != 0 {
            return None;
        }
        bits.read(1)?;
        if bits.read(1)? != 0 {
            return None;
        }
    }
    bits.ue()?;
    match bits.ue()? {
        0 => {
            bits.ue()?;
        }
        1 => {
            bits.read(1)?;
            bits.ue()?;
            bits.ue()?;
            let count = bits.ue()?;
            if count > 255 {
                return None;
            }
            for _ in 0..count {
                bits.ue()?;
            }
        }
        2 => {}
        _ => return None,
    }
    bits.ue()?;
    bits.read(1)?;
    let mut w = (bits.ue()? + 1) * 16;
    let mut h = (bits.ue()? + 1) * 16;
    if bits.read(1)? != 1 {
        return None;
    }
    bits.read(1)?;
    if bits.read(1)? == 1 {
        w = w.checked_sub(2 * (bits.ue()? + bits.ue()?))?;
        h = h.checked_sub(2 * (bits.ue()? + bits.ue()?))?;
    }
    Frame::valid(w as usize, h as usize).then_some((w as usize, h as usize))
}
