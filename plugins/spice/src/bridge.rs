// Copyright (C) 2026 AnalyseDeCircuit
// SPDX-License-Identifier: GPL-3.0-only

use std::collections::HashMap;
use std::path::PathBuf;

use oxide_spice_helper_protocol::{
    HelperButtonState, HelperChannelCapabilities, HelperChannelSubscriptions,
    HelperClipboardFormat, HelperClipboardSelection, HelperConnectOptions, HelperDisplayConfig,
    HelperEndpoint, HelperErrorCategory, HelperEvent, HelperFileTransferState,
    HelperImageCompression, HelperKeyState, HelperMonitor, HelperMouseButton, HelperRequest,
    HelperSecret, HelperStatus, HelperTransportSecurity, HelperVideoCodec,
};
use oxideterm_remote_desktop::{
    NegotiatedCapabilities, NegotiatedCapabilityStatus, RemoteDesktopClipboardData,
    RemoteDesktopClipboardFormat, RemoteDesktopCursorShape, RemoteDesktopEndpoint,
    RemoteDesktopErrorCategory, RemoteDesktopFileTransferFailureKind, RemoteDesktopFrame,
    RemoteDesktopFrameCompression, RemoteDesktopFrameFormat, RemoteDesktopFrameUpdate,
    RemoteDesktopHelperEvent, RemoteDesktopHelperRequest, RemoteDesktopKeyState,
    RemoteDesktopLockKeys, RemoteDesktopMonitorLayout, RemoteDesktopMouseButton,
    RemoteDesktopMouseButtonState, RemoteDesktopRect, RemoteDesktopSecret,
    RemoteDesktopSessionOptions, RemoteDesktopSessionStatus, RemoteDesktopSize,
    RemoteDesktopSpiceCompression, RemoteDesktopSpiceVideoCodec,
};

use crate::scancodes::dom_code_to_xt_scancode;

pub(crate) struct SpiceConnectConfig {
    pub(crate) endpoint: RemoteDesktopEndpoint,
    pub(crate) transport_endpoint: Option<RemoteDesktopEndpoint>,
    pub(crate) shared_folder: Option<PathBuf>,
    pub(crate) shared_folder_writable: bool,
    pub(crate) read_only: bool,
    pub(crate) session_options: RemoteDesktopSessionOptions,
    pub(crate) initial_size: RemoteDesktopSize,
    pub(crate) monitor_layout: RemoteDesktopMonitorLayout,
}

pub(crate) fn build_connect_options(
    config: &SpiceConnectConfig,
    password: Option<&RemoteDesktopSecret>,
) -> Result<HelperConnectOptions, String> {
    let spice = &config.session_options.spice;
    let connect_endpoint = config.transport_endpoint.as_ref().unwrap_or(&config.endpoint);
    let tls_port = spice.tls_port.unwrap_or(0);

    let endpoint = if !spice.proxy.trim().is_empty() {
        parse_spice_proxy_endpoint(
            spice.proxy.trim(),
            &connect_endpoint.host,
            connect_endpoint.port,
            tls_port,
        )?
    } else if tls_port > 0 {
        HelperEndpoint::ChannelPorts {
            host: connect_endpoint.host.clone(),
            port: connect_endpoint.port,
            tls_port,
            secure_channels: Vec::new(),
        }
    } else {
        HelperEndpoint::Tcp {
            host: connect_endpoint.host.clone(),
            port: connect_endpoint.port,
        }
    };

    let transport_security = build_transport_security(config)?;
    let ticket = HelperSecret::new(
        password
            .map(|secret| secret.expose_secret())
            .unwrap_or_default(),
    );
    let subscriptions = HelperChannelSubscriptions {
        disabled: Default::default(),
        playback: config.session_options.audio.playback,
        record: false,
        // Keep usbredir subscribed so virtual USB CD-ROM can mount ISOs at runtime.
        usbredir: true,
        smartcard: spice.smartcard,
    };

    Ok(HelperConnectOptions {
        endpoint,
        ticket,
        transport_security,
        sasl: None,
        subscriptions,
        request_migration_tickets: false,
        max_clipboard_bytes: None,
        tls_ciphers: (!spice.tls_ciphers.trim().is_empty())
            .then(|| spice.tls_ciphers.trim().to_string()),
    })
}

