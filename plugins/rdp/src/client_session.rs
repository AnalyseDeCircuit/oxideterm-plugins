// Copyright (C) 2026 AnalyseDeCircuit
// SPDX-License-Identifier: GPL-3.0-only

use super::*;

#[derive(Debug)]
pub(super) struct ClientRdpFrameState {
    pub(super) graphics_sync: RdpGraphicsSyncState,
    pub(super) graphics_accumulator: RdpGraphicsFrameAccumulator,
    pub(super) last_wheel: Option<Instant>,
    // Only retain one scroll candidate, never a second desktop for normal video.
    pub(super) scroll_window: Option<(oxideterm_remote_desktop::RemoteDesktopRect, Vec<u8>)>,
    pub(super) graphics_epoch: u64,
    pub(super) awaiting_reactivation: bool,
    pub(super) pending_base_frame: bool,
    pub(super) pending_base_frame_can_publish_ready: bool,
    pub(super) published_first_desktop_frame: bool,
    pub(super) next_graphics_trace_id: u64,
    pub(super) graphics_diagnostics: RdpGraphicsDiagnostics,
}

impl Default for ClientRdpFrameState {
    fn default() -> Self {
        Self {
            graphics_sync: RdpGraphicsSyncState::default(),
            graphics_accumulator: RdpGraphicsFrameAccumulator::default(),
            last_wheel: None,
            scroll_window: None,
            graphics_epoch: 0,
            awaiting_reactivation: false,
            pending_base_frame: false,
            pending_base_frame_can_publish_ready: false,
            published_first_desktop_frame: false,
            next_graphics_trace_id: 0,
            graphics_diagnostics: RdpGraphicsDiagnostics::from_env(),
        }
    }
}

impl ClientRdpFrameState {
    fn begin_reactivation(&mut self) -> Option<u64> {
        if self.awaiting_reactivation {
            return None;
        }
        self.graphics_epoch = self.graphics_epoch.saturating_add(1).max(1);
        self.awaiting_reactivation = true;
        self.scroll_window = None;
        self.graphics_sync.mark_needs_base();
        self.graphics_accumulator.clear();
        self.pending_base_frame = false;
        self.pending_base_frame_can_publish_ready = false;
        Some(self.graphics_epoch)
    }

    fn finish_reactivation(&mut self) {
        self.awaiting_reactivation = false;
        reset_graphics_base_after_reactivation(self);
    }

    fn next_graphics_trace_id(&mut self) -> u64 {
        self.next_graphics_trace_id = self.next_graphics_trace_id.saturating_add(1).max(1);
        self.next_graphics_trace_id
    }
}

#[derive(Debug)]
pub(super) struct RdpGraphicsDiagnostics {
    enabled: bool,
    last_report: Instant,
    graphics_updates: u64,
    skipped_updates: u64,
    base_frames: u64,
    dirty_updates: u64,
    copied_bytes: u64,
    base_frame_bytes: u64,
    dirty_update_bytes: u64,
    dirty_pixels: u64,
    dirty_frame_pixels: u64,
    last_trace_id: u64,
}

impl RdpGraphicsDiagnostics {
    fn from_env() -> Self {
        Self {
            enabled: std::env::var_os(RDP_GRAPHICS_DIAGNOSTICS_ENV).is_some(),
            last_report: Instant::now(),
            graphics_updates: 0,
            skipped_updates: 0,
            base_frames: 0,
            dirty_updates: 0,
            copied_bytes: 0,
            base_frame_bytes: 0,
            dirty_update_bytes: 0,
            dirty_pixels: 0,
            dirty_frame_pixels: 0,
            last_trace_id: 0,
        }
    }

    fn record_graphics_update(&mut self) {
        if self.enabled {
            self.graphics_updates = self.graphics_updates.saturating_add(1);
        }
    }

    fn record_skipped_update(&mut self) {
        if self.enabled {
            self.skipped_updates = self.skipped_updates.saturating_add(1);
            self.maybe_report();
        }
    }

    fn record_base_frame(&mut self, trace_id: u64, size: RemoteDesktopSize, byte_len: usize) {
        if !self.enabled {
            return;
        }
        self.last_trace_id = trace_id;
        self.base_frames = self.base_frames.saturating_add(1);
        let byte_len = byte_len as u64;
        self.copied_bytes = self.copied_bytes.saturating_add(byte_len);
        self.base_frame_bytes = self.base_frame_bytes.saturating_add(byte_len);
        self.dirty_frame_pixels = self.dirty_frame_pixels.saturating_add(frame_pixels(size));
        self.maybe_report();
    }

    fn record_dirty_update(
        &mut self,
        trace_id: u64,
        size: RemoteDesktopSize,
        rect: oxideterm_remote_desktop::RemoteDesktopRect,
        byte_len: usize,
    ) {
        if !self.enabled {
            return;
        }
        self.last_trace_id = trace_id;
        self.dirty_updates = self.dirty_updates.saturating_add(1);
        let byte_len = byte_len as u64;
        self.copied_bytes = self.copied_bytes.saturating_add(byte_len);
        self.dirty_update_bytes = self.dirty_update_bytes.saturating_add(byte_len);
        self.dirty_pixels = self.dirty_pixels.saturating_add(rect_pixels(rect));
        self.dirty_frame_pixels = self.dirty_frame_pixels.saturating_add(frame_pixels(size));
        self.maybe_report();
    }

    fn maybe_report(&mut self) {
        if self.last_report.elapsed() < RDP_GRAPHICS_DIAGNOSTICS_REPORT_INTERVAL {
            return;
        }
        let dirty_ratio = ratio_per_mille(self.dirty_pixels, self.dirty_frame_pixels);
        eprintln!(
            "[oxideterm:rdp-helper-graphics] trace={} graphics_updates={} skipped={} base_frames={} dirty_updates={} copied_bytes={} base_bytes={} dirty_bytes={} dirty_ratio_per_mille={}",
            self.last_trace_id,
            self.graphics_updates,
            self.skipped_updates,
            self.base_frames,
            self.dirty_updates,
            self.copied_bytes,
            self.base_frame_bytes,
            self.dirty_update_bytes,
            dirty_ratio,
        );
        self.last_report = Instant::now();
    }
}

