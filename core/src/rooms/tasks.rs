// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
//! Background preparation/approval tasks. Each task performs blocking or
//! network I/O and reports its outcome to the director actor as an [`Event`];
//! no shared session state is touched from here.

use super::crypto::{
    KeyPair, LinkKeys, PASSWORD_ITERATIONS, derive_link_keys, derive_password_key, encode_b64,
    seal_signal, wrap_for,
};
use super::events::{
    ApprovedReady, Event, GuestConnected, GuestPrepared, LINK_OWNER_ID, LinkTask, Message, OwnerPrepared,
};
use super::protocol::{PROTOCOL_VERSION, SignalPayload, approval_aad};
use super::room::{parse_room_link, unix_ms};
use super::signaling::{SignalHandle, connect as connect_signaling};
use super::store::{LocalStore, Role, StoredFile};
use super::turn_link::{allocate_relay, spawn_link};
use crate::vk::{CallJoin, TeamsApi, VkApi};
use anyhow::{Context, Result, anyhow};
use futures::FutureExt;
use std::collections::BTreeMap;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

const SIGNALING_TIMEOUT: Duration = Duration::from_secs(15);
/// Overall budget for preparing a room / joining a call.
const PREPARE_TIMEOUT: Duration = Duration::from_secs(60);
/// Overall budget for approving one guest (TURN allocation + permission).
const APPROVE_TIMEOUT: Duration = Duration::from_secs(30);
/// Overall budget for binding the guest relay to the owner's relay.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

fn join_error(error: anyhow::Error) -> String {
    format!("{error:#}")
}