fn build_transport_security(config: &SpiceConnectConfig) -> Result<HelperTransportSecurity, String> {
    let spice = &config.session_options.spice;
    let host_subject = (!spice.host_subject.trim().is_empty())
        .then(|| spice.host_subject.trim().to_string());
    let has_ca = !spice.ca_cert_pem.trim().is_empty();
    let wants_tls = spice.tls_port.is_some()
        || has_ca
        || host_subject.is_some()
        || !spice.tls_ciphers.trim().is_empty();
    if !wants_tls {
        return Ok(HelperTransportSecurity::Plain);
    }
    if has_ca {
        let certs = parse_pem_certificates(&spice.ca_cert_pem)?;
        if let Some(subject) = host_subject {
            Ok(HelperTransportSecurity::TlsSubject {
                host_subject: subject,
                root_certificates_der: certs,
            })
        } else {
            Ok(HelperTransportSecurity::Tls {
                server_name: config.endpoint.host.clone(),
                root_certificates_der: certs,
            })
        }
    } else {
        Ok(HelperTransportSecurity::SystemTls {
            server_name: config.endpoint.host.clone(),
            host_subject,
        })
    }
}

fn parse_spice_proxy_endpoint(
    proxy_url: &str,
    target_host: &str,
    target_port: u16,
    tls_port: u16,
) -> Result<HelperEndpoint, String> {
    let (https, rest) = if let Some(rest) = proxy_url.strip_prefix("https://") {
        (true, rest)
    } else if let Some(rest) = proxy_url.strip_prefix("http://") {
        (false, rest)
    } else {
        (false, proxy_url)
    };
    let authority = rest.split('/').next().unwrap_or("");
    let (auth_part, host_port) = match authority.rsplit_once('@') {
        Some((auth, hp)) => (Some(auth), hp),
        None => (None, authority),
    };
    let default_port = if https { 443 } else { 3128 };
    let parsed_proxy = RemoteDesktopEndpoint::parse_authority(host_port, default_port)
        .ok_or_else(|| "Invalid SPICE proxy URL.".to_string())?;
    let (username, password) = match auth_part {
        Some(auth) => match auth.split_once(':') {
            Some((u, p)) => (
                (!u.is_empty()).then(|| u.to_string()),
                Some(HelperSecret::new(p)),
            ),
            None => ((!auth.is_empty()).then(|| auth.to_string()), None),
        },
        None => (None, None),
    };
    let target = if target_host.contains(':') && !target_host.starts_with('[') {
        format!("[{target_host}]:{target_port}")
    } else {
        format!("{target_host}:{target_port}")
    };
    Ok(HelperEndpoint::HttpConnect {
        proxy_host: parsed_proxy.host,
        proxy_port: parsed_proxy.port,
        target: HelperSecret::new(target),
        tls_port,
        https,
        username,
        password,
    })
}

pub(crate) fn parse_pem_certificates(pem: &str) -> Result<Vec<Vec<u8>>, String> {
    const BEGIN: &str = "-----BEGIN CERTIFICATE-----";
    const END: &str = "-----END CERTIFICATE-----";
    let mut certs = Vec::new();
    let mut rest = pem;
    while let Some(start) = rest.find(BEGIN) {
        let after_begin = &rest[start + BEGIN.len()..];
        let end = after_begin
            .find(END)
            .ok_or_else(|| "Unterminated PEM certificate block.".to_string())?;
        let body = &after_begin[..end];
        certs.push(decode_base64_ignoring_whitespace(body)?);
        rest = &after_begin[end + END.len()..];
    }
    if certs.is_empty() {
        return Err("No PEM CERTIFICATE blocks found in SPICE CA certificate.".to_string());
    }
    Ok(certs)
}

fn decode_base64_ignoring_whitespace(input: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buf = [0u8; 4];
    let mut count = 0usize;
    let mut pad = 0usize;
    for byte in input.bytes() {
        if byte.is_ascii_whitespace() {
            continue;
        }
        let val = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => {
                pad += 1;
                0
            }
            _ => return Err("Invalid base64 character in SPICE CA certificate.".to_string()),
        };
        buf[count] = val;
        count += 1;
        if count == 4 {
            let n = (u32::from(buf[0]) << 18)
                | (u32::from(buf[1]) << 12)
                | (u32::from(buf[2]) << 6)
                | u32::from(buf[3]);
            out.push(((n >> 16) & 0xff) as u8);
            if pad < 2 {
                out.push(((n >> 8) & 0xff) as u8);
            }
            if pad < 1 {
                out.push((n & 0xff) as u8);
            }
            count = 0;
            pad = 0;
        }
    }
    if count != 0 {
        return Err("Truncated base64 block in SPICE CA certificate.".to_string());
    }
    Ok(out)
}

