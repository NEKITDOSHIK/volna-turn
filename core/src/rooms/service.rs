// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
//! Chat session director: mesh peer state machine, VK call setup, TURN
//! relay-to-relay links and the UI-facing snapshot.
//!
//! Architecture:
//! * Every participant joins the VK call to obtain VK Calls signaling
//!   (`custom-data` over the signaling WebSocket) and TURN credentials.
//! * A joining member reserves a TURN relay and sends a password-sealed
//!   `JoinRequest` via signaling. The admission host (the owner, or an elected
//!   admin/first member when the room is ownerless) approves it, binds its
//!   relay to the joiner's relay, wraps the room key to the joiner's X25519
//!   key, sends `JoinApproved`, then `Welcome` + history over the first link.
//! * The joiner then establishes a direct reliable encrypted link (TURN
//!   ChannelData) to every other member (`PeerJoin`/`PeerReady`). Chat frames,
//!   attachments and deletions are sent by the origin directly to every peer;
//!   there is no relay hub, so the room keeps working when the owner leaves.
//! * All room data is stored locally encrypted with the room password; local
//!   history is wiped on exit and re-sent by any participant on re-entry.

use super::attachments::{
    self, AttachmentState, CHUNK_RAW_BYTES,
};
use super::crypto::{decode_b64, encode_b64, seal_signal, KeyPair};
use super::events::{Command, Event, Message};
use super::protocol::{
    ATTACHMENT_BINARY_MAGIC, AttachmentChunk, AttachmentMeta, ChatEdit, ChatPayload, ChatReply,
    LinkMessage, RosterEntry, SignalPayload, decode_attachment_binary, normalize_nickname,
    validate_password, validate_text, PROTOCOL_VERSION,
};
use super::room::{parse_room_link, unix_ms, RoomLink, MAX_MEMBERS};
use super::signaling::SignalHandle;
use super::store::{delete_room_dir, list_saved, room_dir, LocalStore, Role, StoredFile};
use super::turn_link::LinkHandle;
use crate::net::turn::TurnAllocation;
use crate::vk::{CallJoin, TurnCredentials};
use anyhow::{bail, Context, Result};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot};

mod handlers;

/// How many messages are kept in the live UI snapshot (the encrypted store
/// keeps up to [`MAX_STORED_FRAMES`]).
const MAX_UI_MESSAGES: usize = 500;
/// How often a waiting guest repeats its `JoinRequest` over VK signaling.
pub(super) const RESEND_INTERVAL: Duration = Duration::from_secs(3);
const COMMAND_TIMEOUT: Duration = Duration::from_secs(15);
/// Внутренний префикс пароля, которым UI помечает личные чаты. В ядро
/// попадает только через существующий вызов create/join, поэтому не требует
/// изменения FFI; из самого пароля префикс вырезается до проверки и вывода
/// ключа.
pub(super) const PERSONAL_PASSWORD_PREFIX: &str = "\u{1}volna:personal:";

pub(super) fn split_password_marker(password: &str) -> (&str, bool) {
    match password.strip_prefix(PERSONAL_PASSWORD_PREFIX) {
        Some(rest) => (rest, true),
        None => (password, false),
    }
}

#[derive(Clone, Serialize, Default)]
pub struct UiSnapshot {
    pub revision: u64,
    /// idle | preparing | waiting_approval | connecting | connected | failed
    pub phase: String,
    /// owner | guest
    pub role: Option<String>,
    pub room_id: Option<String>,
    pub link: Option<String>,
    pub nickname: Option<String>,
    pub member_id: Option<String>,
    pub owner_id: Option<String>,
    pub owner_nickname: Option<String>,
    pub members: Vec<UiMember>,
    pub max_members: usize,
    /// Whether this member currently handles join requests (owner, or the
    /// elected host in an ownerless room).
    pub can_approve: bool,
    /// True when the room has no owner (the original owner has left).
    pub ownerless: bool,
    /// Nicknames of peers currently typing.
    pub typing: Vec<String>,
    /// Pinned message ids (newest first).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pinned_ids: Vec<String>,
    /// Queued incoming WebRTC call signals for the UI.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub call_signals: Vec<UiCallSignal>,
    /// TURN credentials for WebRTC ICE (personal calls).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_username: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_password: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub turn_servers: Vec<String>,
    pub pending: Vec<UiPending>,
    pub messages: Vec<UiMessage>,
    pub status: Option<String>,
    pub error: Option<String>,
}

#[derive(Clone, Serialize)]
pub struct UiMember {
    pub id: String,
    pub nickname: String,
    pub is_owner: bool,
    pub is_admin: bool,
    pub online: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub avatar: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bio: Option<String>,
}

#[derive(Clone, Serialize)]
pub struct UiPending {
    pub instance_id: String,
    pub nickname: String,
    pub requested_at_ms: u64,
}

#[derive(Clone, Serialize)]
pub struct UiMessage {
    pub id: String,
    pub sender_id: String,
    pub nickname: String,
    pub text: String,
    pub sent_at_ms: u64,
    pub mine: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attachment: Option<UiAttachment>,
    /// Quoted message for replies.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply: Option<UiReply>,
    /// Outgoing delivery state: sending | sent | delivered | read | cancelled | failed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// True when the author edited the message text after sending.
    pub edited: bool,
}

#[derive(Clone, Serialize)]
pub struct UiCallSignal {
    pub id: u64,
    pub from_id: String,
    pub data: String,
}

#[derive(Clone, Serialize)]
pub struct UiReply {
    pub sender_id: String,
    pub nickname: String,
    pub preview: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
}

#[derive(Clone, Serialize)]
pub struct UiAttachment {
    pub id: String,
    pub kind: String,
    pub name: String,
    pub mime: String,
    pub size: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    pub complete: bool,
    pub cancelled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    pub received: u32,
    pub chunks: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Phase {
    Preparing,
    WaitingApproval,
    Connecting,
    Connected,
    Failed,
}

impl Phase {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Preparing => "preparing",
            Self::WaitingApproval => "waiting_approval",
            Self::Connecting => "connecting",
            Self::Connected => "connected",
            Self::Failed => "failed",
        }
    }
}

