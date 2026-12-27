// Copyright (C) 2026 AnalyseDeCircuit
// SPDX-License-Identifier: GPL-3.0-only

mod bridge;
#[path = "../../../shared/desktop_draw.rs"]
mod desktop_draw;
mod scancodes;

use std::io::{self, BufReader, Write};

use oxide_spice_helper_protocol::{HelperEvent, HelperHello, HelperRequest};
use oxideterm_remote_desktop::{
    RemoteDesktopErrorCategory, RemoteDesktopHelperEvent, RemoteDesktopHelperRequest,
    RemoteDesktopProtocol, RemoteDesktopSecret, read_request_line,
};
use tokio::sync::mpsc;

use crate::bridge::{SpiceConnectConfig, SpiceSessionBridge, build_connect_options};

#[path = "../../../shared/desktop_writer.rs"]
mod event_writer;
mod video;
use event_writer::{SharedEventWriter as EventWriter, send_event};

fn main() {
    if let Err(error) = run() {
        let _ = writeln!(io::stderr(), "oxideterm-spice-helper: {error}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    if std::env::args().any(|arg| arg == "--fake") {
        let stdin = io::stdin();
        return event_writer::preview(
            oxideterm_remote_desktop::RemoteDesktopFakeBackend::default(),
            &mut BufReader::new(stdin.lock()),
        );
    }
    let mut reader = BufReader::new(io::stdin());

    let Some(mut first) = read_request_line(&mut reader).map_err(|e| e.to_string())? else {
        return Ok(());
    };

    let writer = EventWriter::stdio(&mut first);
    let _video = event_writer::video().map(video::install).transpose()?;
    let (config, mut initial_password, needs_auth_challenge, host_audio_routing) = match first {
        RemoteDesktopHelperRequest::StartConnect {
            protocol,
            endpoint,
            transport_endpoint,
            shared_folder,
            shared_folder_writable,
            password_available,
            size,
            read_only,
            session_options,
            monitor_layout,
            host_audio_routing,
            ..
        } => {
            if protocol != RemoteDesktopProtocol::Spice {
                send_event(
                    &writer,
                    RemoteDesktopHelperEvent::ConnectionFailure {
                        message: "SPICE helper received a non-SPICE connect request.".into(),
                        category: Some(RemoteDesktopErrorCategory::Configuration),
                    },
                )?;
                return Ok(());
            }
            (
                SpiceConnectConfig {
                    endpoint,
                    transport_endpoint,
                    shared_folder,
                    shared_folder_writable,
                    read_only,
                    session_options,
                    initial_size: size,
                    monitor_layout,
                },
                None,
                password_available,
                host_audio_routing,
            )
        }
        RemoteDesktopHelperRequest::Connect {
            protocol,
            endpoint,
            password,
            size,
            read_only,
            ..
        } => {
            if protocol != RemoteDesktopProtocol::Spice {
                send_event(
                    &writer,
                    RemoteDesktopHelperEvent::ConnectionFailure {
                        message: "SPICE helper received a non-SPICE connect request.".into(),
                        category: Some(RemoteDesktopErrorCategory::Configuration),
                    },
                )?;
                return Ok(());
            }
            (
                SpiceConnectConfig {
                    endpoint,
                    transport_endpoint: None,
                    shared_folder: None,
                    shared_folder_writable: false,
                    read_only,
                    session_options: Default::default(),
                    initial_size: size,
                    monitor_layout: Default::default(),
                },
                password,
                false,
                false,
            )
        }
        _ => {
            send_event(
                &writer,
                RemoteDesktopHelperEvent::ConnectionFailure {
                    message: "SPICE helper expected an initial connect request.".into(),
                    category: Some(RemoteDesktopErrorCategory::Configuration),
                },
            )?;
            return Ok(());
        }
    };

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("SPICE Tokio runtime init failed: {e}"))?;

    if needs_auth_challenge {
        send_event(
            &writer,
            RemoteDesktopHelperEvent::CredentialsRequired {
                challenge_id: "spice-auth".into(),
            },
        )?;

        while let Some(req) = read_request_line(&mut reader).map_err(|e| e.to_string())? {
            if event_writer::video_request(&req) {
                continue;
            }
            match req {
                RemoteDesktopHelperRequest::Authenticate { password, .. } => {
                    initial_password = password;
                    break;
                }
                RemoteDesktopHelperRequest::Close => return Ok(()),
                _ => {}
            }
        }
    }

    let audio_routing = host_audio_routing.then(|| {
        let routing_writer = writer.clone();
        oxideterm_pcm_audio::HostAudioRoutingBridge::new(move |active, generation| {
            let _ = send_event(
                &routing_writer,
                RemoteDesktopHelperEvent::AudioPlaybackState { active, generation },
            );
        })
    });

    let (host_req_tx, mut host_req_rx) = mpsc::channel::<RemoteDesktopHelperRequest>(128);
    let stdin_audio_routing = audio_routing.clone();
    let stdin_thread = std::thread::Builder::new()
        .name("oxideterm-spice-stdin".into())
        .spawn(move || {
            while let Ok(Some(req)) = read_request_line(&mut reader) {
                if event_writer::video_request(&req) {
                    continue;
                }
                if let RemoteDesktopHelperRequest::AudioRoutingReady { generation } = req {
                    if let Some(bridge) = stdin_audio_routing.as_ref() {
                        bridge.notify_ready(generation);
                    }
                    continue;
                }
                let is_close = matches!(req, RemoteDesktopHelperRequest::Close);
                if host_req_tx.blocking_send(req).is_err() || is_close {
                    break;
                }
            }
        })
        .map_err(|e| format!("Failed to spawn SPICE stdin reader: {e}"))?;

    let result = runtime.block_on(run_bridge_session(
        config,
        initial_password,
        audio_routing,
        &mut host_req_rx,
        writer.clone(),
    ));
    if let Err(message) = result {
        let _ = send_event(
            &writer,
            RemoteDesktopHelperEvent::ConnectionFailure {
                message,
                category: Some(RemoteDesktopErrorCategory::Protocol),
            },
        );
    }
    drop(host_req_rx);
    // stdin may still be waiting for the host after a remote disconnect.
    if stdin_thread.is_finished() {
        let _ = stdin_thread.join();
    }
    Ok(())
}