pub(super) async fn connect_native_rdp(
    config: &ClientRdpConfig,
    input_rx: &mut tokio_mpsc::UnboundedReceiver<RdpInputEvent>,
    input_tx: tokio_mpsc::UnboundedSender<RdpInputEvent>,
    output_tx: ClientRdpOutputSender,
) -> connector::ConnectorResult<(
    ConnectionResult,
    UpgradedRdpFramed,
    Arc<Mutex<RdpDisplayState>>,
)> {
    let mut deferred_inputs = VecDeque::new();
    let socket = {
        let connect = connect_rdp_transport(config);
        tokio::pin!(connect);
        loop {
            tokio::select! {
                result = &mut connect => {
                    break result.map_err(|error| connector::custom_err!("TCP connect", error))?;
                }
                input = input_rx.recv() => {
                    defer_or_cancel_preconnection_input(input, &mut deferred_inputs)?;
                }
            }
        }
    };
    socket
        .set_nodelay(true)
        .map_err(|error| connector::custom_err!("set TCP_NODELAY", error))?;
    let client_addr = socket
        .local_addr()
        .map_err(|error| connector::custom_err!("get socket local address", error))?;
    let mut framed = ironrdp_tokio::TokioFramed::new(socket);
    let mut connector = connector::ClientConnector::new(config.connector.clone(), client_addr);
    let display = attach_client_virtual_channels(
        &mut connector,
        input_tx.clone(),
        output_tx.clone(),
        config.session_options.clone(),
        config.monitor_layout.clone(),
        config.shared_folder.as_deref(),
        config.shared_folder_writable,
        config.audio_routing.clone(),
    )?;
    let should_upgrade = {
        let connect_begin = ironrdp_tokio::connect_begin(&mut framed, &mut connector);
        tokio::pin!(connect_begin);
        loop {
            tokio::select! {
                result = &mut connect_begin => break result?,
                input = input_rx.recv() => {
                    defer_or_cancel_preconnection_input(input, &mut deferred_inputs)?;
                }
            }
        }
    };
    let (initial_stream, leftover_bytes) = framed.into_inner();
    let (upgraded_stream, tls_cert) = {
        let tls_upgrade = ironrdp_tls::upgrade(initial_stream, config.destination.host());
        tokio::pin!(tls_upgrade);
        loop {
            tokio::select! {
                result = &mut tls_upgrade => {
                    break result.map_err(|error| connector::custom_err!("TLS upgrade", error))?;
                }
                input = input_rx.recv() => {
                    defer_or_cancel_preconnection_input(input, &mut deferred_inputs)?;
                }
            }
        }
    };
    let mut tls: Box<dyn AsyncReadWrite + Unpin + Send + Sync> = Box::new(upgraded_stream);
    // Keep ownership of TLS across certificate rejection, cancellation and
    // failed negotiation, including errors consuming the handshake observer.
    let negotiated = async {
        let certificate = rdp_server_certificate(&config.destination, &tls_cert)?;
        output_tx
            .send_control(ClientRdpOutput::Event(
                RemoteDesktopHelperEvent::ServerCertificate {
                    certificate: certificate.clone(),
                },
            ))
            .map_err(|error| connector::custom_err!("publish RDP certificate challenge", error))?;
        wait_for_rdp_authentication(input_rx, &mut deferred_inputs, &mut connector, &certificate)
            .await?;
        let upgraded = ironrdp_tokio::mark_as_upgraded(should_upgrade, &mut connector);
        let mut handshake = diagnostics::Handshake::start(&mut tls, leftover_bytes);
        let server_public_key = ironrdp_tls::extract_tls_server_public_key(&tls_cert)
            .ok_or_else(|| connector::general_err!("unable to extract TLS server public key"))?;
        let connection_result = {
            let mut network_client = ironrdp_tokio::reqwest::ReqwestNetworkClient::new();
            let connect_finalize = ironrdp_tokio::connect_finalize(
                upgraded,
                connector,
                &mut handshake,
                &mut network_client,
                connector::ServerName::new(config.destination.host().to_string()),
                server_public_key.to_owned(),
                config.session_options.rdp.negotiate_kerberos.then(|| {
                    connector::credssp::KerberosConfig {
                        hostname: RDP_CLIENT_NAME.to_owned(),
                        kdc_resolution: connector::credssp::KdcResolution::KdcUrl(None),
                    }
                }),
            );
            tokio::pin!(connect_finalize);
            loop {
                tokio::select! {
                    result = &mut connect_finalize => break result,
                    input = input_rx.recv() => {
                        defer_or_cancel_preconnection_input(input, &mut deferred_inputs)?;
                    }
                }
            }
        };
        let (outcome, upgraded_framed) =
            diagnostics::Handshake::finish(handshake, connection_result)?;
        Ok((outcome.into_connected()?, upgraded_framed.into_inner().1))
    }
    .await;
    let (connection_result, leftover) = match negotiated {
        Ok(result) => result,
        Err(error) => {
            shutdown_tls(&mut tls).await;
            return Err(error);
        }
    };
    let upgraded_framed = ironrdp_tokio::TokioFramed::new_with_leftover(tls, leftover);
    for input in deferred_inputs {
        // Preserve resize and input events generated while the certificate
        // dialog was visible, after authentication has established the session.
        let _ = input_tx.send(input);
    }
    log_rdp_negotiated_graphics(&config.connector, &connection_result);

    Ok((connection_result, upgraded_framed, display))
}

fn defer_or_cancel_preconnection_input(
    input: Option<RdpInputEvent>,
    deferred_inputs: &mut VecDeque<RdpInputEvent>,
) -> connector::ConnectorResult<()> {
    match input {
        Some(RdpInputEvent::Close) | None => {
            Err(connector::general_err!("RDP connection canceled"))
        }
        Some(input) => {
            deferred_inputs.push_back(input);
            Ok(())
        }
    }
}

async fn wait_for_rdp_authentication(
    input_rx: &mut tokio_mpsc::UnboundedReceiver<RdpInputEvent>,
    deferred_inputs: &mut VecDeque<RdpInputEvent>,
    connector: &mut connector::ClientConnector,
    certificate: &oxideterm_remote_desktop::RemoteDesktopServerCertificate,
) -> connector::ConnectorResult<()> {
    loop {
        match input_rx.recv().await {
            Some(RdpInputEvent::Authenticate {
                challenge_id,
                sha256_fingerprint,
                username,
                password,
                mut domain,
            }) => {
                let mut username = username.unwrap_or_default();
                if challenge_id != certificate.challenge_id
                    || sha256_fingerprint != certificate.sha256_fingerprint
                {
                    username.zeroize();
                    if let Some(domain) = domain.as_mut() {
                        domain.zeroize();
                    }
                    return Err(connector::general_err!(
                        "RDP certificate challenge no longer matches the active TLS stream"
                    ));
                }
                let Some(password) = password else {
                    username.zeroize();
                    if let Some(domain) = domain.as_mut() {
                        domain.zeroize();
                    }
                    return Err(connector::general_err!("RDP credentials are incomplete"));
                };
                if username.trim().is_empty() {
                    username.zeroize();
                    if let Some(domain) = domain.as_mut() {
                        domain.zeroize();
                    }
                    return Err(connector::general_err!("RDP credentials are incomplete"));
                }

                // IronRDP currently owns plain String credentials. This copy is
                // created only after certificate acceptance and remains scoped
                // to the native connector for the authenticated session.
                connector.config.credentials = Credentials::UsernamePassword {
                    username,
                    password: password.expose_secret().to_string(),
                };
                connector.config.domain = domain;
                connector.config.autologon = true;
                return Ok(());
            }
            Some(RdpInputEvent::Close) | None => {
                return Err(connector::general_err!("RDP connection canceled"));
            }
            Some(input) => deferred_inputs.push_back(input),
        }
    }
}

fn rdp_server_certificate(
    destination: &ClientRdpDestination,
    certificate: &x509_cert::Certificate,
) -> connector::ConnectorResult<oxideterm_remote_desktop::RemoteDesktopServerCertificate> {
    let der = certificate
        .to_der()
        .map_err(|error| connector::custom_err!("read RDP TLS certificate", error))?;
    let digest = Sha256::digest(&der);
    let fingerprint = digest
        .iter()
        .map(|byte| format!("{byte:02X}"))
        .collect::<Vec<_>>()
        .join(":");

    Ok(oxideterm_remote_desktop::RemoteDesktopServerCertificate {
        challenge_id: uuid::Uuid::new_v4().to_string(),
        protocol: RemoteDesktopProtocol::Rdp,
        endpoint: RemoteDesktopEndpoint::new(destination.host(), destination.port()),
        identity_kind: oxideterm_remote_desktop::RemoteDesktopServerIdentityKind::X509Certificate,
        security_method: "tls-credssp".to_string(),
        sha256_fingerprint: fingerprint,
        // native-tls exposes the authenticated certificate bytes but no
        // portable subject/validity parser. The fingerprint remains the
        // authoritative identity shown and pinned by OxideTerm.
        subject: None,
        issuer: None,
        valid_from: None,
        valid_to: None,
    })
}

