// Copyright (C) 2026 AnalyseDeCircuit
// SPDX-License-Identifier: GPL-3.0-only

use crate::{
    Backend, Codec, Error, Frame, Mode, Output, Session, State,
    bitstream::Parameters,
    platform,
    policy::{Permit, Track},
};
use openh264::{
    OpenH264API,
    decoder::{Decoder, DecoderConfig},
};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};
use zeroize::Zeroizing;

fn software() -> Option<Decoder> {
    if let Some(path) = std::env::var_os("OXIDETERM_OPENH264_LIBRARY")
        && let Ok(api) = OpenH264API::from_blob_path(std::path::Path::new(&path))
        && let Ok(decoder) = Decoder::with_api_config(api, DecoderConfig::new())
    {
        return Some(decoder);
    }
    #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
    return Decoder::new().ok();
    #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
    None
}

enum Active {
    Hardware {
        decoder: platform::Decoder,
        canvas: bool,
        _reservation: Permit,
    },
    OpenH264(Decoder),
    System(platform::Decoder),
    Protocol,
}

impl Active {
    fn soft(codec: Codec, size: (usize, usize), params: &Parameters) -> Option<Self> {
        match codec {
            Codec::H264 => software()
                .map(Self::OpenH264)
                .or_else(|| platform::Decoder::open(codec, size, params, false).map(Self::System)),
            Codec::Mjpeg => Some(Self::Protocol),
            _ => platform::Decoder::open(codec, size, params, false).map(Self::System),
        }
    }
    fn backend(&self) -> Backend {
        match self {
            Self::Hardware { decoder, .. } => decoder.backend(),
            _ => Backend::Software,
        }
    }
    fn decode(&mut self, bytes: &[u8]) -> Result<Output, Error> {
        match self {
            Self::Hardware {
                decoder, canvas, ..
            } => decoder.decode(bytes, *canvas),
            Self::System(d) => d.decode(bytes, false),
            Self::Protocol => Ok(Output::ProtocolSoftware),
            Self::OpenH264(d) => match d.decode(bytes).map_err(|_| Error::Decode)? {
                Some(yuv) => Frame::from_software(&yuv).map(Output::Picture),
                None => Ok(Output::Pending),
            },
        }
    }
}

// Recovery stores a bounded compressed GOP, never a second decoded desktop.
// A lost reference chain cannot be resumed from a predictive picture alone.
#[derive(Default)]
struct History {
    units: Vec<Zeroizing<Vec<u8>>>,
    bytes: usize,
}
impl History {
    fn push(&mut self, key: bool, data: Zeroizing<Vec<u8>>) {
        if key {
            self.clear();
        }
        if !key && self.units.is_empty() {
            return;
        }
        if self.units.len() >= 90 || self.bytes + data.len() > 4 * 1024 * 1024 {
            self.clear();
            return;
        }
        self.bytes += data.len();
        self.units.push(data);
    }
    fn clear(&mut self) {
        self.units.clear();
        self.bytes = 0;
    }
}

struct Engine {
    track: Arc<Track>,
    params: Parameters,
    current: Option<Active>,
    history: History,
    request: u64,
    failures: u8,
    retry: Option<Instant>,
    reason: State,
    size: (usize, usize),
    waiting: bool,
}

impl Engine {
    fn new(track: Arc<Track>) -> Self {
        Self {
            track,
            params: Default::default(),
            current: None,
            history: Default::default(),
            request: 0,
            failures: 0,
            retry: None,
            reason: State::Idle,
            size: (0, 0),
            waiting: false,
        }
    }

    fn failed(&mut self, reason: State) {
        self.failures = self.failures.saturating_add(1);
        self.retry = Some(Instant::now() + Duration::from_secs(2u64 << self.failures.min(5)));
        self.reason = reason;
    }

