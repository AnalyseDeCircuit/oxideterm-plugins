// Copyright (C) 2026 AnalyseDeCircuit
// SPDX-License-Identifier: GPL-3.0-only

use std::fs::File;
use std::io::{Seek, Write};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use ironrdp::{
    connector,
    pdu::PduResult,
    rdpdr::{
        Rdpdr, RdpdrBackend,
        pdu::{
            RdpdrPdu,
            efs::*,
            esc::{ScardCall, ScardIoCtlCode},
        },
    },
    session::{self, ActiveStage, ActiveStageOutput, SessionResult},
    svc::{SvcMessage, SvcProcessorMessages},
};

const LP: &str = "/usr/bin/lp";
mod folder;
#[cfg(windows)]
pub(super) mod winspool;
const MAX_JOB_BYTES: usize = 64 * 1024 * 1024;
const SPOOL_TIMEOUT: Duration = Duration::from_secs(30);
static PENDING_PRINT_JOBS: AtomicUsize = AtomicUsize::new(0);

pub(super) fn has_pending_work() -> bool {
    PENDING_PRINT_JOBS.load(Ordering::Acquire) > 0
}

pub(super) fn attach(
    connector: &mut connector::ClientConnector,
    audio: bool,
    print: bool,
    folder: Option<&std::path::Path>,
    folder_writable: bool,
) -> connector::ConnectorResult<()> {
    #[cfg(unix)]
    if print && !std::path::Path::new(LP).is_file() {
        return Err(connector::general_err!(
            "CUPS lp is required to share the default printer"
        ));
    }
    let folder = folder
        .map(|path| folder::SharedFolder::open(path, folder_writable))
        .transpose()
        .map_err(|e| connector::custom_err!("open shared RDP folder", e))?;
    let has_drive = folder.is_some();
    let mut backend = Devices::default();
    backend.folder = folder;
    #[cfg(windows)]
    if print {
        backend.queue = Some(
            winspool::default_printer()
                .map_err(|e| connector::custom_err!("open default Windows printer", e))?,
        );
    }
    #[cfg(windows)]
    let win_queue = backend.queue.clone();
    let mut channel = Rdpdr::new(Box::new(backend), super::RDP_CLIENT_NAME.into());
    if has_drive {
        channel = channel.with_drives(Some(vec![(2, "Shared".into())]));
    }
    #[cfg(unix)]
    if print {
        channel = channel.with_printer(1, "OxideTerm".into());
    }
    #[cfg(windows)]
    if let Some((queue, driver)) = win_queue {
        channel = channel.with_printer_driver(1, queue, driver);
    }
    connector.attach_static_channel(channel);
    if !audio {
        // Windows requires the sound channel alongside RDPDR even if no local audio was granted.
        connector.attach_static_channel(ironrdp::rdpsnd::client::Rdpsnd::new(Box::new(
            ironrdp::rdpsnd::client::NoopRdpsndBackend,
        )));
    }
    Ok(())
}

pub(super) fn poll(stage: &mut ActiveStage) -> SessionResult<Option<ActiveStageOutput>> {
    let Some(channel) = stage.get_svc_processor_mut::<Rdpdr>() else {
        return Ok(None);
    };
    let messages = channel
        .poll_deferred_messages()
        .map_err(|e| session::custom_err!("complete print job", e))?;
    if messages.is_empty() {
        return Ok(None);
    }
    let frame =
        stage.process_svc_processor_messages(SvcProcessorMessages::<Rdpdr>::new(messages))?;
    Ok(Some(ActiveStageOutput::ResponseFrame(frame)))
}

#[derive(Default)]
struct Devices {
    #[cfg(windows)]
    queue: Option<(String, String)>,
    folder: Option<folder::SharedFolder>,
    next_id: u32,
    job: Option<(u32, File, usize)>,
    pending: Option<(Child, DeviceIoRequest, Instant)>,
}
impl std::fmt::Debug for Devices {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RDP redirected devices")
    }
}
ironrdp_core::impl_as_any!(Devices);

impl Devices {
    fn cancel(&mut self) {
        self.job = None;
        if let Some((mut child, _, _)) = self.pending.take() {
            let _ = child.kill();
            let _ = child.wait();
            PENDING_PRINT_JOBS.fetch_sub(1, Ordering::Release);
        }
    }

    fn close(request: DeviceIoRequest, status: NtStatus) -> SvcMessage {
        RdpdrPdu::DeviceCloseResponse(DeviceCloseResponse {
            device_io_response: DeviceIoResponse::new(request, status),
        })
        .into()
    }
}
impl Drop for Devices {
    fn drop(&mut self) {
        self.cancel();
    }
}