pub(super) fn attach_client_virtual_channels(
    connector: &mut connector::ClientConnector,
    input_tx: tokio_mpsc::UnboundedSender<RdpInputEvent>,
    output_tx: ClientRdpOutputSender,
    session_options: RemoteDesktopSessionOptions,
    monitor_layout: RemoteDesktopMonitorLayout,
    shared_folder: Option<&std::path::Path>,
    shared_folder_writable: bool,
    audio_routing: Option<oxideterm_pcm_audio::HostAudioRoutingBridge>,
) -> connector::ConnectorResult<Arc<Mutex<RdpDisplayState>>> {
    let display = Arc::new(Mutex::new(
        RdpDisplayState::new(
            RemoteDesktopSize {
                width: u32::from(connector.config.desktop_size.width),
                height: u32::from(connector.config.desktop_size.height),
            },
            connector.config.desktop_scale_factor,
            session_options.display.use_all_monitors,
            &monitor_layout,
        )
        .map_err(|error| connector::custom_err!("DisplayControl layout", error))?,
    ));
    let callback_state = display.clone();
    let mut dynamic_channels =
        DrdynvcClient::new().with_dynamic_channel(DisplayControlClient::new(move |caps| {
            callback_state
                .lock()
                .map_err(|_| ironrdp::pdu::pdu_other_err!("DisplayControl", "state unavailable"))?
                .capabilities(caps)
        }));
    if !session_options.rdp.disable_graphics_pipeline {
        dynamic_channels =
            dynamic_channels.with_dynamic_channel(new_egfx_channel(output_tx.scroll_hint.clone()));
    }
    if session_options.audio.capture {
        dynamic_channels =
            dynamic_channels.with_dynamic_channel(AudioInputClient::new(input_tx.clone()));
    }
    connector.attach_static_channel(dynamic_channels);
    if session_options.rdp.redirect_printer || shared_folder.is_some() {
        super::devices::attach(
            connector,
            session_options.audio.playback,
            session_options.rdp.redirect_printer,
            shared_folder,
            shared_folder_writable,
        )?;
    }

    // CLIPRDR is attached as a normal static channel while the backend itself
    // bridges callbacks into OxideTerm's helper protocol.
    if session_options.clipboard.text
        || session_options.clipboard.images
        || session_options.clipboard.files
    {
        let clipboard = ClientClipboardBackend::new(input_tx, output_tx, session_options.clipboard);
        connector.attach_static_channel(CliprdrClient::new(Box::new(clipboard)));
    }

    // RDPSND is session-owned so disabling playback omits both negotiation and
    // the local device thread.
    if session_options.audio.playback {
        let audio_backend = PcmRdpsndBackend::new(audio_routing);
        connector.attach_static_channel(ironrdp::rdpsnd::client::Rdpsnd::new(Box::new(
            audio_backend,
        )));
    }

    Ok(display)
}

#[cfg(test)]
mod monitor_layout_tests {
    use super::*;
    use oxideterm_remote_desktop::{RemoteDesktopMonitor, RemoteDesktopMonitorOrientation};

    #[test]
    fn single_active_monitor_syncs_viewport_even_when_all_monitors_requested() {
        use ironrdp::displaycontrol::pdu::DisplayControlCapabilities;
        use ironrdp::dvc::pdu::{CreateRequestPdu, DrdynvcServerPdu};
        use ironrdp::{dvc::DvcProcessor as _, svc::SvcProcessor as _};

        for use_all_monitors in [false, true] {
            let mut worker = RdpWorkerConfig {
                endpoint: RemoteDesktopEndpoint::new("example.test", 3389),
                transport_endpoint: None,
                shared_folder: None,
                shared_folder_writable: false,
                socks_proxy: None,
                size: RemoteDesktopSize {
                    width: 3152,
                    height: 1941,
                },
                scale_factor: 0,
                graphics_epoch: 0,
                read_only: false,
                session_options: RemoteDesktopSessionOptions::default(),
                monitor_layout: RemoteDesktopMonitorLayout::default(),
            };
            worker.session_options.display.use_all_monitors = use_all_monitors;
            if use_all_monitors {
                worker.monitor_layout.monitors.push(RemoteDesktopMonitor {
                    stable_id: "external".into(),
                    left: 0,
                    top: 0,
                    width: 3840,
                    height: 2160,
                    primary: true,
                    desktop_scale_factor: 150,
                    device_scale_factor: 140,
                    physical_width_mm: None,
                    physical_height_mm: None,
                    orientation: RemoteDesktopMonitorOrientation::Landscape,
                });
            }
            let config = build_client_rdp_config(&worker).unwrap();
            let mut connector = connector::ClientConnector::new(
                config.connector.clone(),
                "127.0.0.1:1234".parse().unwrap(),
            );
            let (input_tx, _) = tokio_mpsc::unbounded_channel();
            let (output_tx, _) = client_rdp_output_channel(4);
            attach_client_virtual_channels(
                &mut connector,
                input_tx,
                output_tx,
                config.session_options.clone(),
                config.monitor_layout.clone(),
                None,
                false,
                None,
            )
            .unwrap();
            let channel = connector
                .static_channels
                .get_by_type_mut::<DrdynvcClient>()
                .unwrap()
                .channel_processor_downcast_mut::<DrdynvcClient>()
                .unwrap();
            let create = ironrdp_core::encode_vec(&DrdynvcServerPdu::Create(
                CreateRequestPdu::new(7, ironrdp::displaycontrol::CHANNEL_NAME.into()),
            ))
            .unwrap();
            channel.process(&create).unwrap();
            let caps =
                DisplayControlPdu::Caps(DisplayControlCapabilities::new(1, 8192, 8192).unwrap());
            let caps_bytes = ironrdp_core::encode_vec(&caps).unwrap();
            let messages = channel
                .get_dvc_by_channel_id_mut::<DisplayControlClient>(7)
                .unwrap()
                .processor_mut()
                .process(7, &caps_bytes)
                .unwrap();
            assert_eq!(
                messages.len(),
                1,
                "initial desktop size was never sent over DisplayControl"
            );
            let encoded = ironrdp_core::encode_vec(messages[0].as_ref()).unwrap();
            let DisplayControlPdu::MonitorLayout(layout) = ironrdp_core::decode(&encoded).unwrap()
            else {
                panic!("expected the initial monitor layout");
            };
            assert_eq!(layout.monitors().len(), 1);
            assert!(layout.monitors()[0].is_primary());
            assert_eq!(
                layout.monitors()[0].dimensions(),
                (3152, 1940),
                "one active display must preserve the viewport; all monitors: {use_all_monitors}"
            );
            assert_eq!(layout.monitors()[0].desktop_scale_factor(), Some(100));
        }
    }

