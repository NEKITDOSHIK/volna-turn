// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
//! Encrypted attachment transport helpers.
//!
//! Images, videos, files and voice messages are split into chunks; every chunk
//! travels as an ordinary MGS1 chat frame (AES-256-GCM with the room key), is
//! relayed by the owner, stored in the encrypted room history and replayed to
//! later participants. This module validates chunk metadata and assembles the
//! decrypted chunks into local files for preview/playback.

use super::crypto::decode_b64;
use super::protocol::{AttachmentChunk, AttachmentMeta};
use anyhow::{Context, Result, bail};
use std::collections::{BTreeSet, HashMap};
use std::fs::OpenOptions;
use std::io::{Seek, SeekFrom, Write};
use std::path::PathBuf;

/// Raw bytes in one chunk. Base64 + JSON + MGS1 must stay below the 64 KiB
/// frame limit and the link message limit.
pub const CHUNK_RAW_BYTES: usize = 56 * 1024;
pub const MAX_ATTACHMENT_BYTES: u64 = 20 * 1024 * 1024;
const MAX_NAME_CHARS: usize = 120;
const MAX_MIME_LEN: usize = 80;

#[derive(Clone, Debug)]
pub struct AttachmentState {
    pub meta: AttachmentMeta,
    pub received: BTreeSet<u32>,
    pub complete: bool,
    /// Sender-side: the full decrypted file is already stored locally.
    pub local_ready: bool,
    pub cancelled: bool,
}

impl AttachmentState {
    pub fn new(meta: AttachmentMeta) -> Self {
        Self {
            meta,
            received: BTreeSet::new(),
            complete: false,
            local_ready: false,
            cancelled: false,
        }
    }

    pub fn received_count(&self) -> u32 {
        self.received.len() as u32
    }
}

fn valid_id(id: &str) -> bool {
    (8..=64).contains(&id.len())
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

/// Validate and normalize attachment metadata supplied by the sender.
pub fn normalize_meta(
    kind: &str,
    name: &str,
    mime: &str,
    size: u64,
    duration_ms: u64,
) -> Result<AttachmentMeta> {
    let kind = kind.trim().to_ascii_lowercase();
    if !matches!(kind.as_str(), "image" | "video" | "file" | "voice") {
        bail!("неподдерживаемый тип вложения");
    }
    let name = name.trim();
    if name.is_empty() {
        bail!("пустое имя файла");
    }
    if name.chars().count() > MAX_NAME_CHARS {
        bail!("слишком длинное имя файла");
    }
    if name
        .chars()
        .any(|ch| ch.is_control() || ch == '/' || ch == '\\')
    {
        bail!("недопустимое имя файла");
    }
    let mime = mime.trim().to_ascii_lowercase();
    if mime.len() > MAX_MIME_LEN || mime.chars().any(char::is_control) {
        bail!("некорректный тип файла");
    }
    if size == 0 {
        bail!("нельзя отправить пустой файл");
    }
    if size > MAX_ATTACHMENT_BYTES {
        bail!(
            "файл слишком большой: максимум {} МБ",
            MAX_ATTACHMENT_BYTES / (1024 * 1024)
        );
    }
    let chunk_count = size.div_ceil(CHUNK_RAW_BYTES as u64) as u32;
    if chunk_count == 0 || chunk_count > 1024 {
        bail!("слишком много частей файла");
    }
    let duration_ms = if kind == "voice" {
        duration_ms.min(24 * 60 * 60 * 1000)
    } else {
        0
    };
    Ok(AttachmentMeta {
        id: String::new(),
        kind,
        name: name.to_owned(),
        mime: if mime.is_empty() {
            "application/octet-stream".to_owned()
        } else {
            mime
        },
        size,
        chunk_count,
        duration_ms,
    })
}

/// Validate metadata of one received chunk.
pub fn validate_chunk_meta(chunk: &AttachmentChunk) -> Result<AttachmentMeta> {
    if !valid_id(&chunk.id) {
        bail!("некорректный идентификатор вложения");
    }
    let mut meta = normalize_meta(
        &chunk.kind,
        &chunk.name,
        &chunk.mime,
        chunk.size,
        chunk.duration_ms,
    )?;
    meta.id = chunk.id.clone();
    if meta.chunk_count != chunk.chunk_count || chunk.chunk_index >= chunk.chunk_count {
        bail!("некорректные части вложения");
    }
    Ok(meta)
}

fn extension_for(name: &str, mime: &str) -> String {
    if let Some((_, ext)) = name.rsplit_once('.') {
        let ext = ext.trim();
        if (1..=8).contains(&ext.len()) && ext.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
            return ext.to_ascii_lowercase();
        }
    }
    match mime {
        "image/jpeg" | "image/jpg" => "jpg",
        "image/png" => "png",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "image/bmp" => "bmp",
        "video/mp4" => "mp4",
        "video/webm" => "webm",
        "video/quicktime" => "mov",
        "audio/mp4" | "audio/m4a" => "m4a",
        "audio/mpeg" => "mp3",
        "audio/ogg" => "ogg",
        "audio/wav" | "audio/x-wav" => "wav",
        "audio/webm" => "webm",
        "application/pdf" => "pdf",
        _ => "bin",
    }
    .to_owned()
}

