// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
//! VK Calls signaling WebSocket client.
//!
//! The signaling socket is used only to broadcast opaque `custom-data`
//! payloads (AES-256-GCM sealed by [`super::crypto::seal_signal`]) to every
//! participant of the same VK call. It also answers VK's text `ping` frames
//! and sends a light keepalive so VK does not drop an idle participant.

use super::events::{Event, Message as EventMessage};
use anyhow::{Context, Result, bail};
use futures_util::{SinkExt, StreamExt};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use url::Url;

const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(28);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(12);
const FAKE_SDP: &str = r#"{"type":"offer","sdp":"v=0\r\no=- 0 0 IN IP4 0.0.0.0\r\ns=-\r\nt=0 0\r\na=group:BUNDLE 0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111\r\nc=IN IP4 0.0.0.0\r\na=mid:0\r\na=sendrecv\r\na=rtpmap:111 opus/48000/2\r\n"}"#;

pub(super) enum SignalCmd {
    CustomData(String),
}

/// Cheap-to-clone handle used to send sealed `custom-data` payloads.
#[derive(Clone)]
pub struct SignalHandle {
    cmd_tx: mpsc::UnboundedSender<SignalCmd>,
}

#[cfg(test)]
impl SignalHandle {
    /// Handle detached from any WebSocket; returns its queued `custom-data`
    /// blobs through a channel fed by a tiny bridge thread.
    pub(super) fn test_pair() -> (SignalHandle, mpsc::UnboundedReceiver<String>) {
        let (blob_tx, blob_rx) = mpsc::unbounded_channel::<String>();
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<SignalCmd>();
        std::thread::spawn(move || {
            while let Some(SignalCmd::CustomData(blob)) = cmd_rx.blocking_recv() {
                if blob_tx.send(blob).is_err() {
                    break;
                }
            }
        });
        (SignalHandle { cmd_tx }, blob_rx)
    }
}

impl SignalHandle {
    /// Enqueue a base64 sealed signaling payload for broadcast.
    pub fn send_custom_data(&self, blob: String) -> Result<()> {
        self.cmd_tx
            .send(SignalCmd::CustomData(blob))
            .map_err(|_| anyhow::anyhow!("VK-сигналинг закрыт"))
    }
}

/// Install the process-wide rustls crypto provider once.
///
/// `tokio-tungstenite` depends on `rustls` with `default-features = false`,
/// i.e. without a provider feature, so the very first TLS client config would
/// panic unless a provider is installed explicitly.
pub fn install_crypto_provider() {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    });
}

