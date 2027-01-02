// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
//! Director actor message handlers (commands from the frontend and events
//! from background tasks). Everything here is synchronous and short: I/O and
//! waiting happen in the tasks.

use super::*;
use crate::rooms::crypto::{decode_b64, decode_hex_32, link_keys_for_guest, open_signal, random_bytes, random_hex};
use crate::rooms::events::{ApprovedReady, GuestConnected, GuestPrepared, OwnerPrepared};
use crate::rooms::protocol::{
    AdminAction, LinkMessage, RosterEntry, SignalPayload, approval_aad,
    encode_attachment_binary, PROTOCOL_VERSION,
};
use crate::rooms::store::Role;
use std::io::{Read, Seek, SeekFrom};
use crate::rooms::tasks::{
    reconnect_signaling_job, run_approve, run_connect_guest, run_peer_accept, run_peer_allocate,
    run_peer_connect, run_prepare_guest, run_prepare_owner, ApproveJob, GuestConnectJob, GuestJob,
    OwnerJob, PeerAcceptJob,
};

const MAX_INSTANCE_ID_LEN: usize = 96;
/// Pending join requests not refreshed by a repeated `JoinRequest` for this
/// long are dropped (a waiting guest repeats every 3 seconds).
const PENDING_TTL_MS: u64 = 60_000;
/// How often the newly joined member repeats a `PeerJoin` it has not got a
/// `PeerReady` answer to yet.
const PEER_RESEND_INTERVAL: Duration = Duration::from_secs(2);
/// Give up allocating/connecting a direct mesh link after this long.
const PEER_OFFER_TIMEOUT: Duration = Duration::from_secs(45);
/// How many queued (not yet in flight) bytes per link an upload may pile up.
/// Keeps the link saturated without unbounded memory or long cancel delays.
const UPLOAD_LINK_SOFT_LIMIT: usize = 192 * 1024;

enum LinkOutcome {
    Continue,
    /// The guest completed the initial Welcome handshake and must now start
    /// direct links to all other members from the roster.
    Joined,
    End(String),
    /// The room/chat was deleted by another participant: remove the saved
    /// copy and return to the chat list.
    Deleted(String),
}

impl Director {
    pub(super) fn on_message(&mut self, message: Message) {
        match message {
            Message::Command(command) => self.on_command(command),
            Message::Event(event) => self.on_event(event),
        }
    }

    // -----------------------------------------------------------------------
    // Commands from the frontend
    // -----------------------------------------------------------------------

    fn on_command(&mut self, command: Command) {
        match command {
            Command::CreateRoom {
                access_token,
                link,
                nickname,
                password,
                reply,
            } => {
                let result = self.start_create(access_token, link, nickname, password);
                let _ = reply.send(result);
                self.publish_ui();
            }
            Command::JoinRoom {
                access_token,
                link,
                nickname,
                password,
                reply,
            } => {
                let result = self.start_join(access_token, link, nickname, password);
                let _ = reply.send(result);
                self.publish_ui();
            }
            Command::Approve {
                instance_id,
                reply,
            } => {
                let result = self.approve(&instance_id);
                let _ = reply.send(result);
                self.publish_ui();
            }
            Command::Reject {
                instance_id,
                reply,
            } => {
                let result = self.reject(&instance_id);
                let _ = reply.send(result);
                self.publish_ui();
            }
            Command::SendText { text, reply } => {
                let result = self.send_text(&text);
                let _ = reply.send(result);
                self.publish_ui();
            }
            Command::SendAttachment {
                kind,
                name,
                mime,
                data,
                duration_ms,
                reply,
            } => {
                let result = self.send_attachment(&kind, &name, &mime, data, duration_ms);
                let _ = reply.send(result);
                self.publish_ui();
            }
            Command::CancelUpload { upload_id, reply } => {
                let result = self.cancel_upload(&upload_id);
                let _ = reply.send(result);
                self.publish_ui();
            }
            Command::RoomAction {
                action,
                target,
                flag,
                reply,
            } => {
                let result = self.handle_room_action(&action, &target, flag);
                let _ = reply.send(result);
                self.publish_ui();
            }
            Command::Disconnect { reply } => {
                let result = self.disconnect();
                let _ = reply.send(result);
                self.publish_ui();
            }
        }
    }

    fn start_create(
        &mut self,
        access_token: String,
        link: Option<String>,
        nickname: String,
        password: String,
    ) -> Result<(), String> {
        if self.session.is_some() {
            return Err("Сначала отключитесь от текущей комнаты".to_owned());
        }
        let access_token = access_token.trim().to_owned();
        let nickname = normalize_nickname(&nickname).map_err(err_text)?;
        let (clean_password, personal_hint) = split_password_marker(&password);
        let password = clean_password.to_owned();
        validate_password(&password).map_err(err_text)?;
        let parsed = match link.as_deref().map(str::trim).filter(|value| !value.is_empty()) {
            Some(input) => Some(parse_room_link(input).map_err(err_text)?),
            None => None,
        };
        let mut owner_id = format!("owner-{}", random_hex(8));
        let mut room_key: [u8; 32] = random_bytes();
        let mut existing_file: Option<StoredFile> = None;
        // One VK call link is one room. If this device already stores a room
        // for the link, only the owner can reopen it with the right password;
        // creating a second room on the same link would collide in local
        // storage and in the VK call signaling.
        if let Some(parsed_link) = parsed.as_ref() {
            let dir = room_dir(&parsed_link.room_id);
            if dir.join("room.enc").exists() {
                match LocalStore::open(&dir, &parsed_link.room_id, &password) {
                    Ok(Some(store)) => match store.data.role {
                        Role::Owner => {
                            room_key = store.data.room_key_bytes().map_err(err_text)?;
                            if !store.data.owner_id.is_empty() {
                                owner_id = store.data.owner_id.clone();
                            } else if !store.data.member_id.is_empty() {
                                owner_id = store.data.member_id.clone();
                            }
                            let mut data = store.data;
                            if personal_hint {
                                data.personal = true;
                            }
                            existing_file = Some(data);
                        }
                        Role::Guest => {
                            return Err(
                                "На этой ссылке уже есть сохранённая комната, где вы участник. Создать вторую комнату на той же ссылке нельзя."
                                    .to_owned(),
                            );
                        }
                    },
                    Ok(None) => {}
                    Err(_) => {
                        return Err(
                            "На этой ссылке уже есть сохранённая комната. Введите её пароль, чтобы вернуться, или укажите другую ссылку."
                                .to_owned(),
                        );
                    }
                }
            }
        }
        let reopening = existing_file.is_some();
        let personal = personal_hint || existing_file.as_ref().is_some_and(|file| file.personal);
        let generation = self.next_generation;
        self.next_generation = self.next_generation.wrapping_add(1);
        let owner_instance_id = format!("inst-{}", random_hex(12));
        let link_input = parsed.as_ref().map(|parsed| parsed.link.clone());
        let status = if reopening {
            "Возврат в комнату…".to_owned()
        } else if access_token.is_empty() {
            "Создание комнаты через VK Teams…".to_owned()
        } else {
            "Создание комнаты через VK…".to_owned()
        };
        self.session = Some(ActiveSession::new_owner(
            generation,
            parsed,
            nickname.clone(),
            owner_id.clone(),
            owner_instance_id.clone(),
            room_key,
        ));
        if let Some(session) = self.session.as_mut() {
            session.owner_nickname = session.nickname.clone();
            session.status = Some(status);
            session.personal = personal;
        }
        tokio::spawn(run_prepare_owner(
            OwnerJob {
                generation,
                access_token,
                link_input,
                nickname,
                password,
                owner_id,
                owner_instance_id,
                room_key,
                existing_file,
                personal,
            },
            self.tx.clone(),
        ));
        Ok(())
    }

    fn start_join(
        &mut self,
        access_token: String,
        link: String,
        nickname: String,
        password: String,
    ) -> Result<(), String> {
        if self.session.is_some() {
            return Err("Сначала отключитесь от текущей комнаты".to_owned());
        }
        let access_token = access_token.trim().to_owned();
        let parsed = parse_room_link(&link).map_err(err_text)?;
        let nickname = normalize_nickname(&nickname).map_err(err_text)?;
        let (clean_password, personal_hint) = split_password_marker(&password);
        let password = clean_password.to_owned();
        validate_password(&password).map_err(err_text)?;
        // Saved rooms are bound to their link: a wrong password must not
        // silently replace a previously saved room, and the owner's room
        // cannot be joined as a guest.
        let mut previous_file: Option<StoredFile> = None;
        {
            let dir = room_dir(&parsed.room_id);
            if dir.join("room.enc").exists() {
                match LocalStore::open(&dir, &parsed.room_id, &password) {
                    Ok(Some(store)) => match store.data.role {
                        Role::Guest => {
                            previous_file = Some(store.data);
                        }
                        Role::Owner => {
                            return Err(
                                "На этой ссылке уже есть ваша комната-владелец. Откройте её из сохранённых комнат, чтобы вернуться как владелец."
                                    .to_owned(),
                            );
                        }
                    },
                    Ok(None) => {}
                    Err(_) => {
                        return Err(
                            "На этой ссылке уже сохранена комната с другим паролем. Введите пароль этой комнаты или укажите другую ссылку."
                                .to_owned(),
                        );
                    }
                }
            }
        }
        let personal = personal_hint || previous_file.as_ref().is_some_and(|file| file.personal);
        // The identity survives deletion of the saved room: keep the same
        // member_key and former member ids so the owner does not treat this
        // device as a stranger and old own messages stay "mine".
        if let Some((identity_key, identity_own_ids)) =
            crate::rooms::store::load_room_identity(&parsed.room_id)
        {
            let file = previous_file.get_or_insert_with(|| StoredFile {
                version: 1,
                room_id: parsed.room_id.clone(),
                link: parsed.link.clone(),
                role: Role::Guest,
                member_id: String::new(),
                nickname: nickname.clone(),
                owner_id: String::new(),
                room_key: String::new(),
                known_names: BTreeMap::new(),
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
            });
            if file.member_key.trim().is_empty() && !identity_key.trim().is_empty() {
                file.member_key = identity_key;
            }
            if !file.member_id.is_empty() && !file.own_ids.contains(&file.member_id) {
                file.own_ids.push(file.member_id.clone());
            }
            for id in identity_own_ids {
                if !file.own_ids.iter().any(|known| known == &id) {
                    file.own_ids.push(id);
                }
            }
        }
        if let Some(file) = previous_file.as_mut() {
            file.personal = personal;
        }
        // A returning member of a personal chat has the room key and a stable
        // device identity stored locally: resume directly instead of asking
        // the other participant (who may be offline) for approval.
        let resume = personal
            && previous_file.as_ref().is_some_and(|file| {
                !file.member_id.trim().is_empty()
                    && file.room_key_bytes().is_ok()
                    && !file.member_key.trim().is_empty()
                    && file
                        .known_names
                        .keys()
                        .any(|id| id != &file.member_id)
            });
        let member_key = previous_file
            .as_ref()
            .map(|file| file.member_key.trim().to_owned())
            .filter(|key| !key.is_empty())
            .unwrap_or_else(|| random_hex(16));
        let generation = self.next_generation;
        self.next_generation = self.next_generation.wrapping_add(1);
        let instance_id = format!("inst-{}", random_hex(12));
        let mut session = ActiveSession::new_guest(
            generation,
            parsed.clone(),
            nickname.clone(),
            instance_id.clone(),
        );
        session.status = Some(if access_token.is_empty() {
            "Подключение к звонку через VK Teams…".to_owned()
        } else {
            "Подключение к звонку через VK…".to_owned()
        });
        session.personal = personal;
        session.resumed = resume;
        self.session = Some(session);
        tokio::spawn(run_prepare_guest(
            GuestJob {
                generation,
                access_token,
                link_input: parsed.link,
                nickname,
                password,
                instance_id,
                previous_file,
                member_key,
                personal,
                resume,
            },
            self.tx.clone(),
        ));
        Ok(())
    }

    fn approve(&mut self, instance_id: &str) -> Result<(), String> {
        let Some(session) = self.session.as_mut() else {
            return Err("Нет активной комнаты".to_owned());
        };
        if !session.is_approver() {
            return Err("Одобрять заявки может только владелец или ответственный участник комнаты".to_owned());
        }
        let Some(index) = session
            .pending
            .iter()
            .position(|request| request.instance_id == instance_id)
        else {
            return Err("Заявка уже неактуальна".to_owned());
        };
        let request = session.pending.remove(index);
        let turn = session
            .turn
            .clone()
            .ok_or_else(|| "TURN-учётные данные недоступны".to_owned())?;
        let signal = session
            .signal
            .clone()
            .ok_or_else(|| "VK-сигналинг недоступен".to_owned())?;
        let guest_id = format!("guest-{}", random_hex(8));
        let job = ApproveJob {
            generation: session.generation,
            instance_id: request.instance_id.clone(),
            guest_id,
            nickname: request.nickname.clone(),
            member_key: request.member_key.clone(),
            guest_pubkey: request.pubkey,
            guest_relay_addr: request.relay_addr,
            room_id: session.room_link.room_id.clone(),
            room_key: session.room_key,
            password_key: session.password_key,
            owner_id: session.member_id.clone(),
            owner_instance_id: session.instance_id.clone(),
            owner_nickname: session.nickname.clone(),
            turn,
            signal,
        };
        session.status = Some(format!("Подключение участника {}…", request.nickname));
        tokio::spawn(run_approve(job, self.tx.clone()));
        Ok(())
    }

    fn reject(&mut self, instance_id: &str) -> Result<(), String> {
        let Some(session) = self.session.as_mut() else {
            return Err("Нет активной комнаты".to_owned());
        };
        if !session.is_approver() {
            return Err("Отклонять заявки может только владелец или ответственный участник комнаты".to_owned());
        }
        let Some(index) = session
            .pending
            .iter()
            .position(|request| request.instance_id == instance_id)
        else {
            return Err("Заявка уже неактуальна".to_owned());
        };
        let request = session.pending.remove(index);
        if let Some(signal) = &session.signal {
            let payload = SignalPayload::JoinRejected {
                v: PROTOCOL_VERSION,
                instance_id: request.instance_id,
                reason: "Заявка отклонена".to_owned(),
            };
            let _ = send_signal_payload(
                signal,
                &session.password_key,
                &session.room_link.room_id,
                &payload,
            );
        }
        Ok(())
    }

    fn send_text(&mut self, text: &str) -> Result<(), String> {
        let Some(session) = self.session.as_mut() else {
            return Err("Нет активной комнаты".to_owned());
        };
        if session.phase != Phase::Connected {
            return Err("Комната ещё не подключена".to_owned());
        }
        let text = validate_text(text).map_err(err_text)?;
        let reply = session
            .reply_draft
            .take()
            .and_then(|message_id| reply_from_message(session, &message_id));
        let reply_ui = ui_reply(reply.clone(), &session.known_names);
        let sequence = session.next_seq;
        let (frame, sent_at_ms) = seal_chat_frame(
            &session.room_link.room_id,
            &session.member_id,
            sequence,
            &text,
            &session.room_key,
            reply,
        )
        .map_err(err_text)?;

        session.next_seq = session.next_seq.wrapping_add(1);
        if let Some(store) = session.store.as_mut() {
            store.push_frame(&frame);
        }
        let sender_id = session.member_id.clone();
        let nickname = session.nickname.clone();
        session.push_message(UiMessage {
            id: format!("{sender_id}:{sequence}"),
            sender_id,
            nickname,
            text,
            sent_at_ms,
            mine: true,
            attachment: None,
            reply: reply_ui,
            status: Some("sent".to_owned()),
            edited: false,
        });
        persist_session_store(session);
        broadcast_chat_frame(session, &frame, None)?;
        send_fast_frame(session, &frame);
        Ok(())
    }

    /// Start an outgoing attachment upload in the background. The message
    /// appears immediately with status "sending"; chunks are sealed and
    /// relayed one by one by [`Self::on_upload_chunk`], updating progress and
    /// allowing cancellation.
    fn send_attachment(
        &mut self,
        kind: &str,
        name: &str,
        mime: &str,
        data: Vec<u8>,
        duration_ms: u64,
    ) -> Result<(), String> {
        let meta = AttachmentMeta {
            id: random_hex(12),
            ..attachments::normalize_meta(kind, name, mime, data.len() as u64, duration_ms)
                .map_err(err_text)?
        };
        let sent_at_ms = unix_ms();
        let (generation, upload_id, links) = {
            let Some(session) = self.session.as_mut() else {
                return Err("Нет активной комнаты".to_owned());
            };
            if session.phase != Phase::Connected {
                return Err("Комната ещё не подключена".to_owned());
            }
            let room_id = session.room_link.room_id.clone();
            // Local decrypted copy for preview/playback on this device.
            attachments::write_complete_file(&room_id, &meta, &data).map_err(err_text)?;
            let mut state = AttachmentState::new(meta.clone());
            state.local_ready = true;
            session.attachments.insert(meta.id.clone(), state);
            let ui = session
                .attachments
                .get(&meta.id)
                .map(|state| attachment_ui(&room_id, state))
                .expect("attachment state inserted");
            let sender_id = session.member_id.clone();
            let nickname = session.nickname.clone();
            session.push_message(UiMessage {
                id: meta.id.clone(),
                sender_id,
                nickname,
                text: String::new(),
                sent_at_ms,
                mine: true,
                attachment: Some(ui),
                reply: None,
                status: Some("sending".to_owned()),
                edited: false,
            });
            let links: Vec<LinkHandle> = session
                .peer_links
                .values()
                .map(|state| state.link.clone())
                .collect();
            (session.generation, meta.id.clone(), links)
        };
        let tx = self.tx.clone();
        let task_meta = meta.clone();
        let task_upload_id = upload_id.clone();
        let handle = tokio::spawn(async move {
            let mut index = 0u32;
            for raw in data.chunks(CHUNK_RAW_BYTES) {
                // Wait until the links have drained enough of the previous
                // chunk. The old fixed 18 ms sleep capped uploads at ~2.4 MB/s;
                // this adaptive pacing lets fast links run at full window speed
                // while keeping slow links bounded and cancellation responsive.
                if index > 0 {
                    loop {
                        let backlog = links
                            .iter()
                            .map(LinkHandle::backlog_bytes)
                            .max()
                            .unwrap_or(0);
                        if backlog <= UPLOAD_LINK_SOFT_LIMIT {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(3)).await;
                    }
                }
                let chunk = AttachmentChunk {
                    id: task_meta.id.clone(),
                    kind: task_meta.kind.clone(),
                    name: task_meta.name.clone(),
                    mime: task_meta.mime.clone(),
                    size: task_meta.size,
                    chunk_index: index,
                    chunk_count: task_meta.chunk_count,
                    duration_ms: task_meta.duration_ms,
                    data: String::new(),
                    raw: Some(raw.to_vec()),
                };
                let (ack_tx, ack_rx) = oneshot::channel();
                if tx
                    .send(Message::Event(Event::UploadChunk {
                        generation,
                        upload_id: task_upload_id.clone(),
                        chunk,
                        sent_at_ms,
                        ack: ack_tx,
                    }))
                    .is_err()
                {
                    return;
                }
                index += 1;
                if ack_rx.await.is_err() {
                    return;
                }
            }
        });
        self.uploads.insert(upload_id, handle.abort_handle());
        Ok(())
    }

    fn on_upload_chunk(
        &mut self,
        generation: u64,
        upload_id: String,
        chunk: AttachmentChunk,
        sent_at_ms: u64,
        ack: oneshot::Sender<()>,
    ) {
        let valid = self.uploads.contains_key(&upload_id)
            && self.session.as_ref().is_some_and(|session| {
                session.generation == generation
                    && session.phase == Phase::Connected
                    && session
                        .attachments
                        .get(&upload_id)
                        .is_some_and(|state| !state.cancelled)
            });
        if !valid {
            if let Some(handle) = self.uploads.remove(&upload_id) {
                handle.abort();
            }
            return;
        }
        let Some(session) = self.session.as_mut() else {
            return;
        };
        let room_id = session.room_link.room_id.clone();
        let room_key = session.room_key;
        let sender_id = session.member_id.clone();
        let sequence = session.next_seq;
        let raw = match chunk.raw.clone() {
            Some(raw) => raw,
            None => match decode_b64(&chunk.data) {
                Ok(raw) => raw,
                Err(_) => return,
            },
        };
        let Ok(plain) = encode_attachment_binary(&chunk, &raw, sent_at_ms) else {
            return;
        };
        let Ok(frame) =
            crate::rooms::frames::seal(&room_id, &sender_id, sequence, &plain, &room_key)
        else {
            return;
        };
        let frame_b64 = encode_b64(&frame);
        session.next_seq = sequence.wrapping_add(1);
        let mut local_chunk = chunk;
        local_chunk.data = String::new();
        local_chunk.raw = Some(raw);
        let decoded = DecodedChat {
            sender_id: sender_id.clone(),
            sequence,
            text: String::new(),
            sent_at_ms,
            attachment: Some(local_chunk),
            attachment_cancel: None,
            deleted_ids: Vec::new(),
            reply: None,
            edit: None,
        };
        let outcome = ingest_decoded_frame(session, &frame_b64, decoded, true);
        if !outcome.accepted() {
            if let Some(handle) = self.uploads.remove(&upload_id) {
                handle.abort();
            }
            if let Some(session) = self.session.as_mut() {
                if let Some(message) = session.messages.iter_mut().rev().find(|message| {
                    message
                        .attachment
                        .as_ref()
                        .is_some_and(|attachment| attachment.id == upload_id)
                }) {
                    message.status = Some("failed".to_owned());
                }
                persist_session_store(session);
            }
            return;
        }
        let _ = broadcast_binary_frame(session, &frame, None);
        if outcome == IngestOutcome::AttachmentCompleted {
            if let Some(handle) = self.uploads.remove(&upload_id) {
                handle.abort();
            }
            if let Some(session) = self.session.as_mut() {
                if let Some(message) = session.messages.iter_mut().rev().find(|message| {
                    message
                        .attachment
                        .as_ref()
                        .is_some_and(|attachment| attachment.id == upload_id)
                }) && !matches!(
                    message.status.as_deref(),
                    Some("delivered") | Some("read")
                ) {
                    message.status = Some("sent".to_owned());
                }
                persist_session_store(session);
            }
        } else {
            // Release the upload task so it can queue the next chunk.
            let _ = ack.send(());
        }
    }

