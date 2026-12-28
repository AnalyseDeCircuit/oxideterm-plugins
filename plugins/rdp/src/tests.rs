use std::fmt;

use ironrdp::pdu::{geometry::InclusiveRectangle, input::fast_path::SynchronizeFlags};
use oxideterm_remote_desktop::{
    RemoteDesktopFrame, RemoteDesktopFrameFormat, RemoteDesktopFrameUpdate,
    RemoteDesktopMouseButton, RemoteDesktopMouseButtonState, RemoteDesktopRect,
    RemoteDesktopWheelDelta,
};

use super::*;

fn tiny_png_bytes() -> Vec<u8> {
    vec![
        0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, b'I', b'H', b'D',
        b'R', 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f,
        0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0d, b'I', b'D', b'A', b'T', 0x78, 0x9c, 0x63, 0xf8,
        0xcf, 0xc0, 0xf0, 0x1f, 0x00, 0x05, 0x00, 0x01, 0xff, 0x89, 0x99, 0x3d, 0x1d, 0x00, 0x00,
        0x00, 0x00, b'I', b'E', b'N', b'D', 0xae, 0x42, 0x60, 0x82,
    ]
}

#[derive(Debug)]
struct StaticConnectorSource(&'static str);

impl fmt::Display for StaticConnectorSource {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.0)
    }
}

impl std::error::Error for StaticConnectorSource {}

#[test]
fn wheel_conversion_preserves_units_and_emits_both_axes() {
    for (delta, expected) in [(1.0, 120), (-1.0, -120), (240.0, 240)] {
        assert_eq!(rdp_wheel_units(delta), expected);
    }

    let operations = rdp_wheel_operations(RemoteDesktopWheelDelta { x: 1.0, y: -240.0 });

    assert_eq!(operations.len(), 2);
    match &operations[0] {
        RdpInputOperation::WheelRotations(rotations) => {
            assert!(!rotations.is_vertical);
            assert_eq!(rotations.rotation_units, 120);
        }
        operation => panic!("unexpected operation: {operation:?}"),
    }
    match &operations[1] {
        RdpInputOperation::WheelRotations(rotations) => {
            assert!(rotations.is_vertical);
            assert_eq!(rotations.rotation_units, -240);
        }
        operation => panic!("unexpected operation: {operation:?}"),
    }
}

#[test]
fn client_request_coalescer_keeps_latest_mouse_move_before_clicks() {
    let mut coalescer = ClientRdpRequestCoalescer::default();
    let mut output = Vec::new();

    coalescer.push(
        RemoteDesktopHelperRequest::MouseMove { x: 10, y: 20 },
        &mut output,
    );
    coalescer.push(
        RemoteDesktopHelperRequest::MouseMove { x: 30, y: 40 },
        &mut output,
    );
    assert!(output.is_empty());

    coalescer.push(
        RemoteDesktopHelperRequest::MouseButton {
            button: RemoteDesktopMouseButton::Left,
            state: RemoteDesktopMouseButtonState::Pressed,
        },
        &mut output,
    );
    coalescer.push(
        RemoteDesktopHelperRequest::MouseMove { x: 50, y: 60 },
        &mut output,
    );
    coalescer.flush(&mut output);

    assert_eq!(
        output,
        vec![
            RemoteDesktopHelperRequest::MouseMove { x: 30, y: 40 },
            RemoteDesktopHelperRequest::MouseButton {
                button: RemoteDesktopMouseButton::Left,
                state: RemoteDesktopMouseButtonState::Pressed,
            },
            RemoteDesktopHelperRequest::MouseMove { x: 50, y: 60 },
        ]
    );
}

#[test]
fn client_output_drain_yields_after_budget() {
    let writer = SharedEventWriter::inert_for_tests();
    let (output_tx, output_rx) = client_rdp_output_channel(RDP_CLIENT_OUTPUT_QUEUE_CAPACITY);
    for index in 0..=RDP_CLIENT_OUTPUT_DRAIN_LIMIT {
        output_tx
            .try_send_graphics(ClientRdpOutput::Event(
                RemoteDesktopHelperEvent::FrameUpdate {
                    update: RemoteDesktopFrameUpdate::new(
                        RemoteDesktopSize {
                            width: 128,
                            height: 1,
                        },
                        RemoteDesktopRect::new(index as u32, 0, 1, 1),
                        RemoteDesktopFrameFormat::Rgba8,
                        vec![index as u8, 0, 0, 0xff],
                    ),
                },
            ))
            .unwrap();
    }

    let drain = drain_client_rdp_outputs(&writer, &output_rx).unwrap();

    assert_eq!(drain.drained, RDP_CLIENT_OUTPUT_DRAIN_LIMIT);
    assert!(drain.exit.is_none());
    assert!(matches!(
        output_rx.graphics_rx.try_recv(),
        Ok(ClientRdpOutput::Event(_))
    ));
}

#[test]
fn saturated_graphics_queue_defers_latest_base_frame_without_dropping_state() {
    let (output_tx, output_rx) = client_rdp_output_channel(1);
    output_tx
        .try_send_graphics(ClientRdpOutput::Event(
            RemoteDesktopHelperEvent::FrameUpdate {
                update: RemoteDesktopFrameUpdate::new(
                    RemoteDesktopSize {
                        width: 2,
                        height: 2,
                    },
                    RemoteDesktopRect::new(0, 0, 1, 1),
                    RemoteDesktopFrameFormat::Rgba8,
                    vec![9, 9, 9, 0xff],
                ),
            },
        ))
        .unwrap();
    let image = DecodedImage::new(PixelFormat::RgbA32, 2, 2);
    let mut frame_state = ClientRdpFrameState {
        graphics_sync: RdpGraphicsSyncState::Synced,
        ..ClientRdpFrameState::default()
    };

    send_client_rdp_graphics_event(
        &output_tx,
        RemoteDesktopHelperEvent::FrameUpdate {
            update: RemoteDesktopFrameUpdate::new(
                RemoteDesktopSize {
                    width: 2,
                    height: 2,
                },
                RemoteDesktopRect::new(0, 0, 1, 1),
                RemoteDesktopFrameFormat::Rgba8,
                vec![1, 1, 1, 0xff],
            ),
        },
        &mut frame_state,
    )
    .unwrap();

    assert!(frame_state.pending_base_frame);
    assert!(frame_state.graphics_sync.needs_base());
    assert!(matches!(
        output_rx.graphics_rx.try_recv(),
        Ok(ClientRdpOutput::Event(
            RemoteDesktopHelperEvent::FrameUpdate { .. }
        ))
    ));

    flush_pending_rdp_base_frame(&output_tx, &image, &mut frame_state).unwrap();

    assert!(!frame_state.pending_base_frame);
    assert_eq!(frame_state.graphics_sync, RdpGraphicsSyncState::Synced);
    assert!(matches!(
        output_rx.graphics_rx.try_recv(),
        Ok(ClientRdpOutput::Event(
            RemoteDesktopHelperEvent::Frame { .. }
        ))
    ));
}