pub(super) struct GuestPendingNet {
    pub(super) allocation: Arc<TurnAllocation>,
    pub(super) keys: KeyPair,
    pub(super) request_blob: String,
    pub(super) last_sent: Instant,
}

pub(super) struct PeerLinkState {
    pub(super) instance_id: String,
    pub(super) member_key: String,
    pub(super) link: LinkHandle,
    pub(super) last_seq: u64,
    /// Sealed `JoinApproved` blob kept by the admission host so a repeated
    /// `JoinRequest` from an already approved member gets the same answer.
    pub(super) approval_blob: String,
}

/// Newly joined member's pending outgoing direct link to an existing peer.
pub(super) struct PeerOffer {
    pub(super) allocation: Option<Arc<TurnAllocation>>,
    pub(super) relay_addr: Option<SocketAddr>,
    pub(super) last_sent: Option<Instant>,
    pub(super) started_at: Instant,
}

/// Incoming mesh link accepted from a joiner (`peer_accepting` map value).
pub(super) struct PeerAccepting {
    pub(super) instance_id: String,
}

pub(super) struct PendingRequest {
    pub(super) instance_id: String,
    pub(super) nickname: String,
    pub(super) member_key: String,
    pub(super) pubkey: [u8; 32],
    pub(super) relay_addr: SocketAddr,
    pub(super) requested_at_ms: u64,
    /// Time the last repeated `JoinRequest` was seen (a waiting guest repeats
    /// it every few seconds, so stale pending entries can be dropped).
    pub(super) last_seen_ms: u64,
}

pub(super) struct ActiveSession {
    pub(super) generation: u64,
    pub(super) role: Role,
    pub(super) room_link: RoomLink,
    pub(super) nickname: String,
    pub(super) password_key: [u8; 32],
    pub(super) room_key: [u8; 32],
    /// Owner: own member id. Guest: assigned by the owner on approval.
    pub(super) member_id: String,
    /// Member id of the owner (same as `member_id` on the owner side).
    pub(super) owner_id: String,
    pub(super) owner_nickname: String,
    pub(super) owner_relay: Option<SocketAddr>,
    /// Our own signaling instance id.
    pub(super) instance_id: String,
    pub(super) owner_instance_id: String,
    pub(super) owner_signal_id: Option<String>,
    /// Timestamp used to resolve two owners claiming the same VK call link.
    pub(super) claim_started_at_ms: u64,
    /// VK call bundle used to reconnect signaling after long sessions.
    pub(super) call: Option<CallJoin>,
    pub(super) signaling_reconnecting: bool,
    pub(super) signal: Option<SignalHandle>,
    /// TURN credentials used for per-peer allocations.
    pub(super) turn: Option<TurnCredentials>,
    /// Guest: resources held while waiting for approval.
    pub(super) guest_net: Option<GuestPendingNet>,
    /// Guest: member id of the member who admitted us (our first direct link).
    pub(super) approver_id: String,
    /// Guest: whether the initial link to the approver has been established.
    pub(super) approver_connected: bool,
    /// Direct reliable links to every connected peer, keyed by member id.
    pub(super) peer_links: HashMap<String, PeerLinkState>,
    /// Outgoing mesh links we are currently allocating/offering.
    pub(super) peer_offers: HashMap<String, PeerOffer>,
    /// Outgoing mesh links whose PeerReady arrived and whose link is starting.
    pub(super) peer_connecting: HashSet<String>,
    /// Incoming mesh links being set up by existing members.
    pub(super) peer_accepting: HashMap<String, PeerAccepting>,
    /// Reply target selected in the composer (message id).
    pub(super) reply_draft: Option<String>,
    /// Peers currently typing: peer id -> typing expires at.
    pub(super) typing: HashMap<String, Instant>,
    /// Incoming message ids for which a read receipt was already sent.
    pub(super) read_sent: HashSet<String>,
    /// Member id -> compressed avatar JPEG (base64).
    pub(super) avatars: BTreeMap<String, String>,
    /// Member id -> short profile description.
    pub(super) bios: BTreeMap<String, String>,
    /// Incoming WebRTC call signals waiting for the UI.
    pub(super) call_signals: Vec<UiCallSignal>,
    pub(super) next_call_signal_id: u64,
    /// Pinned message ids (newest first).
    pub(super) pinned_ids: Vec<String>,
    /// Personal (two-person) chat: re-entry resumes directly without approval.
    pub(super) personal: bool,
    /// True for a personal-chat session resumed directly from the local store
    /// (it requests history from connected peers once a mesh link is ready).
    pub(super) resumed: bool,
    /// Throttled attachment resume state: attachment id -> (last request, attempts).
    pub(super) resume_requested: HashMap<String, (Instant, u32)>,
    /// Last progress observation for incomplete attachments:
    /// attachment id -> (chunks received, time of last change).
    pub(super) resume_progress: HashMap<String, (u32, Instant)>,
    /// Mesh reconnect backoff: peer id -> (next attempt, current delay secs).
    pub(super) peer_retry: HashMap<String, (Instant, u64)>,
    pub(super) members: Vec<RosterEntry>,
    pub(super) known_names: BTreeMap<String, String>,
    pub(super) pending: Vec<PendingRequest>,
    pub(super) store: Option<LocalStore>,
    pub(super) store_persisted: bool,
    pub(super) messages: Vec<UiMessage>,
    pub(super) attachments: HashMap<String, AttachmentState>,
    pub(super) admins: Vec<String>,
    pub(super) banned: Vec<String>,
    pub(super) banned_keys: Vec<String>,
    /// Normalized nickname -> owning device member_key (owner-side registry).
    pub(super) nickname_owners: BTreeMap<String, String>,
    pub(super) deleted_ids: HashSet<String>,
    pub(super) next_seq: u64,
    pub(super) phase: Phase,
    pub(super) status: Option<String>,
    pub(super) error: Option<String>,
}