    fn cancel_upload(&mut self, upload_id: &str) -> Result<(), String> {
        let Some(handle) = self.uploads.remove(upload_id) else {
            return Err("Отправка уже завершена".to_owned());
        };
        handle.abort();
        let Some(session) = self.session.as_mut() else {
            return Ok(());
        };
        if session.phase != Phase::Connected {
            return Ok(());
        }
        let cancellable = session
            .attachments
            .get(upload_id)
            .is_some_and(|state| !state.complete && !state.cancelled);
        if !cancellable {
            return Ok(());
        }
        let room_id = session.room_link.room_id.clone();
        let room_key = session.room_key;
        let sender_id = session.member_id.clone();
        let sequence = session.next_seq;
        let sent_at_ms = unix_ms();
        let payload = ChatPayload {
            text: String::new(),
            sent_at_ms,
            attachment: None,
            attachment_cancel: Some(upload_id.to_owned()),
            deleted_ids: Vec::new(),
            reply: None,
            edit: None,
        };
        let json = serde_json::to_vec(&payload).map_err(|error| error.to_string())?;
        let frame = crate::rooms::frames::seal(&room_id, &sender_id, sequence, &json, &room_key)
            .map_err(err_text)?;
        let frame_b64 = encode_b64(&frame);
        session.next_seq = sequence.wrapping_add(1);
        let decoded = DecodedChat {
            sender_id,
            sequence,
            text: String::new(),
            sent_at_ms,
            attachment: None,
            attachment_cancel: Some(upload_id.to_owned()),
            deleted_ids: Vec::new(),
            reply: None,
            edit: None,
        };
        let outcome = ingest_decoded_frame(session, &frame_b64, decoded, true);
        if outcome.accepted() {
            let _ = broadcast_chat_frame(session, &frame_b64, None);
            send_fast_frame(session, &frame_b64);
            persist_session_store(session);
        }
        Ok(())
    }

    fn handle_room_action(
        &mut self,
        action: &str,
        target: &str,
        flag: bool,
    ) -> Result<(), String> {
        match action {
            "remove_member" => {
                let Some(session) = self.session.as_mut() else {
                    return Err("Нет активной комнаты".to_owned());
                };
                if !can_moderate(session) {
                    return Err("Удалять участников могут только владелец и админы".to_owned());
                }
                if session.phase != Phase::Connected {
                    return Err("Комната ещё не подключена".to_owned());
                }
                moderate_remove_member(session, target, flag)
            }
            "set_admin" => {
                let Some(session) = self.session.as_mut() else {
                    return Err("Нет активной комнаты".to_owned());
                };
                if session.role != Role::Owner || session.phase != Phase::Connected {
                    return Err("Назначать админов может только владелец".to_owned());
                }
                if target.is_empty() || target == session.member_id {
                    return Err("Нельзя изменить роль владельца".to_owned());
                }
                if !session.members.iter().any(|entry| entry.id == target) {
                    return Err("Участник уже не в комнате".to_owned());
                }
                session.admins.retain(|id| id != target);
                if flag {
                    session.admins.push(target.to_owned());
                }
                if let Some(store) = session.store.as_mut() {
                    store.data.admins = session.admins.clone();
                }
                broadcast_room_state(session, None);
                persist_session_store(session);
                Ok(())
            }
            "reply" => {
                let Some(session) = self.session.as_mut() else {
                    return Err("Нет активной комнаты".to_owned());
                };
                if session.phase != Phase::Connected {
                    return Err("Комната ещё не подключена".to_owned());
                }
                session.reply_draft = if target.trim().is_empty() {
                    None
                } else {
                    Some(target.trim().to_owned())
                };
                Ok(())
            }
            "typing" => {
                let Some(session) = self.session.as_mut() else {
                    return Ok(());
                };
                if session.phase != Phase::Connected {
                    return Ok(());
                }
                let message = LinkMessage::Typing {
                    v: PROTOCOL_VERSION,
                    typing: flag,
                };
                for state in session.peer_links.values() {
                    let _ = send_link_message(&state.link, &message);
                }
                Ok(())
            }
            "mark_read" => {
                let Some(session) = self.session.as_mut() else {
                    return Ok(());
                };
                if session.phase == Phase::Connected {
                    send_read_receipts(session);
                }
                Ok(())
            }
            "profile" => {
                let Some(session) = self.session.as_mut() else {
                    return Ok(());
                };
                if session.phase != Phase::Connected {
                    return Ok(());
                }
                let value: serde_json::Value = serde_json::from_str(target)
                    .map_err(|_| "Некорректные данные профиля".to_owned())?;
                let mut changed = false;
                if let Some(raw_nickname) = value.get("nickname").and_then(|v| v.as_str()) {
                    let raw_nickname = raw_nickname.trim();
                    if !raw_nickname.is_empty() && raw_nickname != session.nickname {
                        let nickname = normalize_nickname(raw_nickname).map_err(err_text)?;
                        let wanted = normalized_nickname(&nickname);
                        let own_key = session
                            .store
                            .as_ref()
                            .map(|store| {
                                if store.data.member_key.trim().is_empty() {
                                    store.data.member_id.clone()
                                } else {
                                    store.data.member_key.clone()
                                }
                            })
                            .filter(|key| !key.is_empty())
                            .unwrap_or_else(|| session.member_id.clone());
                        if let Some(owner_key) = session.nickname_owners.get(&wanted)
                            && owner_key != &own_key
                        {
                            return Err("Этот ник уже занят в комнате".to_owned());
                        }
                        if session
                            .members
                            .iter()
                            .any(|entry| {
                                entry.id != session.member_id
                                    && normalized_nickname(&entry.nickname) == wanted
                            })
                        {
                            return Err("Этот ник уже занят в комнате".to_owned());
                        }
                        session.nickname = nickname.clone();
                        session
                            .known_names
                            .insert(session.member_id.clone(), nickname.clone());
                        if let Some(entry) = session
                            .members
                            .iter_mut()
                            .find(|entry| entry.id == session.member_id)
                        {
                            entry.nickname = nickname;
                        }
                        session.nickname_owners.insert(wanted, own_key);
                        changed = true;
                    }
                }
                if let Some(raw_avatar) = value.get("avatar").and_then(|v| v.as_str()) {
                    let trimmed = raw_avatar.trim();
                    if trimmed.is_empty() {
                        if session.avatars.remove(&session.member_id).is_some() {
                            changed = true;
                        }
                    } else if trimmed.len() > 128 * 1024 {
                        return Err("Аватар слишком большой".to_owned());
                    } else {
                        session
                            .avatars
                            .insert(session.member_id.clone(), trimmed.to_owned());
                        changed = true;
                    }
                }
                if let Some(raw_bio) = value.get("bio").and_then(|v| v.as_str()) {
                    let trimmed = raw_bio.trim();
                    if trimmed.chars().count() > 200 {
                        return Err(
                            "Описание профиля слишком длинное (максимум 200 символов)"
                                .to_owned(),
                        );
                    }
                    if trimmed.is_empty() {
                        if session.bios.remove(&session.member_id).is_some() {
                            changed = true;
                        }
                    } else if session.bios.get(&session.member_id).map(String::as_str)
                        != Some(trimmed)
                    {
                        session
                            .bios
                            .insert(session.member_id.clone(), trimmed.to_owned());
                        changed = true;
                    }
                }
                if changed {
                    if let Some(store) = session.store.as_mut() {
                        store.data.nickname = session.nickname.clone();
                        store.data.known_names = session.known_names.clone();
                        store.data.nickname_owners = session.nickname_owners.clone();
                        store.data.avatars = session.avatars.clone();
                        store.data.bios = session.bios.clone();
                    }
                    broadcast_room_state(session, None);
                    persist_session_store(session);
                }
                Ok(())
            }
            "call_signal" => {
                let Some(session) = self.session.as_mut() else {
                    return Err("Нет активной комнаты".to_owned());
                };
                if session.phase != Phase::Connected {
                    return Err("Комната ещё не подключена".to_owned());
                }
                let value: serde_json::Value = serde_json::from_str(target)
                    .map_err(|_| "Некорректный сигнал звонка".to_owned())?;
                let to_id = value
                    .get("to")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_owned();
                let data = value
                    .get("data")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_owned();
                if data.is_empty() || data.len() > 64 * 1024 {
                    return Err("Некорректный размер сигнала звонка".to_owned());
                }
                if !to_id.is_empty()
                    && !session.members.iter().any(|entry| entry.id == to_id)
                {
                    return Err("Собеседник уже не в комнате".to_owned());
                }
                let Some(signal) = session.signal.as_ref() else {
                    return Err("VK-сигналинг недоступен".to_owned());
                };
                let payload = SignalPayload::CallSignal {
                    v: PROTOCOL_VERSION,
                    from_id: session.member_id.clone(),
                    to_id,
                    data,
                };
                send_signal_payload(
                    signal,
                    &session.password_key,
                    &session.room_link.room_id,
                    &payload,
                )
            }
            "pin_message" => {
                let Some(session) = self.session.as_mut() else {
                    return Err("Нет активной комнаты".to_owned());
                };
                if session.phase != Phase::Connected {
                    return Err("Комната ещё не подключена".to_owned());
                }
                if session.members.len() > 2 && !can_moderate(session) {
                    return Err(
                        "Закреплять сообщения в группе могут владелец и админы".to_owned(),
                    );
                }
                let id = target.trim().to_owned();
                if id.is_empty() {
                    return Err("Некорректное сообщение".to_owned());
                }
                if let Some(index) = session.pinned_ids.iter().position(|item| item == &id) {
                    session.pinned_ids.remove(index);
                } else {
                    if !session.messages.iter().any(|message| message.id == id) {
                        return Err("Сообщение не найдено или уже удалено".to_owned());
                    }
                    if session.pinned_ids.len() >= 10 {
                        session.pinned_ids.pop();
                    }
                    session.pinned_ids.insert(0, id);
                }
                if let Some(store) = session.store.as_mut() {
                    store.data.pinned_ids = session.pinned_ids.clone();
                }
                broadcast_room_state(session, None);
                persist_session_store(session);
                Ok(())
            }
            "edit_message" => self.edit_message(target),
            "delete_message" => self.delete_message(target),
            "delete_room" => self.delete_room(),
            "delete_chat" => self.delete_chat(),
            "transfer_owner" => self.transfer_owner(target),
            _ => Err("Неизвестное действие".to_owned()),
        }
    }

    fn delete_message(&mut self, message_id: &str) -> Result<(), String> {
        let Some(session) = self.session.as_mut() else {
            return Err("Нет активной комнаты".to_owned());
        };
        if session.phase != Phase::Connected {
            return Err("Комната ещё не подключена".to_owned());
        }
        let Some(sender_id) = message_sender(session, message_id) else {
            return Err("Сообщение не найдено или уже удалено".to_owned());
        };
        if !can_moderate(session) && sender_id != session.member_id {
            return Err("Нельзя удалить чужое сообщение".to_owned());
        }
        // Deleting an attachment that is still uploading cancels the upload.
        if let Some(handle) = self.uploads.remove(message_id) {
            handle.abort();
        }
        let room_id = session.room_link.room_id.clone();
        let room_key = session.room_key;
        let sender_id = session.member_id.clone();
        let sequence = session.next_seq;
        let sent_at_ms = unix_ms();
        let payload = ChatPayload {
            text: String::new(),
            sent_at_ms,
            attachment: None,
            attachment_cancel: None,
            deleted_ids: vec![message_id.to_owned()],
            reply: None,
            edit: None,
        };
        let json = serde_json::to_vec(&payload).map_err(|error| error.to_string())?;
        let frame = crate::rooms::frames::seal(&room_id, &sender_id, sequence, &json, &room_key)
            .map_err(err_text)?;
        let frame_b64 = encode_b64(&frame);
        session.next_seq = sequence.wrapping_add(1);
        let decoded = DecodedChat {
            sender_id,
            sequence,
            text: String::new(),
            sent_at_ms,
            attachment: None,
            attachment_cancel: None,
            deleted_ids: vec![message_id.to_owned()],
            reply: None,
            edit: None,
        };
        let outcome = ingest_decoded_frame(session, &frame_b64, decoded, true);
        if outcome.accepted() {
            let _ = broadcast_chat_frame(session, &frame_b64, None);
            send_fast_frame(session, &frame_b64);
            persist_session_store(session);
        }
        Ok(())
    }

    /// Edit an own text message and broadcast the edit control frame to every
    /// participant (fast path over VK signaling + reliable link copy).
    fn edit_message(&mut self, target: &str) -> Result<(), String> {
        let Some(session) = self.session.as_mut() else {
            return Err("Нет активной комнаты".to_owned());
        };
        if session.phase != Phase::Connected {
            return Err("Комната ещё не подключена".to_owned());
        }
        let value: serde_json::Value = serde_json::from_str(target)
            .map_err(|_| "Некорректные данные сообщения".to_owned())?;
        let id = value
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_owned();
        if id.is_empty() {
            return Err("Некорректное сообщение".to_owned());
        }
        let raw_text = value.get("text").and_then(|v| v.as_str()).unwrap_or("");
        let text = validate_text(raw_text).map_err(err_text)?;
        let Some(message) = session.messages.iter().find(|message| message.id == id) else {
            return Err("Сообщение не найдено или уже удалено".to_owned());
        };
        if message.sender_id != session.member_id || !message.mine {
            return Err("Редактировать можно только свои сообщения".to_owned());
        }
        if message.attachment.is_some() {
            return Err("Вложения нельзя редактировать".to_owned());
        }
        if message.text == text {
            return Ok(());
        }
        let room_id = session.room_link.room_id.clone();
        let room_key = session.room_key;
        let sender_id = session.member_id.clone();
        let sequence = session.next_seq;
        let sent_at_ms = unix_ms();
        let edit = ChatEdit {
            id: id.clone(),
            text: text.clone(),
        };
        let payload = ChatPayload {
            text: String::new(),
            sent_at_ms,
            attachment: None,
            attachment_cancel: None,
            deleted_ids: Vec::new(),
            reply: None,
            edit: Some(edit.clone()),
        };
        let json = serde_json::to_vec(&payload).map_err(|error| error.to_string())?;
        let frame = crate::rooms::frames::seal(&room_id, &sender_id, sequence, &json, &room_key)
            .map_err(err_text)?;
        let frame_b64 = encode_b64(&frame);
        session.next_seq = sequence.wrapping_add(1);
        let decoded = DecodedChat {
            sender_id,
            sequence,
            text: String::new(),
            sent_at_ms,
            attachment: None,
            attachment_cancel: None,
            deleted_ids: Vec::new(),
            reply: None,
            edit: Some(edit),
        };
        let outcome = ingest_decoded_frame(session, &frame_b64, decoded, true);
        if !outcome.accepted() {
            return Err("Не удалось изменить сообщение".to_owned());
        }
        let _ = broadcast_chat_frame(session, &frame_b64, None);
        send_fast_frame(session, &frame_b64);
        persist_session_store(session);
        Ok(())
    }

    fn delete_room(&mut self) -> Result<(), String> {
        let Some(session) = self.session.as_ref() else {
            return Err("Нет активной комнаты".to_owned());
        };
        if session.role != Role::Owner {
            return Err("Удалить комнату может только владелец".to_owned());
        }
        self.delete_session_and_saved("Владелец удалил комнату")
    }

    /// Delete a personal chat (or, for the owner, a group) for everyone:
    /// connected participants drop it from their saved chats and leave.
    fn delete_chat(&mut self) -> Result<(), String> {
        let Some(session) = self.session.as_ref() else {
            return Err("Нет активной комнаты".to_owned());
        };
        if session.role != Role::Owner && session.members.len() > 2 {
            return Err(
                "Удалить групповой чат может только владелец; участник может удалить только личный чат."
                    .to_owned(),
            );
        }
        self.delete_session_and_saved("Чат удалён")
    }

    /// Explicitly hand the owner role to another participant. Unlike the old
    /// hub migration this does not move any links: the room is already a mesh,
    /// only the owner flag changes and the old owner stays as a participant.
    fn transfer_owner(&mut self, target: &str) -> Result<(), String> {
        let Some(session) = self.session.as_mut() else {
            return Err("Нет активной комнаты".to_owned());
        };
        if session.role != Role::Owner || session.phase != Phase::Connected {
            return Err("Передать комнату может только владелец".to_owned());
        }
        if target.is_empty() || target == session.member_id {
            return Err("Нельзя передать комнату самому себе".to_owned());
        }
        if !session.peer_links.contains_key(target) {
            return Err("Участник уже не в комнате".to_owned());
        }
        let Some(new_owner_nickname) = session
            .members
            .iter()
            .find(|entry| entry.id == target)
            .map(|entry| entry.nickname.clone())
        else {
            return Err("Участник уже не в комнате".to_owned());
        };
        let message = LinkMessage::OwnerChanged {
            v: PROTOCOL_VERSION,
            owner_id: target.to_owned(),
            owner_nickname: new_owner_nickname.clone(),
        };
        for state in session.peer_links.values() {
            let _ = send_link_message(&state.link, &message);
        }
        let old_owner_id = session.member_id.clone();
        set_room_owner(session, Some((target.to_owned(), new_owner_nickname)));
        session.admins.retain(|id| id != target);
        session.role = Role::Guest;
        session.pending.clear();
        if let Some(store) = session.store.as_mut() {
            store.data.role = Role::Guest;
            store.data.owner_id = target.to_owned();
            store.data.member_id = old_owner_id.clone();
            if store.data.member_key.trim().is_empty() {
                store.data.member_key = old_owner_id.clone();
            }
            store.data.mark_own(&old_owner_id);
            store.data.admins = session.admins.clone();
        }
        save_room_state(session);
        persist_session_store(session);
        broadcast_room_state(session, None);
        Ok(())
    }

