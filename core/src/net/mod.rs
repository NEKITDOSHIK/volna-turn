// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
//! Transport layer: compact TURN/STUN client, DNS resolution and packet flow.
//!
//! Modules are grouped by responsibility instead of lying flat at the crate
//! root: `turn*` implements allocations and streams, `packet`/`ring` manage
//! packet buffers, `stun` encodes STUN messages and `pacing` samples cost.

pub(crate) mod dns;
pub(crate) mod packet;
pub(crate) mod pacing;
pub(crate) mod ring;
pub(crate) mod stun;
pub(crate) mod turn;
pub(crate) mod turn_core;
pub(crate) mod turn_endpoint;
pub(crate) mod turn_stream;