#[test]
fn graphics_base_frame_replaces_queued_dirty_updates() {
    let (output_tx, output_rx) = client_rdp_output_channel(RDP_CLIENT_OUTPUT_QUEUE_CAPACITY);
    output_tx
        .try_send_graphics(ClientRdpOutput::Event(
            RemoteDesktopHelperEvent::FrameUpdate {
                update: RemoteDesktopFrameUpdate::new(
                    RemoteDesktopSize {
                        width: 2,
                        height: 1,
                    },
                    RemoteDesktopRect::new(1, 0, 1, 1),
                    RemoteDesktopFrameFormat::Rgba8,
                    vec![1, 1, 1, 0xff],
                ),
            },
        ))
        .unwrap();

    output_tx
        .try_send_graphics(ClientRdpOutput::Event(RemoteDesktopHelperEvent::Frame {
            frame: test_frame(),
        }))
        .unwrap();

    assert!(matches!(
        output_rx.graphics_rx.try_recv(),
        Ok(ClientRdpOutput::Event(
            RemoteDesktopHelperEvent::Frame { .. }
        ))
    ));
    assert!(matches!(
        output_rx.graphics_rx.try_recv(),
        Err(mpsc::TryRecvError::Empty)
    ));
}

#[test]
fn client_output_drain_prioritizes_control_events_over_saturated_graphics() {
    let writer = SharedEventWriter::inert_for_tests();
    let (output_tx, output_rx) = client_rdp_output_channel(1);
    output_tx
        .try_send_graphics(ClientRdpOutput::Event(RemoteDesktopHelperEvent::Frame {
            frame: test_frame(),
        }))
        .unwrap();
    output_tx
        .send_control(ClientRdpOutput::ConnectionFailure(
            connector::ConnectorError::new("Authentication", ConnectorErrorKind::AccessDenied),
        ))
        .unwrap();

    let drain = drain_client_rdp_outputs(&writer, &output_rx).unwrap();

    match drain.exit {
        Some(ClientRdpSessionExit::ConnectionFailed { category, .. }) => {
            assert_eq!(category, RemoteDesktopErrorCategory::Authentication);
        }
        other => panic!("expected control failure before graphics, got {other:?}"),
    }
    assert!(matches!(
        output_rx.graphics_rx.try_recv(),
        Ok(ClientRdpOutput::Event(
            RemoteDesktopHelperEvent::Frame { .. }
        ))
    ));
}

#[test]
fn cursor_position_can_drop_under_backpressure_but_shape_is_preserved() {
    let (output_tx, output_rx) = client_rdp_output_channel(1);
    output_tx
        .try_send_graphics(ClientRdpOutput::Event(RemoteDesktopHelperEvent::Frame {
            frame: test_frame(),
        }))
        .unwrap();

    send_client_rdp_event(
        &output_tx,
        RemoteDesktopHelperEvent::Cursor {
            x: 10,
            y: 20,
            width: 1,
            height: 1,
        },
    )
    .unwrap();
    send_client_rdp_event(
        &output_tx,
        RemoteDesktopHelperEvent::CursorShape {
            shape: RemoteDesktopCursorShape::new(
                RemoteDesktopSize {
                    width: 1,
                    height: 1,
                },
                0,
                0,
                RemoteDesktopFrameFormat::Rgba8,
                vec![0xff, 0xff, 0xff, 0xff],
            ),
        },
    )
    .unwrap();

    assert!(matches!(
        output_rx.graphics_rx.try_recv(),
        Ok(ClientRdpOutput::Event(
            RemoteDesktopHelperEvent::Frame { .. }
        ))
    ));
    assert!(matches!(
        output_rx.graphics_rx.try_recv(),
        Err(mpsc::TryRecvError::Empty)
    ));
    assert!(matches!(
        output_rx.control_rx.try_recv(),
        Ok(ClientRdpOutput::Event(
            RemoteDesktopHelperEvent::CursorShape { .. }
        ))
    ));
}

#[test]
fn client_loop_prioritizes_queued_close_over_pending_output_error() {
    let writer = SharedEventWriter::inert_for_tests();
    let (request_tx, request_rx) = rdp_request_channel();
    let (input_tx, _input_rx) = tokio_mpsc::unbounded_channel();
    let (output_tx, output_rx) =
        client_rdp_output_channel_with_waker(RDP_CLIENT_OUTPUT_QUEUE_CAPACITY, request_rx.waker());
    output_tx
        .send_control(ClientRdpOutput::ConnectionFailure(
            connector::ConnectorError::new(
                "test",
                ConnectorErrorKind::Reason("queued failure".to_string()),
            ),
        ))
        .unwrap();
    request_tx.send(RemoteDesktopHelperRequest::Close).unwrap();
    let mut config = RdpWorkerConfig {
        endpoint: RemoteDesktopEndpoint::new("example.test", 3389),
        transport_endpoint: None,
        shared_folder: None,
        shared_folder_writable: false,
        socks_proxy: None,
        size: RemoteDesktopSize {
            width: 1280,
            height: 720,
        },
        scale_factor: RDP_CONNECT_DEFAULT_SCALE_FACTOR_PERCENT,
        graphics_epoch: 0,
        read_only: false,
        session_options: RemoteDesktopSessionOptions::default(),
        monitor_layout: RemoteDesktopMonitorLayout::default(),
    };

    let exit = run_client_rdp_loop(
        &writer,
        &request_rx,
        &input_tx,
        output_rx,
        &mut config,
        false,
    )
    .unwrap();

    assert!(matches!(exit, ClientRdpSessionExit::Closed));
}

#[test]
fn client_failures_preserve_structured_categories_and_diagnostic_messages() {
    for (failure, category, expected_message, exact_message) in [
        (
            ClientRdpOutput::ConnectionFailure(connector::ConnectorError::new(
                "Authentication",
                ConnectorErrorKind::AccessDenied,
            )),
            RemoteDesktopErrorCategory::Authentication,
            "access denied",
            false,
        ),
        (
            ClientRdpOutput::SessionFailure {
                message: "RDP session ended after transport loss.".to_string(),
                category: RemoteDesktopErrorCategory::Network,
            },
            RemoteDesktopErrorCategory::Network,
            "RDP session ended after transport loss.",
            true,
        ),
        (
            ClientRdpOutput::ProtocolFailure("RDP Progressive decode failed.".to_string()),
            RemoteDesktopErrorCategory::Protocol,
            "RDP Progressive decode failed.",
            true,
        ),
    ] {
        let writer = SharedEventWriter::inert_for_tests();
        let (output_tx, output_rx) = client_rdp_output_channel(RDP_CLIENT_OUTPUT_QUEUE_CAPACITY);
        output_tx.send_control(failure).unwrap();

        let drain = drain_client_rdp_outputs(&writer, &output_rx).unwrap();

        match drain.exit {
            Some(ClientRdpSessionExit::ConnectionFailed {
                message,
                category: actual,
            }) => {
                assert_eq!(actual, category);
                if exact_message {
                    assert_eq!(message, expected_message);
                } else {
                    assert!(message.contains(expected_message), "{message}");
                }
            }
            other => panic!("unexpected drain exit: {other:?}"),
        }
    }
}