impl ActiveSession {
    pub(super) fn new_owner(
        generation: u64,
        room_link: Option<RoomLink>,
        nickname: String,
        owner_id: String,
        owner_instance_id: String,
        room_key: [u8; 32],
    ) -> Self {
        let room_link = room_link.unwrap_or(RoomLink {
            link: String::new(),
            join_hash: String::new(),
            room_id: String::new(),
        });
        Self {
            generation,
            role: Role::Owner,
            room_link,
            nickname,
            password_key: [0u8; 32],
            room_key,
            member_id: owner_id.clone(),
            owner_id,
            owner_nickname: String::new(),
            owner_relay: None,
            instance_id: owner_instance_id.clone(),
            owner_instance_id,
            owner_signal_id: None,
            claim_started_at_ms: 0,
            call: None,
            signaling_reconnecting: false,
            signal: None,
            turn: None,
            guest_net: None,
            approver_id: String::new(),
            approver_connected: false,
            peer_links: HashMap::new(),
            peer_offers: HashMap::new(),
            peer_connecting: HashSet::new(),
            peer_accepting: HashMap::new(),
            reply_draft: None,
            typing: HashMap::new(),
            read_sent: HashSet::new(),
            avatars: BTreeMap::new(),
            bios: BTreeMap::new(),
            call_signals: Vec::new(),
            next_call_signal_id: 1,
            pinned_ids: Vec::new(),
            personal: false,
            resumed: false,
            resume_requested: HashMap::new(),
            resume_progress: HashMap::new(),
            peer_retry: HashMap::new(),
            members: Vec::new(),
            known_names: BTreeMap::new(),
            pending: Vec::new(),
            store: None,
            store_persisted: false,
            messages: Vec::new(),
            attachments: HashMap::new(),
            admins: Vec::new(),
            banned: Vec::new(),
            banned_keys: Vec::new(),
            nickname_owners: BTreeMap::new(),
            deleted_ids: HashSet::new(),
            next_seq: 1,
            phase: Phase::Preparing,
            status: None,
            error: None,
        }
    }

    pub(super) fn new_guest(
        generation: u64,
        room_link: RoomLink,
        nickname: String,
        instance_id: String,
    ) -> Self {
        Self {
            generation,
            role: Role::Guest,
            room_link,
            nickname,
            password_key: [0u8; 32],
            room_key: [0u8; 32],
            member_id: String::new(),
            owner_id: String::new(),
            owner_nickname: String::new(),
            owner_relay: None,
            instance_id,
            owner_instance_id: String::new(),
            owner_signal_id: None,
            claim_started_at_ms: 0,
            call: None,
            signaling_reconnecting: false,
            signal: None,
            turn: None,
            guest_net: None,
            approver_id: String::new(),
            approver_connected: false,
            peer_links: HashMap::new(),
            peer_offers: HashMap::new(),
            peer_connecting: HashSet::new(),
            peer_accepting: HashMap::new(),
            reply_draft: None,
            typing: HashMap::new(),
            read_sent: HashSet::new(),
            avatars: BTreeMap::new(),
            bios: BTreeMap::new(),
            call_signals: Vec::new(),
            next_call_signal_id: 1,
            pinned_ids: Vec::new(),
            personal: false,
            resumed: false,
            resume_requested: HashMap::new(),
            resume_progress: HashMap::new(),
            peer_retry: HashMap::new(),
            members: Vec::new(),
            known_names: BTreeMap::new(),
            pending: Vec::new(),
            store: None,
            store_persisted: false,
            messages: Vec::new(),
            attachments: HashMap::new(),
            admins: Vec::new(),
            banned: Vec::new(),
            banned_keys: Vec::new(),
            nickname_owners: BTreeMap::new(),
            deleted_ids: HashSet::new(),
            next_seq: 1,
            phase: Phase::Preparing,
            status: None,
            error: None,
        }
    }

    pub(super) fn push_message(&mut self, message: UiMessage) {
        self.messages.push(message);
        if self.messages.len() > MAX_UI_MESSAGES {
            let excess = self.messages.len() - MAX_UI_MESSAGES;
            self.messages.drain(..excess);
        }
    }

    /// Whether the owner is currently present in the room.
    pub(super) fn has_owner(&self) -> bool {
        !self.owner_id.is_empty()
            && self.members.iter().any(|entry| entry.id == self.owner_id)
    }

    /// The member that handles join requests: the owner while present,
    /// otherwise the first admin (by member id) or the earliest member by id.
    pub(super) fn is_approver(&self) -> bool {
        if self.phase != Phase::Connected || self.member_id.is_empty() {
            return false;
        }
        if self.role == Role::Owner && self.has_owner() {
            return true;
        }
        if self.has_owner() {
            return false;
        }
        // Only reachable peers participate in the deterministic host election;
        // a disconnected ghost can never become the host.
        let online = |id: &str| id == self.member_id || self.peer_links.contains_key(id);
        if let Some(admin) = self
            .members
            .iter()
            .filter(|entry| self.admins.iter().any(|id| id == &entry.id) && online(&entry.id))
            .map(|entry| entry.id.as_str())
            .min()
        {
            return admin == self.member_id;
        }
        self.members
            .iter()
            .filter(|entry| online(&entry.id))
            .map(|entry| entry.id.as_str())
            .min()
            .is_some_and(|id| id == self.member_id)
    }

    /// Keep per-peer member keys in sync with the shared nickname registry.
    pub(super) fn refresh_peer_keys(&mut self) {
        for (peer_id, state) in self.peer_links.iter_mut() {
            if state.member_key.trim().is_empty()
                && let Some(nickname) = self.known_names.get(peer_id)
                && let Some(key) = self.nickname_owners.get(&nickname.trim().to_lowercase())
            {
                state.member_key = key.clone();
            }
        }
    }
}

/// State shared with [`ChatService::poll`] so polling does not involve the
/// director actor.
pub(super) struct SharedUi {
    pub(super) revision: u64,
    pub(super) json: String,
}

/// Cheap-clone façade over the director actor.
pub struct ChatService {
    tx: mpsc::UnboundedSender<Message>,
    shared: Arc<Mutex<SharedUi>>,
}

