// Copyright (C) 2026 AnalyseDeCircuit
// SPDX-License-Identifier: GPL-3.0-only

use super::*;

#[derive(Debug)]
struct VncCancelledIo;

impl std::fmt::Display for VncCancelledIo {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("VNC connection canceled")
    }
}

impl std::error::Error for VncCancelledIo {}

pub(super) fn is_vnc_canceled_io(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|source| source.downcast_ref::<VncCancelledIo>().is_some())
}

const VNC_FALLBACK_POLL_TIMEOUT_MS: i32 = 20;

pub(super) struct VncIoWaker {
    pipe: Option<WakePipe>,
}

impl VncIoWaker {
    pub(super) fn new() -> Self {
        Self {
            pipe: WakePipe::new().ok(),
        }
    }

    pub(super) fn wake(&self) {
        if let Some(pipe) = &self.pipe {
            pipe.wake();
        }
    }

    pub(super) fn drain(&self) {
        if let Some(pipe) = &self.pipe {
            pipe.drain();
        }
    }

    fn wait_socket_readable_or_wake(&self, socket: &TcpStream) -> io::Result<()> {
        wait_tcp_readable_or_wake(socket, self.pipe.as_ref())
    }
}

#[cfg(unix)]
struct WakePipe {
    reader_fd: std::os::unix::io::RawFd,
    state: Mutex<WakePipeState>,
}

#[cfg(unix)]
struct WakePipeState {
    signaled: bool,
    reader: std::os::unix::net::UnixStream,
    writer: std::os::unix::net::UnixStream,
}

#[cfg(unix)]
impl WakePipe {
    fn new() -> io::Result<Self> {
        use std::os::unix::io::AsRawFd as _;
        let (reader, writer) = std::os::unix::net::UnixStream::pair()?;
        reader.set_nonblocking(true)?;
        writer.set_nonblocking(true)?;
        let reader_fd = reader.as_raw_fd();
        Ok(Self {
            reader_fd,
            state: Mutex::new(WakePipeState {
                signaled: false,
                reader,
                writer,
            }),
        })
    }

    fn wake(&self) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        if state.signaled {
            return;
        }
        state.signaled = true;
        let _ = state.writer.write(&[1]);
    }

    fn drain(&self) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        if !state.signaled {
            return;
        }
        let mut buffer = [0u8; 64];
        loop {
            match state.reader.read(&mut buffer) {
                Ok(0) => break,
                Ok(_) => continue,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        state.signaled = false;
    }
}

#[cfg(unix)]
fn wait_tcp_readable_or_wake(socket: &TcpStream, pipe: Option<&WakePipe>) -> io::Result<()> {
    use std::ffi::{c_int, c_short};
    use std::os::unix::io::AsRawFd as _;

    #[repr(C)]
    struct PollFd {
        fd: c_int,
        events: c_short,
        revents: c_short,
    }

    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))]
    type PollNfds = std::ffi::c_uint;

    #[cfg(not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    )))]
    type PollNfds = std::ffi::c_ulong;

    const POLLIN: c_short = 0x0001;

    unsafe extern "C" {
        fn poll(fds: *mut PollFd, nfds: PollNfds, timeout: c_int) -> c_int;
    }

    let mut fds = [
        PollFd {
            fd: socket.as_raw_fd(),
            events: POLLIN,
            revents: 0,
        },
        PollFd {
            fd: pipe.map_or(-1, |wake| wake.reader_fd),
            events: POLLIN,
            revents: 0,
        },
    ];
    let (nfds, timeout_ms) = if pipe.is_some() {
        (2 as PollNfds, -1)
    } else {
        (1 as PollNfds, VNC_FALLBACK_POLL_TIMEOUT_MS)
    };

    // SAFETY: `fds` points to `nfds` valid `PollFd` entries whose descriptors
    // remain owned and open for the duration of this blocking syscall.
    let result = unsafe { poll(fds.as_mut_ptr(), nfds, timeout_ms) };
    if result < 0 {
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::Interrupted {
            return Ok(());
        }
        return Err(error);
    }
    Ok(())
}

