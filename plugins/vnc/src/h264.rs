// Copyright (C) 2026 AnalyseDeCircuit
// SPDX-License-Identifier: GPL-3.0-only

use std::{collections::HashMap, path::Path};

use openh264::{
    OpenH264API,
    decoder::{Decoder, DecoderConfig},
    formats::YUVSource,
};

use super::*;

pub(super) const OPENH264_LIBRARY_PATH_ENV: &str = "OXIDETERM_OPENH264_LIBRARY";
const OPEN_H264_RESET_CONTEXT: u32 = 1 << 0;
const OPEN_H264_RESET_ALL_CONTEXTS: u32 = 1 << 1;
const MAX_OPEN_H264_CONTEXTS: usize = 64;
const MAX_OPEN_H264_PAYLOAD_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug, Eq, PartialEq)]
pub(super) struct DecodedH264Frame {
    pub(super) rgba: Vec<u8>,
    pub(super) width: usize,
    pub(super) height: usize,
}

pub(super) trait VncH264Decoder: Send {
    fn decode(&mut self, rect: RfbRect, bitstream: &[u8])
    -> Result<Option<VncServerEvent>, String>;
}

struct ManagedFactory(oxideterm_video_decoder::Session);
struct ManagedRectangle(oxideterm_video_decoder::Stream);

impl VncH264DecoderFactory for ManagedFactory {
    fn create(&mut self) -> Result<Box<dyn VncH264Decoder>, String> {
        use oxideterm_video_decoder::{Codec, Stream};
        let stream =
            Stream::new(&self.0, Codec::H264, || {}).map_err(|_| "VNC video worker unavailable")?;
        Ok(Box::new(ManagedRectangle(stream)))
    }
}

impl VncH264Decoder for ManagedRectangle {
    fn decode(&mut self, rect: RfbRect, data: &[u8]) -> Result<Option<VncServerEvent>, String> {
        use oxideterm_video_decoder::{Error, Output};
        let (w, h) = (usize::from(rect.width), usize::from(rect.height));
        rect_byte_len(rect)?;
        match self.0.decode(data, w, h) {
            Ok(Output::Surface(p)) if p.width >= w && p.height >= h => {
                Ok(Some(VncServerEvent::Video(rect, p)))
            }
            Ok(Output::Picture(frame)) => frame
                .packed(w, h, true)
                .map(|pixels| Some(VncServerEvent::OpaqueImage(rect, pixels)))
                .map_err(|_| "Invalid decoded VNC rectangle".into()),
            Ok(Output::Pending) | Err(Error::AwaitingKeyframe) => Ok(None),
            _ => Err("VNC H.264 decode failed".into()),
        }
    }
}

pub(super) trait VncH264DecoderFactory: Send {
    fn create(&mut self) -> Result<Box<dyn VncH264Decoder>, String>;
}

struct OpenH264RectangleDecoder {
    decoder: Decoder,
}

impl OpenH264RectangleDecoder {
    fn from_library_path(path: &Path) -> Result<Self, String> {
        let api = OpenH264API::from_blob_path(path)
            .map_err(|error| format!("OpenH264 library load failed: {error}"))?;
        let decoder = Decoder::with_api_config(api, DecoderConfig::new())
            .map_err(|error| format!("OpenH264 decoder setup failed: {error}"))?;
        Ok(Self { decoder })
    }
}

impl VncH264Decoder for OpenH264RectangleDecoder {
    fn decode(
        &mut self,
        rect: RfbRect,
        bitstream: &[u8],
    ) -> Result<Option<VncServerEvent>, String> {
        let Some(yuv) = self
            .decoder
            .decode(bitstream)
            .map_err(|error| format!("OpenH264 rectangle decode failed: {error}"))?
        else {
            return Ok(None);
        };
        let (width, height) = yuv.dimensions();
        let byte_len = width
            .checked_mul(height)
            .and_then(|pixels| pixels.checked_mul(4))
            .ok_or_else(|| "OpenH264 output dimensions overflowed.".to_string())?;
        if byte_len > MAX_VNC_FRAME_BYTES {
            return Err("OpenH264 output exceeds the helper frame limit.".to_string());
        }
        let mut rgba = vec![0; byte_len];
        yuv.write_rgba8(&mut rgba);
        h264_frame_to_bgra(
            rect,
            DecodedH264Frame {
                rgba,
                width,
                height,
            },
        )
        .map(|pixels| Some(VncServerEvent::OpaqueImage(rect, pixels)))
    }
}

struct OpenH264DecoderFactory {
    library_path: std::path::PathBuf,
    preloaded: Option<Box<dyn VncH264Decoder>>,
}

