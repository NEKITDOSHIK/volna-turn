// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
//! Room identity: a VK call join link uniquely identifies a chat room.

use anyhow::{Context, Result, bail};
use std::time::{SystemTime, UNIX_EPOCH};
use url::Url;

use super::crypto::sha256;

pub const MAX_MEMBERS: usize = 20;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoomLink {
    /// Canonical join link stored in local metadata.
    pub link: String,
    /// Hash passed to `vchat.joinConversationByLink`.
    pub join_hash: String,
    /// Opaque room identifier derived from the join hash (used as KDF salt,
    /// MGS1 room binding and local directory name).
    pub room_id: String,
}

pub fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

fn valid_join_hash(hash: &str) -> bool {
    (3..=128).contains(&hash.len())
        && hash
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

/// Parse a VK call join link (`https://vk.com/call/join/<hash>` or the
/// `vk.ru` equivalent, with or without scheme) and derive the room identity.
pub fn parse_room_link(input: &str) -> Result<RoomLink> {
    let raw = input.trim();
    if raw.is_empty() {
        bail!("укажите ссылку на звонок VK");
    }
    // Bare join hash is accepted for convenience.
    if !raw.contains('/') && !raw.contains('.') && valid_join_hash(raw) {
        return room_from_hash(raw, format!("https://vk.com/call/join/{raw}"));
    }
    let with_scheme = if raw.starts_with("http://") || raw.starts_with("https://") {
        raw.to_string()
    } else {
        format!("https://{raw}")
    };
    let url = Url::parse(&with_scheme).context("некорректная ссылка на звонок VK")?;
    let host = url.host_str().unwrap_or("").to_ascii_lowercase();
    let host = host.strip_prefix("www.").unwrap_or(&host);
    if !matches!(host, "vk.com" | "vk.ru" | "m.vk.com" | "m.vk.ru" | "vk.me") {
        bail!("ссылка должна вести на звонок VK (vk.com/call/join/...)");
    }
    let segments: Vec<&str> = url
        .path_segments()
        .map(|segments| segments.filter(|segment| !segment.is_empty()).collect())
        .unwrap_or_default();
    let hash = match segments.as_slice() {
        ["call", "join", hash] => *hash,
        ["call", hash] if *hash != "join" => *hash,
        _ => bail!("в ссылке нет идентификатора звонка (vk.com/call/join/<id>)"),
    };
    if !valid_join_hash(hash) {
        bail!("некорректный идентификатор звонка в ссылке");
    }
    room_from_hash(hash, format!("https://vk.com/call/join/{hash}"))
}

fn room_from_hash(hash: &str, link: String) -> Result<RoomLink> {
    let digest = sha256(format!("volna:room:v1:{hash}").as_bytes());
    let room_id = hex::encode(&digest[..16]);
    Ok(RoomLink {
        link,
        join_hash: hash.to_string(),
        room_id,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_vk_links() {
        let a = parse_room_link("https://vk.com/call/join/AbC_123-xyz?ref=1").unwrap();
        let b = parse_room_link("vk.ru/call/join/AbC_123-xyz/").unwrap();
        let c = parse_room_link("https://m.vk.com/call/AbC_123-xyz").unwrap();
        let d = parse_room_link("AbC_123-xyz").unwrap();
        assert_eq!(a, b);
        assert_eq!(a, c);
        assert_eq!(a, d);
        assert_eq!(a.join_hash, "AbC_123-xyz");
        assert_eq!(a.link, "https://vk.com/call/join/AbC_123-xyz");
        assert_eq!(a.room_id.len(), 32);
    }

    #[test]
    fn rejects_foreign_and_empty_links() {
        assert!(parse_room_link("").is_err());
        assert!(parse_room_link("https://example.com/call/join/abc").is_err());
        assert!(parse_room_link("https://vk.com/call/join/").is_err());
        assert!(parse_room_link("https://vk.com/feed").is_err());
    }
}
