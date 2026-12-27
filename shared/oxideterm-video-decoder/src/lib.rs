// Copyright (C) 2026 AnalyseDeCircuit
// SPDX-License-Identifier: GPL-3.0-only

//! Decoder policy, stream ownership and platform backends for helper processes.
//! No renderer, settings or application dependency is allowed here.
mod bitstream;
mod canvas;
pub use canvas::{Canvas, Picture};
mod frame;
#[cfg(target_os = "linux")]
#[path = "linux.rs"]
mod platform;
#[cfg(any(target_os = "macos", windows))]
#[path = "native.rs"]
mod platform;
mod policy;
mod stream;

pub use frame::Frame;
pub use oxideterm_remote_desktop::{
    VideoCodec as Codec, VideoDecodeBackend as Backend, VideoDecodePreference as Mode,
    VideoDecodeState as State, VideoDecodeStatus as Status,
};
pub use policy::Session;
pub use stream::Stream;

#[derive(Debug, Clone, Copy)]
pub enum Error {
    Invalid,
    Unavailable,
    Decode,
    AwaitingKeyframe,
}

pub enum Output {
    Surface(Picture),
    Picture(Frame),
    // A protocol-specific decoder (notably SPICE MJPEG) owns this packet.
    ProtocolSoftware,
    Pending,
}

#[cfg(test)]
mod tests;