impl ChatService {
    /// Process-wide singleton; lazily starts the director on a dedicated
    /// background runtime thread.
    pub fn global() -> &'static ChatService {
        static SERVICE: OnceLock<ChatService> = OnceLock::new();
        SERVICE.get_or_init(ChatService::start)
    }

    fn start() -> ChatService {
        let (tx, rx) = mpsc::unbounded_channel::<Message>();
        let shared = Arc::new(Mutex::new(SharedUi {
            revision: 0,
            json: String::new(),
        }));
        publish(&shared, None);
        let director = Director {
            tx: tx.clone(),
            shared: shared.clone(),
            session: None,
            next_generation: 1,
            uploads: HashMap::new(),
        };
        // `chat_poll` is a synchronous FRB call executed on the bridge's
        // thread pool, i.e. without a Tokio runtime context, so the director
        // must not depend on an ambient runtime. A dedicated runtime thread
        // also keeps the actor alive for the whole process lifetime instead
        // of being tied to whichever runtime happened to call first.
        let spawned = std::thread::Builder::new()
            .name("volna-director".to_owned())
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime,
                    Err(error) => {
                        crate::log_error!(
                            "[chat] не удалось создать runtime директора: {error}"
                        );
                        return;
                    }
                };
                runtime.block_on(director.run(rx));
            });
        if let Err(error) = spawned {
            crate::log_error!("[chat] не удалось запустить поток директора: {error}");
        }
        ChatService { tx, shared }
    }

    async fn request<F>(&self, build: F) -> Result<(), String>
    where
        F: FnOnce(oneshot::Sender<Result<(), String>>) -> Command,
    {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(Message::Command(build(reply_tx)))
            .map_err(|_| "сервис чата остановлен".to_owned())?;
        match tokio::time::timeout(COMMAND_TIMEOUT, reply_rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err("сервис чата не ответил".to_owned()),
            Err(_) => Err("сервис чата не отвечает".to_owned()),
        }
    }

    pub async fn create_room(
        &self,
        access_token: String,
        link: Option<String>,
        nickname: String,
        password: String,
    ) -> Result<(), String> {
        self.request(|reply| Command::CreateRoom {
            access_token,
            link,
            nickname,
            password,
            reply,
        })
        .await
    }

    pub async fn join_room(
        &self,
        access_token: String,
        link: String,
        nickname: String,
        password: String,
    ) -> Result<(), String> {
        self.request(|reply| Command::JoinRoom {
            access_token,
            link,
            nickname,
            password,
            reply,
        })
        .await
    }

    pub async fn approve(&self, instance_id: String) -> Result<(), String> {
        self.request(|reply| Command::Approve {
            instance_id,
            reply,
        })
        .await
    }

    pub async fn reject(&self, instance_id: String) -> Result<(), String> {
        self.request(|reply| Command::Reject {
            instance_id,
            reply,
        })
        .await
    }

    pub async fn send_text(&self, text: String) -> Result<(), String> {
        self.request(|reply| Command::SendText { text, reply }).await
    }

    pub async fn send_attachment(
        &self,
        kind: String,
        name: String,
        mime: String,
        data: Vec<u8>,
        duration_ms: u64,
    ) -> Result<(), String> {
        self.request(|reply| Command::SendAttachment {
            kind,
            name,
            mime,
            data,
            duration_ms,
            reply,
        })
        .await
    }

    pub async fn cancel_upload(&self, upload_id: String) -> Result<(), String> {
        self.request(|reply| Command::CancelUpload { upload_id, reply })
            .await
    }

    pub async fn room_action(
        &self,
        action: String,
        target: String,
        flag: bool,
    ) -> Result<(), String> {
        self.request(|reply| Command::RoomAction {
            action,
            target,
            flag,
            reply,
        })
        .await
    }

    pub async fn disconnect(&self) -> Result<(), String> {
        self.request(|reply| Command::Disconnect { reply }).await
    }

    /// Returns the full UI snapshot JSON when `since_revision` is stale, or
    /// `{"unchanged":true,"revision":N}` when nothing changed.
    pub fn poll(&self, since_revision: u64) -> String {
        let guard = self.shared.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if since_revision == guard.revision && guard.revision > 0 {
            format!("{{\"unchanged\":true,\"revision\":{}}}", guard.revision)
        } else {
            guard.json.clone()
        }
    }
}

pub(super) struct Director {
    pub(super) tx: mpsc::UnboundedSender<Message>,
    pub(super) shared: Arc<Mutex<SharedUi>>,
    pub(super) session: Option<ActiveSession>,
    pub(super) next_generation: u64,
    /// Active outgoing attachment upload tasks keyed by attachment id.
    pub(super) uploads: HashMap<String, tokio::task::AbortHandle>,
}

impl Director {
    async fn run(mut self, mut rx: mpsc::UnboundedReceiver<Message>) {
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        tick.tick().await;
        loop {
            tokio::select! {
                message = rx.recv() => match message {
                    Some(message) => self.on_message(message),
                    None => break,
                },
                _ = tick.tick() => self.on_tick(),
            }
        }
    }

    pub(super) fn publish_ui(&self) {
        publish(&self.shared, self.session.as_ref());
    }
}

/// Publish a fresh snapshot to pollers (increments the revision).
pub(super) fn publish(shared: &Arc<Mutex<SharedUi>>, session: Option<&ActiveSession>) {
    let mut guard = shared.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.revision = guard.revision.wrapping_add(1);
    let snapshot = build_snapshot(session, guard.revision);
    guard.json = serde_json::to_string(&snapshot)
        .unwrap_or_else(|_| "{\"phase\":\"idle\",\"max_members\":20}".to_owned());
}

