// Copyright (C) 2026 AnalyseDeCircuit
// SPDX-License-Identifier: GPL-3.0-only

//! Optional GStreamer ABI. There is deliberately no link attribute, pkg-config
//! probe, or gst-sys dependency in a helper. Handles outlive every pipeline.
use crate::{Backend, Codec, Error, Frame, bitstream::Parameters};
use libloading::Library;
use std::{
    ffi::{CString, c_char, c_void},
    ptr::null_mut,
    sync::OnceLock,
};

type Ptr = *mut c_void;
// Stable public prefix of GstVideoMeta, including GstMeta at offset zero.
#[repr(C)]
struct VideoMeta {
    flags: u32,
    info: Ptr,
    buffer: Ptr,
    frame_flags: u32,
    format: i32,
    id: i32,
    width: u32,
    height: u32,
    planes: u32,
    offset: [usize; 4],
    stride: [i32; 4],
}

struct Libraries {
    core: Library,
    app: Library,
    video: Library,
    glib: Library,
}

macro_rules! api {
    ($($lib:ident.$field:ident: $ty:ty),+ $(,)?)=>{
        struct Api { _libs: Libraries, $($field:$ty,)+ }
        impl Api {
            unsafe fn load()->Option<Self>{
                // SONAMEs are constants. Only fixed element names are passed to
                // the parser, never server data, paths or profile strings.
                unsafe {
                    let libs = Libraries {
                        core: Library::new("libgstreamer-1.0.so.0").ok()?,
                        app: Library::new("libgstapp-1.0.so.0").ok()?,
                        video: Library::new("libgstvideo-1.0.so.0").ok()?,
                        glib: Library::new("libglib-2.0.so.0").ok()?,
                    };
                    let api=Self {
                        $($field: *libs.$lib.get::<$ty>(concat!(stringify!($field),"\0").as_bytes()).ok()?,)+
                        _libs: libs,
                    };
                    if (api.gst_init_check)(null_mut(),null_mut(),null_mut())==0 {return None;}
                    Some(api)
                }
            }
        }
    };
}
api! {
    core.gst_init_check:unsafe extern "C" fn(*mut i32,*mut *mut *mut c_char,*mut Ptr)->i32,
    core.gst_element_factory_find:unsafe extern "C" fn(*const c_char)->Ptr,
    core.gst_object_unref:unsafe extern "C" fn(Ptr),
    core.gst_parse_launch:unsafe extern "C" fn(*const c_char,*mut Ptr)->Ptr,
    core.gst_bin_get_by_name:unsafe extern "C" fn(Ptr,*const c_char)->Ptr,
    core.gst_element_set_state:unsafe extern "C" fn(Ptr,i32)->i32,
    core.gst_buffer_new_allocate:unsafe extern "C" fn(Ptr,usize,Ptr)->Ptr,
    core.gst_buffer_n_memory:unsafe extern "C" fn(Ptr)->u32,
    core.gst_buffer_peek_memory:unsafe extern "C" fn(Ptr,u32)->Ptr,
    core.gst_memory_get_sizes:unsafe extern "C" fn(Ptr,*mut usize,*mut usize)->usize,
    core.gst_buffer_fill:unsafe extern "C" fn(Ptr,usize,*const u8,usize)->usize,
    core.gst_buffer_extract:unsafe extern "C" fn(Ptr,usize,*mut u8,usize)->usize,
    core.gst_mini_object_unref:unsafe extern "C" fn(Ptr),
    core.gst_sample_get_caps:unsafe extern "C" fn(Ptr)->Ptr,
    core.gst_sample_get_buffer:unsafe extern "C" fn(Ptr)->Ptr,
    core.gst_caps_get_structure:unsafe extern "C" fn(Ptr,u32)->Ptr,
    core.gst_structure_get_int:unsafe extern "C" fn(Ptr,*const c_char,*mut i32)->i32,
    core.gst_structure_get_string:unsafe extern "C" fn(Ptr,*const c_char)->*const c_char,
    app.gst_app_src_push_buffer:unsafe extern "C" fn(Ptr,Ptr)->i32,
    app.gst_app_sink_try_pull_sample:unsafe extern "C" fn(Ptr,u64)->Ptr,
    video.gst_buffer_get_video_meta:unsafe extern "C" fn(Ptr)->*const VideoMeta,
    glib.g_error_free:unsafe extern "C" fn(Ptr),
}
fn api() -> Option<&'static Api> {
    static API: OnceLock<Option<Api>> = OnceLock::new();
    API.get_or_init(|| unsafe { Api::load() }).as_ref()
}