    #[test]
    fn display_control_layout_preserves_primary_relative_topology() {
        let layout = RemoteDesktopMonitorLayout {
            monitors: vec![
                RemoteDesktopMonitor {
                    stable_id: "primary".to_string(),
                    left: 0,
                    top: 0,
                    width: 1920,
                    height: 1080,
                    primary: true,
                    desktop_scale_factor: 100,
                    device_scale_factor: 100,
                    physical_width_mm: None,
                    physical_height_mm: None,
                    orientation: RemoteDesktopMonitorOrientation::Landscape,
                },
                RemoteDesktopMonitor {
                    stable_id: "left".to_string(),
                    left: -1280,
                    top: 0,
                    width: 1280,
                    height: 1024,
                    primary: false,
                    desktop_scale_factor: 100,
                    device_scale_factor: 100,
                    physical_width_mm: None,
                    physical_height_mm: None,
                    orientation: RemoteDesktopMonitorOrientation::Landscape,
                },
            ],
        };

        let encoded = build_display_control_layout(&layout).unwrap();

        assert_eq!(encoded.monitors().len(), 2);
        assert!(encoded.monitors()[0].is_primary());
        assert_eq!(encoded.monitors()[0].position(), Some((0, 0)));
        assert_eq!(encoded.monitors()[1].position(), Some((-1280, 0)));
        assert_eq!(encoded.monitors()[1].dimensions(), (1280, 1024));
    }
}

fn display_control_resize_available(active_stage: &mut ActiveStage) -> bool {
    active_stage
        .get_dvc::<DisplayControlClient>()
        .is_some_and(|channel| channel.processor().ready())
}

fn publish_rdp_resize_capability(
    active_stage: &mut ActiveStage,
    output_tx: &ClientRdpOutputSender,
    last_reported: &mut Option<NegotiatedCapabilityStatus>,
) -> SessionResult<()> {
    let resize = if display_control_resize_available(active_stage) {
        NegotiatedCapabilityStatus::Supported
    } else {
        NegotiatedCapabilityStatus::Unsupported
    };
    if *last_reported == Some(resize) {
        return Ok(());
    }

    // Report only negotiated DisplayControl evidence. The provider manifest
    // describes helper potential, not what this server actually exposed.
    send_client_rdp_event(
        output_tx,
        RemoteDesktopHelperEvent::CapabilitiesNegotiated {
            capabilities: NegotiatedCapabilities {
                resize,
                ..NegotiatedCapabilities::default()
            },
        },
    )?;
    *last_reported = Some(resize);
    Ok(())
}

fn begin_rdp_frame_transition(
    output_tx: &ClientRdpOutputSender,
    frame_state: &mut ClientRdpFrameState,
) -> SessionResult<u64> {
    let Some(graphics_epoch) = frame_state.begin_reactivation() else {
        return Ok(frame_state.graphics_epoch);
    };
    send_client_rdp_event(
        output_tx,
        RemoteDesktopHelperEvent::FrameStreamReset { graphics_epoch },
    )?;
    Ok(graphics_epoch)
}

fn encode_pending_microphone_packets(
    active_stage: &mut ActiveStage,
) -> Option<SessionResult<Vec<u8>>> {
    let audio_input_channel = active_stage.get_dvc::<AudioInputClient>()?;
    let channel_id = audio_input_channel.channel_id();
    let audio_input = audio_input_channel.processor();
    let messages = audio_input.drain_messages();
    if messages.is_empty() {
        return None;
    }
    let messages = match encode_dvc_messages(channel_id, messages, ChannelFlags::empty()) {
        Ok(messages) => messages,
        Err(error) => return Some(Err(session::SessionError::encode(error))),
    };
    Some(
        active_stage
            .process_svc_processor_messages(SvcProcessorMessages::<DrdynvcClient>::new(messages)),
    )
}

async fn shutdown_tls(stream: &mut (impl AsyncWrite + Unpin)) {
    // Both deadlines together stay below the host's two-second reap timeout.
    match tokio::time::timeout(
        Duration::from_millis(350),
        tokio::io::AsyncWriteExt::shutdown(stream),
    )
    .await
    {
        Ok(Ok(())) => {}
        Ok(Err(error)) => eprintln!("[oxideterm:rdp] TLS shutdown failed: {:?}", error.kind()),
        Err(_) => eprintln!("[oxideterm:rdp] TLS shutdown timed out"),
    }
}

pub(super) async fn run_native_rdp_active_session(
    mut framed: UpgradedRdpFramed,
    connection_result: ConnectionResult,
    latest_graphics_epoch: &mut u64,
    input_rx: &mut tokio_mpsc::UnboundedReceiver<RdpInputEvent>,
    output_tx: &ClientRdpOutputSender,
    display: &Arc<Mutex<RdpDisplayState>>,
) -> SessionResult<ClientRdpControlFlow> {
    let result = drive_active_session(
        &mut framed,
        connection_result,
        latest_graphics_epoch,
        input_rx,
        output_tx,
        display,
    )
    .await;
    shutdown_tls(framed.get_inner_mut().0).await;
    result
}