    fn decode(&mut self, input: Zeroizing<Vec<u8>>, hint: (usize, usize)) -> Result<Output, Error> {
        let codec = self.track.codec;
        let unit = self.params.parse(codec, &input).ok_or(Error::Invalid)?;
        let (id, mode) = self.track.session.mode();
        if id != self.request {
            self.request = id;
            self.retry = None;
            self.failures = 0;
            self.reason = State::Active;
        }
        let size = self.params.size.unwrap_or(hint);
        let changed = unit.changed || size != self.size;
        if changed {
            self.history.clear();
            self.size = size;
            self.retry = None;
            self.failures = 0;
            if self.current.is_some() {
                self.waiting = true;
            }
        }
        // Separate parameter-set packets must invalidate the decoder even
        // when the next picture carries no headers and dimensions match.
        if !unit.picture {
            return Ok(Output::Pending);
        }
        let area = size.0.saturating_mul(size.1);
        let prefer = mode == Mode::PreferHardware || (mode == Mode::Auto && area >= 640 * 360);
        let hardware = matches!(self.current, Some(Active::Hardware { .. }));
        let want = prefer && Frame::valid(size.0, size.1);
        let attempt =
            want && self.failures < 4 && self.retry.is_none_or(|time| Instant::now() >= time);
        let independent = unit.key || codec == Codec::Mjpeg;
        let mut fallback = false;
        let mut result = None;
        let mut with_headers = None;
        if independent && codec == Codec::H264 && !unit.has_headers {
            with_headers = Some(self.params.with_headers(&unit.bytes));
        }
        let data = with_headers.as_deref().unwrap_or(&unit.bytes);
        if independent && attempt && (!hardware || self.waiting) {
            let permit = self.track.session.reserve(area);
            let reason = if permit.is_none() {
                State::ResourceLimit
            } else {
                State::Unavailable
            };
            let candidate = permit.and_then(|p| {
                platform::Decoder::open(codec, size, &self.params, true).map(|decoder| {
                    Active::Hardware {
                        decoder,
                        canvas: self.track.session.canvas_enabled(),
                        _reservation: p,
                    }
                })
            });
            if let Some(mut candidate) = candidate {
                if let Ok(output @ (Output::Picture(_) | Output::Surface(_))) =
                    candidate.decode(data)
                {
                    self.current = Some(candidate);
                    self.retry = None;
                    self.failures = 0;
                    self.reason = State::Active;
                    self.waiting = false;
                    result = Some(output);
                } else {
                    self.failed(State::Failed);
                    fallback = true;
                }
            } else {
                self.failed(reason);
                fallback = true;
            }
        }
        if result.is_none()
            && independent
            && (self.current.is_none() || self.waiting || (hardware && !want))
        {
            if let Some(mut candidate) = Active::soft(codec, size, &self.params)
                && let Ok(output) = candidate.decode(data)
                && !matches!(output, Output::Pending)
            {
                self.current = Some(candidate);
                self.waiting = false;
                if !want {
                    self.reason = State::Active;
                }
                result = Some(output);
            } else if self.current.is_some() && !self.waiting {
                self.reason = State::ReconnectRequired;
            } else {
                self.track
                    .report(id, Backend::Idle, State::Failed, false, true);
                return Err(Error::Decode);
            }
        }
        if self.waiting || self.current.is_none() {
            self.track
                .report(id, Backend::Idle, State::WaitingForKeyframe, false, false);
            return Err(Error::AwaitingKeyframe);
        }
        let output = if let Some(output) = result {
            output
        } else {
            let active = self.current.as_mut().ok_or(Error::Unavailable)?;
            match active.decode(data) {
                Ok(output) => output,
                Err(error) if active.backend() == Backend::Software => {
                    self.current = None;
                    self.waiting = true;
                    self.track
                        .report(id, Backend::Idle, State::Failed, false, false);
                    return Err(error);
                }
                Err(_) => {
                    self.failed(State::Failed);
                    self.current = None;
                    self.waiting = true;
                    fallback = true;
                    let mut soft =
                        Active::soft(codec, size, &self.params).ok_or(Error::Unavailable)?;
                    if !independent {
                        if self.history.units.is_empty() {
                            self.track.report(
                                id,
                                Backend::Idle,
                                State::ReconnectRequired,
                                false,
                                true,
                            );
                            return Err(Error::AwaitingKeyframe);
                        }
                        for old in &self.history.units {
                            soft.decode(old)?;
                        }
                    }
                    let output = soft.decode(data)?;
                    self.current = Some(soft);
                    self.waiting = false;
                    output
                }
            }
        };
        let backend = self.current.as_ref().ok_or(Error::Unavailable)?.backend();
        if backend != Backend::Software && codec != Codec::Mjpeg {
            // Reuse the queued compressed packet, including any conversion
            // already needed for the decoder. Do not duplicate the GOP.
            let packet = if let Some(bytes) = with_headers {
                Zeroizing::new(bytes)
            } else if let std::borrow::Cow::Owned(bytes) = unit.bytes {
                Zeroizing::new(bytes)
            } else {
                input
            };
            self.history.push(independent, packet);
        } else {
            self.history.clear();
        }
        let state = if self.reason == State::ReconnectRequired {
            self.reason
        } else if !independent
            && ((backend != Backend::Software && !want)
                || (backend == Backend::Software && attempt))
        {
            State::WaitingForKeyframe
        } else if backend == Backend::Software && want {
            self.reason
        } else {
            State::Active
        };
        self.track.report(
            id,
            backend,
            state,
            matches!(output, Output::Picture(_) | Output::Surface(_)),
            fallback,
        );
        Ok(output)
    }
}

