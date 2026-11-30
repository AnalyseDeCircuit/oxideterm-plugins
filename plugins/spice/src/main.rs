// Copyright (C) 2026 AnalyseDeCircuit
// SPDX-License-Identifier: GPL-3.0-only

mod bridge;
mod scancodes;

use std::io::{self, BufReader, BufWriter, Write};
use std::sync::{Arc, Mutex};

use oxide_spice_helper_protocol::{HelperEvent, HelperHello, HelperRequest};
use oxideterm_remote_desktop::{
    RemoteDesktopErrorCategory, RemoteDesktopHelperEvent, RemoteDesktopHelperRequest,
    RemoteDesktopProtocol, RemoteDesktopSecret, RemoteDesktopServerCertificate,
    RemoteDesktopServerIdentityKind, read_request_line, write_event_line,
};
use tokio::sync::mpsc;

use crate::bridge::{SpiceConnectConfig, SpiceSessionBridge, build_connect_options};

type EventWriter = Arc<Mutex<BufWriter<io::Stdout>>>;

fn send_event(writer: &EventWriter, event: &RemoteDesktopHelperEvent) -> Result<(), String> {
    let mut guard = writer
        .lock()
        .map_err(|_| "SPICE event writer lock poisoned.".to_string())?;
    write_event_line(&mut *guard, event).map_err(|e| format!("SPICE event write failed: {e}"))?;
    guard
        .flush()
        .map_err(|e| format!("SPICE event flush failed: {e}"))
}

fn main() {
    if let Err(error) = run() {
        let _ = writeln!(io::stderr(), "oxideterm-spice-helper: {error}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    if std::env::args().any(|arg| arg == "--fake") {
        let stdin = io::stdin();
        let stdout = io::stdout();
        let mut backend = oxideterm_remote_desktop::RemoteDesktopFakeBackend::default();
        return oxideterm_remote_desktop::run_fake_backend_stdio(
            &mut backend,
            &mut BufReader::new(stdin.lock()),
            &mut BufWriter::new(stdout.lock()),
        )
        .map(|_| ())
        .map_err(|e| e.to_string());
    }
    let mut reader = BufReader::new(io::stdin());
    let writer: EventWriter = Arc::new(Mutex::new(BufWriter::with_capacity(
        64 * 1024,
        io::stdout(),
    )));

    let Some(first) = read_request_line(&mut reader).map_err(|e| e.to_string())? else {
        return Ok(());
    };

    let (config, mut initial_password, needs_auth_challenge) = match first {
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
            ..
        } => {
            if protocol != RemoteDesktopProtocol::Spice {
                send_event(
                    &writer,
                    &RemoteDesktopHelperEvent::ConnectionFailure {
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
                    &RemoteDesktopHelperEvent::ConnectionFailure {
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
            )
        }
        _ => {
            send_event(
                &writer,
                &RemoteDesktopHelperEvent::ConnectionFailure {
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
        let uses_tls = config.session_options.spice.tls_port.is_some()
            || !config.session_options.spice.ca_cert_pem.trim().is_empty();
        send_event(
            &writer,
            &RemoteDesktopHelperEvent::ServerCertificate {
                certificate: RemoteDesktopServerCertificate {
                    challenge_id: "spice-auth".into(),
                    protocol: RemoteDesktopProtocol::Spice,
                    endpoint: config.endpoint.clone(),
                    identity_kind: if uses_tls {
                        RemoteDesktopServerIdentityKind::AnonymousTls
                    } else {
                        RemoteDesktopServerIdentityKind::InsecureLegacy
                    },
                    security_method: if uses_tls {
                        "spice-tls".into()
                    } else {
                        "spice-plain".into()
                    },
                    sha256_fingerprint: String::new(),
                    subject: (!config.session_options.spice.host_subject.trim().is_empty())
                        .then(|| config.session_options.spice.host_subject.trim().to_string()),
                    issuer: None,
                    valid_from: None,
                    valid_to: None,
                },
            },
        )?;

        while let Some(req) = read_request_line(&mut reader).map_err(|e| e.to_string())? {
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

    let (host_req_tx, mut host_req_rx) = mpsc::channel::<RemoteDesktopHelperRequest>(128);
    let stdin_thread = std::thread::Builder::new()
        .name("oxideterm-spice-stdin".into())
        .spawn(move || {
            while let Ok(Some(req)) = read_request_line(&mut reader) {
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
        &mut host_req_rx,
        writer.clone(),
    ));
    if let Err(message) = result {
        let _ = send_event(
            &writer,
            &RemoteDesktopHelperEvent::ConnectionFailure {
                message,
                category: Some(RemoteDesktopErrorCategory::Protocol),
            },
        );
    }
    let _ = stdin_thread.join();
    Ok(())
}

async fn run_bridge_session(
    config: SpiceConnectConfig,
    password: Option<RemoteDesktopSecret>,
    host_req_rx: &mut mpsc::Receiver<RemoteDesktopHelperRequest>,
    writer: EventWriter,
) -> Result<(), String> {
    let connect_options = build_connect_options(&config, password.as_ref())?;
    let mut bridge = SpiceSessionBridge::new(config);

    let (spice_req_tx, spice_req_rx) = mpsc::channel::<HelperRequest>(128);
    let (spice_evt_tx, mut spice_evt_rx) = mpsc::channel::<HelperEvent>(128);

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
            maybe_req = host_req_rx.recv() => {
                let Some(req) = maybe_req else {
                    let _ = spice_req_tx.send(HelperRequest::Close).await;
                    break;
                };
                let is_close = matches!(req, RemoteDesktopHelperRequest::Close);
                let (spice_reqs, host_evts) = bridge.handle_host_request(req);
                for evt in host_evts {
                    send_event(&writer, &evt)?;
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
                    send_event(&writer, &hevt)?;
                }
                for sreq in spice_reqs {
                    if spice_req_tx.send(sreq).await.is_err() {
                        break;
                    }
                }
            }
        }
    }

    drop(spice_req_tx);
    let _ = helper_task.await;
    Ok(())
}