impl OpenH264DecoderFactory {
    fn from_library_path(path: &Path) -> Result<Self, String> {
        // Probe and retain the first decoder before advertising encoding 50 so
        // the advertised set always reflects a real decoder instance.
        let decoder = OpenH264RectangleDecoder::from_library_path(path)?;
        Ok(Self {
            library_path: path.to_path_buf(),
            preloaded: Some(Box::new(decoder)),
        })
    }
}

impl VncH264DecoderFactory for OpenH264DecoderFactory {
    fn create(&mut self) -> Result<Box<dyn VncH264Decoder>, String> {
        if let Some(decoder) = self.preloaded.take() {
            return Ok(decoder);
        }
        OpenH264RectangleDecoder::from_library_path(&self.library_path)
            .map(|decoder| Box::new(decoder) as Box<dyn VncH264Decoder>)
    }
}

type VncH264ContextKey = (u16, u16, u16, u16);

pub(super) struct VncH264State {
    factory: Box<dyn VncH264DecoderFactory>,
    contexts: HashMap<VncH264ContextKey, Box<dyn VncH264Decoder>>,
}

impl VncH264State {
    pub(super) fn from_env() -> Result<Option<Self>, String> {
        if let Some(session) = super::event_writer::video()
            && oxideterm_video_decoder::Stream::supported(oxideterm_video_decoder::Codec::H264)
        {
            return Ok(Some(Self::with_factory(Box::new(ManagedFactory(
                session.clone(),
            )))));
        }
        let Some(path) = std::env::var_os(OPENH264_LIBRARY_PATH_ENV) else {
            return Ok(None);
        };
        Self::from_library_path(Path::new(&path)).map(Some)
    }

    pub(super) fn from_library_path(path: &Path) -> Result<Self, String> {
        let factory = OpenH264DecoderFactory::from_library_path(path)?;
        Ok(Self::with_factory(Box::new(factory)))
    }

    pub(super) fn with_factory(factory: Box<dyn VncH264DecoderFactory>) -> Self {
        Self {
            factory,
            contexts: HashMap::new(),
        }
    }

    #[cfg(test)]
    pub(super) fn context_count(&self) -> usize {
        self.contexts.len()
    }

    pub(super) fn decode_rectangle(
        &mut self,
        reader: &mut impl Read,
        rect: RfbRect,
    ) -> Result<Option<VncServerEvent>, String> {
        let payload_len = read_be_u32(reader)
            .map_err(|error| format!("VNC Open H.264 length read failed: {error}"))?
            as usize;
        let flags = read_be_u32(reader)
            .map_err(|error| format!("VNC Open H.264 flags read failed: {error}"))?;
        if payload_len > MAX_OPEN_H264_PAYLOAD_BYTES || payload_len > MAX_VNC_FRAME_BYTES {
            return Err("VNC Open H.264 payload exceeds the helper limit.".to_string());
        }
        let payload = read_exact_vec(reader, payload_len)
            .map_err(|error| format!("VNC Open H.264 payload read failed: {error}"))?;
        self.decode_payload(rect, flags, &payload)
    }

    pub(super) fn decode_payload(
        &mut self,
        rect: RfbRect,
        flags: u32,
        payload: &[u8],
    ) -> Result<Option<VncServerEvent>, String> {
        let key = h264_context_key(rect);
        if flags & OPEN_H264_RESET_ALL_CONTEXTS != 0 {
            self.contexts.clear();
        }
        if flags & OPEN_H264_RESET_CONTEXT != 0 {
            self.contexts.remove(&key);
        }
        if payload.is_empty() {
            return Ok(None);
        }
        if rect.width == 0 || rect.height == 0 {
            return Err("VNC Open H.264 data rectangle has an empty area.".to_string());
        }

        if !self.contexts.contains_key(&key) {
            if self.contexts.len() >= MAX_OPEN_H264_CONTEXTS {
                return Err("VNC Open H.264 context count exceeds the helper limit.".to_string());
            }
            let decoder = self.factory.create()?;
            self.contexts.insert(key, decoder);
        }
        let decoder = self
            .contexts
            .get_mut(&key)
            .ok_or_else(|| "VNC Open H.264 context became unavailable.".to_string())?;
        let frame = match decoder.decode(rect, payload) {
            Ok(frame) => frame,
            Err(error) => {
                // A corrupted differential stream must not remain reusable.
                self.contexts.remove(&key);
                return Err(error);
            }
        };
        Ok(frame)
    }
}