#[test]
fn clipboard_ready_advertises_cached_local_image_data() {
    let (input_tx, mut input_rx) = tokio_mpsc::unbounded_channel();
    let (output_tx, _output_rx) = client_rdp_output_channel(RDP_CLIENT_OUTPUT_QUEUE_CAPACITY);
    let mut backend = ClientClipboardBackend::new(
        input_tx,
        output_tx,
        RemoteDesktopSessionOptions::default().clipboard,
    );
    backend.set_local_data(RemoteDesktopClipboardData::new(
        RemoteDesktopClipboardFormat::ImagePng,
        vec![1, 2, 3],
    ));

    backend.on_ready();

    match input_rx.try_recv().unwrap() {
        RdpInputEvent::Clipboard(ClipboardMessage::SendInitiateCopy(formats)) => {
            assert!(formats.iter().any(|format| {
                format.id == RDP_CLIPBOARD_FORMAT_IMAGE_PNG
                    && format
                        .name
                        .as_ref()
                        .is_some_and(|name| name.value() == "PNG")
            }));
            assert!(
                !formats
                    .iter()
                    .any(|format| format.id == ClipboardFormatId::CF_UNICODETEXT)
            );
        }
        message => panic!("unexpected clipboard message: {message:?}"),
    }
}

#[test]
fn clipboard_image_format_prefers_named_png_before_text() {
    let formats = vec![
        ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT),
        ClipboardFormat::new(ClipboardFormatId::new(0xc080))
            .with_name(ClipboardFormatName::new("image/png")),
    ];

    assert_eq!(
        preferred_image_clipboard_format(&formats),
        Some(RdpClipboardDataFormat {
            id: ClipboardFormatId::new(0xc080),
            format: RemoteDesktopClipboardFormat::ImagePng,
            encoding: RdpClipboardDataEncoding::Encoded,
        })
    );
}

#[test]
fn local_png_clipboard_can_answer_dib_requests() {
    let data =
        RemoteDesktopClipboardData::new(RemoteDesktopClipboardFormat::ImagePng, tiny_png_bytes());

    assert!(encode_local_clipboard_data(&data, ClipboardFormatId::CF_DIB).is_some());
    assert!(encode_local_clipboard_data(&data, ClipboardFormatId::CF_DIBV5).is_some());
    assert_eq!(
        encode_local_clipboard_data(&data, RDP_CLIPBOARD_FORMAT_IMAGE_PNG),
        Some(data.bytes.clone())
    );
}

#[test]
fn remote_dib_clipboard_decodes_to_png_data() {
    let data =
        RemoteDesktopClipboardData::new(RemoteDesktopClipboardFormat::ImagePng, tiny_png_bytes());
    let dib = encode_local_clipboard_data(&data, ClipboardFormatId::CF_DIB).unwrap();

    let decoded = decode_remote_clipboard_data(
        RdpClipboardDataFormat {
            id: ClipboardFormatId::CF_DIB,
            format: RemoteDesktopClipboardFormat::ImagePng,
            encoding: RdpClipboardDataEncoding::Dib,
        },
        dib,
    )
    .unwrap();

    assert_eq!(decoded.format, RemoteDesktopClipboardFormat::ImagePng);
    assert!(decoded.bytes.starts_with(&[0x89, b'P', b'N', b'G']));
}

#[test]
fn clipboard_data_request_enters_client_loop() {
    let (input_tx, mut input_rx) = tokio_mpsc::unbounded_channel();
    let mut input_database = RdpInputDatabase::new();
    let mut keyboard_mapper = RdpKeyboardInputMapper::default();
    let data =
        RemoteDesktopClipboardData::new(RemoteDesktopClipboardFormat::ImageGif, vec![9, 8, 7]);

    forward_client_rdp_request(
        &input_tx,
        &mut input_database,
        &mut keyboard_mapper,
        RemoteDesktopHelperRequest::ClipboardData { data: data.clone() },
        false,
    )
    .unwrap();

    match input_rx.try_recv().unwrap() {
        RdpInputEvent::SetClipboardData(received) => assert_eq!(received, data),
        event => panic!("expected clipboard data event, got {event:?}"),
    }
}

#[test]
fn request_frame_request_enters_client_loop() {
    let (input_tx, mut input_rx) = tokio_mpsc::unbounded_channel();
    let mut input_database = RdpInputDatabase::new();
    let mut keyboard_mapper = RdpKeyboardInputMapper::default();

    forward_client_rdp_request(
        &input_tx,
        &mut input_database,
        &mut keyboard_mapper,
        RemoteDesktopHelperRequest::RequestFrame,
        false,
    )
    .unwrap();

    match input_rx.try_recv().unwrap() {
        RdpInputEvent::RequestFrame => {}
        event => panic!("expected request-frame event, got {event:?}"),
    }
}

#[test]
fn lock_key_sync_request_emits_fastpath_sync_event() {
    let (input_tx, mut input_rx) = tokio_mpsc::unbounded_channel();
    let mut input_database = RdpInputDatabase::new();
    let mut keyboard_mapper = RdpKeyboardInputMapper::default();

    forward_client_rdp_request(
        &input_tx,
        &mut input_database,
        &mut keyboard_mapper,
        RemoteDesktopHelperRequest::SynchronizeLockKeys {
            keys: RemoteDesktopLockKeys {
                scroll_lock: true,
                num_lock: false,
                caps_lock: true,
                kana_lock: false,
            },
        },
        false,
    )
    .unwrap();

    match input_rx.try_recv().unwrap() {
        RdpInputEvent::FastPath(events) => {
            assert_eq!(events.len(), 1);
            let FastPathInputEvent::SyncEvent(flags) = events[0] else {
                panic!("expected synchronize event, got {:?}", events[0]);
            };
            assert!(flags.contains(SynchronizeFlags::SCROLL_LOCK));
            assert!(flags.contains(SynchronizeFlags::CAPS_LOCK));
            assert!(!flags.contains(SynchronizeFlags::NUM_LOCK));
            assert!(!flags.contains(SynchronizeFlags::KANA_LOCK));
        }
        message => panic!("unexpected RDP input message: {message:?}"),
    }
}

