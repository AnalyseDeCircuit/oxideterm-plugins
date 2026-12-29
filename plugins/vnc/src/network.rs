// Copyright (C) 2026 AnalyseDeCircuit
// SPDX-License-Identifier: GPL-3.0-only

use super::*;
use std::{
    sync::mpsc::{self, RecvTimeoutError},
    time::Instant,
};

const BLOCKS: usize = 6;
const BLOCK_SIZE: usize = 64 * 1024;

struct Block {
    bytes: Vec<u8>,
    len: usize,
    received: Instant,
}

/// Only the pump touches the transport (including TLS, RA2 and socket mode).
/// The decoder retains the ordered byte stream and all stateful codec contexts.
pub(super) struct NetworkReader {
    ready: Receiver<io::Result<Block>>,
    recycle: SyncSender<Vec<u8>>,
    block: Option<Block>,
    offset: usize,
    stop: Arc<AtomicBool>,
    wake: Arc<VncIoWaker>,
    pump: Option<thread::JoinHandle<()>>,
    bytes: Arc<AtomicU64>,
    started: Instant,
    waited: Duration,
    pub(super) received: Instant,
}

impl NetworkReader {
    pub(super) fn start(
        mut socket: Box<dyn VncTransport>,
        commands: Receiver<VncIoCommand>,
        wake: Arc<VncIoWaker>,
        canceled: Arc<AtomicBool>,
        active: Arc<AtomicU64>,
        generation: u64,
        session: Arc<VncSessionSharedState>,
    ) -> io::Result<Self> {
        // At most BLOCKS outstanding buffers plus one terminal error. A stalled
        // decoder can never strand the only writer in a blocking channel send.
        let (tx, ready) = mpsc::sync_channel(BLOCKS + 1);
        let (recycle, pool) = mpsc::sync_channel(BLOCKS);
        for _ in 0..BLOCKS {
            recycle
                .try_send(vec![0_u8; BLOCK_SIZE])
                .expect("empty receive pool");
        }
        let stop = Arc::new(AtomicBool::new(false));
        let bytes = Arc::new(AtomicU64::new(0));
        let stopping = stop.clone();
        let counter = bytes.clone();
        let waker = wake.clone();
        let pump = thread::Builder::new()
            .name("vnc-network".into())
            .spawn(move || {
                socket.set_phase_timeout(None);
                let mut buffer = None;
                let result = (|| -> io::Result<()> {
                    socket.set_nonblocking(true)?;
                    loop {
                        waker.drain();
                        if drain_vnc_io_commands(&mut socket, &commands)
                            .map_err(io::Error::other)?
                            || stopping.load(Ordering::Acquire)
                            || canceled.load(Ordering::Acquire)
                            || active.load(Ordering::Acquire) != generation
                        {
                            let (w, h) = session.size();
                            let disable = session
                                .shutdown_updates
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .disable_continuous_updates_message(w, h);
                            if let Some(message) = disable {
                                socket.set_nonblocking(false)?;
                                let _ = socket.write_all(&message);
                            }
                            return Ok(());
                        }
                        let mut bytes = match buffer.take() {
                            Some(bytes) => bytes,
                            None => match pool.recv_timeout(Duration::from_millis(2)) {
                                Ok(bytes) => bytes,
                                Err(RecvTimeoutError::Timeout) => continue,
                                Err(RecvTimeoutError::Disconnected) => return Ok(()),
                            },
                        };
                        // Probe first: TLS can have plaintext even when poll reports idle.
                        match socket.read(&mut bytes) {
                            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                            Ok(len) => {
                                counter.fetch_add(len as u64, Ordering::Relaxed);
                                if tx
                                    .send(Ok(Block {
                                        bytes,
                                        len,
                                        received: Instant::now(),
                                    }))
                                    .is_err()
                                {
                                    return Ok(());
                                }
                            }
                            Err(e) if e.kind() == io::ErrorKind::Interrupted => {
                                buffer = Some(bytes)
                            }
                            Err(e)
                                if matches!(
                                    e.kind(),
                                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                                ) =>
                            {
                                buffer = Some(bytes);
                                socket.wait_readable_or_wake(&waker)?;
                            }
                            Err(e) => return Err(e),
                        }
                    }
                })();
                if let Err(error) = result {
                    let _ = tx.send(Err(error));
                } else {
                    stopping.store(true, Ordering::Release);
                }
                drop(commands);
                socket.shutdown_transport();
            })?;
        Ok(Self {
            ready,
            recycle,
            block: None,
            offset: 0,
            stop,
            wake,
            pump: Some(pump),
            bytes,
            started: Instant::now(),
            waited: Duration::ZERO,
            received: Instant::now(),
        })
    }

    pub(super) fn take_bytes(&self) -> u64 {
        self.bytes.swap(0, Ordering::Relaxed)
    }

    pub(super) fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }

    pub(super) fn waited(&self) -> Duration {
        self.waited
    }

    pub(super) fn next_type(&mut self, timeout: Option<Duration>) -> io::Result<Option<u8>> {
        if self.block.is_none() && !self.refill(timeout)? {
            return Ok(None);
        }
        self.started = Instant::now();
        self.waited = Duration::ZERO;
        let mut kind = [0];
        self.read_exact(&mut kind)?;
        Ok(Some(kind[0]))
    }

    fn refill(&mut self, timeout: Option<Duration>) -> io::Result<bool> {
        let result = match timeout {
            Some(wait) => self.ready.recv_timeout(wait),
            None => self
                .ready
                .recv()
                .map_err(|_| RecvTimeoutError::Disconnected),
        };
        match result {
            Ok(block) => {
                let block = block?;
                self.received = block.received;
                self.block = Some(block);
                self.offset = 0;
                Ok(true)
            }
            Err(RecvTimeoutError::Timeout) => Ok(false),
            Err(RecvTimeoutError::Disconnected) => Err(io::ErrorKind::ConnectionAborted.into()),
        }
    }

    pub(super) fn stopped(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }
}

impl Read for NetworkReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        if self.stopped() {
            return Err(io::ErrorKind::ConnectionAborted.into());
        }
        if self.block.is_none() {
            let before = Instant::now();
            let left = VNC_IO_MESSAGE_TIMEOUT.saturating_sub(self.started.elapsed());
            if left.is_zero() || !self.refill(Some(left))? {
                return Err(io::ErrorKind::TimedOut.into());
            }
            self.waited += before.elapsed();
        }
        let block = self.block.as_ref().unwrap();
        let count = out.len().min(block.len - self.offset);
        out[..count].copy_from_slice(&block.bytes[self.offset..self.offset + count]);
        self.offset += count;
        if self.offset == block.len {
            let _ = self.recycle.try_send(self.block.take().unwrap().bytes);
        }
        Ok(count)
    }
}

impl Drop for NetworkReader {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.wake.wake();
        if let Some(pump) = self.pump.take() {
            let _ = pump.join();
        }
    }
}
