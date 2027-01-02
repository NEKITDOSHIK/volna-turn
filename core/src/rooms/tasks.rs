// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
//! Background preparation/approval tasks. Each task performs blocking or
//! network I/O and reports its outcome to the director actor as an [`Event`];
//! no shared session state is touched from here.

use super::crypto::{
    KeyPair, LinkKeys, PASSWORD_ITERATIONS, derive_link_keys, derive_password_key, encode_b64,
    seal_signal, wrap_for,
};
use super::events::{
    ApprovedReady, Event, GuestConnected, GuestPrepared, LinkTask, Message, OwnerPrepared,
};
use super::protocol::{PROTOCOL_VERSION, SignalPayload, approval_aad};
use super::room::{parse_room_link, unix_ms};
use super::signaling::{SignalHandle, connect as connect_signaling};
use super::store::{LocalStore, Role, StoredFile};
use super::turn_link::{allocate_relay, spawn_link};
use crate::net::turn::TurnAllocation;
use crate::vk::{CallJoin, TeamsApi, VkApi};
use anyhow::{Context, Result, anyhow};
use futures::FutureExt;
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

const SIGNALING_TIMEOUT: Duration = Duration::from_secs(15);
/// Overall budget for preparing a room / joining a call.
const PREPARE_TIMEOUT: Duration = Duration::from_secs(60);
/// Overall budget for approving one guest (TURN allocation + permission).
const APPROVE_TIMEOUT: Duration = Duration::from_secs(30);
/// Overall budget for binding relays and starting a direct link.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

fn join_error(error: anyhow::Error) -> String {
    format!("{error:#}")
}

fn blocking_error(error: tokio::task::JoinError) -> anyhow::Error {
    anyhow!("фоновый расчёт прерван: {error}")
}

/// Run a background job with a hard deadline and panic isolation. A panic or
/// an overrun always turns into an error reported to the UI, never into a
/// silently dead task that leaves the room stuck in "preparing".
async fn guarded<T, F>(future: F, timeout: Duration) -> std::result::Result<T, String>
where
    F: std::future::Future<Output = Result<T>>,
{
    let future = AssertUnwindSafe(tokio::time::timeout(timeout, future));
    match future.catch_unwind().await {
        Ok(Ok(result)) => result.map_err(join_error),
        Ok(Err(_)) => Err(format!(
            "превышено время ожидания ({} с)",
            timeout.as_secs()
        )),
        Err(panic) => {
            let message = if let Some(text) = panic.downcast_ref::<&str>() {
                (*text).to_owned()
            } else if let Some(text) = panic.downcast_ref::<String>() {
                text.clone()
            } else {
                "неизвестная ошибка".to_owned()
            };
            crate::log_error!("[chat] фоновая задача упала: {message}");
            Err(format!("внутренняя ошибка: {message}"))
        }
    }
}

/// Reconnect the VK signaling WebSocket after a long session or a network
/// drop. Runs in the background and reports a fresh handle to the director.
pub async fn reconnect_signaling_job(
    generation: u64,
    call: CallJoin,
    tx: mpsc::UnboundedSender<Message>,
) {
    let result = guarded(
        async {
            let mut last_error = None;
            for attempt in 0..6u64 {
                if attempt > 0 {
                    tokio::time::sleep(Duration::from_secs(attempt * 2)).await;
                }
                match tokio::time::timeout(
                    SIGNALING_TIMEOUT,
                    connect_signaling(
                        &call.endpoint,
                        &call.token,
                        &call.device_idx,
                        &call.client_type,
                        generation,
                        tx.clone(),
                    ),
                )
                .await
                {
                    Ok(Ok((signal, _id))) => return Ok(signal),
                    Ok(Err(error)) => last_error = Some(error),
                    Err(_) => {
                        last_error = Some(anyhow!("таймаут подключения к VK-сигналингу"))
                    }
                }
            }
            Err(last_error.unwrap_or_else(|| anyhow!("не удалось переподключить VK-сигналинг")))
        },
        Duration::from_secs(100),
    )
    .await;
    let _ = tx.send(Message::Event(Event::SignalingReconnected { generation, result }));
}