#[test]
fn client_config_advertises_modern_capabilities_without_credentials() {
    let mut config = RdpWorkerConfig {
        endpoint: RemoteDesktopEndpoint::new("example.test", 3389),
        transport_endpoint: Some(RemoteDesktopEndpoint::new("127.0.0.1", 43891)),
        shared_folder: None,
        shared_folder_writable: false,
        socks_proxy: None,
        size: RemoteDesktopSize {
            width: 1280,
            height: 720,
        },
        scale_factor: RDP_CONNECT_DEFAULT_SCALE_FACTOR_PERCENT,
        graphics_epoch: 0,
        read_only: false,
        session_options: RemoteDesktopSessionOptions::default(),
        monitor_layout: RemoteDesktopMonitorLayout::default(),
    };

    config.session_options.rdp.alternate_shell = "notepad.exe".into();
    config.session_options.rdp.work_dir = r"C:\Shared".into();
    let client_config = build_client_rdp_config(&config).unwrap();

    assert_eq!(client_config.connector.alternate_shell, "notepad.exe");
    assert_eq!(client_config.connector.work_dir, r"C:\Shared");
    assert_eq!(client_config.destination.host(), "example.test");
    assert_eq!(client_config.destination.port(), 3389);
    assert_eq!(client_config.transport_destination.host(), "127.0.0.1");
    assert_eq!(client_config.transport_destination.port(), 43891);
    assert!(client_config.connector.enable_tls);
    assert!(client_config.connector.enable_credssp);
    assert!(!client_config.connector.autologon);
    assert!(client_config.connector.enable_server_pointer);
    assert!(!client_config.connector.pointer_software_rendering);
    assert!(client_config.connector.support_dyn_vc_gfx_protocol);
    // xrdp 0.9.x disables desktop reactivation for legacy client builds.
    assert!(
        client_config.connector.client_build > 419,
        "xrdp would disable desktop resizing for client build {}",
        client_config.connector.client_build
    );
    assert_eq!(client_config.connector.desktop_size.width, 1280);
    assert_eq!(client_config.connector.desktop_size.height, 720);
    assert_eq!(
        client_config.connector.desktop_scale_factor,
        RDP_CONNECT_DEFAULT_SCALE_FACTOR_PERCENT
    );
    let bitmap = client_config.connector.bitmap.as_ref().unwrap();
    assert!(bitmap.lossy_compression);
    assert_eq!(bitmap.color_depth, 32);
    assert_eq!(rdp_bitmap_codec_labels(&bitmap.codecs), "remotefx");

    for (profile, expected_connection_type, expected_flags) in [
        (
            RemoteDesktopRdpNetworkProfile::Automatic,
            ConnectionType::Autodetect,
            PerformanceFlags::default(),
        ),
        (
            RemoteDesktopRdpNetworkProfile::Lan,
            ConnectionType::Lan,
            PerformanceFlags::ENABLE_FONT_SMOOTHING | PerformanceFlags::ENABLE_DESKTOP_COMPOSITION,
        ),
        (
            RemoteDesktopRdpNetworkProfile::Broadband,
            ConnectionType::BroadbandHigh,
            PerformanceFlags::DISABLE_WALLPAPER
                | PerformanceFlags::DISABLE_FULLWINDOWDRAG
                | PerformanceFlags::DISABLE_MENUANIMATIONS
                | PerformanceFlags::ENABLE_FONT_SMOOTHING,
        ),
        (
            RemoteDesktopRdpNetworkProfile::LowBandwidth,
            ConnectionType::BroadbandLow,
            PerformanceFlags::DISABLE_WALLPAPER
                | PerformanceFlags::DISABLE_FULLWINDOWDRAG
                | PerformanceFlags::DISABLE_MENUANIMATIONS
                | PerformanceFlags::DISABLE_THEMING
                | PerformanceFlags::DISABLE_CURSOR_SHADOW
                | PerformanceFlags::DISABLE_CURSORSETTINGS,
        ),
    ] {
        assert_eq!(
            rdp_network_profile_config(profile),
            (expected_connection_type, expected_flags)
        );
    }

    config.session_options.rdp.disable_graphics_pipeline = true;
    let compatibility_config = build_client_rdp_config(&config).unwrap();
    assert!(!compatibility_config.connector.support_dyn_vc_gfx_protocol);
}

#[test]
fn client_loop_forwards_display_changes_without_reconnecting() {
    for (requested, expected) in [
        (
            RemoteDesktopSize {
                width: 3152,
                height: 1941,
            },
            (3152, 1940),
        ),
        (
            RemoteDesktopSize {
                width: 201,
                height: 121,
            },
            (200, 200),
        ),
        (
            RemoteDesktopSize {
                width: 9001,
                height: 9001,
            },
            (8192, 8192),
        ),
    ] {
        let writer = SharedEventWriter::inert_for_tests();
        let (request_tx, request_rx) = rdp_request_channel();
        let (input_tx, mut input_rx) = tokio_mpsc::unbounded_channel();
        let (output_tx, output_rx) = client_rdp_output_channel_with_waker(
            RDP_CLIENT_OUTPUT_QUEUE_CAPACITY,
            request_rx.waker(),
        );
        let layout = RemoteDesktopMonitorLayout {
            monitors: vec![oxideterm_remote_desktop::RemoteDesktopMonitor {
                stable_id: "primary".into(),
                left: 0,
                top: 0,
                width: 3840,
                height: 2160,
                primary: true,
                desktop_scale_factor: 100,
                device_scale_factor: 100,
                physical_width_mm: None,
                physical_height_mm: None,
                orientation: oxideterm_remote_desktop::RemoteDesktopMonitorOrientation::Landscape,
            }],
        };
        let mut config = RdpWorkerConfig {
            endpoint: RemoteDesktopEndpoint::new("example.test", 3389),
            transport_endpoint: None,
            shared_folder: None,
            shared_folder_writable: false,
            socks_proxy: None,
            size: requested,
            scale_factor: 100,
            graphics_epoch: 0,
            read_only: false,
            session_options: RemoteDesktopSessionOptions::default(),
            monitor_layout: RemoteDesktopMonitorLayout::default(),
        };
        let initial = build_client_rdp_config(&config)
            .unwrap()
            .connector
            .desktop_size;
        assert_eq!((initial.width, initial.height), expected);
        request_tx
            .send(RemoteDesktopHelperRequest::Resize {
                size: requested,
                scale_factor: Some(125),
            })
            .unwrap();
        request_tx
            .send(RemoteDesktopHelperRequest::UpdateDisplayLayout {
                layout: layout.clone(),
            })
            .unwrap();
        // A normal session completion ends the loop after queued requests are forwarded.
        output_tx
            .send_control(ClientRdpOutput::Terminated("test session ended".into()))
            .unwrap();
        let exit = run_client_rdp_loop(
            &writer,
            &request_rx,
            &input_tx,
            output_rx,
            &mut config,
            false,
        )
        .unwrap();
        assert!(
            matches!(exit, ClientRdpSessionExit::RemoteEnded(Some(reason)) if reason == "test session ended"),
            "display change replaced the live connection for {requested:?}"
        );

        match input_rx.try_recv().unwrap() {
            RdpInputEvent::Resize {
                width,
                height,
                scale_factor,
                ..
            } => {
                assert_eq!((width, height), expected);
                assert_eq!(scale_factor, 125);
            }
            event => panic!("expected resize event, got {event:?}"),
        }
        match input_rx.try_recv().unwrap() {
            RdpInputEvent::UpdateDisplayLayout(actual) => assert_eq!(actual, layout),
            event => panic!("expected monitor layout event, got {event:?}"),
        }
        assert!(matches!(
            input_rx.try_recv(),
            Err(tokio_mpsc::error::TryRecvError::Empty)
        ));
    }
}

#[test]
fn disconnect_reason_hides_local_dependency_paths() {
    let message = sanitize_rdp_disconnect_reason(Some(
        "RDP session ended: /Users/example/.cargo/git/checkouts/ironrdp/src/lib.rs",
    ));

    assert_eq!(message.as_deref(), Some("RDP session ended."));
}

#[test]
fn established_transport_closure_is_classified_as_network_failure() {
    assert_eq!(
        remote_desktop_error_category_from_message(
            "server closed established RDP session while reading frames: unexpected EOF"
        ),
        RemoteDesktopErrorCategory::Network
    );
}

