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

pub const PROTOCOL_VERSION: u8 = 3;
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
    /// A participant deleted the personal chat; every connected member should
    /// remove its saved copy and leave the room.
    ChatDeleted {
        v: u8,
        from_id: String,
        reason: String,
    },
    /// WebRTC voice-call signaling (SDP/ICE) for a personal call, sealed with
    /// the room password key and relayed through VK signaling.
    CallSignal {
        v: u8,
        from_id: String,
        to_id: String,
        data: String,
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
        /// Pinned message ids (newest first, max 10).
        #[serde(default)]
        pinned_ids: Vec<String>,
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
        #[serde(default)]
        pinned_ids: Vec<String>,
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
    /// The room/chat was deleted; remove the saved copy and leave.
    ChatDeleted {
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
    /// A peer asks for missing chunks of an attachment to resume a transfer
    /// interrupted by a link drop or reconnect.
    AttachmentRequest {
        v: u8,
        id: String,
        chunks: Vec<u32>,
    },
    /// A resumed personal-chat member asks a connected peer to resend the
    /// encrypted room history over the link.
    HistoryRequest {
        v: u8,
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

/// Edit of an already sent own text message.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChatEdit {
    /// Id of the message being edited (empty never happens).
    pub id: String,
    /// New text of the message.
    pub text: String,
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
    /// Edit of an own text message (control frame, text is empty then).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edit: Option<ChatEdit>,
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
    /// Base64 of raw plaintext bytes; the whole chunk frame is sealed by MGS1
    /// (legacy JSON frames). Compact binary frames leave this empty and fill
    /// `raw` instead.
    pub data: String,
    /// Raw chunk bytes for compact binary frames (never serialized to JSON).
    #[serde(skip)]
    pub raw: Option<Vec<u8>>,
}

/// Magic prefix of compact binary attachment-chunk plaintext inside an MGS1
/// frame. Avoids double base64 overhead on the wire for large files/photos.
pub const ATTACHMENT_BINARY_MAGIC: &[u8; 4] = b"VBA1";
const MAX_BINARY_FIELD: usize = 4096;
const MAX_BINARY_RAW: usize = 64 * 1024;

fn put_bin_str(out: &mut Vec<u8>, value: &str) -> Result<()> {
    let bytes = value.as_bytes();
    if bytes.len() > MAX_BINARY_FIELD {
        bail!("слишком длинное поле вложения");
    }
    out.extend_from_slice(&(bytes.len() as u16).to_be_bytes());
    out.extend_from_slice(bytes);
    Ok(())
}

fn take_bin_str(input: &[u8], at: &mut usize) -> Result<String> {
    if *at + 2 > input.len() {
        bail!("усечённое вложение");
    }
    let len = u16::from_be_bytes(input[*at..*at + 2].try_into().expect("2 bytes")) as usize;
    *at += 2;
    if len > MAX_BINARY_FIELD || *at + len > input.len() {
        bail!("некорректное поле вложения");
    }
    let value = String::from_utf8(input[*at..*at + len].to_vec())?;
    *at += len;
    Ok(value)
}

/// Encode an attachment chunk as compact binary plaintext for MGS1.
pub fn encode_attachment_binary(
    chunk: &AttachmentChunk,
    raw: &[u8],
    sent_at_ms: u64,
) -> Result<Vec<u8>> {
    if raw.len() > MAX_BINARY_RAW {
        bail!("часть вложения слишком большая");
    }
    let mut out = Vec::with_capacity(raw.len() + 128);
    out.extend_from_slice(ATTACHMENT_BINARY_MAGIC);
    put_bin_str(&mut out, &chunk.id)?;
    put_bin_str(&mut out, &chunk.kind)?;
    put_bin_str(&mut out, &chunk.name)?;
    put_bin_str(&mut out, &chunk.mime)?;
    out.extend_from_slice(&chunk.size.to_be_bytes());
    out.extend_from_slice(&chunk.chunk_index.to_be_bytes());
    out.extend_from_slice(&chunk.chunk_count.to_be_bytes());
    out.extend_from_slice(&chunk.duration_ms.to_be_bytes());
    out.extend_from_slice(&sent_at_ms.to_be_bytes());
    out.extend_from_slice(&(raw.len() as u32).to_be_bytes());
    out.extend_from_slice(raw);
    Ok(out)
}

/// Decode compact binary attachment-chunk plaintext.
pub fn decode_attachment_binary(plain: &[u8]) -> Result<(AttachmentChunk, u64)> {
    if !plain.starts_with(ATTACHMENT_BINARY_MAGIC) {
        bail!("не бинарный кадр вложения");
    }
    let mut at = 4usize;
    let id = take_bin_str(plain, &mut at)?;
    let kind = take_bin_str(plain, &mut at)?;
    let name = take_bin_str(plain, &mut at)?;
    let mime = take_bin_str(plain, &mut at)?;
    let take_u64 = |at: &mut usize| -> Result<u64> {
        if *at + 8 > plain.len() {
            bail!("усечённое вложение");
        }
        let value = u64::from_be_bytes(plain[*at..*at + 8].try_into().expect("8 bytes"));
        *at += 8;
        Ok(value)
    };
    let take_u32 = |at: &mut usize| -> Result<u32> {
        if *at + 4 > plain.len() {
            bail!("усечённое вложение");
        }
        let value = u32::from_be_bytes(plain[*at..*at + 4].try_into().expect("4 bytes"));
        *at += 4;
        Ok(value)
    };
    let size = take_u64(&mut at)?;
    let chunk_index = take_u32(&mut at)?;
    let chunk_count = take_u32(&mut at)?;
    let duration_ms = take_u64(&mut at)?;
    let sent_at_ms = take_u64(&mut at)?;
    let raw_len = take_u32(&mut at)? as usize;
    if raw_len > MAX_BINARY_RAW || at + raw_len != plain.len() {
        bail!("некорректный размер части вложения");
    }
    let raw = plain[at..at + raw_len].to_vec();
    Ok((
        AttachmentChunk {
            id,
            kind,
            name,
            mime,
            size,
            chunk_index,
            chunk_count,
            duration_ms,
            data: String::new(),
            raw: Some(raw),
        },
        sent_at_ms,
    ))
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
    // Пароль комнаты необязателен: пустой пароль допустим, а если он задан,
    // он должен быть не короче 4 символов.
    if password.is_empty() {
        return Ok(());
    }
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
    fn chat_payload_edit_round_trips() {
        let payload = ChatPayload {
            text: String::new(),
            sent_at_ms: 10,
            attachment: None,
            attachment_cancel: None,
            deleted_ids: Vec::new(),
            reply: None,
            edit: Some(ChatEdit {
                id: "member:1".into(),
                text: "новый текст".into(),
            }),
        };
        let json = serde_json::to_vec(&payload).unwrap();
        let parsed: ChatPayload = serde_json::from_slice(&json).unwrap();
        let edit = parsed.edit.expect("edit present");
        assert_eq!(edit.id, "member:1");
        assert_eq!(edit.text, "новый текст");
        assert!(parsed.text.is_empty());
    }

    #[test]
    fn attachment_binary_round_trips_without_base64() {
        let chunk = AttachmentChunk {
            id: "att-123".into(),
            kind: "image".into(),
            name: "фото.jpg".into(),
            mime: "image/jpeg".into(),
            size: 123456,
            chunk_index: 2,
            chunk_count: 5,
            duration_ms: 0,
            data: String::new(),
            raw: None,
        };
        let raw: Vec<u8> = (0..4096u32).map(|i| (i % 251) as u8).collect();
        let encoded = encode_attachment_binary(&chunk, &raw, 1_700_000_000_000).unwrap();
        assert!(encoded.starts_with(ATTACHMENT_BINARY_MAGIC));
        let (decoded, sent_at) = decode_attachment_binary(&encoded).unwrap();
        assert_eq!(sent_at, 1_700_000_000_000);
        assert_eq!(decoded.id, chunk.id);
        assert_eq!(decoded.name, chunk.name);
        assert_eq!(decoded.chunk_index, 2);
        assert_eq!(decoded.chunk_count, 5);
        assert_eq!(decoded.raw.as_deref(), Some(raw.as_slice()));
        assert!(decoded.data.is_empty());
    }

    #[test]
    fn nickname_and_text_validation() {
        assert_eq!(normalize_nickname("  Иван  ").unwrap(), "Иван");
        assert!(normalize_nickname("").is_err());
        assert!(normalize_nickname(&"a".repeat(33)).is_err());
        assert!(normalize_nickname("a\nb").is_err());
        assert!(validate_password("123").is_err());
        assert!(validate_password("").is_ok());
        assert!(validate_password("1234").is_ok());
        assert!(validate_text("   ").is_err());
        assert!(validate_text(&"x".repeat(MAX_TEXT_BYTES + 1)).is_err());
        assert!(validate_text("привет").is_ok());
    }
}