async fn drive_active_session(
    framed: &mut UpgradedRdpFramed,
    connection_result: ConnectionResult,
    latest_graphics_epoch: &mut u64,
    input_rx: &mut tokio_mpsc::UnboundedReceiver<RdpInputEvent>,
    output_tx: &ClientRdpOutputSender,
    display: &Arc<Mutex<RdpDisplayState>>,
) -> SessionResult<ClientRdpControlFlow> {
    let mut image = DecodedImage::new(
        RDP_DECODED_FRAME_PIXEL_FORMAT,
        connection_result.desktop_size.width,
        connection_result.desktop_size.height,
    );
    // Keep the factory for every server-driven Deactivation-Reactivation Sequence.
    let activation_factory = connection_result.activation_factory;
    let mut active_stage = ActiveStageBuilder {
        static_channels: connection_result.static_channels,
        user_channel_id: connection_result.user_channel_id,
        io_channel_id: connection_result.io_channel_id,
        message_channel_id: connection_result.message_channel_id,
        share_id: connection_result.share_id,
        compression_type: connection_result.compression_type,
        enable_server_pointer: connection_result.enable_server_pointer,
        pointer_software_rendering: connection_result.pointer_software_rendering,
    }
    .build();
    let mut clipboard_cleanup = tokio::time::interval(RDP_CLIPBOARD_TIMEOUT_POLL_INTERVAL);
    let mut frame_state = ClientRdpFrameState {
        graphics_epoch: *latest_graphics_epoch,
        ..ClientRdpFrameState::default()
    };
    let mut last_reported_resize_capability = None;
    let mut has_reactivated = false;
    let mut reactivation: Option<RdpReactivation> = None;
    let mut deferred_inputs = VecDeque::new();

    let video_clock = std::time::Instant::now();
    let disconnect_reason = 'session: loop {
        flush_pending_rdp_base_frame(output_tx, &image, &mut frame_state)?;
        flush_pending_rdp_graphics_updates(output_tx, &image, &mut frame_state)?;
        if frame_state.published_first_desktop_frame {
            publish_rdp_resize_capability(
                &mut active_stage,
                output_tx,
                &mut last_reported_resize_capability,
            )?;
        }
        let graphics_flush_delay = frame_state.graphics_accumulator.next_flush_delay();
        let decoding = active_stage
            .get_dvc::<ironrdp_egfx::client::GraphicsPipelineClient>()
            .is_some_and(|channel| channel.processor().has_pending_decodes());

        let mut outputs = tokio::select! {
            _ = async {
                // A silent server may wait for our frame ACK. Drive the
                // deadline even if a driver never signals completion.
                let _=tokio::time::timeout(std::time::Duration::from_millis(16), DECODE_WAKE.notified()).await;
            }, if decoding => {
                active_stage.poll_graphics_pipeline(&mut image,
                    ironrdp_core::MonotonicInstant::from_millis(video_clock.elapsed().as_millis() as u64))?
            }
            _ = wait_for_graphics_accumulator_flush(graphics_flush_delay) => {
                flush_pending_rdp_graphics_updates(output_tx, &image, &mut frame_state)?;
                Vec::new()
            }
            frame = framed.read_pdu() => {
                let (action, payload) = frame
                    .map_err(|error| {
                        if rdp_frame_read_error_context(&error)
                            == "server closed established RDP session while reading frames"
                        {
                            session::custom_err!(
                                "server closed established RDP session while reading frames",
                                error
                            )
                        } else {
                            session::custom_err!("read RDP frame", error)
                        }
                    })?;
                let result = if let Some(activation) = reactivation.as_mut() {
                    let outputs = activation.process(&mut active_stage, &mut image, action, &payload)
                        .map_err(|mut error| {
                            if diagnostics::error_context(&error) == "decode error" {
                                error.set_context("display reactivation frame");
                            }
                            error
                        })?;
                    Ok(outputs)
                } else {
                    process_server_frame(&mut active_stage, &mut image, action, &payload, connection_result.io_channel_id)
                };
                result.map_err(|mut error| {
                    error.set_context(match (action, has_reactivated) {
                        (ironrdp::pdu::Action::FastPath, false) => "Fast-Path frame",
                        (ironrdp::pdu::Action::FastPath, true) => "Fast-Path frame after display reactivation",
                        (ironrdp::pdu::Action::X224, false) => "X224 frame",
                        (ironrdp::pdu::Action::X224, true) => "X224 frame after display reactivation",
                    });
                    error
                })?
            }
            input = async {
                if !frame_state.awaiting_reactivation && let Some(input) = deferred_inputs.pop_front() {
                    return Some(input);
                }
                input_rx.recv().await
            } => {
                let input = input.ok_or_else(|| session::general_err!("RDP input channel closed"))?;
                if frame_state.awaiting_reactivation && matches!(input, RdpInputEvent::Motion(_) | RdpInputEvent::FastPath(_) | RdpInputEvent::PasteClipboard(_)) {
                    // Preserve input order until the graphics/input handlers are active again.
                    // Close remains actionable even if the server stalls during negotiation.
                    deferred_inputs.push_back(input);
                    Vec::new()
                } else { match input {
                    RdpInputEvent::Resize {
                        width,
                        height,
                        scale_factor,
                        physical_size,
                    } => {
                        let result = display.lock().map_err(|_| session::general_err!("DisplayControl state unavailable"))?
                            .resize(u32::from(width), u32::from(height), scale_factor, physical_size);
                        if result.is_err() {
                            eprintln!("[oxideterm:rdp] invalid viewport ignored");
                            Vec::new()
                        } else {
                            encode_pending_display_layout(&mut active_stage, display)?
                        }
                    }
                    RdpInputEvent::Motion(pending) => {
                        let events = pending.lock().map_err(|_| session::general_err!("RDP motion unavailable"))?.take().unwrap_or_default();
                        active_stage.process_fastpath_input(&mut image, &events)?
                    }
                    RdpInputEvent::FastPath(events) => {
                        if events.iter().any(|event| matches!(event, FastPathInputEvent::MouseEvent(mouse)
                            if mouse.number_of_wheel_rotation_units != 0)) {
                            frame_state.last_wheel = Some(Instant::now());
                        }
                        active_stage.process_fastpath_input(&mut image, &events)?
                    }
                    RdpInputEvent::Clipboard(message) => {
                        process_clipboard_message(&mut active_stage, message)?
                    }
                    RdpInputEvent::SetClipboardText { text, paste } => {
                        advertise_local_clipboard_text(&mut active_stage, text, paste, output_tx)?
                    }
                    RdpInputEvent::PasteClipboard(generation) => {
                        let ready = active_stage.get_svc_processor_mut::<CliprdrClient>()
                            .and_then(|cliprdr| cliprdr.downcast_backend_mut::<ClientClipboardBackend>())
                            .is_some_and(|backend| backend.take_ready_paste(generation));
                        if ready {
                            active_stage.process_fastpath_input(&mut image, &rdp_paste_input_events())?
                        } else {
                            Vec::new()
                        }
                    }
                    RdpInputEvent::SetClipboardData(data) => {
                        advertise_local_clipboard_data(&mut active_stage, data)?
                    }
                    RdpInputEvent::SetClipboardFiles { transfer_id, paths } => {
                        advertise_local_clipboard_files(
                            &mut active_stage,
                            transfer_id,
                            paths,
                        )?
                    }
                    RdpInputEvent::CancelClipboardTransfer(transfer_id) => {
                        cancel_clipboard_transfer(&mut active_stage, &transfer_id);
                        Vec::new()
                    }
                    RdpInputEvent::UpdateDisplayLayout(layout) => {
                        let result = display.lock().map_err(|_| session::general_err!("DisplayControl state unavailable"))?
                            .update_monitors(&layout);
                        if result.is_err() {
                            eprintln!("[oxideterm:rdp] invalid monitor layout ignored");
                            Vec::new()
                        } else {
                            encode_pending_display_layout(&mut active_stage, display)?
                        }
                    }
                    RdpInputEvent::MicrophoneReady => {
                        if let Some(response_frame) =
                            encode_pending_microphone_packets(&mut active_stage)
                        {
                            vec![ActiveStageOutput::ResponseFrame(response_frame?)]
                        } else {
                            Vec::new()
                        }
                    }
                    RdpInputEvent::Authenticate { .. } => {
                        // Authentication is consumed before ActiveStage is
                        // created. Ignore a delayed duplicate bound to the
                        // already-established session.
                        Vec::new()
                    }
                    RdpInputEvent::RequestFrame => {
                        send_client_rdp_base_frame(output_tx, &image, &mut frame_state, false)?;
                        Vec::new()
                    }
                    RdpInputEvent::Close => {
                        if !frame_state.awaiting_reactivation {
                            let close = close_active_session(framed, &mut active_stage, &mut image, connection_result.io_channel_id);
                            match tokio::time::timeout(Duration::from_millis(750), close).await {
                                Ok(result) => result?,
                                Err(_) => eprintln!("[oxideterm:rdp] shutdown response timed out"),
                            }
                        }
                        break 'session GracefulDisconnectReason::UserInitiated;
                    }
                } }
            }
            _ = wait_for_pending_device_poll(
                super::devices::has_pending_work() && !frame_state.awaiting_reactivation
            ) => {
                super::devices::poll(&mut active_stage)?.into_iter().collect()
            }
            _ = clipboard_cleanup.tick() => {
                drive_clipboard_timeouts(&mut active_stage)?
            }
        };

        let finalized = reactivation.as_ref().is_some_and(RdpReactivation::finished);
        // xrdp can resume RemoteFX output before (or without) Font Map. The
        // first negotiated graphics update makes the new desktop usable;
        // keep routing finalization PDUs without holding pixels or input.
        if frame_state.awaiting_reactivation
            && (finalized
                || reactivation.as_ref().is_some_and(|r| r.negotiated)
                    && outputs
                        .iter()
                        .any(|output| matches!(output, ActiveStageOutput::GraphicsUpdate(_))))
        {
            frame_state.finish_reactivation();
            has_reactivated = true;
            display
                .lock()
                .map_err(|_| session::general_err!("DisplayControl state unavailable"))?
                .reactivating = false;
            outputs.extend(encode_pending_display_layout(&mut active_stage, display)?);
        }
        if finalized {
            reactivation = None;
        }

        let damage = active_stage.take_damage_regions();
        let mut regions = (!damage.is_empty()).then_some(damage);
        for output in outputs {
            match output {
                ActiveStageOutput::ResponseFrame(frame) => framed
                    .write_all(&frame)
                    .await
                    .map_err(|error| session::custom_err!("write response", error))?,
                ActiveStageOutput::GraphicsUpdate(region) => {
                    if let Some(damage) = regions.take() {
                        for rect in damage {
                            let base = frame_state.graphics_sync.needs_base();
                            send_client_rdp_graphics_update(
                                output_tx,
                                &image,
                                rect,
                                &mut frame_state,
                            )?;
                            if base {
                                break;
                            }
                        }
                    } else {
                        send_client_rdp_graphics_update(
                            output_tx,
                            &image,
                            region,
                            &mut frame_state,
                        )?;
                    }
                }
                ActiveStageOutput::PointerPosition { x, y } => {
                    send_client_rdp_event(
                        output_tx,
                        RemoteDesktopHelperEvent::Cursor {
                            x: u32::from(x),
                            y: u32::from(y),
                            width: 0,
                            height: 0,
                        },
                    )?;
                }
                ActiveStageOutput::PointerDefault => {
                    send_client_rdp_event(output_tx, RemoteDesktopHelperEvent::CursorDefault)?;
                }
                ActiveStageOutput::PointerHidden => {
                    send_client_rdp_event(output_tx, RemoteDesktopHelperEvent::CursorHidden)?;
                }
                ActiveStageOutput::PointerBitmap(pointer) => {
                    send_client_rdp_event(
                        output_tx,
                        RemoteDesktopHelperEvent::CursorShape {
                            shape: RemoteDesktopCursorShape::new(
                                RemoteDesktopSize {
                                    width: u32::from(pointer.width),
                                    height: u32::from(pointer.height),
                                },
                                u32::from(pointer.hotspot_x),
                                u32::from(pointer.hotspot_y),
                                RemoteDesktopFrameFormat::Rgba8,
                                pointer.bitmap_data.clone(),
                            ),
                        },
                    )?;
                }
                ActiveStageOutput::DeactivateAll => {
                    display
                        .lock()
                        .map_err(|_| session::general_err!("DisplayControl state unavailable"))?
                        .reactivating = true;
                    if reactivation
                        .as_ref()
                        .is_some_and(|activation| activation.negotiated)
                    {
                        // A new resize interrupted finalization after accepting a new canvas.
                        // Retire that generation too, including any early EGFX output.
                        frame_state.finish_reactivation();
                    }
                    let graphics_epoch = begin_rdp_frame_transition(output_tx, &mut frame_state)?;
                    *latest_graphics_epoch = graphics_epoch;
                    reactivation = Some(RdpReactivation::new(
                        activation_factory.create(),
                        connection_result.enable_server_pointer,
                        connection_result.pointer_software_rendering,
                    ));
                }
                ActiveStageOutput::Terminate(reason) => break 'session reason,
                ActiveStageOutput::MultitransportRequest(_)
                | ActiveStageOutput::KeyboardIndicators(_)
                | ActiveStageOutput::KeyboardImeStatus(_)
                | ActiveStageOutput::PlaySound(_)
                | ActiveStageOutput::ServerStatus(_)
                | ActiveStageOutput::AutoDetect(_)
                | ActiveStageOutput::SaveSessionInfo { .. }
                | ActiveStageOutput::MonitorLayout(_)
                | ActiveStageOutput::WindowingOrders(_)
                | ActiveStageOutput::WindowSurfaceUpdates(_)
                | ActiveStageOutput::SessionId(_)
                | ActiveStageOutput::LogonErrors(_)
                | ActiveStageOutput::AutoReconnectFailed
                | ActiveStageOutput::ServerRedirection(_) => {}
                ActiveStageOutput::AutoReconnectCookie(mut cookie) => {
                    // OxideTerm currently performs credential-backed retries. Erase the unused
                    // reconnect credential immediately instead of retaining it without an owner.
                    cookie.random_bits.zeroize();
                }
            }
        }
        if frame_state.published_first_desktop_frame {
            publish_rdp_resize_capability(
                &mut active_stage,
                output_tx,
                &mut last_reported_resize_capability,
            )?;
        }
    };

    Ok(ClientRdpControlFlow::TerminatedGracefully(
        disconnect_reason,
    ))
}