#[cfg(windows)]
struct WakePipe {
    reader_socket: std::os::windows::io::RawSocket,
    state: Mutex<WakePipeState>,
}

#[cfg(windows)]
struct WakePipeState {
    signaled: bool,
    reader: TcpStream,
    writer: TcpStream,
}

#[cfg(windows)]
impl WakePipe {
    fn new() -> io::Result<Self> {
        use std::net::TcpListener;
        use std::os::windows::io::AsRawSocket as _;

        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        let addr = listener.local_addr()?;
        let writer = TcpStream::connect(addr)?;
        let (reader, _) = listener.accept()?;
        reader.set_nodelay(true)?;
        writer.set_nodelay(true)?;
        reader.set_nonblocking(true)?;
        writer.set_nonblocking(true)?;
        let reader_socket = reader.as_raw_socket();
        Ok(Self {
            reader_socket,
            state: Mutex::new(WakePipeState {
                signaled: false,
                reader,
                writer,
            }),
        })
    }

    fn wake(&self) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        if state.signaled {
            return;
        }
        state.signaled = true;
        let _ = state.writer.write(&[1]);
    }

    fn drain(&self) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        if !state.signaled {
            return;
        }
        let mut buffer = [0u8; 64];
        loop {
            match state.reader.read(&mut buffer) {
                Ok(0) => break,
                Ok(_) => continue,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        state.signaled = false;
    }
}

#[cfg(windows)]
fn wait_tcp_readable_or_wake(socket: &TcpStream, pipe: Option<&WakePipe>) -> io::Result<()> {
    use std::os::windows::io::AsRawSocket as _;

    #[repr(C)]
    struct WinPollFd {
        fd: usize,
        events: i16,
        revents: i16,
    }

    const POLLRDNORM: i16 = 0x0100;

    #[link(name = "ws2_32")]
    unsafe extern "system" {
        fn WSAPoll(fd_array: *mut WinPollFd, fds: u32, timeout: i32) -> i32;
    }

    let mut fds = [
        WinPollFd {
            fd: socket.as_raw_socket() as usize,
            events: POLLRDNORM,
            revents: 0,
        },
        WinPollFd {
            fd: pipe.map_or(usize::MAX, |wake| wake.reader_socket as usize),
            events: POLLRDNORM,
            revents: 0,
        },
    ];
    let (nfds, timeout_ms) = if pipe.is_some() {
        (2u32, -1)
    } else {
        (1u32, VNC_FALLBACK_POLL_TIMEOUT_MS)
    };

    // SAFETY: `fds` points to `nfds` valid `WinPollFd` entries whose sockets
    // remain owned and open for the duration of `WSAPoll`.
    let result = unsafe { WSAPoll(fds.as_mut_ptr(), nfds, timeout_ms) };
    if result < 0 {
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::Interrupted {
            return Ok(());
        }
        return Err(error);
    }
    Ok(())
}

pub(super) trait VncTransport: Read + Write + Send {
    fn shutdown_transport(&self);
    fn set_phase_timeout(&mut self, timeout: Option<Duration>);
    fn set_read_poll_interval(&mut self, interval: Duration) -> io::Result<()>;
    fn set_nonblocking(&mut self, nonblocking: bool) -> io::Result<()>;
    fn wait_readable_or_wake(&mut self, waker: &VncIoWaker) -> io::Result<()>;
    fn peer_certificate_der(&self) -> VncResult<Option<Vec<u8>>>;
}

#[derive(Debug)]
pub(super) struct CancellableTcpStream {
    stream: TcpStream,
    canceled: Arc<AtomicBool>,
    phase_deadline: Option<std::time::Instant>,
}

impl CancellableTcpStream {
    pub(super) fn new(stream: TcpStream, canceled: Arc<AtomicBool>) -> Self {
        Self {
            stream,
            canceled,
            phase_deadline: None,
        }
    }

    pub(super) fn set_phase_timeout(&mut self, timeout: Duration) {
        self.phase_deadline = Some(std::time::Instant::now() + timeout);
    }

    pub(super) fn clear_phase_timeout(&mut self) {
        self.phase_deadline = None;
    }

