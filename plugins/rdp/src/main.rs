// Copyright (C) 2026 AnalyseDeCircuit
// SPDX-License-Identifier: GPL-3.0-only

use std::{
    collections::VecDeque,
    fmt, future,
    io::{self, BufRead, BufReader},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use ironrdp::{
    cliprdr::{
        CliprdrClient,
        backend::{ClipboardMessage, CliprdrBackend},
        pdu::{
            ClipboardFileAttributes, ClipboardFormat, ClipboardFormatId, ClipboardFormatName,
            ClipboardGeneralCapabilityFlags, FileContentsFlags, FileContentsRequest,
            FileContentsResponse, FileDescriptor, FormatDataRequest, FormatDataResponse,
            LockDataId,
        },
    },
    connector::ConnectionResult,
    connector::connection_activation::ConnectionActivationState,
    connector::{self, ConnectorErrorKind, Credentials},
    displaycontrol::{
        client::DisplayControlClient,
        pdu::{
            DeviceScaleFactor, DisplayControlMonitorLayout, DisplayControlPdu, MonitorOrientation,
        },
    },
    dvc::{DrdynvcClient, encode_dvc_messages},
    graphics::image_processing::PixelFormat,
    input::{
        Database as RdpInputDatabase, MousePosition, Operation as RdpInputOperation,
        synchronize_event as rdp_synchronize_event,
    },
    pdu::{
        gcc::{ConnectionType, KeyboardType},
        geometry::InclusiveRectangle,
        input::fast_path::FastPathInputEvent,
        rdp::{
            capability_sets::{
                BitmapCodecs, CODEC_ID_NONE, CODEC_ID_QOI, CODEC_ID_QOIZ, CODEC_ID_REMOTEFX,
                CodecId, MajorPlatformType, client_codecs_capabilities,
            },
            client_info::{CompressionType, PerformanceFlags, TimezoneInfo},
        },
    },
    session::{
        self, ActiveStage, ActiveStageBuilder, ActiveStageOutput, GracefulDisconnectReason,
        SessionErrorExt as _, SessionResult, image::DecodedImage,
    },
    svc::{ChannelFlags, SvcProcessorMessages},
};
use ironrdp_cliprdr_format::bitmap::{dib_to_png, dibv5_to_png, png_to_cf_dib, png_to_cf_dibv5};
use ironrdp_core::{IntoOwned as _, WriteBuf, impl_as_any};
use ironrdp_displaycontrol::pdu::MonitorLayoutEntry;
use ironrdp_tokio::FramedWrite;
use oxideterm_remote_desktop::{
    NegotiatedCapabilities, NegotiatedCapabilityStatus, RemoteDesktopClipboardData,
    RemoteDesktopClipboardFormat, RemoteDesktopCursorShape, RemoteDesktopEndpoint,
    RemoteDesktopErrorCategory, RemoteDesktopFakeBackend, RemoteDesktopFrameFormat,
    RemoteDesktopHelperEvent, RemoteDesktopHelperRequest, RemoteDesktopLockKeys,
    RemoteDesktopMonitorLayout, RemoteDesktopMouseButtonState, RemoteDesktopProtocol,
    RemoteDesktopRdpNetworkProfile, RemoteDesktopSecret, RemoteDesktopSessionOptions,
    RemoteDesktopSessionStatus, RemoteDesktopSize, read_request_line,
};
use sha2::{Digest as _, Sha256};
use smallvec::SmallVec;
use tokio::sync::mpsc as tokio_mpsc;
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::TcpStream,
};
use x509_cert::der::Encode as _;
use zeroize::Zeroize;

mod audio;
mod audio_input;
mod client_session;
mod clipboard;
mod config;
mod control;
#[path = "../../../shared/desktop_draw.rs"]
mod desktop_draw;
mod devices;
mod diagnostics;
mod display;
mod egfx;
#[path = "../../../shared/desktop_writer.rs"]
mod event_writer;
mod frame;
mod input;
mod keyboard_layout;
mod reactivation;
mod runtime;
mod session_loop;

use audio::PcmRdpsndBackend;
use audio_input::AudioInputClient;
use client_session::*;
use clipboard::*;
use config::*;
use control::*;
use display::*;
use egfx::*;
use reactivation::*;
use runtime::*;
use session_loop::*;

use event_writer::{SharedEventWriter, send_event};
use frame::*;
use input::*;

