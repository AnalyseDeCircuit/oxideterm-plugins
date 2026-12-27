// Copyright (C) 2026 AnalyseDeCircuit
// SPDX-License-Identifier: GPL-3.0-only

use super::*;
use std::sync::{Arc, Mutex};

#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
#[test]
fn h264_switches_only_at_keyframes_and_rejects_late_policy_changes() {
    use openh264::{
        encoder::Encoder,
        formats::{RgbSliceU8, YUVBuffer},
    };
    let mut encoder = Encoder::new().unwrap();
    let events = Arc::new(Mutex::new(Vec::<Status>::new()));
    let log = events.clone();
    let s = Session::new(Mode::Software, move |status| {
        log.lock().unwrap().push(status)
    });
    let mut stream = Stream::new(&s, Codec::H264, || {}).unwrap();
    let current = || *events.lock().unwrap().last().unwrap();
    for i in 0..5 {
        if i == 1 {
            s.set(1, Mode::PreferHardware);
        }
        if i == 3 {
            s.set(2, Mode::Software);
            s.set(1, Mode::PreferHardware);
        }
        if i == 2 || i == 4 {
            encoder.force_intra_frame();
        }
        let rgb = if i % 2 == 0 { [255, 0, 0] } else { [0, 0, 255] };
        let pixels = rgb.repeat(320 * 240);
        let packet = encoder
            .encode(&YUVBuffer::from_rgb_source(RgbSliceU8::new(
                &pixels,
                (320, 240),
            )))
            .unwrap()
            .to_vec();
        let Output::Picture(frame) = stream.decode(&packet, 320, 240).unwrap() else {
            panic!("missing picture {i}")
        };
        let packed = frame.packed(319, 239, true).unwrap();
        let color = &packed[packed.len() - 4..];
        let (bright, dark) = if i % 2 == 0 { (2, 0) } else { (0, 2) };
        assert!(
            color[bright] > 200 && color[dark] < 45 && color[3] == 255,
            "{i}: {color:?}"
        );
        let status = current();
        match i {
            0 => assert_eq!(status.backend, Backend::Software),
            1 => assert_eq!(status.state, State::WaitingForKeyframe),
            2 => {
                #[cfg(target_os = "macos")]
                if Stream::hardware_supported(Codec::H264) {
                    assert_eq!(status.backend, Backend::VideoToolbox, "{status:?}");
                    assert_eq!(status.hardware_frames, 1);
                }
                assert!(matches!(
                    status.state,
                    State::Active | State::Unavailable | State::Failed
                ));
            }
            3 => assert_eq!((status.request_id, status.preference), (2, Mode::Software)),
            4 => assert_eq!(
                (status.backend, status.state),
                (Backend::Software, State::Active)
            ),
            _ => unreachable!(),
        }
    }
    drop(stream);
    assert_eq!(current().state, State::Idle);
}

#[test]
fn vp9_restarts_only_on_a_keyframe_with_sync_code() {
    let mut params = bitstream::Parameters::default();
    for (header, key) in [
        (&[0x82, 0x49, 0x83, 0x42][..], true),
        (&[0x86, 0x49, 0x83, 0x42], false),
        (&[0xb1, 0xa4, 0xc1, 0xa1, 0x00], true),
        (&[0x88, 0x49, 0x83, 0x42], false),
        (&[0x82, 0x49, 0x83], false),
        (&[0xb1, 0x24, 0xc1, 0xa1, 0x00], true),
        (&[0xb3, 0x24, 0xc1, 0xa1, 0x00], false),
    ] {
        assert_eq!(
            params.parse(Codec::Vp9, header).unwrap().key,
            key,
            "{header:x?}"
        );
    }
}

#[test]
fn avcc_lengths_are_bounded_and_never_reuse_a_truncated_keyframe() {
    let mut params = bitstream::Parameters::default();
    assert!(
        params
            .parse(Codec::H264, &[0, 0, 0, 20, 0x65, 0x44])
            .is_none()
    );
    let packet = params
        .parse(
            Codec::H264,
            &[0, 0, 0, 2, 0x65, 0x44, 0, 0, 0, 2, 0x41, 0x33],
        )
        .unwrap();
    assert!(packet.key && packet.picture);
    assert_eq!(
        &*packet.bytes,
        &[0, 0, 0, 1, 0x65, 0x44, 0, 0, 0, 1, 0x41, 0x33]
    );
}