pub(crate) fn map_compression(
    value: RemoteDesktopSpiceCompression,
) -> Option<HelperImageCompression> {
    match value {
        RemoteDesktopSpiceCompression::Auto => Some(HelperImageCompression::AutoGlz),
        RemoteDesktopSpiceCompression::Off => Some(HelperImageCompression::Off),
        RemoteDesktopSpiceCompression::Glz => Some(HelperImageCompression::Glz),
        RemoteDesktopSpiceCompression::Lz => Some(HelperImageCompression::Lz),
        RemoteDesktopSpiceCompression::Quic => Some(HelperImageCompression::Quic),
        RemoteDesktopSpiceCompression::Lz4 => Some(HelperImageCompression::Lz4),
    }
}

pub(crate) fn map_video_codecs(
    value: RemoteDesktopSpiceVideoCodec,
) -> Option<Vec<HelperVideoCodec>> {
    match value {
        RemoteDesktopSpiceVideoCodec::Auto => None,
        RemoteDesktopSpiceVideoCodec::Mjpeg => Some(vec![HelperVideoCodec::Mjpeg]),
        RemoteDesktopSpiceVideoCodec::Vp8 => Some(vec![HelperVideoCodec::Vp8]),
        RemoteDesktopSpiceVideoCodec::H264 => Some(vec![HelperVideoCodec::H264]),
        RemoteDesktopSpiceVideoCodec::Vp9 => Some(vec![HelperVideoCodec::Vp9]),
    }
}

pub(crate) fn map_error_category(category: HelperErrorCategory) -> RemoteDesktopErrorCategory {
    match category {
        HelperErrorCategory::Configuration => RemoteDesktopErrorCategory::Configuration,
        HelperErrorCategory::Network | HelperErrorCategory::RemoteDisconnect => {
            RemoteDesktopErrorCategory::Network
        }
        HelperErrorCategory::Cancelled => RemoteDesktopErrorCategory::Unknown,
        HelperErrorCategory::Authentication => RemoteDesktopErrorCategory::Authentication,
        HelperErrorCategory::Tls
        | HelperErrorCategory::Unsupported
        | HelperErrorCategory::Protocol
        | HelperErrorCategory::Negotiation
        | HelperErrorCategory::ResourceLimit
        | HelperErrorCategory::Internal => RemoteDesktopErrorCategory::Protocol,
    }
}

pub(crate) fn capabilities_from_spice(
    caps: &HelperChannelCapabilities,
    encrypted: bool,
) -> NegotiatedCapabilities {
    let status = |ok: bool| {
        if ok {
            NegotiatedCapabilityStatus::Supported
        } else {
            NegotiatedCapabilityStatus::Unsupported
        }
    };
    NegotiatedCapabilities {
        encrypted: status(encrypted),
        resize: status(caps.agent),
        multi_monitor: status(caps.agent),
        extended_clipboard: status(caps.agent),
        spice_webdav: status(!caps.webdav_channel_ids.is_empty()),
        spice_usb_cdrom: status(!caps.usbredir_channel_ids.is_empty()),
        spice_usb_redirection: NegotiatedCapabilityStatus::Unsupported,
        spice_file_upload: status(caps.agent),
        ..NegotiatedCapabilities::default()
    }
}

pub(crate) struct SpiceSessionBridge {
    config: SpiceConnectConfig,
    encrypted: bool,
    announced_connected: bool,
    mouse_buttons_mask: u16,
    last_pointer: (u32, u32),
    usbredir_channel_ids: Vec<u8>,
    webdav_channel_ids: Vec<u8>,
    mounted_iso_channel: Option<u8>,
    local_clipboard_text: Option<String>,
    local_clipboard_image: Option<(HelperClipboardFormat, Vec<u8>)>,
    next_transfer_id: u64,
    transfer_id_to_host: HashMap<u64, (String, String, u64)>,
    host_to_transfer_ids: HashMap<String, Vec<u64>>,
}