fn build_snapshot(session: Option<&ActiveSession>, revision: u64) -> UiSnapshot {
    let Some(session) = session else {
        return UiSnapshot {
            revision,
            phase: "idle".to_owned(),
            max_members: MAX_MEMBERS,
            ..Default::default()
        };
    };
    let members = session
        .members
        .iter()
        .map(|entry| UiMember {
            id: entry.id.clone(),
            nickname: entry.nickname.clone(),
            is_owner: entry.is_owner,
            is_admin: session.admins.contains(&entry.id),
            online: entry.id == session.member_id
                || session.peer_links.contains_key(&entry.id),
            avatar: session
                .avatars
                .get(&entry.id)
                .filter(|avatar| !avatar.trim().is_empty())
                .cloned(),
            bio: session
                .bios
                .get(&entry.id)
                .filter(|bio| !bio.trim().is_empty())
                .cloned(),
        })
        .collect();
    let now = Instant::now();
    let typing = session
        .typing
        .iter()
        .filter(|(peer_id, until)| **until > now && session.peer_links.contains_key(*peer_id))
        .map(|(peer_id, _)| {
            session
                .known_names
                .get(peer_id)
                .cloned()
                .unwrap_or_else(|| peer_id.clone())
        })
        .collect();
    let can_approve = session.is_approver();
    let pending = if can_approve {
        session
            .pending
            .iter()
            .map(|request| UiPending {
                instance_id: request.instance_id.clone(),
                nickname: request.nickname.clone(),
                requested_at_ms: request.requested_at_ms,
            })
            .collect()
    } else {
        Vec::new()
    };
    let ownerless = !session.has_owner();
    let (turn_username, turn_password, turn_servers) = match session.turn.as_ref() {
        Some(turn) => (
            Some(turn.username.to_string()),
            Some(turn.password.to_string()),
            turn.server_addresses
                .iter()
                .map(|value| value.to_string())
                .collect(),
        ),
        None => (None, None, Vec::new()),
    };
    UiSnapshot {
        revision,
        phase: session.phase.as_str().to_owned(),
        role: Some(match session.role {
            Role::Owner => "owner".to_owned(),
            Role::Guest => "guest".to_owned(),
        }),
        room_id: (!session.room_link.room_id.is_empty()).then(|| session.room_link.room_id.clone()),
        link: (!session.room_link.link.is_empty()).then(|| session.room_link.link.clone()),
        nickname: Some(session.nickname.clone()),
        member_id: (!session.member_id.is_empty()).then(|| session.member_id.clone()),
        owner_id: (!session.owner_id.is_empty()).then(|| session.owner_id.clone()),
        owner_nickname: (!session.owner_nickname.is_empty()).then(|| session.owner_nickname.clone()),
        members,
        max_members: MAX_MEMBERS,
        can_approve,
        ownerless,
        typing,
        pinned_ids: session.pinned_ids.clone(),
        call_signals: session.call_signals.clone(),
        turn_username,
        turn_password,
        turn_servers,
        pending,
        messages: session.messages.clone(),
        status: session.status.clone(),
        error: session.error.clone(),
    }
}

// ---------------------------------------------------------------------------
// Shared helpers used by the director handlers
// ---------------------------------------------------------------------------

pub(super) fn err_text(error: anyhow::Error) -> String {
    format!("{error:#}")
}

pub(super) fn fail_session(session: &mut ActiveSession, reason: String) {
    if session.phase == Phase::Failed {
        return;
    }
    crate::log_error!("[chat] сессия завершена с ошибкой: {reason}");
    session.phase = Phase::Failed;
    session.error = Some(reason);
    session.status = None;
    session.guest_net = None;
    session.peer_offers.clear();
    session.peer_connecting.clear();
    session.peer_accepting.clear();
    session.typing.clear();
    session.call_signals.clear();
    session.pinned_ids.clear();
    session.reply_draft = None;
    for (_, state) in session.peer_links.drain() {
        state.link.shutdown();
    }
    session.signal = None;
    session.pending.clear();
}

pub(super) fn persist_session_store(session: &mut ActiveSession) -> bool {
    let result = match session.store.as_ref() {
        Some(store) => store.persist(),
        None => return false,
    };
    match result {
        Ok(()) => {
            session.store_persisted = true;
            if let Some(store) = session.store.as_ref()
                && store.data.role == Role::Guest
            {
                super::store::remember_room_identity(
                    &store.data.room_id,
                    &store.data.member_key,
                    &store.data.own_ids,
                );
            }
            true
        }
        Err(error) => {
            crate::log_error!("[chat] не удалось сохранить локальные данные: {error:#}");
            false
        }
    }
}

pub(super) fn send_signal_payload(
    signal: &SignalHandle,
    password_key: &[u8; 32],
    room_id: &str,
    payload: &SignalPayload,
) -> Result<(), String> {
    let json = serde_json::to_vec(payload).map_err(|error| error.to_string())?;
    let blob = seal_signal(password_key, room_id, &json).map_err(err_text)?;
    signal.send_custom_data(blob).map_err(err_text)
}

pub(super) fn send_link_message(link: &LinkHandle, message: &LinkMessage) -> Result<()> {
    let bytes = serde_json::to_vec(message)?;
    link.send(bytes)
}

/// Queue history frames in batches so one link message stays small.
pub(super) fn send_history(link: &LinkHandle, frames: Vec<String>) {
    const MAX_BATCH_BYTES: usize = 48_000;
    const MAX_BATCH_FRAMES: usize = 200;
    let mut batch: Vec<String> = Vec::new();
    let mut batch_bytes = 0usize;
    for frame in frames {
        if !batch.is_empty()
            && (batch_bytes + frame.len() > MAX_BATCH_BYTES || batch.len() >= MAX_BATCH_FRAMES)
        {
            let message = LinkMessage::History {
                v: PROTOCOL_VERSION,
                frames: std::mem::take(&mut batch),
                done: false,
            };
            if send_link_message(link, &message).is_err() {
                return;
            }
            batch_bytes = 0;
        }
        batch_bytes += frame.len();
        batch.push(frame);
    }
    if !batch.is_empty() {
        let message = LinkMessage::History {
            v: PROTOCOL_VERSION,
            frames: batch,
            done: false,
        };
        if send_link_message(link, &message).is_err() {
            return;
        }
    }
    let done = LinkMessage::History {
        v: PROTOCOL_VERSION,
        frames: Vec::new(),
        done: true,
    };
    let _ = send_link_message(link, &done);
}

pub(super) fn bye_bytes(reason: &str) -> Vec<u8> {
    serde_json::to_vec(&LinkMessage::Bye {
        v: PROTOCOL_VERSION,
        reason: reason.to_owned(),
    })
    .unwrap_or_default()
}

