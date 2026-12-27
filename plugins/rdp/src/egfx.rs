// Copyright (C) 2026 AnalyseDeCircuit
// SPDX-License-Identifier: GPL-3.0-only

use ironrdp_egfx::{
    client::{GraphicsPipelineClient, GraphicsPipelineHandler},
    decode::{H264Decoder, OpenH264Decoder},
    pdu::{CapabilitiesV8Flags, CapabilitiesV81Flags, CapabilitySet},
};

use super::remote_rdp_helper_graphics_diagnostics_enabled;
use ironrdp_egfx::decode::{
    DecodeStatus, DecodedFrame, DecodedPicture, DecoderError, DecoderResult, Yuv420Frame,
};
use oxideterm_video_decoder::{Codec, Output, Session, Stream};
mod canvas;
pub(crate) use canvas::desktop;

// There is one active graphics pipeline per helper. The permit survives a
// decode that finishes between the select guard and attaching the waiter.
pub(super) static DECODE_WAKE: tokio::sync::Notify = tokio::sync::Notify::const_new();

struct PipelineDecoder {
    session: Session,
    stream: Option<Stream>,
}

impl PipelineDecoder {
    fn stream(&mut self) -> DecoderResult<&mut Stream> {
        if self.stream.is_none() {
            self.stream = Some(
                Stream::new(&self.session, Codec::H264, || DECODE_WAKE.notify_one())
                    .map_err(|_| DecoderError::msg("starting the video worker failed"))?,
            );
        }
        self.stream
            .as_mut()
            .ok_or_else(|| DecoderError::msg("video worker unavailable"))
    }

    fn planes(
        result: Result<Output, oxideterm_video_decoder::Error>,
    ) -> DecoderResult<Yuv420Frame> {
        let picture = match result {
            Ok(Output::Picture(p)) => p,
            Ok(Output::Surface(p)) => p
                .read()
                .map_err(|_| DecoderError::msg("EGFX readback failed"))?,
            _ => return Err(DecoderError::msg("EGFX picture unavailable")),
        };
        let (w, h) = (picture.width, picture.height);
        Yuv420Frame::new(
            w as u16,
            h as u16,
            picture.y,
            w,
            picture.u,
            picture.v,
            w.div_ceil(2),
        )
    }
}

impl H264Decoder for PipelineDecoder {
    fn decode(&mut self, data: &[u8]) -> DecoderResult<DecodedFrame> {
        Ok(Self::planes(self.stream()?.decode(data, 0, 0))?.to_rgba())
    }
    fn submit(&mut self, data: &[u8]) -> DecoderResult<DecodeStatus> {
        self.stream()?
            .submit(data, 0, 0)
            .map_err(|_| DecoderError::msg("EGFX queue full"))?;
        Ok(DecodeStatus::Pending)
    }
    fn poll_decoded(&mut self) -> Option<DecoderResult<DecodedPicture>> {
        self.stream.as_mut()?.poll().map(|result| match result {
            Ok(Output::Surface(p)) => Ok(DecodedPicture::External(std::sync::Arc::new(
                canvas::Video(p),
            ))),
            other => Self::planes(other).map(Into::into),
        })
    }
    fn submit_returns_yuv420(&self) -> bool {
        // IronRDP owns AVC444/444v2 dual-view pairing, damage and ACK order.
        true
    }
    fn reset(&mut self) {
        self.stream = None;
    }
    fn discard_pending(&mut self) {
        if let Some(stream) = self.stream.as_mut() {
            stream.discard_pending();
        }
    }
}

const OPENH264_LIBRARY_PATH_ENV: &str = "OXIDETERM_OPENH264_LIBRARY";