/// Owner room creation: optionally create a VK call (when `link_input` is
/// empty), join it, connect VK signaling and persist the encrypted room file.
/// Without a VK account token the call is created/joined through the VK Teams
/// guest flow, so the owner never has to log in to VK.
pub struct OwnerJob {
    pub generation: u64,
    pub access_token: String,
    pub link_input: Option<String>,
    pub nickname: String,
    pub password: String,
    pub owner_id: String,
    pub owner_instance_id: String,
    pub room_key: [u8; 32],
    /// Saved encrypted room data when the owner reopens an existing room.
    pub existing_file: Option<StoredFile>,
    /// Personal chat marker (from the UI password prefix).
    pub personal: bool,
}

pub async fn run_prepare_owner(job: OwnerJob, tx: mpsc::UnboundedSender<Message>) {
    let result = guarded(prepare_owner_inner(&job, &tx), PREPARE_TIMEOUT).await;
    let _ = tx.send(Message::Event(Event::OwnerPrepared {
        generation: job.generation,
        result,
    }));
}

async fn prepare_owner_inner(
    job: &OwnerJob,
    tx: &mpsc::UnboundedSender<Message>,
) -> Result<OwnerPrepared> {
    let token = job.access_token.trim();
    let token = (!token.is_empty()).then_some(token);
    let (call, link) = match job.link_input.as_deref() {
        Some(input) => {
            let parsed = parse_room_link(input)?;
            let call = match token {
                Some(token) => VkApi::new()?
                    .join_by_link_any(Some(token), &parsed.join_hash)
                    .await
                    .context("не удалось подключиться к VK-звонку по ссылке")?,
                None => TeamsApi::new()?
                    .join_call(&parsed.join_hash)
                    .await
                    .context("не удалось подключиться к звонку через VK Teams")?,
            };
            crate::log_error!("[chat] владелец подключился к звонку по ссылке");
            (call, parsed)
        }
        None => match token {
            Some(token) => {
                let call = VkApi::new()?.create_call(token).await?;
                let raw = call
                    .join_link
                    .clone()
                    .context("VK не вернул ссылку на созданный звонок")?;
                let parsed = parse_room_link(&raw)?;
                crate::log_error!("[chat] владелец создал звонок через аккаунт VK");
                (call, parsed)
            }
            None => {
                let call = TeamsApi::new()?
                    .create_call()
                    .await
                    .context("не удалось создать звонок через VK Teams")?;
                let raw = call
                    .join_link
                    .clone()
                    .context("VK Teams не вернул ссылку на созданный звонок")?;
                let parsed = parse_room_link(&raw)?;
                crate::log_error!(
                    "[chat] владелец создал звонок через VK Teams (без входа в VK)"
                );
                (call, parsed)
            }
        },
    };
    let (signal, owner_signal_id) = tokio::time::timeout(
        SIGNALING_TIMEOUT,
        connect_signaling(
            &call.endpoint,
            &call.token,
            &call.device_idx,
            &call.client_type,
            job.generation,
            tx.clone(),
        ),
    )
    .await
    .map_err(|_| anyhow!("таймаут подключения к VK-сигналингу"))??;

    // PBKDF2 is CPU-bound; keep it off the async workers and off the actor.
    let password = job.password.clone();
    let room_id = link.room_id.clone();
    let link_text = link.link.clone();
    let nickname = job.nickname.clone();
    let owner_id = job.owner_id.clone();
    let room_key_hex = hex::encode(job.room_key);
    let existing_file = job.existing_file.clone();
    let personal = job.personal;
    let (password_key, store) = tokio::task::spawn_blocking(move || -> Result<([u8; 32], LocalStore)> {
        let password_key = derive_password_key(&password, &room_id, PASSWORD_ITERATIONS);
        let data = match existing_file {
            Some(mut data) => {
                data.room_id = room_id;
                data.link = link_text;
                data.role = Role::Owner;
                data.member_id = owner_id.clone();
                data.owner_id = owner_id.clone();
                data.nickname = nickname.clone();
                data.room_key = room_key_hex;
                data.personal = data.personal || personal;
                data.known_names.insert(owner_id, nickname);
                data
            }
            None => StoredFile {
                version: 1,
                room_id,
                link: link_text,
                role: Role::Owner,
                member_id: owner_id.clone(),
                nickname: nickname.clone(),
                owner_id: owner_id.clone(),
                room_key: room_key_hex,
                known_names: BTreeMap::from([(owner_id, nickname)]),
                history: Vec::new(),
                own_ids: Vec::new(),
                admins: Vec::new(),
                banned: Vec::new(),
                banned_keys: Vec::new(),
                member_key: String::new(),
                nickname_owners: BTreeMap::new(),
                avatars: BTreeMap::new(),
                bios: BTreeMap::new(),
                pinned_ids: Vec::new(),
                personal,
            },
        };
        // Persisting happens in the director only once the prepared room is
        // actually adopted, so a cancelled/failed creation never leaves room
        // files on disk.
        let store = LocalStore::create(&password, data);
        Ok((password_key, store))
    })
    .await
    .map_err(blocking_error)??;

    Ok(OwnerPrepared {
        call,
        link,
        password_key,
        owner_signal_id,
        signal,
        store,
    })
}