#[test]
fn first_desktop_base_frame_publishes_connected_once() {
    for (pixel_format, frame_format) in [
        (PixelFormat::RgbA32, RemoteDesktopFrameFormat::Rgba8),
        (
            RDP_DECODED_FRAME_PIXEL_FORMAT,
            RemoteDesktopFrameFormat::Bgra8,
        ),
    ] {
        let (output_tx, output_rx) = client_rdp_output_channel(RDP_CLIENT_OUTPUT_QUEUE_CAPACITY);
        let image = DecodedImage::new(pixel_format, 4, 3);
        let mut frame_state = ClientRdpFrameState::default();

        send_client_rdp_base_frame(&output_tx, &image, &mut frame_state, true)
            .expect("first desktop frame should queue");
        send_client_rdp_base_frame(&output_tx, &image, &mut frame_state, true)
            .expect("later desktop frame should queue");

        assert!(frame_state.published_first_desktop_frame);
        let ClientRdpOutput::Event(RemoteDesktopHelperEvent::Frame { frame }) =
            output_rx.graphics_rx.try_recv().unwrap()
        else {
            panic!("expected base frame");
        };
        assert_eq!(
            frame.size,
            RemoteDesktopSize {
                width: 4,
                height: 3
            }
        );
        assert_eq!(frame.format, frame_format);
        assert_eq!(frame.bytes, [0, 0, 0, 0xff].repeat(12));
        assert!(matches!(
            output_rx.control_rx.try_recv(),
            Ok(ClientRdpOutput::Event(
                RemoteDesktopHelperEvent::Connected {
                    size: RemoteDesktopSize {
                        width: 4,
                        height: 3
                    }
                }
            ))
        ));
        assert!(matches!(
            output_rx.control_rx.try_recv(),
            Ok(ClientRdpOutput::Event(RemoteDesktopHelperEvent::Status {
                status: RemoteDesktopSessionStatus::Connected,
                message: Some(message),
            })) if message.contains("desktop frame")
        ));
        assert!(output_rx.control_rx.try_recv().is_err());
    }
}

#[test]
fn graphics_update_uses_dirty_update_after_base_frame_is_synced() {
    let (output_tx, output_rx) = client_rdp_output_channel(RDP_CLIENT_OUTPUT_QUEUE_CAPACITY);
    let image = DecodedImage::new(PixelFormat::RgbA32, 4, 3);
    let mut frame_state = ClientRdpFrameState::default();

    send_client_rdp_graphics_update(
        &output_tx,
        &image,
        InclusiveRectangle {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        },
        &mut frame_state,
    )
    .expect("first graphics update should establish a base frame");

    assert!(frame_state.published_first_desktop_frame);
    assert!(matches!(
        output_rx.graphics_rx.try_recv(),
        Ok(ClientRdpOutput::Event(
            RemoteDesktopHelperEvent::Frame { .. }
        ))
    ));

    send_client_rdp_graphics_update(
        &output_tx,
        &image,
        InclusiveRectangle {
            left: 1,
            top: 1,
            right: 1,
            bottom: 1,
        },
        &mut frame_state,
    )
    .expect("synced graphics updates should use dirty rectangles");

    assert!(output_rx.graphics_rx.try_recv().is_err());
    flush_queued_rdp_graphics_updates(&output_tx, &image, &mut frame_state)
        .expect("queued dirty update should flush");

    match output_rx.graphics_rx.try_recv() {
        Ok(ClientRdpOutput::Event(RemoteDesktopHelperEvent::FrameUpdate { update })) => {
            assert_eq!(update.rect, RemoteDesktopRect::new(1, 1, 1, 1));
        }
        other => panic!("expected dirty frame update, got {other:?}"),
    }
}

#[test]
fn graphics_accumulator_merges_dirty_updates_before_copying_pixels() {
    let (output_tx, output_rx) = client_rdp_output_channel(RDP_CLIENT_OUTPUT_QUEUE_CAPACITY);
    let image = DecodedImage::new(PixelFormat::RgbA32, 8, 4);
    let mut frame_state = ClientRdpFrameState {
        graphics_sync: RdpGraphicsSyncState::Synced,
        published_first_desktop_frame: true,
        ..ClientRdpFrameState::default()
    };

    send_client_rdp_graphics_update(
        &output_tx,
        &image,
        InclusiveRectangle {
            left: 1,
            top: 1,
            right: 1,
            bottom: 1,
        },
        &mut frame_state,
    )
    .expect("first dirty update should queue");
    send_client_rdp_graphics_update(
        &output_tx,
        &image,
        InclusiveRectangle {
            left: 2,
            top: 1,
            right: 2,
            bottom: 1,
        },
        &mut frame_state,
    )
    .expect("second dirty update should queue");

    assert!(output_rx.graphics_rx.try_recv().is_err());
    flush_queued_rdp_graphics_updates(&output_tx, &image, &mut frame_state)
        .expect("queued dirty updates should flush");

    match output_rx.graphics_rx.try_recv() {
        Ok(ClientRdpOutput::Event(RemoteDesktopHelperEvent::FrameUpdate { update })) => {
            assert_eq!(update.rect, RemoteDesktopRect::new(1, 1, 2, 1));
        }
        other => panic!("expected merged dirty frame update, got {other:?}"),
    }
}

#[test]
fn graphics_accumulator_preserves_separated_dirty_regions_as_one_batch() {
    let (output_tx, output_rx) = client_rdp_output_channel(RDP_CLIENT_OUTPUT_QUEUE_CAPACITY);
    let image = DecodedImage::new(PixelFormat::RgbA32, 16, 4);
    let mut frame_state = ClientRdpFrameState {
        graphics_sync: RdpGraphicsSyncState::Synced,
        published_first_desktop_frame: true,
        ..ClientRdpFrameState::default()
    };

    for x in [1, 14] {
        send_client_rdp_graphics_update(
            &output_tx,
            &image,
            InclusiveRectangle {
                left: x,
                top: 1,
                right: x,
                bottom: 1,
            },
            &mut frame_state,
        )
        .expect("separated dirty update should queue");
    }

    flush_queued_rdp_graphics_updates(&output_tx, &image, &mut frame_state)
        .expect("queued dirty regions should flush atomically");

    match output_rx.graphics_rx.try_recv() {
        Ok(ClientRdpOutput::Event(RemoteDesktopHelperEvent::FrameUpdateBatch { batch })) => {
            assert_eq!(batch.updates.len(), 2);
            assert_eq!(batch.byte_len(), 8);
            assert_eq!(batch.updates[0].rect, RemoteDesktopRect::new(1, 1, 1, 1));
            assert_eq!(batch.updates[1].rect, RemoteDesktopRect::new(14, 1, 1, 1));
        }
        other => panic!("expected sparse dirty frame batch, got {other:?}"),
    }
}

#[test]
fn graphics_accumulator_promotes_large_dirty_area_to_base_frame() {
    let (output_tx, output_rx) = client_rdp_output_channel(RDP_CLIENT_OUTPUT_QUEUE_CAPACITY);
    let image = DecodedImage::new(PixelFormat::RgbA32, 4, 3);
    let mut frame_state = ClientRdpFrameState {
        graphics_sync: RdpGraphicsSyncState::Synced,
        published_first_desktop_frame: true,
        ..ClientRdpFrameState::default()
    };

    // 2x2 = 4/12 (33%) stays on the dirty-rect path instead of promoting to a full base frame.
    send_client_rdp_graphics_update(
        &output_tx,
        &image,
        InclusiveRectangle {
            left: 0,
            top: 0,
            right: 1,
            bottom: 1,
        },
        &mut frame_state,
    )
    .expect("moderate dirty update should stay queued");
    assert!(output_rx.graphics_rx.try_recv().is_err());

    // Extending to 3x3 = 9/12 (75%) meets the base-frame promotion threshold.
    send_client_rdp_graphics_update(
        &output_tx,
        &image,
        InclusiveRectangle {
            left: 0,
            top: 0,
            right: 2,
            bottom: 2,
        },
        &mut frame_state,
    )
    .expect("large dirty update should promote to base frame");

    assert!(matches!(
        output_rx.graphics_rx.try_recv(),
        Ok(ClientRdpOutput::Event(
            RemoteDesktopHelperEvent::Frame { .. }
        ))
    ));
}

