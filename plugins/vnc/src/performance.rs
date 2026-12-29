// Copyright (C) 2026 AnalyseDeCircuit
// SPDX-License-Identifier: GPL-3.0-only

use std::io::{Cursor, Read};
use std::time::Instant;

use flate2::{Decompress, FlushDecompress, Status};
use image::{ImageFormat, ImageReader, Limits};

use super::*;

const VNC_TIGHT_STREAM_COUNT: usize = 4;
const VNC_TIGHT_RESET_MASK: u8 = 0x0f;
const VNC_TIGHT_FILL: u8 = 8;
const VNC_TIGHT_JPEG: u8 = 9;
const VNC_TIGHT_EXPLICIT_FILTER: u8 = 4;
const VNC_TIGHT_FILTER_COPY: u8 = 0;
const VNC_TIGHT_FILTER_PALETTE: u8 = 1;
const VNC_TIGHT_FILTER_GRADIENT: u8 = 2;
const VNC_TIGHT_MIN_TO_COMPRESS: usize = 12;
const VNC_TIGHT_MAX_WIDTH: u16 = 2048;
const VNC_TIGHT_MAX_COMPACT_LENGTH: usize = 0x3f_ffff;

const VNC_CLIENT_FENCE_MESSAGE_TYPE: u8 = 248;
const VNC_ENABLE_CONTINUOUS_UPDATES_MESSAGE_TYPE: u8 = 150;
const VNC_FENCE_FLAG_BLOCK_BEFORE: u32 = 1;
const VNC_FENCE_FLAG_BLOCK_AFTER: u32 = 2;
#[cfg(test)]
const VNC_FENCE_FLAG_SYNC_NEXT: u32 = 4;
const VNC_FENCE_FLAG_REQUEST: u32 = 1 << 31;
const VNC_FENCE_SUPPORTED_RESPONSE_FLAGS: u32 =
    VNC_FENCE_FLAG_BLOCK_BEFORE | VNC_FENCE_FLAG_BLOCK_AFTER;