/// Guest preparation: join the VK call by link, connect signaling, reserve a
/// TURN relay, generate an X25519 identity and send the sealed `JoinRequest`.
pub struct GuestJob {
    pub generation: u64,
    pub access_token: String,
    pub link_input: String,
    pub nickname: String,
    pub password: String,
    pub instance_id: String,
    /// Saved encrypted room data when a guest re-enters a saved room.
    pub previous_file: Option<StoredFile>,
    /// Persistent device identity used to protect the guest's nickname.
    pub member_key: String,
    /// Personal chat marker (from the UI password prefix / saved room).
    pub personal: bool,
    /// Returning personal-chat member: skip JoinRequest and resume directly.
    pub resume: bool,
}

pub async fn run_prepare_guest(job: GuestJob, tx: mpsc::UnboundedSender<Message>) {
    let result = guarded(prepare_guest_inner(&job, &tx), PREPARE_TIMEOUT).await;
    let _ = tx.send(Message::Event(Event::GuestPrepared {
        generation: job.generation,
        result,
    }));
}

async fn prepare_guest_inner(
    job: &GuestJob,
    tx: &mpsc::UnboundedSender<Message>,
) -> Result<GuestPrepared> {
    let link = parse_room_link(&job.link_input)?;
    // Guests never need a VK account: without a VK token the call is joined
    // through the VK Teams guest flow.
    let token = job.access_token.trim();
    let token = (!token.is_empty()).then_some(token);
    let call = match token {
        Some(token) => VkApi::new()?
            .join_by_link_any(Some(token), &link.join_hash)
            .await
            .context("не удалось подключиться к VK-звонку по ссылке")?,
        None => TeamsApi::new()?
            .join_call(&link.join_hash)
            .await
            .context("не удалось подключиться к звонку через VK Teams")?,
    };
    crate::log_error!("[chat] гость подключился к звонку по ссылке");

    let password = job.password.clone();
    let room_id = link.room_id.clone();
    let link_text = link.link.clone();
    let nickname = job.nickname.clone();
    let previous_file = job.previous_file.clone();
    let member_key = job.member_key.clone();
    let personal = job.personal;
    let resume = job.resume;
    let (password_key, keys, store) =
        tokio::task::spawn_blocking(move || -> Result<([u8; 32], KeyPair, LocalStore)> {
            let password_key = derive_password_key(&password, &room_id, PASSWORD_ITERATIONS);
            let keys = KeyPair::generate();
            // Skeleton only: not written to disk until an approver admits the
            // join and sends Welcome/History with the room key (or, for a
            // resumed personal chat, until the director adopts the store).
            let data = match previous_file {
                Some(mut previous) => {
                    previous.mark_own(&previous.member_id.clone());
                    let kept_member_id = if resume {
                        previous.member_id.clone()
                    } else {
                        String::new()
                    };
                    StoredFile {
                        version: 1,
                        room_id,
                        link: link_text,
                        role: Role::Guest,
                        member_id: kept_member_id,
                        nickname,
                        owner_id: previous.owner_id,
                        room_key: previous.room_key,
                        known_names: previous.known_names,
                        history: previous.history,
                        own_ids: previous.own_ids,
                        admins: previous.admins,
                        banned: previous.banned,
                        banned_keys: previous.banned_keys,
                        member_key: member_key.clone(),
                        nickname_owners: previous.nickname_owners,
                        avatars: previous.avatars,
                        bios: previous.bios,
                        pinned_ids: previous.pinned_ids,
                        personal: previous.personal || personal,
                    }
                }
                None => StoredFile {
                    version: 1,
                    room_id,
                    link: link_text,
                    role: Role::Guest,
                    member_id: String::new(),
                    nickname,
                    owner_id: String::new(),
                    room_key: String::new(),
                    known_names: BTreeMap::new(),
                    history: Vec::new(),
                    own_ids: Vec::new(),
                    admins: Vec::new(),
                    banned: Vec::new(),
                    banned_keys: Vec::new(),
                    member_key,
                    nickname_owners: BTreeMap::new(),
                    avatars: BTreeMap::new(),
                    bios: BTreeMap::new(),
                    pinned_ids: Vec::new(),
                    personal,
                },
            };
            let store = LocalStore::create(&password, data);
            Ok((password_key, keys, store))
        })
        .await
        .map_err(blocking_error)??;

    let (signal, _self_id) = tokio::time::timeout(
        SIGNALING_TIMEOUT,
        connect_signaling(
            &call.endpoint,
            &call.token,
            &call.device_idx,
            &call.client_type,
            job.generation,
            tx.clone(),
        ),
    )
    .await
    .map_err(|_| anyhow!("таймаут подключения к VK-сигналингу"))??;

    let allocation = allocate_relay(&call.turn)
        .await
        .context("не удалось выделить TURN-релей для подключения к комнате")?;
    let relay_addr = allocation.local_addr();

    let request_blob = if job.resume {
        // Personal-chat resume: the stored room key and identity are already
        // valid, so no approval is requested. The director marks the session
        // Connected and connects directly to known members via mesh signaling.
        String::new()
    } else {
        let payload = SignalPayload::JoinRequest {
            v: PROTOCOL_VERSION,
            instance_id: job.instance_id.clone(),
            nickname: job.nickname.clone(),
            pubkey: hex::encode(keys.public_key()),
            relay_addr: relay_addr.to_string(),
            sent_at_ms: unix_ms(),
            member_key: job.member_key.clone(),
        };
        let json = serde_json::to_vec(&payload)?;
        let request_blob = seal_signal(&password_key, &link.room_id, &json)?;
        signal.send_custom_data(request_blob.clone())?;
        request_blob
    };

    Ok(GuestPrepared {
        call,
        link,
        password_key,
        instance_id: job.instance_id.clone(),
        nickname: job.nickname.clone(),
        keys,
        signal,
        allocation,
        relay_addr,
        request_blob,
        store,
        resume: job.resume,
        personal: job.personal,
    })
}

