// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
//! Core of the Volna messenger.
//!
//! Layout:
//! * [`rooms`] — encrypted rooms, the MGS1 message format, E2EE store and
//!   the director actor shared with the app.
//! * [`vk`] — VK Calls API (optional VK account path), account-free VK Teams
//!   guest access and TURN credentials.
//! * `net` — TURN/STUN transport, DNS helpers and packet buffers.
//! * `support` — logging and small shared utilities.
//!
//! Encrypted rooms are relayed through VK Calls TURN servers for the Volna
//! Windows and iOS apps.

mod net;
pub mod rooms;
mod support;
pub mod vk;

/// Forwards diagnostic lines to a host callback (used by the desktop shell).
pub fn set_log_callback(callback: Box<dyn Fn(String) + Send + Sync>) {
    support::logging::set_log_callback(callback);
}
