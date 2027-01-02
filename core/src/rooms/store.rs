// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
//! Encrypted local room storage.
//!
//! Layout: `<base>/<room_id>/room.enc` — AES-256-GCM sealed JSON (nonce ||
//! ciphertext || tag) with the key derived from the room password via
//! PBKDF2-HMAC-SHA256. The JSON contains the room key and the list of `MGS1`
//! frames (which are themselves encrypted with the room key), so message
//! text is protected both by the password and by the room key.
//!
//! `<base>/<room_id>/summary.json` holds only non-sensitive metadata (room
//! link, nickname, role, frame count) so the lobby can list saved rooms
//! without asking for passwords. The whole directory is removed on
//! disconnect (or when the user deletes a saved room).

use super::crypto::{PASSWORD_ITERATIONS, derive_store_key, open_aes, seal_aes, sha256};
use super::room::unix_ms;
// Local storage is namespaced under the Volna data directory (see `base_dir`).
use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Upper bound of frames kept in local history / sent on sync.
pub const MAX_STORED_FRAMES: usize = 5000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Owner,
    Guest,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct StoredFile {
    pub version: u32,
    pub room_id: String,
    pub link: String,
    pub role: Role,
    pub member_id: String,
    pub nickname: String,
    pub owner_id: String,
    /// 64 hex chars (32-byte room key).
    pub room_key: String,
    pub known_names: BTreeMap<String, String>,
    /// Base64 `MGS1` frames, oldest first.
    pub history: Vec<String>,
    /// Member ids previously assigned to this device in the room by the owner
    /// (a guest gets a new id on every re-entry). Used to keep own messages
    /// marked as "mine" after leaving and rejoining.
    #[serde(default)]
    pub own_ids: Vec<String>,
    /// Member ids with administrator rights (appointed by the owner).
    #[serde(default)]
    pub admins: Vec<String>,
    /// Nicknames banned from the room (case-insensitive).
    #[serde(default)]
    pub banned: Vec<String>,
    /// Device member keys banned from the room.
    #[serde(default)]
    pub banned_keys: Vec<String>,
    /// Persistent device identity for guest nickname ownership checks.
    #[serde(default)]
    pub member_key: String,
    /// Reserved nicknames: normalized nickname -> owning device member_key.
    #[serde(default)]
    pub nickname_owners: BTreeMap<String, String>,
    /// Member id -> compressed avatar JPEG (base64).
    #[serde(default)]
    pub avatars: BTreeMap<String, String>,
    /// Member id -> short profile description.
    #[serde(default)]
    pub bios: BTreeMap<String, String>,
    /// Pinned message ids (newest first, max 10).
    #[serde(default)]
    pub pinned_ids: Vec<String>,
    /// Personal (two-person) chat: returning members resume directly without
    /// owner approval.
    #[serde(default)]
    pub personal: bool,
}

impl StoredFile {
    pub fn room_key_bytes(&self) -> Result<[u8; 32]> {
        super::crypto::decode_hex_32(&self.room_key)
    }

    /// Remember a member id that belongs to this device.
    pub fn mark_own(&mut self, member_id: &str) {
        let member_id = member_id.trim();
        if member_id.is_empty() {
            return;
        }
        if !self.own_ids.iter().any(|known| known == member_id) {
            if self.own_ids.len() >= 32 {
                self.own_ids.remove(0);
            }
            self.own_ids.push(member_id.to_owned());
        }
    }