const RDP_CLIENT_NAME: &str = "OxideTerm";
const RDP_CLIENT_REQUEST_DRAIN_LIMIT: usize = 128;
const RDP_CLIENT_OUTPUT_DRAIN_LIMIT: usize = 32;
const RDP_CLIENT_OUTPUT_QUEUE_CAPACITY: usize = 64;
const RDP_GRAPHICS_DIAGNOSTICS_ENV: &str = "OXIDETERM_REMOTE_DESKTOP_DIAGNOSTICS";
const RDP_GRAPHICS_DIAGNOSTICS_REPORT_INTERVAL: Duration = Duration::from_secs(2);
// Keep the default bitmap codec configuration delegated to IronRDP. In the
// pinned version this advertises RemoteFX while still allowing raw/RDP6 bitmap
// fallback when the server does not select that codec.
const RDP_CLIENT_BITMAP_CODECS: &[&str] = &[];
// IronRDP writes BgrA32 as BGRA bytes. Using it as the decoded desktop format
// lets OxideTerm pass RDP frames to GPUI without an RGBA-to-BGRA channel swap.
const RDP_DECODED_FRAME_PIXEL_FORMAT: PixelFormat = PixelFormat::BgrA32;
const RDP_CONNECT_DEFAULT_SCALE_FACTOR_PERCENT: u32 = 0;
const RDP_DISPLAYCONTROL_DEFAULT_SCALE_FACTOR_PERCENT: u32 = 100;
const RDP_MIN_SCALE_FACTOR_PERCENT: u32 = 100;
const RDP_MAX_SCALE_FACTOR_PERCENT: u32 = 500;
const RDP_CLIPBOARD_TIMEOUT_POLL_INTERVAL: Duration = Duration::from_secs(5);
const RDP_CLIPBOARD_FORMAT_IMAGE_PNG: ClipboardFormatId = ClipboardFormatId(0xc001);
const RDP_CLIPBOARD_FORMAT_IMAGE_JPEG: ClipboardFormatId = ClipboardFormatId(0xc002);
const RDP_CLIPBOARD_FORMAT_IMAGE_WEBP: ClipboardFormatId = ClipboardFormatId(0xc003);
const RDP_CLIPBOARD_FORMAT_IMAGE_GIF: ClipboardFormatId = ClipboardFormatId(0xc004);
const RDP_CLIPBOARD_FORMAT_IMAGE_SVG: ClipboardFormatId = ClipboardFormatId(0xc005);
const RDP_CLIPBOARD_FORMAT_IMAGE_BMP: ClipboardFormatId = ClipboardFormatId(0xc006);
const RDP_CLIPBOARD_FORMAT_IMAGE_TIFF: ClipboardFormatId = ClipboardFormatId(0xc007);
const LEGACY_RDP_SECURITY_MESSAGE: &str =
    "该服务器只支持旧版 RDP 安全模式，当前版本不再内置 legacy RDP 引擎";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct RdpClipboardDataFormat {
    id: ClipboardFormatId,
    format: RemoteDesktopClipboardFormat,
    encoding: RdpClipboardDataEncoding,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RdpClipboardDataEncoding {
    Encoded,
    Dib,
    DibV5,
}

fn main() {
    if let Err(error) = run() {
        eprintln!("oxideterm-rdp-helper: {error}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    #[cfg(windows)]
    if let [mode, queue, driver] = args.as_slice()
        && mode == "--spool"
    {
        return devices::winspool::submit(queue, driver)
            .map_err(|_| "Windows print job failed.".to_owned());
    }
    if !args.iter().any(|arg| arg == "--stdio") {
        return Err("pass --stdio to run the helper protocol boundary".to_string());
    }

    let stdin = io::stdin();
    let mut reader = BufReader::new(stdin.lock());
    if args.iter().any(|arg| arg == "--fake") {
        return event_writer::preview(
            RemoteDesktopFakeBackend::new(RemoteDesktopProtocol::Rdp),
            &mut reader,
        );
    }

    run_real_rdp_stdio(&mut reader)
}

fn run_real_rdp_stdio(reader: &mut impl BufRead) -> Result<(), String> {
    let Some(mut first_request) = read_request_line(reader).map_err(|error| error.to_string())?
    else {
        return Ok(());
    };
    let writer = SharedEventWriter::stdio(&mut first_request);
    let RemoteDesktopHelperRequest::StartConnect {
        protocol,
        endpoint,
        transport_endpoint,
        socks_proxy,
        shared_folder,
        shared_folder_writable,
        password_available: _,
        username_available: _,
        size,
        scale_factor,
        read_only,
        session_options,
        monitor_layout,
        host_audio_routing,
        frame_channel: _,
    } = first_request
    else {
        send_event(
            &writer,
            RemoteDesktopHelperEvent::ConnectionFailure {
                message: "RDP helper expected an initial connect request.".to_string(),
                category: Some(RemoteDesktopErrorCategory::Configuration),
            },
        )?;
        return Ok(());
    };

    if protocol != RemoteDesktopProtocol::Rdp {
        send_event(
            &writer,
            RemoteDesktopHelperEvent::ConnectionFailure {
                message: "RDP helper received a non-RDP connect request.".to_string(),
                category: Some(RemoteDesktopErrorCategory::Configuration),
            },
        )?;
        return Ok(());
    }

    #[cfg(target_os = "macos")]
    keyboard_layout::capture_on_main_thread();
    let audio_routing = host_audio_routing.then(|| {
        let routing_writer = writer.clone();
        oxideterm_pcm_audio::HostAudioRoutingBridge::new(move |active, generation| {
            let _ = send_event(
                &routing_writer,
                RemoteDesktopHelperEvent::AudioPlaybackState { active, generation },
            );
        })
    });
    let (request_tx, request_rx) = rdp_request_channel();
    let handle = start_rdp_worker(
        RdpWorkerConfig {
            endpoint,
            transport_endpoint,
            socks_proxy: socks_proxy.map(std::sync::Arc::new),
            shared_folder,
            shared_folder_writable,
            size,
            scale_factor: rdp_connector_scale_factor(scale_factor),
            graphics_epoch: 0,
            read_only,
            session_options,
            monitor_layout,
        },
        audio_routing.clone(),
        writer,
        request_rx,
    );

    let result = loop {
        let request = match read_request_line(reader) {
            Ok(Some(request)) => request,
            Ok(None) => break Ok(()),
            Err(error) => break Err(error.to_string()),
        };
        if event_writer::video_request(&request) {
            continue;
        }
        if let RemoteDesktopHelperRequest::AudioRoutingReady { generation } = request {
            if let Some(bridge) = audio_routing.as_ref() {
                bridge.notify_ready(generation);
            }
            continue;
        }
        if matches!(request, RemoteDesktopHelperRequest::Close) || request_tx.send(request).is_err()
        {
            break Ok(());
        }
    };

    let _ = request_tx.send(RemoteDesktopHelperRequest::Close);
    handle
        .join()
        .map_err(|_| "RDP session thread failed.".to_string())?;
    result
}

struct RdpWorkerConfig {
    shared_folder: Option<std::path::PathBuf>,
    shared_folder_writable: bool,
    endpoint: RemoteDesktopEndpoint,
    transport_endpoint: Option<RemoteDesktopEndpoint>,
    socks_proxy: Option<Arc<oxideterm_remote_desktop::RemoteDesktopSocksProxy>>,
    size: RemoteDesktopSize,
    scale_factor: u32,
    graphics_epoch: u64,
    read_only: bool,
    session_options: RemoteDesktopSessionOptions,
    monitor_layout: RemoteDesktopMonitorLayout,
}

#[derive(Debug)]
enum ClientRdpSessionExit {
    Closed,
    ReconnectRequested,
    RemoteEnded(Option<String>),
    ConnectionFailed {
        message: String,
        category: RemoteDesktopErrorCategory,
    },
}

struct ClientRdpSession {
    input_tx: tokio_mpsc::UnboundedSender<RdpInputEvent>,
    output_rx: ClientRdpOutputReceiver,
    join_handle: thread::JoinHandle<u64>,
}

#[derive(Default)]
struct RdpLoopWaker {
    ready: Mutex<bool>,
    condvar: Condvar,
}

impl RdpLoopWaker {
    fn wake(&self) {
        if let Ok(mut ready) = self.ready.lock() {
            *ready = true;
            self.condvar.notify_one();
        }
    }

    fn clear(&self) {
        if let Ok(mut ready) = self.ready.lock() {
            *ready = false;
        }
    }

    fn wait(&self) {
        let Ok(mut ready) = self.ready.lock() else {
            return;
        };
        while !*ready {
            let Ok(next) = self.condvar.wait(ready) else {
                return;
            };
            ready = next;
        }
        *ready = false;
    }
}

#[derive(Clone)]
struct RdpWakeOnDrop(Arc<RdpLoopWaker>);

impl Drop for RdpWakeOnDrop {
    fn drop(&mut self) {
        self.0.wake();
    }
}

struct RdpRequestSender {
    tx: mpsc::SyncSender<RemoteDesktopHelperRequest>,
    // Declared last so `tx` disconnects before the session loop is woken.
    wake_on_drop: RdpWakeOnDrop,
}

impl RdpRequestSender {
    fn send(
        &self,
        request: RemoteDesktopHelperRequest,
    ) -> Result<(), mpsc::SendError<RemoteDesktopHelperRequest>> {
        self.tx.send(request)?;
        self.wake_on_drop.0.wake();
        Ok(())
    }
}

struct RdpRequestReceiver {
    rx: mpsc::Receiver<RemoteDesktopHelperRequest>,
    waker: Arc<RdpLoopWaker>,
}

impl RdpRequestReceiver {
    fn try_recv(&self) -> Result<RemoteDesktopHelperRequest, mpsc::TryRecvError> {
        self.rx.try_recv()
    }

    fn waker(&self) -> Arc<RdpLoopWaker> {
        self.waker.clone()
    }
}

fn rdp_request_channel() -> (RdpRequestSender, RdpRequestReceiver) {
    let (tx, rx) = mpsc::sync_channel(RDP_CLIENT_REQUEST_DRAIN_LIMIT);
    let waker = Arc::new(RdpLoopWaker::default());
    (
        RdpRequestSender {
            tx,
            wake_on_drop: RdpWakeOnDrop(waker.clone()),
        },
        RdpRequestReceiver { rx, waker },
    )
}

#[derive(Clone)]
struct ClientRdpOutputSender {
    scroll_hint: Arc<std::sync::atomic::AtomicI32>,
    stager: oxideterm_remote_desktop::graphics::FrameStager,
    control_tx: mpsc::Sender<ClientRdpOutput>,
    graphics_tx: ClientRdpGraphicsSender,
    // Declared last so control/graphics senders disconnect before waking the loop.
    wake_on_drop: RdpWakeOnDrop,
}

struct ClientRdpOutputReceiver {
    control_rx: mpsc::Receiver<ClientRdpOutput>,
    graphics_rx: ClientRdpGraphicsReceiver,
}

#[derive(Default)]
struct GraphicsBacklog {
    events: VecDeque<ClientRdpOutput>,
    bytes: usize,
}

fn queued_pixels(output: &ClientRdpOutput) -> usize {
    match output {
        ClientRdpOutput::Event(event) => event_writer::pixels(event),
        ClientRdpOutput::Staged(frame) => frame.byte_len(),
        _ => 0,
    }
}

struct ClientRdpGraphicsQueue {
    queue: Mutex<GraphicsBacklog>,
    capacity: usize,
    receiver_alive: AtomicBool,
    waker: Arc<RdpLoopWaker>,
}

#[derive(Clone)]
struct ClientRdpGraphicsSender {
    inner: Arc<ClientRdpGraphicsQueue>,
}

struct ClientRdpGraphicsReceiver {
    inner: Arc<ClientRdpGraphicsQueue>,
}

impl Drop for ClientRdpGraphicsReceiver {
    fn drop(&mut self) {
        self.inner.receiver_alive.store(false, Ordering::Release);
    }
}

// Callers recover dropped graphics from a new base frame, never from a failed
// send's payload. Return channel state without carrying an entire frame in Err.
impl ClientRdpOutputSender {
    fn send_control(&self, output: ClientRdpOutput) -> Result<(), mpsc::SendError<()>> {
        self.control_tx
            .send(output)
            .map_err(|_| mpsc::SendError(()))?;
        self.wake_on_drop.0.wake();
        Ok(())
    }

    fn check_graphics_capacity(&self, is_base_frame: bool) -> Result<(), mpsc::TrySendError<()>> {
        self.graphics_tx.check_capacity(is_base_frame)
    }

    fn try_send_graphics(&self, output: ClientRdpOutput) -> Result<(), mpsc::TrySendError<()>> {
        self.graphics_tx.try_send(output)
    }
}

impl ClientRdpGraphicsSender {
    fn check_capacity(&self, is_base_frame: bool) -> Result<(), mpsc::TrySendError<()>> {
        if !self.inner.receiver_alive.load(Ordering::Acquire) {
            return Err(mpsc::TrySendError::Disconnected(()));
        }
        if is_base_frame {
            return Ok(());
        }
        let Ok(queue) = self.inner.queue.lock() else {
            return Err(mpsc::TrySendError::Disconnected(()));
        };
        if queue.events.len() >= self.inner.capacity || queue.bytes >= event_writer::PIXEL_BUDGET {
            return Err(mpsc::TrySendError::Full(()));
        }
        Ok(())
    }

    fn try_send(&self, output: ClientRdpOutput) -> Result<(), mpsc::TrySendError<()>> {
        if !self.inner.receiver_alive.load(Ordering::Acquire) {
            return Err(mpsc::TrySendError::Disconnected(()));
        }
        let Ok(mut queue) = self.inner.queue.lock() else {
            return Err(mpsc::TrySendError::Disconnected(()));
        };
        if client_rdp_output_is_base_frame(&output) {
            // A base frame supersedes every older dirty event because it
            // re-establishes the full UI backing buffer.
            let old = std::mem::take(&mut queue.events);
            queue.bytes = queued_pixels(&output);
            queue.events.push_back(output);
            drop(queue);
            drop(old);
            self.inner.waker.wake();
            return Ok(());
        }
        let bytes = queued_pixels(&output);
        if queue.events.len() >= self.inner.capacity
            || (!queue.events.is_empty()
                && queue.bytes.saturating_add(bytes) > event_writer::PIXEL_BUDGET)
        {
            return Err(mpsc::TrySendError::Full(()));
        }
        queue.bytes += bytes;
        queue.events.push_back(output);
        drop(queue);
        self.inner.waker.wake();
        Ok(())
    }
}

impl ClientRdpGraphicsReceiver {
    fn try_recv(&self) -> Result<ClientRdpOutput, mpsc::TryRecvError> {
        let Ok(mut queue) = self.inner.queue.lock() else {
            return Err(mpsc::TryRecvError::Disconnected);
        };
        if let Some(output) = queue.events.pop_front() {
            queue.bytes -= queued_pixels(&output);
            return Ok(output);
        }
        if Arc::strong_count(&self.inner) == 1 {
            Err(mpsc::TryRecvError::Disconnected)
        } else {
            Err(mpsc::TryRecvError::Empty)
        }
    }
}

#[cfg(test)]
fn client_rdp_output_channel(capacity: usize) -> (ClientRdpOutputSender, ClientRdpOutputReceiver) {
    client_rdp_output_channel_with_waker(capacity, Arc::new(RdpLoopWaker::default()))
}

fn client_rdp_output_channel_with_waker(
    capacity: usize,
    waker: Arc<RdpLoopWaker>,
) -> (ClientRdpOutputSender, ClientRdpOutputReceiver) {
    let (control_tx, control_rx) = mpsc::channel();
    let graphics = Arc::new(ClientRdpGraphicsQueue {
        queue: Mutex::new(GraphicsBacklog::default()),
        capacity,
        receiver_alive: AtomicBool::new(true),
        waker: waker.clone(),
    });
    (
        ClientRdpOutputSender {
            scroll_hint: Default::default(),
            stager: Default::default(),
            control_tx,
            graphics_tx: ClientRdpGraphicsSender {
                inner: graphics.clone(),
            },
            wake_on_drop: RdpWakeOnDrop(waker),
        },
        ClientRdpOutputReceiver {
            control_rx,
            graphics_rx: ClientRdpGraphicsReceiver { inner: graphics },
        },
    )
}

fn client_rdp_output_is_base_frame(output: &ClientRdpOutput) -> bool {
    match output {
        ClientRdpOutput::Staged(frame) => frame.is_base(),
        ClientRdpOutput::Event(RemoteDesktopHelperEvent::Frame { .. }) => true,
        _ => false,
    }
}

fn native_rdp_desktop_ready_events(size: RemoteDesktopSize) -> [RemoteDesktopHelperEvent; 2] {
    [
        RemoteDesktopHelperEvent::Connected { size },
        RemoteDesktopHelperEvent::Status {
            status: RemoteDesktopSessionStatus::Connected,
            message: Some("RDP desktop frame received.".to_string()),
        },
    ]
}

#[derive(Default)]
struct ClientRdpRequestCoalescer {
    pending_mouse_move: Option<RemoteDesktopHelperRequest>,
}

impl ClientRdpRequestCoalescer {
    fn push(
        &mut self,
        request: RemoteDesktopHelperRequest,
        output: &mut Vec<RemoteDesktopHelperRequest>,
    ) {
        match request {
            RemoteDesktopHelperRequest::MouseMove { .. } => {
                // Pointer motion can be much more frequent than the helper
                // polling loop. Keep only the newest position so button and
                // keyboard input is not delayed behind stale cursor samples.
                self.pending_mouse_move = Some(request);
            }
            request => {
                self.flush(output);
                output.push(request);
            }
        }
    }

    fn flush(&mut self, output: &mut Vec<RemoteDesktopHelperRequest>) {
        if let Some(request) = self.pending_mouse_move.take() {
            output.push(request);
        }
    }
}

#[derive(Debug)]
enum ClientRdpOutput {
    Event(RemoteDesktopHelperEvent),
    Staged(oxideterm_remote_desktop::graphics::StagedFrame),
    ConnectionFailure(connector::ConnectorError),
    ProtocolFailure(String),
    SessionFailure {
        message: String,
        category: RemoteDesktopErrorCategory,
    },
    Terminated(String),
    OutputEnded,
}

#[derive(Debug, Default)]
struct ClientRdpOutputDrain {
    drained: usize,
    exit: Option<ClientRdpSessionExit>,
}

trait AsyncReadWrite: AsyncRead + AsyncWrite {}

impl<T> AsyncReadWrite for T where T: AsyncRead + AsyncWrite {}

type UpgradedRdpFramed = ironrdp_tokio::TokioFramed<Box<dyn AsyncReadWrite + Unpin + Send + Sync>>;

#[derive(Clone, Debug)]
struct ClientRdpConfig {
    shared_folder: Option<std::path::PathBuf>,
    shared_folder_writable: bool,
    destination: ClientRdpDestination,
    transport_destination: ClientRdpDestination,
    socks_proxy: Option<Arc<oxideterm_remote_desktop::RemoteDesktopSocksProxy>>,
    connector: connector::Config,
    graphics_epoch: u64,
    session_options: RemoteDesktopSessionOptions,
    monitor_layout: RemoteDesktopMonitorLayout,
    audio_routing: Option<oxideterm_pcm_audio::HostAudioRoutingBridge>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ClientRdpDestination {
    host: String,
    port: u16,
}

impl ClientRdpDestination {
    fn from_parts(host: impl Into<String>, port: u16) -> Self {
        Self {
            host: host.into(),
            port,
        }
    }

    fn host(&self) -> &str {
        &self.host
    }

    fn port(&self) -> u16 {
        self.port
    }
}
type PendingMotion = Arc<Mutex<Option<SmallVec<[FastPathInputEvent; 2]>>>>;

#[derive(Debug)]
enum RdpInputEvent {
    Authenticate {
        challenge_id: String,
        sha256_fingerprint: String,
        username: Option<String>,
        password: Option<RemoteDesktopSecret>,
        domain: Option<String>,
    },
    Resize {
        width: u16,
        height: u16,
        scale_factor: u32,
        physical_size: Option<(u32, u32)>,
    },
    Motion(PendingMotion),
    FastPath(SmallVec<[FastPathInputEvent; 2]>),
    Clipboard(ClipboardMessage),
    SetClipboardText {
        text: RemoteDesktopSecret,
        paste: bool,
    },
    PasteClipboard(u64),
    SetClipboardData(RemoteDesktopClipboardData),
    SetClipboardFiles {
        transfer_id: String,
        paths: Vec<std::path::PathBuf>,
    },
    CancelClipboardTransfer(String),
    UpdateDisplayLayout(RemoteDesktopMonitorLayout),
    MicrophoneReady,
    RequestFrame,
    Close,
}

enum ClientRdpControlFlow {
    TerminatedGracefully(GracefulDisconnectReason),
}

impl Drop for RdpWorkerConfig {
    fn drop(&mut self) {
        // Monitor identifiers can expose a local hardware inventory. Keep
        // their lifetime bounded to the helper session.
        for monitor in &mut self.monitor_layout.monitors {
            monitor.stable_id.zeroize();
        }
    }
}

#[cfg(test)]
mod tests;