// ActiveStage owns surfaces, codec state, desktop composition and damage.
// Surface coordinates are not desktop coordinates. Pass only a displacement
// hint; the final desktop pixels must independently verify the operation.
pub(super) fn new_egfx_channel(
    scroll_hint: std::sync::Arc<std::sync::atomic::AtomicI32>,
) -> GraphicsPipelineClient {
    let path = std::env::var_os(OPENH264_LIBRARY_PATH_ENV);
    let session = super::event_writer::video().cloned();
    let available = session.is_some() && Stream::supported(Codec::H264);
    let make_decoder = move || -> Option<Box<dyn H264Decoder>> {
        if available && let Some(session) = session.as_ref() {
            return Some(Box::new(PipelineDecoder {
                session: session.clone(),
                stream: None,
            }));
        }
        let path = path.as_deref()?;
        OpenH264Decoder::from_library_path(std::path::Path::new(path))
            .map(|decoder| Box::new(decoder) as Box<dyn H264Decoder>)
            .map_err(|error| {
                if remote_rdp_helper_graphics_diagnostics_enabled() {
                    eprintln!("[oxideterm:rdp-helper-capabilities] OpenH264 unavailable: {error}");
                }
            })
            .ok()
    };
    let decoder = make_decoder();
    let handler = OxideTermGraphicsPipelineHandler {
        h264_available: decoder.is_some(),
        scroll_hint,
    };
    GraphicsPipelineClient::new(Box::new(handler), decoder)
        .with_h264_decoder_factory(Box::new(make_decoder))
}

struct OxideTermGraphicsPipelineHandler {
    scroll_hint: std::sync::Arc<std::sync::atomic::AtomicI32>,
    h264_available: bool,
}

impl GraphicsPipelineHandler for OxideTermGraphicsPipelineHandler {
    fn on_surface_to_surface(&mut self, pdu: &ironrdp_egfx::pdu::SurfaceToSurfacePdu) {
        if pdu.source_surface_id == pdu.destination_surface_id
            && let [dst] = pdu.destination_points.as_slice()
            && dst.x == pdu.source_rectangle.left
        {
            self.scroll_hint.store(
                i32::from(pdu.source_rectangle.top) - i32::from(dst.y),
                std::sync::atomic::Ordering::Relaxed,
            );
        }
    }

    fn capabilities(&self) -> Vec<CapabilitySet> {
        let mut capabilities = Vec::with_capacity(2);
        if self.h264_available {
            let flags = ironrdp_egfx::pdu::CapabilitiesV10Flags::SMALL_CACHE;
            capabilities.push(CapabilitySet::V10_2 { flags });
            capabilities.push(CapabilitySet::V10 { flags });
            capabilities.push(CapabilitySet::V8_1 {
                flags: CapabilitiesV81Flags::AVC420_ENABLED | CapabilitiesV81Flags::SMALL_CACHE,
            });
        }
        capabilities.push(CapabilitySet::V8 {
            flags: CapabilitiesV8Flags::SMALL_CACHE,
        });
        capabilities
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    #[test]
    fn linux_missing_media_runtime_uses_software() {
        use oxideterm_video_decoder::{Backend, Mode, State};
        use std::sync::{Arc, Mutex};

        // The loader reads its search path at process startup. Use a fresh
        // process so no other test can initialize GStreamer before the mask.
        const CHILD: &str = "OXIDETERM_TEST_MISSING_GSTREAMER";
        if std::env::var_os(CHILD).is_none() {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("libgstreamer-1.0.so.0"), []).unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .arg("linux_missing_media_runtime_uses_software")
                .env(CHILD, "1")
                .env("LD_LIBRARY_PATH", dir.path())
                .env_remove("OXIDETERM_OPENH264_LIBRARY")
                .output()
                .unwrap();
            assert!(
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
                "{output:?}"
            );
            return;
        }
        assert!(!Stream::hardware_supported(Codec::H264));
        let last = Arc::new(Mutex::new(None));
        let sink = last.clone();
        let session = Session::new(Mode::PreferHardware, move |status| {
            *sink.lock().unwrap() = Some(status);
        });
        let mut stream = Stream::new(&session, Codec::H264, || {}).unwrap();
        let packet = crate::event_writer::video_fixture::RED_IDR;
        let Output::Picture(frame) = stream.decode(packet, 128, 128).unwrap() else {
            panic!("missing software picture")
        };
        let rgba = frame.packed(128, 128, false).unwrap();
        assert!(rgba[0] > 200 && rgba[2] < 45 && rgba[3] == 255);
        let status = last.lock().unwrap().unwrap();
        assert_eq!(
            (status.backend, status.state, status.fallbacks),
            (Backend::Software, State::Unavailable, 1)
        );
    }