pub fn media_dir(room_id: &str) -> PathBuf {
    super::store::room_dir(room_id).join("media")
}

pub fn media_path(room_id: &str, meta: &AttachmentMeta) -> Result<PathBuf> {
    if !valid_id(&meta.id) {
        bail!("некорректный идентификатор вложения");
    }
    Ok(media_dir(room_id).join(format!(
        "{}.{}",
        meta.id,
        extension_for(&meta.name, &meta.mime)
    )))
}

/// Write raw chunk bytes at their offset in the local decrypted file.
fn write_chunk(room_id: &str, meta: &AttachmentMeta, index: u32, raw: &[u8]) -> Result<PathBuf> {
    let offset = index as usize * CHUNK_RAW_BYTES;
    let expected = if index + 1 == meta.chunk_count {
        (meta.size as usize).saturating_sub(offset)
    } else {
        CHUNK_RAW_BYTES
    };
    if raw.len() != expected {
        bail!("некорректный размер части вложения");
    }
    let path = media_path(room_id, meta)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).context("не удалось создать каталог вложений")?;
    }
    let mut file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .open(&path)
        .context("не удалось открыть файл вложения")?;
    if file.metadata()?.len() != meta.size {
        file.set_len(meta.size)?;
    }
    file.seek(SeekFrom::Start(offset as u64))?;
    file.write_all(raw)?;
    Ok(path)
}

/// Save a complete locally sent attachment into the room media directory.
pub fn write_complete_file(
    room_id: &str,
    meta: &AttachmentMeta,
    bytes: &[u8],
) -> Result<PathBuf> {
    let path = media_path(room_id, meta)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).context("не удалось создать каталог вложений")?;
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, bytes).context("не удалось сохранить вложение")?;
    std::fs::rename(&tmp, &path).context("не удалось сохранить вложение")?;
    Ok(path)
}

