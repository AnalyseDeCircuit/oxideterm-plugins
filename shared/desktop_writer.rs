// Copyright (C) 2026 AnalyseDeCircuit
// SPDX-License-Identifier: GPL-3.0-only

use oxideterm_remote_desktop::{
    RemoteDesktopHelperEvent as Event, RemoteDesktopHelperRequest as Request,
    graphics::{FrameStager, SharedFrameWriter, StagedFrame},
};
use std::{
    collections::VecDeque,
    io::{self, BufWriter},
    sync::{Arc, Condvar, Mutex},
    thread,
};

#[cfg(test)]
#[path = "video_fixture.rs"]
pub(crate) mod video_fixture;

const MAX_EVENTS: usize = 128;
pub(crate) const PIXEL_BUDGET: usize = 64 * 1024 * 1024;

pub(crate) fn pixels(event: &Event) -> usize {
    // Commands consume queue space even without pixels; never elide a source-dependent copy.
    match event {
        Event::Frame { frame } => frame.bytes.len(),
        Event::FrameUpdate { update } => update.bytes.len().max(usize::from(update.draw.is_some())),
        Event::FrameUpdateBatch { batch } => batch.byte_len().max(1),
        _ => 0,
    }
}

enum Output {
    Owned(Event),
    Staged(StagedFrame),
    Statistics(Vec<u8>),
}

impl Output {
    fn pixels(&self) -> usize {
        match self {
            Self::Statistics(_) => 0,
            Self::Owned(event) => pixels(event),
            Self::Staged(frame) => frame.byte_len(),
        }
    }

    fn is_base(&self) -> bool {
        match self {
            Self::Statistics(_) => false,
            Self::Staged(frame) => frame.is_base(),
            Self::Owned(event) => matches!(event, Event::Frame { .. }),
        }
    }
}

#[derive(Default)]
struct Queue {
    frames: VecDeque<Output>,
    bytes: usize,
    depth: usize,
    closed: bool,
    failure: Option<String>,
}

type Shared = Arc<(Mutex<Queue>, Condvar)>;

// Each executable serves exactly one host stdio connection. Absence of the
// negotiated startup field keeps old hosts on the legacy, silent codec path.
static VIDEO: std::sync::OnceLock<oxideterm_video_decoder::Session> = std::sync::OnceLock::new();

pub(crate) fn video() -> Option<&'static oxideterm_video_decoder::Session> {
    VIDEO.get()
}

pub(crate) fn video_request(request: &Request) -> bool {
    let Request::SetVideoDecodePreference {
        request_id,
        preference,
    } = request
    else {
        return false;
    };
    if let Some(session) = video() {
        session.set(*request_id, *preference);
    }
    true
}

struct Owner {
    stager: FrameStager,
    shared: Shared,
    worker: Option<thread::JoinHandle<()>>,
}