impl SpiceSessionBridge {
    pub(crate) fn new(config: SpiceConnectConfig) -> Self {
        let spice = &config.session_options.spice;
        let encrypted = spice.tls_port.is_some()
            || !spice.ca_cert_pem.trim().is_empty()
            || !spice.host_subject.trim().is_empty()
            || !spice.tls_ciphers.trim().is_empty();
        Self {
            config,
            encrypted,
            announced_connected: false,
            mouse_buttons_mask: 0,
            last_pointer: (0, 0),
            usbredir_channel_ids: Vec::new(),
            webdav_channel_ids: Vec::new(),
            mounted_iso_channel: None,
            local_clipboard_text: None,
            local_clipboard_image: None,
            next_transfer_id: 1,
            transfer_id_to_host: HashMap::new(),
            host_to_transfer_ids: HashMap::new(),
        }
    }

    pub(crate) fn handle_spice_event(
        &mut self,
        event: HelperEvent,
    ) -> (Vec<RemoteDesktopHelperEvent>, Vec<HelperRequest>) {
        let mut out_events = Vec::new();
        let mut out_requests = Vec::new();
        match event {
            HelperEvent::Status { status, message } => {
                let mapped = match status {
                    HelperStatus::Connecting => RemoteDesktopSessionStatus::Connecting,
                    HelperStatus::Connected => RemoteDesktopSessionStatus::Connected,
                    HelperStatus::Closing | HelperStatus::Disconnected => {
                        RemoteDesktopSessionStatus::Disconnected
                    }
                    HelperStatus::Failed => RemoteDesktopSessionStatus::Failed,
                };
                out_events.push(RemoteDesktopHelperEvent::Status {
                    status: mapped,
                    message,
                });
            }
            HelperEvent::Connected { capabilities, .. } => {
                self.usbredir_channel_ids = capabilities.usbredir_channel_ids.clone();
                self.webdav_channel_ids = capabilities.webdav_channel_ids.clone();
                out_events.push(RemoteDesktopHelperEvent::CapabilitiesNegotiated {
                    capabilities: capabilities_from_spice(&capabilities, self.encrypted),
                });
                if !self.announced_connected {
                    self.announced_connected = true;
                    out_events.push(RemoteDesktopHelperEvent::Connected {
                        size: self.config.initial_size,
                    });
                }
                // Auto-start WebDAV if the user granted a shared folder for this session.
                if let (Some(root), Some(&channel_id)) = (
                    self.config.shared_folder.clone(),
                    self.webdav_channel_ids.first(),
                ) {
                    out_requests.push(HelperRequest::StartWebDav {
                        channel_id,
                        root,
                        read_only: !self.config.shared_folder_writable,
                    });
                }
                let spice = &self.config.session_options.spice;
                if spice.disable_wallpaper || spice.disable_font_smooth || spice.disable_animation {
                    out_requests.push(HelperRequest::SetDisplayConfig {
                        config: HelperDisplayConfig {
                            disable_wallpaper: spice.disable_wallpaper,
                            disable_font_smooth: spice.disable_font_smooth,
                            disable_animation: spice.disable_animation,
                            color_depth: None,
                        },
                    });
                }
                if spice.image_compression != RemoteDesktopSpiceCompression::Auto
                    || spice.video_codec != RemoteDesktopSpiceVideoCodec::Auto
                {
                    out_requests.push(HelperRequest::SetDisplayQuality {
                        image_compression: map_compression(spice.image_compression),
                        video_codecs: map_video_codecs(spice.video_codec),
                    });
                }
                if !self.config.monitor_layout.monitors.is_empty() {
                    out_requests.push(layout_to_monitor_request(&self.config.monitor_layout));
                } else {
                    out_requests.push(HelperRequest::MonitorLayout {
                        monitors: vec![HelperMonitor {
                            width: self.config.initial_size.width,
                            height: self.config.initial_size.height,
                            depth: 32,
                            x: 0,
                            y: 0,
                            width_mm: None,
                            height_mm: None,
                        }],
                    });
                }
            }
            HelperEvent::Frame {
                graphics_epoch,
                surface_width,
                surface_height,
                rect,
                full_refresh,
                pixels,
                ..
            } => {
                let size = RemoteDesktopSize {
                    width: surface_width,
                    height: surface_height,
                };
                if !self.announced_connected {
                    self.announced_connected = true;
                    out_events.push(RemoteDesktopHelperEvent::Connected { size });
                }
                if full_refresh
                    && rect.x == 0
                    && rect.y == 0
                    && rect.width == surface_width
                    && rect.height == surface_height
                {
                    out_events.push(RemoteDesktopHelperEvent::Frame {
                        frame: RemoteDesktopFrame::new(
                            size,
                            RemoteDesktopFrameFormat::Rgba8,
                            pixels,
                        )
                        .with_graphics_epoch(graphics_epoch),
                    });
                } else {
                    out_events.push(RemoteDesktopHelperEvent::FrameUpdate {
                        update: RemoteDesktopFrameUpdate {
                            size,
                            rect: RemoteDesktopRect::new(
                                rect.x.max(0) as u32,
                                rect.y.max(0) as u32,
                                rect.width,
                                rect.height,
                            ),
                            format: RemoteDesktopFrameFormat::Rgba8,
                            compression: RemoteDesktopFrameCompression::None,
                            bytes: pixels,
                            graphics_epoch,
                            trace_id: None,
                        },
                    });
                }
            }
            HelperEvent::Cursor {
                x,
                y,
                visible,
                width,
                height,
                hot_spot_x,
                hot_spot_y,
                rgba,
                ..
            } => {
                if !visible {
                    out_events.push(RemoteDesktopHelperEvent::CursorHidden);
                } else {
                    if !rgba.is_empty() && width > 0 && height > 0 {
                        out_events.push(RemoteDesktopHelperEvent::CursorShape {
                            shape: RemoteDesktopCursorShape {
                                size: RemoteDesktopSize {
                                    width: u32::from(width),
                                    height: u32::from(height),
                                },
                                hotspot_x: u32::from(hot_spot_x),
                                hotspot_y: u32::from(hot_spot_y),
                                format: RemoteDesktopFrameFormat::Rgba8,
                                bytes: rgba,
                            },
                        });
                    }
                    out_events.push(RemoteDesktopHelperEvent::Cursor {
                        x: x.max(0) as u32,
                        y: y.max(0) as u32,
                        width: u32::from(width),
                        height: u32::from(height),
                    });
                }
            }
            HelperEvent::ClipboardOffer {
                selection, formats, ..
            } => {
                if selection == HelperClipboardSelection::Clipboard {
                    if self.config.session_options.clipboard.text
                        && formats.contains(&HelperClipboardFormat::Utf8Text)
                    {
                        out_requests.push(HelperRequest::ClipboardRequest {
                            selection,
                            format: HelperClipboardFormat::Utf8Text,
                        });
                    } else if self.config.session_options.clipboard.images {
                        for fmt in [
                            HelperClipboardFormat::ImagePng,
                            HelperClipboardFormat::ImageJpeg,
                            HelperClipboardFormat::ImageBmp,
                            HelperClipboardFormat::ImageTiff,
                        ] {
                            if formats.contains(&fmt) {
                                out_requests.push(HelperRequest::ClipboardRequest {
                                    selection,
                                    format: fmt,
                                });
                                break;
                            }
                        }
                    }
                }
            }
            HelperEvent::ClipboardRequest {
                request_id, format, ..
            } => {
                let data = match format {
                    HelperClipboardFormat::Utf8Text => self
                        .local_clipboard_text
                        .as_ref()
                        .map(|t| t.as_bytes().to_vec())
                        .unwrap_or_default(),
                    other => self
                        .local_clipboard_image
                        .as_ref()
                        .filter(|(f, _)| *f == other)
                        .map(|(_, bytes)| bytes.clone())
                        .unwrap_or_default(),
                };
                out_requests.push(HelperRequest::ClipboardProvide { request_id, data });
            }
            HelperEvent::ClipboardData { format, data, .. } => match format {
                HelperClipboardFormat::Utf8Text => {
                    if self.config.session_options.clipboard.text
                        && let Ok(text) = String::from_utf8(data)
                    {
                        out_events.push(RemoteDesktopHelperEvent::ClipboardText { text });
                    }
                }
                HelperClipboardFormat::ImagePng
                | HelperClipboardFormat::ImageJpeg
                | HelperClipboardFormat::ImageBmp
                | HelperClipboardFormat::ImageTiff => {
                    if self.config.session_options.clipboard.images {
                        let mapped = match format {
                            HelperClipboardFormat::ImagePng => RemoteDesktopClipboardFormat::ImagePng,
                            HelperClipboardFormat::ImageJpeg => RemoteDesktopClipboardFormat::ImageJpeg,
                            HelperClipboardFormat::ImageBmp => RemoteDesktopClipboardFormat::ImageBmp,
                            _ => RemoteDesktopClipboardFormat::ImageTiff,
                        };
                        out_events.push(RemoteDesktopHelperEvent::ClipboardData {
                            data: RemoteDesktopClipboardData {
                                format: mapped,
                                bytes: data,
                            },
                        });
                    }
                }
                HelperClipboardFormat::FileList => {}
            },
            HelperEvent::FileTransferState {
                transfer_id,
                state,
                accepted_bytes,
                ..
            } => {
                if let Some((host_id, file_name, total_bytes)) =
                    self.transfer_id_to_host.get(&transfer_id).cloned()
                {
                    match state {
                        HelperFileTransferState::Sending => {
                            out_events.push(RemoteDesktopHelperEvent::SpiceFileTransferProgress {
                                transfer_id: host_id,
                                file_name,
                                transferred_bytes: accepted_bytes,
                                total_bytes,
                                completed_files: 0,
                                total_files: 1,
                            });
                        }
                        HelperFileTransferState::Completed => {
                            self.transfer_id_to_host.remove(&transfer_id);
                            out_events.push(RemoteDesktopHelperEvent::SpiceFileTransferCompleted {
                                transfer_id: host_id,
                                file_count: 1,
                            });
                        }
                        HelperFileTransferState::Cancelled => {
                            self.transfer_id_to_host.remove(&transfer_id);
                            out_events.push(RemoteDesktopHelperEvent::SpiceFileTransferFailed {
                                transfer_id: host_id,
                                kind: RemoteDesktopFileTransferFailureKind::Canceled,
                            });
                        }
                        HelperFileTransferState::Failed
                        | HelperFileTransferState::AgentDisconnected => {
                            self.transfer_id_to_host.remove(&transfer_id);
                            out_events.push(RemoteDesktopHelperEvent::SpiceFileTransferFailed {
                                transfer_id: host_id,
                                kind: RemoteDesktopFileTransferFailureKind::Remote,
                            });
                        }
                        _ => {}
                    }
                }
            }
            HelperEvent::Error { category, message } => {
                out_events.push(RemoteDesktopHelperEvent::ConnectionFailure {
                    message,
                    category: Some(map_error_category(category)),
                });
            }
            _ => {}
        }
        (out_events, out_requests)
    }

