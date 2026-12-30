// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
//! Core of the Volna messenger.
//!
//! The crate contains everything needed for encrypted rooms relayed through
//! VK Calls TURN servers: the room service (`chat`), the chat frame format
//! (`chat_protocol`), VK Calls signaling and a compact TURN client.

mod auth;
pub mod chat;
pub mod chat_protocol;
mod client_perf;
mod dns;
mod logging;
mod namegen;
mod packet;
mod spsc_ring;
mod stun_codec;
mod turn;
mod turn_core;
mod turn_endpoint;
mod turn_stream;

/// Forwards diagnostic lines to a host callback (used by the desktop shell).
pub fn set_log_callback(callback: Box<dyn Fn(String) + Send + Sync>) {
    logging::set_log_callback(callback);
}
