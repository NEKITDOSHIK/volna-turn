// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
//! Messenger rooms carried over a VK call.
//!
//! Layers:
//! * [`room`] — VK call join-link parsing and room id derivation.
//! * [`crypto`] — password key derivation, AES-256-GCM sealing, X25519 key
//!   wrapping and per-link directional keys.
//! * [`frames`] — MGS1 chat frame format.
//! * [`signaling`] — VK Calls WebSocket carrying sealed `custom-data`.
//! * [`link`] — reliable encrypted message stream over lossy datagrams.
//! * [`protocol`] — signaling/link payloads.
//! * [`turn_link`] — TURN relay-to-relay allocation and the link I/O task.
//! * [`store`] — encrypted local room history.
//! * [`service`] — director actor and UI snapshot shared with the app.
//!
//! Call creation/joining and VK Teams guest access live in [`crate::vk`];
//! the TURN/STUN transport lives in `crate::net`.

pub mod attachments;
pub mod crypto;
pub mod events;
pub mod frames;
pub mod link;
pub mod protocol;
pub mod room;
pub mod service;
pub mod signaling;
pub mod store;
pub mod tasks;
pub mod turn_link;
