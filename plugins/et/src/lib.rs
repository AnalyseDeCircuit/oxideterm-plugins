// Copyright (C) 2026 AnalyseDeCircuit
// SPDX-License-Identifier: GPL-3.0-only

//! Standalone Eternal Terminal v6 helper engine for the OxideTerm marketplace plugin.

mod backed;
mod client;
pub mod crypto;
mod forwarding;
pub mod proto;
pub mod tunnels;
pub mod wire;

pub use backed::{BackedReader, BackedWriter};
pub use client::{EtClient, EtClientError};
pub use forwarding::PortForwardManager;
pub use tunnels::{EtTunnelEndpoint, EtTunnelError, EtTunnelSpec};
pub use wire::{
    EtConnectionState, EtCredentialError, EtIpFamily, EtSessionCredentials, EtShutdownOutcome,
    EtTunnelState,
};
