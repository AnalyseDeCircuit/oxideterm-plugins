// Copyright (C) 2026 AnalyseDeCircuit
// SPDX-License-Identifier: GPL-3.0-only

use oxideterm_remote_desktop::{RemoteDesktopHelperEvent as Event, write_event_line};
use std::{
    collections::VecDeque,
    io::{self, BufWriter},
    sync::{Arc, Condvar, Mutex},
    thread,
};

const MAX_EVENTS: usize = 128;
pub(crate) const PIXEL_BUDGET: usize = 64 * 1024 * 1024;

pub(crate) fn pixels(event: &Event) -> usize {
    match event {
        Event::Frame { frame } => frame.bytes.len(),
        Event::FrameUpdate { update } => update.bytes.len(),
        Event::FrameUpdateBatch { batch } => batch.byte_len(),
        _ => 0,
    }
}

#[derive(Default)]
struct Queue {
    frames: VecDeque<Event>,
    bytes: usize,
    depth: usize,
    closed: bool,
    failure: Option<String>,
}

type Shared = Arc<(Mutex<Queue>, Condvar)>;

struct Owner {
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
    pub(crate) fn stdio() -> Self {
        let shared = Shared::default();
        let queue = shared.clone();
        let worker = thread::Builder::new()
            .name("desktop-stdout".into())
            .spawn(move || {
                let mut out = BufWriter::with_capacity(256 * 1024, io::stdout());
                drain(&queue, &mut out);
            })
            .expect("start desktop stdout writer");
        Self(Arc::new(Owner {
            shared,
            worker: Some(worker),
        }))
    }

    #[cfg(test)]
    pub(crate) fn inert_for_tests() -> Self {
        Self(Arc::new(Owner {
            shared: Shared::default(),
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

    pub(crate) fn send(&self, event: Event) -> Result<(), String> {
        let (lock, wake) = &*self.0.shared;
        let size = pixels(&event);
        let mut retired = Vec::new();
        let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(error) = &q.failure {
                return Err(error.clone());
            }
            // Never move an update across a control barrier or an overlapping delta.
            if matches!(event, Event::Frame { .. }) {
                while q.frames.back().is_some_and(|old| pixels(old) != 0) {
                    let old = q.frames.pop_back().unwrap();
                    q.bytes -= pixels(&old);
                    q.depth -= 1;
                    retired.push(old);
                }
            } else if let Event::FrameUpdate { update } = &event
                && let Some(Event::FrameUpdate { update: previous }) = q.frames.back()
                && size != 0
                && !previous.bytes.is_empty()
                && previous.rect == update.rect
                && previous.size == update.size
                && previous.graphics_epoch == update.graphics_epoch
                && previous.format == update.format
            {
                let old = q.frames.pop_back().unwrap();
                q.bytes -= pixels(&old);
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

pub(crate) fn send_event(writer: &SharedEventWriter, event: Event) -> Result<(), String> {
    writer.send(event)
}

fn drain(shared: &Shared, out: &mut impl io::Write) {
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
            let size = pixels(&event);
            q.bytes -= size;
            q.depth -= usize::from(size > 0);
            event
        };
        wake.notify_all();
        if let Err(error) = write_event_line(out, &event) {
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
        drain(&writer.0.shared, &mut out);
        let mut input = out.as_slice();
        for expected in [dirty_update_at(3), Event::CursorHidden, dirty_update_at(5)] {
            assert_eq!(
                oxideterm_remote_desktop::read_event_line(&mut input).unwrap(),
                Some(expected)
            );
        }
        let writer = SharedEventWriter::inert_for_tests();
        writer.send(dirty_update_at(3)).unwrap();
        drain(&writer.0.shared, &mut &mut [][..]);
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
            let Some(RemoteDesktopHelperEvent::FrameUpdate { update }) = queue.frames.back() else {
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
        let Some(RemoteDesktopHelperEvent::Frame { frame }) = queue.frames.front() else {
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