fn blocking_error(error: tokio::task::JoinError) -> anyhow::Error {
    anyhow!("С„РѕРЅРѕРІС‹Р№ СЂР°СЃС‡С‘С‚ РїСЂРµСЂРІР°РЅ: {error}")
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
            "РїСЂРµРІС‹С€РµРЅРѕ РІСЂРµРјСЏ РѕР¶РёРґР°РЅРёСЏ ({} СЃ)",
            timeout.as_secs()
        )),
        Err(panic) => {
            let message = if let Some(text) = panic.downcast_ref::<&str>() {
                (*text).to_owned()
            } else if let Some(text) = panic.downcast_ref::<String>() {
                text.clone()
            } else {
                "РЅРµРёР·РІРµСЃС‚РЅР°СЏ РѕС€РёР±РєР°".to_owned()
            };
            crate::log_error!("[chat] С„РѕРЅРѕРІР°СЏ Р·Р°РґР°С‡Р° СѓРїР°Р»Р°: {message}");
            Err(format!("РІРЅСѓС‚СЂРµРЅРЅСЏСЏ РѕС€РёР±РєР°: {message}"))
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
                    Err(_) => last_error = Some(anyhow!("С‚Р°Р№РјР°СѓС‚ РїРѕРґРєР»СЋС‡РµРЅРёСЏ Рє VK-СЃРёРіРЅР°Р»РёРЅРіСѓ")),
                }
            }
            Err(last_error.unwrap_or_else(|| anyhow!("РЅРµ СѓРґР°Р»РѕСЃСЊ РїРµСЂРµРїРѕРґРєР»СЋС‡РёС‚СЊ VK-СЃРёРіРЅР°Р»РёРЅРі")))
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
            // Joining an existing call works without a VK account: with a VK
            // token through VK Calls, otherwise through VK Teams guest access.
            let call = match token {
                Some(token) => VkApi::new()?
                    .join_by_link_any(Some(token), &parsed.join_hash)
                    .await
                    .context("РЅРµ СѓРґР°Р»РѕСЃСЊ РїРѕРґРєР»СЋС‡РёС‚СЊСЃСЏ Рє VK-Р·РІРѕРЅРєСѓ РїРѕ СЃСЃС‹Р»РєРµ")?,
                None => TeamsApi::new()?
                    .join_call(&parsed.join_hash)
                    .await
                    .context("РЅРµ СѓРґР°Р»РѕСЃСЊ РїРѕРґРєР»СЋС‡РёС‚СЊСЃСЏ Рє Р·РІРѕРЅРєСѓ С‡РµСЂРµР· VK Teams")?,
            };
            crate::log_error!("[chat] РІР»Р°РґРµР»РµС† РїРѕРґРєР»СЋС‡РёР»СЃСЏ Рє Р·РІРѕРЅРєСѓ РїРѕ СЃСЃС‹Р»РєРµ");
            (call, parsed)
        }
        None => match token {
            Some(token) => {
                let call = VkApi::new()?.create_call(token).await?;
                let raw = call
                    .join_link
                    .clone()
                    .context("VK РЅРµ РІРµСЂРЅСѓР» СЃСЃС‹Р»РєСѓ РЅР° СЃРѕР·РґР°РЅРЅС‹Р№ Р·РІРѕРЅРѕРє")?;
                let parsed = parse_room_link(&raw)?;
                crate::log_error!("[chat] РІР»Р°РґРµР»РµС† СЃРѕР·РґР°Р» Р·РІРѕРЅРѕРє С‡РµСЂРµР· Р°РєРєР°СѓРЅС‚ VK");
                (call, parsed)
            }
            None => {
                let call = TeamsApi::new()?
                    .create_call()
                    .await
                    .context("РЅРµ СѓРґР°Р»РѕСЃСЊ СЃРѕР·РґР°С‚СЊ Р·РІРѕРЅРѕРє С‡РµСЂРµР· VK Teams")?;
                let raw = call
                    .join_link
                    .clone()
                    .context("VK Teams РЅРµ РІРµСЂРЅСѓР» СЃСЃС‹Р»РєСѓ РЅР° СЃРѕР·РґР°РЅРЅС‹Р№ Р·РІРѕРЅРѕРє")?;
                let parsed = parse_room_link(&raw)?;
                crate::log_error!(
                    "[chat] РІР»Р°РґРµР»РµС† СЃРѕР·РґР°Р» Р·РІРѕРЅРѕРє С‡РµСЂРµР· VK Teams (Р±РµР· РІС…РѕРґР° РІ VK)"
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
    .map_err(|_| anyhow!("С‚Р°Р№РјР°СѓС‚ РїРѕРґРєР»СЋС‡РµРЅРёСЏ Рє VK-СЃРёРіРЅР°Р»РёРЅРіСѓ"))??;

    // PBKDF2 is CPU-bound; keep it off the async workers and off the actor.
    let password = job.password.clone();
    let room_id = link.room_id.clone();
    let link_text = link.link.clone();
    let nickname = job.nickname.clone();
    let owner_id = job.owner_id.clone();
    let room_key_hex = hex::encode(job.room_key);
    let existing_file = job.existing_file.clone();
    let (password_key, store) = tokio::task::spawn_blocking(move || -> Result<([u8; 32], LocalStore)> {
        let password_key = derive_password_key(&password, &room_id, PASSWORD_ITERATIONS);
        let data = match existing_file {
            Some(mut data) => {
                // Reopening a saved owner room: keep the room key, history
                // and known names, refresh only the mutable profile fields.
                data.room_id = room_id;
                data.link = link_text;
                data.member_id = owner_id.clone();
                data.owner_id = owner_id.clone();
                data.nickname = nickname.clone();
                data.room_key = room_key_hex;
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
                member_key: String::new(),
                nickname_owners: BTreeMap::new(),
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
            .context("РЅРµ СѓРґР°Р»РѕСЃСЊ РїРѕРґРєР»СЋС‡РёС‚СЊСЃСЏ Рє VK-Р·РІРѕРЅРєСѓ РїРѕ СЃСЃС‹Р»РєРµ")?,
        None => TeamsApi::new()?
            .join_call(&link.join_hash)
            .await
            .context("РЅРµ СѓРґР°Р»РѕСЃСЊ РїРѕРґРєР»СЋС‡РёС‚СЊСЃСЏ Рє Р·РІРѕРЅРєСѓ С‡РµСЂРµР· VK Teams")?,
    };
    crate::log_error!("[chat] РіРѕСЃС‚СЊ РїРѕРґРєР»СЋС‡РёР»СЃСЏ Рє Р·РІРѕРЅРєСѓ РїРѕ СЃСЃС‹Р»РєРµ");

    let password = job.password.clone();
    let room_id = link.room_id.clone();
    let link_text = link.link.clone();
    let nickname = job.nickname.clone();
    let previous_file = job.previous_file.clone();
    let member_key = job.member_key.clone();
    let (password_key, keys, store) =
        tokio::task::spawn_blocking(move || -> Result<([u8; 32], KeyPair, LocalStore)> {
            let password_key = derive_password_key(&password, &room_id, PASSWORD_ITERATIONS);
            let keys = KeyPair::generate();
            // Skeleton only: not written to disk until the owner approves the
            // join and sends Welcome with the room key. When re-entering a
            // saved room, keep old member ids and local history so our own
            // messages stay "mine" after the owner assigns a new guest id.
            let data = match previous_file {
                Some(mut previous) => {
                    previous.mark_own(&previous.member_id.clone());
                    StoredFile {
                        version: 1,
                        room_id,
                        link: link_text,
                        role: Role::Guest,
                        member_id: String::new(),
                        nickname,
                        owner_id: previous.owner_id,
                        room_key: previous.room_key,
                        known_names: previous.known_names,
                        history: previous.history,
                        own_ids: previous.own_ids,
                        admins: previous.admins,
                        banned: previous.banned,
                        member_key: member_key.clone(),
                        nickname_owners: previous.nickname_owners,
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
                    member_key,
                    nickname_owners: BTreeMap::new(),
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
    .map_err(|_| anyhow!("С‚Р°Р№РјР°СѓС‚ РїРѕРґРєР»СЋС‡РµРЅРёСЏ Рє VK-СЃРёРіРЅР°Р»РёРЅРіСѓ"))??;

    let allocation = allocate_relay(&call.turn)
        .await
        .context("РЅРµ СѓРґР°Р»РѕСЃСЊ РІС‹РґРµР»РёС‚СЊ TURN-СЂРµР»РµР№ РґР»СЏ РїРѕРґРєР»СЋС‡РµРЅРёСЏ Рє РєРѕРјРЅР°С‚Рµ")?;
    let relay_addr = allocation.local_addr();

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
    })
}

/// Owner side of a single approval: allocate a TURN relay for the guest, bind
/// it to the guest's relay, start the link task, wrap the room key and send
/// `JoinApproved` over VK signaling.
pub struct ApproveJob {
    pub generation: u64,
    pub instance_id: String,
    pub guest_id: String,
    pub nickname: String,
    pub member_key: String,
    pub guest_pubkey: [u8; 32],
    pub guest_relay_addr: std::net::SocketAddr,
    pub room_id: String,
    pub room_key: [u8; 32],
    pub password_key: [u8; 32],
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
            crate::log_error!("[chat] РЅРµ СѓРґР°Р»РѕСЃСЊ РѕРґРѕР±СЂРёС‚СЊ СѓС‡Р°СЃС‚РЅРёРєР°: {reason}");
            // Tell the guest that this owner could not set up the link.
            let payload = SignalPayload::JoinRejected {
                v: PROTOCOL_VERSION,
                instance_id: job.instance_id.clone(),
                reason: "Р’Р»Р°РґРµР»СЊС†Сѓ РЅРµ СѓРґР°Р»РѕСЃСЊ СѓСЃС‚Р°РЅРѕРІРёС‚СЊ СЃРѕРµРґРёРЅРµРЅРёРµ. РџРѕРїСЂРѕР±СѓР№С‚Рµ РµС‰С‘ СЂР°Р·.".to_owned(),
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
        .context("РЅРµ СѓРґР°Р»РѕСЃСЊ РІС‹РґРµР»РёС‚СЊ TURN-СЂРµР»РµР№ РґР»СЏ СѓС‡Р°СЃС‚РЅРёРєР°")?;
    allocation
        .bind_relay_peer(job.guest_relay_addr)
        .await
        .context("РЅРµ СѓРґР°Р»РѕСЃСЊ РїСЂРёРІСЏР·Р°С‚СЊ TURN-РєР°РЅР°Р» Рє СЂРµР»РµСЋ СѓС‡Р°СЃС‚РЅРёРєР°")?;
    let receiver = allocation.take_receiver()?;
    let owner_relay_addr = allocation.local_addr().to_string();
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

/// New hub owner accepts a migrating guest: allocates its relay, binds it to
/// the guest's freshly allocated relay, starts the link and sends HubReady.
pub struct HubAcceptJob {
    pub generation: u64,
    pub guest_id: String,
    pub instance_id: String,
    pub nickname: String,
    pub guest_relay_addr: std::net::SocketAddr,
    pub room_id: String,
    pub room_key: [u8; 32],
    pub password_key: [u8; 32],
    pub owner_id: String,
    pub turn: crate::vk::TurnCredentials,
    pub signal: SignalHandle,
}

pub async fn run_hub_accept(job: HubAcceptJob, tx: mpsc::UnboundedSender<Message>) {
    let generation = job.generation;
    let guest_id = job.guest_id.clone();
    let result = guarded(
        async {
            let allocation = allocate_relay(&job.turn)
                .await
                .context("РЅРµ СѓРґР°Р»РѕСЃСЊ РІС‹РґРµР»РёС‚СЊ TURN-СЂРµР»РµР№ РґР»СЏ СѓС‡Р°СЃС‚РЅРёРєР°")?;
            allocation
                .bind_relay_peer(job.guest_relay_addr)
                .await
                .context("РЅРµ СѓРґР°Р»РѕСЃСЊ РїСЂРёРІСЏР·Р°С‚СЊ TURN-РєР°РЅР°Р» Рє СЂРµР»РµСЋ СѓС‡Р°СЃС‚РЅРёРєР°")?;
            let receiver = allocation.take_receiver()?;
            let owner_relay_addr = allocation.local_addr();
            let keys = derive_link_keys(&job.room_key, &job.guest_id, &job.owner_id);
            let link = spawn_link(LinkTask {
                allocation,
                receiver,
                keys,
                generation: job.generation,
                link_id: job.guest_id.clone(),
                tx: tx.clone(),
            });
            let payload = SignalPayload::HubReady {
                v: PROTOCOL_VERSION,
                guest_id: job.guest_id.clone(),
                owner_relay_addr: owner_relay_addr.to_string(),
            };
            let json = serde_json::to_vec(&payload)?;
            let blob = seal_signal(&job.password_key, &job.room_id, &json)?;
            job.signal.send_custom_data(blob)?;
            Ok((owner_relay_addr, link))
        },
        CONNECT_TIMEOUT,
    )
    .await;
    match result {
        Ok((owner_relay_addr, link)) => {
            let _ = tx.send(Message::Event(Event::HubLinkReady {
                generation,
                guest_id,
                instance_id: job.instance_id,
                nickname: job.nickname,
                link,
                owner_relay_addr,
                guest_relay_addr: job.guest_relay_addr,
            }));
        }
        Err(reason) => {
            let _ = tx.send(Message::Event(Event::ApproveFailed {
                generation,
                instance_id: guest_id,
                reason,
            }));
        }
    }
}

/// Guest migrating to a new hub: allocate a fresh TURN relay.
pub async fn run_guest_hub_allocate(
    generation: u64,
    turn: crate::vk::TurnCredentials,
    tx: mpsc::UnboundedSender<Message>,
) {
    let result = guarded(
        async {
            let allocation = allocate_relay(&turn)
                .await
                .context("РЅРµ СѓРґР°Р»РѕСЃСЊ РІС‹РґРµР»РёС‚СЊ TURN-СЂРµР»РµР№ РґР»СЏ РЅРѕРІРѕРіРѕ РІР»Р°РґРµР»СЊС†Р°")?;
            let relay_addr = allocation.local_addr();
            Ok((allocation, relay_addr))
        },
        CONNECT_TIMEOUT,
    )
    .await;
    let _ = tx.send(Message::Event(Event::HubAllocated { generation, result }));
}

/// Guest migrating to a new hub: bind its fresh relay to the new owner relay
/// and start a new reliable link.
pub async fn run_guest_hub_connect(
    generation: u64,
    allocation: Arc<crate::net::turn::TurnAllocation>,
    owner_relay_addr: std::net::SocketAddr,
    keys: LinkKeys,
    tx: mpsc::UnboundedSender<Message>,
) {
    let result = guarded(
        async {
            allocation
                .bind_relay_peer(owner_relay_addr)
                .await
                .context("РЅРµ СѓРґР°Р»РѕСЃСЊ РїСЂРёРІСЏР·Р°С‚СЊ TURN-РєР°РЅР°Р» Рє СЂРµР»РµСЋ РЅРѕРІРѕРіРѕ РІР»Р°РґРµР»СЊС†Р°")?;
            let receiver = allocation.take_receiver()?;
            let link = spawn_link(LinkTask {
                allocation: allocation.clone(),
                receiver,
                keys,
                generation,
                link_id: LINK_OWNER_ID.to_owned(),
                tx: tx.clone(),
            });
            Ok(GuestConnected { link })
        },
        CONNECT_TIMEOUT,
    )
    .await;
    let _ = tx.send(Message::Event(Event::GuestLinkReady { generation, result }));
}

/// Guest side of an approval: bind the guest relay to the owner's relay and
/// start the link task.
pub struct GuestConnectJob {
    pub generation: u64,
    pub allocation: Arc<crate::net::turn::TurnAllocation>,
    pub owner_relay_addr: std::net::SocketAddr,
    pub keys: super::crypto::LinkKeys,
}

pub async fn run_connect_guest(job: GuestConnectJob, tx: mpsc::UnboundedSender<Message>) {
    let result = guarded(
        async {
            job.allocation
                .bind_relay_peer(job.owner_relay_addr)
                .await
                .context("РЅРµ СѓРґР°Р»РѕСЃСЊ РїСЂРёРІСЏР·Р°С‚СЊ TURN-РєР°РЅР°Р» Рє СЂРµР»РµСЋ РІР»Р°РґРµР»СЊС†Р°")?;
            let receiver = job.allocation.take_receiver()?;
            let link = spawn_link(LinkTask {
                allocation: job.allocation.clone(),
                receiver,
                keys: job.keys,
                generation: job.generation,
                link_id: LINK_OWNER_ID.to_owned(),
                tx: tx.clone(),
            });
            Ok(GuestConnected { link })
        },
        CONNECT_TIMEOUT,
    )
    .await;
    let _ = tx.send(Message::Event(Event::GuestLinkReady {
        generation: job.generation,
        result,
    }));
}
