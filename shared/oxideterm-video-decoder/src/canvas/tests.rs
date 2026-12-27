// Copyright (C) 2026 AnalyseDeCircuit
// SPDX-License-Identifier: GPL-3.0-only
use super::*;

#[test]
fn overlap_uses_pre_copy_pixels_and_does_not_mutate_the_published_checkpoint() {
    let size = Size {
        width: 6,
        height: 1,
    };
    let mut scene =
        Canvas::background(size, (1..=6).flat_map(|b| [b, 0, 0, 255]).collect()).unwrap();
    assert!(scene.fill(Rect::new(2, 0, 2, 1), [9, 0, 0, 255]));
    let saved = scene.clone();
    assert!(scene.copy(Rect::new(1, 0, 5, 1), 0, 0));
    assert!(!scene.copy(Rect::new(0, 0, 6, 1), 1, 0));
    let blue = |s: &Canvas| {
        s.pixels(true)
            .unwrap()
            .chunks_exact(4)
            .map(|p| p[0])
            .collect::<Vec<_>>()
    };
    assert_eq!(blue(&scene), [1, 1, 2, 9, 9, 5]);
    assert_eq!(blue(&saved), [1, 2, 9, 9, 5, 6]);
}

#[cfg(target_os = "macos")]
#[test]
fn videotoolbox_sample_survives_reset_and_renders_to_metal_with_overlapping_copy() {
    use crate::{Codec, Mode, Output, Session, Stream};
    use objc2_core_foundation::{CFDictionary, CFRetained, CFType};
    use objc2_core_video::*;
    use openh264::{
        encoder::Encoder,
        formats::{RgbSliceU8, YUVBuffer},
    };
    use std::ptr::{NonNull, null_mut};
    type Ptr = *mut c_void;
    unsafe extern "C" {
        fn ot_render(dst: Ptr, w: u32, h: u32, layers: *const Layer, count: usize) -> i32;
    }
    if !Stream::hardware_supported(Codec::H264) {
        return;
    }
    let session = Session::new(Mode::PreferHardware, |_| {});
    session.enable_canvas();
    let mut stream = Stream::new(&session, Codec::H264, || {}).unwrap();
    let rgb = [255, 0, 0].repeat(128 * 128);
    let packet = Encoder::new()
        .unwrap()
        .encode(&YUVBuffer::from_rgb_source(RgbSliceU8::new(
            &rgb,
            (128, 128),
        )))
        .unwrap()
        .to_vec();
    let Output::Surface(p) = stream.decode(&packet, 128, 128).unwrap() else {
        panic!("no hardware sample")
    };
    drop(stream);
    let size = Size {
        width: 128,
        height: 128,
    };
    let mut scene = Canvas::new(size, p.clone()).unwrap();
    assert!(scene.fill(Rect::new(1, 0, 3, 128), [11, 22, 33, 255]));
    assert!(scene.copy(Rect::new(2, 0, 5, 128), 0, 0));
    let layers = scene.tiles.iter().map(Tile::layer).collect::<Vec<_>>();
    // SAFETY: a real IOSurface target, kept alive through GPU completion.
    unsafe {
        let options = CFDictionary::from_slices(
            &[kCVPixelBufferIOSurfacePropertiesKey],
            &[&*CFDictionary::<CFType, CFType>::empty()],
        );
        let mut raw = null_mut();
        assert_eq!(
            CVPixelBufferCreate(
                None,
                128,
                128,
                kCVPixelFormatType_32BGRA,
                Some(options.as_opaque()),
                NonNull::from(&mut raw)
            ),
            0
        );
        let buffer = CFRetained::from_raw(NonNull::new(raw).unwrap());
        let dst = raw.cast::<c_void>();
        let read = CVPixelBufferLockFlags::ReadOnly;
        assert_eq!(ot_render(dst, 128, 128, layers.as_ptr(), layers.len()), 1);
        assert_eq!(CVPixelBufferLockBaseAddress(&buffer, read), 0);
        let bytes = std::slice::from_raw_parts(
            CVPixelBufferGetBaseAddress(&buffer)
                .cast::<u8>()
                .add(CVPixelBufferGetBytesPerRow(&buffer) * 65),
            512,
        );
        for x in [0, 2, 6, 127] {
            let pixel = &bytes[4 * x..4 * x + 4];
            assert!(
                pixel[2] > 205 && pixel[0] < 45 && pixel[3] == 255,
                "{x}: {pixel:?}"
            );
        }
        for x in [1, 3, 4, 5] {
            assert_eq!(&bytes[x * 4..x * 4 + 4], &[11, 22, 33, 255]);
        }
        CVPixelBufferUnlockBaseAddress(&buffer, read);
        for v2 in [false, true] {
            let pair = Canvas::new(size, p.paired(&p, v2).unwrap()).unwrap();
            let expected = pair.pixels(true).unwrap();
            assert_eq!(ot_render(dst, 128, 128, &pair.tiles[0].layer(), 1), 1);
            assert_eq!(CVPixelBufferLockBaseAddress(&buffer, read), 0);
            let row = std::slice::from_raw_parts(
                CVPixelBufferGetBaseAddress(&buffer)
                    .cast::<u8>()
                    .add(CVPixelBufferGetBytesPerRow(&buffer) * 45),
                512,
            );
            assert_eq!(&row[..16], &expected[45 * 512..45 * 512 + 16]);
            CVPixelBufferUnlockBaseAddress(&buffer, read);
        }
    }
}