/// Accept one chunk into the attachment state and write it to the local file.
/// Returns the metadata and whether this chunk completed the attachment.
pub fn accept_chunk(
    room_id: &str,
    states: &mut HashMap<String, AttachmentState>,
    chunk: &AttachmentChunk,
) -> Result<(AttachmentMeta, bool)> {
    let meta = validate_chunk_meta(chunk)?;
    if let Some(state) = states.get(&meta.id) {
        if state.meta != meta {
            bail!("метаданные вложения не совпадают");
        }
        if state.cancelled {
            bail!("вложение отменено отправителем");
        }
        if state.complete || state.received.contains(&chunk.chunk_index) {
            return Ok((meta, false));
        }
    } else {
        states.insert(meta.id.clone(), AttachmentState::new(meta.clone()));
    }
    let raw = match chunk.raw.as_ref() {
        Some(raw) => raw.clone(),
        None => decode_b64(&chunk.data)?,
    };
    let state = states.get_mut(&meta.id).expect("attachment state inserted");
    if state.local_ready {
        // The sender already wrote the complete plaintext file before the
        // upload started; only validate the chunk length instead of rewriting
        // the same bytes to disk again.
        let offset = chunk.chunk_index as usize * CHUNK_RAW_BYTES;
        let expected = if chunk.chunk_index + 1 == meta.chunk_count {
            (meta.size as usize).saturating_sub(offset)
        } else {
            CHUNK_RAW_BYTES
        };
        if raw.len() != expected {
            bail!("некорректный размер части вложения");
        }
    } else {
        write_chunk(room_id, &meta, chunk.chunk_index, &raw)?;
    }
    state.received.insert(chunk.chunk_index);
    let complete_now = !state.complete && state.received.len() as u32 >= state.meta.chunk_count;
    if complete_now {
        state.complete = true;
    }
    Ok((meta, complete_now))
}

/// Mark an attachment as cancelled and remove its partial local file.
pub fn cancel_attachment(room_id: &str, states: &mut HashMap<String, AttachmentState>, id: &str) -> bool {
    let Some(state) = states.get_mut(id) else {
        return false;
    };
    if state.cancelled || state.complete {
        return false;
    }
    state.cancelled = true;
    state.local_ready = false;
    if let Ok(path) = media_path(room_id, &state.meta) {
        let _ = std::fs::remove_file(path);
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rooms::crypto::encode_b64;

    fn meta() -> AttachmentMeta {
        let mut meta = normalize_meta("file", "photo.png", "image/png", 5, 0).unwrap();
        meta.id = "abcdef0123456789".to_owned();
        meta
    }

    #[test]
    fn metadata_validation_limits_and_names() {
        assert!(normalize_meta("image", "a.jpg", "image/jpeg", 10, 0).is_ok());
        assert!(normalize_meta("exe", "a.bin", "", 10, 0).is_err());
        assert!(normalize_meta("file", "a/b.txt", "", 10, 0).is_err());
        assert!(normalize_meta("file", "a.txt", "", 0, 0).is_err());
        assert!(normalize_meta("file", "a.txt", "", MAX_ATTACHMENT_BYTES + 1, 0).is_err());
        let meta = normalize_meta("voice", "voice.wav", "audio/wav", 100, 999_999_999).unwrap();
        assert_eq!(meta.duration_ms, 24 * 60 * 60 * 1000);
        assert_eq!(meta.chunk_count, 1);
    }

    #[test]
    fn extension_mapping() {
        let mut m = meta();
        assert_eq!(extension_for(&m.name, &m.mime), "png");
        m.name = "no-extension".into();
        assert_eq!(extension_for(&m.name, &m.mime), "png");
        m.mime = "application/octet-stream".into();
        assert_eq!(extension_for(&m.name, &m.mime), "bin");
    }

    #[test]
    fn chunk_validation_rejects_bad_index_and_size() {
        let good = AttachmentChunk {
            id: "abcdef0123456789".into(),
            kind: "file".into(),
            name: "a.txt".into(),
            mime: "text/plain".into(),
            size: 5,
            chunk_index: 0,
            chunk_count: 1,
            duration_ms: 0,
            data: encode_b64(b"hello"),
            raw: None,
        };
        assert!(validate_chunk_meta(&good).is_ok());
        let mut bad = good.clone();
        bad.chunk_index = 1;
        assert!(validate_chunk_meta(&bad).is_err());
        let mut bad = good.clone();
        bad.id = "../evil".into();
        assert!(validate_chunk_meta(&bad).is_err());
        let mut bad = good.clone();
        bad.chunk_count = 2;
        assert!(validate_chunk_meta(&bad).is_err());
        assert_eq!(CHUNK_RAW_BYTES, 56 * 1024);
    }
}