impl RdpdrBackend for Devices {
    fn reset(&mut self) -> PduResult<()> {
        self.cancel();
        if let Some(folder) = self.folder.as_mut() {
            folder.reset();
        }
        Ok(())
    }
    fn handle_server_device_announce_response(
        &mut self,
        _: ServerDeviceAnnounceResponse,
    ) -> PduResult<()> {
        Ok(())
    }
    fn handle_scard_call(
        &mut self,
        _: DeviceControlRequest<ScardIoCtlCode>,
        _: ScardCall,
    ) -> PduResult<Vec<SvcMessage>> {
        Err(ironrdp::pdu::pdu_other_err!("smartcard not redirected"))
    }
    fn handle_drive_io_request(&mut self, req: ServerDriveIoRequest) -> PduResult<Vec<SvcMessage>> {
        self.folder
            .as_mut()
            .ok_or_else(|| ironrdp::pdu::pdu_other_err!("drive not redirected"))?
            .request(req)
    }
    fn handle_printer_io_request(&mut self, req: PrinterIoRequest) -> PduResult<Vec<SvcMessage>> {
        let packet: SvcMessage = match req {
            PrinterIoRequest::Create(req) => {
                let (id, status, information) = if self.job.is_some() || self.pending.is_some() {
                    (0, NtStatus::SHARING_VIOLATION, Information::empty())
                } else if let Ok(file) = tempfile::tempfile() {
                    self.next_id = self.next_id.wrapping_add(1).max(1);
                    self.job = Some((self.next_id, file, 0));
                    (self.next_id, NtStatus::SUCCESS, Information::FILE_OPENED)
                } else {
                    (0, NtStatus::UNSUCCESSFUL, Information::empty())
                };
                RdpdrPdu::DeviceCreateResponse(DeviceCreateResponse {
                    device_io_reply: DeviceIoResponse::new(req.device_io_request, status),
                    file_id: id,
                    information,
                })
                .into()
            }
            PrinterIoRequest::Write(req) => {
                let mut length = 0;
                let mut status = NtStatus::INVALID_HANDLE;
                if let Some((id, file, bytes)) = self.job.as_mut()
                    && *id == req.device_io_request.file_id
                {
                    if req.write_data.len() > MAX_JOB_BYTES - *bytes {
                        self.job = None;
                        status = NtStatus::DISK_FULL;
                    } else if file.write_all(&req.write_data).is_err() {
                        self.job = None;
                        status = NtStatus::UNSUCCESSFUL;
                    } else {
                        *bytes += req.write_data.len();
                        length = req.write_data.len() as u32;
                        status = NtStatus::SUCCESS;
                    }
                }
                RdpdrPdu::DeviceWriteResponse(DeviceWriteResponse {
                    device_io_reply: DeviceIoResponse::new(req.device_io_request, status),
                    length,
                })
                .into()
            }
            PrinterIoRequest::Close(req) => {
                let request = req.device_io_request;
                if self
                    .job
                    .as_ref()
                    .is_none_or(|(id, _, _)| *id != request.file_id)
                {
                    Self::close(request, NtStatus::INVALID_HANDLE)
                } else {
                    let (_, mut file, bytes) = self.job.take().unwrap();
                    if bytes == 0 {
                        Self::close(request, NtStatus::SUCCESS)
                    } else {
                        let spool = file.rewind().and_then(|()| {
                            #[cfg(unix)]
                            let mut command = Command::new(LP);
                            #[cfg(unix)]
                            command.args([
                                "-t",
                                "OxideTerm",
                                "-o",
                                "document-format=application/postscript",
                            ]);
                            #[cfg(windows)]
                            let mut command = Command::new(std::env::current_exe()?);
                            #[cfg(windows)]
                            {
                                let (queue, driver) =
                                    self.queue.as_ref().ok_or(std::io::ErrorKind::NotFound)?;
                                command.args(["--spool", queue, driver]);
                            }
                            command
                                .stdin(Stdio::from(file))
                                .stdout(Stdio::null())
                                .stderr(Stdio::null())
                                .spawn()
                        });
                        if let Ok(child) = spool {
                            self.pending = Some((child, request, Instant::now()));
                            PENDING_PRINT_JOBS.fetch_add(1, Ordering::Release);
                            return Ok(Vec::new());
                        }
                        Self::close(request, NtStatus::UNSUCCESSFUL)
                    }
                }
            }
        };
        Ok(vec![packet])
    }

    fn poll_deferred_messages(&mut self) -> PduResult<Vec<SvcMessage>> {
        let Some((child, _, started)) = self.pending.as_mut() else {
            return Ok(Vec::new());
        };
        let status = match child.try_wait() {
            Ok(Some(exit)) if exit.success() => NtStatus::SUCCESS,
            Ok(Some(_)) => NtStatus::UNSUCCESSFUL,
            Ok(None) if started.elapsed() < SPOOL_TIMEOUT => return Ok(Vec::new()),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                NtStatus::UNSUCCESSFUL
            }
        };
        let (_, request, _) = self.pending.take().unwrap();
        PENDING_PRINT_JOBS.fetch_sub(1, Ordering::Release);
        Ok(vec![Self::close(request, status)])
    }
}