    /// Whether a frame sender id belongs to this device.
    pub fn is_own(&self, member_id: &str) -> bool {
        member_id == self.member_id || self.own_ids.iter().any(|known| known == member_id)
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct StoredSummary {
    pub room_id: String,
    pub link: String,
    pub role: Role,
    pub nickname: String,
    pub member_id: String,
    pub updated_at_ms: u64,
    pub messages: usize,
}

pub struct LocalStore {
    dir: PathBuf,
    store_key: [u8; 32],
    pub data: StoredFile,
}

fn store_aad(room_id: &str) -> String {
    format!("volna:store-aad:v1|{room_id}")
}

pub fn room_id_for_link(link: &str) -> Result<String> {
    // Room id is derived only from the join hash; use the shared parser.
    Ok(super::room::parse_room_link(link)?.room_id)
}

/// Root directory for chat data. Overridable with `VOLNA_CHAT_DIR`.
pub fn base_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("VOLNA_CHAT_DIR") {
        if !dir.trim().is_empty() {
            return PathBuf::from(dir);
        }
    }
    #[cfg(windows)]
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        if !local.trim().is_empty() {
            return PathBuf::from(local).join("Volna").join("chat");
        }
    }
    // На iOS `HOME` — корень песочницы приложения; постоянные данные
    // храним в Library/Application Support (Documents виден в «Файлах»).
    #[cfg(target_os = "ios")]
    if let Ok(home) = std::env::var("HOME") {
        if !home.trim().is_empty() {
            return PathBuf::from(home)
                .join("Library")
                .join("Application Support")
                .join("Volna")
                .join("chat");
        }
    }
    // На Android постоянные данные приложения лежат в
    // /data/user/0/<package>/files; имя пакета берём из /proc/self/cmdline.
    #[cfg(target_os = "android")]
    if let Some(files) = android_files_dir() {
        return files.join("Volna").join("chat");
    }
    if let Ok(xdg) = std::env::var("XDG_DATA_HOME") {
        if !xdg.trim().is_empty() {
            return PathBuf::from(xdg).join("volna").join("chat");
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        if !home.trim().is_empty() {
            return PathBuf::from(home).join(".local/share/volna/chat");
        }
    }
    std::env::temp_dir().join("volna-chat")
}

pub fn room_dir(room_id: &str) -> PathBuf {
    base_dir().join(room_id)
}

/// Private files directory of the Android app process.
#[cfg(target_os = "android")]
fn android_files_dir() -> Option<PathBuf> {
    let package = std::fs::read_to_string("/proc/self/cmdline")
        .ok()
        .and_then(|cmdline| {
            cmdline
                .split('\0')
                .next()
                .map(str::trim)
                .and_then(|name| name.split(':').next())
                .filter(|name| {
                    !name.is_empty()
                        && name
                            .bytes()
                            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'.' || byte == b'_')
                })
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "ru.volna.volna".to_owned());
    let path = PathBuf::from(format!("/data/user/0/{package}/files"));
    Some(if path.is_dir() {
        path
    } else {
        PathBuf::from(format!("/data/data/{package}/files"))
    })
}

impl LocalStore {
    /// Try to open the encrypted room file in `dir` with `password`.
    /// Returns `Ok(None)` when no room data exists yet.
    pub fn open(dir: &Path, room_id: &str, password: &str) -> Result<Option<LocalStore>> {
        let path = dir.join("room.enc");
        if !path.exists() {
            return Ok(None);
        }
        let bytes = std::fs::read(&path).context("не удалось прочитать локальные данные комнаты")?;
        let store_key = derive_store_key(password, room_id, PASSWORD_ITERATIONS);
        let plain = open_aes(&store_key, store_aad(room_id).as_bytes(), &bytes)
            .map_err(|_| anyhow!("неверный пароль или повреждённые локальные данные комнаты"))?;
        let data: StoredFile =
            serde_json::from_slice(&plain).context("повреждённые локальные данные комнаты")?;
        if data.room_id != room_id {
            bail!("локальные данные относятся к другой комнате");
        }
        if data.version != 1 {
            bail!("неподдерживаемая версия локальных данных");
        }
        Ok(Some(LocalStore {
            dir: dir.to_path_buf(),
            store_key,
            data,
        }))
    }

    /// Create a fresh in-memory store bound to `password`. Call [`Self::persist`]
    /// to actually write it to disk.
    pub fn create(password: &str, data: StoredFile) -> LocalStore {
        let store_key = derive_store_key(password, &data.room_id, PASSWORD_ITERATIONS);
        LocalStore {
            dir: room_dir(&data.room_id),
            store_key,
            data,
        }
    }