/// Admission host side of a single approval: allocate a TURN relay for the
/// joiner, bind it to the joiner's relay, start the initial reliable link,
/// wrap the room key and send `JoinApproved` over VK signaling.
pub struct ApproveJob {
    pub generation: u64,
    pub instance_id: String,
    pub guest_id: String,
    pub nickname: String,
    pub member_key: String,
    pub guest_pubkey: [u8; 32],
    pub guest_relay_addr: SocketAddr,
    pub room_id: String,
    pub room_key: [u8; 32],
    pub password_key: [u8; 32],
    /// Member id / instance id / nickname of the member doing the approval
    /// (the owner, or the elected host in an ownerless room).
    pub owner_id: String,
    pub owner_instance_id: String,
    pub owner_nickname: String,
    pub turn: crate::vk::TurnCredentials,
    pub signal: SignalHandle,
}

pub async fn run_approve(job: ApproveJob, tx: mpsc::UnboundedSender<Message>) {
    match guarded(approve_inner(&job, &tx), APPROVE_TIMEOUT).await {
        Ok(ready) => {
            let _ = tx.send(Message::Event(Event::ApproveReady {
                generation: job.generation,
                instance_id: job.instance_id,
                ready,
            }));
        }
        Err(reason) => {
            crate::log_error!("[chat] не удалось одобрить участника: {reason}");
            let payload = SignalPayload::JoinRejected {
                v: PROTOCOL_VERSION,
                instance_id: job.instance_id.clone(),
                reason: "Не удалось установить соединение с комнатой. Попробуйте ещё раз.".to_owned(),
            };
            if let Ok(json) = serde_json::to_vec(&payload)
                && let Ok(blob) = seal_signal(&job.password_key, &job.room_id, &json)
            {
                let _ = job.signal.send_custom_data(blob);
            }
            let _ = tx.send(Message::Event(Event::ApproveFailed {
                generation: job.generation,
                instance_id: job.instance_id,
                reason,
            }));
        }
    }
}

