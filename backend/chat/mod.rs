// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
//! Messenger rooms carried over a VK call.
//!
//! Layers:
//! * [`room`] — VK call join-link parsing and room id derivation.
//! * [`crypto`] — password key derivation, AES-256-GCM sealing, X25519 key
//!   wrapping and per-link directional keys.
//! * [`vk`] — VK Calls API (create/join a call, obtain signaling + TURN).
//! * [`teams`] — account-free VK Calls access through the VK Teams guest flow.
//! * [`signaling`] — VK Calls WebSocket carrying sealed `custom-data`.
//! * [`link`] — reliable encrypted message stream over lossy datagrams.
//! * [`turn_link`] — TURN relay-to-relay allocation and the link I/O task.
//! * [`protocol`] — signaling/link/chat payloads.
//! * [`store`] — encrypted local room history.
//! * [`service`] — director actor and UI snapshot shared with the frontend.

pub mod crypto;
pub mod events;
pub mod link;
pub mod protocol;
pub mod room;
pub mod service;
pub mod signaling;
pub mod store;
pub mod tasks;
pub mod teams;
pub mod turn_link;
pub mod vk;