#[test]
fn rdp_frame_read_eof_is_reported_as_established_session_close() {
    assert_eq!(
        rdp_frame_read_error_context(&"unexpected eof while reading"),
        "server closed established RDP session while reading frames"
    );
    assert_eq!(rdp_frame_read_error_context(&"bad pdu"), "read RDP frame");
}

#[test]
fn dirty_rect_copy_extracts_only_region_and_sets_alpha() {
    let pixels = [
        [0, 1, 2, 0],
        [10, 11, 12, 0],
        [20, 21, 22, 0],
        [30, 31, 32, 0],
        [40, 41, 42, 0],
        [50, 51, 52, 0],
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>();

    let bytes = copy_image_rect(
        &pixels,
        3,
        RemoteDesktopRect {
            x: 1,
            y: 0,
            width: 2,
            height: 2,
        },
        RemoteDesktopFrameFormat::Rgba8,
    );

    assert_eq!(
        bytes,
        vec![
            10, 11, 12, 0xff, 20, 21, 22, 0xff, 40, 41, 42, 0xff, 50, 51, 52, 0xff,
        ]
    );
}

#[test]
fn reactivation_resets_graphics_base_without_publishing_empty_image() {
    let mut frame_state = ClientRdpFrameState {
        graphics_sync: RdpGraphicsSyncState::Synced,
        pending_base_frame: true,
        pending_base_frame_can_publish_ready: true,
        published_first_desktop_frame: true,
        ..ClientRdpFrameState::default()
    };

    reset_graphics_base_after_reactivation(&mut frame_state);

    assert!(frame_state.graphics_sync.needs_base());
    assert!(!frame_state.pending_base_frame);
    assert!(!frame_state.pending_base_frame_can_publish_ready);
}

#[test]
fn full_frame_copy_sets_alpha_opaque() {
    let bytes = opaque_frame_bytes(&[1, 2, 3, 0, 4, 5, 6, 7], RemoteDesktopFrameFormat::Rgba8);

    assert_eq!(bytes, vec![1, 2, 3, 0xff, 4, 5, 6, 0xff]);
}

#[test]
fn connector_errors_preserve_safe_diagnostics_and_detect_legacy_security_in_sources() {
    for (error, expected, category, legacy) in [
        (
            connector::ConnectorError::new("Initiation", ConnectorErrorKind::Reason(
                "client advertised SSL | HYBRID | HYBRID_EX, but server selected STANDARD_RDP_SECURITY".into()
            )),
            LEGACY_RDP_SECURITY_MESSAGE,
            RemoteDesktopErrorCategory::LegacySecurity,
            true,
        ),
        (
            connector::ConnectorError::new("Initiation", ConnectorErrorKind::Custom)
                .with_source(StaticConnectorSource(
                    "[license verification @ /Users/example/.cargo/git/checkouts/ironrdp/src/lib.rs:42] invalid server license"
                )),
            "RDP negotiation failed: [license verification] invalid server license",
            RemoteDesktopErrorCategory::Unknown,
            false,
        ),
        (
            connector::ConnectorError::new("Initiation", ConnectorErrorKind::Custom)
                .with_source(StaticConnectorSource(
                    "[Initiation @ /Users/example/.cargo/git/checkouts/ironrdp/src/lib.rs:409] client advertised SSL | HYBRID | HYBRID_EX, but server selected STANDARD_RDP_SECURITY"
                )),
            LEGACY_RDP_SECURITY_MESSAGE,
            RemoteDesktopErrorCategory::LegacySecurity,
            true,
        ),
    ] {
        assert_eq!(format_connector_error("RDP negotiation failed", &error), expected);
        assert_eq!(connector_error_category(&error), category);
        assert_eq!(connector_error_requires_legacy_security(&error), legacy);
    }
}

fn test_frame() -> RemoteDesktopFrame {
    RemoteDesktopFrame::new(
        RemoteDesktopSize {
            width: 1,
            height: 1,
        },
        RemoteDesktopFrameFormat::Bgra8,
        vec![0, 0, 0, 0xff],
    )
}

fn proxy_client_config(port: u16) -> ClientRdpConfig {
    build_client_rdp_config(&RdpWorkerConfig {
        endpoint: RemoteDesktopEndpoint::new("desktop.test", 3390),
        transport_endpoint: None,
        shared_folder: None,
        shared_folder_writable: false,
        socks_proxy: Some(std::sync::Arc::new(
            oxideterm_remote_desktop::RemoteDesktopSocksProxy {
                host: "127.0.0.1".into(),
                port,
                remote_dns: true,
                no_proxy: String::new(),
                auth: Some(oxideterm_remote_desktop::RemoteDesktopProxyAuth {
                    username: "proxy-user".into(),
                    password: "proxy-secret".into(),
                }),
            },
        )),
        size: RemoteDesktopSize {
            width: 1280,
            height: 720,
        },
        scale_factor: RDP_CONNECT_DEFAULT_SCALE_FACTOR_PERCENT,
        graphics_epoch: 0,
        read_only: false,
        session_options: RemoteDesktopSessionOptions::default(),
        monitor_layout: RemoteDesktopMonitorLayout::default(),
    })
    .unwrap()
}

#[tokio::test]
async fn rdp_transport_dials_socks_target_and_preserves_server_identity() {
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let config = proxy_client_config(listener.local_addr().unwrap().port());
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut greeting = [0; 4];
        stream.read_exact(&mut greeting).await.unwrap();
        assert_eq!(greeting, [5, 2, 0, 2]);
        stream.write_all(&[5, 2]).await.unwrap();
        let mut auth = [0; 25];
        stream.read_exact(&mut auth).await.unwrap();
        assert_eq!(&auth, b"\x01\x0aproxy-user\x0cproxy-secret");
        stream.write_all(&[1, 0]).await.unwrap();
        let mut request = [0; 19];
        stream.read_exact(&mut request).await.unwrap();
        assert_eq!(&request[..5], &[5, 1, 0, 3, 12]);
        assert_eq!(&request[5..17], b"desktop.test");
        assert_eq!(u16::from_be_bytes([request[17], request[18]]), 3390);
        stream
            .write_all(&[5, 0, 0, 1, 127, 0, 0, 1, 0, 0])
            .await
            .unwrap();
        let mut payload = [0; 4];
        stream.read_exact(&mut payload).await.unwrap();
        assert_eq!(&payload, b"ping");
        stream.write_all(b"pong").await.unwrap();
    });
    let mut stream = tokio::time::timeout(Duration::from_secs(2), connect_rdp_transport(&config))
        .await
        .unwrap()
        .unwrap();
    stream.write_all(b"ping").await.unwrap();
    let mut response = [0; 4];
    stream.read_exact(&mut response).await.unwrap();
    assert_eq!(&response, b"pong");
    assert_eq!(config.destination.host(), "desktop.test");
    assert_eq!(config.destination.port(), 3390);
    assert!(config.connector.enable_tls && config.connector.enable_credssp);
    server.await.unwrap();
}