async fn approve_inner(job: &ApproveJob, tx: &mpsc::UnboundedSender<Message>) -> Result<ApprovedReady> {
    let allocation = allocate_relay(&job.turn)
        .await
        .context("не удалось выделить TURN-релей для участника")?;
    allocation
        .bind_relay_peer(job.guest_relay_addr)
        .await
        .context("не удалось привязать TURN-канал к релею участника")?;
    let receiver = allocation.take_receiver()?;
    let owner_relay_addr = allocation.local_addr().to_string();
    // Link keys: joiner is the "guest" side, approver is the "owner" side.
    let keys = derive_link_keys(&job.room_key, &job.guest_id, &job.owner_id);
    let link = spawn_link(LinkTask {
        allocation,
        receiver,
        keys,
        generation: job.generation,
        link_id: job.guest_id.clone(),
        tx: tx.clone(),
    });

    let aad = approval_aad(&job.room_id, &job.instance_id, &job.guest_id);
    let (eph_pub, wrapped) = wrap_for(&job.guest_pubkey, aad.as_bytes(), &job.room_key)?;
    let payload = SignalPayload::JoinApproved {
        v: PROTOCOL_VERSION,
        instance_id: job.instance_id.clone(),
        guest_id: job.guest_id.clone(),
        owner_id: job.owner_id.clone(),
        owner_instance_id: job.owner_instance_id.clone(),
        owner_nickname: job.owner_nickname.clone(),
        owner_relay_addr,
        eph_pub: hex::encode(eph_pub),
        room_key_wrapped: encode_b64(&wrapped),
        sent_at_ms: unix_ms(),
    };
    let json = serde_json::to_vec(&payload)?;
    let approval_blob = seal_signal(&job.password_key, &job.room_id, &json)?;
    job.signal.send_custom_data(approval_blob.clone())?;

    Ok(ApprovedReady {
        guest_id: job.guest_id.clone(),
        instance_id: job.instance_id.clone(),
        nickname: job.nickname.clone(),
        member_key: job.member_key.clone(),
        guest_relay_addr: job.guest_relay_addr,
        link,
        approval_blob,
    })
}

/// Joiner side of an approval: bind the joiner relay to the approver's relay
/// and start the initial link.
pub struct GuestConnectJob {
    pub generation: u64,
    /// Member id of the approver (used as the link id).
    pub link_id: String,
    pub allocation: Arc<TurnAllocation>,
    pub owner_relay_addr: SocketAddr,
    pub keys: LinkKeys,
}

pub async fn run_connect_guest(job: GuestConnectJob, tx: mpsc::UnboundedSender<Message>) {
    let result = guarded(
        async {
            job.allocation
                .bind_relay_peer(job.owner_relay_addr)
                .await
                .context("не удалось привязать TURN-канал к релею комнаты")?;
            let receiver = job.allocation.take_receiver()?;
            let link = spawn_link(LinkTask {
                allocation: job.allocation.clone(),
                receiver,
                keys: job.keys,
                generation: job.generation,
                link_id: job.link_id.clone(),
                tx: tx.clone(),
            });
            Ok(GuestConnected {
                peer_id: job.link_id,
                link,
            })
        },
        CONNECT_TIMEOUT,
    )
    .await;
    let _ = tx.send(Message::Event(Event::GuestLinkReady {
        generation: job.generation,
        result,
    }));
}

/// Newly joined member allocates one TURN relay for a direct mesh link to an
/// existing peer.
pub async fn run_peer_allocate(
    generation: u64,
    target_id: String,
    turn: crate::vk::TurnCredentials,
    tx: mpsc::UnboundedSender<Message>,
) {
    let result = guarded(
        async {
            let allocation = allocate_relay(&turn)
                .await
                .context("не удалось выделить TURN-релей для связи с участником")?;
            let relay_addr = allocation.local_addr();
            Ok((allocation, relay_addr))
        },
        CONNECT_TIMEOUT,
    )
    .await;
    let _ = tx.send(Message::Event(Event::PeerAllocated {
        generation,
        target_id,
        result,
    }));
}