impl Drop for Owner {
    fn drop(&mut self) {
        let (lock, wake) = &*self.shared;
        lock.lock().unwrap_or_else(|e| e.into_inner()).closed = true;
        wake.notify_all();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[derive(Clone)]
pub(crate) struct SharedEventWriter(Arc<Owner>);

impl SharedEventWriter {
    pub(crate) fn stdio(first: &mut Request) -> Self {
        // SAFETY: called only with the initial stdin request from the launcher,
        // before starting the protocol engine or reading any server input.
        let mut transport = unsafe { SharedFrameWriter::from_start(first) };
        let gpu = transport.enable_gpu_canvas();
        let stager = transport.stager();
        let shared = Shared::default();
        if let Request::StartConnect {
            session_options, ..
        } = first
            && let Some(mode) = session_options.video_decode
        {
            let weak = Arc::downgrade(&shared);
            let session = VIDEO.get_or_init(|| {
                oxideterm_video_decoder::Session::new(mode, move |status| {
                    let Some(shared) = weak.upgrade() else {
                        return;
                    };
                    let (lock, wake) = &*shared;
                    let mut queue = lock.lock().unwrap_or_else(|e| e.into_inner());
                    if queue.closed || queue.failure.is_some() {
                        return;
                    }
                    // Statistics cannot block the stdin control thread or displace
                    // a graphics delta. Only the latest unsent status matters.
                    if let Some(Output::Owned(Event::VideoDecodeStatus { status: old })) = queue
                        .frames
                        .iter_mut()
                        .rev()
                        .find(|o| matches!(o, Output::Owned(Event::VideoDecodeStatus { .. })))
                    {
                        if old.request_id <= status.request_id {
                            *old = status;
                        }
                        return;
                    }
                    queue
                        .frames
                        .push_back(Output::Owned(Event::VideoDecodeStatus { status }));
                    drop(queue);
                    wake.notify_all();
                })
            });
            if gpu {
                session.enable_canvas();
            }
        }
        let queue = shared.clone();
        let worker = thread::Builder::new()
            .name("desktop-stdout".into())
            .spawn(move || {
                let mut out = BufWriter::with_capacity(256 * 1024, io::stdout());
                drain(&queue, &mut out, transport);
            })
            .expect("start desktop stdout writer");
        Self(Arc::new(Owner {
            shared,
            stager,
            worker: Some(worker),
        }))
    }

    #[cfg(test)]
    pub(crate) fn inert_for_tests() -> Self {
        Self(Arc::new(Owner {
            shared: Shared::default(),
            stager: FrameStager::default(),
            worker: None,
        }))
    }

    pub(crate) fn pending_frame_depth(&self) -> usize {
        self.0
            .shared
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .depth
    }

    pub(crate) fn stager(&self) -> &FrameStager {
        &self.0.stager
    }

    // Optional versioned JSON events share the binary writer. Never block a
    // decoder on telemetry, or reorder samples across session boundaries.
    #[allow(dead_code)]
    pub(crate) fn try_statistics(&self, line: Vec<u8>) -> bool {
        let (lock, wake) = &*self.0.shared;
        let Ok(mut queue) = lock.try_lock() else {
            return false;
        };
        if queue.closed
            || queue.failure.is_some()
            || queue.frames.len() >= MAX_EVENTS
            || queue
                .frames
                .iter()
                .any(|item| matches!(item, Output::Statistics(_)))
        {
            return false;
        }
        queue.frames.push_back(Output::Statistics(line));
        drop(queue);
        wake.notify_one();
        true
    }

    pub(crate) fn send_staged(&self, frame: StagedFrame) -> Result<(), String> {
        self.enqueue(Output::Staged(frame))
    }

    pub(crate) fn send(&self, event: Event) -> Result<(), String> {
        self.enqueue(Output::Owned(event))
    }

    fn enqueue(&self, event: Output) -> Result<(), String> {
        let (lock, wake) = &*self.0.shared;
        let size = event.pixels();
        let mut retired = Vec::new();
        let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(error) = &q.failure {
                return Err(error.clone());
            }
            // Never move an update across a control barrier or an overlapping delta.
            if event.is_base() {
                while q.frames.back().is_some_and(|old| old.pixels() != 0) {
                    let old = q.frames.pop_back().unwrap();
                    q.bytes -= old.pixels();
                    q.depth -= 1;
                    retired.push(old);
                }
            } else if let Output::Owned(Event::FrameUpdate { update }) = &event
                && let Some(Output::Owned(Event::FrameUpdate { update: previous })) =
                    q.frames.back()
                && size != 0
                && update.draw.is_none()
                && !previous.bytes.is_empty()
                && previous.rect == update.rect
                && previous.size == update.size
                && previous.graphics_epoch == update.graphics_epoch
                && previous.format == update.format
            {
                let old = q.frames.pop_back().unwrap();
                q.bytes -= old.pixels();
                q.depth -= 1;
                retired.push(old);
            }

            // One valid oversize frame may enter an empty queue. Never drop a delta.
            if q.frames.len() < MAX_EVENTS
                && (size == 0 || q.bytes == 0 || q.bytes.saturating_add(size) <= PIXEL_BUDGET)
            {
                break;
            }
            q = wake.wait(q).unwrap_or_else(|e| e.into_inner());
        }
        q.frames.push_back(event);
        q.bytes += size;
        q.depth += usize::from(size > 0);
        drop(q);
        wake.notify_all();
        Ok(())
    }
}

/// Exercise the same startup and ordered writer as a live session without
/// opening a network connection or asking the host for credentials.
pub(crate) fn preview(
    mut backend: oxideterm_remote_desktop::RemoteDesktopFakeBackend,
    reader: &mut impl io::BufRead,
) -> Result<(), String> {
    use oxideterm_remote_desktop::read_request_line;
    let Some(mut first) = read_request_line(reader).map_err(|e| e.to_string())? else {
        return Ok(());
    };
    let writer = SharedEventWriter::stdio(&mut first);
    let mut next = Some(first);
    while let Some(request) = next {
        let close = matches!(request, Request::Close);
        for event in backend.handle_request(request) {
            writer.send(event)?;
        }
        if close {
            break;
        }
        next = read_request_line(reader).map_err(|e| e.to_string())?;
    }
    Ok(())
}

pub(crate) fn send_event(writer: &SharedEventWriter, event: Event) -> Result<(), String> {
    writer.send(event)
}

fn drain(shared: &Shared, out: &mut impl io::Write, mut transport: SharedFrameWriter) {
    let (lock, wake) = &**shared;
    loop {
        let event = {
            let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
            while q.frames.is_empty() && !q.closed {
                q = wake.wait(q).unwrap_or_else(|e| e.into_inner());
            }
            let Some(event) = q.frames.pop_front() else {
                return;
            };
            let size = event.pixels();
            q.bytes -= size;
            q.depth -= usize::from(size > 0);
            event
        };
        wake.notify_all();
        let result = match event {
            Output::Statistics(line) => out
                .write_all(&line)
                .and_then(|_| out.write_all(b"\n"))
                .and_then(|_| out.flush())
                .map_err(Into::into),
            Output::Owned(event) => transport.write_owned(out, event),
            Output::Staged(frame) => transport.write_staged(out, frame),
        };
        if let Err(error) = result {
            let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
            q.failure = Some(format!("desktop event write failed: {error}"));
            q.depth = 0;
            q.bytes = 0;
            let pending = std::mem::take(&mut q.frames);
            drop(q);
            wake.notify_all();
            drop(pending);
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use oxideterm_remote_desktop::{
        RemoteDesktopFrame, RemoteDesktopFrameFormat, RemoteDesktopFrameUpdate, RemoteDesktopRect,
        RemoteDesktopSize,
    };

    use super::Event as RemoteDesktopHelperEvent;
    use super::*;

    fn dirty_update_at(x: u32) -> RemoteDesktopHelperEvent {
        RemoteDesktopHelperEvent::FrameUpdate {
            update: RemoteDesktopFrameUpdate::new(
                RemoteDesktopSize {
                    width: 128,
                    height: 1,
                },
                RemoteDesktopRect::new(x, 0, 1, 1),
                RemoteDesktopFrameFormat::Rgba8,
                vec![x as u8, 0, 0, 0xff],
            ),
        }
    }

    #[test]
    fn control_barrier_preserves_frame_order_and_failed_writes_close_the_queue() {
        let writer = SharedEventWriter::inert_for_tests();
        writer.send(dirty_update_at(3)).unwrap();
        writer.send(Event::CursorHidden).unwrap();
        writer.send(dirty_update_at(5)).unwrap();
        writer.0.shared.0.lock().unwrap().closed = true;
        let mut out = Vec::new();
        drain(&writer.0.shared, &mut out, SharedFrameWriter::default());
        let mut input = out.as_slice();
        for expected in [dirty_update_at(3), Event::CursorHidden, dirty_update_at(5)] {
            assert_eq!(
                oxideterm_remote_desktop::read_event_line(&mut input).unwrap(),
                Some(expected)
            );
        }
        let writer = SharedEventWriter::inert_for_tests();
        writer.send(dirty_update_at(3)).unwrap();
        drain(
            &writer.0.shared,
            &mut &mut [][..],
            SharedFrameWriter::default(),
        );
        assert!(writer.send(dirty_update_at(5)).is_err());
    }

    #[test]
    fn base_frame_supersedes_pending_dirty_queue() {
        let writer = SharedEventWriter::inert_for_tests();
        for index in 0..32 {
            writer
                .send(dirty_update_at((index as u32) * 2))
                .expect("dirty update should enqueue");
        }
        writer
            .send(dirty_update_at(99))
            .expect("dirty update should enqueue despite sparse backlog");

        assert_eq!(writer.pending_frame_depth(), 33);
        let (queue, _) = &*writer.0.shared;
        {
            let queue = queue.lock().unwrap();
            assert_eq!(queue.frames.len(), 33);
            let Some(Output::Owned(RemoteDesktopHelperEvent::FrameUpdate { update })) =
                queue.frames.back()
            else {
                panic!("expected the newest sparse update");
            };
            assert_eq!(update.rect, RemoteDesktopRect::new(99, 0, 1, 1));
            assert_eq!(update.bytes, [99, 0, 0, 0xff]);
        }

        writer
            .send(RemoteDesktopHelperEvent::Frame {
                frame: RemoteDesktopFrame::new(
                    RemoteDesktopSize {
                        width: 1,
                        height: 1,
                    },
                    RemoteDesktopFrameFormat::Rgba8,
                    vec![0, 0, 0, 0xff],
                ),
            })
            .expect("base frame should enqueue");

        let queue = queue.lock().unwrap();
        assert_eq!(queue.frames.len(), 1);
        let Some(Output::Owned(RemoteDesktopHelperEvent::Frame { frame })) = queue.frames.front()
        else {
            panic!("expected the replacement base frame");
        };
        assert_eq!(
            frame.size,
            RemoteDesktopSize {
                width: 1,
                height: 1
            }
        );
        assert_eq!(frame.format, RemoteDesktopFrameFormat::Rgba8);
        assert_eq!(frame.bytes, [0, 0, 0, 0xff]);
    }
}
