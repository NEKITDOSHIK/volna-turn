// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
//! TURN credentials returned by VK Calls for a joined conversation.

use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::sync::Arc;

#[derive(Clone, Debug)]
pub struct TurnCredentials {
    pub username: Arc<str>,
    pub password: Arc<str>,
    pub server_addresses: Arc<[Arc<str>]>,
}

/// Extracts the TURN username, password and supported server URLs from the
/// `vchat.joinConversationByLink` response.
pub(crate) fn parse_turn_credentials(response: &Value) -> Result<TurnCredentials> {
    let turn = response
        .get("turn_server")
        .or_else(|| {
            response
                .get("turn_servers")
                .and_then(Value::as_array)
                .and_then(|servers| servers.first())
        })
        .or_else(|| {
            response
                .get("iceServers")
                .and_then(Value::as_array)
                .and_then(|servers| servers.first())
        })
        .context("missing turn_server in response")?;
    let username: Arc<str> = Arc::from(
        turn.get("username")
            .and_then(Value::as_str)
            .context("missing username in turn_server")?,
    );
    let password: Arc<str> = Arc::from(
        turn.get("credential")
            .or_else(|| turn.get("password"))
            .and_then(Value::as_str)
            .context("missing credential in turn_server")?,
    );
    let mut addresses: Vec<Arc<str>> = Vec::new();
    if let Some(urls_arr) = turn.get("urls").and_then(Value::as_array) {
        for url in urls_arr.iter().filter_map(Value::as_str).map(str::trim) {
            if crate::net::turn_endpoint::is_supported_turn_uri(url) {
                addresses.push(Arc::from(url));
            }
        }
    } else if let Some(url) = turn
        .get("urls")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|&url| crate::net::turn_endpoint::is_supported_turn_uri(url))
    {
        addresses.push(Arc::from(url));
    } else if let Some(url) = turn
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|&url| crate::net::turn_endpoint::is_supported_turn_uri(url))
    {
        addresses.push(Arc::from(url));
    }
    if addresses.is_empty() {
        bail!("no valid TURN addresses found");
    }
    Ok(TurnCredentials {
        username,
        password,
        server_addresses: addresses.into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_vk_turn_server() {
        let credentials = parse_turn_credentials(&json!({
            "turn_server": {
                "username": "user",
                "credential": "secret",
                "urls": ["turn://vkturn.example:3478?transport=udp"]
            }
        }))
        .unwrap();
        assert_eq!(credentials.username.as_ref(), "user");
        assert_eq!(credentials.password.as_ref(), "secret");
        assert_eq!(credentials.server_addresses.len(), 1);
    }

    #[test]
    fn rejects_response_without_servers() {
        assert!(parse_turn_credentials(&json!({})).is_err());
        assert!(
            parse_turn_credentials(&json!({
                "turn_server": {"username": "u", "credential": "p", "urls": []}
            }))
            .is_err()
        );
    }
}