    #[test]
    fn asynchronous_egfx_returns_ordered_planes_after_discard() {
        use oxideterm_video_decoder::Mode;
        let session = Session::new(Mode::Software, |_| {});
        let mut decoder = PipelineDecoder {
            session,
            stream: None,
        };
        let packet = crate::event_writer::video_fixture::RED_IDR;
        assert!(matches!(
            decoder.submit(packet).unwrap(),
            DecodeStatus::Pending
        ));
        decoder.discard_pending();
        assert!(matches!(
            decoder.submit(packet).unwrap(),
            DecodeStatus::Pending
        ));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        let frame = loop {
            if let Some(result) = decoder.poll_decoded() {
                break result.unwrap();
            }
            assert!(
                std::time::Instant::now() < deadline,
                "missing asynchronous picture"
            );
            std::thread::yield_now();
        };
        let DecodedPicture::Yuv420(frame) = frame else {
            panic!("lost AVC444 planes")
        };
        assert_eq!((frame.width(), frame.height()), (128, 128));
        assert!(frame.v_row(32).unwrap()[32] > 220 && frame.u_row(32).unwrap()[32] < 110);
        assert!(decoder.poll_decoded().is_none());
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn external_avc444_keeps_chroma_after_the_decoder_is_closed() {
        use ironrdp::pdu::geometry::ExclusiveRectangle;
        use ironrdp_egfx::{
            avc444::{Avc444Layout, Yuv444Frame},
            external::ExternalPicture,
        };
        use oxideterm_video_decoder::Mode;
        if !Stream::hardware_supported(Codec::H264) {
            return;
        }
        let session = Session::new(Mode::PreferHardware, |_| {});
        session.enable_canvas();
        let mut stream = Stream::new(&session, Codec::H264, || {}).unwrap();
        let Output::Surface(p) = stream
            .decode(crate::event_writer::video_fixture::RED_IDR, 128, 128)
            .unwrap()
        else {
            panic!("expected native decoder output")
        };
        drop(stream);
        let video = canvas::Video(p);
        let rect = ExclusiveRectangle {
            left: 0,
            top: 0,
            right: 128,
            bottom: 128,
        };
        let area = std::slice::from_ref(&rect);
        let planes = video.planes().unwrap();
        for layout in [Avc444Layout::V1, Avc444Layout::V2] {
            let mut reference = Yuv444Frame::new(128, 128);
            reference.apply_main_view(&planes, area);
            reference.apply_auxiliary_view(layout, &planes, area);
            let expected = reference.to_rgba(&rect);
            let desktop = video.pair(&video, (128, 128), layout).unwrap();
            let actual = desktop.read(false).unwrap();
            assert_eq!(
                actual.iter().zip(&expected).position(|(a, b)| a != b),
                None,
                "{layout:?} first differing channel"
            );
            assert_eq!(actual.len(), expected.len());
        }
    }

    #[test]
    fn handler_advertises_avc420_only_when_decoder_is_available() {
        for (h264_available, expected) in [
            (
                false,
                vec![CapabilitySet::V8 {
                    flags: CapabilitiesV8Flags::SMALL_CACHE,
                }],
            ),
            (
                true,
                vec![
                    CapabilitySet::V10_2 {
                        flags: ironrdp_egfx::pdu::CapabilitiesV10Flags::SMALL_CACHE,
                    },
                    CapabilitySet::V10 {
                        flags: ironrdp_egfx::pdu::CapabilitiesV10Flags::SMALL_CACHE,
                    },
                    CapabilitySet::V8_1 {
                        flags: CapabilitiesV81Flags::AVC420_ENABLED
                            | CapabilitiesV81Flags::SMALL_CACHE,
                    },
                    CapabilitySet::V8 {
                        flags: CapabilitiesV8Flags::SMALL_CACHE,
                    },
                ],
            ),
        ] {
            let handler = OxideTermGraphicsPipelineHandler {
                h264_available,
                scroll_hint: Default::default(),
            };
            assert_eq!(
                handler.capabilities(),
                expected,
                "h264_available: {h264_available}"
            );
        }
    }
}