fn h264_context_key(rect: RfbRect) -> VncH264ContextKey {
    (rect.x, rect.y, rect.width, rect.height)
}

fn h264_frame_to_bgra(rect: RfbRect, frame: DecodedH264Frame) -> Result<Vec<u8>, String> {
    let rect_width = usize::from(rect.width);
    let rect_height = usize::from(rect.height);
    if frame.width < rect_width || frame.height < rect_height {
        return Err("OpenH264 output is smaller than its VNC rectangle.".to_string());
    }
    let expected_frame_len = frame
        .width
        .checked_mul(frame.height)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| "OpenH264 output dimensions overflowed.".to_string())?;
    if frame.rgba.len() != expected_frame_len {
        return Err("OpenH264 output buffer length is invalid.".to_string());
    }
    let output_len = rect_byte_len(rect)?;
    let mut bgra = frame.rgba;
    if frame.width != rect_width {
        for row in 1..rect_height {
            let start = row * frame.width * 4;
            bgra.copy_within(start..start + rect_width * 4, row * rect_width * 4);
        }
    }
    bgra.truncate(output_len);
    oxideterm_pixels::Transform::RgbaToOpaqueBgra.apply(&mut bgra);
    Ok(bgra)
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use super::*;

    struct FakeDecoderFactory {
        create_count: Arc<AtomicUsize>,
        fail_decode: bool,
    }

    impl VncH264DecoderFactory for FakeDecoderFactory {
        fn create(&mut self) -> Result<Box<dyn VncH264Decoder>, String> {
            self.create_count.fetch_add(1, Ordering::Relaxed);
            Ok(Box::new(FakeDecoder {
                fail_decode: self.fail_decode,
            }))
        }
    }

    struct FakeDecoder {
        fail_decode: bool,
    }

    impl VncH264Decoder for FakeDecoder {
        fn decode(
            &mut self,
            rect: RfbRect,
            _bitstream: &[u8],
        ) -> Result<Option<VncServerEvent>, String> {
            if self.fail_decode {
                return Err("synthetic H.264 failure".to_string());
            }
            h264_frame_to_bgra(
                rect,
                DecodedH264Frame {
                    rgba: vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16],
                    width: 2,
                    height: 2,
                },
            )
            .map(|pixels| Some(VncServerEvent::OpaqueImage(rect, pixels)))
        }
    }

    fn rect(x: u16, y: u16) -> RfbRect {
        RfbRect {
            x,
            y,
            width: 1,
            height: 1,
        }
    }

    fn state(create_count: Arc<AtomicUsize>, fail_decode: bool) -> VncH264State {
        VncH264State::with_factory(Box::new(FakeDecoderFactory {
            create_count,
            fail_decode,
        }))
    }

    #[test]
    fn h264_contexts_are_keyed_by_rectangle_and_reused() {
        let create_count = Arc::new(AtomicUsize::new(0));
        let mut state = state(create_count.clone(), false);

        state.decode_payload(rect(0, 0), 0, &[1]).unwrap();
        state.decode_payload(rect(0, 0), 0, &[2]).unwrap();
        state.decode_payload(rect(1, 0), 0, &[3]).unwrap();

        assert_eq!(create_count.load(Ordering::Relaxed), 2);
        assert_eq!(state.context_count(), 2);
    }

    #[test]
    fn h264_reset_flags_drop_the_requested_contexts_before_decode() {
        for (flags, payload, expected_creations, expected_contexts) in [
            (OPEN_H264_RESET_CONTEXT, &[3][..], 3, 2),
            (OPEN_H264_RESET_ALL_CONTEXTS, &[4][..], 3, 1),
            (OPEN_H264_RESET_CONTEXT, &[][..], 2, 1),
        ] {
            let create_count = Arc::new(AtomicUsize::new(0));
            let mut state = state(create_count.clone(), false);
            state.decode_payload(rect(0, 0), 0, &[1]).unwrap();
            state.decode_payload(rect(1, 0), 0, &[2]).unwrap();
            let result = state.decode_payload(rect(0, 0), flags, payload).unwrap();
            assert_eq!(result.is_none(), payload.is_empty());
            assert_eq!(
                create_count.load(Ordering::Relaxed),
                expected_creations,
                "flags {flags}, payload {payload:?}"
            );
            assert_eq!(state.context_count(), expected_contexts);
        }
    }

    #[test]
    fn h264_decode_failure_discards_the_poisoned_context() {
        let create_count = Arc::new(AtomicUsize::new(0));
        let mut state = state(create_count.clone(), true);

        assert!(
            state
                .decode_payload(rect(0, 0), 0, &[1])
                .unwrap_err()
                .contains("synthetic")
        );
        assert_eq!(create_count.load(Ordering::Relaxed), 1);
        assert_eq!(state.context_count(), 0);
    }

    #[test]
    fn h264_context_count_is_bounded() {
        let create_count = Arc::new(AtomicUsize::new(0));
        let mut state = state(create_count.clone(), false);
        for x in 0..MAX_OPEN_H264_CONTEXTS as u16 {
            state.decode_payload(rect(x, 0), 0, &[1]).unwrap();
        }

        assert!(
            state
                .decode_payload(rect(MAX_OPEN_H264_CONTEXTS as u16, 0), 0, &[1])
                .unwrap_err()
                .contains("context count")
        );
        assert_eq!(create_count.load(Ordering::Relaxed), MAX_OPEN_H264_CONTEXTS);
        assert_eq!(state.context_count(), MAX_OPEN_H264_CONTEXTS);
    }

    #[test]
    fn h264_wire_payload_length_is_bounded_before_allocation() {
        let create_count = Arc::new(AtomicUsize::new(0));
        let mut state = state(create_count, false);
        let mut payload = Vec::new();
        push_be_u32(&mut payload, (MAX_OPEN_H264_PAYLOAD_BYTES as u32) + 1);
        push_be_u32(&mut payload, 0);

        assert!(
            state
                .decode_rectangle(&mut std::io::Cursor::new(payload), rect(0, 0))
                .unwrap_err()
                .contains("payload exceeds")
        );
        assert_eq!(state.context_count(), 0);
    }

    #[test]
    fn h264_managed_rectangles_crop_directly_to_bgra_after_reset() {
        use oxideterm_video_decoder::{Mode, Session};
        let mut state = VncH264State::with_factory(Box::new(ManagedFactory(Session::new(
            Mode::Software,
            |_| {},
        ))));
        let area = RfbRect {
            x: 40,
            y: 35,
            width: 127,
            height: 125,
        };
        let bytes = state
            .decode_payload(
                area,
                OPEN_H264_RESET_ALL_CONTEXTS,
                crate::event_writer::video_fixture::RED_IDR,
            )
            .unwrap()
            .unwrap();
        let VncServerEvent::OpaqueImage(actual, bytes) = bytes else {
            panic!("missing software image")
        };
        assert_eq!(actual, area);
        assert_eq!(bytes.len(), 127 * 125 * 4);
        assert!(
            bytes
                .chunks_exact(4)
                .all(|p| p[0] < 32 && p[1] < 32 && p[2] > 210 && p[3] == 255)
        );
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn h264_full_image_followed_by_overlapping_copy_preserves_the_source() {
        use oxideterm_video_decoder::{Codec, Mode, Session, Stream};
        if !Stream::hardware_supported(Codec::H264) {
            return;
        }
        let session = Session::new(Mode::PreferHardware, |_| {});
        session.enable_canvas();
        let mut state = VncH264State::with_factory(Box::new(ManagedFactory(session)));
        let full = RfbRect {
            x: 0,
            y: 0,
            width: 128,
            height: 128,
        };
        let video = state
            .decode_payload(full, 0, crate::event_writer::video_fixture::RED_IDR)
            .unwrap()
            .unwrap();
        let mut framebuffer = VncFramebuffer::new(128, 128);
        let batch = VncServerEvent::Batch(vec![
            video,
            VncServerEvent::SolidFill(rect(0, 0), [2, 3, 4, 255]),
            VncServerEvent::CopyRect {
                dst: RfbRect {
                    width: 3,
                    ..rect(1, 0)
                },
                src_x: 0,
                src_y: 0,
            },
        ]);
        framebuffer.apply_for_host(true, batch, false).unwrap();
        assert!(
            framebuffer.bgra.is_empty(),
            "GPU image was mirrored on the CPU"
        );
        framebuffer.restore_canvas().unwrap();
        assert_eq!(&framebuffer.bgra[..8], &[2, 3, 4, 255, 2, 3, 4, 255]);
        assert!(framebuffer.bgra[10] > 210 && framebuffer.bgra[8] < 32);
    }

    #[test]
    fn h264_output_is_cropped_and_converted_to_bgra() {
        let bgra = h264_frame_to_bgra(
            RfbRect {
                x: 0,
                y: 0,
                width: 1,
                height: 2,
            },
            DecodedH264Frame {
                rgba: vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16],
                width: 2,
                height: 2,
            },
        )
        .unwrap();

        assert_eq!(bgra, vec![3, 2, 1, 0xff, 11, 10, 9, 0xff]);
    }
}
