// Copyright (C) 2026 AnalyseDeCircuit
// SPDX-License-Identifier: GPL-3.0-only

use super::*;

pub(super) fn start_rdp_worker(
    config: RdpWorkerConfig,
    audio_routing: Option<oxideterm_pcm_audio::HostAudioRoutingBridge>,
    writer: SharedEventWriter,
    request_rx: RdpRequestReceiver,
) -> thread::JoinHandle<()> {
    thread::Builder::new()
        .name("oxideterm-rdp-session".to_string())
        .spawn(move || {
            if let Err(error) = run_rdp_worker(config, audio_routing, writer.clone(), request_rx) {
                let _ = send_event(
                    &writer,
                    RemoteDesktopHelperEvent::ConnectionFailure {
                        category: Some(remote_desktop_error_category_from_message(&error)),
                        message: error,
                    },
                );
            }
        })
        .expect("failed to start RDP helper worker")
}

pub(super) fn run_rdp_worker(
    mut config: RdpWorkerConfig,
    audio_routing: Option<oxideterm_pcm_audio::HostAudioRoutingBridge>,
    writer: SharedEventWriter,
    request_rx: RdpRequestReceiver,
) -> Result<(), String> {
    let mut reconnecting = false;
    loop {
        send_event(
            &writer,
            RemoteDesktopHelperEvent::Status {
                status: if reconnecting {
                    RemoteDesktopSessionStatus::Reconnecting
                } else {
                    RemoteDesktopSessionStatus::Connecting
                },
                message: Some(if reconnecting {
                    "Reopening RDP session.".to_string()
                } else {
                    "Opening RDP session.".to_string()
                }),
            },
        )?;

        let client = start_client_rdp_session(
            &config,
            audio_routing.clone(),
            request_rx.waker(),
            writer.stager().clone(),
        )?;
        let read_only = config.read_only;
        let exit = run_client_rdp_loop(
            &writer,
            &request_rx,
            &client.input_tx,
            client.output_rx,
            &mut config,
            read_only,
        );
        // The channel callbacks also own input senders. Dropping ours on an
        // IPC error would leave the network thread alive without a consumer.
        let _ = client.input_tx.send(RdpInputEvent::Close);
        let graphics_epoch = client
            .join_handle
            .join()
            .map_err(|_| "RDP client thread failed.".to_string())?;
        config.graphics_epoch = config.graphics_epoch.max(graphics_epoch);

        match exit? {
            ClientRdpSessionExit::Closed => {
                eprintln!("[oxideterm:rdp] disconnect source=host_close");
                return send_event(
                    &writer,
                    RemoteDesktopHelperEvent::Disconnected {
                        reason: Some("RDP session closed.".to_string()),
                    },
                );
            }
            ClientRdpSessionExit::ReconnectRequested => {
                eprintln!("[oxideterm:rdp] reconnect source=host_request");
                config.graphics_epoch = config.graphics_epoch.saturating_add(1).max(1);
                // Retire the old client first: dynamic resizes may have advanced its epoch.
                // Publish the barrier before the replacement connection can produce pixels.
                send_event(
                    &writer,
                    RemoteDesktopHelperEvent::FrameStreamReset {
                        graphics_epoch: config.graphics_epoch,
                    },
                )?;
                reconnecting = true;
            }
            ClientRdpSessionExit::RemoteEnded(reason) => {
                eprintln!("[oxideterm:rdp] disconnect source=remote_end");
                return send_event(
                    &writer,
                    RemoteDesktopHelperEvent::Disconnected {
                        reason: sanitize_rdp_disconnect_reason(reason.as_deref()),
                    },
                );
            }
            ClientRdpSessionExit::ConnectionFailed { message, category } => {
                eprintln!(
                    "[oxideterm:rdp] disconnect source=session_failure category={category:?}"
                );
                return send_event(
                    &writer,
                    RemoteDesktopHelperEvent::ConnectionFailure {
                        message,
                        category: Some(category),
                    },
                );
            }
        }
    }
}

pub(super) fn start_client_rdp_session(
    config: &RdpWorkerConfig,
    audio_routing: Option<oxideterm_pcm_audio::HostAudioRoutingBridge>,
    waker: Arc<RdpLoopWaker>,
    stager: oxideterm_remote_desktop::graphics::FrameStager,
) -> Result<ClientRdpSession, String> {
    let mut client_config = build_client_rdp_config(config)?;
    client_config.audio_routing = audio_routing;
    let (input_tx, input_rx) = tokio_mpsc::unbounded_channel();
    let client_input_tx = input_tx.clone();
    let (mut client_output_tx, client_output_rx) =
        client_rdp_output_channel_with_waker(RDP_CLIENT_OUTPUT_QUEUE_CAPACITY, waker);
    client_output_tx.stager = stager;

    let join_handle = thread::Builder::new()
        .name("oxideterm-rdp-client".to_string())
        .spawn(move || {
            run_client_rdp_thread(client_config, input_rx, client_input_tx, client_output_tx)
        })
        .map_err(|error| format!("RDP client thread startup failed: {error}"))?;

    Ok(ClientRdpSession {
        input_tx,
        output_rx: client_output_rx,
        join_handle,
    })
}

pub(super) fn run_client_rdp_thread(
    config: ClientRdpConfig,
    mut input_rx: tokio_mpsc::UnboundedReceiver<RdpInputEvent>,
    input_tx: tokio_mpsc::UnboundedSender<RdpInputEvent>,
    client_output_tx: ClientRdpOutputSender,
) -> u64 {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build();
    let Ok(runtime) = runtime else {
        let _ = client_output_tx.send_control(ClientRdpOutput::Event(
            RemoteDesktopHelperEvent::ConnectionFailure {
                message: "RDP async runtime startup failed.".to_string(),
                category: Some(RemoteDesktopErrorCategory::Dependency),
            },
        ));
        return config.graphics_epoch;
    };

    runtime.block_on(async move {
        let mut graphics_epoch = config.graphics_epoch;
        'connection: {
            let (connection_result, framed, display) = match connect_native_rdp(
                &config,
                &mut input_rx,
                input_tx.clone(),
                client_output_tx.clone(),
            )
            .await
            {
                Ok(result) => result,
                Err(error) => {
                    let _ =
                        client_output_tx.send_control(ClientRdpOutput::ConnectionFailure(error));
                    break 'connection;
                }
            };
            match run_native_rdp_active_session(
                framed,
                connection_result,
                &mut graphics_epoch,
                &mut input_rx,
                &client_output_tx,
                &display,
            )
            .await
            {
                Ok(ClientRdpControlFlow::TerminatedGracefully(reason)) => {
                    let _ = client_output_tx.send_control(ClientRdpOutput::Terminated(
                        format_graceful_disconnect(reason),
                    ));
                    break 'connection;
                }
                Err(error) => {
                    let (message, category) = diagnostics::session_failure(&error);
                    // Active-session failures stay typed so the UI can retry
                    // network loss without retrying protocol or auth failures.
                    let _ = client_output_tx
                        .send_control(ClientRdpOutput::SessionFailure { message, category });
                    break 'connection;
                }
            }
        }
        let _ = client_output_tx.send_control(ClientRdpOutput::OutputEnded);
        graphics_epoch
    })
}
