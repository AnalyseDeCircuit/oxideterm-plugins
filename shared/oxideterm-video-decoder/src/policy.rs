// Copyright (C) 2026 AnalyseDeCircuit
// SPDX-License-Identifier: GPL-3.0-only

use crate::{Backend, Codec, Mode, State, Status};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

#[derive(Clone)]
pub struct Session(Arc<Shared>);
struct Shared {
    canvas: std::sync::atomic::AtomicBool,
    data: Mutex<Ledger>,
    publish: Box<dyn Fn(Status) + Send + Sync>,
}
#[derive(Default)]
struct Ledger {
    status: Status,
    next: u64,
    streams: BTreeMap<u64, (Codec, Backend, State)>,
    last: Option<Instant>,
    resources: usize,
    pixels: usize,
}

impl Ledger {
    fn summarize(&mut self) {
        let s = &mut self.status;
        s.backend = Backend::Idle;
        s.state = State::Idle;
        s.codec = None;
        let mut mixed = false;
        for &(codec, backend, state) in self.streams.values() {
            if s.backend == Backend::Idle {
                s.backend = backend;
            } else if s.backend != backend && backend != Backend::Idle {
                s.backend = Backend::Mixed;
            }
            if s.codec.is_some_and(|prev| prev != codec) {
                mixed = true;
            }
            s.codec = Some(codec);
            if matches!(s.state, State::Idle | State::Active) || state == State::WaitingForKeyframe
            {
                s.state = state;
            }
        }
        if mixed {
            s.codec = None;
        }
    }
}

impl Session {
    pub fn new(mode: Mode, publish: impl Fn(Status) + Send + Sync + 'static) -> Self {
        let mut data = Ledger::default();
        data.status.preference = mode;
        Self(Arc::new(Shared {
            canvas: Default::default(),
            data: Mutex::new(data),
            publish: Box::new(publish),
        }))
    }

    pub fn enable_canvas(&self) {
        self.0
            .canvas
            .store(true, std::sync::atomic::Ordering::Release);
    }

    pub fn canvas_enabled(&self) -> bool {
        self.0.canvas.load(std::sync::atomic::Ordering::Acquire)
    }

    fn change(&self, force: bool, edit: impl FnOnce(&mut Ledger)) {
        let status = {
            let mut data = self.0.data.lock().unwrap_or_else(|e| e.into_inner());
            let prev = data.status;
            edit(&mut data);
            data.summarize();
            let s = data.status;
            if !force
                && s.backend == prev.backend
                && s.state == prev.state
                && s.codec == prev.codec
                && data
                    .last
                    .is_some_and(|last| last.elapsed() < Duration::from_secs(1))
            {
                return;
            }
            data.last = Some(Instant::now());
            s
        };
        (self.0.publish)(status);
    }

    pub fn set(&self, request: u64, mode: Mode) {
        self.change(true, |data| {
            if request <= data.status.request_id {
                return;
            }
            data.status.request_id = request;
            data.status.preference = mode;
            for (_, backend, state) in data.streams.values_mut() {
                *state = if mode == Mode::Software && *backend == Backend::Software {
                    State::Active
                } else {
                    State::WaitingForKeyframe
                };
            }
        });
    }

    pub fn mode(&self) -> (u64, Mode) {
        let s = self.0.data.lock().unwrap_or_else(|e| e.into_inner()).status;
        (s.request_id, s.preference)
    }

    pub(crate) fn register(&self, codec: Codec) -> Track {
        let mut data = self.0.data.lock().unwrap_or_else(|e| e.into_inner());
        data.next += 1;
        Track {
            session: self.clone(),
            id: data.next,
            codec,
        }
    }

    pub(crate) fn reserve(&self, pixels: usize) -> Option<Permit> {
        let mut data = self.0.data.lock().ok()?;
        // Bound driver sessions independently of VNC's rectangle-context cap.
        if data.resources >= 4 || data.pixels.checked_add(pixels)? > 33_554_432 {
            return None;
        }
        data.resources += 1;
        data.pixels += pixels;
        Some(Permit(self.clone(), pixels))
    }
}

pub(crate) struct Permit(Session, usize);
impl Drop for Permit {
    fn drop(&mut self) {
        let mut data = self.0.0.data.lock().unwrap_or_else(|e| e.into_inner());
        data.resources -= 1;
        data.pixels -= self.1;
    }
}

pub(crate) struct Track {
    pub session: Session,
    id: u64,
    pub codec: Codec,
}
impl Track {
    pub fn software_frame(&self) {
        self.session.change(false, |data| {
            data.status.software_frames += 1;
        });
    }
    pub fn report(
        &self,
        request: u64,
        backend: Backend,
        state: State,
        frame: bool,
        fallback: bool,
    ) {
        self.session.change(false, |data| {
            if data.status.request_id != request {
                return;
            }
            let status = &mut data.status;
            if frame {
                if backend == Backend::Software {
                    status.software_frames += 1;
                } else {
                    status.hardware_frames += 1;
                }
            }
            if fallback {
                status.fallbacks += 1;
            }
            data.streams.insert(self.id, (self.codec, backend, state));
        });
    }
}
impl Drop for Track {
    fn drop(&mut self) {
        self.session.change(false, |data| {
            data.streams.remove(&self.id);
        });
    }
}
