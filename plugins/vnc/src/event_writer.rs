// Copyright (C) 2026 AnalyseDeCircuit
// SPDX-License-Identifier: GPL-3.0-only

use std::{
    collections::VecDeque,
    io,
    sync::{Arc, Condvar, Mutex},
    thread,
};

use oxideterm_remote_desktop::{
    REMOTE_DESKTOP_MAX_FRAME_UPDATE_BATCH_REGIONS, RemoteDesktopHelperEvent, write_event_line,
};

const VNC_STDOUT_BUFFER_CAPACITY: usize = 256 * 1024;

#[derive(Clone)]
pub(crate) struct SharedEventWriter {
    stdout: Arc<Mutex<io::BufWriter<io::Stdout>>>,
    queue: Arc<(Mutex<EventWriterQueue>, Condvar)>,
}

#[derive(Default)]
struct EventWriterQueue {
    frames: VecDeque<RemoteDesktopHelperEvent>,
}

impl SharedEventWriter {
    pub(crate) fn stdio() -> Self {
        let writer = Self {
            stdout: Arc::new(Mutex::new(io::BufWriter::with_capacity(
                VNC_STDOUT_BUFFER_CAPACITY,
                io::stdout(),
            ))),
            queue: Arc::new((Mutex::new(EventWriterQueue::default()), Condvar::new())),
        };
        writer.start_stdout_thread();
        writer
    }

    #[cfg(test)]
    pub(crate) fn inert_for_tests() -> Self {
        Self {
            stdout: Arc::new(Mutex::new(io::BufWriter::with_capacity(
                VNC_STDOUT_BUFFER_CAPACITY,
                io::stdout(),
            ))),
            queue: Arc::new((Mutex::new(EventWriterQueue::default()), Condvar::new())),
        }
    }

    pub(crate) fn pending_frame_depth(&self) -> usize {
        self.queue
            .0
            .lock()
            .map(|queue| queue.frames.len())
            .unwrap_or(0)
    }

    pub(crate) fn send(&self, event: RemoteDesktopHelperEvent) -> Result<(), String> {
        let (queue, wake) = &*self.queue;
        let mut queue = queue
            .lock()
            .map_err(|_| "VNC event queue lock is poisoned.".to_string())?;
        if is_frame_event(&event) {
            push_frame_event(&mut queue, event);
            wake.notify_one();
            return Ok(());
        }
        let pending_frames = queue.frames.drain(..).collect::<Vec<_>>();
        drop(queue);

        // Control events are written synchronously so failures and disconnects
        // are not lost if the helper exits immediately after reporting them.
        let mut stdout = self
            .stdout
            .lock()
            .map_err(|_| "VNC stdout writer lock is poisoned.".to_string())?;
        for frame in pending_frames {
            write_event_line(&mut *stdout, &frame)
                .map_err(|error| format!("VNC event write failed: {error}"))?;
        }
        write_event_line(&mut *stdout, &event)
            .map_err(|error| format!("VNC event write failed: {error}"))?;
        Ok(())
    }

    fn start_stdout_thread(&self) {
        let queue = self.queue.clone();
        let stdout = self.stdout.clone();
        thread::Builder::new()
            .name("oxideterm-vnc-event-writer".to_string())
            .spawn(move || {
                while let Some(event) = next_frame_for_stdout(&queue) {
                    let Ok(mut stdout) = stdout.lock() else {
                        break;
                    };
                    if write_event_line(&mut *stdout, &event).is_err() {
                        break;
                    }
                }
            })
            .expect("failed to start VNC event writer");
    }
}

fn next_frame_for_stdout(
    queue: &Arc<(Mutex<EventWriterQueue>, Condvar)>,
) -> Option<RemoteDesktopHelperEvent> {
    let (queue_lock, wake) = &**queue;
    let mut queue = queue_lock.lock().ok()?;
    loop {
        if queue.frames.is_empty() {
            queue = wake.wait(queue).ok()?;
            continue;
        }
        if let Some(frame) = queue.frames.pop_front() {
            return Some(frame);
        }
    }
}

fn is_frame_event(event: &RemoteDesktopHelperEvent) -> bool {
    matches!(
        event,
        RemoteDesktopHelperEvent::Frame { .. }
            | RemoteDesktopHelperEvent::FrameUpdate { .. }
            | RemoteDesktopHelperEvent::FrameUpdateBatch { .. }
    )
}

fn push_frame_event(queue: &mut EventWriterQueue, event: RemoteDesktopHelperEvent) {
    if matches!(event, RemoteDesktopHelperEvent::Frame { .. }) {
        queue.frames.clear();
        queue.frames.push_back(event);
        return;
    }

    if let Some(existing) = queue.frames.back_mut() {
        if let Some(incoming) = merge_frame_event(existing, event) {
            queue.frames.push_back(incoming);
        }
    } else {
        queue.frames.push_back(event);
    }
}

fn merge_frame_event(
    existing: &mut RemoteDesktopHelperEvent,
    incoming: RemoteDesktopHelperEvent,
) -> Option<RemoteDesktopHelperEvent> {
    match existing {
        RemoteDesktopHelperEvent::Frame { frame } => match incoming {
            RemoteDesktopHelperEvent::FrameUpdate { update } => {
                if !frame.apply_update(&update) {
                    return Some(RemoteDesktopHelperEvent::FrameUpdate { update });
                }
            }
            RemoteDesktopHelperEvent::FrameUpdateBatch { batch } => {
                if !frame.apply_update_batch(&batch) {
                    return Some(RemoteDesktopHelperEvent::FrameUpdateBatch { batch });
                }
            }
            incoming => {
                *existing = incoming;
            }
        },
        RemoteDesktopHelperEvent::FrameUpdate { update } => match incoming {
            RemoteDesktopHelperEvent::FrameUpdate {
                update: incoming_update,
            } => {
                if !update.merge(&incoming_update) {
                    return Some(RemoteDesktopHelperEvent::FrameUpdate {
                        update: incoming_update,
                    });
                }
            }
            incoming @ RemoteDesktopHelperEvent::FrameUpdateBatch { .. } => {
                return Some(incoming);
            }
            incoming => {
                *existing = incoming;
            }
        },
        RemoteDesktopHelperEvent::FrameUpdateBatch { batch } => match incoming {
            RemoteDesktopHelperEvent::FrameUpdateBatch {
                batch: incoming_batch,
            } => {
                if let Err(incoming_batch) = batch.merge(
                    incoming_batch,
                    REMOTE_DESKTOP_MAX_FRAME_UPDATE_BATCH_REGIONS,
                ) {
                    return Some(RemoteDesktopHelperEvent::FrameUpdateBatch {
                        batch: incoming_batch,
                    });
                }
            }
            incoming => return Some(incoming),
        },
        slot => {
            *slot = incoming;
        }
    }
    None
}
