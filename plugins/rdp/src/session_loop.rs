// Copyright (C) 2026 AnalyseDeCircuit
// SPDX-License-Identifier: GPL-3.0-only

use super::*;

pub(super) fn response_frame_output(frame: Vec<u8>) -> SessionResult<Vec<ActiveStageOutput>> {
    if frame.is_empty() {
        Ok(Vec::new())
    } else {
        Ok(vec![ActiveStageOutput::ResponseFrame(frame)])
    }
}

pub(super) fn run_client_rdp_loop(
    writer: &SharedEventWriter,
    request_rx: &RdpRequestReceiver,
    input_tx: &tokio_mpsc::UnboundedSender<RdpInputEvent>,
    output_rx: ClientRdpOutputReceiver,
    config: &mut RdpWorkerConfig,
    read_only: bool,
) -> Result<ClientRdpSessionExit, String> {
    let mut input_database = RdpInputDatabase::new();
    let mut keyboard_mapper = RdpKeyboardInputMapper::default();
    let waker = request_rx.waker();
    let mut motion = PendingMotion::default();
    let mut coalesced_requests = Vec::new();
    loop {
        // Clear the wake flag before draining channels so any request, output,
        // or disconnect published during this turn is guaranteed to wake wait().
        waker.clear();
        let mut handled_requests = false;
        let mut reconnect_requested = false;
        let mut request_coalescer = ClientRdpRequestCoalescer::default();
        // Bound request draining so display output still advances during input bursts.
        for _ in 0..RDP_CLIENT_REQUEST_DRAIN_LIMIT {
            match request_rx.try_recv() {
                Ok(RemoteDesktopHelperRequest::Close) => return Ok(ClientRdpSessionExit::Closed),
                Ok(RemoteDesktopHelperRequest::Reconnect) => reconnect_requested = true,
                Ok(request) => {
                    handled_requests = true;
                    request_coalescer.push(request, &mut coalesced_requests);
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => return Ok(ClientRdpSessionExit::Closed),
            }
        }
        request_coalescer.flush(&mut coalesced_requests);
        if reconnect_requested {
            for request in &coalesced_requests {
                remember_rdp_reconnect_state(request, config);
            }
            return Ok(ClientRdpSessionExit::ReconnectRequested);
        }
        for request in coalesced_requests.drain(..) {
            if let RemoteDesktopHelperRequest::MouseMove { x, y } = request
                && !read_only
            {
                let events = input_database.apply([RdpInputOperation::MouseMove(MousePosition {
                    x: clamp_u32_to_u16(x),
                    y: clamp_u32_to_u16(y),
                })]);
                if !events.is_empty()
                    && motion
                        .lock()
                        .map_err(|_| "RDP motion unavailable")?
                        .replace(events)
                        .is_none()
                {
                    input_tx
                        .send(RdpInputEvent::Motion(motion.clone()))
                        .map_err(|_| "RDP input channel is closed")?;
                }
                continue;
            }
            // Freeze an outstanding position before enqueuing a button or key edge.
            if Arc::strong_count(&motion) > 1 {
                motion = PendingMotion::default();
            }
            remember_rdp_reconnect_state(&request, config);
            forward_client_rdp_request(
                input_tx,
                &mut input_database,
                &mut keyboard_mapper,
                request,
                read_only,
            )?;
        }

        // User input should not sit behind a burst of frame events. Drain the
        // helper output after forwarding queued requests so high-update
        // desktops cannot add avoidable keyboard and pointer latency.
        let output_drain = drain_client_rdp_outputs(writer, &output_rx)?;
        if let Some(exit) = output_drain.exit {
            return Ok(exit);
        }

        if output_drain.drained < RDP_CLIENT_OUTPUT_DRAIN_LIMIT && !handled_requests {
            waker.wait();
        }
    }
}

pub(super) fn drain_client_rdp_outputs(
    writer: &SharedEventWriter,
    output_rx: &ClientRdpOutputReceiver,
) -> Result<ClientRdpOutputDrain, String> {
    let mut drain = ClientRdpOutputDrain::default();
    while drain.drained < RDP_CLIENT_OUTPUT_DRAIN_LIMIT {
        match output_rx.control_rx.try_recv() {
            Ok(output) => {
                drain.drained += 1;
                handle_client_rdp_output(writer, output, &mut drain)?;
                if drain.exit.is_some() {
                    return Ok(drain);
                }
            }
            Err(mpsc::TryRecvError::Empty) => match output_rx.graphics_rx.try_recv() {
                Ok(output) => {
                    drain.drained += 1;
                    handle_client_rdp_output(writer, output, &mut drain)?;
                    if drain.exit.is_some() {
                        return Ok(drain);
                    }
                }
                Err(mpsc::TryRecvError::Empty) => return Ok(drain),
                Err(mpsc::TryRecvError::Disconnected) => return Ok(drain),
            },
            Err(mpsc::TryRecvError::Disconnected) => match output_rx.graphics_rx.try_recv() {
                Ok(output) => {
                    drain.drained += 1;
                    handle_client_rdp_output(writer, output, &mut drain)?;
                    if drain.exit.is_some() {
                        return Ok(drain);
                    }
                }
                Err(mpsc::TryRecvError::Empty | mpsc::TryRecvError::Disconnected) => {
                    drain.exit = Some(ClientRdpSessionExit::RemoteEnded(None));
                    return Ok(drain);
                }
            },
        }
    }
    Ok(drain)
}

pub(super) fn handle_client_rdp_output(
    writer: &SharedEventWriter,
    output: ClientRdpOutput,
    drain: &mut ClientRdpOutputDrain,
) -> Result<(), String> {
    match output {
        ClientRdpOutput::Event(event) => send_event(writer, event)?,
        ClientRdpOutput::Staged(frame) => writer.send_staged(frame)?,
        ClientRdpOutput::ConnectionFailure(error) => {
            // Keep the typed connector error available until the helper event
            // is built; string messages are only the display surface, not the
            // classification source.
            drain.exit = Some(ClientRdpSessionExit::ConnectionFailed {
                message: format_connector_error("RDP connection failed", &error),
                category: connector_error_category(&error),
            });
        }
        ClientRdpOutput::ProtocolFailure(message) => {
            drain.exit = Some(ClientRdpSessionExit::ConnectionFailed {
                message,
                category: RemoteDesktopErrorCategory::Protocol,
            });
        }
        ClientRdpOutput::SessionFailure { message, category } => {
            drain.exit = Some(ClientRdpSessionExit::ConnectionFailed { message, category });
        }
        ClientRdpOutput::Terminated(message) => {
            drain.exit = Some(ClientRdpSessionExit::RemoteEnded(Some(message)));
        }
        ClientRdpOutput::OutputEnded => {
            drain.exit = Some(ClientRdpSessionExit::RemoteEnded(None));
        }
    }
    Ok(())
}

pub(super) fn remember_rdp_reconnect_state(
    request: &RemoteDesktopHelperRequest,
    config: &mut RdpWorkerConfig,
) {
    if let RemoteDesktopHelperRequest::Resize { size, scale_factor } = request {
        // Reconnects rebuild the IronRDP connector from RdpWorkerConfig, so the
        // last requested display size must live there instead of only in the
        // active client thread.
        config.size = normalized_rdp_desktop_size(*size);
        config.scale_factor = rdp_connector_scale_factor(*scale_factor);
    } else if let RemoteDesktopHelperRequest::UpdateDisplayLayout { layout } = request {
        if layout.monitors.is_empty() || build_display_control_layout(layout).is_err() {
            // An invalid hotplug notification must not poison a later reconnect.
            return;
        }
        // Multi-monitor topology is part of initial activation, so a controlled
        // reconnect must rebuild the connector with the latest local layout.
        config.monitor_layout = layout.clone();
        if let [monitor] = layout.monitors.as_slice() {
            // Returning to one screen carries the current viewport, also for a later reconnect.
            config.size = normalized_rdp_desktop_size(RemoteDesktopSize {
                width: monitor.width,
                height: monitor.height,
            });
            config.scale_factor = rdp_connector_scale_factor(Some(monitor.desktop_scale_factor));
        }
    }
}

pub(super) fn normalized_rdp_desktop_size(size: RemoteDesktopSize) -> RemoteDesktopSize {
    let size = RemoteDesktopSize::clamped(size.width, size.height);
    let (width, height) = MonitorLayoutEntry::adjust_display_size(size.width, size.height);
    // Display Control requires an even width. Keep the single-screen canvas
    // even vertically too for servers that encode chroma in 2x2 blocks.
    RemoteDesktopSize {
        width,
        height: height & !1,
    }
}

pub(super) fn rdp_connector_scale_factor(scale_factor: Option<u32>) -> u32 {
    rdp_valid_scale_factor(scale_factor).unwrap_or(RDP_CONNECT_DEFAULT_SCALE_FACTOR_PERCENT)
}

pub(super) fn rdp_displaycontrol_scale_factor(scale_factor: Option<u32>) -> u32 {
    rdp_valid_scale_factor(scale_factor).unwrap_or(RDP_DISPLAYCONTROL_DEFAULT_SCALE_FACTOR_PERCENT)
}

pub(super) fn rdp_valid_scale_factor(scale_factor: Option<u32>) -> Option<u32> {
    match scale_factor {
        Some(scale_factor)
            if (RDP_MIN_SCALE_FACTOR_PERCENT..=RDP_MAX_SCALE_FACTOR_PERCENT)
                .contains(&scale_factor) =>
        {
            Some(scale_factor)
        }
        _ => None,
    }
}

pub(super) fn sanitize_rdp_disconnect_reason(reason: Option<&str>) -> Option<String> {
    let reason = reason?.trim();
    if reason.is_empty() || reason.contains("/Users/") || reason.contains(".cargo/git/checkouts") {
        return Some("RDP session ended.".to_string());
    }
    Some(format!("RDP session ended: {reason}."))
}

pub(super) fn rdp_frame_read_error_context(error: &impl fmt::Display) -> &'static str {
    let message = error.to_string().to_ascii_lowercase();
    if message.contains("eof")
        || message.contains("connection reset")
        || message.contains("broken pipe")
    {
        // The server accepted the session and then closed the transport. Keep
        // this distinct from authentication and connector failures.
        "server closed established RDP session while reading frames"
    } else {
        "read RDP frame"
    }
}
