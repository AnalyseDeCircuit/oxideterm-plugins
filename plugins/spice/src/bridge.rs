// Copyright (C) 2026 AnalyseDeCircuit
// SPDX-License-Identifier: GPL-3.0-only

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io::Read as _;
use std::path::PathBuf;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::Instant;

use oxide_spice_helper_protocol::{
    HelperAgentStateKind, HelperButtonState, HelperChannelCapabilities, HelperChannelSubscriptions,
    HelperClipboardFormat, HelperClipboardSelection, HelperConnectOptions, HelperDisplayConfig,
    HelperEndpoint, HelperErrorCategory, HelperEvent, HelperFileTransferState,
    HelperImageCompression, HelperKeyState, HelperMonitor, HelperMouseButton, HelperMouseMode,
    HelperPlaybackStateKind, HelperRecordStateKind, HelperRequest, HelperSecret, HelperStatus,
    HelperTransportSecurity, HelperVideoCodec,
};
use oxideterm_pcm_audio::{HostAudioRoutingBridge, PcmS16LeCapture, PcmS16LePlayback};
use oxideterm_remote_desktop::{
    NegotiatedCapabilities, NegotiatedCapabilityStatus, RemoteDesktopClipboardData,
    RemoteDesktopClipboardFormat, RemoteDesktopCursorShape, RemoteDesktopEndpoint,
    RemoteDesktopErrorCategory, RemoteDesktopFileTransferFailureKind, RemoteDesktopFrame,
    RemoteDesktopFrameFormat, RemoteDesktopFrameUpdate, RemoteDesktopHelperEvent,
    RemoteDesktopHelperRequest, RemoteDesktopKeyState, RemoteDesktopLockKeys,
    RemoteDesktopMonitorLayout, RemoteDesktopMouseButton, RemoteDesktopMouseButtonState,
    RemoteDesktopPointerMode, RemoteDesktopRect, RemoteDesktopSecret, RemoteDesktopSessionOptions,
    RemoteDesktopSessionStatus, RemoteDesktopSize, RemoteDesktopSpiceCompression,
    RemoteDesktopSpiceVideoCodec,
};
use tokio::sync::mpsc::Sender as TokioSender;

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
    } else if let Some(tunnel) = &config.transport_endpoint {
        // SSH tunnel listeners already forward to the remote target port (including
        // explicit TLS ports), so dial the tunnel listener host and port verbatim.
        HelperEndpoint::Tcp {
            host: tunnel.host.clone(),
            port: tunnel.port,
        }
    } else if tls_port > 0 {
        // Direct TLS connections connect straight to the TLS port; ChannelPorts
        // with an empty secure_channels list is rejected by OxideSpice.
        HelperEndpoint::Tcp {
            host: config.endpoint.host.clone(),
            port: tls_port,
        }
    } else {
        HelperEndpoint::Tcp {
            host: config.endpoint.host.clone(),
            port: config.endpoint.port,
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
        record: config.session_options.audio.capture,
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
    let wants_tls = spice.tls_port.is_some_and(|port| port > 0)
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
    // OxideSpice appends `:{tls_port}` when issuing HTTP CONNECT, and Proxmox
    // routing tickets contain colons that must be passed verbatim (not bracketed).
    let effective_tls_port = if tls_port > 0 { tls_port } else { target_port };
    Ok(HelperEndpoint::HttpConnect {
        proxy_host: parsed_proxy.host,
        proxy_port: parsed_proxy.port,
        target: HelperSecret::new(target_host),
        tls_port: effective_tls_port,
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
    use oxide_spice_helper::{SpiceVideoCodec as Codec, supports_video_codec};

    match value {
        RemoteDesktopSpiceVideoCodec::Auto => None,
        RemoteDesktopSpiceVideoCodec::Mjpeg => Some(vec![HelperVideoCodec::Mjpeg]),
        RemoteDesktopSpiceVideoCodec::Vp8 if supports_video_codec(Codec::Vp8) => {
            Some(vec![HelperVideoCodec::Vp8])
        }
        RemoteDesktopSpiceVideoCodec::H264 if supports_video_codec(Codec::H264) => {
            Some(vec![HelperVideoCodec::H264])
        }
        RemoteDesktopSpiceVideoCodec::Vp9 if supports_video_codec(Codec::Vp9) => {
            Some(vec![HelperVideoCodec::Vp9])
        }
        _ => {
            eprintln!(
                "[oxideterm:spice] requested video decoder unavailable in this build; using MJPEG"
            );
            Some(vec![HelperVideoCodec::Mjpeg])
        }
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
        // The helper has an agent handle even when no guest agent is connected.
        resize: NegotiatedCapabilityStatus::Unknown,
        multi_monitor: NegotiatedCapabilityStatus::Unknown,
        extended_clipboard: status(caps.agent),
        spice_webdav: status(!caps.webdav_channel_ids.is_empty()),
        spice_usb_cdrom: status(!caps.usbredir_channel_ids.is_empty()),
        spice_usb_redirection: NegotiatedCapabilityStatus::Unsupported,
        spice_file_upload: status(caps.agent),
        ..NegotiatedCapabilities::default()
    }
}

const SPICE_UPLOAD_CHUNK_BYTES: usize = 64 * 1024;
const SPICE_UPLOAD_MAX_IN_FLIGHT_CHUNKS: usize = 2;
// Stay well below OxideSpice's MAX_HELPER_FILE_TRANSFERS (8) so large batches never hit Protocol errors.
const SPICE_MAX_CONCURRENT_UPLOADS: usize = 4;

type DisplayLayout = (u32, u32, Vec<(u8, u32, u32, u32, u32)>);

struct SpiceDisplaySurface {
    native: Option<Arc<oxideterm_video_decoder::Canvas>>,
    width: u32,
    height: u32,
    pixels: Arc<Vec<u8>>,
}

impl SpiceDisplaySurface {
    fn restore(&mut self) -> bool {
        let Some(source) = &self.native else {
            return true;
        };
        let Ok(pixels) = source.pixels(true) else {
            return false;
        };
        self.pixels = Arc::new(pixels);
        self.native = None;
        true
    }
}

struct QueuedSpiceUpload {
    host_id: String,
    path: PathBuf,
    file_name: String,
    total_bytes: u64,
}

struct PendingSpiceUpload {
    host_id: String,
    file_name: String,
    file: std::fs::File,
    total_bytes: u64,
    sent_bytes: u64,
    finished: bool,
}

struct SpiceUploadBatch {
    total_files: u32,
    completed_files: u32,
    queued_files: u32,
    remaining_ids: HashSet<u64>,
    failed: bool,
}

#[derive(Clone, Default)]
struct AudioChannelGain {
    muted: bool,
    volumes: Vec<u16>,
}

pub(crate) struct CapturedPacket {
    channel_id: u8,
    stream_generation: u64,
    timestamp_ms: u32,
    pcm_s16le: Vec<u8>,
}

struct SpiceRecordChannel {
    stream_generation: u64,
    sample_rate_hz: u32,
    channels: u16,
    muted: Arc<AtomicBool>,
    _capture: PcmS16LeCapture,
}

pub(crate) struct SpiceSessionBridge {
    config: SpiceConnectConfig,
    stager: oxideterm_remote_desktop::graphics::FrameStager,
    staged: Option<oxideterm_remote_desktop::graphics::StagedFrame>,
    encrypted: bool,
    negotiated: Option<NegotiatedCapabilities>,
    announced_connected: bool,
    mouse_mode: Option<HelperMouseMode>,
    mouse_buttons_mask: u16,
    last_pointer: (u32, u32),
    display_topology_origins: HashMap<u8, (u32, u32)>,
    displays: BTreeMap<u8, SpiceDisplaySurface>,
    layout: DisplayLayout,
    sources: HashMap<u8, (u64, u64)>,
    desktop_epoch: u64,
    awaiting_base: bool,
    motion_fraction: (f32, f32),
    shift_keys: u8,
    last_published_frame: Option<(u32, u32, u64)>,
    usbredir_channel_ids: Vec<u8>,
    webdav_channel_ids: Vec<u8>,
    mounted_iso_channel: Option<u8>,
    local_clipboard_text: Option<String>,
    local_clipboard_image: Option<(HelperClipboardFormat, Vec<u8>)>,
    next_transfer_id: u64,
    pending_upload_queue: VecDeque<QueuedSpiceUpload>,
    active_uploads: HashMap<u64, PendingSpiceUpload>,
    upload_batches: HashMap<String, SpiceUploadBatch>,
    record_tx: Option<TokioSender<CapturedPacket>>,
    audio_playback: Option<PcmS16LePlayback>,
    audio_playback_format: Option<(u32, u16)>,
    audio_routing: Option<HostAudioRoutingBridge>,
    audio_muted: bool,
    audio_volumes: Vec<u16>,
    audio_record: HashMap<u8, SpiceRecordChannel>,
    audio_record_settings: HashMap<u8, AudioChannelGain>,
    ctrl_pressed: bool,
}

impl Drop for SpiceSessionBridge {
    fn drop(&mut self) {
        self.stop_audio_playback();
        self.stop_audio_capture();
        self.record_tx = None;
    }
}

impl SpiceSessionBridge {
    pub(crate) fn new(config: SpiceConnectConfig) -> Self {
        let spice = &config.session_options.spice;
        let encrypted = spice.tls_port.is_some_and(|port| port > 0)
            || !spice.ca_cert_pem.trim().is_empty()
            || !spice.host_subject.trim().is_empty()
            || !spice.tls_ciphers.trim().is_empty();
        Self {
            config,
            stager: Default::default(),
            staged: None,
            encrypted,
            negotiated: None,
            announced_connected: false,
            mouse_mode: None,
            mouse_buttons_mask: 0,
            last_pointer: (0, 0),
            display_topology_origins: HashMap::new(),
            displays: BTreeMap::new(),
            layout: DisplayLayout::default(),
            sources: HashMap::new(),
            desktop_epoch: 0,
            awaiting_base: false,
            motion_fraction: (0., 0.),
            shift_keys: 0,
            last_published_frame: None,
            usbredir_channel_ids: Vec::new(),
            webdav_channel_ids: Vec::new(),
            mounted_iso_channel: None,
            local_clipboard_text: None,
            local_clipboard_image: None,
            next_transfer_id: 1,
            pending_upload_queue: VecDeque::new(),
            active_uploads: HashMap::new(),
            upload_batches: HashMap::new(),
            record_tx: None,
            audio_playback: None,
            audio_playback_format: None,
            audio_routing: None,
            audio_muted: false,
            audio_volumes: Vec::new(),
            audio_record: HashMap::new(),
            audio_record_settings: HashMap::new(),
            ctrl_pressed: false,
        }
    }

    pub(crate) fn with_host_audio_routing(
        mut self,
        bridge: Option<HostAudioRoutingBridge>,
    ) -> Self {
        self.audio_routing = bridge;
        self
    }

    pub(crate) fn with_record_tx(mut self, tx: TokioSender<CapturedPacket>) -> Self {
        self.record_tx = Some(tx);
        self
    }

    pub(crate) fn with_frame_stager(
        mut self,
        stager: oxideterm_remote_desktop::graphics::FrameStager,
    ) -> Self {
        self.stager = stager;
        self
    }

    pub(crate) fn take_staged(
        &mut self,
    ) -> Option<oxideterm_remote_desktop::graphics::StagedFrame> {
        self.staged.take()
    }

    fn compute_display_layout(&self) -> DisplayLayout {
        if self.displays.is_empty() {
            return (0, 0, Vec::new());
        }
        if self.displays.len() == 1 {
            let (&id, surface) = self.displays.iter().next().unwrap();
            return (
                surface.width,
                surface.height,
                vec![(id, 0, 0, surface.width, surface.height)],
            );
        }
        let origins_distinct = self.displays.keys().all(|id| {
            self.display_topology_origins.contains_key(id)
        }) && {
            let mut seen = HashSet::new();
            self.displays
                .keys()
                .all(|id| seen.insert(self.display_topology_origins[id]))
        };
        let mut raw = Vec::with_capacity(self.displays.len());
        if origins_distinct {
            let min_x = self
                .displays
                .keys()
                .map(|id| self.display_topology_origins[id].0)
                .min()
                .unwrap_or(0);
            let min_y = self
                .displays
                .keys()
                .map(|id| self.display_topology_origins[id].1)
                .min()
                .unwrap_or(0);
            for (&id, surface) in &self.displays {
                let (ox, oy) = self.display_topology_origins[&id];
                raw.push((id, ox - min_x, oy - min_y, surface.width, surface.height));
            }
        } else {
            let mut cursor_x = 0u32;
            for (&id, surface) in &self.displays {
                raw.push((id, cursor_x, 0, surface.width, surface.height));
                cursor_x = cursor_x.saturating_add(surface.width);
            }
        }
        let total_w = raw
            .iter()
            .map(|&(_, x, _, w, _)| x.saturating_add(w))
            .max()
            .unwrap_or(0);
        let total_h = raw
            .iter()
            .map(|&(_, _, y, _, h)| y.saturating_add(h))
            .max()
            .unwrap_or(0);
        (total_w, total_h, raw)
    }

    fn composite_frame(&mut self) -> Option<RemoteDesktopHelperEvent> {
        let size = RemoteDesktopSize {
            width: self.layout.0,
            height: self.layout.1,
        };
        let placements = &self.layout.2;
        let graphics_epoch = self.desktop_epoch;
        if placements.is_empty() || size.width == 0 || size.height == 0 {
            return None;
        }
        if self.displays.values().any(|s| s.native.is_some()) {
            let staged = if let [(id, 0, 0, _, _)] = placements.as_slice() {
                self.displays
                    .get(id)?
                    .native
                    .as_ref()?
                    .stage(&self.stager, graphics_epoch, None)
            } else {
                let mut canvas = oxideterm_video_decoder::Canvas::black(size)?;
                let complete = placements.iter().all(|&(id, x, y, w, h)| {
                    self.displays.get(&id).is_some_and(|s| {
                        let rect = RemoteDesktopRect::new(x, y, w, h);
                        match &s.native {
                            Some(source) => canvas.overlay(rect, source, 0, 0),
                            None => canvas.upload(rect, s.pixels.clone()),
                        }
                    })
                });
                if complete {
                    canvas.stage(&self.stager, graphics_epoch, None)
                } else {
                    None
                }
            };
            if let Some(frame) = staged {
                self.staged = Some(frame);
                self.last_published_frame = Some((size.width, size.height, graphics_epoch));
                return None;
            }
            if !self.displays.values_mut().all(SpiceDisplaySurface::restore) {
                self.awaiting_base = true;
                self.last_published_frame = None;
                return Some(RemoteDesktopHelperEvent::FrameStreamReset { graphics_epoch });
            }
        }
        self.staged = if placements.len() == 1 {
            self.stager.try_stage_desktop(
                size,
                RemoteDesktopFrameFormat::Bgra8,
                graphics_epoch,
                None,
                &self.displays[&placements[0].0].pixels,
            )
        } else {
            self.stager.try_composite(
                size,
                graphics_epoch,
                placements.iter().filter_map(|&(id, x, y, width, height)| {
                    Some((
                        RemoteDesktopRect::new(x, y, width, height),
                        self.displays.get(&id)?.pixels.as_slice(),
                    ))
                }),
            )
        };
        if self.staged.is_some() {
            self.last_published_frame = Some((size.width, size.height, graphics_epoch));
            return None;
        }
        let composite = if placements.len() == 1 {
            (*self.displays[&placements[0].0].pixels).clone()
        } else {
            let total_bytes = (size.width as usize)
                .checked_mul(size.height as usize)?
                .checked_mul(4)?;
            let mut buf = vec![0u8; total_bytes];
            for &(id, px, py, pw, ph) in placements {
                if let Some(surface) = self.displays.get(&id) {
                    blit_pixel_rect(
                        &mut buf,
                        size.width as usize,
                        size.height as usize,
                        &surface.pixels,
                        px as usize,
                        py as usize,
                        pw as usize,
                        ph as usize,
                    );
                }
            }
            buf
        };
        self.last_published_frame = Some((size.width, size.height, graphics_epoch));
        Some(RemoteDesktopHelperEvent::Frame {
            frame: RemoteDesktopFrame::new(size, RemoteDesktopFrameFormat::Bgra8, composite)
                .with_graphics_epoch(graphics_epoch),
        })
    }

    fn route_pointer(&self, x: u32, y: u32) -> (u32, u32, u8) {
        let placements = &self.layout.2;
        for &(id, ox, oy, w, h) in placements {
            if x >= ox && x < ox.saturating_add(w) && y >= oy && y < oy.saturating_add(h) {
                return (x - ox, y - oy, id);
            }
        }
        if let Some(&(id, ox, oy, w, h)) = placements.first() {
            let lx = x.saturating_sub(ox).min(w.saturating_sub(1));
            let ly = y.saturating_sub(oy).min(h.saturating_sub(1));
            return (lx, ly, id);
        }
        (x, y, 0)
    }

    fn ensure_audio_playback(&mut self, sample_rate_hz: u32, channels: u32) -> Option<&mut PcmS16LePlayback> {
        if !self.config.session_options.audio.playback || sample_rate_hz == 0 {
            return None;
        }
        let channels = u16::try_from(channels).ok().filter(|&ch| ch > 0)?;
        if self.audio_playback_format != Some((sample_rate_hz, channels))
            || self.audio_playback.is_none()
        {
            if let Some(old) = self.audio_playback.as_mut() {
                old.stop();
            }
            self.audio_playback = Some(
                PcmS16LePlayback::new(sample_rate_hz, channels)
                    .with_host_audio_routing(self.audio_routing.clone()),
            );
            self.audio_playback_format = Some((sample_rate_hz, channels));
        }
        let playback = self.audio_playback.as_mut()?;
        if let Err(error) = playback.start_background() {
            eprintln!("[oxideterm:spice-audio] failed to start playback worker: {error}");
            return None;
        }
        Some(playback)
    }

    fn stop_audio_playback(&mut self) {
        if let Some(playback) = self.audio_playback.as_mut() {
            playback.stop_background();
        }
    }

    fn ensure_audio_capture(
        &mut self,
        channel_id: u8,
        stream_generation: u64,
        start_timestamp_ms: u32,
        sample_rate_hz: u32,
        channels: u16,
    ) {
        if !self.config.session_options.audio.capture || sample_rate_hz == 0 || channels == 0 {
            return;
        }
        let format_unchanged = self.audio_record.get(&channel_id).is_some_and(|record| {
            record.stream_generation == stream_generation
                && record.sample_rate_hz == sample_rate_hz
                && record.channels == channels
        });
        if format_unchanged {
            return;
        }
        self.audio_record.remove(&channel_id);
        let Some(request_tx) = self.record_tx.clone() else {
            return;
        };
        let muted = Arc::new(AtomicBool::new(
            self.audio_record_settings
                .get(&channel_id)
                .is_some_and(|gain| gain.muted),
        ));
        let capture_muted = muted.clone();
        let capture_started_at = Instant::now();
        let frames_per_packet = usize::try_from(sample_rate_hz / 100)
            .unwrap_or(usize::MAX)
            .max(1);
        match PcmS16LeCapture::start_background(
            sample_rate_hz,
            channels,
            frames_per_packet,
            move |mut pcm_s16le| {
                if capture_muted.load(Ordering::Acquire) {
                    pcm_s16le.fill(0);
                }
                let elapsed_ms =
                    (capture_started_at.elapsed().as_millis() % (u128::from(u32::MAX) + 1)) as u32;
                // Drop late audio rather than stall CPAL or displace a keyboard edge.
                let _ = request_tx.try_send(CapturedPacket {
                    channel_id,
                    stream_generation,
                    timestamp_ms: start_timestamp_ms.wrapping_add(elapsed_ms),
                    pcm_s16le,
                });
            },
        ) {
            Ok(capture) => {
                self.audio_record.insert(
                    channel_id,
                    SpiceRecordChannel {
                        stream_generation,
                        sample_rate_hz,
                        channels,
                        muted,
                        _capture: capture,
                    },
                );
            }
            Err(error) => {
                eprintln!("[oxideterm:spice-audio] failed to start microphone capture: {error}");
            }
        }
    }

    pub(crate) fn record_packet(&self, packet: CapturedPacket) -> Option<HelperRequest> {
        let CapturedPacket {
            channel_id,
            stream_generation,
            timestamp_ms,
            mut pcm_s16le,
        } = packet;
        let active = self.audio_record.get(&channel_id)?;
        if active.stream_generation != stream_generation {
            return None;
        }
        if let Some(gain) = self.audio_record_settings.get(&channel_id) {
            if gain.muted {
                pcm_s16le.fill(0);
            } else {
                apply_spice_pcm_volume(&mut pcm_s16le, active.channels as usize, &gain.volumes);
            }
        }
        Some(HelperRequest::RecordData {
            channel_id,
            timestamp_ms,
            pcm_s16le,
        })
    }

    fn stop_audio_capture(&mut self) {
        self.audio_record.clear();
    }

    pub(crate) fn handle_spice_event(
        &mut self,
        event: HelperEvent,
    ) -> (Vec<RemoteDesktopHelperEvent>, Vec<HelperRequest>) {
        let mut out_events = Vec::new();
        let mut out_requests = Vec::new();
        let (event, native) = match event {
            HelperEvent::NativeFrame { metadata, image } => {
                let Ok(source) = image.downcast::<oxideterm_video_decoder::Canvas>() else {
                    return (out_events, out_requests);
                };
                (*metadata, Some(source))
            }
            event => (event, None),
        };
        match event {
            HelperEvent::NativeFrame { .. } => return (out_events, out_requests),
            HelperEvent::Status { status, message } => {
                let mapped = match status {
                    HelperStatus::Connecting => RemoteDesktopSessionStatus::Connecting,
                    HelperStatus::Connected => RemoteDesktopSessionStatus::Connected,
                    HelperStatus::Closing | HelperStatus::Disconnected => {
                        self.stop_audio_playback();
                        self.stop_audio_capture();
                        RemoteDesktopSessionStatus::Disconnected
                    }
                    HelperStatus::Failed => {
                        self.stop_audio_playback();
                        self.stop_audio_capture();
                        RemoteDesktopSessionStatus::Failed
                    }
                };
                out_events.push(RemoteDesktopHelperEvent::Status {
                    status: mapped,
                    message,
                });
            }
            HelperEvent::Connected { capabilities, .. } => {
                self.usbredir_channel_ids = capabilities.usbredir_channel_ids.clone();
                self.webdav_channel_ids = capabilities.webdav_channel_ids.clone();
                let negotiated = capabilities_from_spice(&capabilities, self.encrypted);
                self.negotiated = Some(negotiated.clone());
                out_events.push(RemoteDesktopHelperEvent::CapabilitiesNegotiated {
                    capabilities: negotiated,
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
            HelperEvent::AgentState { state, features, .. } => {
                let resize = match state {
                    HelperAgentStateKind::Negotiating => NegotiatedCapabilityStatus::Unknown,
                    HelperAgentStateKind::Ready if features.is_some_and(|f| f.monitor_config) => {
                        NegotiatedCapabilityStatus::Supported
                    }
                    _ => NegotiatedCapabilityStatus::Unsupported,
                };
                if let Some(caps) = &mut self.negotiated
                    && caps.resize != resize
                {
                    caps.resize = resize;
                    caps.multi_monitor = resize;
                    out_events.push(RemoteDesktopHelperEvent::CapabilitiesNegotiated {
                        capabilities: caps.clone(),
                    });
                }
            }
            HelperEvent::Topology {
                connection_generation,
                display_channel_id,
                graphics_epoch,
                monitors,
                ..
            } => {
                let source = (connection_generation, graphics_epoch);
                if self
                    .sources
                    .get(&display_channel_id)
                    .is_some_and(|old| *old > source)
                {
                    return (out_events, out_requests);
                }
                let changed = self.sources.insert(display_channel_id, source) != Some(source);
                if let Some(monitor) = monitors.first() {
                    self.display_topology_origins
                        .insert(display_channel_id, (monitor.x, monitor.y));
                } else {
                    self.display_topology_origins.remove(&display_channel_id);
                    self.displays.remove(&display_channel_id);
                }
                let layout = self.compute_display_layout();
                if layout != self.layout || changed {
                    self.layout = layout;
                    if !self.awaiting_base {
                        self.desktop_epoch = self.desktop_epoch.saturating_add(1);
                    }
                    self.last_published_frame = None;
                    if self.layout.2.is_empty() {
                        if self.announced_connected && !self.awaiting_base {
                            self.awaiting_base = true;
                            out_events.push(RemoteDesktopHelperEvent::FrameStreamReset {
                                graphics_epoch: self.desktop_epoch,
                            });
                        }
                    } else {
                        out_events.extend(self.composite_frame());
                    }
                }
            }
            HelperEvent::Frame {
                connection_generation,
                graphics_epoch,
                display_channel_id,
                surface_id,
                surface_width,
                surface_height,
                rect,
                full_refresh,
                mut pixels,
                ..
            } => {
                if surface_id != 0 || surface_width == 0 || surface_height == 0 {
                    return (out_events, out_requests);
                }
                let expected_surface_bytes = match (surface_width as usize)
                    .checked_mul(surface_height as usize)
                    .and_then(|px| px.checked_mul(4))
                {
                    Some(bytes) => bytes,
                    None => return (out_events, out_requests),
                };
                let source = (connection_generation, graphics_epoch);
                if self
                    .sources
                    .get(&display_channel_id)
                    .is_some_and(|old| *old > source)
                {
                    return (out_events, out_requests);
                }
                let source_changed =
                    self.sources.insert(display_channel_id, source) != Some(source);
                // Convert incoming RGBA8 once into GPUI's native opaque BGRA8 order.
                oxideterm_pixels::Transform::RgbaToOpaqueBgra.apply(&mut pixels);
                let is_full_rect = rect.x == 0
                    && rect.y == 0
                    && rect.width == surface_width
                    && rect.height == surface_height;
                let mut layout_changed = false;
                let entry = self.displays.entry(display_channel_id).or_insert_with(|| {
                    layout_changed = true;
                    SpiceDisplaySurface {
                        native: None,
                        width: surface_width,
                        height: surface_height,
                        pixels: Arc::default(),
                    }
                });
                if entry.width != surface_width || entry.height != surface_height {
                    layout_changed = true;
                    entry.width = surface_width;
                    entry.height = surface_height;
                    Arc::make_mut(&mut entry.pixels).clear();
                    entry.native = None;
                }
                let gpu = native.is_some();
                if let Some(source) = native {
                    if !is_full_rect
                        || source.size().width != surface_width
                        || source.size().height != surface_height
                    {
                        return (out_events, out_requests);
                    }
                    if !entry.pixels.is_empty() {
                        entry.pixels = Arc::default();
                    }
                    entry.native = Some(source);
                } else if source_changed || is_full_rect {
                    entry.native = None;
                } else if !entry.restore() {
                    self.awaiting_base = true;
                    self.last_published_frame = None;
                    out_events.push(RemoteDesktopHelperEvent::FrameStreamReset {
                        graphics_epoch: self.desktop_epoch,
                    });
                    return (out_events, out_requests);
                }
                // OxideSpice may merge several CopyBits and paints into one snapshot.
                // Verify it against this display's last pixels before changing the backing.
                let command = (|| {
                    if !self.stager.supports_commands()
                        || self.awaiting_base
                        || layout_changed
                        || source_changed
                        || full_refresh
                        || self.last_published_frame
                            != Some((self.layout.0, self.layout.1, self.desktop_epoch))
                    {
                        return None;
                    }
                    let &(_, ox, oy, _, _) =
                        self.layout.2.iter().find(|p| p.0 == display_channel_id)?;
                    let size = RemoteDesktopSize {
                        width: self.layout.0,
                        height: self.layout.1,
                    };
                    let local = RemoteDesktopRect::new(rect.x, rect.y, rect.width, rect.height);
                    let target = RemoteDesktopRect {
                        x: ox.checked_add(local.x)?,
                        y: oy.checked_add(local.y)?,
                        ..local
                    };
                    if !target.fits_in(size)
                        || self.layout.2.iter().any(|&(id, x, y, w, h)| {
                            id != display_channel_id
                                && x < target.x + target.width
                                && y < target.y + target.height
                                && x.saturating_add(w) > target.x
                                && y.saturating_add(h) > target.y
                        })
                    {
                        return None;
                    }
                    let old = crate::desktop_draw::Rows::new(&entry.pixels, surface_width, local)?;
                    let new = crate::desktop_draw::Rows::new(
                        &pixels,
                        rect.width,
                        RemoteDesktopRect::new(0, 0, rect.width, rect.height),
                    )?;
                    if let Some(draw) = new.solid() {
                        return Some(RemoteDesktopHelperEvent::FrameUpdate {
                            update: draw
                                .update(size, target)
                                .with_graphics_epoch(self.desktop_epoch),
                        });
                    }
                    let RemoteDesktopHelperEvent::FrameUpdateBatch { mut batch } =
                        new.scroll(old, size, target, None)?
                    else {
                        return None;
                    };
                    for update in &mut batch.updates {
                        update.graphics_epoch = self.desktop_epoch;
                    }
                    Some(RemoteDesktopHelperEvent::FrameUpdateBatch { batch })
                })();
                let complete_surface = is_full_rect && pixels.len() == expected_surface_bytes;
                if !complete_surface && !gpu {
                    if source_changed {
                        Arc::make_mut(&mut entry.pixels).clear();
                    }
                    Arc::make_mut(&mut entry.pixels).resize(expected_surface_bytes, 0);
                    blit_pixel_rect(
                        Arc::make_mut(&mut entry.pixels).as_mut_slice(),
                        surface_width as usize,
                        surface_height as usize,
                        &pixels,
                        rect.x.max(0) as usize,
                        rect.y.max(0) as usize,
                        rect.width as usize,
                        rect.height as usize,
                    );
                }

                if layout_changed {
                    self.layout = self.compute_display_layout();
                }
                if !self.awaiting_base && (layout_changed || source_changed) {
                    self.desktop_epoch = self.desktop_epoch.saturating_add(1);
                }
                self.awaiting_base = false;
                let graphics_epoch = self.desktop_epoch;
                let (total_w, total_h, placements) = (self.layout.0, self.layout.1, &self.layout.2);
                let Some(&(_, ox, oy, _, _)) = placements
                    .iter()
                    .find(|&&(id, _, _, _, _)| id == display_channel_id)
                else {
                    return (out_events, out_requests);
                };
                let size = RemoteDesktopSize {
                    width: total_w,
                    height: total_h,
                };
                if !self.announced_connected {
                    self.announced_connected = true;
                    out_events.push(RemoteDesktopHelperEvent::Connected { size });
                }

                if gpu {
                    out_events.extend(self.composite_frame());
                    return (out_events, out_requests);
                }
                let cache_size_matches = self
                    .last_published_frame
                    .is_some_and(|(w, h, _)| w == total_w && h == total_h);
                let emit_full_frame = !cache_size_matches
                    || layout_changed
                    || source_changed
                    || (self.displays.len() == 1 && full_refresh && is_full_rect);

                if complete_surface {
                    // Only inline pixel events need a second owner. Staging, multi-head
                    // composition and draw commands can adopt the decoded surface directly.
                    let surface = self.displays.get_mut(&display_channel_id).unwrap();
                    if (emit_full_frame && placements.len() > 1)
                        || (!emit_full_frame && command.is_some())
                    {
                        surface.pixels = Arc::new(pixels);
                        if emit_full_frame {
                            out_events.extend(self.composite_frame());
                        } else {
                            out_events.extend(command);
                        }
                        return (out_events, out_requests);
                    }
                    if placements.len() == 1
                        && let Some(staged) = self.stager.try_stage_desktop(
                            size,
                            RemoteDesktopFrameFormat::Bgra8,
                            graphics_epoch,
                            None,
                            &pixels,
                        )
                    {
                        surface.pixels = Arc::new(pixels);
                        self.staged = Some(staged);
                        self.last_published_frame = Some((total_w, total_h, graphics_epoch));
                        return (out_events, out_requests);
                    }
                    Arc::make_mut(&mut surface.pixels).clone_from(&pixels);
                }
                if emit_full_frame {
                    if complete_surface {
                        self.last_published_frame = Some((total_w, total_h, graphics_epoch));
                        out_events.push(RemoteDesktopHelperEvent::Frame {
                            frame: RemoteDesktopFrame::new(
                                size,
                                RemoteDesktopFrameFormat::Bgra8,
                                pixels,
                            )
                            .with_graphics_epoch(graphics_epoch),
                        });
                    } else {
                        out_events.extend(self.composite_frame());
                    }
                } else {
                    if let Some(command) = command {
                        out_events.push(command);
                        return (out_events, out_requests);
                    }
                    let dest_x = ox.saturating_add(rect.x.max(0) as u32);
                    let dest_y = oy.saturating_add(rect.y.max(0) as u32);
                    self.last_published_frame = Some((total_w, total_h, graphics_epoch));
                    out_events.push(RemoteDesktopHelperEvent::FrameUpdate {
                        update: RemoteDesktopFrameUpdate::new(
                            size,
                            RemoteDesktopRect::new(dest_x, dest_y, rect.width, rect.height),
                            RemoteDesktopFrameFormat::Bgra8,
                            pixels,
                        )
                        .with_graphics_epoch(graphics_epoch),
                    });
                }
            }
            HelperEvent::Cursor {
                channel_id,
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
                    // Cursor positions are relative to their display, while the host paints one desktop.
                    let origin = if self.displays.len() > 1 {
                        self.layout
                            .2
                            .iter()
                            .copied()
                            .find(|&(id, ..)| id == channel_id)
                            .map(|(_, x, y, ..)| (x, y))
                    } else {
                        Some((0, 0))
                    };
                    if let Some((left, top)) = origin {
                        out_events.push(RemoteDesktopHelperEvent::Cursor {
                            x: left.saturating_add(x.max(0) as u32),
                            y: top.saturating_add(y.max(0) as u32),
                            width: u32::from(width),
                            height: u32::from(height),
                        });
                    }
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
                match state {
                    HelperFileTransferState::Sending => {
                        let mut read_error = None;
                        if let Some(upload) = self.active_uploads.get_mut(&transfer_id) {
                            let (completed_files, total_files) = self
                                .upload_batches
                                .get(&upload.host_id)
                                .map(|b| (b.completed_files, b.total_files))
                                .unwrap_or((0, 1));
                            out_events.push(RemoteDesktopHelperEvent::SpiceFileTransferProgress {
                                transfer_id: upload.host_id.clone(),
                                file_name: upload.file_name.clone(),
                                transferred_bytes: accepted_bytes,
                                total_bytes: upload.total_bytes,
                                completed_files,
                                total_files,
                            });
                            // Stream chunks only after guest enters Sending, staying well inside
                            // OxideSpice's 4-slot per-transfer command queue.
                            let max_ahead = (SPICE_UPLOAD_MAX_IN_FLIGHT_CHUNKS
                                * SPICE_UPLOAD_CHUNK_BYTES) as u64;
                            while !upload.finished
                                && upload.sent_bytes.saturating_sub(accepted_bytes) < max_ahead
                            {
                                let remaining = upload.total_bytes - upload.sent_bytes;
                                if remaining == 0 {
                                    upload.finished = true;
                                    out_requests.push(HelperRequest::FileTransferFinish { transfer_id });
                                    break;
                                }
                                let mut buf = vec![0u8; remaining.min(SPICE_UPLOAD_CHUNK_BYTES as u64) as usize];
                                match upload.file.read(&mut buf) {
                                    Ok(n) if n > 0 => {
                                        buf.truncate(n);
                                        upload.sent_bytes += n as u64;
                                        out_requests.push(HelperRequest::FileTransferData {
                                            transfer_id,
                                            data: buf,
                                        });
                                        if upload.sent_bytes == upload.total_bytes {
                                            upload.finished = true;
                                            out_requests.push(HelperRequest::FileTransferFinish {
                                                transfer_id,
                                            });
                                        }
                                    }
                                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                                    Ok(_) | Err(_) => {
                                        read_error = Some(upload.host_id.clone());
                                        out_requests.push(HelperRequest::FileTransferCancel {
                                            transfer_id,
                                        });
                                        break;
                                    }
                                }
                            }
                        }
                        if let Some(host_id) = read_error {
                            self.active_uploads.remove(&transfer_id);
                            self.fail_upload_batch(
                                &host_id,
                                RemoteDesktopFileTransferFailureKind::Local,
                                &mut out_events,
                                &mut out_requests,
                            );
                            self.pump_upload_queue(&mut out_requests, &mut out_events);
                        }
                    }
                    HelperFileTransferState::Completed => {
                        if let Some(upload) = self.active_uploads.remove(&transfer_id) {
                            let host_id = upload.host_id;
                            let mut finished_batch_count = None;
                            if let Some(batch) = self.upload_batches.get_mut(&host_id) {
                                batch.remaining_ids.remove(&transfer_id);
                                batch.completed_files = batch.completed_files.saturating_add(1);
                                if batch.remaining_ids.is_empty()
                                    && batch.queued_files == 0
                                    && !batch.failed
                                {
                                    finished_batch_count = Some(batch.total_files);
                                }
                            }
                            if let Some(file_count) = finished_batch_count {
                                self.upload_batches.remove(&host_id);
                                out_events.push(
                                    RemoteDesktopHelperEvent::SpiceFileTransferCompleted {
                                        transfer_id: host_id,
                                        file_count,
                                    },
                                );
                            }
                            self.pump_upload_queue(&mut out_requests, &mut out_events);
                        }
                    }
                    HelperFileTransferState::Cancelled => {
                        if let Some(upload) = self.active_uploads.remove(&transfer_id) {
                            self.fail_upload_batch(
                                &upload.host_id,
                                RemoteDesktopFileTransferFailureKind::Canceled,
                                &mut out_events,
                                &mut out_requests,
                            );
                            self.pump_upload_queue(&mut out_requests, &mut out_events);
                        }
                    }
                    HelperFileTransferState::Failed
                    | HelperFileTransferState::AgentDisconnected => {
                        if let Some(upload) = self.active_uploads.remove(&transfer_id) {
                            self.fail_upload_batch(
                                &upload.host_id,
                                RemoteDesktopFileTransferFailureKind::Remote,
                                &mut out_events,
                                &mut out_requests,
                            );
                            self.pump_upload_queue(&mut out_requests, &mut out_events);
                        }
                    }
                    _ => {}
                }
            }
            HelperEvent::VirtualCdromState {
                channel_id,
                mounted_name,
            } => {
                self.mounted_iso_channel = mounted_name.as_ref().map(|_| channel_id);
                out_events.push(RemoteDesktopHelperEvent::SpiceIsoStateChanged { mounted_name });
            }
            HelperEvent::MouseMode { mode } => {
                if self.mouse_mode != Some(mode) {
                    self.motion_fraction = (0., 0.);
                }
                self.mouse_mode = Some(mode);
                let pointer_mode = match mode {
                    HelperMouseMode::Server => RemoteDesktopPointerMode::Relative,
                    HelperMouseMode::Client => RemoteDesktopPointerMode::Absolute,
                };
                out_events.push(RemoteDesktopHelperEvent::PointerMode { mode: pointer_mode });
            }
            HelperEvent::PlaybackSettings {
                channel_id,
                volumes,
                muted,
                ..
            } => {
                self.audio_muted = muted;
                self.audio_volumes = volumes;
                out_events.push(RemoteDesktopHelperEvent::AudioStatus {
                    channel_id,
                    playing: self.audio_playback.is_some(),
                    muted: self.audio_muted,
                    volumes: self.audio_volumes.clone(),
                });
            }
            HelperEvent::PlaybackState {
                channel_id,
                state,
                channels,
                sample_rate_hz,
                ..
            } => match state {
                HelperPlaybackStateKind::Started => {
                    if let (Some(sample_rate_hz), Some(channels)) = (sample_rate_hz, channels) {
                        let _ = self.ensure_audio_playback(sample_rate_hz, channels);
                    }
                    out_events.push(RemoteDesktopHelperEvent::AudioStatus {
                        channel_id,
                        playing: self.audio_playback.is_some(),
                        muted: self.audio_muted,
                        volumes: self.audio_volumes.clone(),
                    });
                }
                HelperPlaybackStateKind::Stopped | HelperPlaybackStateKind::Closed => {
                    self.stop_audio_playback();
                    out_events.push(RemoteDesktopHelperEvent::AudioStatus {
                        channel_id,
                        playing: false,
                        muted: self.audio_muted,
                        volumes: self.audio_volumes.clone(),
                    });
                }
                HelperPlaybackStateKind::AwaitingMode => {}
            },
            HelperEvent::PlaybackData {
                channels,
                sample_rate_hz,
                discontinuity,
                mut pcm_s16le,
                ..
            } => {
                if discontinuity && let Some(playback) = self.audio_playback.as_ref() {
                    playback.reset();
                }
                if !self.audio_muted && !pcm_s16le.is_empty() {
                    apply_spice_pcm_volume(&mut pcm_s16le, channels as usize, &self.audio_volumes);
                    if let Some(playback) = self.ensure_audio_playback(sample_rate_hz, channels) {
                        playback.push(&pcm_s16le);
                    }
                }
            }
            HelperEvent::RecordSettings {
                channel_id,
                volumes,
                muted,
            } => {
                if let Some(record) = self.audio_record.get(&channel_id) {
                    record.muted.store(muted, Ordering::Release);
                }
                self.audio_record_settings
                    .insert(channel_id, AudioChannelGain { muted, volumes });
            }
            HelperEvent::RecordState {
                channel_id,
                stream_generation,
                state,
                start_timestamp_ms,
                channels,
                sample_rate_hz,
                ..
            } => match state {
                HelperRecordStateKind::StartRequested if self.config.session_options.audio.capture => {
                    self.audio_record.remove(&channel_id);
                    out_requests.push(HelperRequest::RecordBegin { channel_id });
                }
                HelperRecordStateKind::Recording if self.config.session_options.audio.capture => {
                    if let (Some(start_timestamp_ms), Some(channels), Some(sample_rate_hz)) =
                        (start_timestamp_ms, channels, sample_rate_hz)
                        && let Ok(channels) = u16::try_from(channels)
                        && channels > 0
                    {
                        self.ensure_audio_capture(
                            channel_id,
                            stream_generation,
                            start_timestamp_ms,
                            sample_rate_hz,
                            channels,
                        );
                    }
                }
                HelperRecordStateKind::Stopped | HelperRecordStateKind::Closed => {
                    self.audio_record.remove(&channel_id);
                }
                HelperRecordStateKind::StartRequested | HelperRecordStateKind::Recording => {}
            },
            HelperEvent::Error { category, message } => {
                // Only fatal session/transport/auth errors tear down the desktop;
                // per-operation resource/unsupported/cancelled errors stay non-fatal.
                if matches!(
                    category,
                    HelperErrorCategory::Configuration
                        | HelperErrorCategory::Network
                        | HelperErrorCategory::Tls
                        | HelperErrorCategory::Authentication
                        | HelperErrorCategory::Protocol
                        | HelperErrorCategory::Negotiation
                        | HelperErrorCategory::RemoteDisconnect
                ) {
                    out_events.push(RemoteDesktopHelperEvent::ConnectionFailure {
                        message,
                        category: Some(map_error_category(category)),
                    });
                } else {
                    eprintln!("[oxideterm:spice] non-fatal helper error ({category:?}): {message}");
                }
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
                if self.mouse_mode != Some(HelperMouseMode::Server) {
                    self.last_pointer = (x, y);
                    let (local_x, local_y, display_id) = self.route_pointer(x, y);
                    out_requests.push(HelperRequest::PointerPosition {
                        x: local_x,
                        y: local_y,
                        buttons: self.mouse_buttons_mask,
                        display_id,
                    });
                }
            }
            RemoteDesktopHelperRequest::RelativeMouseMove { dx, dy } if !self.config.read_only => {
                // Only server mouse mode accepts relative deltas; dropping them in
                // client (absolute) mode avoids surfacing helper errors on every move.
                if self.mouse_mode == Some(HelperMouseMode::Server) {
                    let x = self.motion_fraction.0 + dx;
                    let y = self.motion_fraction.1 + dy;
                    self.motion_fraction = (x - x.round(), y - y.round());
                    if x.round() == 0. && y.round() == 0. {
                        return (out_requests, out_events);
                    }
                    out_requests.push(HelperRequest::PointerMotion {
                        dx: x.round() as i32,
                        dy: y.round() as i32,
                        buttons: self.mouse_buttons_mask,
                    });
                }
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
                for (horizontal, distance) in [(false, delta.y), (true, delta.x)] {
                    if !distance.is_finite() || distance.abs() < 0.5 {
                        continue;
                    }
                    // SPICE has no horizontal wheel code. Preserve held modifiers
                    // while using the guest's Shift+wheel convention.
                    let shift = horizontal && self.shift_keys == 0;
                    if shift {
                        out_requests.push(HelperRequest::KeyCode {
                            code: 0x2a,
                            state: HelperKeyState::Pressed,
                        });
                    }
                    let button = if distance > 0. {
                        HelperMouseButton::WheelUp
                    } else {
                        HelperMouseButton::WheelDown
                    };
                    let steps = (distance.abs() / 120.).round().clamp(1., 32.) as usize;
                    for _ in 0..steps {
                        for state in [HelperButtonState::Pressed, HelperButtonState::Released] {
                            out_requests.push(HelperRequest::MouseButton {
                                button,
                                state,
                                buttons: self.mouse_buttons_mask,
                            });
                        }
                    }
                    if shift {
                        out_requests.push(HelperRequest::KeyCode {
                            code: 0x2a,
                            state: HelperKeyState::Released,
                        });
                    }
                }
            }
            RemoteDesktopHelperRequest::Key { key, state } if !self.config.read_only => {
                let normalized_code = normalize_spice_key_code(&key.code);
                if let Some(code) = dom_code_to_xt_scancode(normalized_code.as_ref()) {
                    let is_ctrl_key = matches!(
                        normalized_code.as_ref(),
                        "ControlLeft" | "ControlRight"
                    );
                    let spice_state = match state {
                        RemoteDesktopKeyState::Pressed => HelperKeyState::Pressed,
                        RemoteDesktopKeyState::Released => HelperKeyState::Released,
                    };
                    let shift = match code {
                        0x2a => 1,
                        0x36 => 2,
                        _ => 0,
                    };
                    if state == RemoteDesktopKeyState::Pressed {
                        self.shift_keys |= shift;
                    } else {
                        self.shift_keys &= !shift;
                    }
                    if is_ctrl_key {
                        self.ctrl_pressed = state == RemoteDesktopKeyState::Pressed;
                    }
                    let synthesize_ctrl = key.ctrl && !is_ctrl_key && !self.ctrl_pressed;
                    if synthesize_ctrl && state == RemoteDesktopKeyState::Pressed {
                        out_requests.push(HelperRequest::KeyCode {
                            code: 0x1d, // Left Control XT make code
                            state: HelperKeyState::Pressed,
                        });
                    }
                    out_requests.push(HelperRequest::KeyCode {
                        code,
                        state: spice_state,
                    });
                    if synthesize_ctrl && state == RemoteDesktopKeyState::Released {
                        out_requests.push(HelperRequest::KeyCode {
                            code: 0x1d,
                            state: HelperKeyState::Released,
                        });
                    }
                }
            }
            RemoteDesktopHelperRequest::Text { text } if !self.config.read_only => {
                for ch in text.chars() {
                    if let Some((code, needs_shift)) = ascii_char_to_xt_scancode(ch) {
                        if needs_shift {
                            out_requests.push(HelperRequest::KeyCode {
                                code: 0x2A, // Left Shift XT make code
                                state: HelperKeyState::Pressed,
                            });
                        }
                        out_requests.push(HelperRequest::KeyCode {
                            code,
                            state: HelperKeyState::Pressed,
                        });
                        out_requests.push(HelperRequest::KeyCode {
                            code,
                            state: HelperKeyState::Released,
                        });
                        if needs_shift {
                            out_requests.push(HelperRequest::KeyCode {
                                code: 0x2A,
                                state: HelperKeyState::Released,
                            });
                        }
                    }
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
                if !self.config.read_only && self.config.session_options.clipboard.text =>
            {
                self.local_clipboard_text = Some(text);
                out_requests.push(HelperRequest::ClipboardOffer {
                    selection: HelperClipboardSelection::Clipboard,
                    formats: vec![HelperClipboardFormat::Utf8Text],
                });
            }
            RemoteDesktopHelperRequest::ClipboardData { data }
                if !self.config.read_only && self.config.session_options.clipboard.images =>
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
            RemoteDesktopHelperRequest::RequestFrame => {
                if self.last_published_frame.is_some() {
                    out_events.extend(self.composite_frame());
                }
            }
            RemoteDesktopHelperRequest::SpiceMountIso { path } => {
                // OxideSpice keeps the usbredir channel open across mounts/ejects and
                // confirms the actual mount state via HelperEvent::VirtualCdromState.
                let channel_id = self
                    .mounted_iso_channel
                    .or_else(|| self.usbredir_channel_ids.first().copied());
                if let Some(channel_id) = channel_id {
                    out_requests.push(HelperRequest::StartVirtualCdrom { channel_id, path });
                } else {
                    out_events.push(RemoteDesktopHelperEvent::SpiceIsoStateChanged {
                        mounted_name: None,
                    });
                }
            }
            RemoteDesktopHelperRequest::SpiceEjectIso => {
                if let Some(channel_id) = self.mounted_iso_channel {
                    out_requests.push(HelperRequest::StopVirtualCdrom { channel_id });
                }
            }
            RemoteDesktopHelperRequest::SpiceUploadLocalFiles {
                transfer_id,
                local_paths,
            } if !self.config.read_only => {
                let mut candidates = Vec::new();
                let mut stat_failed = false;
                for path in local_paths {
                    let Ok(meta) = std::fs::metadata(&path) else {
                        stat_failed = true;
                        break;
                    };
                    if !meta.is_file() {
                        continue;
                    }
                    let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
                        continue;
                    };
                    candidates.push((path.clone(), file_name.to_string(), meta.len()));
                }
                if stat_failed {
                    out_events.push(RemoteDesktopHelperEvent::SpiceFileTransferFailed {
                        transfer_id,
                        kind: RemoteDesktopFileTransferFailureKind::Local,
                    });
                } else if !candidates.is_empty() {
                    let total_files = u32::try_from(candidates.len()).unwrap_or(u32::MAX);
                    self.upload_batches.insert(
                        transfer_id.clone(),
                        SpiceUploadBatch {
                            total_files,
                            completed_files: 0,
                            queued_files: total_files,
                            remaining_ids: HashSet::new(),
                            failed: false,
                        },
                    );
                    for (path, file_name, total_bytes) in candidates {
                        self.pending_upload_queue.push_back(QueuedSpiceUpload {
                            host_id: transfer_id.clone(),
                            path,
                            file_name,
                            total_bytes,
                        });
                    }
                    self.pump_upload_queue(&mut out_requests, &mut out_events);
                }
            }
            RemoteDesktopHelperRequest::SpiceCancelFileTransfer { transfer_id } => {
                self.pending_upload_queue
                    .retain(|item| item.host_id != transfer_id);
                if let Some(batch) = self.upload_batches.remove(&transfer_id) {
                    for id in batch.remaining_ids {
                        self.active_uploads.remove(&id);
                        out_requests.push(HelperRequest::FileTransferCancel { transfer_id: id });
                    }
                    self.pump_upload_queue(&mut out_requests, &mut out_events);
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

    fn pump_upload_queue(
        &mut self,
        out_requests: &mut Vec<HelperRequest>,
        out_events: &mut Vec<RemoteDesktopHelperEvent>,
    ) {
        while self.active_uploads.len() < SPICE_MAX_CONCURRENT_UPLOADS {
            let Some(item) = self.pending_upload_queue.pop_front() else {
                break;
            };
            if !self.upload_batches.contains_key(&item.host_id) {
                continue;
            }
            let Ok(file) = std::fs::File::open(&item.path) else {
                self.fail_upload_batch(
                    &item.host_id,
                    RemoteDesktopFileTransferFailureKind::Local,
                    out_events,
                    out_requests,
                );
                continue;
            };
            let size = file
                .metadata()
                .map(|m| m.len())
                .unwrap_or(item.total_bytes);
            let id = self.next_transfer_id;
            self.next_transfer_id = self.next_transfer_id.wrapping_add(1).max(1);
            if let Some(batch) = self.upload_batches.get_mut(&item.host_id) {
                batch.queued_files = batch.queued_files.saturating_sub(1);
                batch.remaining_ids.insert(id);
            }
            self.active_uploads.insert(
                id,
                PendingSpiceUpload {
                    host_id: item.host_id,
                    file_name: item.file_name.clone(),
                    file,
                    total_bytes: size,
                    sent_bytes: 0,
                    finished: false,
                },
            );
            // Wait for guest vdagent to move the transfer into Sending before
            // streaming chunks so OxideSpice's bounded per-transfer queue does not reject them.
            out_requests.push(HelperRequest::FileTransferStart {
                transfer_id: id,
                file_name: item.file_name,
                size,
            });
        }
    }

    fn fail_upload_batch(
        &mut self,
        host_id: &str,
        kind: RemoteDesktopFileTransferFailureKind,
        out_events: &mut Vec<RemoteDesktopHelperEvent>,
        out_requests: &mut Vec<HelperRequest>,
    ) {
        self.pending_upload_queue
            .retain(|item| item.host_id != host_id);
        if let Some(mut batch) = self.upload_batches.remove(host_id) {
            if !batch.failed {
                batch.failed = true;
                out_events.push(RemoteDesktopHelperEvent::SpiceFileTransferFailed {
                    transfer_id: host_id.to_string(),
                    kind,
                });
            }
            for id in batch.remaining_ids {
                if self.active_uploads.remove(&id).is_some() {
                    out_requests.push(HelperRequest::FileTransferCancel { transfer_id: id });
                }
            }
        }
    }
}

fn blit_pixel_rect(
    dst: &mut [u8],
    dst_w: usize,
    dst_h: usize,
    src: &[u8],
    x: usize,
    y: usize,
    w: usize,
    h: usize,
) {
    if w == 0 || h == 0 || x >= dst_w || y >= dst_h {
        return;
    }
    let copy_w = w.min(dst_w - x);
    let copy_h = h.min(dst_h - y);
    let src_stride = match w.checked_mul(4) {
        Some(v) => v,
        None => return,
    };
    let dst_stride = match dst_w.checked_mul(4) {
        Some(v) => v,
        None => return,
    };
    let row_bytes = copy_w * 4;
    for row in 0..copy_h {
        let src_start = row * src_stride;
        let dst_start = (y + row) * dst_stride + x * 4;
        if src_start + row_bytes > src.len() || dst_start + row_bytes > dst.len() {
            break;
        }
        dst[dst_start..dst_start + row_bytes]
            .copy_from_slice(&src[src_start..src_start + row_bytes]);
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

/// Maps GPUI's compact lowercase key names (e.g. `up`, `enter`, `control`, `f1`, `-`)
/// onto the DOM `KeyboardEvent.code` names accepted by `dom_code_to_xt_scancode`,
/// while passing existing DOM codes (`ArrowUp`, `KeyA`, `ControlLeft`, ...) through unchanged.
fn normalize_spice_key_code(code: &str) -> std::borrow::Cow<'_, str> {
    if matches!(code, "\n" | "\r") {
        return std::borrow::Cow::Borrowed("Enter");
    }
    if code == "\t" {
        return std::borrow::Cow::Borrowed("Tab");
    }
    if code == " " {
        return std::borrow::Cow::Borrowed("Space");
    }
    if code.len() == 1 {
        let ch = code.as_bytes()[0];
        if ch.is_ascii_alphabetic() {
            return std::borrow::Cow::Owned(format!("Key{}", (ch as char).to_ascii_uppercase()));
        }
        if ch.is_ascii_digit() {
            return std::borrow::Cow::Owned(format!("Digit{}", ch as char));
        }
        let mapped = match ch as char {
            '-' | '_' => "Minus",
            '=' | '+' => "Equal",
            '[' | '{' => "BracketLeft",
            ']' | '}' => "BracketRight",
            '\\' | '|' => "Backslash",
            ';' | ':' => "Semicolon",
            '\'' | '"' => "Quote",
            '`' | '~' => "Backquote",
            ',' | '<' => "Comma",
            '.' | '>' => "Period",
            '/' | '?' => "Slash",
            '!' => "Digit1",
            '@' => "Digit2",
            '#' => "Digit3",
            '$' => "Digit4",
            '%' => "Digit5",
            '^' => "Digit6",
            '&' => "Digit7",
            '*' => "Digit8",
            '(' => "Digit9",
            ')' => "Digit0",
            _ => return std::borrow::Cow::Borrowed(code),
        };
        return std::borrow::Cow::Borrowed(mapped);
    }
    let lowered = code.trim().to_ascii_lowercase();
    let mapped = match lowered.as_str() {
        "escape" | "esc" => "Escape",
        "backspace" => "Backspace",
        "tab" => "Tab",
        "enter" | "return" | "enterkey" | "returnkey" | "newline" | "linefeed"
        | "carriagereturn" => "Enter",
        "space" => "Space",
        "up" | "arrowup" => "ArrowUp",
        "down" | "arrowdown" => "ArrowDown",
        "left" | "arrowleft" => "ArrowLeft",
        "right" | "arrowright" => "ArrowRight",
        "home" => "Home",
        "end" => "End",
        "pageup" | "page_up" | "pgup" => "PageUp",
        "pagedown" | "page_down" | "pgdn" => "PageDown",
        "insert" | "ins" => "Insert",
        "delete" | "del" => "Delete",
        "control" | "ctrl" | "controlleft" | "ctrlleft" => "ControlLeft",
        "controlright" | "ctrlright" => "ControlRight",
        "shift" | "shiftleft" => "ShiftLeft",
        "shiftright" => "ShiftRight",
        "alt" | "altleft" => "AltLeft",
        "altright" | "altgraph" | "altgr" => "AltRight",
        "meta" | "command" | "cmd" | "super" | "win" | "windows" | "metaleft" | "osleft"
        | "superleft" | "winleft" => "MetaLeft",
        "metaright" | "osright" | "superright" | "winright" => "MetaRight",
        "capslock" | "caps_lock" => "CapsLock",
        "numlock" | "num_lock" => "NumLock",
        "scrolllock" | "scroll_lock" => "ScrollLock",
        "printscreen" | "print" | "snapshot" => "PrintScreen",
        "contextmenu" | "context_menu" | "menu" | "apps" => "ContextMenu",
        "f1" => "F1",
        "f2" => "F2",
        "f3" => "F3",
        "f4" => "F4",
        "f5" => "F5",
        "f6" => "F6",
        "f7" => "F7",
        "f8" => "F8",
        "f9" => "F9",
        "f10" => "F10",
        "f11" => "F11",
        "f12" => "F12",
        "numpadenter" | "keypadenter" | "keypad_enter" | "kpenter" | "kp_enter" | "num_enter"
        | "numpad_enter" => "NumpadEnter",
        "numpad0" | "numpadinsert" => "Numpad0",
        "numpad1" | "numpadend" => "Numpad1",
        "numpad2" | "numpaddown" => "Numpad2",
        "numpad3" | "numpadpagedown" => "Numpad3",
        "numpad4" | "numpadleft" => "Numpad4",
        "numpad5" | "numpadclear" => "Numpad5",
        "numpad6" | "numpadright" => "Numpad6",
        "numpad7" | "numpadhome" => "Numpad7",
        "numpad8" | "numpadup" => "Numpad8",
        "numpad9" | "numpadpageup" => "Numpad9",
        "numpaddecimal" | "numpaddelete" => "NumpadDecimal",
        "numpadadd" => "NumpadAdd",
        "numpadsubtract" => "NumpadSubtract",
        "numpadmultiply" => "NumpadMultiply",
        "numpaddivide" => "NumpadDivide",
        _ => return std::borrow::Cow::Borrowed(code),
    };
    std::borrow::Cow::Borrowed(mapped)
}

fn ascii_char_to_xt_scancode(ch: char) -> Option<(u32, bool)> {
    let needs_shift = ch.is_ascii_uppercase()
        || matches!(
            ch,
            '!' | '@'
                | '#'
                | '$'
                | '%'
                | '^'
                | '&'
                | '*'
                | '('
                | ')'
                | '_'
                | '+'
                | '{'
                | '}'
                | '|'
                | ':'
                | '"'
                | '~'
                | '<'
                | '>'
                | '?'
        );
    let mut buf = [0u8; 4];
    let text = ch.encode_utf8(&mut buf);
    let normalized = normalize_spice_key_code(text);
    let code = dom_code_to_xt_scancode(normalized.as_ref())?;
    Some((code, needs_shift))
}

fn apply_spice_pcm_volume(pcm_s16le: &mut [u8], channels: usize, volumes: &[u16]) {
    if channels == 0 || volumes.is_empty() || volumes.iter().all(|&v| v == u16::MAX) {
        return;
    }
    let frame_bytes = channels * 2;
    for frame in pcm_s16le.chunks_exact_mut(frame_bytes) {
        for (ch, sample_bytes) in frame.chunks_exact_mut(2).enumerate() {
            let vol = volumes[ch % volumes.len()];
            if vol == u16::MAX {
                continue;
            }
            let sample = i16::from_le_bytes([sample_bytes[0], sample_bytes[1]]);
            let scaled = (f64::from(sample) * (f64::from(vol) / f64::from(u16::MAX)))
                .round()
                .clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16;
            sample_bytes.copy_from_slice(&scaled.to_le_bytes());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resize_follows_guest_monitor_support_without_losing_channel_capabilities() {
        use oxide_spice_helper_protocol::HelperAgentFeatures;
        let mut bridge = SpiceSessionBridge::new(SpiceConnectConfig {
            endpoint: RemoteDesktopEndpoint::new("guest.test", 5900),
            transport_endpoint: None,
            shared_folder: None,
            shared_folder_writable: false,
            read_only: false,
            session_options: Default::default(),
            initial_size: RemoteDesktopSize {
                width: 1024,
                height: 768,
            },
            monitor_layout: Default::default(),
        });
        let (events, _) = bridge.handle_spice_event(HelperEvent::Connected {
            session_id: 1,
            capabilities: HelperChannelCapabilities {
                inputs: true,
                raw_scancodes: false,
                cursor: false,
                agent: true,
                playback_channel_ids: vec![],
                record_channel_ids: vec![],
                port_channel_ids: vec![],
                webdav_channel_ids: vec![1],
                usbredir_channel_ids: vec![],
                smartcard_channel_ids: vec![],
            },
        });
        let check = |events: &[RemoteDesktopHelperEvent], expected| {
            let caps = events
                .iter()
                .find_map(|event| match event {
                    RemoteDesktopHelperEvent::CapabilitiesNegotiated { capabilities } => {
                        Some(capabilities)
                    }
                    _ => None,
                })
                .expect("guest resize capability change");
            assert_eq!((caps.resize, caps.multi_monitor), (expected, expected));
            assert_eq!(caps.spice_webdav, NegotiatedCapabilityStatus::Supported);
        };
        check(&events, NegotiatedCapabilityStatus::Unknown);
        let features = HelperAgentFeatures {
            monitor_config: true,
            clipboard_by_demand: false,
            clipboard_selection: false,
            clipboard_grab_serial: false,
            sparse_monitors: false,
            monitor_positions: false,
            monitor_physical_size: false,
            file_transfer_disabled: false,
            file_transfer_detailed_errors: false,
            audio_volume_sync: false,
            graphics_device_info: false,
        };
        for (state, features, expected) in [
            (
                HelperAgentStateKind::Ready,
                Some(features),
                NegotiatedCapabilityStatus::Supported,
            ),
            (
                HelperAgentStateKind::Disconnected,
                None,
                NegotiatedCapabilityStatus::Unsupported,
            ),
        ] {
            let (events, _) = bridge.handle_spice_event(HelperEvent::AgentState {
                connection_generation: 1,
                agent_generation: 1,
                state,
                reason: None,
                features,
            });
            check(&events, expected);
        }
    }

    #[test]
    fn builds_tls_and_proxy_connect_options_without_leaking_ticket() {
        let mut opts = RemoteDesktopSessionOptions::default();
        opts.spice.tls_port = Some(61000);
        opts.spice.host_subject = "CN=pve.test".into();
        opts.spice.proxy = "http://user:pass@proxy.test:3128".into();
        opts.spice.tls_ciphers = "ECDHE-RSA-AES128-GCM-SHA256".into();
        let cfg = SpiceConnectConfig {
            endpoint: RemoteDesktopEndpoint::new("pvespiceproxy:abc:123", 5900),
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
        match &connect.endpoint {
            HelperEndpoint::HttpConnect {
                proxy_port,
                target,
                tls_port,
                https,
                ..
            } => {
                assert_eq!(*proxy_port, 3128);
                assert_eq!(target.expose(), "pvespiceproxy:abc:123");
                assert_eq!(*tls_port, 61000);
                assert!(!*https);
            }
            other => panic!("expected HttpConnect endpoint, got {other:?}"),
        }
        assert!(!format!("{connect:?}").contains("my-spice-ticket"));

        // Direct TLS port connects straight to the TLS port via Tcp rather than empty ChannelPorts.
        let mut direct_cfg = cfg;
        direct_cfg.endpoint = RemoteDesktopEndpoint::new("spice.test", 5900);
        direct_cfg.session_options.spice.proxy.clear();
        let direct = build_connect_options(&direct_cfg, Some(&secret)).unwrap();
        assert!(matches!(
            direct.endpoint,
            HelperEndpoint::Tcp {
                ref host,
                port: 61000,
            } if host == "spice.test"
        ));

        // SSH tunnel with explicit TLS port dials the local tunnel port verbatim, keeping TLS enabled.
        let mut tunnel_cfg = direct_cfg;
        tunnel_cfg.transport_endpoint = Some(RemoteDesktopEndpoint::new("127.0.0.1", 43210));
        let tunneled = build_connect_options(&tunnel_cfg, Some(&secret)).unwrap();
        assert!(matches!(
            tunneled.endpoint,
            HelperEndpoint::Tcp {
                ref host,
                port: 43210,
            } if host == "127.0.0.1"
        ));
        assert!(!matches!(
            tunneled.transport_security,
            HelperTransportSecurity::Plain
        ));
    }

    #[test]
    fn spice_upload_batches_files_and_reports_local_truncation() {
        let mut bridge = SpiceSessionBridge::new(SpiceConnectConfig {
            endpoint: RemoteDesktopEndpoint::new("spice.test", 5900),
            transport_endpoint: None,
            shared_folder: None,
            shared_folder_writable: false,
            read_only: false,
            session_options: RemoteDesktopSessionOptions::default(),
            initial_size: RemoteDesktopSize {
                width: 800,
                height: 600,
            },
            monitor_layout: RemoteDesktopMonitorLayout::default(),
        });
        let dir = std::env::temp_dir().join(format!(
            "oxideterm-spice-queue-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut paths = Vec::new();
        for i in 0..10 {
            let p = dir.join(format!("f{i}.txt"));
            std::fs::write(&p, format!("file-{i}")).unwrap();
            paths.push(p);
        }

        let (reqs, events) = bridge.handle_host_request(
            RemoteDesktopHelperRequest::SpiceUploadLocalFiles {
                transfer_id: "batch-1".into(),
                local_paths: paths,
            },
        );
        assert!(events.is_empty());
        assert_eq!(reqs.len(), SPICE_MAX_CONCURRENT_UPLOADS);
        let mut in_flight: Vec<u64> = reqs
            .into_iter()
            .map(|r| match r {
                HelperRequest::FileTransferStart { transfer_id, .. } => transfer_id,
                other => panic!("expected FileTransferStart, got {other:?}"),
            })
            .collect();

        let mut completed_events = Vec::new();
        let mut finished = 0usize;
        while let Some(id) = in_flight.pop() {
            let (ev, next_reqs) = bridge.handle_spice_event(HelperEvent::FileTransferState {
                transfer_id: id,
                state: HelperFileTransferState::Completed,
                accepted_bytes: 6,
                failure: None,
            });
            finished += 1;
            completed_events.extend(ev);
            for r in next_reqs {
                if let HelperRequest::FileTransferStart { transfer_id, .. } = r {
                    in_flight.push(transfer_id);
                }
            }
            assert!(in_flight.len() <= SPICE_MAX_CONCURRENT_UPLOADS);
            if finished < 10 {
                assert!(
                    completed_events.is_empty(),
                    "batch must not complete before last file (finished {finished})"
                );
            }
        }
        assert_eq!(finished, 10);
        assert!(matches!(
            completed_events.as_slice(),
            [RemoteDesktopHelperEvent::SpiceFileTransferCompleted {
                transfer_id,
                file_count: 10
            }] if transfer_id == "batch-1"
        ));
        let path = dir.join("f0.txt");
        let (start, _) = bridge.handle_host_request(RemoteDesktopHelperRequest::SpiceUploadLocalFiles {
            transfer_id: "truncated".into(),
            local_paths: vec![path.clone()],
        });
        let [HelperRequest::FileTransferStart { transfer_id, size: 6, .. }] = start.as_slice() else {
            panic!("expected one six-byte transfer");
        };
        std::fs::write(path, []).unwrap();
        let (events, requests) = bridge.handle_spice_event(HelperEvent::FileTransferState {
            transfer_id: *transfer_id,
            state: HelperFileTransferState::Sending,
            accepted_bytes: 0,
            failure: None,
        });
        assert!(matches!(requests.as_slice(), [HelperRequest::FileTransferCancel { transfer_id: id }] if id == transfer_id));
        assert!(matches!(events.as_slice(), [RemoteDesktopHelperEvent::SpiceFileTransferProgress { .. },
            RemoteDesktopHelperEvent::SpiceFileTransferFailed { transfer_id, kind: RemoteDesktopFileTransferFailureKind::Local }
        ] if transfer_id == "truncated"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn spice_multi_display_composites_and_routes_pointer_to_target_display() {
        let mut bridge = SpiceSessionBridge::new(SpiceConnectConfig {
            endpoint: RemoteDesktopEndpoint::new("spice.test", 5900),
            transport_endpoint: None,
            shared_folder: None,
            shared_folder_writable: false,
            read_only: false,
            session_options: RemoteDesktopSessionOptions::default(),
            initial_size: RemoteDesktopSize {
                width: 4,
                height: 2,
            },
            monitor_layout: RemoteDesktopMonitorLayout::default(),
        });
        let red = vec![255, 0, 0, 255].repeat(4); // 2x2
        let blue = vec![0, 0, 255, 255].repeat(4); // 2x2
        let _ = bridge.handle_spice_event(HelperEvent::Frame {
            multimedia_time: None,
            connection_generation: 1,
            graphics_epoch: 1,
            display_channel_id: 0,
            surface_id: 0,
            surface_width: 2,
            surface_height: 2,
            rect: oxide_spice_helper_protocol::HelperRect {
                x: 0,
                y: 0,
                width: 2,
                height: 2,
            },
            full_refresh: true,
            format: oxide_spice_helper_protocol::HelperPixelFormat::Rgba8,
            pixels: red,
        });
        let (events, _) = bridge.handle_spice_event(HelperEvent::Frame {
            multimedia_time: None,
            connection_generation: 1,
            graphics_epoch: 2,
            display_channel_id: 1,
            surface_id: 0,
            surface_width: 2,
            surface_height: 2,
            rect: oxide_spice_helper_protocol::HelperRect {
                x: 0,
                y: 0,
                width: 2,
                height: 2,
            },
            full_refresh: true,
            format: oxide_spice_helper_protocol::HelperPixelFormat::Rgba8,
            pixels: blue,
        });
        let frame = events.into_iter().find_map(|e| match e {
            RemoteDesktopHelperEvent::Frame { frame } => Some(frame),
            _ => None,
        });
        let frame = frame.expect("second display should emit composite full frame");
        assert_eq!(frame.format, RemoteDesktopFrameFormat::Bgra8);
        assert_eq!(frame.size.width, 4);
        assert_eq!(frame.size.height, 2);
        // Pixel (0, 0) is red in BGRA (display 0), pixel (2, 0) is blue in BGRA (display 1).
        assert_eq!(&frame.bytes[0..4], &[0, 0, 255, 255]);
        assert_eq!(&frame.bytes[8..12], &[255, 0, 0, 255]);

        // Display zero has not reset. Its source epoch is still one even after
        // display one has used a larger counter.
        let (delta, _) = bridge.handle_spice_event(HelperEvent::Frame {
            multimedia_time: None,
            connection_generation: 1,
            graphics_epoch: 1,
            display_channel_id: 0,
            surface_id: 0,
            surface_width: 2,
            surface_height: 2,
            rect: oxide_spice_helper_protocol::HelperRect {
                x: 0,
                y: 0,
                width: 1,
                height: 1,
            },
            full_refresh: false,
            format: oxide_spice_helper_protocol::HelperPixelFormat::Rgba8,
            pixels: vec![255, 0, 0, 255],
        });
        let [RemoteDesktopHelperEvent::FrameUpdate { update }] = delta.as_slice() else {
            panic!("expected desktop delta")
        };
        assert_eq!(update.graphics_epoch, frame.graphics_epoch);
        assert_eq!(update.bytes, [0, 0, 255, 255]);

        // RequestFrame recomposites from live displays without keeping a duplicate backing buffer.
        let (_, recovery_events) =
            bridge.handle_host_request(RemoteDesktopHelperRequest::RequestFrame);
        let [RemoteDesktopHelperEvent::Frame { frame: recovered }] = recovery_events.as_slice()
        else {
            panic!("RequestFrame should emit a composite BGRA frame");
        };
        assert_eq!(recovered.format, RemoteDesktopFrameFormat::Bgra8);
        assert_eq!(recovered.bytes, frame.bytes);

        // Pointer at x=3, y=1 lands on display 1 local coordinate (1, 1).
        let (reqs, _) = bridge.handle_host_request(RemoteDesktopHelperRequest::MouseMove {
            x: 3,
            y: 1,
        });
        assert!(matches!(
            reqs.as_slice(),
            [HelperRequest::PointerPosition {
                x: 1,
                y: 1,
                display_id: 1,
                ..
            }]
        ));

        // Swap equal-sized displays while both guests are idle: there is no new pixel event.
        let topology = |display_channel_id, x| HelperEvent::Topology {
            connection_generation: 1,
            graphics_epoch: 3,
            display_channel_id,
            maximum_allowed: 2,
            monitors: vec![oxide_spice_helper_protocol::HelperTopologyMonitor {
                id: 0, surface_id: 0, width: 2, height: 2, x, y: 0, flags: 0,
            }],
        };
        bridge.handle_spice_event(topology(0, 2));
        let (events, _) = bridge.handle_spice_event(topology(1, 0));
        let [RemoteDesktopHelperEvent::Frame { frame }] = events.as_slice() else {
            panic!("rearranging idle displays must publish their new positions");
        };
        assert_eq!(frame.format, RemoteDesktopFrameFormat::Bgra8);
        assert_eq!(&frame.bytes[..4], &[255, 0, 0, 255]);
        assert_eq!(&frame.bytes[8..12], &[0, 0, 255, 255]);
        let (reqs, _) = bridge.handle_host_request(RemoteDesktopHelperRequest::MouseMove { x: 3, y: 1 });
        assert!(matches!(reqs.as_slice(), [HelperRequest::PointerPosition {
            x: 1, y: 1, display_id: 0, ..
        }]));
        let (events, _) = bridge.handle_spice_event(HelperEvent::Cursor {
            connection_generation: 1, cursor_epoch: 1, channel_id: 0,
            x: 1, y: 1, visible: true, width: 0, height: 0,
            hot_spot_x: 0, hot_spot_y: 0, shape_id: None, rgba: Vec::new(),
        });
        assert!(matches!(events.as_slice(), [RemoteDesktopHelperEvent::Cursor { x: 3, y: 1, .. }]));
    }

    #[test]
    fn spice_iso_remount_reuses_single_usbredir_channel_and_waits_for_confirmation() {
        let mut bridge = SpiceSessionBridge::new(SpiceConnectConfig {
            endpoint: RemoteDesktopEndpoint::new("spice.test", 5900),
            transport_endpoint: None,
            shared_folder: None,
            shared_folder_writable: false,
            read_only: false,
            session_options: RemoteDesktopSessionOptions::default(),
            initial_size: RemoteDesktopSize {
                width: 800,
                height: 600,
            },
            monitor_layout: RemoteDesktopMonitorLayout::default(),
        });
        bridge.usbredir_channel_ids = vec![7];

        // Mount first ISO: must send StartVirtualCdrom on channel 7 and NOT claim mounted prematurely.
        let (reqs, events) = bridge.handle_host_request(RemoteDesktopHelperRequest::SpiceMountIso {
            path: PathBuf::from("/tmp/a.iso"),
        });
        assert!(events.is_empty());
        assert!(matches!(
            reqs.as_slice(),
            [HelperRequest::StartVirtualCdrom { channel_id: 7, .. }]
        ));

        // Helper confirms mount.
        let (events, _) = bridge.handle_spice_event(HelperEvent::VirtualCdromState {
            channel_id: 7,
            mounted_name: Some("a.iso".into()),
        });
        assert!(matches!(
            events.as_slice(),
            [RemoteDesktopHelperEvent::SpiceIsoStateChanged {
                mounted_name: Some(name)
            }] if name == "a.iso"
        ));

        // Swap to second ISO on the SAME sole channel 7.
        let (reqs, events) = bridge.handle_host_request(RemoteDesktopHelperRequest::SpiceMountIso {
            path: PathBuf::from("/tmp/b.iso"),
        });
        assert!(events.is_empty());
        assert!(matches!(
            reqs.as_slice(),
            [HelperRequest::StartVirtualCdrom { channel_id: 7, .. }]
        ));
    }

    #[test]
    fn parses_pem_certificate_blocks() {
        let pem = "-----BEGIN CERTIFICATE-----\nAQID\n-----END CERTIFICATE-----\n";
        let certs = parse_pem_certificates(pem).unwrap();
        assert_eq!(certs, vec![vec![1, 2, 3]]);
    }

    #[test]
    fn forwards_gpui_arrow_navigation_modifier_and_text_keys() {
        let mut bridge = SpiceSessionBridge::new(SpiceConnectConfig {
            endpoint: RemoteDesktopEndpoint::new("spice.test", 5900),
            transport_endpoint: None,
            shared_folder: None,
            shared_folder_writable: false,
            read_only: false,
            session_options: RemoteDesktopSessionOptions::default(),
            initial_size: RemoteDesktopSize {
                width: 800,
                height: 600,
            },
            monitor_layout: RemoteDesktopMonitorLayout::default(),
        });

        let cases = [
            ("up", 0xE048),
            ("down", 0xE050),
            ("left", 0xE04B),
            ("right", 0xE04D),
            ("ArrowUp", 0xE048),
            ("ArrowDown", 0xE050),
            ("ArrowLeft", 0xE04B),
            ("ArrowRight", 0xE04D),
            ("enter", 0x1C),
            ("escape", 0x01),
            ("backspace", 0x0E),
            ("tab", 0x0F),
            ("space", 0x39),
            ("delete", 0xE053),
            ("insert", 0xE052),
            ("home", 0xE047),
            ("end", 0xE04F),
            ("pageup", 0xE049),
            ("pagedown", 0xE051),
            ("f1", 0x3B),
            ("f12", 0x58),
            ("control", 0x1D),
            ("shift", 0x2A),
            ("alt", 0x38),
            ("meta", 0xE05B),
            ("1", 0x02),
            ("-", 0x0C),
            ("/", 0x35),
        ];

        for (code, expected_scancode) in cases {
            for (host_state, expected_state) in [
                (RemoteDesktopKeyState::Pressed, HelperKeyState::Pressed),
                (RemoteDesktopKeyState::Released, HelperKeyState::Released),
            ] {
                let (reqs, _) = bridge.handle_host_request(RemoteDesktopHelperRequest::Key {
                    key: oxideterm_remote_desktop::RemoteDesktopKey {
                        code: code.to_string(),
                        text: None,
                        alt: false,
                        ctrl: false,
                        shift: false,
                        meta: false,
                    },
                    state: host_state,
                });
                assert!(
                    matches!(
                        reqs.as_slice(),
                        [HelperRequest::KeyCode { code: sc, state }]
                            if *sc == expected_scancode && *state == expected_state
                    ),
                    "key {code:?} ({host_state:?}) expected 0x{expected_scancode:X}, got {reqs:?}"
                );
            }
        }

        // Text injection sends Shift around uppercase letters and Enter for newline.
        let (reqs, _) = bridge.handle_host_request(RemoteDesktopHelperRequest::Text {
            text: "A\n".into(),
        });
        assert!(matches!(
            reqs.as_slice(),
            [
                HelperRequest::KeyCode { code: 0x2A, state: HelperKeyState::Pressed },
                HelperRequest::KeyCode { code: 0x1E, state: HelperKeyState::Pressed },
                HelperRequest::KeyCode { code: 0x1E, state: HelperKeyState::Released },
                HelperRequest::KeyCode { code: 0x2A, state: HelperKeyState::Released },
                HelperRequest::KeyCode { code: 0x1C, state: HelperKeyState::Pressed },
                HelperRequest::KeyCode { code: 0x1C, state: HelperKeyState::Released },
            ]
        ));
    }

    #[test]
    fn mouse_mode_routes_relative_and_absolute_pointer_events() {
        let cfg = SpiceConnectConfig {
            endpoint: RemoteDesktopEndpoint::new("127.0.0.1", 5900),
            transport_endpoint: None,
            shared_folder: None,
            shared_folder_writable: false,
            read_only: false,
            session_options: RemoteDesktopSessionOptions::default(),
            initial_size: RemoteDesktopSize {
                width: 1280,
                height: 720,
            },
            monitor_layout: RemoteDesktopMonitorLayout::default(),
        };
        let mut bridge = SpiceSessionBridge::new(cfg);

        // Relative deltas are ignored before switching to server mouse mode.
        let (reqs, _) = bridge.handle_host_request(RemoteDesktopHelperRequest::RelativeMouseMove {
            dx: 10.4,
            dy: -4.6,
        });
        assert!(reqs.is_empty());

        // Switching to server mode announces relative pointer mode and forwards deltas.
        let (events, _) = bridge.handle_spice_event(HelperEvent::MouseMode {
            mode: HelperMouseMode::Server,
        });
        assert!(matches!(
            events.as_slice(),
            [RemoteDesktopHelperEvent::PointerMode {
                mode: RemoteDesktopPointerMode::Relative
            }]
        ));

        let (reqs, _) = bridge.handle_host_request(RemoteDesktopHelperRequest::MouseMove {
            x: 100,
            y: 200,
        });
        assert!(reqs.is_empty());

        let (reqs, _) = bridge.handle_host_request(RemoteDesktopHelperRequest::RelativeMouseMove {
            dx: 10.4,
            dy: -4.6,
        });
        assert!(matches!(
            reqs.as_slice(),
            [HelperRequest::PointerMotion {
                dx: 10,
                dy: -5,
                buttons: 0
            }]
        ));

        let (reqs, _) = bridge.handle_host_request(RemoteDesktopHelperRequest::RelativeMouseMove {
            dx: 0.3,
            dy: 0.3,
        });
        assert!(matches!(
            reqs.as_slice(),
            [HelperRequest::PointerMotion { dx: 1, dy: 1, .. }]
        ));
        let (wheel, _) = bridge.handle_host_request(RemoteDesktopHelperRequest::Wheel {
            delta: oxideterm_remote_desktop::RemoteDesktopWheelDelta { x: 120., y: -240. },
        });
        assert!(matches!(
            wheel.as_slice(),
            [
                HelperRequest::MouseButton {
                    button: HelperMouseButton::WheelDown,
                    state: HelperButtonState::Pressed,
                    ..
                },
                HelperRequest::MouseButton {
                    state: HelperButtonState::Released,
                    ..
                },
                HelperRequest::MouseButton {
                    button: HelperMouseButton::WheelDown,
                    state: HelperButtonState::Pressed,
                    ..
                },
                HelperRequest::MouseButton {
                    state: HelperButtonState::Released,
                    ..
                },
                HelperRequest::KeyCode {
                    code: 0x2a,
                    state: HelperKeyState::Pressed
                },
                HelperRequest::MouseButton {
                    button: HelperMouseButton::WheelUp,
                    state: HelperButtonState::Pressed,
                    ..
                },
                HelperRequest::MouseButton {
                    state: HelperButtonState::Released,
                    ..
                },
                HelperRequest::KeyCode {
                    code: 0x2a,
                    state: HelperKeyState::Released
                }
            ]
        ));

        // Switching back to client mode announces absolute pointer mode and ignores deltas.
        let (events, _) = bridge.handle_spice_event(HelperEvent::MouseMode {
            mode: HelperMouseMode::Client,
        });
        assert!(matches!(
            events.as_slice(),
            [RemoteDesktopHelperEvent::PointerMode {
                mode: RemoteDesktopPointerMode::Absolute
            }]
        ));
        let (reqs, _) = bridge.handle_host_request(RemoteDesktopHelperRequest::RelativeMouseMove {
            dx: 3.0,
            dy: 4.0,
        });
        assert!(reqs.is_empty());
    }

    #[test]
    fn record_start_request_respects_audio_capture_option() {
        let mut enabled_opts = RemoteDesktopSessionOptions::default();
        enabled_opts.audio.capture = true;
        let enabled_cfg = SpiceConnectConfig {
            endpoint: RemoteDesktopEndpoint::new("127.0.0.1", 5900),
            transport_endpoint: None,
            shared_folder: None,
            shared_folder_writable: false,
            read_only: false,
            session_options: enabled_opts,
            initial_size: RemoteDesktopSize {
                width: 1280,
                height: 720,
            },
            monitor_layout: RemoteDesktopMonitorLayout::default(),
        };
        let connect_opts = build_connect_options(&enabled_cfg, None).unwrap();
        assert!(connect_opts.subscriptions.record);

        let mut bridge = SpiceSessionBridge::new(enabled_cfg);
        let (_, reqs) = bridge.handle_spice_event(HelperEvent::RecordState {
            connection_generation: 1,
            channel_id: 2,
            stream_generation: 1,
            state: HelperRecordStateKind::StartRequested,
            mode: None,
            start_timestamp_ms: None,
            channels: None,
            sample_rate_hz: None,
        });
        assert!(matches!(
            reqs.as_slice(),
            [HelperRequest::RecordBegin { channel_id: 2 }]
        ));

        let disabled_cfg = SpiceConnectConfig {
            endpoint: RemoteDesktopEndpoint::new("127.0.0.1", 5900),
            transport_endpoint: None,
            shared_folder: None,
            shared_folder_writable: false,
            read_only: false,
            session_options: RemoteDesktopSessionOptions::default(),
            initial_size: RemoteDesktopSize {
                width: 1280,
                height: 720,
            },
            monitor_layout: RemoteDesktopMonitorLayout::default(),
        };
        let mut disabled_bridge = SpiceSessionBridge::new(disabled_cfg);
        let (_, reqs) = disabled_bridge.handle_spice_event(HelperEvent::RecordState {
            connection_generation: 1,
            channel_id: 2,
            stream_generation: 1,
            state: HelperRecordStateKind::StartRequested,
            mode: None,
            start_timestamp_ms: None,
            channels: None,
            sample_rate_hz: None,
        });
        assert!(reqs.is_empty());
    }
}