/// Initiator side of a mesh link: bind its relay to the peer's relay and start
/// the direct reliable link.
pub async fn run_peer_connect(
    generation: u64,
    peer_id: String,
    peer_instance_id: String,
    peer_nickname: String,
    allocation: Arc<TurnAllocation>,
    peer_relay_addr: SocketAddr,
    keys: LinkKeys,
    tx: mpsc::UnboundedSender<Message>,
) {
    let result = guarded(
        async {
            allocation
                .bind_relay_peer(peer_relay_addr)
                .await
                .context("не удалось привязать TURN-канал к релею участника")?;
            let receiver = allocation.take_receiver()?;
            let link = spawn_link(LinkTask {
                allocation: allocation.clone(),
                receiver,
                keys,
                generation,
                link_id: peer_id.clone(),
                tx: tx.clone(),
            });
            Ok(GuestConnected {
                peer_id: peer_id.clone(),
                link,
            })
        },
        CONNECT_TIMEOUT,
    )
    .await;
    let _ = tx.send(Message::Event(Event::PeerLinkReady {
        generation,
        peer_id,
        instance_id: peer_instance_id,
        nickname: peer_nickname,
        result,
    }));
}

/// Existing member side of a mesh link: allocate its relay, bind it to the
/// joiner's relay, start the link and send `PeerReady` so the joiner can bind
/// its side.
pub struct PeerAcceptJob {
    pub generation: u64,
    pub joiner_id: String,
    pub joiner_instance_id: String,
    pub joiner_nickname: String,
    pub joiner_relay_addr: SocketAddr,
    pub self_id: String,
    pub self_instance_id: String,
    pub self_nickname: String,
    pub room_id: String,
    pub room_key: [u8; 32],
    pub password_key: [u8; 32],
    pub turn: crate::vk::TurnCredentials,
    pub signal: SignalHandle,
}

pub async fn run_peer_accept(job: PeerAcceptJob, tx: mpsc::UnboundedSender<Message>) {
    let generation = job.generation;
    let peer_id = job.joiner_id.clone();
    let result = guarded(
        async {
            let allocation = allocate_relay(&job.turn)
                .await
                .context("не удалось выделить TURN-релей для участника")?;
            allocation
                .bind_relay_peer(job.joiner_relay_addr)
                .await
                .context("не удалось привязать TURN-канал к релею участника")?;
            let receiver = allocation.take_receiver()?;
            let self_relay_addr = allocation.local_addr();
            // The joiner is the "guest" side of the pair key derivation.
            let keys = derive_link_keys(&job.room_key, &job.joiner_id, &job.self_id);
            let link = spawn_link(LinkTask {
                allocation,
                receiver,
                keys,
                generation: job.generation,
                link_id: job.joiner_id.clone(),
                tx: tx.clone(),
            });
            let payload = SignalPayload::PeerReady {
                v: PROTOCOL_VERSION,
                from_id: job.self_id.clone(),
                from_instance_id: job.self_instance_id.clone(),
                nickname: job.self_nickname.clone(),
                to_id: job.joiner_id.clone(),
                relay_addr: self_relay_addr.to_string(),
            };
            let json = serde_json::to_vec(&payload)?;
            let blob = seal_signal(&job.password_key, &job.room_id, &json)?;
            job.signal.send_custom_data(blob)?;
            Ok((self_relay_addr, link))
        },
        CONNECT_TIMEOUT,
    )
    .await;
    match result {
        Ok((_self_relay_addr, link)) => {
            let _ = tx.send(Message::Event(Event::PeerAcceptReady {
                generation,
                peer_id,
                instance_id: job.joiner_instance_id,
                nickname: job.joiner_nickname,
                link,
                relay_addr: job.joiner_relay_addr,
            }));
        }
        Err(reason) => {
            crate::log_error!("[chat] не удалось принять участника {peer_id}: {reason}");
            let _ = tx.send(Message::Event(Event::PeerAcceptFailed {
                generation,
                peer_id,
                reason,
            }));
        }
    }
}