#[tokio::test]
async fn closing_rdp_during_socks_handshake_releases_transport() {
    use tokio::{io::AsyncReadExt, net::TcpListener};
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let config = proxy_client_config(listener.local_addr().unwrap().port());
    let (input_tx, mut input_rx) = tokio_mpsc::unbounded_channel();
    let close_tx = input_tx.clone();
    let (output_tx, _output_rx) = client_rdp_output_channel(1);
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut greeting = [0; 4];
        stream.read_exact(&mut greeting).await.unwrap();
        close_tx.send(RdpInputEvent::Close).unwrap();
        let mut byte = [0];
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), stream.read(&mut byte))
                .await
                .unwrap()
                .unwrap(),
            0
        );
    });
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        connect_native_rdp(&config, &mut input_rx, input_tx, output_tx),
    )
    .await
    .unwrap();
    assert!(result.is_err());
    assert!(result.err().unwrap().to_string().contains("canceled"));
    server.await.unwrap();
}

#[test]
fn clipboard_text_preserves_code_whitespace_and_unicode_in_windows_format() {
    let (input_tx, mut input_rx) = tokio_mpsc::unbounded_channel();
    let (output_tx, _output_rx) = client_rdp_output_channel(RDP_CLIENT_OUTPUT_QUEUE_CAPACITY);
    let mut backend = ClientClipboardBackend::new(
        input_tx,
        output_tx,
        RemoteDesktopSessionOptions::default().clipboard,
    );
    backend.set_local_text("one\n\t中文🦀\r\ntwo\rthree\n".repeat(512));
    backend.on_ready();
    let RdpInputEvent::Clipboard(ClipboardMessage::SendInitiateCopy(formats)) =
        input_rx.try_recv().unwrap()
    else {
        panic!("expected cached clipboard format advertisement");
    };
    assert_eq!(
        formats.iter().map(|format| format.id).collect::<Vec<_>>(),
        [
            ClipboardFormatId::CF_UNICODETEXT,
            ClipboardFormatId::CF_TEXT
        ]
    );
    assert_eq!(
        preferred_text_clipboard_format(&formats),
        Some(ClipboardFormatId::CF_UNICODETEXT)
    );
    backend.on_format_data_request(FormatDataRequest {
        format: ClipboardFormatId::CF_UNICODETEXT,
    });
    let expected = "one\r\n\t中文🦀\r\ntwo\r\nthree\r\n".repeat(512);
    match input_rx.try_recv().unwrap() {
        RdpInputEvent::Clipboard(ClipboardMessage::SendFormatData(response)) => {
            assert_eq!(response.to_unicode_string().unwrap(), expected);
        }
        _ => panic!("expected one Unicode clipboard response"),
    }
    assert!(input_rx.try_recv().is_err());
}

#[test]
fn paste_dispatch_preserves_large_text_without_generating_per_character_events() {
    let (input_tx, mut input_rx) = tokio_mpsc::unbounded_channel();
    let mut database = RdpInputDatabase::new();
    let mut mapper = RdpKeyboardInputMapper::default();
    let text = "fn main() {\n\tprintln!(\"中文🦀\");\n}\n".repeat(512);
    let request = RemoteDesktopHelperRequest::PasteText {
        text: text.clone().into(),
    };
    assert!(!format!("{request:?}").contains("println"));
    forward_client_rdp_request(&input_tx, &mut database, &mut mapper, request, false).unwrap();
    match input_rx.try_recv().unwrap() {
        RdpInputEvent::SetClipboardText {
            text: received,
            paste: true,
        } => assert_eq!(received.expose_secret(), text),
        _ => panic!("expected one clipboard paste event"),
    }
    assert!(input_rx.try_recv().is_err());
    forward_client_rdp_request(
        &input_tx,
        &mut database,
        &mut mapper,
        RemoteDesktopHelperRequest::PasteText {
            text: "read-only".into(),
        },
        true,
    )
    .unwrap();
    assert!(input_rx.try_recv().is_err());
}

#[test]
fn clipboard_paste_waits_for_its_ack_and_does_not_replay_rejected_or_replaced_content() {
    let (input_tx, mut input_rx) = tokio_mpsc::unbounded_channel();
    let (output_tx, output_rx) = client_rdp_output_channel(RDP_CLIENT_OUTPUT_QUEUE_CAPACITY);
    let mut backend = ClientClipboardBackend::new(
        input_tx,
        output_tx,
        RemoteDesktopSessionOptions::default().clipboard,
    );
    backend.set_local_text("earlier clipboard synchronization".to_string());
    backend.record_format_list_sent();
    backend.request_text_paste("new paste\n\t中文".into());
    backend.record_format_list_sent();
    backend.on_ready();
    assert!(
        input_rx.try_recv().is_err(),
        "initialization must not re-advertise accepted content"
    );
    backend.on_format_list_response(true);
    assert!(
        input_rx.try_recv().is_err(),
        "an old synchronization acknowledgement must not paste"
    );
    backend.on_format_list_response(true);
    let RdpInputEvent::PasteClipboard(generation) = input_rx.try_recv().unwrap() else {
        panic!("expected one paste shortcut request");
    };
    assert!(backend.take_ready_paste(generation));
    assert!(!backend.take_ready_paste(generation));
    backend.on_format_list_response(true);
    assert!(
        input_rx.try_recv().is_err(),
        "duplicate acknowledgement must not paste twice"
    );

    backend.request_text_paste("rejected".into());
    backend.record_format_list_sent();
    backend.on_format_list_response(false);
    assert!(input_rx.try_recv().is_err());
    assert!(matches!(
        output_rx.control_rx.try_recv().unwrap(),
        ClientRdpOutput::Event(RemoteDesktopHelperEvent::ClipboardTransferFailed { .. })
    ));

    backend.request_text_paste("superseded".into());
    backend.record_format_list_sent();
    backend.set_local_text("clipboard only".to_string());
    backend.record_format_list_sent();
    backend.on_format_list_response(true);
    backend.on_format_list_response(true);
    assert!(
        input_rx.try_recv().is_err(),
        "clipboard synchronization must not revive a cancelled paste"
    );

    backend.request_text_paste("waiting shortcut".into());
    backend.record_format_list_sent();
    backend.on_format_list_response(true);
    let RdpInputEvent::PasteClipboard(generation) = input_rx.try_recv().unwrap() else {
        panic!("expected paste");
    };
    backend.set_local_text("changed before shortcut delivery".to_string());
    assert!(!backend.take_ready_paste(generation));
}

#[test]
fn clipboard_paste_shortcut_is_one_complete_control_v_sequence() {
    use ironrdp::pdu::input::fast_path::KeyboardFlags;
    assert_eq!(
        rdp_paste_input_events().as_slice(),
        &[
            FastPathInputEvent::KeyboardEvent(KeyboardFlags::empty(), 0x1d),
            FastPathInputEvent::KeyboardEvent(KeyboardFlags::empty(), 0x2f),
            FastPathInputEvent::KeyboardEvent(KeyboardFlags::RELEASE, 0x2f),
            FastPathInputEvent::KeyboardEvent(KeyboardFlags::RELEASE, 0x1d),
        ]
    );
}