async fn close_active_session(
    framed: &mut UpgradedRdpFramed,
    stage: &mut ActiveStage,
    image: &mut DecodedImage,
    io_channel_id: u16,
) -> SessionResult<()> {
    // The output consumer has gone away. Finish ShutdownDenied and the
    // disconnect ultimatum without trying to publish more pixels or input.
    let mut outputs = stage.graceful_shutdown()?;
    loop {
        for output in outputs {
            match output {
                ActiveStageOutput::ResponseFrame(frame) => framed
                    .write_all(&frame)
                    .await
                    .map_err(|error| session::custom_err!("write shutdown", error))?,
                ActiveStageOutput::Terminate(_) | ActiveStageOutput::DeactivateAll => return Ok(()),
                ActiveStageOutput::AutoReconnectCookie(mut cookie) => cookie.random_bits.zeroize(),
                _ => {}
            }
        }
        let (action, payload) = framed
            .read_pdu()
            .await
            .map_err(|error| session::custom_err!("read shutdown", error))?;
        outputs = process_server_frame(stage, image, action, &payload, io_channel_id)?;
    }
}

pub(super) fn reset_graphics_base_after_reactivation(frame_state: &mut ClientRdpFrameState) {
    frame_state.graphics_sync.mark_needs_base();
    frame_state.graphics_accumulator.clear();
    frame_state.pending_base_frame = false;
    frame_state.pending_base_frame_can_publish_ready = false;
}

pub(super) fn flush_pending_rdp_base_frame(
    output_tx: &ClientRdpOutputSender,
    image: &DecodedImage,
    frame_state: &mut ClientRdpFrameState,
) -> SessionResult<()> {
    if frame_state.awaiting_reactivation || !frame_state.pending_base_frame {
        return Ok(());
    }

    let publish_ready = frame_state.pending_base_frame_can_publish_ready;
    send_client_rdp_base_frame(output_tx, image, frame_state, publish_ready)
}

pub(super) async fn wait_for_graphics_accumulator_flush(delay: Option<Duration>) {
    match delay {
        Some(delay) => tokio::time::sleep(delay).await,
        None => future::pending::<()>().await,
    }
}

async fn wait_for_pending_device_poll(active: bool) {
    if active {
        tokio::time::sleep(Duration::from_millis(50)).await;
    } else {
        future::pending::<()>().await;
    }
}

pub(super) fn flush_pending_rdp_graphics_updates(
    output_tx: &ClientRdpOutputSender,
    image: &DecodedImage,
    frame_state: &mut ClientRdpFrameState,
) -> SessionResult<()> {
    flush_rdp_graphics_updates(output_tx, image, frame_state, false)
}

#[cfg(test)]
pub(super) fn flush_queued_rdp_graphics_updates(
    output_tx: &ClientRdpOutputSender,
    image: &DecodedImage,
    frame_state: &mut ClientRdpFrameState,
) -> SessionResult<()> {
    flush_rdp_graphics_updates(output_tx, image, frame_state, true)
}