type Job = (u64, Zeroizing<Vec<u8>>, (usize, usize));
type Reply = Result<Output, Error>;

/// A single thread owns the platform session (including its COM apartment).
/// RDP polls in submission order; RFB and SPICE wait on their existing decode
/// workers, never on the input or GUI threads.
pub struct Stream {
    track: Arc<Track>,
    epoch: u64,
    jobs: Option<mpsc::SyncSender<Job>>,
    results: mpsc::Receiver<(u64, Reply)>,
    cancelled: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
    pending: usize,
    bytes: usize,
    lengths: std::collections::VecDeque<usize>,
}

impl Stream {
    pub fn supported(codec: Codec) -> bool {
        match codec {
            Codec::H264 => software().is_some() || platform::supported(codec, false),
            Codec::Mjpeg => true,
            _ => platform::supported(codec, false),
        }
    }
    pub fn hardware_supported(codec: Codec) -> bool {
        platform::supported(codec, true)
    }
    pub fn new(
        session: &Session,
        codec: Codec,
        wake: impl Fn() + Send + 'static,
    ) -> Result<Self, Error> {
        let track = Arc::new(session.register(codec));
        let worker_track = track.clone();
        let (tx, rx) = mpsc::sync_channel::<Job>(8);
        let (send, results) = mpsc::channel();
        let cancelled = Arc::new(AtomicBool::new(false));
        let stop = cancelled.clone();
        let worker = thread::Builder::new()
            .name("desktop-video".into())
            .spawn(move || {
                let mut engine = Engine::new(worker_track);
                let mut epoch = 0;
                while let Ok((next, packet, size)) = rx.recv() {
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    if next != epoch {
                        epoch = next;
                        engine.history.clear();
                        engine.current = None;
                        engine.waiting = true;
                    }
                    let result = engine.decode(packet, size);
                    if stop.load(Ordering::Acquire) || send.send((epoch, result)).is_err() {
                        break;
                    }
                    wake();
                }
            })
            .map_err(|_| Error::Unavailable)?;
        Ok(Self {
            track,
            epoch: 0,
            jobs: Some(tx),
            results,
            cancelled,
            worker: Some(worker),
            pending: 0,
            bytes: 0,
            lengths: Default::default(),
        })
    }

    pub fn software_frame(&self) {
        self.track.software_frame();
    }

    /// A timed-out EGFX update invalidates queued pictures, not the SPS/PPS.
    pub fn discard_pending(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        self.pending = 0;
        self.bytes = 0;
        self.lengths.clear();
        while self.results.try_recv().is_ok() {}
    }

    pub fn submit(&mut self, data: &[u8], width: usize, height: usize) -> Result<(), Error> {
        if data.is_empty()
            || self.pending >= 8
            || self.bytes.saturating_add(data.len()) > 64 * 1024 * 1024
        {
            return Err(Error::Invalid);
        }
        self.jobs
            .as_ref()
            .ok_or(Error::Unavailable)?
            .try_send((self.epoch, Zeroizing::new(data.to_vec()), (width, height)))
            .map_err(|_| Error::Unavailable)?;
        self.pending += 1;
        self.bytes += data.len();
        self.lengths.push_back(data.len());
        Ok(())
    }

    fn consume(&mut self) {
        self.pending -= 1;
        self.bytes -= self.lengths.pop_front().unwrap_or_default();
    }

    pub fn poll(&mut self) -> Option<Reply> {
        if self.pending == 0 {
            return None;
        }
        let result = loop {
            match self.results.try_recv() {
                Ok((epoch, r)) if epoch == self.epoch => break r,
                Ok(_) => continue,
                Err(mpsc::TryRecvError::Empty) => return None,
                Err(_) => break Err(Error::Unavailable),
            }
        };
        self.consume();
        Some(result)
    }
    pub fn decode(&mut self, data: &[u8], w: usize, h: usize) -> Reply {
        if self.pending != 0 {
            return Err(Error::Invalid);
        }
        self.submit(data, w, h)?;
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match self.results.recv_timeout(remaining) {
                Ok((epoch, result)) if epoch == self.epoch => {
                    self.consume();
                    return result;
                }
                Ok(_) => continue,
                Err(_) => {
                    self.discard_pending();
                    return Err(Error::Unavailable);
                }
            }
        }
    }
}
impl Drop for Stream {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
        self.jobs.take();
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}
