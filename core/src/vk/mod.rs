// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
//! VK Calls integration.
//!
//! * [`credentials`] — TURN credentials parsing shared by both VK paths;
//! * [`calls`] — VK Calls API client using an optional VK account token;
//! * [`teams`] — account-free VK Teams guest access to calls and signaling.
//!
//! Without a VK token both the owner and guests use [`TeamsApi`], so Volna
//! works without logging in to VK.

mod calls;
mod credentials;
mod teams;

pub use calls::{CallJoin, VkApi};
pub use credentials::TurnCredentials;
pub use teams::{TeamsApi, TeamsFailure};