pub(super) fn flush_rdp_graphics_updates(
    output_tx: &ClientRdpOutputSender,
    image: &DecodedImage,
    frame_state: &mut ClientRdpFrameState,
    force: bool,
) -> SessionResult<()> {
    if frame_state.awaiting_reactivation {
        return Ok(());
    }
    let rects = if force {
        frame_state.graphics_accumulator.take_rects()
    } else {
        frame_state.graphics_accumulator.take_ready_rects()
    };
    let Some(rects) = rects else {
        return Ok(());
    };
    if frame_state.pending_base_frame
        || image.external_desktop().is_some()
        || frame_state.graphics_sync.needs_base()
        || rects
            .iter()
            .copied()
            .any(|rect| rect_covers_image(rect, image))
    {
        return send_client_rdp_base_frame(output_tx, image, frame_state, true);
    }

    match output_tx.check_graphics_capacity(false) {
        Ok(()) => {}
        Err(mpsc::TrySendError::Full(_)) => {
            frame_state.pending_base_frame = true;
            frame_state.graphics_sync.mark_needs_base();
            return Ok(());
        }
        Err(mpsc::TrySendError::Disconnected(_)) => {
            return Err(session::general_err!("RDP output channel closed"));
        }
    }

    let trace_id = frame_state.next_graphics_trace_id();
    let size = remote_size_for_image(image);
    let format = frame_format_for_image(image);
    for &rect in &rects {
        frame_state.graphics_diagnostics.record_dirty_update(
            trace_id,
            size,
            rect,
            rect.expected_len(format).unwrap_or_default(),
        );
    }
    if let Some(frame) = output_tx.stager.try_stage(
        size,
        format,
        frame_state.graphics_epoch,
        Some(trace_id),
        &rects,
        image.data(),
    ) {
        return queue_rdp_delta(output_tx, ClientRdpOutput::Staged(frame), frame_state);
    }
    let event = attach_graphics_metadata(
        accumulated_graphics_event(image, rects),
        frame_state.graphics_epoch,
        trace_id,
    );
    send_client_rdp_graphics_event(output_tx, event, frame_state)
}

pub(super) fn send_client_rdp_base_frame(
    output_tx: &ClientRdpOutputSender,
    image: &DecodedImage,
    frame_state: &mut ClientRdpFrameState,
    publish_ready: bool,
) -> SessionResult<()> {
    if frame_state.awaiting_reactivation {
        frame_state.graphics_sync.mark_needs_base();
        return Ok(());
    }
    if let Err(mpsc::TrySendError::Disconnected(_)) = output_tx.check_graphics_capacity(true) {
        return Err(session::general_err!("RDP output channel closed"));
    }
    let trace_id = frame_state.next_graphics_trace_id();
    frame_state.graphics_accumulator.clear();
    frame_state.scroll_window = None;
    let size = remote_size_for_image(image);
    let staged = image
        .external_desktop()
        .and_then(crate::egfx::desktop)
        .and_then(|desktop| {
            desktop.stage(
                &output_tx.stager,
                frame_state.graphics_epoch,
                Some(trace_id),
            )
        });
    let output = match staged.or_else(|| {
        output_tx.stager.try_stage_desktop(
            size,
            frame_format_for_image(image),
            frame_state.graphics_epoch,
            Some(trace_id),
            image.data(),
        )
    }) {
        Some(frame) => ClientRdpOutput::Staged(frame),
        None => ClientRdpOutput::Event(attach_graphics_metadata(
            base_frame_event(image),
            frame_state.graphics_epoch,
            trace_id,
        )),
    };
    frame_state
        .graphics_diagnostics
        .record_base_frame(trace_id, size, queued_pixels(&output));
    match output_tx.try_send_graphics(output) {
        Ok(()) => {
            frame_state.pending_base_frame = false;
            frame_state.pending_base_frame_can_publish_ready = false;
            frame_state.graphics_sync.mark_synced();
            if publish_ready && !frame_state.published_first_desktop_frame {
                for event in native_rdp_desktop_ready_events(remote_size_for_image(image)) {
                    output_tx
                        .send_control(ClientRdpOutput::Event(event))
                        .map_err(|error| session::custom_err!("send RDP ready event", error))?;
                }
                frame_state.published_first_desktop_frame = true;
            }
            Ok(())
        }
        Err(mpsc::TrySendError::Full(_)) => {
            // Keep retrying a complete frame; dirty updates are not safe again
            // until this recovery boundary is queued successfully.
            frame_state.pending_base_frame = true;
            frame_state.pending_base_frame_can_publish_ready |= publish_ready;
            frame_state.graphics_sync.mark_needs_base();
            Ok(())
        }
        Err(mpsc::TrySendError::Disconnected(_)) => {
            Err(session::general_err!("RDP output channel closed"))
        }
    }
}

pub(super) fn send_client_rdp_graphics_update(
    output_tx: &ClientRdpOutputSender,
    image: &DecodedImage,
    region: InclusiveRectangle,
    frame_state: &mut ClientRdpFrameState,
) -> SessionResult<()> {
    frame_state.graphics_diagnostics.record_graphics_update();
    if frame_state.awaiting_reactivation {
        frame_state.graphics_diagnostics.record_skipped_update();
        return Ok(());
    }
    let Some(rect) =
        graphics_update_rect_for_accumulator(image, region, frame_state.graphics_sync)?
    else {
        frame_state.graphics_diagnostics.record_skipped_update();
        return Ok(());
    };

    // Disjoint updates (notably the new strip after a scroll) do not invalidate the candidate.
    let previous = frame_state.scroll_window.take_if(|(old, _)| {
        old.x < rect.x + rect.width
            && old.y < rect.y + rect.height
            && rect.x < old.x + old.width
            && rect.y < old.y + old.height
    });
    if output_tx.stager.supports_commands()
        && !frame_state.graphics_sync.needs_base()
        && !frame_state.pending_base_frame
        && frame_state.graphics_accumulator.pending_regions() == 0
        && frame_format_for_image(image) == RemoteDesktopFrameFormat::Bgra8
        && let Some(rows) = desktop_draw::Rows::new(image.data(), image.width().into(), rect)
    {
        let hint = output_tx.scroll_hint.swap(0, Ordering::Relaxed);
        let size = remote_size_for_image(image);
        let mut command = rows
            .solid()
            .map(|draw| RemoteDesktopHelperEvent::FrameUpdate {
                update: draw.update(size, rect),
            });
        if command.is_none()
            && (hint != 0
                || frame_state
                    .last_wheel
                    .is_some_and(|t| t.elapsed() < Duration::from_millis(400)))
            && !rect_covers_image(rect, image)
            && (4096..=9 * 1024 * 1024).contains(&rect_pixels(rect))
        {
            let mut data = previous
                .filter(|(region, _)| *region == rect)
                .map(|(_, data)| data)
                .unwrap_or_default();
            let local =
                oxideterm_remote_desktop::RemoteDesktopRect::new(0, 0, rect.width, rect.height);
            if let Some(prior) = desktop_draw::Rows::new(&data, rect.width, local) {
                command = rows.scroll(prior, size, rect, (hint != 0).then_some(hint));
            }
            data.clear();
            data.reserve(rect_pixels(rect) as usize * 4);
            for y in rect.y..rect.y + rect.height {
                let begin = ((y * size.width + rect.x) * 4) as usize;
                data.extend_from_slice(&image.data()[begin..begin + rect.width as usize * 4]);
            }
            frame_state.scroll_window = Some((rect, data));
            // Seed the window from exactly the delta queued here, not a subsequent
            // accumulator flush whose pixels may have changed in the meantime.
            if command.is_none() {
                frame_state.graphics_accumulator.queue_rect(rect);
                return flush_rdp_graphics_updates(output_tx, image, frame_state, true);
            }
        }
        if let Some(event) = command {
            let trace = frame_state.next_graphics_trace_id();
            let event = attach_graphics_metadata(event, frame_state.graphics_epoch, trace);
            return send_client_rdp_graphics_event(output_tx, event, frame_state);
        }
    }
    if frame_state.graphics_sync.needs_base() || rect_covers_image(rect, image) {
        // Base frames are the synchronization boundary. Queue them through the
        // dedicated path so the first real desktop frame can publish Connected
        // only after the UI has a complete framebuffer.
        return send_client_rdp_base_frame(output_tx, image, frame_state, true);
    }

    frame_state.graphics_accumulator.queue_rect(rect);
    if frame_state
        .graphics_accumulator
        .should_promote_to_base(image)
    {
        let pending_regions = frame_state.graphics_accumulator.pending_regions();
        frame_state.graphics_accumulator.clear();
        if remote_rdp_helper_graphics_diagnostics_enabled() {
            eprintln!(
                "[oxideterm:rdp-helper-graphics] pending_regions={pending_regions} promoted_to_base=true"
            );
        }
        return send_client_rdp_base_frame(output_tx, image, frame_state, true);
    }
    flush_pending_rdp_graphics_updates(output_tx, image, frame_state)
}