/// Seal one chat text message as a base64 `MGS1` frame.
pub(super) fn seal_chat_frame(
    room_id: &str,
    sender_id: &str,
    sequence: u64,
    text: &str,
    room_key: &[u8; 32],
    reply: Option<ChatReply>,
) -> Result<(String, u64)> {
    let sent_at_ms = unix_ms();
    let payload = ChatPayload {
        text: text.to_owned(),
        sent_at_ms,
        attachment: None,
        attachment_cancel: None,
        deleted_ids: Vec::new(),
        reply,
        edit: None,
    };
    let json = serde_json::to_vec(&payload)?;
    let frame = crate::rooms::frames::seal(room_id, sender_id, sequence, &json, room_key)?;
    Ok((encode_b64(&frame), sent_at_ms))
}

pub(super) fn attachment_kind_label(kind: &str) -> &'static str {
    match kind {
        "image" => "Фото",
        "video" => "Видео",
        "voice" => "Голосовое сообщение",
        _ => "Файл",
    }
}

pub(super) fn truncate_preview(text: &str, max_chars: usize) -> String {
    let cleaned = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if cleaned.chars().count() <= max_chars {
        return cleaned;
    }
    let mut out: String = cleaned.chars().take(max_chars).collect();
    out.push('…');
    out
}

pub(super) fn ui_reply(
    reply: Option<ChatReply>,
    known_names: &BTreeMap<String, String>,
) -> Option<UiReply> {
    let reply = reply?;
    let nickname = known_names
        .get(&reply.sender_id)
        .cloned()
        .unwrap_or_else(|| reply.sender_id.clone());
    Some(UiReply {
        sender_id: reply.sender_id,
        nickname,
        preview: reply.preview,
        kind: reply.kind,
    })
}

/// Decoded plaintext of one `MGS1` chat frame.
pub(super) struct DecodedChat {
    pub sender_id: String,
    pub sequence: u64,
    pub text: String,
    pub sent_at_ms: u64,
    pub attachment: Option<AttachmentChunk>,
    pub attachment_cancel: Option<String>,
    pub deleted_ids: Vec<String>,
    pub reply: Option<ChatReply>,
    pub edit: Option<ChatEdit>,
}

/// Open and validate a base64 `MGS1` frame.
pub(super) fn decode_chat_frame(
    room_id: &str,
    room_key: &[u8; 32],
    frame_b64: &str,
) -> Result<DecodedChat> {
    let bytes = decode_b64(frame_b64)?;
    let (room, sender, sequence, plain) = crate::rooms::frames::open(&bytes, room_key)?;
    if room != room_id {
        bail!("кадр относится к другой комнате");
    }
    if plain.starts_with(ATTACHMENT_BINARY_MAGIC) {
        let (attachment, sent_at_ms) = decode_attachment_binary(&plain)?;
        return Ok(DecodedChat {
            sender_id: sender,
            sequence,
            text: String::new(),
            sent_at_ms,
            attachment: Some(attachment),
            attachment_cancel: None,
            deleted_ids: Vec::new(),
            reply: None,
            edit: None,
        });
    }
    match serde_json::from_slice::<ChatPayload>(&plain) {
        Ok(payload) => Ok(DecodedChat {
            sender_id: sender,
            sequence,
            text: payload.text,
            sent_at_ms: payload.sent_at_ms,
            attachment: payload.attachment,
            attachment_cancel: payload.attachment_cancel,
            deleted_ids: payload.deleted_ids,
            reply: payload.reply,
            edit: payload.edit,
        }),
        Err(_) => Ok(DecodedChat {
            sender_id: sender,
            sequence,
            text: String::from_utf8(plain).context("некорректный текст сообщения")?,
            sent_at_ms: 0,
            attachment: None,
            attachment_cancel: None,
            deleted_ids: Vec::new(),
            reply: None,
            edit: None,
        }),
    }
}

