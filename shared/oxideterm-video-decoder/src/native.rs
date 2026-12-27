// Copyright (C) 2026 AnalyseDeCircuit
// SPDX-License-Identifier: GPL-3.0-only

use crate::{Backend, Codec, Error, Frame, Output, Picture, bitstream::Parameters};
use std::ffi::c_void;

#[derive(Default)]
#[repr(C)]
struct Locked {
    owner: *mut c_void,
    y: *const u8,
    uv: *const u8,
    y_pitch: usize,
    uv_pitch: usize,
    width: u32,
    height: u32,
    full: u32,
    bt709: u32,
}

unsafe extern "C" {
    fn ot_supported(codec: i32) -> i32;
    fn ot_open(
        codec: i32,
        w: u32,
        h: u32,
        sps: *const u8,
        ns: usize,
        pps: *const u8,
        np: usize,
    ) -> *mut c_void;
    fn ot_submit(session: *mut c_void, data: *const u8, len: usize, frame: *mut Locked) -> i32;
    fn ot_release(frame: *mut Locked);
    fn ot_map(frame: *mut Locked) -> i32;
    fn ot_unmap(frame: *mut Locked);
    fn ot_render(
        target: *mut c_void,
        w: u32,
        h: u32,
        layers: *const crate::canvas::Layer,
        count: usize,
    ) -> i32;
    fn ot_close(session: *mut c_void);
}

pub fn supported(codec: Codec, hardware: bool) -> bool {
    hardware && codec == Codec::H264 && unsafe { ot_supported(1) != 0 }
}

pub struct Decoder(*mut c_void);
// All operations, including release, run on the stream's owning decode thread.
// Never transfer a live COM apartment to a different worker.
impl Decoder {
    pub fn open(
        codec: Codec,
        size: (usize, usize),
        config: &Parameters,
        hardware: bool,
    ) -> Option<Self> {
        if codec != Codec::H264 || !hardware || config.sps.is_empty() || config.pps.is_empty() {
            return None;
        }
        // SAFETY: both parameter sets are borrowed for the duration of setup.
        let p = unsafe {
            ot_open(
                1,
                size.0 as _,
                size.1 as _,
                config.sps.as_ptr(),
                config.sps.len(),
                config.pps.as_ptr(),
                config.pps.len(),
            )
        };
        (!p.is_null()).then(|| Self(p))
    }

    pub fn backend(&self) -> Backend {
        #[cfg(target_os = "macos")]
        return Backend::VideoToolbox;
        #[cfg(windows)]
        return Backend::D3d11;
    }

    pub fn decode(&mut self, packet: &[u8], gpu: bool) -> Result<Output, Error> {
        #[cfg(target_os = "macos")]
        let converted = crate::bitstream::avcc(packet).ok_or(Error::Invalid)?;
        #[cfg(target_os = "macos")]
        let packet = converted.as_slice();
        let mut lock = Locked::default();
        // The returned sample owns its decoder pool reference independently
        // of the stream, even if the user switches modes immediately.
        if unsafe { ot_submit(self.0, packet.as_ptr(), packet.len(), &mut lock) } != 1 {
            return Err(Error::Decode);
        }
        let (w, h) = (lock.width as usize, lock.height as usize);
        if !Frame::valid(w, h) || lock.owner.is_null() {
            return Err(Error::Invalid);
        }
        let image = Image(lock);
        if gpu {
            Ok(Output::Surface(Picture::new(image, w, h)))
        } else {
            image.read().map(Output::Picture)
        }
    }
}

pub(crate) struct Image(Locked);
// SAFETY: the retained sample is immutable. The Windows backend uses
// multithread-protected device contexts, not the decoder's COM apartment.
unsafe impl Send for Image {}
unsafe impl Sync for Image {}
impl Image {
    pub fn handle(&self) -> *mut c_void {
        self.0.owner
    }
    pub fn read(&self) -> Result<Frame, Error> {
        let (w, h) = (self.0.width as usize, self.0.height as usize);
        let mut lock = std::mem::ManuallyDrop::new(Locked {
            owner: self.0.owner,
            width: self.0.width,
            height: self.0.height,
            full: self.0.full,
            bt709: self.0.bt709,
            ..Default::default()
        });
        // SAFETY: each map has independent staging storage/lock state.
        if unsafe { ot_map(&mut *lock) } == 0 {
            return Err(Error::Decode);
        }
        let result = copy_planes(&lock, w, h);
        unsafe {
            ot_unmap(&mut *lock);
        }
        result
    }
}

pub(crate) fn render(
    target: &mut oxideterm_remote_desktop::graphics::DesktopSurface,
    w: u32,
    h: u32,
    layers: &[crate::canvas::Layer],
) -> bool {
    #[cfg(target_os = "macos")]
    let dst = target.pixel_buffer_ptr().cast_mut();
    #[cfg(windows)]
    let dst = target.shared_handle();
    // SAFETY: the target is reserved and the layer owners outlive this synchronous submission.
    unsafe { ot_render(dst, w, h, layers.as_ptr(), layers.len()) == 1 }
}

fn copy_planes(lock: &Locked, w: usize, h: usize) -> Result<Frame, Error> {
    let mut frame = Frame::new(w, h)?;
    let cw = w.div_ceil(2);
    if lock.y.is_null()
        || lock.uv.is_null()
        || lock.y_pitch < w
        || lock.uv_pitch < cw * 2
        || lock.y_pitch > 1 << 20
        || lock.uv_pitch > 1 << 20
    {
        return Err(Error::Invalid);
    }
    for (i, row) in frame.y.chunks_exact_mut(w).enumerate() {
        // SAFETY: native exporters verified the extent and the row pitches.
        unsafe {
            std::ptr::copy_nonoverlapping(lock.y.add(i * lock.y_pitch), row.as_mut_ptr(), w);
        }
    }
    for i in 0..h.div_ceil(2) {
        let row = unsafe { std::slice::from_raw_parts(lock.uv.add(i * lock.uv_pitch), cw * 2) };
        for (col, uv) in row.chunks_exact(2).enumerate() {
            frame.u[i * cw + col] = uv[0];
            frame.v[i * cw + col] = uv[1];
        }
    }
    frame.full = lock.full != 0;
    frame.bt709 = lock.bt709 != 0;
    Ok(frame)
}

impl Drop for Locked {
    fn drop(&mut self) {
        if !self.owner.is_null() {
            unsafe {
                ot_release(self);
            }
        }
    }
}
impl Drop for Decoder {
    fn drop(&mut self) {
        unsafe {
            ot_close(self.0);
        }
    }
}