async fn run_bridge_session(
    config: SpiceConnectConfig,
    password: Option<RemoteDesktopSecret>,
    audio_routing: Option<oxideterm_pcm_audio::HostAudioRoutingBridge>,
    host_req_rx: &mut mpsc::Receiver<RemoteDesktopHelperRequest>,
    writer: EventWriter,
) -> Result<(), String> {
    let connect_options = build_connect_options(&config, password.as_ref())?;
    let (spice_req_tx, spice_req_rx) = mpsc::channel::<HelperRequest>(128);
    let (spice_evt_tx, mut spice_evt_rx) = mpsc::channel::<HelperEvent>(2);

    let (record_tx, mut record_rx) = mpsc::channel(8);
    let mut bridge = SpiceSessionBridge::new(config)
        .with_frame_stager(writer.stager().clone())
        .with_host_audio_routing(audio_routing)
        .with_record_tx(record_tx);

    let helper_task = tokio::spawn(async move {
        oxide_spice_helper::run_in_process(spice_req_rx, spice_evt_tx).await
    });

    spice_req_tx
        .send(HelperRequest::Hello {
            hello: HelperHello::current(Vec::new()),
        })
        .await
        .map_err(|_| "SPICE helper channel closed before Hello.".to_string())?;
    spice_req_tx
        .send(HelperRequest::Connect {
            options: connect_options,
        })
        .await
        .map_err(|_| "SPICE helper channel closed before Connect.".to_string())?;

    loop {
        tokio::select! {
            Some(packet) = record_rx.recv() => {
                if spice_req_tx.capacity() > 1 && let Some(packet) = bridge.record_packet(packet) {
                    if spice_req_tx.send(packet).await.is_err() { break; }
                }
            }
            maybe_req = host_req_rx.recv() => {
                let Some(req) = maybe_req else {
                    let _ = spice_req_tx.send(HelperRequest::Close).await;
                    break;
                };
                let is_close = matches!(req, RemoteDesktopHelperRequest::Close);
                let (spice_reqs, host_evts) = bridge.handle_host_request(req);
                for evt in host_evts {
                    send_event(&writer, evt)?;
                }
                // Connected and reset events must precede the replacement base.
                if let Some(frame) = bridge.take_staged() {
                    writer.send_staged(frame)?;
                }
                for sreq in spice_reqs {
                    if spice_req_tx.send(sreq).await.is_err() {
                        break;
                    }
                }
                if is_close {
                    break;
                }
            }
            maybe_evt = spice_evt_rx.recv() => {
                let Some(evt) = maybe_evt else {
                    break;
                };
                let (host_evts, spice_reqs) = bridge.handle_spice_event(evt);
                for hevt in host_evts {
                    send_event(&writer, hevt)?;
                }
                // Connected and reset events must precede the replacement base.
                if let Some(frame) = bridge.take_staged() {
                    writer.send_staged(frame)?;
                }
                for sreq in spice_reqs {
                    if spice_req_tx.send(sreq).await.is_err() {
                        break;
                    }
                }
            }
        }
    }

    drop(bridge);
    drop(record_rx);
    drop(spice_req_tx);
    // Keep consuming the tail while the helper closes its bounded event queue.
    while spice_evt_rx.recv().await.is_some() {}
    helper_task
        .await
        .map_err(|err| format!("SPICE worker failed: {err}"))?
        .map_err(|err| format!("SPICE session failed: {err}"))
}