    pub(crate) fn handle_host_request(
        &mut self,
        request: RemoteDesktopHelperRequest,
    ) -> (Vec<HelperRequest>, Vec<RemoteDesktopHelperEvent>) {
        let mut out_requests = Vec::new();
        let mut out_events = Vec::new();
        match request {
            RemoteDesktopHelperRequest::MouseMove { x, y } if !self.config.read_only => {
                self.last_pointer = (x, y);
                out_requests.push(HelperRequest::PointerPosition {
                    x,
                    y,
                    buttons: self.mouse_buttons_mask,
                    display_id: 0,
                });
            }
            RemoteDesktopHelperRequest::MouseButton { button, state } if !self.config.read_only => {
                let (spice_btn, mask_bit) = match button {
                    RemoteDesktopMouseButton::Left => (HelperMouseButton::Left, 1 << 0),
                    RemoteDesktopMouseButton::Middle => (HelperMouseButton::Middle, 1 << 1),
                    RemoteDesktopMouseButton::Right => (HelperMouseButton::Right, 1 << 2),
                    RemoteDesktopMouseButton::Back => (HelperMouseButton::Side, 1 << 5),
                    RemoteDesktopMouseButton::Forward => (HelperMouseButton::Extra, 1 << 6),
                };
                let spice_state = match state {
                    RemoteDesktopMouseButtonState::Pressed => {
                        self.mouse_buttons_mask |= mask_bit;
                        HelperButtonState::Pressed
                    }
                    RemoteDesktopMouseButtonState::Released => {
                        self.mouse_buttons_mask &= !mask_bit;
                        HelperButtonState::Released
                    }
                };
                out_requests.push(HelperRequest::MouseButton {
                    button: spice_btn,
                    state: spice_state,
                    buttons: self.mouse_buttons_mask,
                });
            }
            RemoteDesktopHelperRequest::Wheel { delta } if !self.config.read_only => {
                if delta.y.abs() >= 0.5 {
                    let btn = if delta.y > 0.0 {
                        HelperMouseButton::WheelUp
                    } else {
                        HelperMouseButton::WheelDown
                    };
                    out_requests.push(HelperRequest::MouseButton {
                        button: btn,
                        state: HelperButtonState::Pressed,
                        buttons: self.mouse_buttons_mask,
                    });
                    out_requests.push(HelperRequest::MouseButton {
                        button: btn,
                        state: HelperButtonState::Released,
                        buttons: self.mouse_buttons_mask,
                    });
                }
            }
            RemoteDesktopHelperRequest::Key { key, state } if !self.config.read_only => {
                if let Some(code) = dom_code_to_xt_scancode(&key.code) {
                    let spice_state = match state {
                        RemoteDesktopKeyState::Pressed => HelperKeyState::Pressed,
                        RemoteDesktopKeyState::Released => HelperKeyState::Released,
                    };
                    out_requests.push(HelperRequest::KeyCode {
                        code,
                        state: spice_state,
                    });
                }
            }
            RemoteDesktopHelperRequest::SynchronizeLockKeys { keys } if !self.config.read_only => {
                out_requests.push(HelperRequest::Modifiers {
                    bits: lock_keys_bits(keys),
                });
            }
            RemoteDesktopHelperRequest::Resize { size, .. } => {
                out_requests.push(HelperRequest::MonitorLayout {
                    monitors: vec![HelperMonitor {
                        width: size.width,
                        height: size.height,
                        depth: 32,
                        x: 0,
                        y: 0,
                        width_mm: None,
                        height_mm: None,
                    }],
                });
            }
            RemoteDesktopHelperRequest::UpdateDisplayLayout { layout } => {
                if !layout.monitors.is_empty() {
                    out_requests.push(layout_to_monitor_request(&layout));
                }
            }
            RemoteDesktopHelperRequest::ClipboardText { text }
                if self.config.session_options.clipboard.text =>
            {
                self.local_clipboard_text = Some(text);
                out_requests.push(HelperRequest::ClipboardOffer {
                    selection: HelperClipboardSelection::Clipboard,
                    formats: vec![HelperClipboardFormat::Utf8Text],
                });
            }
            RemoteDesktopHelperRequest::ClipboardData { data }
                if self.config.session_options.clipboard.images =>
            {
                let format = match data.format {
                    RemoteDesktopClipboardFormat::ImagePng => Some(HelperClipboardFormat::ImagePng),
                    RemoteDesktopClipboardFormat::ImageJpeg => {
                        Some(HelperClipboardFormat::ImageJpeg)
                    }
                    RemoteDesktopClipboardFormat::ImageBmp => Some(HelperClipboardFormat::ImageBmp),
                    RemoteDesktopClipboardFormat::ImageTiff => {
                        Some(HelperClipboardFormat::ImageTiff)
                    }
                    _ => None,
                };
                if let Some(format) = format {
                    self.local_clipboard_image = Some((format, data.bytes));
                    out_requests.push(HelperRequest::ClipboardOffer {
                        selection: HelperClipboardSelection::Clipboard,
                        formats: vec![format],
                    });
                }
            }
            RemoteDesktopHelperRequest::SpiceMountIso { path } => {
                if let Some(&channel_id) = self.usbredir_channel_ids.first() {
                    if let Some(prev) = self.mounted_iso_channel.take() {
                        out_requests.push(HelperRequest::StopVirtualCdrom { channel_id: prev });
                    }
                    let name = path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("image.iso")
                        .to_string();
                    self.mounted_iso_channel = Some(channel_id);
                    out_requests.push(HelperRequest::StartVirtualCdrom { channel_id, path });
                    out_events.push(RemoteDesktopHelperEvent::SpiceIsoStateChanged {
                        mounted_name: Some(name),
                    });
                }
            }
            RemoteDesktopHelperRequest::SpiceEjectIso => {
                if let Some(channel_id) = self.mounted_iso_channel.take() {
                    out_requests.push(HelperRequest::StopVirtualCdrom { channel_id });
                    out_events.push(RemoteDesktopHelperEvent::SpiceIsoStateChanged {
                        mounted_name: None,
                    });
                }
            }
            RemoteDesktopHelperRequest::SpiceUploadLocalFiles {
                transfer_id,
                local_paths,
            } if !self.config.read_only => {
                let mut internal_ids = Vec::new();
                for path in local_paths {
                    let Ok(meta) = std::fs::metadata(&path) else {
                        out_events.push(RemoteDesktopHelperEvent::SpiceFileTransferFailed {
                            transfer_id: transfer_id.clone(),
                            kind: RemoteDesktopFileTransferFailureKind::Local,
                        });
                        continue;
                    };
                    if !meta.is_file() {
                        continue;
                    }
                    let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
                        continue;
                    };
                    let Ok(bytes) = std::fs::read(&path) else {
                        out_events.push(RemoteDesktopHelperEvent::SpiceFileTransferFailed {
                            transfer_id: transfer_id.clone(),
                            kind: RemoteDesktopFileTransferFailureKind::Local,
                        });
                        continue;
                    };
                    let id = self.next_transfer_id;
                    self.next_transfer_id = self.next_transfer_id.wrapping_add(1).max(1);
                    let size = bytes.len() as u64;
                    self.transfer_id_to_host
                        .insert(id, (transfer_id.clone(), file_name.to_string(), size));
                    internal_ids.push(id);
                    out_requests.push(HelperRequest::FileTransferStart {
                        transfer_id: id,
                        file_name: file_name.to_string(),
                        size,
                    });
                    for chunk in bytes.chunks(64 * 1024) {
                        out_requests.push(HelperRequest::FileTransferData {
                            transfer_id: id,
                            data: chunk.to_vec(),
                        });
                    }
                    out_requests.push(HelperRequest::FileTransferFinish { transfer_id: id });
                }
                if !internal_ids.is_empty() {
                    self.host_to_transfer_ids.insert(transfer_id, internal_ids);
                }
            }
            RemoteDesktopHelperRequest::SpiceCancelFileTransfer { transfer_id } => {
                if let Some(ids) = self.host_to_transfer_ids.remove(&transfer_id) {
                    for id in ids {
                        out_requests.push(HelperRequest::FileTransferCancel { transfer_id: id });
                    }
                }
            }
            RemoteDesktopHelperRequest::SpiceSetDisplayTuning {
                image_compression,
                video_codec,
            } => {
                out_requests.push(HelperRequest::SetDisplayQuality {
                    image_compression: map_compression(image_compression),
                    video_codecs: map_video_codecs(video_codec),
                });
            }
            RemoteDesktopHelperRequest::Close => {
                out_requests.push(HelperRequest::Close);
            }
            _ => {}
        }
        (out_requests, out_events)
    }
}