fn choices(codec: Codec, hw: bool) -> &'static [(&'static str, Backend)] {
    use Backend::*;
    match (codec, hw) {
        (Codec::H264, true) => &[
            ("vah264dec", Vaapi),
            ("nvh264dec", Nvdec),
            ("v4l2slh264dec", V4l2),
            ("v4l2h264dec", V4l2),
        ],
        (Codec::Vp8, true) => &[
            ("vavp8dec", Vaapi),
            ("nvvp8dec", Nvdec),
            ("v4l2slvp8dec", V4l2),
        ],
        (Codec::Vp9, true) => &[
            ("vavp9dec", Vaapi),
            ("nvvp9dec", Nvdec),
            ("v4l2slvp9dec", V4l2),
        ],
        (Codec::Mjpeg, true) => &[
            ("vajpegdec", Vaapi),
            ("nvjpegdec", Nvdec),
            ("v4l2jpegdec", V4l2),
        ],
        (Codec::H264, false) => &[("avdec_h264", Software), ("openh264dec", Software)],
        (Codec::Vp8, false) => &[("vp8dec", Software)],
        (Codec::Vp9, false) => &[("vp9dec", Software)],
        _ => &[],
    }
}

fn available(api: &Api, name: &str) -> bool {
    let name = CString::new(name).unwrap();
    unsafe {
        let factory = (api.gst_element_factory_find)(name.as_ptr());
        if factory.is_null() {
            return false;
        }
        (api.gst_object_unref)(factory);
    }
    true
}

pub fn supported(codec: Codec, hw: bool) -> bool {
    let Some(api) = api() else {
        return false;
    };
    ["appsrc", "appsink", "videoconvert"]
        .into_iter()
        .all(|s| available(api, s))
        && (codec != Codec::H264 || available(api, "h264parse"))
        && choices(codec, hw)
            .iter()
            .any(|(name, _)| available(api, name))
}