const VNC_FENCE_MAX_PAYLOAD_BYTES: usize = 64;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum VncObservedCapability {
    Tight,
    Jpeg,
    H264,
    LastRect,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct VncObservedCapabilities {
    tight: bool,
    jpeg: bool,
    h264: bool,
    last_rect: bool,
    fence: bool,
    continuous_updates: bool,
}

/// Promotes only capabilities proven by server traffic and preserves any
/// explicit rejection recorded by another protocol path.
pub(super) fn observe_vnc_performance_capabilities(
    event: &VncServerEvent,
    capabilities: &SharedVncCapabilities,
) -> Result<Option<RemoteDesktopHelperEvent>, String> {
    let mut observed = VncObservedCapabilities::default();
    collect_vnc_performance_capabilities(event, &mut observed);
    if observed == VncObservedCapabilities::default() {
        return Ok(None);
    }
    let mut snapshot = capabilities
        .lock()
        .map_err(|_| "VNC capability state lock is poisoned.")?;
    let mut changed = promote_supported(&mut snapshot.tight, observed.tight);
    changed |= promote_supported(&mut snapshot.jpeg, observed.jpeg);
    changed |= promote_supported(&mut snapshot.h264, observed.h264);
    changed |= promote_supported(&mut snapshot.last_rect, observed.last_rect);
    changed |= promote_supported(&mut snapshot.fence, observed.fence);
    changed |= promote_supported(
        &mut snapshot.continuous_updates,
        observed.continuous_updates,
    );
    Ok(
        changed.then(|| RemoteDesktopHelperEvent::CapabilitiesNegotiated {
            capabilities: snapshot.clone(),
        }),
    )
}

fn collect_vnc_performance_capabilities(
    event: &VncServerEvent,
    observed: &mut VncObservedCapabilities,
) {
    match event {
        VncServerEvent::ObservedCapability(capability) => match capability {
            VncObservedCapability::Tight => observed.tight = true,
            VncObservedCapability::Jpeg => observed.jpeg = true,
            VncObservedCapability::H264 => observed.h264 = true,
            VncObservedCapability::LastRect => observed.last_rect = true,
        },
        VncServerEvent::ServerFence(_) => observed.fence = true,
        VncServerEvent::EndOfContinuousUpdates => observed.continuous_updates = true,
        VncServerEvent::Batch(events) => {
            for event in events {
                collect_vnc_performance_capabilities(event, observed);
            }
        }
        _ => {}
    }
}

fn promote_supported(status: &mut NegotiatedCapabilityStatus, observed: bool) -> bool {
    if observed && *status == NegotiatedCapabilityStatus::Unknown {
        *status = NegotiatedCapabilityStatus::Supported;
        return true;
    }
    false
}

#[derive(Debug, Eq, PartialEq)]
pub(super) struct VncTightRectangle {
    pub(super) bgra: Vec<u8>,
    pub(super) used_jpeg: bool,
    pub(super) video: Option<oxideterm_video_decoder::Picture>,
    pub(super) fill: Option<[u8; 4]>,
}

pub(super) struct VncTightState {
    pub(super) depth: VncDepth,
    jpeg: Option<oxideterm_video_decoder::Stream>,
    compressed: Vec<u8>,
    filtered: Vec<u8>,
    previous: Vec<[u8; 3]>,
    current: Vec<[u8; 3]>,
    streams: [Decompress; VNC_TIGHT_STREAM_COUNT],
}

impl Default for VncTightState {
    fn default() -> Self {
        Self {
            // Tight keeps four independent zlib streams for the entire RFB
            // connection. Rectangle reset bits are the only reset boundary.
            depth: VncDepth::Full,
            jpeg: None,
            compressed: Vec::new(),
            filtered: Vec::new(),
            previous: Vec::new(),
            current: Vec::new(),
            streams: std::array::from_fn(|_| Decompress::new(true)),
        }
    }
}

pub(super) fn read_tight_rect(
    reader: &mut impl Read,
    rect: RfbRect,
    state: &mut VncTightState,
) -> Result<VncTightRectangle, String> {
    if rect.width == 0 || rect.height == 0 {
        return Err("VNC Tight rectangle has an empty area.".to_string());
    }
    if rect.width > VNC_TIGHT_MAX_WIDTH {
        return Err(format!(
            "VNC Tight rectangle width exceeds {VNC_TIGHT_MAX_WIDTH} pixels."
        ));
    }

    let control = read_u8(reader)
        .map_err(|error| format!("VNC Tight compression control read failed: {error}"))?;
    let reset_flags = control & VNC_TIGHT_RESET_MASK;
    for stream_index in 0..VNC_TIGHT_STREAM_COUNT {
        if reset_flags & (1 << stream_index) != 0 {
            state.streams[stream_index].reset(true);
        }
    }

    let subencoding = control >> 4;
    match subencoding {
        VNC_TIGHT_FILL => read_tight_fill(reader, rect, state.depth),
        VNC_TIGHT_JPEG if state.depth == VncDepth::Rgb332 => {
            Err("Invalid 8-bit Tight JPEG.".into())
        }
        VNC_TIGHT_JPEG => read_tight_jpeg(reader, rect, state),
        0..=7 => read_tight_basic(reader, rect, state, subencoding),
        other => Err(format!("Unsupported VNC Tight subencoding {other}.")),
    }
}

fn read_tight_color(reader: &mut impl Read, depth: VncDepth) -> Result<[u8; 4], String> {
    if depth == VncDepth::Full {
        let [r, g, b] = read_exact_array::<3, _>(reader).map_err(|e| e.to_string())?;
        Ok([b, g, r, 255])
    } else {
        let [b, g, r, _] = pixels::read_one(reader, depth)?;
        Ok([b, g, r, 255])
    }
}

fn read_tight_fill(
    reader: &mut impl Read,
    rect: RfbRect,
    depth: VncDepth,
) -> Result<VncTightRectangle, String> {
    let color = read_tight_color(reader, depth)?;
    rect_byte_len(rect)?;
    Ok(VncTightRectangle {
        bgra: Vec::new(),
        fill: Some(color),
        used_jpeg: false,
        video: None,
    })
}

fn read_tight_jpeg(
    reader: &mut impl Read,
    rect: RfbRect,
    state: &mut VncTightState,
) -> Result<VncTightRectangle, String> {
    let payload_len = read_tight_compact_length(reader)?;
    if payload_len == 0 || payload_len > MAX_VNC_FRAME_BYTES {
        return Err("VNC Tight JPEG payload length is invalid.".to_string());
    }
    let payload = read_exact_vec(reader, payload_len)
        .map_err(|error| format!("VNC Tight JPEG payload read failed: {error}"))?;
    // Never feed a partial JPEG to a driver before validating its dimensions.
    let (w, h) = (usize::from(rect.width), usize::from(rect.height));
    if let Some(session) = super::event_writer::video()
        && (session.mode().1 == oxideterm_video_decoder::Mode::PreferHardware || w * h >= 640 * 360)
        && cfg!(target_os = "linux")
    {
        if state.jpeg.is_none() {
            state.jpeg = oxideterm_video_decoder::Stream::new(
                session,
                oxideterm_video_decoder::Codec::Mjpeg,
                || {},
            )
            .ok();
        }
        if let Some(stream) = state.jpeg.as_mut()
            && ImageReader::with_format(Cursor::new(&payload), ImageFormat::Jpeg)
                .into_dimensions()
                .ok()
                == Some((w as u32, h as u32))
        {
            use oxideterm_video_decoder::Output;
            match stream.decode(&payload, w, h) {
                Ok(Output::Surface(p)) if (p.width, p.height) == (w, h) => {
                    return Ok(VncTightRectangle {
                        bgra: Vec::new(),
                        fill: None,
                        used_jpeg: true,
                        video: Some(p),
                    });
                }
                Ok(Output::Picture(frame)) if (frame.width, frame.height) == (w, h) => {
                    if let Ok(bgra) = frame.packed(w, h, true) {
                        return Ok(VncTightRectangle {
                            bgra,
                            fill: None,
                            used_jpeg: true,
                            video: None,
                        });
                    }
                }
                _ => {}
            }
        }
    }
    let mut image_reader = ImageReader::with_format(Cursor::new(payload), ImageFormat::Jpeg);
    let mut limits = Limits::default();
    limits.max_image_width = Some(u32::from(rect.width));
    limits.max_image_height = Some(u32::from(rect.height));
    limits.max_alloc = Some(MAX_VNC_FRAME_BYTES as u64);
    image_reader.limits(limits);
    let rgba = image_reader
        .decode()
        .map_err(|error| format!("VNC Tight JPEG decode failed: {error}"))?
        .into_rgba8();
    if rgba.dimensions() != (u32::from(rect.width), u32::from(rect.height)) {
        return Err("VNC Tight JPEG dimensions do not match its rectangle.".to_string());
    }
    let mut bgra = rgba.into_raw();
    oxideterm_pixels::Transform::RgbaToOpaqueBgra.apply(&mut bgra);
    if let Some(stream) = &state.jpeg {
        stream.software_frame();
    }
    Ok(VncTightRectangle {
        bgra,
        fill: None,
        used_jpeg: true,
        video: None,
    })
}

fn read_tight_basic(
    reader: &mut impl Read,
    rect: RfbRect,
    state: &mut VncTightState,
    subencoding: u8,
) -> Result<VncTightRectangle, String> {
    let stream_index = usize::from(subencoding & 0x03);
    let filter = if subencoding & VNC_TIGHT_EXPLICIT_FILTER != 0 {
        read_u8(reader)
            .map_err(|error| format!("VNC Tight filter identifier read failed: {error}"))?
    } else {
        VNC_TIGHT_FILTER_COPY
    };

    let (palette, filtered_len) = match filter {
        VNC_TIGHT_FILTER_COPY | VNC_TIGHT_FILTER_GRADIENT => {
            if filter == VNC_TIGHT_FILTER_GRADIENT && state.depth == VncDepth::Rgb332 {
                return Err("Invalid 8-bit Tight gradient.".into());
            }
            let len = if state.depth == VncDepth::Full {
                tight_rgb_byte_len(rect)?
            } else {
                pixels::wire_len(rect, state.depth)?
            };
            (Vec::new(), len)
        }
        VNC_TIGHT_FILTER_PALETTE => {
            let color_count = usize::from(
                read_u8(reader)
                    .map_err(|error| format!("VNC Tight palette size read failed: {error}"))?,
            ) + 1;
            let mut palette = Vec::with_capacity(color_count);
            for _ in 0..color_count {
                palette.push(read_tight_color(reader, state.depth)?);
            }
            let index_len = tight_palette_index_len(rect, color_count)?;
            (palette, index_len)
        }
        other => return Err(format!("Unsupported VNC Tight filter {other}.")),
    };

    if filtered_len < VNC_TIGHT_MIN_TO_COMPRESS {
        state.filtered.resize(filtered_len, 0);
        reader
            .read_exact(&mut state.filtered)
            .map_err(|error| format!("VNC Tight uncompressed data read failed: {error}"))?;
    } else {
        let compressed_len = read_tight_compact_length(reader)?;
        if compressed_len == 0 || compressed_len > MAX_VNC_FRAME_BYTES {
            return Err("VNC Tight compressed payload length is invalid.".to_string());
        }
        state.compressed.resize(compressed_len, 0);
        reader
            .read_exact(&mut state.compressed)
            .map_err(|error| format!("VNC Tight compressed data read failed: {error}"))?;
        inflate_tight_segment(
            &mut state.streams[stream_index],
            &state.compressed,
            filtered_len,
            &mut state.filtered,
        )?;
    }
    let filtered = state.filtered.as_slice();
    let bgra = match filter {
        VNC_TIGHT_FILTER_COPY if state.depth != VncDepth::Full => {
            let mut output = Vec::with_capacity(rect_byte_len(rect)?);
            for wire in filtered.chunks_exact(pixels::bpp(state.depth)) {
                let [b, g, r, _] = pixels::bgra(wire, state.depth);
                output.extend_from_slice(&[b, g, r, 255]);
            }
            output
        }
        VNC_TIGHT_FILTER_COPY => tight_copy_to_bgra(rect, filtered)?,
        VNC_TIGHT_FILTER_PALETTE => tight_palette_to_bgra(rect, &palette, filtered)?,
        VNC_TIGHT_FILTER_GRADIENT => tight_gradient_to_bgra(
            rect,
            state.depth,
            filtered,
            &mut state.previous,
            &mut state.current,
        )?,
        _ => unreachable!("validated Tight filter"),
    };
    Ok(VncTightRectangle {
        bgra,
        fill: None,
        used_jpeg: false,
        video: None,
    })
}

pub(super) fn read_tight_compact_length(reader: &mut impl Read) -> Result<usize, String> {
    let first = read_u8(reader)
        .map_err(|error| format!("VNC Tight compact length read failed: {error}"))?;
    let mut value = usize::from(first & 0x7f);
    if first & 0x80 == 0 {
        return Ok(value);
    }

    let second = read_u8(reader)
        .map_err(|error| format!("VNC Tight compact length read failed: {error}"))?;
    value |= usize::from(second & 0x7f) << 7;
    if second & 0x80 == 0 {
        return Ok(value);
    }

    let third = read_u8(reader)
        .map_err(|error| format!("VNC Tight compact length read failed: {error}"))?;
    value |= usize::from(third) << 14;
    if value > VNC_TIGHT_MAX_COMPACT_LENGTH {
        return Err("VNC Tight compact length exceeds the protocol limit.".to_string());
    }
    Ok(value)
}

fn inflate_tight_segment(
    stream: &mut Decompress,
    compressed: &[u8],
    expected_len: usize,
    output: &mut Vec<u8>,
) -> Result<(), String> {
    if expected_len > MAX_VNC_FRAME_BYTES {
        return Err("VNC Tight output exceeds the helper frame limit.".to_string());
    }
    let output_capacity = expected_len
        .checked_add(1)
        .ok_or_else(|| "VNC Tight zlib output length overflowed.".to_string())?;
    // Keep one spare byte so zlib can consume a trailing sync-flush marker
    // even when the expected image bytes exactly fill the output.
    output.resize(output_capacity, 0);
    let mut input_offset = 0;
    let mut output_offset = 0;

    while input_offset < compressed.len() || output_offset < expected_len {
        let input_before = stream.total_in();
        let output_before = stream.total_out();
        let status = stream
            .decompress(
                &compressed[input_offset..],
                &mut output[output_offset..],
                FlushDecompress::Sync,
            )
            .map_err(|error| format!("VNC Tight zlib decode failed: {error}"))?;
        let consumed = usize::try_from(stream.total_in() - input_before)
            .map_err(|_| "VNC Tight zlib input count overflowed.".to_string())?;
        let produced = usize::try_from(stream.total_out() - output_before)
            .map_err(|_| "VNC Tight zlib output count overflowed.".to_string())?;
        input_offset = input_offset
            .checked_add(consumed)
            .ok_or_else(|| "VNC Tight zlib input offset overflowed.".to_string())?;
        output_offset = output_offset
            .checked_add(produced)
            .ok_or_else(|| "VNC Tight zlib output offset overflowed.".to_string())?;

        if status == Status::StreamEnd {
            return Err("VNC Tight zlib stream ended unexpectedly.".to_string());
        }
        if output_offset > expected_len {
            return Err("VNC Tight zlib output exceeds the expected length.".to_string());
        }
        if consumed == 0 && produced == 0 {
            break;
        }
    }

    if input_offset != compressed.len() || output_offset != expected_len {
        return Err("VNC Tight zlib output length is invalid.".to_string());
    }
    output.truncate(expected_len);
    Ok(())
}

fn tight_rgb_byte_len(rect: RfbRect) -> Result<usize, String> {
    usize::from(rect.width)
        .checked_mul(usize::from(rect.height))
        .and_then(|pixels| pixels.checked_mul(3))
        .filter(|bytes| *bytes <= MAX_VNC_FRAME_BYTES)
        .ok_or_else(|| "VNC Tight RGB byte count exceeds the helper limit.".to_string())
}

fn tight_palette_index_len(rect: RfbRect, color_count: usize) -> Result<usize, String> {
    let row_bytes = if color_count == 2 {
        usize::from(rect.width)
            .checked_add(7)
            .ok_or_else(|| "VNC Tight palette row length overflowed.".to_string())?
            / 8
    } else {
        usize::from(rect.width)
    };
    row_bytes
        .checked_mul(usize::from(rect.height))
        .filter(|bytes| *bytes <= MAX_VNC_FRAME_BYTES)
        .ok_or_else(|| "VNC Tight palette index length exceeds the helper limit.".to_string())
}

fn tight_copy_to_bgra(rect: RfbRect, rgb: &[u8]) -> Result<Vec<u8>, String> {
    if rgb.len() != tight_rgb_byte_len(rect)? {
        return Err("VNC Tight copy-filter output length is invalid.".to_string());
    }
    let mut bgra = vec![0; rect_byte_len(rect)?];
    for (source, target) in rgb.chunks_exact(3).zip(bgra.chunks_exact_mut(4)) {
        target.copy_from_slice(&[source[2], source[1], source[0], u8::MAX]);
    }
    Ok(bgra)
}

fn tight_palette_to_bgra(
    rect: RfbRect,
    palette: &[[u8; 4]],
    indexes: &[u8],
) -> Result<Vec<u8>, String> {
    let color_count = palette.len();
    if palette.is_empty() || color_count > 256 {
        return Err("VNC Tight palette is invalid.".to_string());
    }
    if indexes.len() != tight_palette_index_len(rect, color_count)? {
        return Err("VNC Tight palette index length is invalid.".to_string());
    }

    let mut bgra = vec![0; rect_byte_len(rect)?];
    let binary = color_count == 2;
    let row_bytes = if binary {
        usize::from(rect.width).div_ceil(8)
    } else {
        usize::from(rect.width)
    };
    for y in 0..usize::from(rect.height) {
        for x in 0..usize::from(rect.width) {
            let color_index = if binary {
                usize::from((indexes[y * row_bytes + x / 8] >> (7 - x % 8)) & 1)
            } else {
                usize::from(indexes[y * row_bytes + x])
            };
            let color = palette
                .get(color_index)
                .ok_or_else(|| "VNC Tight palette index is out of range.".to_string())?;
            let target = (y * usize::from(rect.width) + x) * 4;
            bgra[target..target + 4].copy_from_slice(color);
        }
    }
    Ok(bgra)
}

fn tight_gradient_to_bgra(
    rect: RfbRect,
    depth: VncDepth,
    differences: &[u8],
    previous_row: &mut Vec<[u8; 3]>,
    current_row: &mut Vec<[u8; 3]>,
) -> Result<Vec<u8>, String> {
    // Predict and wrap in the negotiated component widths, before scaling to BGRA.
    let reduced = depth == VncDepth::Rgb565;
    let maxima = if reduced { [31u8, 63, 31] } else { [255; 3] };
    let stride = if reduced { 2 } else { 3 };
    if differences.len() != rect_byte_len(rect)? / 4 * stride {
        return Err("VNC Tight gradient-filter output length is invalid.".to_string());
    }
    let width = usize::from(rect.width);
    previous_row.resize(width, [0; 3]);
    previous_row.fill([0; 3]);
    current_row.resize(width, [0; 3]);
    let mut bgra = vec![0; rect_byte_len(rect)?];

    for y in 0..usize::from(rect.height) {
        for x in 0..width {
            let source = (y * width + x) * stride;
            let delta = if reduced {
                let value = u16::from_le_bytes([differences[source], differences[source + 1]]);
                [
                    (value >> 11) as u8,
                    ((value >> 5) & 63) as u8,
                    (value & 31) as u8,
                ]
            } else {
                [
                    differences[source],
                    differences[source + 1],
                    differences[source + 2],
                ]
            };
            for channel in 0..3 {
                let left = if x == 0 {
                    0
                } else {
                    current_row[x - 1][channel]
                };
                let upper = previous_row[x][channel];
                let upper_left = if x == 0 {
                    0
                } else {
                    previous_row[x - 1][channel]
                };
                let prediction = (i16::from(left) + i16::from(upper) - i16::from(upper_left))
                    .clamp(0, i16::from(maxima[channel])) as u8;
                current_row[x][channel] = delta[channel].wrapping_add(prediction) & maxima[channel];
            }
            let target = (y * width + x) * 4;
            for channel in 0..3 {
                let value = current_row[x][channel];
                bgra[target + 2 - channel] = if reduced {
                    (u16::from(value) * 255 / u16::from(maxima[channel])) as u8
                } else {
                    value
                };
            }
            bgra[target + 3] = u8::MAX;
        }
        std::mem::swap(previous_row, current_row);
        current_row.fill([0; 3]);
    }
    Ok(bgra)
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct VncServerFence {
    pub(super) flags: u32,
    pub(super) payload: Vec<u8>,
}

pub(super) fn read_server_fence(reader: &mut impl Read) -> Result<VncServerFence, String> {
    let _padding = read_exact_array::<3, _>(reader)
        .map_err(|error| format!("VNC Fence padding read failed: {error}"))?;
    let flags =
        read_be_u32(reader).map_err(|error| format!("VNC Fence flags read failed: {error}"))?;
    let payload_len = usize::from(
        read_u8(reader).map_err(|error| format!("VNC Fence length read failed: {error}"))?,
    );
    if payload_len > VNC_FENCE_MAX_PAYLOAD_BYTES {
        return Err("VNC Fence payload exceeds the 64-byte protocol limit.".to_string());
    }
    let payload = read_exact_vec(reader, payload_len)
        .map_err(|error| format!("VNC Fence payload read failed: {error}"))?;
    Ok(VncServerFence { flags, payload })
}

pub(super) fn client_fence_response_message(fence: &VncServerFence) -> Option<Vec<u8>> {
    if fence.flags & VNC_FENCE_FLAG_REQUEST == 0 {
        return None;
    }
    let flags = fence.flags & VNC_FENCE_SUPPORTED_RESPONSE_FLAGS;
    let mut message = Vec::with_capacity(9 + fence.payload.len());
    message.push(VNC_CLIENT_FENCE_MESSAGE_TYPE);
    message.extend_from_slice(&[0, 0, 0]);
    push_be_u32(&mut message, flags);
    message.push(fence.payload.len() as u8);
    message.extend_from_slice(&fence.payload);
    Some(message)
}

pub(super) fn client_fence_request_message(payload: &[u8]) -> Vec<u8> {
    debug_assert!(payload.len() <= VNC_FENCE_MAX_PAYLOAD_BYTES);
    let len = payload.len().min(VNC_FENCE_MAX_PAYLOAD_BYTES);
    let mut message = Vec::with_capacity(9 + len);
    message.push(VNC_CLIENT_FENCE_MESSAGE_TYPE);
    message.extend_from_slice(&[0, 0, 0]);
    push_be_u32(&mut message, VNC_FENCE_FLAG_REQUEST);
    message.push(len as u8);
    message.extend_from_slice(&payload[..len]);
    message
}

const VNC_ADAPTIVE_PROBE_PREFIX: [u8; 4] = *b"OXTQ";
const VNC_ADAPTIVE_PROBE_INTERVAL: Duration = Duration::from_secs(3);
const VNC_ADAPTIVE_PROBE_TIMEOUT: Duration = Duration::from_secs(6);
const VNC_ADAPTIVE_UPGRADE_COOLDOWN: Duration = Duration::from_secs(8);
const VNC_ADAPTIVE_MODERATE_RTT_MS: f64 = 180.0;
const VNC_ADAPTIVE_SEVERE_RTT_MS: f64 = 350.0;
const VNC_ADAPTIVE_RECOVER_TO_BASE_RTT_MS: f64 = 100.0;
const VNC_ADAPTIVE_RECOVER_TO_MODERATE_RTT_MS: f64 = 220.0;
pub(super) const VNC_ADAPTIVE_BACKPRESSURE_QUEUE_DEPTH: usize = 4;

/// One-second receive windows. FPS counts pixel-bearing RFB updates, not
/// presentations. Never treat a quiet incremental request as a ping.
pub(super) struct ReceiveWindow {
    since: Instant,
    frames: u32,
    busy: Duration,
    waiting: Duration,
    response: Option<Duration>,
    responses: u32,
    request: Option<Instant>,
    encoding: Option<(i32, bool)>,
    area: u64,
    report: bool,
    idle: bool,
}

impl ReceiveWindow {
    pub(super) fn new() -> Self {
        Self {
            since: Instant::now(),
            frames: 0,
            busy: Duration::ZERO,
            waiting: Duration::ZERO,
            response: None,
            responses: 0,
            request: None,
            encoding: None,
            area: 0,
            idle: false,
            report: std::env::var("OXIDETERM_VNC_PERFORMANCE_V1").as_deref() == Ok("1"),
        }
    }

    pub(super) fn requested(&mut self) {
        self.request = Some(Instant::now());
    }

    pub(super) fn arrived(&mut self, received: Instant, polling: bool) {
        let Some(sent) = self.request.take().filter(|_| polling) else {
            return;
        };
        if let Some(delta) = received.checked_duration_since(sent)
            && !delta.is_zero()
            && delta < Duration::from_secs(1)
        {
            self.responses += 1;
            self.response = Some(self.response.map_or(delta, |best| best.min(delta)));
        }
    }

    pub(super) fn decoded(
        &mut self,
        dominant: Option<(u64, i32, bool)>,
        elapsed: Duration,
        waited: Duration,
    ) {
        if let Some((area, encoding, jpeg)) = dominant {
            self.frames += 1;
            if area >= self.area {
                self.area = area;
                self.encoding = Some((encoding, jpeg));
            }
            self.busy += elapsed.saturating_sub(waited);
            self.waiting += waited;
        }
    }

    pub(super) fn remaining(&self) -> Option<Duration> {
        (!self.idle).then(|| Duration::from_secs(1).saturating_sub(self.since.elapsed()))
    }

    pub(super) fn resume(&mut self) {
        if self.idle {
            self.since = Instant::now();
            self.request = None;
            self.idle = false;
        }
    }

    pub(super) fn sample(
        &mut self,
        network: &network::NetworkReader,
        writer: &SharedEventWriter,
        adaptive: &mut VncAdaptiveQuality,
        continuous: bool,
    ) -> Option<Vec<u8>> {
        let now = Instant::now();
        let elapsed = now.duration_since(self.since);
        if elapsed < Duration::from_secs(1) {
            return None;
        }
        self.since = now;
        self.area = 0;
        let seconds = elapsed.as_secs_f64();
        let rate = (network.take_bytes() as f64 / seconds).round() as u64;
        let frames = std::mem::take(&mut self.frames);
        let busy = std::mem::take(&mut self.busy).as_secs_f64() / seconds;
        let waiting = std::mem::take(&mut self.waiting).as_secs_f64() / seconds;
        let responses = std::mem::take(&mut self.responses);
        let response = self
            .response
            .take()
            .filter(|_| frames >= 2 && responses >= 2 && !continuous);
        let fence = adaptive
            .last_fence
            .filter(|(at, _)| now.duration_since(*at) < VNC_ADAPTIVE_PROBE_TIMEOUT);
        let delay = fence.map(|(_, rtt)| rtt).or(response);
        let fps = (f64::from(frames) / seconds).round() as u32;
        let quiet = rate == 0 && frames == 0 && delay.is_none();
        // Park both workers after the final zero sample. A dropped status
        // gets another opportunity even when the server remains quiet.
        self.idle = quiet;
        if self.report
            && let Some((encoding, jpeg)) = self.encoding
        {
            let line = serde_json::json!({
                "type":"vncPerformance",
                "stats":{"encoding":encoding,"jpeg":jpeg,"fps":fps,"bytesPerSecond":rate,
                    "rttMs":delay.map(|d| d.as_millis().min(u128::from(u32::MAX)) as u32),
                    "estimated":fence.is_none() && response.is_some(),
                    "continuous":continuous,"apple":adaptive.base.apple}
            });
            if let Ok(bytes) = serde_json::to_vec(&line) {
                self.idle = writer.try_statistics(bytes) && quiet;
            }
        }
        let pressured = std::mem::take(&mut adaptive.backlogged);
        if frames == 0 {
            adaptive.candidate = None;
            return None;
        }
        let slow = delay.is_some_and(|d| d.as_secs_f64() * 1000.0 >= VNC_ADAPTIVE_MODERATE_RTT_MS)
            && (fence.is_some() || rate >= 32_768);
        // Throughput is delivered bytes, not an estimate of link capacity.
        // Require active body waits or latency before trading fidelity for bandwidth.
        let policy = if busy >= 0.70 && waiting < 0.20 && !slow && rate >= 1_000_000 {
            EncodingPolicy::Decode
        } else if pressured || slow || (waiting > 0.45 && fps < 25 && rate >= 32_768) {
            EncodingPolicy::Bandwidth
        } else {
            EncodingPolicy::Normal
        };
        adaptive.observe_window(policy, now)
    }
}

/// Dynamically adjusts VNC Tight quality/compression via `SetEncodings` using
/// Fence RTT probes and local event-queue backpressure, bounded by the user's
/// configured preferences as the upper ceiling.
#[derive(Clone, Debug)]
pub(super) struct VncAdaptiveQuality {
    base: VncEncodingPreferences,
    h264_available: bool,
    tier: u8,
    fence_supported: bool,
    next_probe_id: u32,
    in_flight_probe: Option<(u32, Instant)>,
    last_probe_sent: Option<Instant>,
    last_fence: Option<(Instant, Duration)>,
    policy: EncodingPolicy,
    candidate: Option<EncodingPolicy>,
    last_policy_change: Option<Instant>,
    backlogged: bool,
    last_tier_change: Option<Instant>,
    ewma_rtt_ms: Option<f64>,
    consecutive_high: u8,
    consecutive_low: u8,
}

impl VncAdaptiveQuality {
    pub(super) fn new(base: VncEncodingPreferences, h264_available: bool) -> Self {
        Self {
            base,
            h264_available,
            tier: 0,
            fence_supported: false,
            next_probe_id: 1,
            in_flight_probe: None,
            last_probe_sent: None,
            last_fence: None,
            policy: EncodingPolicy::Normal,
            candidate: None,
            last_policy_change: None,
            backlogged: false,
            last_tier_change: None,
            ewma_rtt_ms: None,
            consecutive_high: 0,
            consecutive_low: 0,
        }
    }

    fn observe_window(&mut self, policy: EncodingPolicy, now: Instant) -> Option<Vec<u8>> {
        if policy == self.policy {
            self.candidate = None;
            return None;
        }
        if self.candidate.replace(policy) != Some(policy)
            || self
                .last_policy_change
                .is_some_and(|t| now.duration_since(t) < VNC_ADAPTIVE_UPGRADE_COOLDOWN)
        {
            return None;
        }
        let previous = self.current_preferences();
        self.policy = policy;
        self.last_policy_change = Some(now);
        self.candidate = None;
        let next = self.current_preferences();
        (next != previous).then(|| set_encodings_message(next, self.h264_available))
    }

    pub(super) fn current_preferences(&self) -> VncEncodingPreferences {
        let tier = self
            .tier
            .max(u8::from(self.policy == EncodingPolicy::Bandwidth));
        match tier {
            0 if self.policy == EncodingPolicy::Decode => VncEncodingPreferences {
                policy: EncodingPolicy::Decode,
                ..self.base
            },
            0 => self.base,
            1 => VncEncodingPreferences {
                policy: EncodingPolicy::Bandwidth,
                image_quality_level: self.base.image_quality_level.min(4),
                compression_level: self.base.compression_level.max(7),
                ..self.base
            },
            _ => VncEncodingPreferences {
                policy: EncodingPolicy::Bandwidth,
                image_quality_level: self.base.image_quality_level.min(1),
                compression_level: 9,
                ..self.base
            },
        }
    }

    pub(super) fn observe_server_event(
        &mut self,
        event: &VncServerEvent,
        now: Instant,
        queue_depth: usize,
    ) -> (Option<VncEncodingPreferences>, Vec<Vec<u8>>) {
        let mut messages = Vec::new();
        let mut updated_prefs = None;
        self.observe_event_recursive(event, now, &mut updated_prefs, &mut messages);

        self.backlogged |= queue_depth >= VNC_ADAPTIVE_BACKPRESSURE_QUEUE_DEPTH;
        // Missing probes are not measurements. Let passive samples take over.
        if let Some((_, sent_at)) = self.in_flight_probe
            && now.saturating_duration_since(sent_at) >= VNC_ADAPTIVE_PROBE_TIMEOUT
        {
            let previous = self.current_preferences();
            self.in_flight_probe = None;
            self.last_fence = None;
            self.ewma_rtt_ms = None;
            self.tier = 0;
            self.consecutive_high = 0;
            self.consecutive_low = 0;
            let prefs = self.current_preferences();
            if prefs != previous {
                updated_prefs = Some(prefs);
                messages.push(set_encodings_message(prefs, self.h264_available));
            }
        }

        // Send periodic Fence RTT probes only after the server has proven Fence support.
        if self.fence_supported
            && self.in_flight_probe.is_none()
            && self.last_probe_sent.is_none_or(|last| {
                now.saturating_duration_since(last) >= VNC_ADAPTIVE_PROBE_INTERVAL
            })
        {
            let probe_id = self.next_probe_id;
            self.next_probe_id = self.next_probe_id.wrapping_add(1).max(1);
            let mut payload = [0u8; 8];
            payload[..4].copy_from_slice(&VNC_ADAPTIVE_PROBE_PREFIX);
            payload[4..8].copy_from_slice(&probe_id.to_be_bytes());
            self.in_flight_probe = Some((probe_id, now));
            self.last_probe_sent = Some(now);
            messages.push(client_fence_request_message(&payload));
        }

        (updated_prefs, messages)
    }

    fn observe_event_recursive(
        &mut self,
        event: &VncServerEvent,
        now: Instant,
        updated_prefs: &mut Option<VncEncodingPreferences>,
        messages: &mut Vec<Vec<u8>>,
    ) {
        match event {
            VncServerEvent::ServerFence(fence) => {
                self.fence_supported = true;
                if fence.flags & VNC_FENCE_FLAG_REQUEST == 0
                    && fence.payload.len() == 8
                    && fence.payload[..4] == VNC_ADAPTIVE_PROBE_PREFIX
                {
                    let token = u32::from_be_bytes([
                        fence.payload[4],
                        fence.payload[5],
                        fence.payload[6],
                        fence.payload[7],
                    ]);
                    if let Some((expected, sent_at)) = self.in_flight_probe
                        && expected == token
                    {
                        self.in_flight_probe = None;
                        let elapsed = now.saturating_duration_since(sent_at);
                        self.last_fence = Some((now, elapsed));
                        let rtt_ms = elapsed.as_secs_f64() * 1000.0;
                        if let Some((prefs, msg)) = self.record_rtt_ms(rtt_ms, now) {
                            *updated_prefs = Some(prefs);
                            messages.push(msg);
                        }
                    }
                }
            }
            VncServerEvent::Batch(events) => {
                for item in events {
                    self.observe_event_recursive(item, now, updated_prefs, messages);
                }
            }
            _ => {}
        }
    }

    fn record_rtt_ms(
        &mut self,
        sample_ms: f64,
        now: Instant,
    ) -> Option<(VncEncodingPreferences, Vec<u8>)> {
        let ewma = match self.ewma_rtt_ms {
            Some(prev) => prev * 0.6 + sample_ms * 0.4,
            None => sample_ms,
        };
        self.ewma_rtt_ms = Some(ewma);

        let target_tier = if ewma >= VNC_ADAPTIVE_SEVERE_RTT_MS {
            self.consecutive_high = self.consecutive_high.saturating_add(1);
            self.consecutive_low = 0;
            if self.consecutive_high >= 2 {
                2
            } else {
                self.tier.max(1)
            }
        } else if ewma >= VNC_ADAPTIVE_MODERATE_RTT_MS {
            self.consecutive_high = self.consecutive_high.saturating_add(1);
            self.consecutive_low = 0;
            if self.consecutive_high >= 2 {
                self.tier.max(1)
            } else {
                self.tier
            }
        } else {
            self.consecutive_high = 0;
            self.consecutive_low = self.consecutive_low.saturating_add(1);
            let cooldown_elapsed = self.last_tier_change.is_none_or(|last| {
                now.saturating_duration_since(last) >= VNC_ADAPTIVE_UPGRADE_COOLDOWN
            });
            if cooldown_elapsed && self.consecutive_low >= 2 {
                match self.tier {
                    2 if ewma <= VNC_ADAPTIVE_RECOVER_TO_MODERATE_RTT_MS => 1,
                    1 if ewma <= VNC_ADAPTIVE_RECOVER_TO_BASE_RTT_MS => 0,
                    other => other,
                }
            } else {
                self.tier
            }
        };

        if target_tier == self.tier {
            return None;
        }
        let previous = self.current_preferences();
        self.tier = target_tier;
        self.last_tier_change = Some(now);
        self.consecutive_high = 0;
        self.consecutive_low = 0;
        let next = self.current_preferences();
        if next == previous {
            return None;
        }
        Some((next, set_encodings_message(next, self.h264_available)))
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) struct VncContinuousUpdatesState {
    supported: bool,
    active: bool,
}

impl VncContinuousUpdatesState {
    pub(super) fn observe_end_of_continuous_updates(&mut self) -> VncContinuousUpdatesAction {
        if !self.supported {
            self.supported = true;
            self.active = true;
            VncContinuousUpdatesAction::Enable
        } else if self.active {
            // An unsolicited end after enable means the server left continuous
            // mode, so resume ordinary incremental polling.
            self.active = false;
            VncContinuousUpdatesAction::ResumePolling
        } else {
            VncContinuousUpdatesAction::ResumePolling
        }
    }

    pub(super) fn is_active(self) -> bool {
        self.active
    }

    fn disable(&mut self) -> bool {
        std::mem::take(&mut self.active)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum VncContinuousUpdatesAction {
    Enable,
    ResumePolling,
}

pub(super) fn enable_continuous_updates_message(enable: bool, width: u16, height: u16) -> Vec<u8> {
    let mut message = Vec::with_capacity(10);
    message.push(VNC_ENABLE_CONTINUOUS_UPDATES_MESSAGE_TYPE);
    message.push(u8::from(enable));
    push_be_u16(&mut message, 0);
    push_be_u16(&mut message, 0);
    push_be_u16(&mut message, width);
    push_be_u16(&mut message, height);
    message
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) struct VncPerformanceState {
    continuous_updates: VncContinuousUpdatesState,
}

impl VncPerformanceState {
    /// Produces ordered client control messages for one fully decoded server
    /// event. The network pump writes them in the same FIFO as input and polling.
    pub(super) fn observe_server_event(
        &mut self,
        event: &VncServerEvent,
        width: u16,
        height: u16,
    ) -> Vec<Vec<u8>> {
        let mut messages = Vec::new();
        self.collect_control_messages(event, width, height, &mut messages);
        messages
    }

    fn collect_control_messages(
        &mut self,
        event: &VncServerEvent,
        width: u16,
        height: u16,
        messages: &mut Vec<Vec<u8>>,
    ) {
        match event {
            VncServerEvent::ServerFence(fence) => {
                if let Some(response) = client_fence_response_message(fence) {
                    messages.push(response);
                }
            }
            VncServerEvent::EndOfContinuousUpdates => {
                if self.continuous_updates.observe_end_of_continuous_updates()
                    == VncContinuousUpdatesAction::Enable
                {
                    messages.push(enable_continuous_updates_message(true, width, height));
                }
            }
            VncServerEvent::Batch(events) => {
                for event in events {
                    self.collect_control_messages(event, width, height, messages);
                }
            }
            _ => {}
        }
    }

    pub(super) fn continuous_updates_active(&self) -> bool {
        self.continuous_updates.is_active()
    }

    pub(super) fn framebuffer_resized_message(&self, width: u16, height: u16) -> Option<Vec<u8>> {
        // Re-sending EnableContinuousUpdates changes the active update region
        // without briefly falling back to request/response polling.
        self.continuous_updates_active()
            .then(|| enable_continuous_updates_message(true, width, height))
    }

    pub(super) fn disable_continuous_updates_message(
        &mut self,
        width: u16,
        height: u16,
    ) -> Option<Vec<u8>> {
        self.continuous_updates
            .disable()
            .then(|| enable_continuous_updates_message(false, width, height))
    }
}

#[cfg(test)]
pub(super) const TEST_VNC_FENCE_FLAG_REQUEST: u32 = VNC_FENCE_FLAG_REQUEST;
#[cfg(test)]
pub(super) const TEST_VNC_FENCE_FLAG_SYNC_NEXT: u32 = VNC_FENCE_FLAG_SYNC_NEXT;

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use flate2::{Compress, Compression, FlushCompress};
    use image::{ExtendedColorType, codecs::jpeg::JpegEncoder};

    use super::*;

    fn rect(width: u16, height: u16) -> RfbRect {
        RfbRect {
            x: 0,
            y: 0,
            width,
            height,
        }
    }

    fn compact_length(value: usize) -> Vec<u8> {
        let mut bytes = vec![(value & 0x7f) as u8];
        if value > 0x7f {
            bytes[0] |= 0x80;
            bytes.push(((value >> 7) & 0x7f) as u8);
        }
        if value > 0x3fff {
            bytes[1] |= 0x80;
            bytes.push((value >> 14) as u8);
        }
        bytes
    }

    fn tight_zlib_payload(compressor: &mut Compress, control: u8, filtered: &[u8]) -> Vec<u8> {
        let mut compressed = Vec::with_capacity(128);
        compressor
            .compress_vec(filtered, &mut compressed, FlushCompress::Sync)
            .unwrap();
        let mut payload = vec![control];
        payload.extend(compact_length(compressed.len()));
        payload.extend(compressed);
        payload
    }

    #[test]
    fn tight_compact_length_reads_all_protocol_widths() {
        assert_eq!(
            read_tight_compact_length(&mut Cursor::new(compact_length(100))).unwrap(),
            100
        );
        assert_eq!(
            read_tight_compact_length(&mut Cursor::new(compact_length(10_000))).unwrap(),
            10_000
        );
        assert_eq!(
            read_tight_compact_length(&mut Cursor::new(compact_length(1_000_000))).unwrap(),
            1_000_000
        );
    }

    #[test]
    fn tight_fill_converts_rgb_to_opaque_bgra() {
        let tight = read_tight_rect(
            &mut Cursor::new([VNC_TIGHT_FILL << 4, 0x10, 0x20, 0x30]),
            rect(2, 1),
            &mut VncTightState::default(),
        )
        .unwrap();

        assert_eq!(tight.fill, Some([0x30, 0x20, 0x10, 0xff]));
        assert!(tight.bgra.is_empty());
        assert!(!tight.used_jpeg);
    }

    #[test]
    fn tight_copy_filter_accepts_small_uncompressed_payload() {
        let tight = read_tight_rect(
            &mut Cursor::new([0, 0x11, 0x22, 0x33]),
            rect(1, 1),
            &mut VncTightState::default(),
        )
        .unwrap();

        assert_eq!(tight.bgra, vec![0x33, 0x22, 0x11, 0xff]);
    }

    #[test]
    fn tight_copy_filter_inflates_a_persistent_zlib_segment() {
        let first_rgb = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12];
        let second_rgb = [12, 11, 10, 9, 8, 7, 6, 5, 4, 3, 2, 1];
        let mut compressor = Compress::new(Compression::default(), true);
        let first_payload = tight_zlib_payload(&mut compressor, 1, &first_rgb);
        let second_payload = tight_zlib_payload(&mut compressor, 0, &second_rgb);
        let mut state = VncTightState::default();

        let first =
            read_tight_rect(&mut Cursor::new(first_payload), rect(2, 2), &mut state).unwrap();
        let second =
            read_tight_rect(&mut Cursor::new(second_payload), rect(2, 2), &mut state).unwrap();

        assert_eq!(
            first.bgra,
            vec![
                3, 2, 1, 0xff, 6, 5, 4, 0xff, 9, 8, 7, 0xff, 12, 11, 10, 0xff
            ]
        );
        assert_eq!(
            second.bgra,
            vec![
                10, 11, 12, 0xff, 7, 8, 9, 0xff, 4, 5, 6, 0xff, 1, 2, 3, 0xff
            ]
        );
    }

    #[test]
    fn tight_two_color_palette_uses_row_aligned_bits() {
        let payload = [
            VNC_TIGHT_EXPLICIT_FILTER << 4,
            VNC_TIGHT_FILTER_PALETTE,
            1,
            0x10,
            0x20,
            0x30,
            0x40,
            0x50,
            0x60,
            0b0100_0000,
        ];
        let tight = read_tight_rect(
            &mut Cursor::new(payload),
            rect(2, 1),
            &mut VncTightState::default(),
        )
        .unwrap();

        assert_eq!(
            tight.bgra,
            vec![0x30, 0x20, 0x10, 0xff, 0x60, 0x50, 0x40, 0xff]
        );
    }

    #[test]
    fn tight_gradient_reconstructs_neighbor_predictions() {
        let payload = [
            VNC_TIGHT_EXPLICIT_FILTER << 4,
            VNC_TIGHT_FILTER_GRADIENT,
            10,
            20,
            30,
            5,
            5,
            5,
        ];
        let tight = read_tight_rect(
            &mut Cursor::new(payload),
            rect(2, 1),
            &mut VncTightState::default(),
        )
        .unwrap();

        assert_eq!(tight.bgra, vec![30, 20, 10, 0xff, 35, 25, 15, 0xff]);
    }

    #[test]
    fn tight_jpeg_decodes_to_rectangle_dimensions() {
        let mut jpeg = Vec::new();
        JpegEncoder::new_with_quality(&mut jpeg, 100)
            .encode(&[220, 30, 10, 10, 200, 40], 2, 1, ExtendedColorType::Rgb8)
            .unwrap();
        let mut payload = vec![VNC_TIGHT_JPEG << 4];
        payload.extend(compact_length(jpeg.len()));
        payload.extend(jpeg);

        let tight = read_tight_rect(
            &mut Cursor::new(payload),
            rect(2, 1),
            &mut VncTightState::default(),
        )
        .unwrap();

        assert_eq!(tight.bgra.len(), 8);
        assert!(tight.used_jpeg);
        assert_eq!(tight.bgra[3], 0xff);
        assert_eq!(tight.bgra[7], 0xff);
    }

    #[test]
    fn tight_jpeg_rejects_dimensions_outside_the_rectangle() {
        let mut jpeg = Vec::new();
        JpegEncoder::new_with_quality(&mut jpeg, 90)
            .encode(&[0; 12], 2, 2, ExtendedColorType::Rgb8)
            .unwrap();
        let mut payload = vec![VNC_TIGHT_JPEG << 4];
        payload.extend(compact_length(jpeg.len()));
        payload.extend(jpeg);

        assert!(
            read_tight_rect(
                &mut Cursor::new(payload),
                rect(1, 1),
                &mut VncTightState::default(),
            )
            .unwrap_err()
            .contains("decode failed")
        );
    }

    #[test]
    fn fence_request_response_clears_request_and_unsupported_flags() {
        let fence = VncServerFence {
            flags: TEST_VNC_FENCE_FLAG_REQUEST
                | VNC_FENCE_FLAG_BLOCK_BEFORE
                | TEST_VNC_FENCE_FLAG_SYNC_NEXT,
            payload: b"token".to_vec(),
        };

        let response = client_fence_response_message(&fence).unwrap();

        assert_eq!(response[0], VNC_CLIENT_FENCE_MESSAGE_TYPE);
        assert_eq!(be_u32(&response[4..8]), VNC_FENCE_FLAG_BLOCK_BEFORE);
        assert_eq!(&response[9..], b"token");
    }

    #[test]
    fn fence_rejects_payloads_beyond_the_protocol_limit() {
        let mut payload = vec![0; 7];
        payload.push(65);

        assert!(
            read_server_fence(&mut Cursor::new(payload))
                .unwrap_err()
                .contains("64-byte")
        );
    }

    #[test]
    fn performance_state_replies_to_fence_before_future_reads() {
        let event = VncServerEvent::ServerFence(VncServerFence {
            flags: TEST_VNC_FENCE_FLAG_REQUEST | VNC_FENCE_FLAG_BLOCK_AFTER,
            payload: b"ordered".to_vec(),
        });
        let mut state = VncPerformanceState::default();

        let messages = state.observe_server_event(&event, 800, 600);

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0][0], VNC_CLIENT_FENCE_MESSAGE_TYPE);
        assert_eq!(&messages[0][9..], b"ordered");
    }

    #[test]
    fn performance_state_stops_polling_only_after_server_confirmation() {
        let mut state = VncPerformanceState::default();
        assert!(!state.continuous_updates_active());

        let messages =
            state.observe_server_event(&VncServerEvent::EndOfContinuousUpdates, 800, 600);

        assert_eq!(messages, vec![vec![150, 1, 0, 0, 0, 0, 3, 32, 2, 88]]);
        assert!(state.continuous_updates_active());

        assert!(
            state
                .observe_server_event(&VncServerEvent::EndOfContinuousUpdates, 800, 600)
                .is_empty()
        );
        assert!(!state.continuous_updates_active());
    }

    #[test]
    fn performance_state_emits_disable_only_while_continuous_updates_are_active() {
        let mut state = VncPerformanceState::default();
        state.observe_server_event(&VncServerEvent::EndOfContinuousUpdates, 800, 600);

        assert_eq!(
            state.disable_continuous_updates_message(800, 600),
            Some(enable_continuous_updates_message(false, 800, 600))
        );
        assert_eq!(state.disable_continuous_updates_message(800, 600), None);
    }

    #[test]
    fn server_observations_promote_a_cumulative_capability_snapshot() {
        let capabilities = Arc::new(Mutex::new(NegotiatedCapabilities::default()));
        let event = VncServerEvent::Batch(vec![
            VncServerEvent::ObservedCapability(VncObservedCapability::Tight),
            VncServerEvent::ObservedCapability(VncObservedCapability::Jpeg),
            VncServerEvent::ObservedCapability(VncObservedCapability::LastRect),
        ]);

        let update = observe_vnc_performance_capabilities(&event, &capabilities)
            .unwrap()
            .unwrap();
        let RemoteDesktopHelperEvent::CapabilitiesNegotiated { capabilities } = update else {
            panic!("expected capability update");
        };
        assert_eq!(capabilities.tight, NegotiatedCapabilityStatus::Supported);
        assert_eq!(capabilities.jpeg, NegotiatedCapabilityStatus::Supported);
        assert_eq!(
            capabilities.last_rect,
            NegotiatedCapabilityStatus::Supported
        );
        assert_eq!(capabilities.h264, NegotiatedCapabilityStatus::Unknown);
    }

    #[test]
    fn server_observation_does_not_overwrite_explicit_rejection() {
        let capabilities = Arc::new(Mutex::new(NegotiatedCapabilities {
            h264: NegotiatedCapabilityStatus::Unsupported,
            ..NegotiatedCapabilities::default()
        }));
        let event = VncServerEvent::ObservedCapability(VncObservedCapability::H264);

        assert!(
            observe_vnc_performance_capabilities(&event, &capabilities)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            capabilities.lock().unwrap().h264,
            NegotiatedCapabilityStatus::Unsupported
        );
    }

    #[test]
    fn server_control_messages_prove_fence_and_continuous_updates() {
        let capabilities = Arc::new(Mutex::new(NegotiatedCapabilities::default()));
        let event = VncServerEvent::Batch(vec![
            VncServerEvent::ServerFence(VncServerFence {
                flags: 0,
                payload: Vec::new(),
            }),
            VncServerEvent::EndOfContinuousUpdates,
        ]);

        observe_vnc_performance_capabilities(&event, &capabilities)
            .unwrap()
            .unwrap();
        let capabilities = capabilities.lock().unwrap();
        assert_eq!(capabilities.fence, NegotiatedCapabilityStatus::Supported);
        assert_eq!(
            capabilities.continuous_updates,
            NegotiatedCapabilityStatus::Supported
        );
    }

    #[test]
    fn adaptive_quality_probes_after_fence_degrades_on_high_rtt_and_recovers() {
        use oxideterm_remote_desktop::{
            RemoteDesktopVncCompression, RemoteDesktopVncImageQuality, RemoteDesktopVncOptions,
        };
        let base = VncEncodingPreferences::from_options(RemoteDesktopVncOptions {
            image_quality: RemoteDesktopVncImageQuality::BestQuality,
            compression: RemoteDesktopVncCompression::Low,
            ..Default::default()
        });
        let mut adaptive = VncAdaptiveQuality::new(base, false);
        let t0 = Instant::now();

        // Before server proves Fence, no probe is sent.
        let (prefs, msgs) =
            adaptive.observe_server_event(&VncServerEvent::Batch(Vec::new()), t0, 0);
        assert!(prefs.is_none());
        assert!(msgs.is_empty());

        // Server proves Fence -> first probe is emitted.
        let (prefs, msgs) = adaptive.observe_server_event(
            &VncServerEvent::ServerFence(VncServerFence {
                flags: 0,
                payload: Vec::new(),
            }),
            t0,
            0,
        );
        assert!(prefs.is_none());
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0][0], VNC_CLIENT_FENCE_MESSAGE_TYPE);
        let probe_payload = msgs[0][9..].to_vec();

        // First high-RTT reply (250ms) warms EWMA without thrashing yet; second triggers Tier 1 downgrade.
        let t1 = t0 + Duration::from_millis(250);
        let (prefs, _) = adaptive.observe_server_event(
            &VncServerEvent::ServerFence(VncServerFence {
                flags: 0,
                payload: probe_payload,
            }),
            t1,
            0,
        );
        assert!(prefs.is_none());

        let t2 = t1 + VNC_ADAPTIVE_PROBE_INTERVAL;
        let (_, msgs) = adaptive.observe_server_event(&VncServerEvent::Batch(Vec::new()), t2, 0);
        let probe2 = msgs[0][9..].to_vec();
        let t3 = t2 + Duration::from_millis(250);
        let (prefs, msgs) = adaptive.observe_server_event(
            &VncServerEvent::ServerFence(VncServerFence {
                flags: 0,
                payload: probe2,
            }),
            t3,
            0,
        );
        let downgraded = prefs.expect("expected quality downgrade on sustained high RTT");
        assert!(downgraded.image_quality_level < base.image_quality_level);
        assert!(downgraded.compression_level > base.compression_level);
        assert_eq!(msgs[0][0], 2); // SetEncodings

        // After cooldown and sustained low RTT, recovers back to base preferences.
        let mut now = t3 + VNC_ADAPTIVE_UPGRADE_COOLDOWN;
        let mut recovered = None;
        for _ in 0..6 {
            let (_, probe_msgs) =
                adaptive.observe_server_event(&VncServerEvent::Batch(Vec::new()), now, 0);
            let token = probe_msgs
                .iter()
                .find(|m| m[0] == VNC_CLIENT_FENCE_MESSAGE_TYPE)
                .expect("expected Fence probe")[9..]
                .to_vec();
            now += Duration::from_millis(20);
            let (prefs, _) = adaptive.observe_server_event(
                &VncServerEvent::ServerFence(VncServerFence {
                    flags: 0,
                    payload: token,
                }),
                now,
                0,
            );
            if prefs.is_some() {
                recovered = prefs;
                break;
            }
            now += VNC_ADAPTIVE_PROBE_INTERVAL;
        }
        assert_eq!(recovered, Some(base));
    }
}