/// Dial the VK signaling WebSocket, wait for the initial `connection`
/// notification and start the I/O loop.
pub async fn connect(
    endpoint: &str,
    token: &str,
    device_idx: &str,
    client_type: &str,
    generation: u64,
    event_tx: mpsc::UnboundedSender<EventMessage>,
) -> Result<(SignalHandle, String)> {
    install_crypto_provider();
    let target = signaling_url(endpoint, device_idx, client_type)?;
    let mut request = target
        .as_str()
        .into_client_request()
        .context("некорректный адрес VK-сигналинга")?;
    request
        .headers_mut()
        .insert("Origin", "https://vk.com".parse().expect("valid header"));
    request
        .headers_mut()
        .insert("Referer", "https://vk.com/".parse().expect("valid header"));
    // Never include the URL (it carries the join token) in error text.
    let (mut ws, _response) = tokio::time::timeout(CONNECT_TIMEOUT, tokio_tungstenite::connect_async(request))
        .await
        .map_err(|_| anyhow::anyhow!("таймаут подключения к VK-сигналингу"))?
        .map_err(|error| anyhow::anyhow!("не удалось подключиться к VK-сигналингу: {error}"))?;
    let _ = token;

    // The first meaningful frame is the `connection` notification with our
    // own participant id. Tolerate an initial text ping or two.
    let self_id;
    let deadline = tokio::time::Instant::now() + CONNECT_TIMEOUT;
    loop {
        let message = tokio::time::timeout_at(deadline, ws.next())
            .await
            .map_err(|_| anyhow::anyhow!("таймаут ожидания ответа VK-сигналинга"))?
            .ok_or_else(|| anyhow::anyhow!("VK-сигналинг закрылся при подключении"))?
            .map_err(|error| anyhow::anyhow!("ошибка VK-сигналинга: {error}"))?;
        let Message::Text(text) = message else {
            continue;
        };
        let text = text.to_string();
        if text == "ping" {
            let _ = ws.send(Message::Text("pong".into())).await;
            continue;
        }
        let value: serde_json::Value = match serde_json::from_str(&text) {
            Ok(value) => value,
            Err(_) => continue,
        };
        if let Some(error) = value.get("error").and_then(serde_json::Value::as_str)
            && !error.is_empty()
        {
            bail!("VK-сигналинг отклонил подключение: {error}");
        }
        let notification = value
            .get("notification")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        if notification == "connection" {
            self_id = peer_id_of(&value).unwrap_or_default();
            break;
        }
    }

    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<SignalCmd>();
    let handle = SignalHandle { cmd_tx };
    let own_id = self_id.clone();
    tokio::spawn(async move {
        let mut sequence: u64 = 0;
        let mut keepalive = tokio::time::interval(KEEPALIVE_INTERVAL);
        keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        keepalive.tick().await;
        let close_reason;
        loop {
            tokio::select! {
                biased;
                command = cmd_rx.recv() => {
                    let Some(command) = command else {
                        let _ = ws.send(Message::Close(None)).await;
                        close_reason = None;
                        break;
                    };
                    match command {
                        SignalCmd::CustomData(blob) => {
                            sequence += 1;
                            let data = serde_json::to_string(&blob).unwrap_or_else(|_| "\"\"".to_owned());
                            let frame = format!(
                                "{{\"command\":\"custom-data\",\"sequence\":{sequence},\"data\":{data}}}"
                            );
                            if let Err(error) = ws.send(Message::Text(frame.into())).await {
                                close_reason = Some(format!("ошибка отправки в VK-сигналинг: {error}"));
                                break;
                            }
                        }
                    }
                }
                message = ws.next() => {
                    match message {
                        Some(Ok(Message::Text(text))) => {
                            let text = text.to_string();
                            if text == "ping" {
                                let _ = ws.send(Message::Text("pong".into())).await;
                                continue;
                            }
                            let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
                                continue;
                            };
                            let notification = value
                                .get("notification")
                                .and_then(serde_json::Value::as_str)
                                .unwrap_or_default();
                            match notification {
                                "custom-data" => {
                                    // VK echoes our own custom-data back to
                                    // us; ignore our own participant id.
                                    let own_echo = participant_id_of(&value)
                                        .is_some_and(|id| !own_id.is_empty() && id == own_id);
                                    if !own_echo
                                        && let Some(blob) = custom_data_blob(&value)
                                    {
                                        let _ = event_tx.send(EventMessage::Event(
                                            Event::SignalingCustomData { generation, blob },
                                        ));
                                    }
                                }
                                "hungup" => {
                                    // VK sends a `hungup` notification for
                                    // every participant that leaves the call,
                                    // including a guest who disconnected and
                                    // is re-joining. Only our own hangup ends
                                    // this signaling socket.
                                    if hangup_is_for_self(&value, &own_id) {
                                        close_reason = Some("звонок VK завершён".to_owned());
                                        break;
                                    }
                                }
                                _ => {}
                            }
                        }
                        Some(Ok(Message::Close(_))) | None => {
                            close_reason = Some("VK-сигналинг закрыт".to_owned());
                            break;
                        }
                        Some(Ok(_)) => {}
                        Some(Err(error)) => {
                            close_reason = Some(format!("ошибка VK-сигналинга: {error}"));
                            break;
                        }
                    }
                }
                _ = keepalive.tick() => {
                    sequence += 1;
                    let sdp = serde_json::to_string(FAKE_SDP).unwrap_or_else(|_| "\"\"".to_owned());
                    let frame = format!(
                        "{{\"command\":\"transmit-data\",\"sequence\":{sequence},\"data\":{sdp}}}"
                    );
                    if ws.send(Message::Text(frame.into())).await.is_err() {
                        close_reason = Some("VK-сигналинг закрыт".to_owned());
                        break;
                    }
                    sequence += 1;
                    let frame = format!(
                        "{{\"command\":\"change-media-settings\",\"sequence\":{sequence}}}"
                    );
                    if ws.send(Message::Text(frame.into())).await.is_err() {
                        close_reason = Some("VK-сигналинг закрыт".to_owned());
                        break;
                    }
                }
            }
        }
        if let Some(reason) = close_reason {
            let _ = event_tx.send(EventMessage::Event(Event::SignalingClosed {
                generation,
                reason,
            }));
        }
    });
    Ok((handle, self_id))
}