    /// Atomically write room.enc and summary.json.
    pub fn persist(&self) -> Result<()> {
        std::fs::create_dir_all(&self.dir).context("не удалось создать каталог данных")?;
        let plain = serde_json::to_vec(&self.data)?;
        let sealed = seal_aes(&self.store_key, store_aad(&self.data.room_id).as_bytes(), &plain)?;
        let tmp = self.dir.join("room.enc.tmp");
        std::fs::write(&tmp, &sealed).context("не удалось записать локальные данные")?;
        std::fs::rename(&tmp, self.dir.join("room.enc"))
            .context("не удалось сохранить локальные данные")?;
        let summary = StoredSummary {
            room_id: self.data.room_id.clone(),
            link: self.data.link.clone(),
            role: self.data.role,
            nickname: self.data.nickname.clone(),
            member_id: self.data.member_id.clone(),
            updated_at_ms: unix_ms(),
            messages: self.data.history.len(),
        };
        let tmp_summary = self.dir.join("summary.json.tmp");
        if std::fs::write(&tmp_summary, serde_json::to_vec(&summary)?).is_ok() {
            let _ = std::fs::rename(&tmp_summary, self.dir.join("summary.json"));
        }
        Ok(())
    }

    /// Append a base64 MGS1 frame to local history (bounded).
    pub fn push_frame(&mut self, frame_b64: &str) {
        self.data.history.push(frame_b64.to_owned());
        if self.data.history.len() > MAX_STORED_FRAMES {
            let excess = self.data.history.len() - MAX_STORED_FRAMES;
            self.data.history.drain(..excess);
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct RoomIdentity {
    #[serde(default)]
    member_key: String,
    #[serde(default)]
    own_ids: Vec<String>,
}

fn identities_path() -> PathBuf {
    base_dir().join(".room_identities.json")
}

fn read_identities() -> BTreeMap<String, RoomIdentity> {
    std::fs::read(identities_path())
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

/// Remember the device identity (member_key + former member ids) for a room
/// outside the room directory, so deleting the saved room still lets this
/// device recognise its own messages after rejoining.
pub fn remember_room_identity(room_id: &str, member_key: &str, own_ids: &[String]) {
    if room_id.is_empty() {
        return;
    }
    let mut map = read_identities();
    let entry = map.entry(room_id.to_owned()).or_default();
    if !member_key.trim().is_empty() {
        entry.member_key = member_key.trim().to_owned();
    }
    for id in own_ids {
        if !id.is_empty() && !entry.own_ids.iter().any(|known| known == id) {
            if entry.own_ids.len() >= 64 {
                entry.own_ids.remove(0);
            }
            entry.own_ids.push(id.clone());
        }
    }
    if let Ok(bytes) = serde_json::to_vec(&map) {
        let _ = atomic_write(&identities_path(), &bytes);
    }
}

pub fn load_room_identity(room_id: &str) -> Option<(String, Vec<String>)> {
    let map = read_identities();
    map.get(room_id)
        .map(|entry| (entry.member_key.clone(), entry.own_ids.clone()))
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!("tmp-{}", super::crypto::random_hex(4)));
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path).or_else(|_| {
        let _ = std::fs::remove_file(&tmp);
        Ok(())
    })
}

/// Remove every local file of a room.
pub fn delete_room_dir(room_id: &str) -> Result<()> {
    let dir = room_dir(room_id);
    if dir.exists() {
        std::fs::remove_dir_all(&dir).context("не удалось удалить локальные данные комнаты")?;
    }
    Ok(())
}

/// List saved rooms (newest first). Corrupt summaries are skipped.
pub fn list_saved() -> Vec<StoredSummary> {
    let base = base_dir();
    let Ok(entries) = std::fs::read_dir(&base) else {
        return Vec::new();
    };
    let mut rooms = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path().join("summary.json");
        let Ok(bytes) = std::fs::read(path) else {
            continue;
        };
        if let Ok(summary) = serde_json::from_slice::<StoredSummary>(&bytes) {
            if summary.room_id == entry.file_name().to_string_lossy() {
                rooms.push(summary);
            }
        }
    }
    rooms.sort_by(|left, right| right.updated_at_ms.cmp(&left.updated_at_ms));
    rooms
}

/// Derive a `room_id` from a join hash without needing the full link. Kept
/// for tests and callers that already validated the link.
pub fn room_id_from_hash(hash: &str) -> String {
    hex::encode(&sha256(format!("volna:room:v1:{hash}").as_bytes())[..16])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rooms::crypto::random_hex;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("volna-chat-store-test-{tag}-{}", random_hex(6)));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sample(room_id: &str) -> StoredFile {
        StoredFile {
            version: 1,
            room_id: room_id.into(),
            link: "https://vk.com/call/join/abc".into(),
            role: Role::Owner,
            member_id: "owner-1".into(),
            nickname: "Алиса".into(),
            owner_id: "owner-1".into(),
            room_key: hex::encode([5u8; 32]),
            known_names: BTreeMap::from([("owner-1".to_owned(), "Алиса".to_owned())]),
            history: vec!["AAAA".into()],
            own_ids: Vec::new(),
            admins: Vec::new(),
            banned: Vec::new(),
            banned_keys: Vec::new(),
            member_key: String::new(),
            nickname_owners: BTreeMap::new(),
            avatars: BTreeMap::new(),
            bios: BTreeMap::new(),
            pinned_ids: Vec::new(),
            personal: false,
        }
    }

