// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
//! Wire protocols of the chat layer.
//!
//! * [`SignalPayload`] travels inside VK `custom-data`, sealed with the
//!   password-derived key, so VK and outsiders only see opaque base64.
//! * [`LinkMessage`] travels inside the reliable encrypted link (TURN).
//! * [`ChatPayload`] is sealed into an `MGS1` frame with the room key.

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const PROTOCOL_VERSION: u8 = 2;
pub const MAX_NICKNAME_CHARS: usize = 32;
pub const MAX_TEXT_BYTES: usize = 16_000;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum SignalPayload {
    JoinRequest {
        v: u8,
        instance_id: String,
        nickname: String,
        pubkey: String,
        relay_addr: String,
        sent_at_ms: u64,
        /// Persistent per-device key bound to the nickname in this room.
        #[serde(default)]
        member_key: String,
    },
    JoinApproved {
        v: u8,
        instance_id: String,
        guest_id: String,
        owner_id: String,
        owner_instance_id: String,
        owner_nickname: String,
        owner_relay_addr: String,
        eph_pub: String,
        room_key_wrapped: String,
        sent_at_ms: u64,
    },
    JoinRejected {
        v: u8,
        instance_id: String,
        reason: String,
    },
    Leave {
        v: u8,
        instance_id: String,
    },
    /// Mesh: a newly joined member asks an existing member for a direct link
    /// and advertises its own TURN relay.
    PeerJoin {
        v: u8,
        from_id: String,
        from_instance_id: String,
        nickname: String,
        to_id: String,
        relay_addr: String,
    },
    /// Mesh: the existing member allocated its relay, bound it to the
    /// initiator's relay and asks the initiator to bind its side.
    PeerReady {
        v: u8,
        from_id: String,
        from_instance_id: String,
        nickname: String,
        to_id: String,
        relay_addr: String,
    },
    /// Fast path over VK signaling for text messages and deletion/cancel
    /// control frames so they are not blocked behind attachment chunks on a
    /// busy TURN link. The frame itself is still an end-to-end `MGS1` sealed
    /// with the room key.
    FastFrame {
        v: u8,
        from_id: String,
        frame: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RosterEntry {
    pub id: String,
    pub nickname: String,
    pub is_owner: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum LinkMessage {
    Welcome {
        v: u8,
        room_id: String,
        you_id: String,
        /// Current owner member id; empty when the room is ownerless.
        owner_id: String,
        owner_nickname: String,
        roster: Vec<RosterEntry>,
        known_names: BTreeMap<String, String>,
        #[serde(default)]
        admins: Vec<String>,
        #[serde(default)]
        banned: Vec<String>,
        #[serde(default)]
        banned_keys: Vec<String>,
        #[serde(default)]
        nickname_owners: BTreeMap<String, String>,
        /// Member id -> compressed avatar JPEG (base64).
        #[serde(default)]
        avatars: BTreeMap<String, String>,
        /// Member id -> short profile description.
        #[serde(default)]
        bios: BTreeMap<String, String>,
    },
    History {
        v: u8,
        frames: Vec<String>,
        done: bool,
    },
    Roster {
        v: u8,
        roster: Vec<RosterEntry>,
        #[serde(default)]
        admins: Vec<String>,
        /// Owner member id; empty when there is no owner.
        #[serde(default)]
        owner_id: String,
        #[serde(default)]
        banned: Vec<String>,
        #[serde(default)]
        banned_keys: Vec<String>,
        #[serde(default)]
        nickname_owners: BTreeMap<String, String>,
        #[serde(default)]
        avatars: BTreeMap<String, String>,
        #[serde(default)]
        bios: BTreeMap<String, String>,
    },
    Chat {
        v: u8,
        frame: String,
    },
    AdminAction {
        v: u8,
        action: AdminAction,
    },
    /// Current owner hands ownership to another participant. The room keeps
    /// its mesh links; only the owner flag changes.
    OwnerChanged {
        v: u8,
        owner_id: String,
        owner_nickname: String,
    },
    /// The room was deleted or this member was removed by an admin/owner.
    Removed {
        v: u8,
        reason: String,
    },
    /// A peer is typing or stopped typing.
    Typing {
        v: u8,
        typing: bool,
    },
    /// Delivery/read receipt for messages sent by the link peer.
    Receipt {
        v: u8,
        ids: Vec<String>,
        read: bool,
    },
    /// A peer leaves the room (the room itself keeps working).
    Bye {
        v: u8,
        reason: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChatReply {
    pub sender_id: String,
    pub preview: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum AdminAction {
    RemoveMember {
        member_id: String,
        nickname: String,
        member_key: String,
        ban: bool,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatPayload {
    pub text: String,
    pub sent_at_ms: u64,
    /// Present for attachment chunk frames (text is empty then).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attachment: Option<AttachmentChunk>,
    /// Attachment id that the sender cancelled during upload.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attachment_cancel: Option<String>,
    /// Message ids deleted for everyone by this control frame.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deleted_ids: Vec<String>,
    /// Quoted message when this text is a reply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply: Option<ChatReply>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AttachmentMeta {
    pub id: String,
    pub kind: String,
    pub name: String,
    pub mime: String,
    pub size: u64,
    pub chunk_count: u32,
    #[serde(default)]
    pub duration_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AttachmentChunk {
    pub id: String,
    pub kind: String,
    pub name: String,
    pub mime: String,
    pub size: u64,
    pub chunk_index: u32,
    pub chunk_count: u32,
    #[serde(default)]
    pub duration_ms: u64,
    /// Base64 of raw plaintext bytes; the whole chunk frame is sealed by MGS1.
    pub data: String,
}

impl AttachmentChunk {
    pub fn meta(&self) -> AttachmentMeta {
        AttachmentMeta {
            id: self.id.clone(),
            kind: self.kind.clone(),
            name: self.name.clone(),
            mime: self.mime.clone(),
            size: self.size,
            chunk_count: self.chunk_count,
            duration_ms: self.duration_ms,
        }
    }
}

/// AAD binding a wrapped room key to this room, joiner instance and approved
/// member id. The owner and the guest compute it identically.
pub fn approval_aad(room_id: &str, instance_id: &str, guest_id: &str) -> String {
    format!("volna:approve:v1|{room_id}|{instance_id}|{guest_id}")
}

/// Validate and normalize a nickname.
pub fn normalize_nickname(input: &str) -> Result<String> {
    let nickname = input.trim();
    if nickname.is_empty() {
        bail!("укажите никнейм");
    }
    if nickname.chars().count() > MAX_NICKNAME_CHARS {
        bail!("никнейм длиннее {MAX_NICKNAME_CHARS} символов");
    }
    if nickname.chars().any(char::is_control) {
        bail!("никнейм содержит недопустимые символы");
    }
    Ok(nickname.to_owned())
}

pub fn validate_password(password: &str) -> Result<()> {
    if password.chars().count() < 4 {
        bail!("пароль комнаты должен быть не короче 4 символов");
    }
    if password.len() > 256 {
        bail!("пароль комнаты слишком длинный");
    }
    Ok(())
}

/// Validate a chat message text before sealing.
pub fn validate_text(text: &str) -> Result<String> {
    if text.len() > MAX_TEXT_BYTES {
        bail!("сообщение слишком длинное (максимум {MAX_TEXT_BYTES} байт)");
    }
    if text.trim().is_empty() {
        bail!("пустое сообщение");
    }
    if text.chars().any(|ch| ch == '\0') {
        bail!("сообщение содержит недопустимые символы");
    }
    Ok(text.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signal_payload_round_trips() {
        let payload = SignalPayload::JoinRequest {
            v: PROTOCOL_VERSION,
            instance_id: "abc".into(),
            nickname: "Иван".into(),
            pubkey: "00".into(),
            relay_addr: "203.0.113.5:5000".into(),
            sent_at_ms: 1,
            member_key: "key".into(),
        };
        let json = serde_json::to_vec(&payload).unwrap();
        let parsed: SignalPayload = serde_json::from_slice(&json).unwrap();
        assert!(matches!(parsed, SignalPayload::JoinRequest { ref nickname, .. } if nickname == "Иван"));
    }

    #[test]
    fn link_message_round_trips_and_versions_are_checked_by_caller() {
        let message = LinkMessage::Chat {
            v: PROTOCOL_VERSION,
            frame: "AAAA".into(),
        };
        let json = serde_json::to_vec(&message).unwrap();
        match serde_json::from_slice::<LinkMessage>(&json).unwrap() {
            LinkMessage::Chat { v, frame } => {
                assert_eq!(v, PROTOCOL_VERSION);
                assert_eq!(frame, "AAAA");
            }
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn nickname_and_text_validation() {
        assert_eq!(normalize_nickname("  Иван  ").unwrap(), "Иван");
        assert!(normalize_nickname("").is_err());
        assert!(normalize_nickname(&"a".repeat(33)).is_err());
        assert!(normalize_nickname("a\nb").is_err());
        assert!(validate_password("123").is_err());
        assert!(validate_password("1234").is_ok());
        assert!(validate_text("   ").is_err());
        assert!(validate_text(&"x".repeat(MAX_TEXT_BYTES + 1)).is_err());
        assert!(validate_text("привет").is_ok());
    }
}