fn signaling_url(endpoint: &str, device_idx: &str, client_type: &str) -> Result<Url> {
    let mut url = Url::parse(endpoint).context("некорректный signaling endpoint")?;
    if !matches!(url.scheme(), "wss" | "ws") {
        bail!("signaling endpoint должен быть wss://");
    }
    let client_type = if client_type.is_empty() { "VK" } else { client_type };
    {
        let mut query = url.query_pairs_mut();
        query
            .append_pair("platform", "WEB")
            .append_pair("appVersion", "1.1")
            .append_pair("version", "5")
            .append_pair("device", "browser")
            .append_pair("capabilities", "2F7F")
            .append_pair("clientType", client_type)
            .append_pair("tgt", "join");
        if !device_idx.is_empty() {
            query.append_pair("deviceIdx", device_idx);
        }
    }
    Ok(url)
}

fn peer_id_of(value: &serde_json::Value) -> Option<String> {
    let id = value.get("peerId")?.get("id")?;
    match id {
        serde_json::Value::String(text) => Some(text.clone()),
        serde_json::Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

/// Participant id that sent a notification (string or number, optionally
/// nested inside `data`).
fn participant_id_of(value: &serde_json::Value) -> Option<String> {
    let id = value
        .get("participantId")
        .or_else(|| value.get("data").and_then(|data| data.get("participantId")))?;
    match id {
        serde_json::Value::String(text) => Some(text.clone()),
        serde_json::Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

/// Whether a `hungup` notification refers to our own participant.
/// Notifications for other peers (for example a guest who left the room) must
/// not tear down our signaling socket.
fn hangup_is_for_self(value: &serde_json::Value, own_id: &str) -> bool {
    match peer_id_of(value) {
        Some(peer) => own_id.is_empty() || peer == own_id,
        // A call-wide hangup without a peer id ends the call for everyone.
        None => true,
    }
}

fn custom_data_blob(value: &serde_json::Value) -> Option<String> {
    let data = value.get("data")?;
    match data {
        serde_json::Value::String(blob) => Some(blob.clone()),
        serde_json::Value::Object(map) => map
            .get("data")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signaling_url_keeps_endpoint_query_and_appends_client_params() {
        let url = signaling_url(
            "wss://host.okcdn.ru/ws?token=abc&peerId=42",
            "3",
            "VK",
        )
        .unwrap();
        let pairs: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
        assert_eq!(pairs.get("token").map(String::as_str), Some("abc"));
        assert_eq!(pairs.get("peerId").map(String::as_str), Some("42"));
        assert_eq!(pairs.get("platform").map(String::as_str), Some("WEB"));
        assert_eq!(pairs.get("clientType").map(String::as_str), Some("VK"));
        assert_eq!(pairs.get("tgt").map(String::as_str), Some("join"));
        assert_eq!(pairs.get("deviceIdx").map(String::as_str), Some("3"));
    }

    #[test]
    fn hangup_only_closes_signaling_for_own_peer() {
        let other = serde_json::json!({
            "notification": "hungup",
            "peerId": {"id": 1320054509841090u64},
            "participantId": 1125900339286290u64,
        });
        assert!(!hangup_is_for_self(&other, "1674718339252836"));
        assert!(hangup_is_for_self(&other, "1320054509841090"));

        let own_as_string = serde_json::json!({
            "notification": "hungup",
            "peerId": {"id": "42"},
        });
        assert!(hangup_is_for_self(&own_as_string, "42"));
        assert!(!hangup_is_for_self(&own_as_string, "7"));

        // A call-wide hangup without a peer id still closes signaling.
        let call_wide = serde_json::json!({"notification": "hungup"});
        assert!(hangup_is_for_self(&call_wide, "42"));
    }

    #[test]
    fn custom_data_blob_accepts_string_and_object() {
        let direct = serde_json::json!({"notification":"custom-data","data":"AAAA"});
        assert_eq!(custom_data_blob(&direct).as_deref(), Some("AAAA"));
        let nested = serde_json::json!({"notification":"custom-data","data":{"data":"BBBB"}});
        assert_eq!(custom_data_blob(&nested).as_deref(), Some("BBBB"));
    }
}
