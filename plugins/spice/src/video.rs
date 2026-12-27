// Copyright (C) 2026 AnalyseDeCircuit
// SPDX-License-Identifier: GPL-3.0-only

use oxide_spice_helper::{
    DecodedVideoFrame, DisplayPicture, SpiceVideoCodec as Wire, SpiceVideoDecoder, StreamDecoder,
    VideoDecodeError as Error, VideoDecoderFactory, VideoLimits, VideoSurface,
};
use oxideterm_remote_desktop::{RemoteDesktopRect as Rect, RemoteDesktopSize as Size};
use oxideterm_video_decoder::{Canvas, Codec, Output, Session, Stream};
use std::sync::Arc;

pub(super) fn install(session: &Session) -> Result<Arc<dyn VideoDecoderFactory>, String> {
    let factory: Arc<dyn VideoDecoderFactory> = Arc::new(Factory {
        session: session.clone(),
        h264: Stream::supported(Codec::H264),
        vp8: Stream::supported(Codec::Vp8),
        vp9: Stream::supported(Codec::Vp9),
    });
    oxide_spice_helper::register_video_factory(&factory).map_err(|e| e.to_string())?;
    Ok(factory)
}

struct Factory {
    session: Session,
    h264: bool,
    vp8: bool,
    vp9: bool,
}

#[cfg(test)]
#[test]
fn injected_h264_decodes_stream_pixels_and_releases_the_factory() {
    use oxideterm_video_decoder::Mode;
    let previous = oxide_spice_helper::supports_video_codec(Wire::H264);
    let factory = install(&Session::new(Mode::Software, |_| {})).unwrap();
    assert!(oxide_spice_helper::supports_video_codec(Wire::H264));
    let mut stream = SpiceVideoDecoder::new(Wire::H264, 128, 128).unwrap();
    stream.set_packet_time(750);
    let picture = stream
        .decode(
            crate::event_writer::video_fixture::RED_IDR,
            128,
            128,
            VideoLimits::DISPLAY,
            || false,
        )
        .unwrap()
        .unwrap();
    assert_eq!(stream.output_time(750), 750);
    assert!(
        picture
            .rgba
            .chunks_exact(4)
            .all(|p| p[0] > 210 && p[1] < 32 && p[2] < 32 && p[3] == 255)
    );
    drop(factory);
    #[cfg(target_os = "macos")]
    if Stream::hardware_supported(Codec::H264) {
        let session = Session::new(Mode::PreferHardware, |_| {});
        session.enable_canvas();
        let factory = install(&session).unwrap();
        let mut decoder = SpiceVideoDecoder::new(Wire::H264, 128, 128).unwrap();
        let Some(DisplayPicture::External(frame)) = decoder
            .display(
                crate::event_writer::video_fixture::RED_IDR,
                128,
                128,
                VideoLimits::DISPLAY,
                || false,
            )
            .unwrap()
        else {
            panic!("missing retained sample")
        };
        drop(decoder);
        drop(factory);
        let filled = frame.fill([0, 0, 1, 1], [23, 56, 89, 255]).unwrap();
        let copied = filled.copy([1, 0, 3, 1], [0, 0]).unwrap();
        let clipped = copied
            .overlay([0, 0, 1, 1], frame.as_ref(), [4, 8])
            .unwrap();
        let mixed = clipped.read_rgba().unwrap();
        assert_eq!(&mixed[4..8], &[23, 56, 89, 255]);
        assert!(mixed[0] > 210 && mixed[8] > 210);
        let recovered = frame.read_rgba().unwrap();
        assert!(
            recovered
                .chunks_exact(4)
                .all(|p| p[0] > 210 && p[1] < 32 && p[2] < 32 && p[3] == 255)
        );
    }
    assert_eq!(
        oxide_spice_helper::supports_video_codec(Wire::H264),
        previous
    );
}

impl VideoDecoderFactory for Factory {
    fn supports(&self, codec: Wire) -> bool {
        match codec {
            Wire::H264 => self.h264,
            Wire::Mjpeg => true,
            Wire::Vp8 => self.vp8,
            Wire::Vp9 => self.vp9,
            Wire::H265 => false,
        }
    }
    fn create(
        &self,
        codec: Wire,
        width: u32,
        height: u32,
    ) -> Result<Box<dyn StreamDecoder + Send>, Error> {
        let selected = match codec {
            Wire::H264 => Codec::H264,
            Wire::Mjpeg => Codec::Mjpeg,
            Wire::Vp8 => Codec::Vp8,
            Wire::Vp9 => Codec::Vp9,
            Wire::H265 => return Err(Error::Unavailable("H.265")),
        };
        let stream = Stream::new(&self.session, selected, || {})
            .map_err(|_| Error::Unavailable("video worker"))?;
        let jpeg = if codec == Wire::Mjpeg {
            Some(SpiceVideoDecoder::software(codec, width, height)?)
        } else {
            None
        };
        Ok(Box::new(Decoder { stream, jpeg }))
    }
}

struct Decoder {
    stream: Stream,
    jpeg: Option<SpiceVideoDecoder>,
}