fn clipboard_test_stage(
    files: bool,
) -> (
    ActiveStage,
    tokio_mpsc::UnboundedReceiver<RdpInputEvent>,
    ClientRdpOutputSender,
    ClientRdpOutputReceiver,
) {
    let (input_tx, input_rx) = tokio_mpsc::unbounded_channel();
    let (output_tx, output_rx) = client_rdp_output_channel(RDP_CLIENT_OUTPUT_QUEUE_CAPACITY);
    let mut options = RemoteDesktopSessionOptions::default().clipboard;
    options.files = files;
    let backend = ClientClipboardBackend::new(input_tx, output_tx.clone(), options);
    let mut static_channels = ironrdp::svc::StaticChannelSet::new();
    static_channels.insert(CliprdrClient::new(Box::new(backend)));
    static_channels.attach_channel_id(std::any::TypeId::of::<CliprdrClient>(), 1004);
    let stage = ActiveStageBuilder {
        static_channels,
        user_channel_id: 1002,
        io_channel_id: 1003,
        message_channel_id: None,
        share_id: 1,
        compression_type: None,
        enable_server_pointer: false,
        pointer_software_rendering: false,
    }
    .build();
    (stage, input_rx, output_tx, output_rx)
}

fn receive_clipboard_pdu(stage: &mut ActiveStage, pdu: ironrdp::cliprdr::pdu::ClipboardPdu<'_>) {
    use ironrdp::svc::SvcProcessor as _;
    let payload = ironrdp_core::encode_vec(&pdu).unwrap();
    stage
        .get_svc_processor_mut::<CliprdrClient>()
        .unwrap()
        .process(&payload)
        .unwrap();
}

fn assert_paste_shortcut_ready(
    stage: &mut ActiveStage,
    input_rx: &mut tokio_mpsc::UnboundedReceiver<RdpInputEvent>,
) {
    let RdpInputEvent::PasteClipboard(generation) = input_rx.try_recv().unwrap() else {
        panic!("the acknowledged format list must release the paste shortcut");
    };
    assert!(
        stage
            .get_svc_processor_mut::<CliprdrClient>()
            .unwrap()
            .downcast_backend_mut::<ClientClipboardBackend>()
            .unwrap()
            .take_ready_paste(generation)
    );
}

#[test]
fn clipboard_synced_before_monitor_ready_still_completes_the_handshake_and_pastes() {
    use ironrdp::cliprdr::pdu::{ClipboardPdu, FormatListResponse};

    #[derive(Clone, Copy, Debug)]
    enum Early {
        Nothing,
        Text,
        Image,
        Paste,
    }
    for early in [Early::Nothing, Early::Text, Early::Image, Early::Paste] {
        let (mut stage, mut input_rx, output_tx, _output_rx) = clipboard_test_stage(false);
        // The host pushes the local clipboard as soon as the first frame arrives.
        let sent = match early {
            Early::Nothing => Vec::new(),
            Early::Text => {
                advertise_local_clipboard_text(&mut stage, "early".into(), false, &output_tx)
                    .unwrap()
            }
            Early::Image => advertise_local_clipboard_data(
                &mut stage,
                RemoteDesktopClipboardData {
                    format: RemoteDesktopClipboardFormat::ImagePng,
                    bytes: tiny_png_bytes(),
                },
            )
            .unwrap(),
            Early::Paste => {
                advertise_local_clipboard_text(&mut stage, "early".into(), true, &output_tx)
                    .unwrap()
            }
        };
        assert!(sent.is_empty(), "{early:?}: sent before Monitor Ready");

        receive_clipboard_pdu(&mut stage, ClipboardPdu::MonitorReady);
        let RdpInputEvent::Clipboard(message) = input_rx.try_recv().unwrap() else {
            panic!("{early:?}: Monitor Ready must request the initial format list");
        };
        let reply = process_clipboard_message(&mut stage, message).unwrap();
        assert!(
            !reply.is_empty(),
            "{early:?}: Monitor Ready was not answered"
        );
        receive_clipboard_pdu(
            &mut stage,
            ClipboardPdu::FormatListResponse(FormatListResponse::Ok),
        );
        if matches!(early, Early::Paste) {
            assert_paste_shortcut_ready(&mut stage, &mut input_rx);
        }
        assert!(input_rx.try_recv().is_err(), "{early:?}");

        let sent =
            advertise_local_clipboard_text(&mut stage, "later".into(), true, &output_tx).unwrap();
        assert!(!sent.is_empty(), "{early:?}");
        receive_clipboard_pdu(
            &mut stage,
            ClipboardPdu::FormatListResponse(FormatListResponse::Ok),
        );
        assert_paste_shortcut_ready(&mut stage, &mut input_rx);
    }
}

#[test]
fn clipboard_files_wait_for_initial_ack_and_only_the_latest_offer_is_advertised() {
    use ironrdp::cliprdr::pdu::{ClipboardPdu, FormatListResponse};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("example.txt");
    std::fs::write(&path, b"example").unwrap();
    let file_format: Vec<_> = "FileGroupDescriptorW"
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    for replace in [false, true] {
        let (mut stage, mut rx, tx, output) = clipboard_test_stage(true);
        assert!(
            advertise_local_clipboard_files(&mut stage, "early".into(), vec![path.clone()])
                .unwrap()
                .is_empty()
        );
        assert!(output.control_rx.try_recv().is_err());
        receive_clipboard_pdu(&mut stage, ClipboardPdu::MonitorReady);
        let RdpInputEvent::Clipboard(init) = rx.try_recv().unwrap() else {
            panic!("missing initialization")
        };
        let initial = process_clipboard_message(&mut stage, init).unwrap();
        assert!(
            matches!(initial.as_slice(), [ActiveStageOutput::ResponseFrame(frame)]
            if !frame.windows(file_format.len()).any(|w| w == file_format))
        );
        if replace {
            assert!(
                advertise_local_clipboard_data(
                    &mut stage,
                    RemoteDesktopClipboardData::new(
                        RemoteDesktopClipboardFormat::ImagePng,
                        tiny_png_bytes()
                    )
                )
                .unwrap()
                .is_empty()
            );
            assert!(
                advertise_local_clipboard_text(&mut stage, "latest".into(), true, &tx)
                    .unwrap()
                    .is_empty()
            );
        }
        receive_clipboard_pdu(
            &mut stage,
            ClipboardPdu::FormatListResponse(FormatListResponse::Ok),
        );
        let RdpInputEvent::Clipboard(update) = rx.try_recv().unwrap() else {
            panic!("missing deferred offer")
        };
        let reply = process_clipboard_message(&mut stage, update).unwrap();
        assert!(
            matches!(reply.as_slice(), [ActiveStageOutput::ResponseFrame(frame)]
            if frame.windows(file_format.len()).any(|w| w == file_format) != replace)
        );
        assert!(rx.try_recv().is_err(), "initial ACK must not trigger paste");
        receive_clipboard_pdu(
            &mut stage,
            ClipboardPdu::FormatListResponse(FormatListResponse::Ok),
        );
        if replace {
            assert_paste_shortcut_ready(&mut stage, &mut rx);
        }
        assert!(rx.try_recv().is_err());
        assert!(output.control_rx.try_recv().is_err());
    }
}