pub(super) fn send_client_rdp_graphics_event(
    output_tx: &ClientRdpOutputSender,
    event: RemoteDesktopHelperEvent,
    frame_state: &mut ClientRdpFrameState,
) -> SessionResult<()> {
    if frame_state.awaiting_reactivation {
        frame_state.graphics_sync.mark_needs_base();
        return Ok(());
    }
    if matches!(event, RemoteDesktopHelperEvent::Frame { .. }) {
        match output_tx.try_send_graphics(ClientRdpOutput::Event(event)) {
            Ok(()) => {
                frame_state.pending_base_frame = false;
                frame_state.pending_base_frame_can_publish_ready = false;
                frame_state.graphics_sync.mark_synced();
                return Ok(());
            }
            Err(mpsc::TrySendError::Full(_)) => {
                frame_state.pending_base_frame = true;
                frame_state.graphics_sync.mark_needs_base();
                return Ok(());
            }
            Err(mpsc::TrySendError::Disconnected(_)) => {
                return Err(session::general_err!("RDP output channel closed"));
            }
        }
    }
    if frame_state.pending_base_frame || frame_state.graphics_sync.needs_base() {
        frame_state.graphics_sync.mark_needs_base();
        return Ok(());
    }

    queue_rdp_delta(output_tx, ClientRdpOutput::Event(event), frame_state)
}

fn queue_rdp_delta(
    output_tx: &ClientRdpOutputSender,
    output: ClientRdpOutput,
    frame_state: &mut ClientRdpFrameState,
) -> SessionResult<()> {
    match output_tx.try_send_graphics(output) {
        Ok(()) => Ok(()),
        Err(mpsc::TrySendError::Full(_)) => {
            // Dirty rectangles are relative to the UI's backing frame. If the
            // bridge is saturated, drop the stale delta chain and recover with
            // the latest complete image once capacity returns.
            frame_state.pending_base_frame = true;
            frame_state.graphics_sync.mark_needs_base();
            Ok(())
        }
        Err(mpsc::TrySendError::Disconnected(_)) => {
            Err(session::general_err!("RDP output channel closed"))
        }
    }
}

pub(super) fn attach_graphics_metadata(
    event: RemoteDesktopHelperEvent,
    graphics_epoch: u64,
    trace_id: u64,
) -> RemoteDesktopHelperEvent {
    match event {
        RemoteDesktopHelperEvent::Frame { frame } => RemoteDesktopHelperEvent::Frame {
            frame: frame
                .with_graphics_epoch(graphics_epoch)
                .with_trace_id(trace_id),
        },
        RemoteDesktopHelperEvent::FrameUpdate { update } => RemoteDesktopHelperEvent::FrameUpdate {
            update: update
                .with_graphics_epoch(graphics_epoch)
                .with_trace_id(trace_id),
        },
        RemoteDesktopHelperEvent::FrameUpdateBatch { batch } => {
            RemoteDesktopHelperEvent::FrameUpdateBatch {
                batch: oxideterm_remote_desktop::RemoteDesktopFrameUpdateBatch::new(
                    batch
                        .updates
                        .into_iter()
                        .map(|update| {
                            update
                                .with_graphics_epoch(graphics_epoch)
                                .with_trace_id(trace_id)
                        })
                        .collect(),
                ),
            }
        }
        event => event,
    }
}

pub(super) fn frame_pixels(size: RemoteDesktopSize) -> u64 {
    u64::from(size.width).saturating_mul(u64::from(size.height))
}

pub(super) fn rect_pixels(rect: oxideterm_remote_desktop::RemoteDesktopRect) -> u64 {
    u64::from(rect.width).saturating_mul(u64::from(rect.height))
}

pub(super) fn ratio_per_mille(numerator: u64, denominator: u64) -> u64 {
    if denominator == 0 {
        return 0;
    }
    numerator.saturating_mul(1000) / denominator
}

pub(super) fn remote_rdp_helper_graphics_diagnostics_enabled() -> bool {
    std::env::var_os(RDP_GRAPHICS_DIAGNOSTICS_ENV).is_some()
}

pub(super) fn send_client_rdp_event(
    output_tx: &ClientRdpOutputSender,
    event: RemoteDesktopHelperEvent,
) -> SessionResult<()> {
    if client_rdp_event_can_be_dropped_under_backpressure(&event) {
        match output_tx.try_send_graphics(ClientRdpOutput::Event(event)) {
            Ok(()) | Err(mpsc::TrySendError::Full(_)) => return Ok(()),
            Err(mpsc::TrySendError::Disconnected(_)) => {
                return Err(session::general_err!("RDP output channel closed"));
            }
        }
    }

    // Base frames and control-like visual events must not be dropped because
    // the UI relies on them to establish backing state and cursor shape.
    output_tx
        .send_control(ClientRdpOutput::Event(event))
        .map_err(|error| session::custom_err!("send RDP client event", error))
}

pub(super) fn client_rdp_event_can_be_dropped_under_backpressure(
    event: &RemoteDesktopHelperEvent,
) -> bool {
    matches!(event, RemoteDesktopHelperEvent::Cursor { .. })
}

pub(super) async fn connect_rdp_transport(
    config: &ClientRdpConfig,
) -> Result<TcpStream, oxideterm_network_proxy::tcp::TcpProxyError> {
    use oxideterm_network_proxy::tcp::{
        UpstreamProxyAuth, UpstreamProxyConfig, UpstreamProxyProtocol, dial_initial_tcp,
    };
    let proxy = config
        .socks_proxy
        .as_ref()
        .map(|proxy| UpstreamProxyConfig {
            protocol: UpstreamProxyProtocol::Socks5,
            host: proxy.host.clone(),
            port: proxy.port,
            remote_dns: proxy.remote_dns,
            no_proxy: proxy.no_proxy.clone(),
            auth: match &proxy.auth {
                None => UpstreamProxyAuth::None,
                Some(auth) => UpstreamProxyAuth::Password {
                    username: auth.username.clone(),
                    password: zeroize::Zeroizing::new(auth.password.expose_secret().to_string()),
                },
            },
        });
    // The caller selects between this complete dial attempt and Disconnect; DNS and SOCKS
    // negotiation share the timeout, and cancelling drops the unestablished transport.
    dial_initial_tcp(
        config.transport_destination.host(),
        config.transport_destination.port(),
        30,
        proxy.as_ref(),
    )
    .await
}