struct Video {
    source: Arc<Canvas>,
}
impl Video {
    fn edit(&self, f: impl FnOnce(&mut Canvas) -> bool) -> Option<Arc<dyn VideoSurface>> {
        let mut next = (*self.source).clone();
        if !f(&mut next) {
            return None;
        }
        Some(Arc::new(Self {
            source: Arc::new(next),
        }))
    }
}
impl VideoSurface for Video {
    fn copy(&self, [x, y, w, h]: [u32; 4], [sx, sy]: [u32; 2]) -> Option<Arc<dyn VideoSurface>> {
        self.edit(|c| c.copy(Rect::new(x, y, w, h), sx, sy))
    }
    fn fill(&self, [x, y, w, h]: [u32; 4], [r, g, b, a]: [u8; 4]) -> Option<Arc<dyn VideoSurface>> {
        self.edit(|c| c.fill(Rect::new(x, y, w, h), [b, g, r, a]))
    }
    fn upload(
        &self,
        [x, y, w, h]: [u32; 4],
        rgba: &[u8],
        stride: usize,
    ) -> Option<Arc<dyn VideoSurface>> {
        let rect = Rect::new(x, y, w, h);
        if !rect.fits_in(self.source.size()) || stride < w as usize * 4 {
            return None;
        }
        let mut bgra = vec![0; w as usize * h as usize * 4];
        for (i, row) in bgra.chunks_exact_mut(w as usize * 4).enumerate() {
            let offset = i.checked_mul(stride)?;
            oxideterm_pixels::Transform::RgbaToOpaqueBgra
                .copy(rgba.get(offset..offset.checked_add(row.len())?)?, row);
        }
        self.edit(|c| c.upload(rect, Arc::new(bgra)))
    }
    fn overlay(
        &self,
        [x, y, w, h]: [u32; 4],
        source: &dyn VideoSurface,
        [sx, sy]: [u32; 2],
    ) -> Option<Arc<dyn VideoSurface>> {
        let source = source.handle().downcast::<Canvas>().ok()?;
        self.edit(|c| c.overlay(Rect::new(x, y, w, h), &source, sx, sy))
    }
    fn size(&self) -> (u32, u32) {
        let size = self.source.size();
        (size.width, size.height)
    }
    fn read_rgba(&self) -> Result<Vec<u8>, Error> {
        self.source
            .pixels(false)
            .map_err(|_| Error::UnsupportedPixelLayout)
    }
    fn handle(&self) -> Arc<dyn std::any::Any + Send + Sync> {
        self.source.clone()
    }
}
impl StreamDecoder for Decoder {
    fn decode(
        &mut self,
        packet: &[u8],
        width: u32,
        height: u32,
        limits: VideoLimits,
        cancelled: &(dyn Fn() -> bool + Send + Sync),
    ) -> Result<Option<DecodedVideoFrame>, Error> {
        self.display(packet, width, height, limits, cancelled)?
            .map(|p| match p {
                DisplayPicture::Cpu(f) => Ok(f),
                DisplayPicture::External(v) => Ok(DecodedVideoFrame {
                    width,
                    height,
                    rgba: v.read_rgba()?,
                }),
            })
            .transpose()
    }
    fn display(
        &mut self,
        packet: &[u8],
        width: u32,
        height: u32,
        limits: VideoLimits,
        cancelled: &(dyn Fn() -> bool + Send + Sync),
    ) -> Result<Option<DisplayPicture>, Error> {
        if cancelled() {
            return Err(Error::Cancelled);
        }
        let (w, h) = (width as usize, height as usize);
        match self.stream.decode(packet, w, h) {
            Ok(Output::Surface(p)) => {
                if p.width < w || p.height < h || p.width - w >= 16 || p.height - h >= 16 {
                    return Err(Error::UnsupportedPixelLayout);
                }
                Ok(Some(DisplayPicture::External(Arc::new(Video {
                    source: Arc::new(
                        Canvas::new(Size { width, height }, p)
                            .ok_or(Error::UnsupportedPixelLayout)?,
                    ),
                }))))
            }
            Ok(Output::Picture(frame)) => {
                if cancelled() {
                    return Err(Error::Cancelled);
                }
                if frame.width < w
                    || frame.height < h
                    || frame.width - w >= 16
                    || frame.height - h >= 16
                {
                    return Err(Error::UnsupportedPixelLayout);
                }
                Ok(Some(DisplayPicture::Cpu(DecodedVideoFrame {
                    width,
                    height,
                    rgba: frame
                        .packed(w, h, false)
                        .map_err(|_| Error::UnsupportedPixelLayout)?,
                })))
            }
            Ok(Output::Pending) | Err(oxideterm_video_decoder::Error::AwaitingKeyframe) => Ok(None),
            _ if self.jpeg.is_some() => {
                let decoded =
                    self.jpeg
                        .as_mut()
                        .unwrap()
                        .decode(packet, width, height, limits, || false)?;
                if decoded.is_some() {
                    self.stream.software_frame();
                }
                Ok(decoded.map(DisplayPicture::Cpu))
            }
            _ => Err(Error::InvalidBitstream("SPICE video access unit".into())),
        }
    }
}