pub struct Decoder {
    api: &'static Api,
    pipeline: Ptr,
    src: Ptr,
    sink: Ptr,
    backend: Backend,
}
impl Decoder {
    pub fn open(codec: Codec, _size: (usize, usize), _: &Parameters, hw: bool) -> Option<Self> {
        let api = api()?;
        let caps = match codec {
            Codec::H264 => "video/x-h264,stream-format=byte-stream,alignment=au ! h264parse",
            Codec::Mjpeg => "image/jpeg",
            Codec::Vp8 => "video/x-vp8",
            Codec::Vp9 => "video/x-vp9",
            _ => return None,
        };
        for &(name, backend) in choices(codec, hw) {
            if !available(api, name) {
                continue;
            }
            // Prefer a linear DMABuf if the decoder can export one, but never
            // force a download/upload or require the optional allocator ABI.
            let output = if hw && dma_api().is_some() {
                "video/x-raw(memory:DMABuf),format=NV12;video/x-raw,format=(string){NV12,I420}"
            } else {
                "videoconvert ! video/x-raw,format=I420"
            };
            let text=CString::new(format!("appsrc name=src is-live=true format=time do-timestamp=true ! {caps} ! {name} ! {output} ! appsink name=sink max-buffers=1 sync=false async=false")).ok()?;
            // SAFETY: parse errors can leave partial graphs. Do not run one
            // unless it has the requested decoder and both named endpoints.
            unsafe {
                let mut error = null_mut();
                let pipeline = (api.gst_parse_launch)(text.as_ptr(), &mut error);
                if !error.is_null() {
                    (api.g_error_free)(error);
                    if !pipeline.is_null() {
                        (api.gst_object_unref)(pipeline);
                    }
                    continue;
                }
                if pipeline.is_null() {
                    continue;
                }
                let src = (api.gst_bin_get_by_name)(pipeline, c"src".as_ptr());
                let sink = (api.gst_bin_get_by_name)(pipeline, c"sink".as_ptr());
                let d = Self {
                    api,
                    pipeline,
                    src,
                    sink,
                    backend,
                };
                if !src.is_null()
                    && !sink.is_null()
                    && (api.gst_element_set_state)(pipeline, 4) != 0
                {
                    return Some(d);
                }
            }
        }
        None
    }
    pub fn backend(&self) -> Backend {
        self.backend
    }
    pub fn decode(&mut self, packet: &[u8], gpu: bool) -> Result<crate::Output, Error> {
        let api = self.api;
        unsafe {
            let buffer = (api.gst_buffer_new_allocate)(null_mut(), packet.len(), null_mut());
            if buffer.is_null() {
                return Err(Error::Decode);
            }
            if (api.gst_buffer_fill)(buffer, 0, packet.as_ptr(), packet.len()) != packet.len() {
                (api.gst_mini_object_unref)(buffer);
                return Err(Error::Decode);
            }
            // push_buffer always consumes its reference. One input is in flight;
            // a timeout retires the pipeline, never pairing stale output with
            // another RDP view or a newer SPICE timestamp.
            if (api.gst_app_src_push_buffer)(self.src, buffer) != 0 {
                return Err(Error::Decode);
            }
            let sample = (api.gst_app_sink_try_pull_sample)(self.sink, 150_000_000);
            if sample.is_null() {
                return Err(Error::Decode);
            }
            let mut image = Image {
                api,
                sample,
                dma: Default::default(),
            };
            if gpu && let Some(info) = image.export() {
                image.dma = info;
                return Ok(crate::Output::Surface(crate::Picture::new(
                    image,
                    info.width as _,
                    info.height as _,
                )));
            }
            image.read().map(crate::Output::Picture)
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Dma {
    fd: i32,
    width: i32,
    height: i32,
    offsets: [i32; 2],
    pitch: [i32; 2],
    full: i32,
    hd: i32,
}
pub(crate) struct Image {
    api: &'static Api,
    sample: Ptr,
    dma: Dma,
}
// SAFETY: the immutable GstSample retains all borrowed fds and memory.
unsafe impl Send for Image {}
unsafe impl Sync for Image {}
impl Drop for Image {
    fn drop(&mut self) {
        unsafe { (self.api.gst_mini_object_unref)(self.sample) }
    }
}
struct Alloc {
    _lib: Library,
    is_dma: unsafe extern "C" fn(Ptr) -> i32,
    fd: unsafe extern "C" fn(Ptr) -> i32,
}
fn dma_api() -> Option<&'static Alloc> {
    static ALLOC: OnceLock<Option<Alloc>> = OnceLock::new();
    ALLOC
        .get_or_init(|| unsafe {
            let l = Library::new("libgstallocators-1.0.so.0").ok()?;
            Some(Alloc {
                is_dma: *l.get(b"gst_is_dmabuf_memory\0").ok()?,
                fd: *l.get(b"gst_dmabuf_memory_get_fd\0").ok()?,
                _lib: l,
            })
        })
        .as_ref()
}
pub(crate) fn render(
    target: &mut oxideterm_remote_desktop::graphics::DesktopSurface,
    w: u32,
    h: u32,
    layers: &[crate::canvas::Layer],
) -> bool {
    use std::os::fd::AsRawFd;
    unsafe extern "C" {
        fn ot_render(
            target: Ptr,
            w: u32,
            h: u32,
            layers: *const crate::canvas::Layer,
            count: usize,
        ) -> i32;
    }
    let (fd, _, tw, th) = target.dma_buf();
    (tw, th) == (w, h)
        && unsafe {
            ot_render(
                fd.as_raw_fd() as usize as Ptr,
                w,
                h,
                layers.as_ptr(),
                layers.len(),
            ) == 1
        }
}
impl Image {
    pub fn handle(&self) -> Ptr {
        std::ptr::from_ref(&self.dma).cast_mut().cast()
    }
    fn export(&self) -> Option<Dma> {
        let a = self.api;
        let api = dma_api()?;
        unsafe {
            let buf = (a.gst_sample_get_buffer)(self.sample);
            let caps = (a.gst_sample_get_caps)(self.sample);
            if buf.is_null() || caps.is_null() || (a.gst_buffer_n_memory)(buf) != 1 {
                return None;
            }
            let spec = (a.gst_caps_get_structure)(caps, 0);
            if spec.is_null() {
                return None;
            }
            let fmt = (a.gst_structure_get_string)(spec, c"format".as_ptr());
            if fmt.is_null() || std::ffi::CStr::from_ptr(fmt) != c"NV12" {
                return None;
            }
            let mem = (a.gst_buffer_peek_memory)(buf, 0);
            let m = (a.gst_buffer_get_video_meta)(buf).as_ref()?;
            let (mut width, mut height) = (0i32, 0i32);
            if (a.gst_structure_get_int)(spec, c"width".as_ptr(), &mut width) == 0
                || (a.gst_structure_get_int)(spec, c"height".as_ptr(), &mut height) == 0
                || (width as u32, height as u32) != (m.width, m.height)
                || m.planes != 2
                || !Frame::valid(m.width as _, m.height as _)
                || mem.is_null()
                || (api.is_dma)(mem) == 0
            {
                return None;
            }
            let mut offset = 0;
            let len = (a.gst_memory_get_sizes)(mem, &mut offset, null_mut());
            let mut info = Dma {
                fd: (api.fd)(mem),
                width: m.width as _,
                height: m.height as _,
                ..Default::default()
            };
            if info.fd < 0 {
                return None;
            }
            for i in 0..2 {
                let pitch = usize::try_from(m.stride[i]).ok()?;
                let rows = if i == 0 {
                    m.height
                } else {
                    m.height.div_ceil(2)
                };
                if pitch < (m.width as usize).next_multiple_of(2)
                    || m.offset[i].checked_add(rows as usize * pitch)? > len
                {
                    return None;
                }
                info.offsets[i] = offset.checked_add(m.offset[i])?.try_into().ok()?;
                info.pitch[i] = m.stride[i];
            }
            let c = (a.gst_structure_get_string)(spec, c"colorimetry".as_ptr());
            if !c.is_null() {
                let s = std::ffi::CStr::from_ptr(c).to_bytes();
                info.full = i32::from(s.starts_with(b"1:"));
                info.hd =
                    i32::from(s == b"bt709" || s.starts_with(b"1:3:") || s.starts_with(b"2:3:"));
            }
            Some(info)
        }
    }

    pub fn read(&self) -> Result<Frame, Error> {
        let sample = self.sample;
        let a = self.api;
        // SAFETY: the sample owns its caps, buffer and optional meta until
        // gst_mini_object_unref. gst_buffer_extract checks every byte range.
        unsafe {
            let caps = (a.gst_sample_get_caps)(sample);
            let buf = (a.gst_sample_get_buffer)(sample);
            if caps.is_null() || buf.is_null() {
                return Err(Error::Invalid);
            }
            let spec = (a.gst_caps_get_structure)(caps, 0);
            let (mut w, mut h) = (0, 0);
            if spec.is_null()
                || (a.gst_structure_get_int)(spec, c"width".as_ptr(), &mut w) == 0
                || (a.gst_structure_get_int)(spec, c"height".as_ptr(), &mut h) == 0
            {
                return Err(Error::Invalid);
            }
            let (w, h) = (w as usize, h as usize);
            let mut out = Frame::new(w, h)?;
            let color = (a.gst_structure_get_string)(spec, c"colorimetry".as_ptr());
            if !color.is_null() {
                let s = std::ffi::CStr::from_ptr(color).to_bytes();
                out.full = s.starts_with(b"1:");
                out.bt709 = s == b"bt709" || s.starts_with(b"1:3:") || s.starts_with(b"2:3:");
            }
            let cw = w.div_ceil(2);
            let fmt = (a.gst_structure_get_string)(spec, c"format".as_ptr());
            let nv12 = !fmt.is_null() && std::ffi::CStr::from_ptr(fmt) == c"NV12";
            let ys = w.next_multiple_of(4);
            let cs = cw.next_multiple_of(4);
            let ylen = ys * h.next_multiple_of(2);
            let mut offsets = [0, ylen, ylen + cs * h.div_ceil(2), 0];
            let mut strides = [ys as i32, cs as i32, cs as i32, 0];
            if let Some(meta) = (a.gst_buffer_get_video_meta)(buf).as_ref() {
                if meta.planes != (if nv12 { 2 } else { 3 })
                    || meta.width as usize != w
                    || meta.height as usize != h
                {
                    return Err(Error::Invalid);
                }
                offsets = meta.offset;
                strides = meta.stride;
            } else if nv12 {
                strides[1] = ys as i32;
            }
            if nv12 {
                let mut row = vec![0; cw * 2];
                for (i, (u, v)) in out
                    .u
                    .chunks_exact_mut(cw)
                    .zip(out.v.chunks_exact_mut(cw))
                    .enumerate()
                {
                    let pitch = usize::try_from(strides[1]).map_err(|_| Error::Invalid)?;
                    let offset = offsets[1].checked_add(i * pitch).ok_or(Error::Invalid)?;
                    if pitch < row.len()
                        || (a.gst_buffer_extract)(buf, offset, row.as_mut_ptr(), row.len())
                            != row.len()
                    {
                        return Err(Error::Decode);
                    }
                    for (x, p) in row.chunks_exact(2).enumerate() {
                        u[x] = p[0];
                        v[x] = p[1];
                    }
                }
            }
            for (i, (dst, width)) in [(&mut out.y, w), (&mut out.u, cw), (&mut out.v, cw)]
                .into_iter()
                .enumerate()
            {
                if nv12 && i > 0 {
                    break;
                }
                let stride = usize::try_from(strides[i]).map_err(|_| Error::Invalid)?;
                if stride < width {
                    return Err(Error::Invalid);
                }
                let step = if stride == width { dst.len() } else { width };
                for (row, chunk) in dst.chunks_mut(step).enumerate() {
                    let offset = offsets[i].checked_add(row * stride).ok_or(Error::Invalid)?;
                    if (a.gst_buffer_extract)(buf, offset, chunk.as_mut_ptr(), chunk.len())
                        != chunk.len()
                    {
                        return Err(Error::Invalid);
                    }
                }
            }
            Ok(out)
        }
    }
}
impl Drop for Decoder {
    fn drop(&mut self) {
        unsafe {
            (self.api.gst_element_set_state)(self.pipeline, 1);
            for obj in [self.src, self.sink, self.pipeline] {
                if !obj.is_null() {
                    (self.api.gst_object_unref)(obj);
                }
            }
        }
    }
}