fn lock_keys_bits(keys: RemoteDesktopLockKeys) -> u16 {
    let mut bits = 0u16;
    if keys.scroll_lock {
        bits |= 1 << 0;
    }
    if keys.num_lock {
        bits |= 1 << 1;
    }
    if keys.caps_lock {
        bits |= 1 << 2;
    }
    bits
}

fn layout_to_monitor_request(layout: &RemoteDesktopMonitorLayout) -> HelperRequest {
    let monitors = layout
        .monitors
        .iter()
        .map(|m| HelperMonitor {
            width: m.width,
            height: m.height,
            depth: 32,
            x: m.left,
            y: m.top,
            width_mm: m.physical_width_mm.and_then(|v| u16::try_from(v).ok()),
            height_mm: m.physical_height_mm.and_then(|v| u16::try_from(v).ok()),
        })
        .collect();
    HelperRequest::MonitorLayout { monitors }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_tls_and_proxy_connect_options_without_leaking_ticket() {
        let mut opts = RemoteDesktopSessionOptions::default();
        opts.spice.tls_port = Some(61000);
        opts.spice.host_subject = "CN=pve.test".into();
        opts.spice.proxy = "http://user:pass@proxy.test:3128".into();
        opts.spice.tls_ciphers = "ECDHE-RSA-AES128-GCM-SHA256".into();
        let cfg = SpiceConnectConfig {
            endpoint: RemoteDesktopEndpoint::new("pve.test", 5900),
            transport_endpoint: None,
            shared_folder: None,
            shared_folder_writable: false,
            read_only: false,
            session_options: opts,
            initial_size: RemoteDesktopSize {
                width: 1280,
                height: 720,
            },
            monitor_layout: RemoteDesktopMonitorLayout::default(),
        };
        let secret = RemoteDesktopSecret::new("my-spice-ticket");
        let connect = build_connect_options(&cfg, Some(&secret)).unwrap();
        assert_eq!(
            connect.tls_ciphers.as_deref(),
            Some("ECDHE-RSA-AES128-GCM-SHA256")
        );
        assert!(matches!(
            connect.endpoint,
            HelperEndpoint::HttpConnect {
                proxy_port: 3128,
                tls_port: 61000,
                https: false,
                ..
            }
        ));
        assert!(!format!("{connect:?}").contains("my-spice-ticket"));
    }

    #[test]
    fn parses_pem_certificate_blocks() {
        let pem = "-----BEGIN CERTIFICATE-----\nAQID\n-----END CERTIFICATE-----\n";
        let certs = parse_pem_certificates(pem).unwrap();
        assert_eq!(certs, vec![vec![1, 2, 3]]);
    }
}