    #[test]
    fn store_round_trip_and_wrong_password_rejected() {
        let base = temp_dir("rt");
        let dir = base.join("room");
        let room_id = "0123456789abcdef0123456789abcdef";
        let store = LocalStore::create("пароль-123", sample(room_id));
        // Redirect the physical directory for this test (LocalStore::create
        // targets the global base dir; rebind it here).
        let mut store = store;
        store.dir = dir.clone();
        store.persist().unwrap();

        assert!(dir.join("room.enc").exists());
        assert!(dir.join("summary.json").exists());
        // Ciphertext must not contain the plaintext nickname.
        let raw = std::fs::read(dir.join("room.enc")).unwrap();
        assert!(!raw.windows("Алиса".len()).any(|window| window == "Алиса".as_bytes()));

        let opened = LocalStore::open(&dir, room_id, "пароль-123").unwrap().unwrap();
        assert_eq!(opened.data.nickname, "Алиса");
        assert_eq!(opened.data.room_key_bytes().unwrap(), [5u8; 32]);
        assert_eq!(opened.data.history, vec!["AAAA".to_string()]);

        assert!(LocalStore::open(&dir, room_id, "неверный").is_err());
        assert!(LocalStore::open(&dir, "ffffffffffffffffffffffffffffffff", "пароль-123").is_err());
        assert!(LocalStore::open(&base.join("missing"), room_id, "пароль-123").unwrap().is_none());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn own_member_ids_survive_guest_reentry() {
        let mut data = sample("0123456789abcdef0123456789abcdef");
        data.member_id = "guest-2".into();
        data.own_ids = vec!["guest-1".into()];
        // Frames from the previous guest id and the current one are "mine".
        assert!(data.is_own("guest-1"));
        assert!(data.is_own("guest-2"));
        assert!(!data.is_own("guest-3"));
        data.mark_own("guest-3");
        assert!(data.is_own("guest-3"));
        data.mark_own("guest-3");
        assert_eq!(data.own_ids.len(), 2);

        // Older saved room files have no `own_ids`: serde default keeps them
        // readable and the current member id can be carried over.
        let legacy = r#"{"version":1,"room_id":"r","link":"l","role":"guest","member_id":"guest-old","nickname":"n","owner_id":"o","room_key":"","known_names":{},"history":[]}"#;
        let mut old: StoredFile = serde_json::from_str(legacy).unwrap();
        assert!(old.is_own("guest-old"));
        old.mark_own("guest-old");
        assert_eq!(old.own_ids, vec!["guest-old".to_owned()]);
    }

    #[test]
    fn history_is_bounded() {
        let mut data = sample("0123456789abcdef0123456789abcdef");
        data.history.clear();
        let mut store = LocalStore::create("pass", data);
        for index in 0..(MAX_STORED_FRAMES + 10) {
            store.push_frame(&format!("frame-{index}"));
        }
        assert_eq!(store.data.history.len(), MAX_STORED_FRAMES);
        assert_eq!(store.data.history[0], "frame-10");
        assert_eq!(
            store.data.history[MAX_STORED_FRAMES - 1],
            format!("frame-{}", MAX_STORED_FRAMES + 9)
        );
    }
}