    fn ensure_active(&self) -> io::Result<()> {
        if self.canceled.load(Ordering::Acquire) {
            // `Read::read_exact` retries `Interrupted` forever, so cancellation
            // uses a typed non-retryable error that the protocol boundary maps
            // back to the structured Cancelled category.
            return Err(io::Error::new(io::ErrorKind::Other, VncCancelledIo));
        }
        if self
            .phase_deadline
            .is_some_and(|deadline| std::time::Instant::now() >= deadline)
        {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "VNC connection phase timed out",
            ));
        }
        Ok(())
    }
}

impl Read for CancellableTcpStream {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        loop {
            self.ensure_active()?;
            match self.stream.read(buffer) {
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                    ) =>
                {
                    if self.phase_deadline.is_some() {
                        continue;
                    }
                    return Err(error);
                }
                result => return result,
            }
        }
    }
}

impl Write for CancellableTcpStream {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.ensure_active()?;
        self.stream.write(buffer)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.ensure_active()?;
        self.stream.flush()
    }
}

impl VncTransport for CancellableTcpStream {
    fn shutdown_transport(&self) {
        let _ = self.stream.shutdown(Shutdown::Both);
    }

    fn set_phase_timeout(&mut self, timeout: Option<Duration>) {
        match timeout {
            Some(timeout) => self.set_phase_timeout(timeout),
            None => self.clear_phase_timeout(),
        }
    }

    fn set_read_poll_interval(&mut self, interval: Duration) -> io::Result<()> {
        self.stream.set_read_timeout(Some(interval))
    }

    fn set_nonblocking(&mut self, nonblocking: bool) -> io::Result<()> {
        self.stream.set_nonblocking(nonblocking)
    }

    fn wait_readable_or_wake(&mut self, waker: &VncIoWaker) -> io::Result<()> {
        self.ensure_active()?;
        waker.wait_socket_readable_or_wake(&self.stream)
    }

    fn peer_certificate_der(&self) -> VncResult<Option<Vec<u8>>> {
        Ok(None)
    }
}

impl VncTransport for native_tls::TlsStream<CancellableTcpStream> {
    fn shutdown_transport(&self) {
        self.get_ref().shutdown_transport();
    }

    fn set_phase_timeout(&mut self, timeout: Option<Duration>) {
        match timeout {
            Some(timeout) => self.get_mut().set_phase_timeout(timeout),
            None => self.get_mut().clear_phase_timeout(),
        }
    }

    fn set_read_poll_interval(&mut self, interval: Duration) -> io::Result<()> {
        // TLS retains the same TCP owner, so only the underlying socket poll
        // interval changes after the handshake has completed.
        self.get_mut().set_read_poll_interval(interval)
    }

    fn set_nonblocking(&mut self, nonblocking: bool) -> io::Result<()> {
        self.get_mut().set_nonblocking(nonblocking)
    }

    fn wait_readable_or_wake(&mut self, waker: &VncIoWaker) -> io::Result<()> {
        self.get_mut().wait_readable_or_wake(waker)
    }

    fn peer_certificate_der(&self) -> VncResult<Option<Vec<u8>>> {
        self.peer_certificate()
            .map_err(|error| {
                VncError::certificate(format!("VNC TLS peer certificate read failed: {error}"))
            })?
            .map(|certificate| {
                certificate.to_der().map_err(|error| {
                    VncError::certificate(format!(
                        "VNC TLS peer certificate encoding failed: {error}"
                    ))
                })
            })
            .transpose()
    }
}

#[cfg(test)]
mod tests {
    use std::net::{TcpListener, TcpStream};

    use super::*;

    #[test]
    fn read_poll_interval_can_change_after_handshake() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (_server, _) = listener.accept().unwrap();
        client
            .set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        let mut transport = CancellableTcpStream::new(client, Arc::new(AtomicBool::new(false)));

        transport
            .set_read_poll_interval(Duration::from_millis(20))
            .unwrap();

        assert_eq!(
            transport.stream.read_timeout().unwrap(),
            Some(Duration::from_millis(20))
        );
    }
}
