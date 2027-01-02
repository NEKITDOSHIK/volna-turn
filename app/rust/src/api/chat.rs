// SPDX-FileCopyrightText: 2026 luminescq
// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
//! FRB façade for the VK-TURN messenger (`volna_core::rooms`).
//!
//! State lives in a backend actor; the UI polls [`chat_poll`] and receives a
//! JSON snapshot whenever `revision` changes.

use volna_core::rooms::service::{
    self, ChatService,
};

#[flutter_rust_bridge::frb(init)]
pub fn init_app() {
    flutter_rust_bridge::setup_default_user_utils();
}

fn map_err(error: String) -> anyhow::Error {
    anyhow::anyhow!(error)
}

/// Returns `{"unchanged":true,"revision":N}` or a full UI snapshot JSON.
pub fn chat_poll(since_revision: u64) -> String {
    ChatService::global().poll(since_revision)
}

pub async fn chat_create_room(
    access_token: String,
    link: Option<String>,
    nickname: String,
    password: String,
) -> anyhow::Result<()> {
    ChatService::global()
        .create_room(access_token, link, nickname, password)
        .await
        .map_err(map_err)
}

pub async fn chat_join_room(
    access_token: String,
    link: String,
    nickname: String,
    password: String,
) -> anyhow::Result<()> {
    ChatService::global()
        .join_room(access_token, link, nickname, password)
        .await
        .map_err(map_err)
}

pub async fn chat_approve(instance_id: String) -> anyhow::Result<()> {
    ChatService::global()
        .approve(instance_id)
        .await
        .map_err(map_err)
}

pub async fn chat_reject(instance_id: String) -> anyhow::Result<()> {
    ChatService::global()
        .reject(instance_id)
        .await
        .map_err(map_err)
}

pub async fn chat_send_text(text: String) -> anyhow::Result<()> {
    ChatService::global()
        .send_text(text)
        .await
        .map_err(map_err)
}

pub async fn chat_send_attachment(
    kind: String,
    name: String,
    mime: String,
    data: Vec<u8>,
    duration_ms: u64,
) -> anyhow::Result<()> {
    ChatService::global()
        .send_attachment(kind, name, mime, data, duration_ms)
        .await
        .map_err(map_err)
}

pub async fn chat_cancel_attachment(upload_id: String) -> anyhow::Result<()> {
    ChatService::global()
        .cancel_upload(upload_id)
        .await
        .map_err(map_err)
}

pub async fn chat_room_action(
    action: String,
    target: String,
    flag: bool,
) -> anyhow::Result<()> {
    ChatService::global()
        .room_action(action, target, flag)
        .await
        .map_err(map_err)
}

pub async fn chat_disconnect() -> anyhow::Result<()> {
    ChatService::global().disconnect().await.map_err(map_err)
}

/// JSON array of saved rooms (unencrypted summaries only).
pub fn chat_saved_rooms() -> String {
    service::saved_rooms_json()
}

/// Decrypt a saved room with its password and return a JSON object with its
/// history. Fails on a wrong password.
pub fn chat_open_history(room_id: String, password: String) -> anyhow::Result<String> {
    service::open_saved_room_json(&room_id, &password).map_err(map_err)
}

pub fn chat_delete_saved(room_id: String) -> anyhow::Result<()> {
    service::delete_saved_room(&room_id).map_err(map_err)
}