pub(super) fn attachment_ui(room_id: &str, state: &AttachmentState) -> UiAttachment {
    let path = if !state.cancelled && (state.complete || state.local_ready) {
        attachments::media_path(room_id, &state.meta)
            .ok()
            .map(|path| path.to_string_lossy().into_owned())
    } else {
        None
    };
    UiAttachment {
        id: state.meta.id.clone(),
        kind: state.meta.kind.clone(),
        name: state.meta.name.clone(),
        mime: state.meta.mime.clone(),
        size: state.meta.size,
        duration_ms: (state.meta.kind == "voice" && state.meta.duration_ms > 0)
            .then_some(state.meta.duration_ms),
        complete: state.complete,
        cancelled: state.cancelled,
        path,
        received: state.received_count(),
        chunks: state.meta.chunk_count,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum IngestOutcome {
    Rejected,
    Text,
    Edit,
    AttachmentProgress,
    AttachmentCompleted,
    AttachmentCancelled,
    Deletion,
}

impl IngestOutcome {
    pub(super) fn accepted(self) -> bool {
        self != Self::Rejected
    }

    /// Text messages and finished/cancelled attachments are flushed to disk
    /// immediately; intermediate attachment chunks are persisted only when the
    /// next full save happens (or on completion/disconnect) to avoid rewriting
    /// the whole encrypted store for every chunk.
    pub(super) fn should_persist(self) -> bool {
        matches!(
            self,
            Self::Text
                | Self::Edit
                | Self::AttachmentCompleted
                | Self::AttachmentCancelled
                | Self::Deletion
        )
    }
}

/// Apply an edit control frame to a text message owned by `sender_id`.
/// Returns true when the message text actually changed.
pub(super) fn apply_edit(
    messages: &mut [UiMessage],
    deleted_ids: &HashSet<String>,
    sender_id: &str,
    edit: &ChatEdit,
) -> bool {
    if edit.id.is_empty() || deleted_ids.contains(&edit.id) {
        return false;
    }
    if validate_text(&edit.text).is_err() {
        return false;
    }
    let Some(message) = messages.iter_mut().find(|message| message.id == edit.id) else {
        return false;
    };
    if message.sender_id != sender_id || message.attachment.is_some() {
        return false;
    }
    if message.text == edit.text {
        return false;
    }
    message.text = edit.text.clone();
    message.edited = true;
    true
}

/// Remove one message (and its attachment file/state) as deleted for everyone.
pub(super) fn apply_deletion(
    messages: &mut Vec<UiMessage>,
    states: &mut HashMap<String, AttachmentState>,
    deleted_ids: &mut HashSet<String>,
    room_id: &str,
    id: &str,
) {
    if id.is_empty() {
        return;
    }
    deleted_ids.insert(id.to_owned());
    if let Some(index) = messages.iter().position(|message| message.id == id) {
        let message = messages.remove(index);
        if let Some(attachment) = message.attachment {
            if let Some(state) = states.remove(&attachment.id) {
                if let Ok(path) = attachments::media_path(room_id, &state.meta) {
                    let _ = std::fs::remove_file(path);
                }
            }
        }
    }
}

/// Apply one decoded chat frame (text or attachment chunk) to the session:
/// append it to the encrypted history, update attachment assembly and the
/// aggregated UI message.
pub(super) fn ingest_decoded_frame(
    session: &mut ActiveSession,
    frame_b64: &str,
    decoded: DecodedChat,
    mine: bool,
) -> IngestOutcome {
    if !decoded.deleted_ids.is_empty() {
        let room_id = session.room_link.room_id.clone();
        let already_stored = session
            .store
            .as_ref()
            .is_some_and(|store| store.data.history.iter().any(|known| known == frame_b64));
        if !already_stored
            && let Some(store) = session.store.as_mut()
        {
            store.push_frame(frame_b64);
        }
        for id in &decoded.deleted_ids {
            apply_deletion(
                &mut session.messages,
                &mut session.attachments,
                &mut session.deleted_ids,
                &room_id,
                id,
            );
        }
        session
            .pinned_ids
            .retain(|id| !decoded.deleted_ids.contains(id));
        return IngestOutcome::Deletion;
    }
    if let Some(cancel_id) = decoded.attachment_cancel.clone() {
        let room_id = session.room_link.room_id.clone();
        let already_stored = session
            .store
            .as_ref()
            .is_some_and(|store| store.data.history.iter().any(|known| known == frame_b64));
        if !already_stored
            && let Some(store) = session.store.as_mut()
        {
            store.push_frame(frame_b64);
        }
        attachments::cancel_attachment(&room_id, &mut session.attachments, &cancel_id);
        // A cancelled upload must disappear for everyone, not leave a stuck
        // "uploading 1%" placeholder. The tombstone in deleted_ids suppresses
        // any late chunks of this attachment.
        apply_deletion(
            &mut session.messages,
            &mut session.attachments,
            &mut session.deleted_ids,
            &room_id,
            &cancel_id,
        );
        return IngestOutcome::AttachmentCancelled;
    }
    if let Some(edit) = decoded.edit.clone() {
        if !apply_edit(
            &mut session.messages,
            &session.deleted_ids,
            &decoded.sender_id,
            &edit,
        ) {
            return IngestOutcome::Rejected;
        }
        let already_stored = session
            .store
            .as_ref()
            .is_some_and(|store| store.data.history.iter().any(|known| known == frame_b64));
        if !already_stored
            && let Some(store) = session.store.as_mut()
        {
            store.push_frame(frame_b64);
        }
        return IngestOutcome::Edit;
    }
    if let Some(chunk) = decoded.attachment {
        if session.deleted_ids.contains(&chunk.id) {
            return IngestOutcome::Rejected;
        }
        let room_id = session.room_link.room_id.clone();
        match attachments::accept_chunk(&room_id, &mut session.attachments, &chunk) {
            Ok((meta, complete_now)) => {
                let already_stored = session
                    .store
                    .as_ref()
                    .is_some_and(|store| store.data.history.iter().any(|known| known == frame_b64));
                if !already_stored
                    && let Some(store) = session.store.as_mut()
                {
                    store.push_frame(frame_b64);
                }
                let ui = session
                    .attachments
                    .get(&meta.id)
                    .map(|state| attachment_ui(&room_id, state));
                let Some(ui) = ui else {
                    return IngestOutcome::Rejected;
                };
                if let Some(existing) = session
                    .messages
                    .iter_mut()
                    .find(|message| {
                        message
                            .attachment
                            .as_ref()
                            .is_some_and(|attachment| attachment.id == meta.id)
                    })
                {
                    existing.attachment = Some(ui);
                } else {
                    let nickname = session
                        .known_names
                        .get(&decoded.sender_id)
                        .cloned()
                        .unwrap_or_else(|| decoded.sender_id.clone());
                    session.push_message(UiMessage {
                        id: meta.id.clone(),
                        sender_id: decoded.sender_id,
                        nickname,
                        text: String::new(),
                        sent_at_ms: decoded.sent_at_ms,
                        mine,
                        attachment: Some(ui),
                        reply: None,
                        status: mine.then(|| "sent".to_owned()),
                        edited: false,
                    });
                }
                if complete_now {
                    IngestOutcome::AttachmentCompleted
                } else {
                    IngestOutcome::AttachmentProgress
                }
            }
            Err(error) => {
                crate::log_error!("[chat] часть вложения отклонена: {error:#}");
                IngestOutcome::Rejected
            }
        }
    } else {
        let already_stored = session
            .store
            .as_ref()
            .is_some_and(|store| store.data.history.iter().any(|known| known == frame_b64));
        if !already_stored
            && let Some(store) = session.store.as_mut()
        {
            store.push_frame(frame_b64);
        }
        let nickname = session
            .known_names
            .get(&decoded.sender_id)
            .cloned()
            .unwrap_or_else(|| decoded.sender_id.clone());
        let reply = ui_reply(decoded.reply, &session.known_names);
        session.push_message(UiMessage {
            id: format!("{}:{}", decoded.sender_id, decoded.sequence),
            sender_id: decoded.sender_id,
            nickname,
            text: decoded.text,
            sent_at_ms: decoded.sent_at_ms,
            mine,
            attachment: None,
            reply,
            status: mine.then(|| "sent".to_owned()),
            edited: false,
        });
        IngestOutcome::Text
    }
}

/// Rebuild UI messages and attachment assembly state from the encrypted
/// history (used when a room is opened/re-entered).
pub(super) fn rebuild_messages_from_history(
    data: &StoredFile,
    room_id: &str,
    room_key: &[u8; 32],
) -> (Vec<UiMessage>, HashMap<String, AttachmentState>, HashSet<String>) {
    let mut messages: Vec<UiMessage> = Vec::new();
    let mut attachments: HashMap<String, AttachmentState> = HashMap::new();
    let mut deleted_ids: HashSet<String> = HashSet::new();
    for frame in &data.history {
        let Ok(decoded) = decode_chat_frame(room_id, room_key, frame) else {
            continue;
        };
        let mine = data.is_own(&decoded.sender_id);
        if !decoded.deleted_ids.is_empty() {
            for id in &decoded.deleted_ids {
                apply_deletion(
                    &mut messages,
                    &mut attachments,
                    &mut deleted_ids,
                    room_id,
                    id,
                );
            }
            continue;
        }
        if let Some(cancel_id) = &decoded.attachment_cancel {
            attachments::cancel_attachment(room_id, &mut attachments, cancel_id);
            apply_deletion(
                &mut messages,
                &mut attachments,
                &mut deleted_ids,
                room_id,
                cancel_id,
            );
            continue;
        }
        if let Some(edit) = &decoded.edit {
            apply_edit(&mut messages, &deleted_ids, &decoded.sender_id, edit);
            continue;
        }
        if let Some(chunk) = &decoded.attachment {
            if deleted_ids.contains(&chunk.id) {
                continue;
            }
            let Ok((meta, _complete)) =
                attachments::accept_chunk(room_id, &mut attachments, chunk)
            else {
                continue;
            };
            let Some(state) = attachments.get(&meta.id) else {
                continue;
            };
            let ui = attachment_ui(room_id, state);
            if let Some(existing) = messages.iter_mut().find(|message| {
                message
                    .attachment
                    .as_ref()
                    .is_some_and(|attachment| attachment.id == meta.id)
            }) {
                existing.attachment = Some(ui);
            } else {
                let nickname = data
                    .known_names
                    .get(&decoded.sender_id)
                    .cloned()
                    .unwrap_or_else(|| decoded.sender_id.clone());
                messages.push(UiMessage {
                    id: meta.id.clone(),
                    sender_id: decoded.sender_id,
                    nickname,
                    text: String::new(),
                    sent_at_ms: decoded.sent_at_ms,
                    mine,
                    attachment: Some(ui),
                    reply: None,
                    status: None,
                    edited: false,
                });
            }
        } else {
            let nickname = data
                .known_names
                .get(&decoded.sender_id)
                .cloned()
                .unwrap_or_else(|| decoded.sender_id.clone());
            let reply = ui_reply(decoded.reply, &data.known_names);
            messages.push(UiMessage {
                id: format!("{}:{}", decoded.sender_id, decoded.sequence),
                sender_id: decoded.sender_id,
                nickname,
                text: decoded.text,
                sent_at_ms: decoded.sent_at_ms,
                mine,
                attachment: None,
                reply,
                status: None,
                edited: false,
            });
        }
    }
    if messages.len() > MAX_UI_MESSAGES {
        let excess = messages.len() - MAX_UI_MESSAGES;
        messages.drain(..excess);
    }
    // A sender stores the complete decrypted file before the upload starts.
    // After a restart the history may contain only part of the chunks, but the
    // local file is still complete and can be used for previews and for
    // serving resume requests from other participants.
    for message in &mut messages {
        if !message.mine {
            continue;
        }
        let Some(attachment) = message.attachment.as_ref() else {
            continue;
        };
        let Some(state) = attachments.get_mut(&attachment.id) else {
            continue;
        };
        if state.cancelled || state.local_ready || state.complete {
            continue;
        }
        let Ok(path) = attachments::media_path(room_id, &state.meta) else {
            continue;
        };
        if std::fs::metadata(&path).is_ok_and(|meta| meta.len() == state.meta.size) {
            state.local_ready = true;
            let ui = attachment_ui(room_id, state);
            message.attachment = Some(ui);
        }
    }
    for message in &mut messages {
        if message.mine {
            let cancelled = message
                .attachment
                .as_ref()
                .is_some_and(|attachment| attachment.cancelled);
            message.status = Some(if cancelled { "cancelled" } else { "sent" }.to_owned());
        }
    }
    (messages, attachments, deleted_ids)
}

// ---------------------------------------------------------------------------
// Saved rooms (encrypted local history) used by the lobby
// ---------------------------------------------------------------------------

pub fn saved_rooms_json() -> String {
    serde_json::to_string(&list_saved()).unwrap_or_else(|_| "[]".to_owned())
}

fn validate_room_id(room_id: &str) -> Result<(), String> {
    super::crypto::decode_hex_16(room_id)
        .map(|_| ())
        .map_err(|_| "Некорректный идентификатор комнаты".to_owned())
}

/// Decrypt a saved room file with the room password and return its messages.
/// Fails with a user-facing error on a wrong password.
pub fn open_saved_room_json(room_id: &str, password: &str) -> std::result::Result<String, String> {
    validate_room_id(room_id)?;
    let dir = room_dir(room_id);
    let store = LocalStore::open(&dir, room_id, password)
        .map_err(err_text)?
        .ok_or_else(|| "Сохранённая комната не найдена".to_owned())?;
    let data = &store.data;
    let messages = data
        .room_key_bytes()
        .map(|key| rebuild_messages_from_history(data, &data.room_id, &key).0)
        .unwrap_or_default();
    let payload = serde_json::json!({
        "room_id": data.room_id,
        "link": data.link,
        "role": match data.role {
            Role::Owner => "owner",
            Role::Guest => "guest",
        },
        "nickname": data.nickname,
        "member_id": data.member_id,
        "messages": messages,
    });
    serde_json::to_string(&payload).map_err(|error| error.to_string())
}

/// Delete a saved room directory (password-protected history).
pub fn delete_saved_room(room_id: &str) -> Result<(), String> {
    validate_room_id(room_id)?;
    delete_room_dir(room_id).map_err(err_text)
}