    fn disconnect(&mut self) -> Result<(), String> {
        for (_, handle) in self.uploads.drain() {
            handle.abort();
        }
        let Some(mut session) = self.session.take() else {
            return Ok(());
        };
        if session.phase == Phase::Connected {
            let reason = if session.role == Role::Owner {
                "Владелец вышел из комнаты — она продолжает работать"
            } else {
                "Участник вышел из комнаты"
            };
            let bye = bye_bytes(reason);
            for state in session.peer_links.values() {
                state.link.send_then_close(bye.clone());
            }
        }
        // Tell every member via VK signaling so links are cleaned up even if
        // the final link message is lost.
        if !session.room_link.room_id.is_empty()
            && let Some(signal) = &session.signal
        {
            let payload = SignalPayload::Leave {
                v: PROTOCOL_VERSION,
                instance_id: session.instance_id.clone(),
            };
            let _ = send_signal_payload(
                signal,
                &session.password_key,
                &session.room_link.room_id,
                &payload,
            );
        }
        if session.role == Role::Owner {
            let others_remain = session.members.iter().any(|entry| entry.id != session.member_id);
            let old_owner_id = session.member_id.clone();
            if others_remain {
                // The room lives on without an owner. This device returns as
                // a regular participant: keep its identity so old messages
                // stay "mine" and its nickname stays reserved.
                if let Some(store) = session.store.as_mut() {
                    store.data.role = Role::Guest;
                    store.data.owner_id = String::new();
                    store.data.member_id = old_owner_id.clone();
                    if store.data.member_key.trim().is_empty() {
                        store.data.member_key = old_owner_id.clone();
                    }
                    store.data.mark_own(&old_owner_id);
                    store.data.nickname = session.nickname.clone();
                }
            }
        }
        // Local history is wiped on exit; credentials and device identity stay
        // so the room can be re-entered by password and history is re-sent by
        // any available participant.
        wipe_local_history(&mut session);
        if session.store_persisted {
            let _ = persist_session_store(&mut session);
        }
        drop(session);
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Periodic housekeeping
    // -----------------------------------------------------------------------

    pub(super) fn on_tick(&mut self) {
        let tx = self.tx.clone();
        let Some(session) = self.session.as_mut() else {
            return;
        };
        if session.phase == Phase::WaitingApproval {
            // Repeat the sealed JoinRequest until the admission host answers:
            // either side's first custom-data may be lost or sent before the
            // other side finished connecting to VK signaling.
            let signal = session.signal.as_ref();
            let Some(net) = session.guest_net.as_mut() else {
                return;
            };
            if net.last_sent.elapsed() < RESEND_INTERVAL {
                return;
            }
            net.last_sent = Instant::now();
            if let Some(signal) = signal {
                let _ = signal.send_custom_data(net.request_blob.clone());
            }
            return;
        }
        if session.phase != Phase::Connected {
            return;
        }
        // Only the admission host keeps pending requests; all other members
        // ignore them so an ownerless room elects one deterministic host.
        let before = session.pending.len();
        if session.is_approver() {
            let now = unix_ms();
            session
                .pending
                .retain(|request| now.saturating_sub(request.last_seen_ms) < PENDING_TTL_MS);
        } else if !session.pending.is_empty() {
            session.pending.clear();
        }
        let typing_before = session.typing.len();
        let now_instant = Instant::now();
        session.typing.retain(|_, until| *until > now_instant);
        let typing_changed = session.typing.len() != typing_before;
        resend_peer_offers(session);
        ensure_mesh_links(session, &tx);
        request_missing_attachments(session);
        if session.pending.len() != before || typing_changed {
            let _ = session;
            self.publish_ui();
        }
    }

    // -----------------------------------------------------------------------
    // Events from background tasks
    // -----------------------------------------------------------------------

    pub(super) fn on_event(&mut self, event: Event) {
        match event {
            Event::UploadChunk {
                generation,
                upload_id,
                chunk,
                sent_at_ms,
                ack,
            } => self.on_upload_chunk(generation, upload_id, chunk, sent_at_ms, ack),
            Event::OwnerPrepared { generation, result } => {
                self.on_owner_prepared(generation, result)
            }
            Event::GuestPrepared { generation, result } => {
                self.on_guest_prepared(generation, result)
            }
            Event::GuestLinkReady { generation, result } => {
                self.on_guest_link_ready(generation, result)
            }
            Event::ApproveReady {
                generation,
                instance_id,
                ready,
            } => self.on_approve_ready(generation, instance_id, ready),
            Event::ApproveFailed {
                generation,
                instance_id,
                reason,
            } => self.on_approve_failed(generation, instance_id, reason),
            Event::SignalingCustomData { generation, blob } => {
                self.on_signaling_custom_data(generation, blob)
            }
            Event::SignalingClosed { generation, reason } => {
                self.on_signaling_closed(generation, reason)
            }
            Event::SignalingReconnected { generation, result } => {
                self.on_signaling_reconnected(generation, result)
            }
            Event::PeerAllocated {
                generation,
                target_id,
                result,
            } => self.on_peer_allocated(generation, target_id, result),
            Event::PeerLinkReady {
                generation,
                peer_id,
                instance_id,
                nickname,
                result,
            } => self.on_peer_link_ready(generation, peer_id, instance_id, nickname, result),
            Event::PeerAcceptReady {
                generation,
                peer_id,
                instance_id,
                nickname,
                link,
                relay_addr,
            } => self.on_peer_accept_ready(
                generation,
                peer_id,
                instance_id,
                nickname,
                link,
                relay_addr,
            ),
            Event::PeerAcceptFailed {
                generation,
                peer_id,
                reason,
            } => self.on_peer_accept_failed(generation, peer_id, reason),
            Event::LinkMessage {
                generation,
                link_id,
                bytes,
            } => self.on_link_message(generation, link_id, bytes),
            Event::LinkClosed {
                generation,
                link_id,
                reason,
            } => self.on_link_closed(generation, link_id, reason),
        }
        self.publish_ui();
    }

    fn on_owner_prepared(&mut self, generation: u64, result: Result<OwnerPrepared, String>) {
        let Some(session) = self.session.as_mut() else {
            return;
        };
        if session.generation != generation
            || session.role != Role::Owner
            || session.phase != Phase::Preparing
        {
            return;
        }
        match result {
            Ok(prepared) => {
                session.room_link = prepared.link;
                session.password_key = prepared.password_key;
                session.owner_signal_id = Some(prepared.owner_signal_id);
                session.signal = Some(prepared.signal);
                session.call = Some(prepared.call.clone());
                session.signaling_reconnecting = false;
                session.turn = Some(prepared.call.turn);
                session.store = Some(prepared.store);
                session.personal = session
                    .store
                    .as_ref()
                    .is_some_and(|store| store.data.personal);
                session.resumed = false;
                let (history_messages, history_attachments, history_deleted) = session
                    .store
                    .as_ref()
                    .map(|store| {
                        rebuild_messages_from_history(
                            &store.data,
                            &session.room_link.room_id,
                            &session.room_key,
                        )
                    })
                    .unwrap_or_default();
                session.deleted_ids = history_deleted;
                session.admins = session
                    .store
                    .as_ref()
                    .map(|store| store.data.admins.clone())
                    .unwrap_or_default();
                session.banned = session
                    .store
                    .as_ref()
                    .map(|store| store.data.banned.clone())
                    .unwrap_or_default();
                session.banned_keys = session
                    .store
                    .as_ref()
                    .map(|store| store.data.banned_keys.clone())
                    .unwrap_or_default();
                session.nickname_owners = session
                    .store
                    .as_ref()
                    .map(|store| store.data.nickname_owners.clone())
                    .unwrap_or_default();
                session.avatars = session
                    .store
                    .as_ref()
                    .map(|store| store.data.avatars.clone())
                    .unwrap_or_default();
                session.bios = session
                    .store
                    .as_ref()
                    .map(|store| store.data.bios.clone())
                    .unwrap_or_default();
                session.pinned_ids = session
                    .store
                    .as_ref()
                    .map(|store| store.data.pinned_ids.clone())
                    .unwrap_or_default();
                session.nickname_owners.insert(
                    session.nickname.trim().to_lowercase(),
                    session.member_id.clone(),
                );
                if let Some(store) = session.store.as_mut() {
                    store.data.nickname_owners = session.nickname_owners.clone();
                }
                session.known_names = session
                    .store
                    .as_ref()
                    .map(|store| store.data.known_names.clone())
                    .unwrap_or_default();
                session
                    .known_names
                    .insert(session.member_id.clone(), session.nickname.clone());
                if let Some(store) = session.store.as_mut() {
                    store.data.known_names = session.known_names.clone();
                    store.data.nickname = session.nickname.clone();
                }
                session.members = vec![RosterEntry {
                    id: session.member_id.clone(),
                    nickname: session.nickname.clone(),
                    is_owner: true,
                }];
                session.messages.clear();
                for message in history_messages {
                    session.push_message(message);
                }
                session.attachments = history_attachments;
                session.next_seq = 1;
                session.phase = Phase::Connected;
                session.error = None;
                session.claim_started_at_ms = unix_ms();
                if persist_session_store(session) {
                    session.status = None;
                } else {
                    session.status = Some(
                        "Не удалось сохранить локальную историю на диск: она будет доступна только до выхода из комнаты"
                            .to_owned(),
                    );
                }
                // Tell other owners possibly using the same VK call link that
                // this room is active (and announce our claim).
                send_owner_claim(session, true);
            }
            Err(reason) => {
                fail_session(session, format!("Не удалось создать комнату: {reason}"));
            }
        }
    }

    fn on_guest_prepared(&mut self, generation: u64, result: Result<GuestPrepared, String>) {
        let Some(session) = self.session.as_mut() else {
            return;
        };
        if session.generation != generation
            || session.role != Role::Guest
            || session.phase != Phase::Preparing
        {
            return;
        }
        match result {
            Ok(prepared) => {
                let resume = prepared.resume;
                session.room_link = prepared.link;
                session.password_key = prepared.password_key;
                session.signal = Some(prepared.signal);
                session.call = Some(prepared.call.clone());
                session.signaling_reconnecting = false;
                session.turn = Some(prepared.call.turn);
                session.store = Some(prepared.store);
                session.personal = prepared.personal
                    || session
                        .store
                        .as_ref()
                        .is_some_and(|store| store.data.personal);
                session.resumed = resume;
                if resume {
                    if let Err(reason) = Self::resume_personal_session(session) {
                        fail_session(session, reason);
                        return;
                    }
                    let tx = self.tx.clone();
                    ensure_mesh_links(session, &tx);
                    return;
                }
                session.guest_net = Some(GuestPendingNet {
                    allocation: prepared.allocation,
                    keys: prepared.keys,
                    request_blob: prepared.request_blob,
                    last_sent: Instant::now(),
                });
                session.phase = Phase::WaitingApproval;
                session.status = Some("Заявка отправлена. Ожидание подтверждения…".to_owned());
                session.error = None;
            }
            Err(reason) => {
                fail_session(session, format!("Не удалось подключиться к комнате: {reason}"));
            }
        }
    }

    /// Restore a returning personal-chat member straight into Connected using
    /// the locally stored room key and identity. No other participant needs to
    /// be online: mesh links are re-established through VK signaling as peers
    /// appear, and history is requested over the link once it is ready.
    fn resume_personal_session(session: &mut ActiveSession) -> Result<(), String> {
        if session.role != Role::Guest {
            return Err("Личный чат можно продолжить только как участник".to_owned());
        }
        let Some(store) = session.store.as_ref() else {
            return Err("Локальные данные комнаты недоступны".to_owned());
        };
        let data = store.data.clone();
        if !data.personal {
            return Err("Комната не помечена как личный чат".to_owned());
        }
        let room_key = data.room_key_bytes().map_err(err_text)?;
        let member_id = if !data.member_id.trim().is_empty() {
            data.member_id.trim().to_owned()
        } else {
            data.own_ids.last().cloned().unwrap_or_default()
        };
        if member_id.is_empty() {
            return Err("Не удалось восстановить профиль участника личного чата".to_owned());
        }
        session.room_key = room_key;
        session.member_id = member_id.clone();
        session.owner_id = data.owner_id.clone();
        session.owner_nickname = data
            .known_names
            .get(&data.owner_id)
            .cloned()
            .unwrap_or_default();
        session.approver_id = String::new();
        session.approver_connected = false;
        session.personal = true;
        session.resumed = true;
        session.known_names = data.known_names.clone();
        session
            .known_names
            .insert(member_id.clone(), session.nickname.clone());
        session.nickname_owners = data.nickname_owners.clone();
        let owner_key = if data.member_key.trim().is_empty() {
            member_id.clone()
        } else {
            data.member_key.trim().to_owned()
        };
        session
            .nickname_owners
            .entry(session.nickname.trim().to_lowercase())
            .or_insert(owner_key);
        session.avatars = data.avatars.clone();
        session.bios = data.bios.clone();
        session.admins = data.admins.clone();
        session.banned = data.banned.clone();
        session.banned_keys = data.banned_keys.clone();
        session.pinned_ids = data.pinned_ids.clone();
        let known_names = session.known_names.clone();
        session.members = known_names
            .iter()
            .map(|(id, nickname)| RosterEntry {
                id: id.clone(),
                nickname: nickname.clone(),
                is_owner: !session.owner_id.is_empty() && *id == session.owner_id,
            })
            .collect();
        if !session.members.iter().any(|entry| entry.id == member_id) {
            session.members.push(RosterEntry {
                id: member_id.clone(),
                nickname: session.nickname.clone(),
                is_owner: !session.owner_id.is_empty() && session.owner_id == member_id,
            });
        }
        let (messages, attachments, deleted) =
            rebuild_messages_from_history(&data, &data.room_id, &room_key);
        session.messages.clear();
        for message in messages {
            session.push_message(message);
        }
        session.attachments = attachments;
        session.deleted_ids = deleted;
        // Old own text messages use ids "member_id:sequence"; a resumed
        // session continues with a high sequence base so new messages never
        // collide with restored history.
        session.next_seq = unix_ms().saturating_mul(1000).max(1);
        session.phase = Phase::Connected;
        session.status = None;
        session.error = None;
        if let Some(store) = session.store.as_mut() {
            store.data.member_id = member_id.clone();
            store.data.room_key = hex::encode(room_key);
            store.data.personal = true;
            store.data.nickname = session.nickname.clone();
            store.data.known_names = session.known_names.clone();
            store.data.nickname_owners = session.nickname_owners.clone();
            store.data.avatars = session.avatars.clone();
            store.data.bios = session.bios.clone();
            store.data.pinned_ids = session.pinned_ids.clone();
            store.data.mark_own(&member_id);
        }
        persist_session_store(session);
        Ok(())
    }

    fn on_guest_link_ready(&mut self, generation: u64, result: Result<GuestConnected, String>) {
        let Some(session) = self.session.as_mut() else {
            return;
        };
        // `Welcome` may arrive over the freshly started link before this
        // event is processed (switching the phase to Connected), so accept
        // both phases and never drop the handle.
        if session.generation != generation
            || session.role != Role::Guest
            || !matches!(session.phase, Phase::Connecting | Phase::Connected)
        {
            return;
        }
        match result {
            Ok(connected) => {
                let was_connecting = session.phase == Phase::Connecting;
                let peer_id = connected.peer_id;
                let is_approver = peer_id == session.approver_id;
                if is_approver {
                    session.approver_connected = true;
                }
                let instance_id = if is_approver {
                    session.owner_instance_id.clone()
                } else {
                    String::new()
                };
                session.peer_links.insert(
                    peer_id,
                    PeerLinkState {
                        instance_id,
                        member_key: String::new(),
                        link: connected.link,
                        last_seq: 0,
                        approval_blob: String::new(),
                    },
                );
                if was_connecting {
                    session.status =
                        Some("Соединение установлено, вход в комнату…".to_owned());
                }
            }
            Err(reason) => {
                if session.phase == Phase::Connecting {
                    fail_session(session, format!("Не удалось подключиться к комнате: {reason}"));
                }
            }
        }
    }

    fn on_approve_ready(
        &mut self,
        generation: u64,
        _instance_id: String,
        ready: ApprovedReady,
    ) {
        let Some(session) = self.session.as_mut() else {
            return;
        };
        if session.generation != generation || session.phase != Phase::Connected {
            return;
        }
        let guest_id = ready.guest_id;
        if session.peer_links.contains_key(&guest_id) {
            return;
        }
        let nickname = ready.nickname;
        let owner_key = if ready.member_key.trim().is_empty() {
            guest_id.clone()
        } else {
            ready.member_key.trim().to_owned()
        };
        session
            .nickname_owners
            .insert(nickname.trim().to_lowercase(), owner_key);
        if let Some(store) = session.store.as_mut() {
            store.data.nickname_owners = session.nickname_owners.clone();
        }
        session.peer_links.insert(
            guest_id.clone(),
            PeerLinkState {
                instance_id: ready.instance_id,
                member_key: ready.member_key.trim().to_owned(),
                link: ready.link,
                last_seq: 0,
                approval_blob: ready.approval_blob,
            },
        );
        session.known_names.insert(guest_id.clone(), nickname.clone());
        if let Some(store) = session.store.as_mut() {
            store.data.known_names = session.known_names.clone();
        }
        session.members.retain(|entry| entry.id != guest_id);
        let is_owner_entry = session
            .has_owner()
            && session.owner_id == guest_id;
        session.members.push(RosterEntry {
            id: guest_id.clone(),
            nickname,
            is_owner: is_owner_entry,
        });
        // The Welcome carries the real owner of the room (empty when the room
        // is ownerless and this member was admitted by the elected host).
        let (owner_id, owner_nickname) = if session.role == Role::Owner {
            (session.member_id.clone(), session.nickname.clone())
        } else {
            (session.owner_id.clone(), session.owner_nickname.clone())
        };
        let welcome = LinkMessage::Welcome {
            v: PROTOCOL_VERSION,
            room_id: session.room_link.room_id.clone(),
            you_id: guest_id.clone(),
            owner_id,
            owner_nickname,
            roster: session.members.clone(),
            known_names: session.known_names.clone(),
            admins: session.admins.clone(),
            banned: session.banned.clone(),
            banned_keys: session.banned_keys.clone(),
            nickname_owners: session.nickname_owners.clone(),
            avatars: session.avatars.clone(),
            bios: session.bios.clone(),
            pinned_ids: session.pinned_ids.clone(),
        };
        let history = session
            .store
            .as_ref()
            .map(|store| store.data.history.clone())
            .unwrap_or_default();
        if let Some(state) = session.peer_links.get(&guest_id) {
            let _ = send_link_message(&state.link, &welcome);
            send_history(&state.link, history);
        }
        broadcast_room_state(session, Some(&guest_id));
        session.status = None;
        persist_session_store(session);
    }

    fn on_approve_failed(&mut self, generation: u64, _instance_id: String, reason: String) {
        let Some(session) = self.session.as_mut() else {
            return;
        };
        if session.generation != generation || session.phase != Phase::Connected {
            return;
        }
        session.status = Some(format!("Не удалось подключить участника: {reason}"));
    }

    fn on_signaling_custom_data(&mut self, generation: u64, blob: String) {
        // A room-owner claim is not password-sealed: it lets two owners on the
        // same VK call link detect each other even when their room passwords
        // differ, so a second room on the same link cannot stay active.
        if let Some(claim) = parse_owner_claim(&blob) {
            let mut conflict: Option<String> = None;
            if let Some(session) = self.session.as_mut() {
                if session.generation != generation
                    || session.role != Role::Owner
                    || session.phase != Phase::Connected
                {
                    return;
                }
                if claim.owner_id == session.owner_id {
                    return;
                }
                if claim.reply {
                    send_owner_claim(session, false);
                }
                let own = (
                    session.claim_started_at_ms,
                    session.owner_id.as_str(),
                    session.instance_id.as_str(),
                );
                let other = (
                    claim.started_at_ms,
                    claim.owner_id.as_str(),
                    claim.instance_id.as_str(),
                );
                // The earlier claim (tie-broken by random ids) keeps the link.
                if own > other {
                    conflict = Some(
                        "На этой ссылке уже есть другая комната. Создайте новую комнату без ссылки или укажите другую ссылку."
                            .to_owned(),
                    );
                }
            }
            if let Some(reason) = conflict {
                if let Some(session) = self.session.as_mut() {
                    if session.generation == generation {
                        fail_session(session, reason);
                    }
                }
            }
            return;
        }
        enum Parsed {
            None,
            Join(SignalPayload),
            Leave(String),
            PeerJoin(SignalPayload),
            PeerReady(SignalPayload),
            FastFrame(SignalPayload),
            CallSignal {
                from_id: String,
                to_id: String,
                data: String,
            },
            ChatDeleted { from_id: String, reason: String },
            GuestApproved(SignalPayload),
            GuestRejected { instance_id: String, reason: String },
        }

        let parsed = {
            let Some(session) = self.session.as_ref() else {
                return;
            };
            if session.generation != generation {
                return;
            }
            let usable = match (session.role, session.phase) {
                (Role::Owner, Phase::Connected) => true,
                (Role::Guest, Phase::WaitingApproval) => true,
                (Role::Guest, Phase::Connecting) | (Role::Guest, Phase::Connected) => true,
                _ => false,
            };
            if !usable {
                return;
            }
            let approver = session.is_approver();
            let payload = open_signal(&session.password_key, &session.room_link.room_id, &blob)
                .ok()
                .and_then(|plain| serde_json::from_slice::<SignalPayload>(&plain).ok());
            match (session.role, session.phase, payload) {
                (_, _, Some(payload @ SignalPayload::JoinRequest { .. })) if approver => {
                    Parsed::Join(payload)
                }
                (_, Phase::Connected, Some(SignalPayload::Leave { instance_id, .. })) => {
                    Parsed::Leave(instance_id)
                }
                (_, Phase::Connected, Some(payload @ SignalPayload::PeerJoin { .. })) => {
                    Parsed::PeerJoin(payload)
                }
                (_, Phase::Connected, Some(payload @ SignalPayload::PeerReady { .. })) => {
                    Parsed::PeerReady(payload)
                }
                (_, Phase::Connected, Some(payload @ SignalPayload::FastFrame { .. })) => {
                    Parsed::FastFrame(payload)
                }
                (
                    _,
                    Phase::Connected,
                    Some(SignalPayload::CallSignal {
                        from_id,
                        to_id,
                        data,
                        ..
                    }),
                ) => Parsed::CallSignal {
                    from_id,
                    to_id,
                    data,
                },
                (
                    _,
                    Phase::Connected,
                    Some(SignalPayload::ChatDeleted {
                        from_id, reason, ..
                    }),
                ) => Parsed::ChatDeleted { from_id, reason },
                (Role::Guest, Phase::WaitingApproval, Some(payload @ SignalPayload::JoinApproved { .. })) => {
                    Parsed::GuestApproved(payload)
                }
                (
                    Role::Guest,
                    Phase::WaitingApproval,
                    Some(SignalPayload::JoinRejected {
                        instance_id,
                        reason,
                        ..
                    }),
                ) => Parsed::GuestRejected {
                    instance_id,
                    reason,
                },
                _ => Parsed::None,
            }
        };

        match parsed {
            Parsed::None => {}
            Parsed::Join(payload) => {
                if let SignalPayload::JoinRequest {
                    v,
                    instance_id,
                    nickname,
                    pubkey,
                    relay_addr,
                    sent_at_ms,
                    member_key,
                } = payload
                {
                    self.member_join_request(
                        v,
                        instance_id,
                        nickname,
                        pubkey,
                        relay_addr,
                        sent_at_ms,
                        member_key,
                    );
                }
            }
            Parsed::Leave(instance_id) => self.member_leave(&instance_id),
            Parsed::PeerJoin(payload) => {
                if let SignalPayload::PeerJoin {
                    v,
                    from_id,
                    from_instance_id,
                    nickname,
                    to_id,
                    relay_addr,
                } = payload
                {
                    self.on_peer_join(
                        v,
                        from_id,
                        from_instance_id,
                        nickname,
                        to_id,
                        relay_addr,
                    );
                }
            }
            Parsed::PeerReady(payload) => {
                if let SignalPayload::PeerReady {
                    v,
                    from_id,
                    from_instance_id,
                    nickname,
                    to_id,
                    relay_addr,
                } = payload
                {
                    self.on_peer_ready(
                        v,
                        from_id,
                        from_instance_id,
                        nickname,
                        to_id,
                        relay_addr,
                    );
                }
            }
            Parsed::FastFrame(payload) => {
                if let SignalPayload::FastFrame {
                    v,
                    from_id,
                    frame,
                } = payload
                {
                    self.on_fast_frame(v, from_id, frame);
                }
            }
            Parsed::CallSignal {
                from_id,
                to_id,
                data,
            } => self.on_call_signal(from_id, to_id, data),
            Parsed::ChatDeleted { from_id, reason } => {
                self.on_remote_chat_deleted(&from_id, &reason);
            }
            Parsed::GuestApproved(payload) => {
                if let SignalPayload::JoinApproved {
                    v,
                    instance_id,
                    guest_id,
                    owner_id,
                    owner_instance_id,
                    owner_nickname,
                    owner_relay_addr,
                    eph_pub,
                    room_key_wrapped,
                    ..
                } = payload
                {
                    self.guest_join_approved(
                        v,
                        instance_id,
                        guest_id,
                        owner_id,
                        owner_instance_id,
                        owner_nickname,
                        owner_relay_addr,
                        eph_pub,
                        room_key_wrapped,
                    );
                }
            }
            Parsed::GuestRejected {
                instance_id,
                reason,
            } => self.guest_join_rejected(&instance_id, &reason),
        }
    }

    fn on_call_signal(&mut self, from_id: String, to_id: String, data: String) {
        let Some(session) = self.session.as_mut() else {
            return;
        };
        if session.phase != Phase::Connected
            || data.is_empty()
            || data.len() > 64 * 1024
            || from_id == session.member_id
            || !session.members.iter().any(|entry| entry.id == from_id)
        {
            return;
        }
        if !to_id.is_empty() && to_id != session.member_id {
            return;
        }
        let id = session.next_call_signal_id;
        session.next_call_signal_id = session.next_call_signal_id.wrapping_add(1);
        session.call_signals.push(UiCallSignal { id, from_id, data });
        if session.call_signals.len() > 200 {
            let excess = session.call_signals.len() - 200;
            session.call_signals.drain(..excess);
        }
    }

    fn on_fast_frame(&mut self, v: u8, from_id: String, frame: String) {
        if v != PROTOCOL_VERSION || from_id.is_empty() {
            return;
        }
        let Some(session) = self.session.as_mut() else {
            return;
        };
        if session.phase != Phase::Connected || from_id == session.member_id {
            return;
        }
        if !session.members.iter().any(|entry| entry.id == from_id) {
            return;
        }
        let Ok(decoded) =
            decode_chat_frame(&session.room_link.room_id, &session.room_key, &frame)
        else {
            return;
        };
        if decoded.sender_id != from_id {
            return;
        }
        if frame_already_applied(session, &decoded, &frame) {
            return;
        }
        if !decoded.deleted_ids.is_empty() {
            let sender = decoded.sender_id.as_str();
            let privileged = sender == session.owner_id
                || session.admins.iter().any(|id| id == sender);
            let own_only = decoded
                .deleted_ids
                .iter()
                .all(|id| message_sender(session, id).as_deref() == Some(sender));
            if !privileged && !own_only {
                return;
            }
        }
        let receipt_id = if let Some(chunk) = decoded.attachment.as_ref() {
            chunk.id.clone()
        } else {
            format!("{}:{}", decoded.sender_id, decoded.sequence)
        };
        let outcome = ingest_decoded_frame(session, &frame, decoded, false);
        if outcome.accepted() {
            if matches!(
                outcome,
                IngestOutcome::Text | IngestOutcome::AttachmentCompleted
            ) && let Some(state) = session.peer_links.get(&from_id)
            {
                let _ = send_link_message(
                    &state.link,
                    &LinkMessage::Receipt {
                        v: PROTOCOL_VERSION,
                        ids: vec![receipt_id],
                        read: false,
                    },
                );
            }
            if outcome.should_persist() {
                persist_session_store(session);
            }
        }
    }

    fn on_signaling_closed(&mut self, generation: u64, reason: String) {
        let mut reconnect: Option<(CallJoin, u64)> = None;
        {
            let Some(session) = self.session.as_mut() else {
                return;
            };
            if session.generation != generation {
                return;
            }
            if matches!(session.phase, Phase::Connected | Phase::WaitingApproval) {
                session.signal = None;
                session.pending.clear();
                if !session.signaling_reconnecting
                    && let Some(call) = session.call.clone()
                {
                    session.signaling_reconnecting = true;
                    session.status = Some("Переподключение к VK-сигналингу…".to_owned());
                    reconnect = Some((call, generation));
                } else if !session.signaling_reconnecting {
                    session.status = Some(format!("VK-сигналинг закрыт: {reason}"));
                }
            } else if matches!(
                (session.role, session.phase),
                (Role::Guest, Phase::Preparing) | (Role::Owner, Phase::Preparing)
            ) {
                fail_session(session, format!("VK-сигналинг закрыт: {reason}"));
            }
        }
        if let Some((call, generation)) = reconnect {
            crate::log_error!(
                "[chat] VK-сигналинг закрыт ({reason}) — переподключаемся в фоне"
            );
            tokio::spawn(reconnect_signaling_job(generation, call, self.tx.clone()));
        }
    }

    fn on_signaling_reconnected(
        &mut self,
        generation: u64,
        result: Result<SignalHandle, String>,
    ) {
        let Some(session) = self.session.as_mut() else {
            return;
        };
        if session.generation != generation {
            return;
        }
        session.signaling_reconnecting = false;
        match result {
            Ok(signal) => {
                session.signal = Some(signal);
                match session.phase {
                    Phase::Connected => {
                        if session.status.as_deref() == Some("Переподключение к VK-сигналингу…") {
                            session.status = None;
                        }
                        if session.role == Role::Owner && session.has_owner() {
                            if session.claim_started_at_ms == 0 {
                                session.claim_started_at_ms = unix_ms();
                            }
                            send_owner_claim(session, true);
                        }
                        resend_peer_offers(session);
                    }
                    Phase::WaitingApproval => {
                        if let (Some(signal), Some(net)) =
                            (session.signal.as_ref(), session.guest_net.as_ref())
                        {
                            let _ = signal.send_custom_data(net.request_blob.clone());
                        }
                    }
                    _ => {}
                }
            }
            Err(reason) => {
                if matches!(session.phase, Phase::Connected | Phase::WaitingApproval) {
                    session.status = Some(format!("VK-сигналинг недоступен: {reason}"));
                } else {
                    fail_session(session, format!("VK-сигналинг закрыт: {reason}"));
                }
            }
        }
    }

    // -----------------------------------------------------------------------
    // Mesh link setup handlers
    // -----------------------------------------------------------------------

    fn on_peer_ready(
        &mut self,
        v: u8,
        from_id: String,
        from_instance_id: String,
        nickname: String,
        to_id: String,
        relay_addr: String,
    ) {
        if v != PROTOCOL_VERSION || from_id.is_empty() || to_id != self.session_member_id() {
            return;
        }
        let Ok(peer_relay) = relay_addr.parse::<SocketAddr>() else {
            return;
        };
        if peer_relay.port() == 0 || peer_relay.ip().is_unspecified() {
            return;
        }
        let tx = self.tx.clone();
        let Some(session) = self.session.as_mut() else {
            return;
        };
        if session.phase != Phase::Connected {
            return;
        }
        if session.peer_links.contains_key(&from_id) {
            return;
        }
        let Some(offer) = session.peer_offers.remove(&from_id) else {
            return;
        };
        let Some(allocation) = offer.allocation else {
            return;
        };
        session.peer_connecting.insert(from_id.clone());
        if !session.members.iter().any(|entry| entry.id == from_id) {
            session.members.push(RosterEntry {
                id: from_id.clone(),
                nickname: nickname.clone(),
                is_owner: false,
            });
        }
        session.known_names.insert(from_id.clone(), nickname.clone());
        let keys = link_keys_for_guest(&session.room_key, &session.member_id, &from_id);
        tokio::spawn(run_peer_connect(
            session.generation,
            from_id,
            from_instance_id,
            nickname,
            allocation,
            peer_relay,
            keys,
            tx,
        ));
    }

    fn on_peer_allocated(
        &mut self,
        generation: u64,
        target_id: String,
        result: Result<(Arc<TurnAllocation>, SocketAddr), String>,
    ) {
        let Some(session) = self.session.as_mut() else {
            return;
        };
        if session.generation != generation || session.phase != Phase::Connected {
            return;
        }
        match result {
            Ok((allocation, relay_addr)) => {
                let Some(offer) = session.peer_offers.get_mut(&target_id) else {
                    return;
                };
                offer.allocation = Some(allocation);
                offer.relay_addr = Some(relay_addr);
                send_peer_join(session, &target_id);
            }
            Err(reason) => {
                crate::log_error!(
                    "[chat] не удалось выделить релей для связи с {target_id}: {reason}"
                );
                session.peer_offers.remove(&target_id);
            }
        }
    }

    fn on_peer_link_ready(
        &mut self,
        generation: u64,
        peer_id: String,
        instance_id: String,
        nickname: String,
        result: Result<GuestConnected, String>,
    ) {
        let Some(session) = self.session.as_mut() else {
            return;
        };
        if session.generation != generation || session.phase != Phase::Connected {
            if let Ok(connected) = result {
                connected.link.shutdown();
            }
            return;
        }
        match result {
            Ok(connected) => {
                session.peer_connecting.remove(&peer_id);
                session.peer_retry.remove(&peer_id);
                if let Some(old) = session.peer_links.remove(&peer_id) {
                    old.link.shutdown();
                }
                let member_key = session
                    .nickname_owners
                    .get(&nickname.trim().to_lowercase())
                    .cloned()
                    .unwrap_or_default();
                session
                    .known_names
                    .insert(peer_id.clone(), nickname.clone());
                if !session.members.iter().any(|entry| entry.id == peer_id) {
                    session.members.push(RosterEntry {
                        id: peer_id.clone(),
                        nickname,
                        is_owner: false,
                    });
                }
                session.peer_links.insert(
                    peer_id.clone(),
                    PeerLinkState {
                        instance_id,
                        member_key,
                        link: connected.link,
                        last_seq: 0,
                        approval_blob: String::new(),
                    },
                );
                session.refresh_peer_keys();
                request_history_from_peer(session, &peer_id);
                broadcast_room_state(session, None);
                persist_session_store(session);
            }
            Err(reason) => {
                session.peer_connecting.remove(&peer_id);
                crate::log_error!("[chat] не удалось установить связь с {peer_id}: {reason}");
                session.status =
                    Some("Не удалось установить прямую связь с участником".to_owned());
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn on_peer_join(
        &mut self,
        v: u8,
        from_id: String,
        from_instance_id: String,
        nickname: String,
        to_id: String,
        relay_addr: String,
    ) {
        if v != PROTOCOL_VERSION
            || from_id.is_empty()
            || from_id.len() > 128
            || from_instance_id.is_empty()
            || from_instance_id.len() > MAX_INSTANCE_ID_LEN
        {
            return;
        }
        let Some(session) = self.session.as_ref() else {
            return;
        };
        if session.phase != Phase::Connected
            || to_id != session.member_id
            || from_id == session.member_id
        {
            return;
        }
        let Ok(joiner_relay) = relay_addr.parse::<SocketAddr>() else {
            return;
        };
        if joiner_relay.port() == 0 || joiner_relay.ip().is_unspecified() {
            return;
        }
        let Ok(nickname) = normalize_nickname(&nickname) else {
            return;
        };
        let wanted = normalized_nickname(&nickname);
        if session.banned.iter().any(|item| item == &wanted) {
            return;
        }
        let tx = self.tx.clone();
        let Some(session) = self.session.as_mut() else {
            return;
        };
        if session.peer_accepting.contains_key(&from_id)
            || session.peer_connecting.contains(&from_id)
        {
            return;
        }
        // Both sides may notice a missing link at the same time. The smaller
        // member id keeps its outgoing offer as initiator; the larger side
        // drops its own offer and accepts the incoming PeerJoin. An existing
        // (possibly half-dead) link is replaced once the new one is ready.
        if session.peer_offers.contains_key(&from_id) {
            if session.member_id.as_str() < from_id.as_str() {
                return;
            }
            session.peer_offers.remove(&from_id);
        }
        session.peer_retry.remove(&from_id);
        let is_new_member = !session.members.iter().any(|entry| entry.id == from_id);
        if is_new_member {
            if session.members.len() >= MAX_MEMBERS {
                return;
            }
            session.members.push(RosterEntry {
                id: from_id.clone(),
                nickname: nickname.clone(),
                is_owner: false,
            });
        }
        session
            .known_names
            .insert(from_id.clone(), nickname.clone());
        let Some(turn) = session.turn.clone() else {
            return;
        };
        let Some(signal) = session.signal.clone() else {
            return;
        };
        session.peer_accepting.insert(
            from_id.clone(),
            PeerAccepting {
                instance_id: from_instance_id.clone(),
            },
        );
        let job = PeerAcceptJob {
            generation: session.generation,
            joiner_id: from_id,
            joiner_instance_id: from_instance_id,
            joiner_nickname: nickname,
            joiner_relay_addr: joiner_relay,
            self_id: session.member_id.clone(),
            self_instance_id: session.instance_id.clone(),
            self_nickname: session.nickname.clone(),
            room_id: session.room_link.room_id.clone(),
            room_key: session.room_key,
            password_key: session.password_key,
            turn,
            signal,
        };
        tokio::spawn(run_peer_accept(job, tx));
    }

    #[allow(clippy::too_many_arguments)]
    fn on_peer_accept_ready(
        &mut self,
        generation: u64,
        peer_id: String,
        instance_id: String,
        nickname: String,
        link: LinkHandle,
        _relay_addr: SocketAddr,
    ) {
        let Some(session) = self.session.as_mut() else {
            link.shutdown();
            return;
        };
        if session.generation != generation || session.phase != Phase::Connected {
            link.shutdown();
            return;
        }
        session.peer_accepting.remove(&peer_id);
        session.peer_connecting.remove(&peer_id);
        session.peer_retry.remove(&peer_id);
        if let Some(old) = session.peer_links.remove(&peer_id) {
            old.link.shutdown();
        }
        let member_key = session
            .nickname_owners
            .get(&nickname.trim().to_lowercase())
            .cloned()
            .unwrap_or_default();
        session
            .known_names
            .insert(peer_id.clone(), nickname.clone());
        if !session.members.iter().any(|entry| entry.id == peer_id) {
            session.members.push(RosterEntry {
                id: peer_id.clone(),
                nickname,
                is_owner: false,
            });
        }
        session.peer_links.insert(
            peer_id.clone(),
            PeerLinkState {
                instance_id,
                member_key,
                link,
                last_seq: 0,
                approval_blob: String::new(),
            },
        );
        session.refresh_peer_keys();
        request_history_from_peer(session, &peer_id);
        broadcast_room_state(session, None);
        persist_session_store(session);
    }

    fn on_peer_accept_failed(&mut self, generation: u64, peer_id: String, _reason: String) {
        let Some(session) = self.session.as_mut() else {
            return;
        };
        if session.generation != generation {
            return;
        }
        session.peer_accepting.remove(&peer_id);
    }

    fn on_link_message(&mut self, generation: u64, link_id: String, bytes: Vec<u8>) {
        let tx = self.tx.clone();
        let outcome = {
            let Some(session) = self.session.as_mut() else {
                return;
            };
            if session.generation != generation {
                return;
            }
            session_on_link_message(session, &link_id, &bytes)
        };
        match outcome {
            LinkOutcome::Continue | LinkOutcome::Joined => {
                if let Some(session) = self.session.as_mut() {
                    ensure_mesh_links(session, &tx);
                }
            }
            LinkOutcome::End(reason) => {
                let reason = if reason.trim().is_empty() {
                    "Комната закрыта".to_owned()
                } else {
                    reason
                };
                if let Some(session) = self.session.as_mut() {
                    fail_session(session, reason);
                }
            }
            LinkOutcome::Deleted(_) => self.delete_session_local(),
        }
    }

    /// Remove the current session and its saved room after a remote deletion.
    fn delete_session_local(&mut self) {
        for (_, handle) in self.uploads.drain() {
            handle.abort();
        }
        let Some(session) = self.session.take() else {
            return;
        };
        let room_id = session.room_link.room_id.clone();
        drop(session);
        if !room_id.is_empty() {
            let _ = delete_room_dir(&room_id);
        }
    }

    /// Broadcaster for "chat deleted": remove every saved copy and leave.
    fn broadcast_chat_deleted(session: &ActiveSession, reason: &str) {
        let link_message = serde_json::to_vec(&LinkMessage::ChatDeleted {
            v: PROTOCOL_VERSION,
            reason: reason.to_owned(),
        })
        .unwrap_or_default();
        for state in session.peer_links.values() {
            state.link.send_then_close(link_message.clone());
        }
        if let Some(signal) = session.signal.as_ref() {
            let payload = SignalPayload::ChatDeleted {
                v: PROTOCOL_VERSION,
                from_id: session.member_id.clone(),
                reason: reason.to_owned(),
            };
            let _ = send_signal_payload(
                signal,
                &session.password_key,
                &session.room_link.room_id,
                &payload,
            );
        }
    }

    fn delete_session_and_saved(&mut self, reason: &str) -> Result<(), String> {
        for (_, handle) in self.uploads.drain() {
            handle.abort();
        }
        let Some(session) = self.session.take() else {
            return Ok(());
        };
        if session.phase == Phase::Connected {
            Self::broadcast_chat_deleted(&session, reason);
        }
        let room_id = session.room_link.room_id.clone();
        drop(session);
        if !room_id.is_empty() {
            delete_room_dir(&room_id).map_err(err_text)?;
        }
        Ok(())
    }

    fn on_remote_chat_deleted(&mut self, from_id: &str, _reason: &str) {
        let valid = self.session.as_ref().is_some_and(|session| {
            session.generation != 0
                && session.phase == Phase::Connected
                && from_id != session.member_id
                && session.members.iter().any(|entry| entry.id == from_id)
        });
        if !valid {
            return;
        }
        self.delete_session_local();
    }

    fn on_link_closed(&mut self, generation: u64, link_id: String, reason: String) {
        let tx = self.tx.clone();
        let Some(session) = self.session.as_mut() else {
            return;
        };
        if session.generation != generation {
            return;
        }
        if session.phase == Phase::Connecting
            && session.role == Role::Guest
            && link_id == session.approver_id
        {
            fail_session(session, format!("Не удалось подключиться к комнате: {reason}"));
            return;
        }
        if session.phase == Phase::Connected && session.peer_links.contains_key(&link_id) {
            // A broken direct link is not proof that the participant left the
            // room: drop only our link, keep the roster unchanged and start a
            // fresh PeerJoin/PeerReady reconnect handshake in the background.
            crate::log_error!("[chat] связь с участником {link_id} потеряна: {reason}");
            if let Some(state) = session.peer_links.remove(&link_id) {
                state.link.shutdown();
            }
            session.peer_offers.remove(&link_id);
            session.peer_accepting.remove(&link_id);
            session.peer_connecting.remove(&link_id);
            session.typing.remove(&link_id);
            ensure_mesh_links(session, &tx);
        }
    }

    // -----------------------------------------------------------------------
    // Mesh signaling handlers
    // -----------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    fn member_join_request(
        &mut self,
        v: u8,
        instance_id: String,
        nickname: String,
        pubkey: String,
        relay_addr: String,
        sent_at_ms: u64,
        member_key: String,
    ) {
        if v != PROTOCOL_VERSION
            || instance_id.is_empty()
            || instance_id.len() > MAX_INSTANCE_ID_LEN
        {
            return;
        }
        let Ok(nickname) = normalize_nickname(&nickname) else {
            return;
        };
        let Ok(pubkey) = decode_hex_32(&pubkey) else {
            return;
        };
        let Ok(relay_addr) = relay_addr.parse::<SocketAddr>() else {
            return;
        };
        if relay_addr.port() == 0 || relay_addr.ip().is_unspecified() {
            return;
        }
        let Some(session) = self.session.as_mut() else {
            return;
        };
        if !session.is_approver() {
            return;
        }
        let wanted_nick = normalized_nickname(&nickname);
        let banned_key = !member_key.trim().is_empty()
            && session.banned_keys.iter().any(|key| key == member_key.trim());
        if banned_key || session.banned.iter().any(|item| item == &wanted_nick) {
            if let Some(signal) = &session.signal {
                let payload = SignalPayload::JoinRejected {
                    v: PROTOCOL_VERSION,
                    instance_id,
                    reason: "Вы забанены в этой комнате.".to_owned(),
                };
                let _ = send_signal_payload(
                    signal,
                    &session.password_key,
                    &session.room_link.room_id,
                    &payload,
                );
            }
            return;
        }
        // The joiner repeats its request until it receives JoinApproved. If it
        // is already an approved member, the approval was probably lost in VK
        // signaling: send it again.
        if let Some(existing) = session
            .peer_links
            .values()
            .find(|state| state.instance_id == instance_id && !state.approval_blob.is_empty())
        {
            if let Some(signal) = &session.signal {
                let _ = signal.send_custom_data(existing.approval_blob.clone());
            }
            return;
        }
        let now = unix_ms();
        if let Some(existing) = session
            .pending
            .iter_mut()
            .find(|request| request.instance_id == instance_id)
        {
            existing.last_seen_ms = now;
            return;
        }
        // Nicknames identify participants in the UI, so two active (or
        // pending) members must not share the same nickname (case-insensitive).
        let wanted = nickname.trim().to_lowercase();
        let taken = session
            .members
            .iter()
            .any(|entry| entry.nickname.trim().to_lowercase() == wanted)
            || session
                .pending
                .iter()
                .any(|request| request.nickname.trim().to_lowercase() == wanted)
            || session.nickname.trim().to_lowercase() == wanted
            || session.owner_nickname.trim().to_lowercase() == wanted;
        if taken {
            if let Some(signal) = &session.signal {
                let payload = SignalPayload::JoinRejected {
                    v: PROTOCOL_VERSION,
                    instance_id,
                    reason: format!(
                        "Ник «{nickname}» уже занят в комнате. Выберите другой ник."
                    ),
                };
                let _ = send_signal_payload(
                    signal,
                    &session.password_key,
                    &session.room_link.room_id,
                    &payload,
                );
            }
            return;
        }
        // A nickname once used in the room belongs to the same device
        // (member_key). Another device cannot impersonate a participant who
        // has left by asking for the same nickname.
        if let Some(owner_key) = session.nickname_owners.get(&wanted)
            && (member_key.trim().is_empty() || owner_key != member_key.trim())
        {
            if let Some(signal) = &session.signal {
                let payload = SignalPayload::JoinRejected {
                    v: PROTOCOL_VERSION,
                    instance_id,
                    reason: format!(
                        "Ник «{nickname}» уже использовался в комнате. Выберите другой ник."
                    ),
                };
                let _ = send_signal_payload(
                    signal,
                    &session.password_key,
                    &session.room_link.room_id,
                    &payload,
                );
            }
            return;
        }
        if session.members.len() + session.pending.len() >= MAX_MEMBERS {
            if let Some(signal) = &session.signal {
                let payload = SignalPayload::JoinRejected {
                    v: PROTOCOL_VERSION,
                    instance_id,
                    reason: "Комната заполнена: максимум 20 участников".to_owned(),
                };
                let _ = send_signal_payload(
                    signal,
                    &session.password_key,
                    &session.room_link.room_id,
                    &payload,
                );
            }
            return;
        }
        session.pending.push(PendingRequest {
            instance_id,
            nickname,
            member_key,
            pubkey,
            relay_addr,
            requested_at_ms: if sent_at_ms > 0 { sent_at_ms } else { now },
            last_seen_ms: now,
        });
    }

    fn member_leave(&mut self, instance_id: &str) {
        let Some(session) = self.session.as_mut() else {
            return;
        };
        if session.phase != Phase::Connected {
            return;
        }
        session
            .pending
            .retain(|request| request.instance_id != instance_id);
        let peer_id = session
            .peer_links
            .iter()
            .find(|(_, state)| state.instance_id == instance_id)
            .map(|(peer_id, _)| peer_id.clone());
        if let Some(peer_id) = peer_id {
            remove_peer(session, &peer_id, true);
            return;
        }
        let accepting = session
            .peer_accepting
            .iter()
            .find(|(_, state)| state.instance_id == instance_id)
            .map(|(peer_id, _)| peer_id.clone());
        if let Some(peer_id) = accepting {
            session.peer_accepting.remove(&peer_id);
            if !session.peer_links.contains_key(&peer_id)
                && session.members.iter().any(|entry| entry.id == peer_id)
            {
                session.members.retain(|entry| entry.id != peer_id);
                broadcast_room_state(session, None);
                persist_session_store(session);
            }
        }
    }

    fn session_member_id(&self) -> String {
        self.session
            .as_ref()
            .map(|session| session.member_id.clone())
            .unwrap_or_default()
    }

    // -----------------------------------------------------------------------
    // Guest-side approval/link handlers
    // -----------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    fn guest_join_approved(
        &mut self,
        v: u8,
        instance_id: String,
        guest_id: String,
        owner_id: String,
        owner_instance_id: String,
        owner_nickname: String,
        owner_relay_addr: String,
        eph_pub: String,
        room_key_wrapped: String,
    ) {
        if v != PROTOCOL_VERSION || guest_id.is_empty() || owner_id.is_empty() {
            return;
        }
        let Ok(owner_relay) = owner_relay_addr.parse::<SocketAddr>() else {
            return;
        };
        if owner_relay.port() == 0 || owner_relay.ip().is_unspecified() {
            return;
        }
        let Ok(ephemeral) = decode_hex_32(&eph_pub) else {
            return;
        };
        let Ok(wrapped) = decode_b64(&room_key_wrapped) else {
            return;
        };
        let Some(session) = self.session.as_mut() else {
            return;
        };
        if session.role != Role::Guest
            || session.phase != Phase::WaitingApproval
            || session.instance_id != instance_id
        {
            return;
        }
        let Some(net) = session.guest_net.take() else {
            return;
        };
        let aad = approval_aad(&session.room_link.room_id, &session.instance_id, &guest_id);
        let Ok(plain) = net.keys.unwrap_from(&ephemeral, aad.as_bytes(), &wrapped) else {
            // Not a valid approval for this instance (e.g. forged or for
            // another guest): keep waiting for the genuine one.
            session.guest_net = Some(net);
            return;
        };
        let Ok(room_key) = <[u8; 32]>::try_from(plain.as_slice()) else {
            session.guest_net = Some(net);
            return;
        };

        session.member_id = guest_id.clone();
        session.approver_id = owner_id.clone();
        session.approver_connected = false;
        session.owner_id = owner_id.clone();
        session.owner_nickname = owner_nickname;
        session.owner_instance_id = owner_instance_id;
        session.room_key = room_key;
        session.owner_relay = Some(owner_relay);
        session.phase = Phase::Connecting;
        session.status = Some("Подтверждение получено, подключение к комнате…".to_owned());
        session.error = None;

        let keys = link_keys_for_guest(&room_key, &guest_id, &owner_id);
        let job = GuestConnectJob {
            generation: session.generation,
            link_id: owner_id.clone(),
            allocation: net.allocation.clone(),
            owner_relay_addr: owner_relay,
            keys,
        };
        tokio::spawn(run_connect_guest(job, self.tx.clone()));
    }

    fn guest_join_rejected(&mut self, instance_id: &str, reason: &str) {
        let Some(session) = self.session.as_mut() else {
            return;
        };
        if session.role != Role::Guest
            || session.phase != Phase::WaitingApproval
            || session.instance_id != instance_id
        {
            return;
        }
        let reason = if reason.trim().is_empty() {
            "Заявка отклонена".to_owned()
        } else {
            reason.to_owned()
        };
        fail_session(session, reason);
    }

}

// ---------------------------------------------------------------------------
// Mesh link message handling
// ---------------------------------------------------------------------------

fn session_on_link_message(session: &mut ActiveSession, link_id: &str, bytes: &[u8]) -> LinkOutcome {
    if bytes.first() == Some(&LINK_BINARY_CHAT_TAG) && bytes.len() > 1 {
        if session.phase == Phase::Connected {
            let frame_b64 = encode_b64(&bytes[1..]);
            peer_on_chat(session, link_id, frame_b64);
        }
        return LinkOutcome::Continue;
    }
    let Ok(message) = serde_json::from_slice::<LinkMessage>(bytes) else {
        return LinkOutcome::Continue;
    };
    match message {
        LinkMessage::Welcome {
            v,
            room_id,
            you_id,
            owner_id,
            owner_nickname,
            roster,
            known_names,
            admins,
            banned,
            banned_keys,
            nickname_owners,
            avatars,
            bios,
            pinned_ids,
        } => {
            if v != PROTOCOL_VERSION
                || session.role != Role::Guest
                || link_id != session.approver_id
            {
                return LinkOutcome::Continue;
            }
            if guest_on_welcome(
                session,
                v,
                room_id,
                you_id,
                owner_id,
                owner_nickname,
                roster,
                known_names,
                admins,
                banned,
                banned_keys,
                nickname_owners,
                avatars,
                bios,
                pinned_ids,
            ) {
                LinkOutcome::Joined
            } else {
                LinkOutcome::Continue
            }
        }
        LinkMessage::History { v, frames, done } => {
            let accept = session.phase == Phase::Connected
                && session.role == Role::Guest
                && (link_id == session.approver_id || session.peer_links.contains_key(link_id));
            if accept {
                guest_on_history(session, v, frames, done);
            }
            LinkOutcome::Continue
        }
        LinkMessage::HistoryRequest { v } => {
            if v == PROTOCOL_VERSION
                && session.phase == Phase::Connected
                && (session.peer_links.contains_key(link_id)
                    || (session.role == Role::Guest && link_id == session.approver_id))
                && let Some(state) = session.peer_links.get(link_id)
            {
                let history = session
                    .store
                    .as_ref()
                    .map(|store| store.data.history.clone())
                    .unwrap_or_default();
                if !history.is_empty() {
                    send_history(&state.link, history);
                }
            }
            LinkOutcome::Continue
        }
        LinkMessage::Roster {
            v,
            roster,
            admins,
            owner_id,
            banned,
            banned_keys,
            nickname_owners,
            avatars,
            bios,
            pinned_ids,
        } => {
            if v == PROTOCOL_VERSION && session.phase == Phase::Connected {
                apply_room_state(
                    session,
                    roster,
                    admins,
                    owner_id,
                    banned,
                    banned_keys,
                    nickname_owners,
                    avatars,
                    bios,
                    pinned_ids,
                );
            }
            LinkOutcome::Continue
        }
        LinkMessage::Chat { v, frame } => {
            if v == PROTOCOL_VERSION && session.phase == Phase::Connected {
                peer_on_chat(session, link_id, frame);
            }
            LinkOutcome::Continue
        }
        LinkMessage::AdminAction { v, action } => {
            if v != PROTOCOL_VERSION || session.phase != Phase::Connected {
                return LinkOutcome::Continue;
            }
            handle_incoming_admin_action(session, link_id, action)
        }
        LinkMessage::OwnerChanged {
            v,
            owner_id,
            owner_nickname,
        } => {
            if v == PROTOCOL_VERSION && session.phase == Phase::Connected {
                apply_owner_changed(session, link_id, owner_id, owner_nickname);
            }
            LinkOutcome::Continue
        }
        LinkMessage::Typing { v, typing } => {
            if v == PROTOCOL_VERSION
                && session.phase == Phase::Connected
                && session.peer_links.contains_key(link_id)
            {
                if typing {
                    session.typing.insert(
                        link_id.to_owned(),
                        Instant::now() + Duration::from_secs(4),
                    );
                } else {
                    session.typing.remove(link_id);
                }
            }
            LinkOutcome::Continue
        }
        LinkMessage::Receipt { v, ids, read } => {
            if v == PROTOCOL_VERSION && session.phase == Phase::Connected {
                apply_receipt(session, &ids, read);
            }
            LinkOutcome::Continue
        }
        LinkMessage::Removed { v, reason } => {
            if v != PROTOCOL_VERSION {
                return LinkOutcome::Continue;
            }
            LinkOutcome::End(if reason.trim().is_empty() {
                "Вас удалили из комнаты".to_owned()
            } else {
                reason
            })
        }
        LinkMessage::ChatDeleted { v, reason } => {
            if v != PROTOCOL_VERSION {
                return LinkOutcome::Continue;
            }
            LinkOutcome::Deleted(if reason.trim().is_empty() {
                "Чат удалён".to_owned()
            } else {
                reason
            })
        }
        LinkMessage::AttachmentRequest { v, id, chunks } => {
            if v == PROTOCOL_VERSION && session.phase == Phase::Connected {
                serve_attachment_request(session, link_id, &id, &chunks);
            }
            LinkOutcome::Continue
        }
        LinkMessage::Bye { reason, .. } => {
            if session.phase == Phase::Connecting && link_id == session.approver_id {
                return LinkOutcome::End(if reason.trim().is_empty() {
                    "Комната закрыта".to_owned()
                } else {
                    reason
                });
            }
            if session.phase == Phase::Connected && session.peer_links.contains_key(link_id) {
                remove_peer(session, link_id, true);
            }
            LinkOutcome::Continue
        }
    }
}

fn peer_on_chat(session: &mut ActiveSession, link_id: &str, frame: String) {
    let Ok(decoded) =
        decode_chat_frame(&session.room_link.room_id, &session.room_key, &frame)
    else {
        return;
    };
    // The link is mutually authenticated with room-key-derived keys, and the
    // frame must be sent by exactly that peer.
    if decoded.sender_id != link_id {
        return;
    }
    if session
        .store
        .as_ref()
        .is_some_and(|store| store.data.is_own(&decoded.sender_id))
    {
        return;
    }
    if !decoded.deleted_ids.is_empty() {
        let sender = decoded.sender_id.as_str();
        let privileged = sender == session.owner_id
            || session.admins.iter().any(|id| id == sender);
        let own_only = decoded
            .deleted_ids
            .iter()
            .all(|id| message_sender(session, id).as_deref() == Some(sender));
        if !privileged && !own_only {
            return;
        }
    }
    let sequence = decoded.sequence;
    let Some(state) = session.peer_links.get(link_id) else {
        return;
    };
    if sequence <= state.last_seq {
        return;
    }
    if let Some(state) = session.peer_links.get_mut(link_id) {
        state.last_seq = sequence;
    }
    if frame_already_applied(session, &decoded, &frame) {
        return;
    }
    let receipt_id = if let Some(chunk) = decoded.attachment.as_ref() {
        chunk.id.clone()
    } else {
        format!("{}:{}", decoded.sender_id, decoded.sequence)
    };
    let outcome = ingest_decoded_frame(session, &frame, decoded, false);
    if outcome.accepted() {
        if matches!(
            outcome,
            IngestOutcome::Text | IngestOutcome::AttachmentCompleted
        ) && let Some(state) = session.peer_links.get(link_id)
        {
            let _ = send_link_message(
                &state.link,
                &LinkMessage::Receipt {
                    v: PROTOCOL_VERSION,
                    ids: vec![receipt_id],
                    read: false,
                },
            );
        }
        if outcome.should_persist() {
            persist_session_store(session);
        }
    }
}

fn apply_receipt(session: &mut ActiveSession, ids: &[String], read: bool) {
    for id in ids {
        let Some(message) = session
            .messages
            .iter_mut()
            .find(|message| message.mine && message.id == *id)
        else {
            continue;
        };
        if matches!(
            message.status.as_deref(),
            Some("cancelled") | Some("failed")
        ) {
            continue;
        }
        if read {
            message.status = Some("read".to_owned());
        } else if matches!(message.status.as_deref(), Some("sent") | Some("sending")) {
            message.status = Some("delivered".to_owned());
        }
    }
}

fn send_read_receipts(session: &mut ActiveSession) {
    let mut by_sender: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for message in &session.messages {
        if message.mine || message.id.is_empty() || session.read_sent.contains(&message.id) {
            continue;
        }
        by_sender
            .entry(message.sender_id.clone())
            .or_default()
            .push(message.id.clone());
    }
    for (sender, ids) in by_sender {
        for id in &ids {
            session.read_sent.insert(id.clone());
        }
        if let Some(state) = session.peer_links.get(&sender) {
            let _ = send_link_message(
                &state.link,
                &LinkMessage::Receipt {
                    v: PROTOCOL_VERSION,
                    ids,
                    read: true,
                },
            );
        }
    }
}

/// True when this exact frame was already applied locally (for example it
/// arrived through the signaling fast path before the reliable link caught
/// up, or vice versa).
fn frame_already_applied(session: &ActiveSession, decoded: &DecodedChat, frame_b64: &str) -> bool {
    if session
        .store
        .as_ref()
        .is_some_and(|store| store.data.history.iter().any(|known| known == frame_b64))
    {
        return true;
    }
    if decoded.attachment.is_none()
        && decoded.attachment_cancel.is_none()
        && decoded.deleted_ids.is_empty()
        && decoded.edit.is_none()
    {
        let id = format!("{}:{}", decoded.sender_id, decoded.sequence);
        return session.messages.iter().any(|message| message.id == id);
    }
    false
}

fn reply_from_message(session: &ActiveSession, message_id: &str) -> Option<ChatReply> {
    let message = session
        .messages
        .iter()
        .find(|message| message.id == message_id)?;
    let attachment = message.attachment.as_ref();
    let text = message.text.trim();
    if text.is_empty() && attachment.is_none() {
        return None;
    }
    let (preview, kind) = if let Some(attachment) = attachment {
        if text.is_empty() {
            (
                attachment_kind_label(&attachment.kind).to_owned(),
                Some(attachment.kind.clone()),
            )
        } else {
            (truncate_preview(text, 120), None)
        }
    } else {
        (truncate_preview(text, 120), None)
    };
    Some(ChatReply {
        sender_id: message.sender_id.clone(),
        preview,
        kind,
    })
}

fn handle_incoming_admin_action(
    session: &mut ActiveSession,
    sender_id: &str,
    action: AdminAction,
) -> LinkOutcome {
    let privileged = sender_id == session.owner_id
        || session.admins.iter().any(|id| id == sender_id);
    if !privileged {
        return LinkOutcome::Continue;
    }
    match action {
        AdminAction::RemoveMember {
            member_id,
            nickname,
            member_key,
            ban,
        } => {
            if member_id == session.member_id {
                return LinkOutcome::End(if ban {
                    "Вы забанены в комнате".to_owned()
                } else {
                    "Вас удалили из комнаты".to_owned()
                });
            }
            if sender_id != session.owner_id
                && session.admins.iter().any(|id| id == &member_id)
            {
                return LinkOutcome::Continue;
            }
            if ban {
                add_ban(session, &nickname, &member_key);
            }
            let reason = if ban {
                "Вы забанены в комнате"
            } else {
                "Вас удалили из комнаты"
            };
            if let Some(state) = session.peer_links.remove(&member_id) {
                state.link.send_then_close(bye_bytes(reason));
            }
            session.peer_offers.remove(&member_id);
            session.peer_accepting.remove(&member_id);
            session.peer_connecting.remove(&member_id);
            session.typing.remove(&member_id);
            session.members.retain(|entry| entry.id != member_id);
            session.admins.retain(|id| id != &member_id);
            if session.owner_id == member_id {
                session.owner_id.clear();
                session.owner_nickname.clear();
                for entry in session.members.iter_mut() {
                    entry.is_owner = false;
                }
            }
            save_room_state(session);
            broadcast_room_state(session, None);
            persist_session_store(session);
            LinkOutcome::Continue
        }
    }
}

fn apply_owner_changed(
    session: &mut ActiveSession,
    link_id: &str,
    owner_id: String,
    owner_nickname: String,
) {
    // Only the current owner may hand ownership over.
    if session.owner_id.is_empty() || link_id != session.owner_id {
        return;
    }
    if owner_id.is_empty() || !session.members.iter().any(|entry| entry.id == owner_id) {
        return;
    }
    if owner_id == session.member_id {
        if session.role == Role::Owner {
            return;
        }
        session.role = Role::Owner;
        session.owner_instance_id = session.instance_id.clone();
        session.claim_started_at_ms = unix_ms();
        session.owner_signal_id = None;
        session.admins.retain(|id| id != &session.member_id);
        set_room_owner(session, Some((owner_id.clone(), owner_nickname)));
        if let Some(store) = session.store.as_mut() {
            store.data.role = Role::Owner;
            store.data.member_id = owner_id.clone();
            store.data.owner_id = owner_id;
            store.data.nickname = session.nickname.clone();
            store.data.admins = session.admins.clone();
        }
        save_room_state(session);
        persist_session_store(session);
        send_owner_claim(session, true);
        broadcast_room_state(session, None);
    } else {
        set_room_owner(session, Some((owner_id.clone(), owner_nickname)));
        session.admins.retain(|id| id != &owner_id);
        if let Some(store) = session.store.as_mut() {
            store.data.owner_id = owner_id;
            store.data.admins = session.admins.clone();
        }
        save_room_state(session);
        persist_session_store(session);
    }
}

fn save_room_state(session: &mut ActiveSession) {
    if let Some(store) = session.store.as_mut() {
        store.data.owner_id = session.owner_id.clone();
        store.data.admins = session.admins.clone();
        store.data.banned = session.banned.clone();
        store.data.banned_keys = session.banned_keys.clone();
        store.data.nickname_owners = session.nickname_owners.clone();
        store.data.known_names = session.known_names.clone();
        store.data.avatars = session.avatars.clone();
        store.data.bios = session.bios.clone();
        store.data.pinned_ids = session.pinned_ids.clone();
    }
}

fn set_room_owner(session: &mut ActiveSession, owner: Option<(String, String)>) {
    match owner {
        Some((id, nickname)) => {
            let nickname = if nickname.trim().is_empty() {
                session
                    .members
                    .iter()
                    .find(|entry| entry.id == id)
                    .map(|entry| entry.nickname.clone())
                    .or_else(|| session.known_names.get(&id).cloned())
                    .unwrap_or_default()
            } else {
                nickname
            };
            for entry in session.members.iter_mut() {
                entry.is_owner = entry.id == id;
                if entry.id == id && !nickname.is_empty() {
                    entry.nickname = nickname.clone();
                }
            }
            session.owner_id = id.clone();
            session.owner_nickname = nickname.clone();
            if !nickname.is_empty() {
                session.known_names.insert(id.clone(), nickname);
            }
            if let Some(store) = session.store.as_mut() {
                store.data.owner_id = id;
                store.data.known_names = session.known_names.clone();
            }
        }
        None => {
            session.owner_id.clear();
            session.owner_nickname.clear();
            for entry in session.members.iter_mut() {
                entry.is_owner = false;
            }
        }
    }
}

fn can_moderate(session: &ActiveSession) -> bool {
    session.role == Role::Owner
        || session.admins.iter().any(|id| id == &session.member_id)
}

fn add_ban(session: &mut ActiveSession, nickname: &str, member_key: &str) {
    let key = normalized_nickname(nickname);
    if !key.is_empty() && !session.banned.iter().any(|item| item == &key) {
        session.banned.push(key);
    }
    let member_key = member_key.trim();
    if !member_key.is_empty()
        && !session.banned_keys.iter().any(|item| item == member_key)
    {
        session.banned_keys.push(member_key.to_owned());
    }
}

fn broadcast_room_state(session: &ActiveSession, except: Option<&str>) {
    let owner_id = if session.has_owner() {
        session.owner_id.clone()
    } else {
        String::new()
    };
    let message = LinkMessage::Roster {
        v: PROTOCOL_VERSION,
        roster: session.members.clone(),
        admins: session.admins.clone(),
        owner_id,
        banned: session.banned.clone(),
        banned_keys: session.banned_keys.clone(),
        nickname_owners: session.nickname_owners.clone(),
        avatars: session.avatars.clone(),
        bios: session.bios.clone(),
        pinned_ids: session.pinned_ids.clone(),
    };
    for (peer_id, state) in session.peer_links.iter() {
        if except == Some(peer_id.as_str()) {
            continue;
        }
        let _ = send_link_message(&state.link, &message);
    }
}

/// Merge a room-state update from a peer into the local session.
#[allow(clippy::too_many_arguments)]
fn apply_room_state(
    session: &mut ActiveSession,
    roster: Vec<RosterEntry>,
    admins: Vec<String>,
    owner_id: String,
    banned: Vec<String>,
    banned_keys: Vec<String>,
    nickname_owners: BTreeMap<String, String>,
    avatars: BTreeMap<String, String>,
    bios: BTreeMap<String, String>,
    pinned_ids: Vec<String>,
) {
    if roster.is_empty() {
        return;
    }
    let mut members: Vec<RosterEntry> = Vec::new();
    for entry in roster {
        if entry.id.is_empty() || members.iter().any(|known| known.id == entry.id) {
            continue;
        }
        members.push(entry);
    }
    if !members.iter().any(|entry| entry.id == session.member_id) {
        members.push(RosterEntry {
            id: session.member_id.clone(),
            nickname: session.nickname.clone(),
            is_owner: false,
        });
    }
    // A room owner cannot be demoted by a stale roster from a guest.
    let owner_id = if owner_id.is_empty()
        && session.role == Role::Owner
        && session.has_owner()
        && session.owner_id == session.member_id
        && members.iter().any(|entry| entry.id == session.member_id)
    {
        session.owner_id.clone()
    } else {
        owner_id
    };
    let has_owner = !owner_id.is_empty()
        && members.iter().any(|entry| entry.id == owner_id);
    for entry in members.iter_mut() {
        entry.is_owner = has_owner && entry.id == owner_id;
    }
    // Remove links to peers that are no longer room members.
    let removed: Vec<String> = session
        .peer_links
        .keys()
        .filter(|id| !members.iter().any(|entry| &entry.id == *id))
        .cloned()
        .collect();
    for peer_id in removed {
        if let Some(state) = session.peer_links.remove(&peer_id) {
            state.link.shutdown();
        }
        session.peer_connecting.remove(&peer_id);
        session.peer_accepting.remove(&peer_id);
        session.typing.remove(&peer_id);
    }
    session
        .peer_offers
        .retain(|id, _| members.iter().any(|entry| &entry.id == id));
    session
        .peer_accepting
        .retain(|id, _| members.iter().any(|entry| &entry.id == id));
    session
        .peer_connecting
        .retain(|id| members.iter().any(|entry| &entry.id == id));
    session.members = members;
    session.admins = admins
        .into_iter()
        .filter(|id| session.members.iter().any(|entry| &entry.id == id))
        .collect();
    session.admins.dedup();
    for entry in &session.members {
        session
            .known_names
            .insert(entry.id.clone(), entry.nickname.clone());
    }
    for ban in banned {
        if !session.banned.iter().any(|item| item == &ban) {
            session.banned.push(ban);
        }
    }
    for key in banned_keys {
        if !session.banned_keys.iter().any(|item| item == &key) {
            session.banned_keys.push(key);
        }
    }
    for (nick, key) in nickname_owners {
        session.nickname_owners.entry(nick).or_insert(key);
    }
    for (id, avatar) in avatars {
        if avatar.trim().is_empty() {
            continue;
        }
        if session.members.iter().any(|entry| entry.id == id) {
            session.avatars.insert(id, avatar);
        }
    }
    for (id, bio) in bios {
        if bio.trim().is_empty() {
            continue;
        }
        if session.members.iter().any(|entry| entry.id == id) {
            session.bios.insert(id, bio);
        }
    }
    if pinned_ids.len() <= 10 {
        session.pinned_ids = pinned_ids;
    }
    if has_owner {
        let nickname = session
            .members
            .iter()
            .find(|entry| entry.id == owner_id)
            .map(|entry| entry.nickname.clone())
            .unwrap_or_default();
        set_room_owner(session, Some((owner_id.clone(), nickname)));
    } else {
        set_room_owner(session, None);
    }
    session.refresh_peer_keys();
    save_room_state(session);
    persist_session_store(session);
}

fn remove_peer(session: &mut ActiveSession, peer_id: &str, broadcast: bool) {
    let mut changed = false;
    if let Some(state) = session.peer_links.remove(peer_id) {
        state.link.shutdown();
        changed = true;
    }
    if session.peer_offers.remove(peer_id).is_some() {
        changed = true;
    }
    session.peer_accepting.remove(peer_id);
    session.peer_connecting.remove(peer_id);
    session.typing.remove(peer_id);
    let before = session.members.len();
    session.members.retain(|entry| entry.id != peer_id);
    if session.members.len() != before {
        changed = true;
    }
    session.admins.retain(|id| id != peer_id);
    if session.owner_id == peer_id {
        session.owner_id.clear();
        session.owner_nickname.clear();
        for entry in session.members.iter_mut() {
            entry.is_owner = false;
        }
        changed = true;
    }
    if !changed {
        return;
    }
    save_room_state(session);
    if broadcast {
        broadcast_room_state(session, None);
    }
    if session.store_persisted {
        persist_session_store(session);
    }
}

fn moderate_remove_member(
    session: &mut ActiveSession,
    target: &str,
    ban: bool,
) -> Result<(), String> {
    if target.is_empty() || target == session.member_id {
        return Err("Этого участника нельзя удалить".to_owned());
    }
    if target == session.owner_id {
        return Err("Нельзя удалить владельца комнаты".to_owned());
    }
    if session.role != Role::Owner && session.admins.iter().any(|id| id == target) {
        return Err("Удалять админов может только владелец".to_owned());
    }
    if !session.members.iter().any(|entry| entry.id == target) {
        return Err("Участник уже не в комнате".to_owned());
    }
    let nickname = session
        .known_names
        .get(target)
        .cloned()
        .or_else(|| {
            session
                .members
                .iter()
                .find(|entry| entry.id == target)
                .map(|entry| entry.nickname.clone())
        })
        .unwrap_or_else(|| target.to_owned());
    let member_key = session
        .peer_links
        .get(target)
        .map(|state| state.member_key.trim().to_owned())
        .filter(|key| !key.is_empty())
        .or_else(|| {
            session
                .nickname_owners
                .get(&normalized_nickname(&nickname))
                .cloned()
        })
        .unwrap_or_default();
    if ban {
        add_ban(session, &nickname, &member_key);
    }
    let action = LinkMessage::AdminAction {
        v: PROTOCOL_VERSION,
        action: AdminAction::RemoveMember {
            member_id: target.to_owned(),
            nickname,
            member_key,
            ban,
        },
    };
    for state in session.peer_links.values() {
        let _ = send_link_message(&state.link, &action);
    }
    let reason = if ban {
        "Вы забанены в комнате"
    } else {
        "Вас удалили из комнаты"
    };
    if let Some(state) = session.peer_links.remove(target) {
        state.link.send_then_close(bye_bytes(reason));
    }
    session.peer_offers.remove(target);
    session.peer_accepting.remove(target);
    session.peer_connecting.remove(target);
    session.typing.remove(target);
    session.members.retain(|entry| entry.id != target);
    session.admins.retain(|id| id != target);
    save_room_state(session);
    persist_session_store(session);
    broadcast_room_state(session, None);
    Ok(())
}

fn wipe_media_dir(room_id: &str) {
    if !room_id.is_empty() {
        let _ = std::fs::remove_dir_all(attachments::media_dir(room_id));
    }
}

fn wipe_local_history(session: &mut ActiveSession) {
    if let Some(store) = session.store.as_mut() {
        store.data.history.clear();
    }
    wipe_media_dir(&session.room_link.room_id);
}

/// Send a small chat/control frame over VK signaling as a fast path, so text
/// messages and cancellation/deletion frames do not wait behind attachment
/// chunks queued on the TURN link. The same frame is also sent over the link
/// for reliable ordering; duplicates are skipped by stored-frame equality.
fn send_fast_frame(session: &ActiveSession, frame_b64: &str) {
    let Some(signal) = session.signal.as_ref() else {
        return;
    };
    let payload = SignalPayload::FastFrame {
        v: PROTOCOL_VERSION,
        from_id: session.member_id.clone(),
        frame: frame_b64.to_owned(),
    };
    let _ = send_signal_payload(
        signal,
        &session.password_key,
        &session.room_link.room_id,
        &payload,
    );
}

/// Binary link-message tag carrying one raw MGS1 frame without outer base64.
const LINK_BINARY_CHAT_TAG: u8 = 1;

/// Send an attachment chunk as a raw MGS1 frame (no JSON/base64 envelope) to
/// every connected peer: roughly halves internet traffic for photos/videos.
fn broadcast_binary_frame(session: &ActiveSession, raw_frame: &[u8], except: Option<&str>) {
    if raw_frame.is_empty() {
        return;
    }
    let mut wire = Vec::with_capacity(1 + raw_frame.len());
    wire.push(LINK_BINARY_CHAT_TAG);
    wire.extend_from_slice(raw_frame);
    for (peer_id, state) in session.peer_links.iter() {
        if except == Some(peer_id.as_str()) {
            continue;
        }
        let _ = state.link.send(wire.clone());
    }
}

/// Resend one chunk of a locally stored complete attachment to a single peer
/// (transfer resume after a link drop). Fresh sequence numbers are used and the
/// resumed frame is not stored in local history.
fn send_resume_chunk(
    session: &mut ActiveSession,
    peer_id: &str,
    meta: &AttachmentMeta,
    index: u32,
    raw: Vec<u8>,
    sent_at_ms: u64,
) {
    let chunk = AttachmentChunk {
        id: meta.id.clone(),
        kind: meta.kind.clone(),
        name: meta.name.clone(),
        mime: meta.mime.clone(),
        size: meta.size,
        chunk_index: index,
        chunk_count: meta.chunk_count,
        duration_ms: meta.duration_ms,
        data: String::new(),
        raw: Some(raw.clone()),
    };
    let Ok(plain) = encode_attachment_binary(&chunk, &raw, sent_at_ms) else {
        return;
    };
    let Ok(frame) = crate::rooms::frames::seal(
        &session.room_link.room_id,
        &session.member_id,
        session.next_seq,
        &plain,
        &session.room_key,
    ) else {
        return;
    };
    session.next_seq = session.next_seq.wrapping_add(1);
    let Some(state) = session.peer_links.get(peer_id) else {
        return;
    };
    let mut wire = Vec::with_capacity(1 + frame.len());
    wire.push(LINK_BINARY_CHAT_TAG);
    wire.extend_from_slice(&frame);
    let _ = state.link.send(wire);
}

fn serve_attachment_request(
    session: &mut ActiveSession,
    peer_id: &str,
    attachment_id: &str,
    requested: &[u32],
) {
    if !session.peer_links.contains_key(peer_id) {
        return;
    }
    let Some(state) = session.attachments.get(attachment_id).cloned() else {
        return;
    };
    if state.cancelled {
        return;
    }
    let meta = state.meta;
    let Ok(path) = attachments::media_path(&session.room_link.room_id, &meta) else {
        return;
    };
    let Ok(file_meta) = std::fs::metadata(&path) else {
        return;
    };
    if file_meta.len() != meta.size {
        return;
    }
    let Ok(mut file) = std::fs::File::open(&path) else {
        return;
    };
    let mut seen = std::collections::BTreeSet::new();
    for &index in requested {
        if index >= meta.chunk_count || !seen.insert(index) {
            continue;
        }
        let offset = index as u64 * CHUNK_RAW_BYTES as u64;
        let expected = if index + 1 == meta.chunk_count {
            (meta.size as usize).saturating_sub(index as usize * CHUNK_RAW_BYTES)
        } else {
            CHUNK_RAW_BYTES
        };
        if expected == 0 {
            continue;
        }
        let mut raw = vec![0u8; expected];
        if file.seek(SeekFrom::Start(offset)).is_err() || file.read_exact(&mut raw).is_err() {
            break;
        }
        send_resume_chunk(session, peer_id, &meta, index, raw, unix_ms());
    }
}

/// A resumed personal-chat session asks a newly connected peer for the room
/// history so messages wiped on exit are restored from any online participant.
fn request_history_from_peer(session: &ActiveSession, peer_id: &str) {
    if !session.resumed || session.phase != Phase::Connected {
        return;
    }
    if let Some(state) = session.peer_links.get(peer_id) {
        let _ = send_link_message(
            &state.link,
            &LinkMessage::HistoryRequest {
                v: PROTOCOL_VERSION,
            },
        );
    }
}

/// Ask a connected peer (preferring the original sender) for the chunks of an
/// incoming attachment that were lost when a link dropped mid-transfer.
fn request_missing_attachments(session: &mut ActiveSession) {
    if session.phase != Phase::Connected {
        return;
    }
    let now = Instant::now();
    // Track whether chunks are still arriving: only ask a peer for missing
    // chunks after the transfer has made no progress for a few seconds, so a
    // normal live upload is never duplicated by resume requests.
    let incomplete_states: Vec<(String, u32)> = session
        .attachments
        .iter()
        .filter(|(_, state)| !state.cancelled && !state.complete && !state.local_ready)
        .map(|(id, state)| (id.clone(), state.received_count()))
        .collect();
    for (id, count) in &incomplete_states {
        match session.resume_progress.get(id) {
            Some((seen, _)) if *seen == *count => {}
            _ => {
                session.resume_progress.insert(id.clone(), (*count, now));
                session.resume_requested.remove(id);
            }
        }
    }
    session.resume_progress.retain(|id, _| {
        incomplete_states.iter().any(|(current, _)| current == id)
    });
    session.resume_requested.retain(|id, _| {
        session
            .attachments
            .get(id)
            .is_some_and(|state| !state.complete && !state.cancelled)
    });
    if session.peer_links.is_empty() {
        return;
    }
    let incomplete: Vec<(String, Vec<u32>)> = session
        .attachments
        .iter()
        .filter(|(id, state)| {
            !state.cancelled
                && !state.complete
                && !state.local_ready
                && session.resume_progress.get(*id).is_some_and(|(_, changed)| {
                    now.duration_since(*changed) >= Duration::from_secs(4)
                })
        })
        .filter_map(|(id, state)| {
            let missing: Vec<u32> = (0..state.meta.chunk_count)
                .filter(|index| !state.received.contains(index))
                .collect();
            (!missing.is_empty()).then(|| (id.clone(), missing))
        })
        .collect();
    for (id, missing) in incomplete {
        if session
            .resume_requested
            .get(&id)
            .is_some_and(|(last, _)| now.duration_since(*last) < Duration::from_secs(4))
        {
            continue;
        }
        let sender = session
            .messages
            .iter()
            .find(|message| {
                message
                    .attachment
                    .as_ref()
                    .is_some_and(|attachment| attachment.id == id)
            })
            .map(|message| message.sender_id.clone())
            .unwrap_or_default();
        let mut candidates: Vec<String> = Vec::new();
        if !sender.is_empty()
            && sender != session.member_id
            && session.peer_links.contains_key(&sender)
        {
            candidates.push(sender);
        }
        let mut others: Vec<String> = session
            .peer_links
            .keys()
            .filter(|peer| !candidates.contains(peer))
            .cloned()
            .collect();
        others.sort();
        candidates.extend(others);
        if candidates.is_empty() {
            continue;
        }
        let attempts = session
            .resume_requested
            .get(&id)
            .map(|(_, attempts)| *attempts)
            .unwrap_or(0);
        let target = candidates[(attempts as usize) % candidates.len()].clone();
        session
            .resume_requested
            .insert(id.clone(), (now, attempts.wrapping_add(1)));
        if let Some(peer) = session.peer_links.get(&target) {
            let message = LinkMessage::AttachmentRequest {
                v: PROTOCOL_VERSION,
                id,
                chunks: missing,
            };
            let _ = send_link_message(&peer.link, &message);
        }
    }
}

/// Send one sealed chat frame directly to every connected peer (mesh, no hub).
fn broadcast_chat_frame(
    session: &mut ActiveSession,
    frame_b64: &str,
    except: Option<&str>,
) -> Result<(), String> {
    let message = LinkMessage::Chat {
        v: PROTOCOL_VERSION,
        frame: frame_b64.to_owned(),
    };
    for (peer_id, state) in session.peer_links.iter() {
        if except == Some(peer_id.as_str()) {
            continue;
        }
        let _ = send_link_message(&state.link, &message);
    }
    Ok(())
}

/// Keep a direct link to every other room member. Called after joins, roster
/// updates, link failures and on every tick, so a dropped direct channel is
/// re-established automatically via a fresh `PeerJoin`/`PeerReady` handshake.
fn ensure_mesh_links(session: &mut ActiveSession, tx: &mpsc::UnboundedSender<Message>) {
    if session.phase != Phase::Connected {
        return;
    }
    let Some(turn) = session.turn.clone() else {
        return;
    };
    let targets: Vec<String> = session
        .members
        .iter()
        .filter(|entry| {
            entry.id != session.member_id
                && !(entry.id == session.approver_id && !session.approver_connected)
                && !session.peer_links.contains_key(&entry.id)
                && !session.peer_offers.contains_key(&entry.id)
                && !session.peer_connecting.contains(&entry.id)
                && !session.peer_accepting.contains_key(&entry.id)
                && session
                    .peer_retry
                    .get(&entry.id)
                    .is_none_or(|(at, _)| Instant::now() >= *at)
        })
        .map(|entry| entry.id.clone())
        .collect();
    for target in targets {
        session.peer_offers.insert(
            target.clone(),
            PeerOffer {
                allocation: None,
                relay_addr: None,
                last_sent: None,
                started_at: Instant::now(),
            },
        );
        tokio::spawn(run_peer_allocate(
            session.generation,
            target,
            turn.clone(),
            tx.clone(),
        ));
    }
}

fn send_peer_join(session: &mut ActiveSession, target_id: &str) {
    let signal = session.signal.clone();
    let Some(signal) = signal else {
        return;
    };
    let Some(offer) = session.peer_offers.get_mut(target_id) else {
        return;
    };
    let Some(relay) = offer.relay_addr else {
        return;
    };
    offer.last_sent = Some(Instant::now());
    let payload = SignalPayload::PeerJoin {
        v: PROTOCOL_VERSION,
        from_id: session.member_id.clone(),
        from_instance_id: session.instance_id.clone(),
        nickname: session.nickname.clone(),
        to_id: target_id.to_owned(),
        relay_addr: relay.to_string(),
    };
    let _ = send_signal_payload(
        &signal,
        &session.password_key,
        &session.room_link.room_id,
        &payload,
    );
}

fn resend_peer_offers(session: &mut ActiveSession) {
    let signal = session.signal.clone();
    let room_id = session.room_link.room_id.clone();
    let password_key = session.password_key;
    let from_id = session.member_id.clone();
    let from_instance_id = session.instance_id.clone();
    let nickname = session.nickname.clone();
    let mut payloads: Vec<SignalPayload> = Vec::new();
    let mut expired: Vec<String> = Vec::new();
    for (target, offer) in session.peer_offers.iter_mut() {
        if offer.started_at.elapsed() >= PEER_OFFER_TIMEOUT {
            expired.push(target.clone());
            continue;
        }
        let Some(relay) = offer.relay_addr else {
            continue;
        };
        if offer
            .last_sent
            .is_none_or(|sent| sent.elapsed() >= PEER_RESEND_INTERVAL)
        {
            offer.last_sent = Some(Instant::now());
            payloads.push(SignalPayload::PeerJoin {
                v: PROTOCOL_VERSION,
                from_id: from_id.clone(),
                from_instance_id: from_instance_id.clone(),
                nickname: nickname.clone(),
                to_id: target.clone(),
                relay_addr: relay.to_string(),
            });
        }
    }
    let now = Instant::now();
    for target in expired {
        session.peer_offers.remove(&target);
        // Exponential backoff for unreachable peers: avoid allocating a new
        // TURN relay every tick while a friend is offline.
        let delay = session
            .peer_retry
            .get(&target)
            .map(|(_, delay)| (*delay * 2).min(60))
            .unwrap_or(5);
        session
            .peer_retry
            .insert(target, (now + Duration::from_secs(delay), delay));
    }
    if let Some(signal) = signal {
        for payload in payloads {
            let _ = send_signal_payload(&signal, &password_key, &room_id, &payload);
        }
    }
}

struct OwnerClaim {
    owner_id: String,
    instance_id: String,
    started_at_ms: u64,
    reply: bool,
}

fn send_owner_claim(session: &ActiveSession, reply: bool) {
    let Some(signal) = session.signal.as_ref() else {
        return;
    };
    let claim = serde_json::json!({
        "volna_claim": 1,
        "owner_id": session.owner_id,
        "instance_id": session.instance_id,
        "started_at_ms": session.claim_started_at_ms,
        "reply": reply,
    });
    if let Ok(json) = serde_json::to_vec(&claim) {
        let _ = signal.send_custom_data(encode_b64(&json));
    }
}

fn parse_owner_claim(blob: &str) -> Option<OwnerClaim> {
    let bytes = decode_b64(blob).ok()?;
    let value: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    if value.get("volna_claim").and_then(serde_json::Value::as_u64) != Some(1) {
        return None;
    }
    let owner_id = value.get("owner_id")?.as_str()?.trim().to_owned();
    if owner_id.is_empty() || owner_id.len() > 128 {
        return None;
    }
    let instance_id = value
        .get("instance_id")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .to_owned();
    let started_at_ms = value.get("started_at_ms")?.as_u64()?;
    let reply = value
        .get("reply")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    Some(OwnerClaim {
        owner_id,
        instance_id,
        started_at_ms,
        reply,
    })
}

fn message_sender(session: &ActiveSession, message_id: &str) -> Option<String> {
    session
        .messages
        .iter()
        .find(|message| message.id == message_id)
        .map(|message| message.sender_id.clone())
}

fn normalized_nickname(name: &str) -> String {
    name.trim().to_lowercase()
}

// ---------------------------------------------------------------------------
// Guest-side admission handshake
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn guest_on_welcome(
    session: &mut ActiveSession,
    v: u8,
    room_id: String,
    you_id: String,
    owner_id: String,
    owner_nickname: String,
    roster: Vec<RosterEntry>,
    known_names: BTreeMap<String, String>,
    admins: Vec<String>,
    banned: Vec<String>,
    banned_keys: Vec<String>,
    nickname_owners: BTreeMap<String, String>,
    avatars: BTreeMap<String, String>,
    bios: BTreeMap<String, String>,
    pinned_ids: Vec<String>,
) -> bool {
    if v != PROTOCOL_VERSION || session.role != Role::Guest {
        return false;
    }
    if session.phase != Phase::Connecting && session.phase != Phase::Connected {
        return false;
    }
    if room_id != session.room_link.room_id || you_id != session.member_id {
        return false;
    }
    let first = session.phase == Phase::Connecting;
    let mut members = roster;
    if !members.iter().any(|entry| entry.id == session.member_id) {
        members.push(RosterEntry {
            id: session.member_id.clone(),
            nickname: session.nickname.clone(),
            is_owner: false,
        });
    }
    let has_owner = !owner_id.is_empty()
        && members.iter().any(|entry| entry.id == owner_id);
    for entry in members.iter_mut() {
        entry.is_owner = has_owner && entry.id == owner_id;
    }
    session.members = members;
    if has_owner {
        let nickname = if owner_nickname.trim().is_empty() {
            session
                .members
                .iter()
                .find(|entry| entry.id == owner_id)
                .map(|entry| entry.nickname.clone())
                .unwrap_or_default()
        } else {
            owner_nickname
        };
        set_room_owner(session, Some((owner_id, nickname)));
    } else {
        set_room_owner(session, None);
    }
    session.admins = admins
        .into_iter()
        .filter(|id| session.members.iter().any(|entry| &entry.id == id))
        .collect();
    session.admins.dedup();
    for (id, name) in known_names {
        session.known_names.entry(id).or_insert(name);
    }
    for entry in &session.members {
        session
            .known_names
            .insert(entry.id.clone(), entry.nickname.clone());
    }
    session
        .known_names
        .insert(session.member_id.clone(), session.nickname.clone());
    for ban in banned {
        if !session.banned.iter().any(|item| item == &ban) {
            session.banned.push(ban);
        }
    }
    for key in banned_keys {
        if !session.banned_keys.iter().any(|item| item == &key) {
            session.banned_keys.push(key);
        }
    }
    for (nick, key) in nickname_owners {
        session.nickname_owners.entry(nick).or_insert(key);
    }
    for (id, avatar) in avatars {
        if !avatar.trim().is_empty() && session.members.iter().any(|entry| entry.id == id) {
            session.avatars.insert(id, avatar);
        }
    }
    for (id, bio) in bios {
        if !bio.trim().is_empty() && session.members.iter().any(|entry| entry.id == id) {
            session.bios.insert(id, bio);
        }
    }
    if pinned_ids.len() <= 10 {
        session.pinned_ids = pinned_ids;
    }
    let member_key = session
        .store
        .as_ref()
        .map(|store| store.data.member_key.clone())
        .unwrap_or_default();
    session
        .nickname_owners
        .entry(normalized_nickname(&session.nickname))
        .or_insert(member_key);
    if let Some(store) = session.store.as_mut() {
        store.data.role = Role::Guest;
        store.data.member_id = session.member_id.clone();
        store.data.owner_id = session.owner_id.clone();
        store.data.nickname = session.nickname.clone();
        store.data.room_key = hex::encode(session.room_key);
        store.data.known_names = session.known_names.clone();
        store.data.admins = session.admins.clone();
        store.data.banned = session.banned.clone();
        store.data.banned_keys = session.banned_keys.clone();
        store.data.nickname_owners = session.nickname_owners.clone();
        store.data.avatars = session.avatars.clone();
        store.data.bios = session.bios.clone();
        store.data.pinned_ids = session.pinned_ids.clone();
        store.data.mark_own(&session.member_id.clone());
    }
    session.refresh_peer_keys();
    if first {
        let rebuilt = session.store.as_ref().map(|store| {
            rebuild_messages_from_history(&store.data, &store.data.room_id, &session.room_key)
        });
        session.messages.clear();
        if let Some((messages, attachments, deleted)) = rebuilt {
            for message in messages {
                session.push_message(message);
            }
            session.attachments = attachments;
            session.deleted_ids = deleted;
        }
        session.phase = Phase::Connected;
        session.status = None;
        session.error = None;
        persist_session_store(session);
        true
    } else {
        false
    }
}

fn guest_on_history(session: &mut ActiveSession, v: u8, frames: Vec<String>, _done: bool) {
    if v != PROTOCOL_VERSION || session.phase != Phase::Connected {
        return;
    }
    let room_key = session.room_key;
    let room_id = session.room_link.room_id.clone();
    let mut changed = false;
    for frame in frames {
        let already_have = session
            .store
            .as_ref()
            .is_some_and(|store| store.data.history.iter().any(|known| known == &frame));
        if already_have {
            continue;
        }
        let Ok(decoded) = decode_chat_frame(&room_id, &room_key, &frame) else {
            continue;
        };
        let mine = session
            .store
            .as_ref()
            .is_some_and(|store| store.data.is_own(&decoded.sender_id));
        let outcome = ingest_decoded_frame(session, &frame, decoded, mine);
        if outcome.accepted() {
            changed = true;
        }
    }
    if changed {
        persist_session_store(session);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rooms::crypto::seal_signal;
    use crate::rooms::room::parse_room_link;
    use crate::rooms::signaling::SignalHandle;
    use crate::rooms::turn_link::{LinkCommand, LinkHandle};

    const PASSWORD_KEY: [u8; 32] = [7u8; 32];
    const ROOM_KEY: [u8; 32] = [9u8; 32];
    const OWNER_ID: &str = "owner-1";

    fn room_link() -> RoomLink {
        parse_room_link("https://vk.com/call/join/AbCdEf123456").unwrap()
    }

    fn owner_director() -> (Director, mpsc::UnboundedReceiver<Message>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let shared = Arc::new(Mutex::new(SharedUi {
            revision: 0,
            json: String::new(),
        }));
        let mut session = ActiveSession::new_owner(
            1,
            Some(room_link()),
            "Владелец".to_owned(),
            OWNER_ID.to_owned(),
            "inst-owner".to_owned(),
            ROOM_KEY,
        );
        session.password_key = PASSWORD_KEY;
        session.phase = Phase::Connected;
        session.owner_nickname = "Владелец".to_owned();
        session.known_names = BTreeMap::from([(OWNER_ID.to_owned(), "Владелец".to_owned())]);
        session.members = vec![RosterEntry {
            id: OWNER_ID.to_owned(),
            nickname: "Владелец".to_owned(),
            is_owner: true,
        }];
        (
            Director {
                tx,
                shared,
                session: Some(session),
                next_generation: 2,
                uploads: HashMap::new(),
            },
            rx,
        )
    }

    fn sealed(payload: &SignalPayload, room_id: &str) -> String {
        let json = serde_json::to_vec(payload).unwrap();
        seal_signal(&PASSWORD_KEY, room_id, &json).unwrap()
    }

    fn join_request(instance_id: &str, nickname: &str) -> SignalPayload {
        SignalPayload::JoinRequest {
            v: PROTOCOL_VERSION,
            instance_id: instance_id.to_owned(),
            nickname: nickname.to_owned(),
            pubkey: "11".repeat(32),
            relay_addr: "203.0.113.5:50000".to_owned(),
            sent_at_ms: 1_700_000_000_000,
            member_key: format!("key-{nickname}"),
        }
    }

    fn fake_peer(
        instance_id: &str,
        approval_blob: &str,
    ) -> (PeerLinkState, mpsc::UnboundedReceiver<LinkCommand>) {
        let (link, rx) = LinkHandle::test_pair();
        (
            PeerLinkState {
                instance_id: instance_id.to_owned(),
                member_key: String::new(),
                link,
                last_seq: 0,
                approval_blob: approval_blob.to_owned(),
            },
            rx,
        )
    }

    fn add_connected_peer(
        session: &mut ActiveSession,
        id: &str,
        instance_id: &str,
        nickname: &str,
        approval_blob: &str,
    ) -> mpsc::UnboundedReceiver<LinkCommand> {
        let (state, rx) = fake_peer(instance_id, approval_blob);
        session.peer_links.insert(id.to_owned(), state);
        session.known_names.insert(id.to_owned(), nickname.to_owned());
        if !session.members.iter().any(|entry| entry.id == id) {
            session.members.push(RosterEntry {
                id: id.to_owned(),
                nickname: nickname.to_owned(),
                is_owner: false,
            });
        }
        rx
    }

    #[test]
    fn host_pending_requests_dedupe_capacity_duplicate_approval_and_leave() {
        let (mut director, _messages) = owner_director();
        let room_id = director
            .session
            .as_ref()
            .unwrap()
            .room_link
            .room_id
            .clone();
        let (signal, mut signal_rx) = SignalHandle::test_pair();
        let approved_rx;
        {
            let session = director.session.as_mut().unwrap();
            session.signal = Some(signal);
            for index in 0..17 {
                add_connected_peer(
                    session,
                    &format!("guest-{index}"),
                    &format!("inst-connected-{index}"),
                    &format!("Участник {index}"),
                    "stored-approval",
                );
            }
            approved_rx = add_connected_peer(
                session,
                "guest-approved",
                "inst-approved",
                "Одобренный",
                "APPROVAL-BLOB",
            );
        }
        let generation = director.session.as_ref().unwrap().generation;

        // Repeated requests from the same instance are deduplicated.
        let first = sealed(&join_request("inst-1", "Аня"), &room_id);
        director.on_signaling_custom_data(generation, first.clone());
        director.on_signaling_custom_data(generation, first);
        {
            let session = director.session.as_ref().unwrap();
            assert_eq!(session.pending.len(), 1);
            assert_eq!(session.pending[0].instance_id, "inst-1");
        }

        // Random garbage and stale generations are ignored.
        director.on_signaling_custom_data(generation, "AAAA".to_owned());
        director.on_signaling_custom_data(
            generation + 1,
            sealed(&join_request("inst-x", "X"), &room_id),
        );
        assert_eq!(director.session.as_ref().unwrap().pending.len(), 1);

        // Already approved member: the stored approval blob is re-sent and no
        // pending entry is created.
        director.on_signaling_custom_data(
            generation,
            sealed(&join_request("inst-approved", "Боря"), &room_id),
        );
        assert_eq!(director.session.as_ref().unwrap().pending.len(), 1);
        assert_eq!(
            signal_rx.blocking_recv().as_deref(),
            Some("APPROVAL-BLOB")
        );

        // 1 owner + 18 approved + 1 pending = 20: the next guest is rejected.
        director.on_signaling_custom_data(
            generation,
            sealed(&join_request("inst-3", "Вера"), &room_id),
        );
        assert_eq!(director.session.as_ref().unwrap().pending.len(), 1);
        let rejected_blob = signal_rx.blocking_recv().expect("rejection sent");
        let rejected: SignalPayload = serde_json::from_slice(
            &open_signal(&PASSWORD_KEY, &room_id, &rejected_blob).unwrap(),
        )
        .unwrap();
        match rejected {
            SignalPayload::JoinRejected { instance_id, reason, .. } => {
                assert_eq!(instance_id, "inst-3");
                assert!(reason.contains("20"), "unexpected reason: {reason}");
            }
            other => panic!("unexpected payload: {other:?}"),
        }

        // Leave removes pending requests and approved members immediately.
        director.on_signaling_custom_data(
            generation,
            sealed(
                &SignalPayload::Leave {
                    v: PROTOCOL_VERSION,
                    instance_id: "inst-1".to_owned(),
                },
                &room_id,
            ),
        );
        director.on_signaling_custom_data(
            generation,
            sealed(
                &SignalPayload::Leave {
                    v: PROTOCOL_VERSION,
                    instance_id: "inst-approved".to_owned(),
                },
                &room_id,
            ),
        );
        let session = director.session.as_ref().unwrap();
        assert!(session.pending.is_empty());
        assert!(!session.peer_links.contains_key("guest-approved"));
        assert_eq!(session.peer_links.len(), 17);
        let mut rx = approved_rx;
        assert!(matches!(rx.try_recv(), Ok(LinkCommand::Shutdown)));
    }

    fn link_chat_bytes(frame: &str) -> Vec<u8> {
        serde_json::to_vec(&LinkMessage::Chat {
            v: PROTOCOL_VERSION,
            frame: frame.to_owned(),
        })
        .unwrap()
    }

    fn expect_receipt(
        rx: &mut mpsc::UnboundedReceiver<LinkCommand>,
        expected_id: &str,
        expected_read: bool,
    ) {
        match rx.try_recv() {
            Ok(LinkCommand::Send(bytes)) => match serde_json::from_slice::<LinkMessage>(&bytes)
                .unwrap()
            {
                LinkMessage::Receipt { v, ids, read } => {
                    assert_eq!(v, PROTOCOL_VERSION);
                    assert_eq!(ids, vec![expected_id.to_owned()]);
                    assert_eq!(read, expected_read);
                }
                other => panic!("expected receipt, got {other:?}"),
            },
            _ => panic!("expected receipt on the sender link"),
        }
    }

    #[test]
    fn mesh_delivers_frames_directly_with_sender_and_sequence_checks() {
        let (mut director, _messages) = owner_director();
        let (mut rx_a, mut rx_b);
        let room_id;
        {
            let session = director.session.as_mut().unwrap();
            room_id = session.room_link.room_id.clone();
            rx_a = add_connected_peer(session, "guest-a", "inst-a", "Аня", "");
            rx_b = add_connected_peer(session, "guest-b", "inst-b", "Боря", "");
        }

        let (frame1, _) =
            seal_chat_frame(&room_id, "guest-a", 1, "привет", &ROOM_KEY, None).unwrap();
        {
            let session = director.session.as_mut().unwrap();
            assert!(matches!(
                session_on_link_message(session, "guest-a", &link_chat_bytes(&frame1)),
                LinkOutcome::Continue
            ));
            assert_eq!(session.messages.len(), 1);
            assert_eq!(session.messages[0].text, "привет");
            assert_eq!(session.messages[0].nickname, "Аня");
            assert!(!session.messages[0].mine);
        }
        // Direct mesh delivery: the sender sends to every peer itself, nothing
        // is relayed through the owner. The sender gets a delivered receipt.
        assert!(rx_b.try_recv().is_err());
        expect_receipt(&mut rx_a, "guest-a:1", false);

        // Replaying the same frame is ignored (sequence is not increasing).
        {
            let session = director.session.as_mut().unwrap();
            assert!(matches!(
                session_on_link_message(session, "guest-a", &link_chat_bytes(&frame1)),
                LinkOutcome::Continue
            ));
            assert_eq!(session.messages.len(), 1);
        }

        // A frame claiming another sender on this link is ignored.
        let (spoofed, _) =
            seal_chat_frame(&room_id, "guest-b", 2, "spoof", &ROOM_KEY, None).unwrap();
        {
            let session = director.session.as_mut().unwrap();
            let _ = session_on_link_message(session, "guest-a", &link_chat_bytes(&spoofed));
            assert_eq!(session.messages.len(), 1);
        }

        // A fresh sequence number from the right sender is accepted.
        let (frame3, _) =
            seal_chat_frame(&room_id, "guest-a", 3, "ещё", &ROOM_KEY, None).unwrap();
        {
            let session = director.session.as_mut().unwrap();
            let _ = session_on_link_message(session, "guest-a", &link_chat_bytes(&frame3));
            assert_eq!(session.messages.len(), 2);
            assert_eq!(session.messages[1].text, "ещё");
        }
        expect_receipt(&mut rx_a, "guest-a:3", false);
        assert!(rx_b.try_recv().is_err());

        // Sending broadcasts the sealed frame to every connected peer directly.
        director.send_text("всем").unwrap();
        for rx in [&mut rx_a, &mut rx_b] {
            match rx.try_recv() {
                Ok(LinkCommand::Send(bytes)) => match serde_json::from_slice::<LinkMessage>(&bytes)
                    .unwrap()
                {
                    LinkMessage::Chat { frame, .. } => {
                        assert!(!frame.is_empty());
                    }
                    _ => panic!("expected chat broadcast"),
                },
                _ => panic!("every peer must receive the frame directly"),
            }
        }
    }

    #[test]
    fn guest_link_messages_owner_exit_and_removal() {
        let (mut director, _messages) = owner_director();
        let room_id = director
            .session
            .as_ref()
            .unwrap()
            .room_link
            .room_id
            .clone();
        let (signal, _signal_rx) = SignalHandle::test_pair();
        let mut guest = ActiveSession::new_guest(
            1,
            room_link(),
            "Гость".to_owned(),
            "inst-guest".to_owned(),
        );
        guest.password_key = PASSWORD_KEY;
        guest.room_key = ROOM_KEY;
        guest.member_id = "guest-1".to_owned();
        guest.approver_id = OWNER_ID.to_owned();
        guest.owner_id = OWNER_ID.to_owned();
        guest.owner_nickname = "Владелец".to_owned();
        guest.phase = Phase::Connected;
        guest.signal = Some(signal);
        guest.known_names = BTreeMap::from([(OWNER_ID.to_owned(), "Владелец".to_owned())]);
        guest.members = vec![
            RosterEntry {
                id: OWNER_ID.to_owned(),
                nickname: "Владелец".to_owned(),
                is_owner: true,
            },
            RosterEntry {
                id: "guest-1".to_owned(),
                nickname: "Гость".to_owned(),
                is_owner: false,
            },
        ];
        let mut rx_owner = add_connected_peer(&mut guest, OWNER_ID, "inst-owner", "Владелец", "");
        director.session = Some(guest);

        let (owner_frame, _) =
            seal_chat_frame(&room_id, OWNER_ID, 1, "здравствуйте", &ROOM_KEY, None).unwrap();
        {
            let session = director.session.as_mut().unwrap();
            assert!(matches!(
                session_on_link_message(session, OWNER_ID, &link_chat_bytes(&owner_frame)),
                LinkOutcome::Continue
            ));
            assert_eq!(session.messages.len(), 1);
            assert_eq!(session.messages[0].text, "здравствуйте");
            assert_eq!(session.messages[0].nickname, "Владелец");
            assert!(!session.messages[0].mine);
        }
        expect_receipt(&mut rx_owner, "owner-1:1", false);

        // Frames claiming our own sender id are ignored.
        let (own_frame, _) =
            seal_chat_frame(&room_id, "guest-1", 2, "своё", &ROOM_KEY, None).unwrap();
        {
            let session = director.session.as_mut().unwrap();
            let _ = session_on_link_message(session, OWNER_ID, &link_chat_bytes(&own_frame));
            assert_eq!(session.messages.len(), 1);
        }

        // Frames from another room cannot be decrypted.
        let (foreign_frame, _) =
            seal_chat_frame(&"f".repeat(32), OWNER_ID, 3, "чужое", &ROOM_KEY, None).unwrap();
        {
            let session = director.session.as_mut().unwrap();
            let _ = session_on_link_message(session, OWNER_ID, &link_chat_bytes(&foreign_frame));
            assert_eq!(session.messages.len(), 1);
        }

        // The owner leaving is just a peer leaving: the room stays connected
        // and ownerless, no ownership is transferred.
        let bye = serde_json::to_vec(&LinkMessage::Bye {
            v: PROTOCOL_VERSION,
            reason: "Владелец вышел из комнаты — она продолжает работать".to_owned(),
        })
        .unwrap();
        {
            let session = director.session.as_mut().unwrap();
            assert!(matches!(
                session_on_link_message(session, OWNER_ID, &bye),
                LinkOutcome::Continue
            ));
            assert_eq!(session.phase, Phase::Connected);
            assert!(!session.has_owner());
            assert!(session.owner_id.is_empty());
            assert!(!session.members.iter().any(|entry| entry.is_owner));
            assert!(!session.peer_links.contains_key(OWNER_ID));
        }
        assert!(matches!(rx_owner.try_recv(), Ok(LinkCommand::Shutdown)));

        // An explicit removal by the owner/admin ends the session.
        let removed = serde_json::to_vec(&LinkMessage::Removed {
            v: PROTOCOL_VERSION,
            reason: "Владелец удалил комнату".to_owned(),
        })
        .unwrap();
        {
            let session = director.session.as_mut().unwrap();
            match session_on_link_message(session, "some-peer", &removed) {
                LinkOutcome::End(reason) => assert_eq!(reason, "Владелец удалил комнату"),
                _ => panic!("Removed must end the session"),
            }
        }

        // A sealed JoinRejected received while waiting for approval fails the
        // session with the host's reason.
        let mut waiting = ActiveSession::new_guest(
            2,
            room_link(),
            "Гость".to_owned(),
            "inst-waiting".to_owned(),
        );
        waiting.password_key = PASSWORD_KEY;
        waiting.phase = Phase::WaitingApproval;
        director.session = Some(waiting);
        let blob = sealed(
            &SignalPayload::JoinRejected {
                v: PROTOCOL_VERSION,
                instance_id: "inst-waiting".to_owned(),
                reason: "Заявка отклонена".to_owned(),
            },
            &room_id,
        );
        director.on_signaling_custom_data(2, blob);
        let session = director.session.as_ref().unwrap();
        assert_eq!(session.phase, Phase::Failed);
        assert_eq!(session.error.as_deref(), Some("Заявка отклонена"));
    }

    #[test]
    fn ownerless_room_keeps_working_and_elects_a_host() {
        let mut guest_b = ActiveSession::new_guest(
            9,
            room_link(),
            "Боря".to_owned(),
            "inst-b".to_owned(),
        );
        guest_b.phase = Phase::Connected;
        guest_b.member_id = "guest-b".to_owned();
        guest_b.owner_id = OWNER_ID.to_owned();
        guest_b.owner_nickname = "Владелец".to_owned();
        guest_b.members = vec![
            RosterEntry {
                id: OWNER_ID.to_owned(),
                nickname: "Владелец".to_owned(),
                is_owner: true,
            },
            RosterEntry {
                id: "guest-a".to_owned(),
                nickname: "Аня".to_owned(),
                is_owner: false,
            },
            RosterEntry {
                id: "guest-b".to_owned(),
                nickname: "Боря".to_owned(),
                is_owner: false,
            },
        ];
        let (mut rx_owner, mut rx_a);
        {
            let (state, rx) = fake_peer("inst-owner", "");
            guest_b.peer_links.insert(OWNER_ID.to_owned(), state);
            rx_owner = rx;
            let (state, rx) = fake_peer("inst-a", "");
            guest_b.peer_links.insert("guest-a".to_owned(), state);
            rx_a = rx;
        }
        // The owner leaves: the remaining peers exchange a roster without an
        // owner. Nobody is promoted to owner, and the room keeps working.
        apply_room_state(
            &mut guest_b,
            vec![
                RosterEntry {
                    id: "guest-a".to_owned(),
                    nickname: "Аня".to_owned(),
                    is_owner: false,
                },
                RosterEntry {
                    id: "guest-b".to_owned(),
                    nickname: "Боря".to_owned(),
                    is_owner: false,
                },
            ],
            vec!["guest-b".to_owned()],
            String::new(),
            Vec::new(),
            Vec::new(),
            BTreeMap::new(),
            BTreeMap::new(),
            BTreeMap::new(),
            Vec::new(),
        );
        assert_eq!(guest_b.phase, Phase::Connected);
        assert!(!guest_b.has_owner());
        assert!(!guest_b.members.iter().any(|entry| entry.is_owner));
        assert!(!guest_b.peer_links.contains_key(OWNER_ID));
        assert!(matches!(
            rx_owner.try_recv(),
            Ok(LinkCommand::Shutdown)
        ));
        assert!(guest_b.peer_links.contains_key("guest-a"));
        assert!(rx_a.try_recv().is_err());
        // Admin guest-b is elected host even though guest-a has a smaller
        // member id.
        assert!(guest_b.is_approver());

        let mut guest_a = ActiveSession::new_guest(
            10,
            room_link(),
            "Аня".to_owned(),
            "inst-a".to_owned(),
        );
        guest_a.phase = Phase::Connected;
        guest_a.member_id = "guest-a".to_owned();
        guest_a.members = guest_b.members.clone();
        guest_a.admins = vec!["guest-b".to_owned()];
        {
            let (state, _) = fake_peer("inst-b", "");
            guest_a.peer_links.insert("guest-b".to_owned(), state);
        }
        assert!(!guest_a.is_approver());
        // Without admins the smallest member id handles requests, so exactly
        // one member stays the admission host.
        guest_a.admins.clear();
        guest_b.admins.clear();
        assert!(guest_a.is_approver());
        assert!(!guest_b.is_approver());
    }

    #[test]
    fn manual_transfer_owner_switches_roles_without_new_hub() {
        let (mut director, _messages) = owner_director();
        let mut rx_guest;
        {
            let session = director.session.as_mut().unwrap();
            rx_guest = add_connected_peer(session, "guest-a", "inst-a", "Аня", "");
        }
        director
            .handle_room_action("transfer_owner", "guest-a", false)
            .unwrap();
        {
            let session = director.session.as_ref().unwrap();
            assert_eq!(session.role, Role::Guest);
            assert_eq!(session.owner_id, "guest-a");
            assert_eq!(session.owner_nickname, "Аня");
            assert!(
                session
                    .members
                    .iter()
                    .find(|entry| entry.id == "guest-a")
                    .unwrap()
                    .is_owner
            );
            assert!(
                !session
                    .members
                    .iter()
                    .find(|entry| entry.id == OWNER_ID)
                    .unwrap()
                    .is_owner
            );
        }
        let msg = match rx_guest.try_recv() {
            Ok(LinkCommand::Send(bytes)) => serde_json::from_slice::<LinkMessage>(&bytes).unwrap(),
            _ => panic!("new owner must receive OwnerChanged"),
        };
        match msg {
            LinkMessage::OwnerChanged {
                owner_id,
                owner_nickname,
                ..
            } => {
                assert_eq!(owner_id, "guest-a");
                assert_eq!(owner_nickname, "Аня");
            }
            _ => panic!("expected OwnerChanged"),
        }

        // The chosen participant becomes the new owner upon receiving it.
        let mut guest = ActiveSession::new_guest(
            5,
            room_link(),
            "Аня".to_owned(),
            "inst-a".to_owned(),
        );
        guest.password_key = PASSWORD_KEY;
        guest.room_key = ROOM_KEY;
        guest.member_id = "guest-a".to_owned();
        guest.owner_id = OWNER_ID.to_owned();
        guest.phase = Phase::Connected;
        guest.members = vec![
            RosterEntry {
                id: OWNER_ID.to_owned(),
                nickname: "Владелец".to_owned(),
                is_owner: true,
            },
            RosterEntry {
                id: "guest-a".to_owned(),
                nickname: "Аня".to_owned(),
                is_owner: false,
            },
        ];
        let bytes = serde_json::to_vec(&LinkMessage::OwnerChanged {
            v: PROTOCOL_VERSION,
            owner_id: "guest-a".to_owned(),
            owner_nickname: "Аня".to_owned(),
        })
        .unwrap();
        assert!(matches!(
            session_on_link_message(&mut guest, OWNER_ID, &bytes),
            LinkOutcome::Continue
        ));
        assert_eq!(guest.role, Role::Owner);
        assert_eq!(guest.owner_id, "guest-a");
        assert!(guest.is_approver());
    }

    #[test]
    fn replies_typing_and_receipts_flow_through_mesh() {
        let (mut director, _messages) = owner_director();
        let (mut rx_a, room_id);
        {
            let session = director.session.as_mut().unwrap();
            room_id = session.room_link.room_id.clone();
            rx_a = add_connected_peer(session, "guest-a", "inst-a", "Аня", "");
        }

        // Incoming message: delivered receipt goes back to the sender, and
        // mark_read sends a read receipt.
        let (frame, _) =
            seal_chat_frame(&room_id, "guest-a", 1, "привет", &ROOM_KEY, None).unwrap();
        {
            let session = director.session.as_mut().unwrap();
            let _ = session_on_link_message(session, "guest-a", &link_chat_bytes(&frame));
        }
        expect_receipt(&mut rx_a, "guest-a:1", false);
        director
            .handle_room_action("mark_read", "", false)
            .unwrap();
        expect_receipt(&mut rx_a, "guest-a:1", true);
        // Repeating mark_read does not send the same receipt twice.
        director
            .handle_room_action("mark_read", "", false)
            .unwrap();
        assert!(rx_a.try_recv().is_err());

        // Typing indicator from the peer appears in the snapshot.
        let typing = serde_json::to_vec(&LinkMessage::Typing {
            v: PROTOCOL_VERSION,
            typing: true,
        })
        .unwrap();
        {
            let session = director.session.as_mut().unwrap();
            let _ = session_on_link_message(session, "guest-a", &typing);
            assert!(session.typing.contains_key("guest-a"));
        }
        // Stop typing clears it.
        let stop = serde_json::to_vec(&LinkMessage::Typing {
            v: PROTOCOL_VERSION,
            typing: false,
        })
        .unwrap();
        {
            let session = director.session.as_mut().unwrap();
            let _ = session_on_link_message(session, "guest-a", &stop);
            assert!(!session.typing.contains_key("guest-a"));
        }
        // Our own typing action is sent directly to peers.
        director
            .handle_room_action("typing", "", true)
            .unwrap();
        match rx_a.try_recv() {
            Ok(LinkCommand::Send(bytes)) => match serde_json::from_slice::<LinkMessage>(&bytes)
                .unwrap()
            {
                LinkMessage::Typing { typing, .. } => assert!(typing),
                other => panic!("expected typing, got {other:?}"),
            },
            _ => panic!("typing must be sent to the peer"),
        }

        // Reply to the received message: the sealed frame carries the quoted
        // message and the local UI message shows the reply.
        director
            .handle_room_action("reply", "guest-a:1", false)
            .unwrap();
        director.send_text("ответ").unwrap();
        let bytes = match rx_a.try_recv() {
            Ok(LinkCommand::Send(bytes)) => bytes,
            _ => panic!("reply must be broadcast"),
        };
        let frame = match serde_json::from_slice::<LinkMessage>(&bytes).unwrap() {
            LinkMessage::Chat { frame, .. } => frame,
            other => panic!("expected chat, got {other:?}"),
        };
        let decoded = decode_chat_frame(&room_id, &ROOM_KEY, &frame).unwrap();
        assert_eq!(decoded.text, "ответ");
        let reply = decoded.reply.expect("reply payload present");
        assert_eq!(reply.sender_id, "guest-a");
        assert_eq!(reply.preview, "привет");
        let session = director.session.as_ref().unwrap();
        let own = session.messages.last().unwrap();
        assert!(own.mine);
        assert_eq!(own.text, "ответ");
        let ui_reply = own.reply.as_ref().expect("UI reply present");
        assert_eq!(ui_reply.nickname, "Аня");
        assert_eq!(ui_reply.preview, "привет");
        assert!(session.reply_draft.is_none());
    }

    #[test]
    fn profile_action_updates_nickname_and_avatar_and_broadcasts_roster() {
        let (mut director, _messages) = owner_director();
        let mut rx_a;
        {
            let session = director.session.as_mut().unwrap();
            rx_a = add_connected_peer(session, "guest-a", "inst-a", "Аня", "");
        }
        let payload = serde_json::json!({
            "nickname": "Алексей",
            "avatar": "QUJD",
        })
        .to_string();
        director
            .handle_room_action("profile", &payload, false)
            .unwrap();
        {
            let session = director.session.as_ref().unwrap();
            assert_eq!(session.nickname, "Алексей");
            assert_eq!(
                session.known_names.get(OWNER_ID).map(String::as_str),
                Some("Алексей")
            );
            assert_eq!(session.avatars.get(OWNER_ID).map(String::as_str), Some("QUJD"));
        }
        let bytes = match rx_a.try_recv() {
            Ok(LinkCommand::Send(bytes)) => bytes,
            _ => panic!("profile update must be broadcast as a roster"),
        };
        match serde_json::from_slice::<LinkMessage>(&bytes).unwrap() {
            LinkMessage::Roster { avatars, roster, .. } => {
                assert_eq!(avatars.get(OWNER_ID).map(String::as_str), Some("QUJD"));
                assert!(roster.iter().any(|entry| entry.nickname == "Алексей"));
            }
            other => panic!("expected roster, got {other:?}"),
        }
    }

    #[test]
    fn fast_frame_delivers_text_immediately_and_link_duplicate_is_skipped() {
        let (mut director, _messages) = owner_director();
        let (mut rx_a, room_id);
        {
            let session = director.session.as_mut().unwrap();
            room_id = session.room_link.room_id.clone();
            rx_a = add_connected_peer(session, "guest-a", "inst-a", "Аня", "");
        }
        let (frame, _) =
            seal_chat_frame(&room_id, "guest-a", 1, "быстро", &ROOM_KEY, None).unwrap();
        director.on_fast_frame(PROTOCOL_VERSION, "guest-a".to_owned(), frame.clone());
        {
            let session = director.session.as_ref().unwrap();
            assert_eq!(session.messages.len(), 1);
            assert_eq!(session.messages[0].text, "быстро");
        }
        expect_receipt(&mut rx_a, "guest-a:1", false);
        // The reliable link later delivers the same frame; it must not duplicate.
        {
            let session = director.session.as_mut().unwrap();
            let _ = session_on_link_message(session, "guest-a", &link_chat_bytes(&frame));
            assert_eq!(session.messages.len(), 1);
        }
        // Text sent by us goes to the link and to the signaling fast path.
        let (signal, mut signal_rx) = SignalHandle::test_pair();
        director.session.as_mut().unwrap().signal = Some(signal);
        director.send_text("ответ").unwrap();
        let fast_blob = signal_rx.blocking_recv().expect("fast frame sent");
        let payload: SignalPayload = serde_json::from_slice(
            &open_signal(&PASSWORD_KEY, &room_id, &fast_blob).unwrap(),
        )
        .unwrap();
        match payload {
            SignalPayload::FastFrame { from_id, frame, .. } => {
                assert_eq!(from_id, OWNER_ID);
                let decoded = decode_chat_frame(&room_id, &ROOM_KEY, &frame).unwrap();
                assert_eq!(decoded.text, "ответ");
            }
            other => panic!("expected fast frame, got {other:?}"),
        }
        let _ = rx_a.try_recv();
    }

    #[test]
    fn edit_message_updates_author_only_and_syncs_via_fast_path() {
        let (mut director, _messages) = owner_director();
        let (mut rx_a, room_id);
        {
            let session = director.session.as_mut().unwrap();
            room_id = session.room_link.room_id.clone();
            rx_a = add_connected_peer(session, "guest-a", "inst-a", "Аня", "");
        }
        director.send_text("старое").unwrap();
        let own_id = director.session.as_ref().unwrap().messages[0].id.clone();
        let _ = rx_a.try_recv(); // original message broadcast
        let payload = serde_json::json!({"id": own_id, "text": "новое"}).to_string();
        director
            .handle_room_action("edit_message", &payload, false)
            .unwrap();
        {
            let session = director.session.as_ref().unwrap();
            assert_eq!(session.messages[0].text, "новое");
            assert!(session.messages[0].edited);
        }
        let bytes = match rx_a.try_recv() {
            Ok(LinkCommand::Send(bytes)) => bytes,
            _ => panic!("edit must be broadcast"),
        };
        let frame = match serde_json::from_slice::<LinkMessage>(&bytes).unwrap() {
            LinkMessage::Chat { frame, .. } => frame,
            other => panic!("expected chat, got {other:?}"),
        };
        let decoded = decode_chat_frame(&room_id, &ROOM_KEY, &frame).unwrap();
        assert!(decoded.text.is_empty());
        let edit = decoded.edit.expect("edit payload");
        assert_eq!(edit.id, own_id);
        assert_eq!(edit.text, "новое");

        // Incoming message from a guest, then its author edits it via the fast path.
        let (incoming, _) =
            seal_chat_frame(&room_id, "guest-a", 1, "до правки", &ROOM_KEY, None).unwrap();
        director.on_fast_frame(PROTOCOL_VERSION, "guest-a".to_owned(), incoming);
        let guest_id = director
            .session
            .as_ref()
            .unwrap()
            .messages
            .last()
            .unwrap()
            .id
            .clone();
        let edit_payload = ChatPayload {
            text: String::new(),
            sent_at_ms: 1,
            attachment: None,
            attachment_cancel: None,
            deleted_ids: Vec::new(),
            reply: None,
            edit: Some(ChatEdit {
                id: guest_id.clone(),
                text: "после правки".to_owned(),
            }),
        };
        let json = serde_json::to_vec(&edit_payload).unwrap();
        let sealed =
            crate::rooms::frames::seal(&room_id, "guest-a", 2, &json, &ROOM_KEY).unwrap();
        let edit_frame = encode_b64(&sealed);
        director.on_fast_frame(PROTOCOL_VERSION, "guest-a".to_owned(), edit_frame.clone());
        {
            let session = director.session.as_ref().unwrap();
            let message = session
                .messages
                .iter()
                .find(|message| message.id == guest_id)
                .unwrap();
            assert_eq!(message.text, "после правки");
            assert!(message.edited);
        }
        // The reliable link copy is skipped and the owner cannot edit a foreign message.
        {
            let session = director.session.as_mut().unwrap();
            let before = session.messages.len();
            let _ = session_on_link_message(session, "guest-a", &link_chat_bytes(&edit_frame));
            assert_eq!(session.messages.len(), before);
        }
        let payload = serde_json::json!({"id": guest_id, "text": "чужое"}).to_string();
        assert!(
            director
                .handle_room_action("edit_message", &payload, false)
                .is_err()
        );
        // A forged edit from a different participant is rejected.
        let forged = ChatEdit {
            id: guest_id.clone(),
            text: "подделка".to_owned(),
        };
        let session = director.session.as_mut().unwrap();
        assert!(!apply_edit(
            &mut session.messages,
            &session.deleted_ids,
            "guest-b",
            &forged
        ));
        assert_eq!(
            session
                .messages
                .iter()
                .find(|message| message.id == guest_id)
                .unwrap()
                .text,
            "после правки"
        );
    }

    #[test]
    fn poll_initializes_service_outside_tokio_runtime() {
        let raw = ChatService::global().poll(0);
        let value: serde_json::Value =
            serde_json::from_str(&raw).expect("initial poll returns snapshot JSON");
        assert_eq!(value["phase"], "idle");
        assert!(value["revision"].as_u64().unwrap() >= 1);

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            ChatService::global()
                .disconnect()
                .await
                .expect("director responds to disconnect");
        });
        let again = ChatService::global().poll(0);
        let value: serde_json::Value = serde_json::from_str(&again).unwrap();
        assert_eq!(value["phase"], "idle");
    }
}
