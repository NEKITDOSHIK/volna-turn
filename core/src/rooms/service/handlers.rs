// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
//! Director actor message handlers (commands from the frontend and events
//! from background tasks). Everything here is synchronous and short: I/O and
//! waiting happen in the tasks.

use super::*;
use crate::rooms::crypto::{decode_b64, decode_hex_32, link_keys_for_guest, open_signal, random_bytes, random_hex};
use crate::rooms::events::{ApprovedReady, GuestConnected, GuestPrepared, LINK_OWNER_ID, OwnerPrepared};
use crate::rooms::protocol::{approval_aad, LinkMessage, SignalPayload, RosterEntry, PROTOCOL_VERSION};
use crate::rooms::store::Role;
use crate::rooms::tasks::{
    reconnect_signaling_job, run_approve, run_connect_guest, run_guest_hub_allocate,
    run_guest_hub_connect, run_hub_accept, run_prepare_guest, run_prepare_owner, ApproveJob,
    GuestConnectJob, GuestJob, HubAcceptJob, OwnerJob,
};

const MAX_INSTANCE_ID_LEN: usize = 96;
/// Pending join requests not refreshed by a repeated `JoinRequest` for this
/// long are dropped (a waiting guest repeats every 3 seconds).
const PENDING_TTL_MS: u64 = 60_000;

enum GuestOutcome {
    Continue,
    End(String),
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
                            existing_file = Some(store.data);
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
                member_key: String::new(),
                nickname_owners: BTreeMap::new(),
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
            },
            self.tx.clone(),
        ));
        Ok(())
    }

    fn approve(&mut self, instance_id: &str) -> Result<(), String> {
        let Some(session) = self.session.as_mut() else {
            return Err("Нет активной комнаты".to_owned());
        };
        if session.role != Role::Owner || session.phase != Phase::Connected {
            return Err("Одобрять заявки может только владелец подключённой комнаты".to_owned());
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
            owner_id: session.owner_id.clone(),
            owner_instance_id: session.owner_instance_id.clone(),
            owner_nickname: session.owner_nickname.clone(),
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
        if session.role != Role::Owner {
            return Err("Отклонять заявки может только владелец комнаты".to_owned());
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
                reason: "Владелец отклонил заявку".to_owned(),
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
        let sequence = session.next_seq;
        let (frame, sent_at_ms) = seal_chat_frame(
            &session.room_link.room_id,
            &session.member_id,
            sequence,
            &text,
            &session.room_key,
        )
        .map_err(err_text)?;

        match session.role {
            Role::Owner => {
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
                    status: Some("sent".to_owned()),
                });
                persist_session_store(session);
                let message = LinkMessage::Chat {
                    v: PROTOCOL_VERSION,
                    frame,
                };
                for state in session.guest_links.values() {
                    let _ = send_link_message(&state.link, &message);
                }
            }
            Role::Guest => {
                let bytes = serde_json::to_vec(&LinkMessage::Chat {
                    v: PROTOCOL_VERSION,
                    frame: frame.clone(),
                })
                .map_err(|error| error.to_string())?;
                let Some(link) = session.link_handle.as_ref() else {
                    return Err("Соединение с владельцем ещё не установлено".to_owned());
                };
                link.send(bytes).map_err(err_text)?;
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
                    status: Some("sent".to_owned()),
                });
                persist_session_store(session);
            }
        }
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
        let (generation, upload_id, total_chunks) = {
            let Some(session) = self.session.as_mut() else {
                return Err("Нет активной комнаты".to_owned());
            };
            if session.phase != Phase::Connected {
                return Err("Комната ещё не подключена".to_owned());
            }
            if session.role == Role::Guest && session.link_handle.is_none() {
                return Err("Соединение с владельцем ещё не установлено".to_owned());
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
                status: Some("sending".to_owned()),
            });
            (session.generation, meta.id.clone(), meta.chunk_count)
        };
        let tx = self.tx.clone();
        let task_meta = meta.clone();
        let task_upload_id = upload_id.clone();
        let handle = tokio::spawn(async move {
            let mut index = 0u32;
            for raw in data.chunks(CHUNK_RAW_BYTES) {
                let chunk = AttachmentChunk {
                    id: task_meta.id.clone(),
                    kind: task_meta.kind.clone(),
                    name: task_meta.name.clone(),
                    mime: task_meta.mime.clone(),
                    size: task_meta.size,
                    chunk_index: index,
                    chunk_count: task_meta.chunk_count,
                    duration_ms: task_meta.duration_ms,
                    data: encode_b64(raw),
                };
                if tx
                    .send(Message::Event(Event::UploadChunk {
                        generation,
                        upload_id: task_upload_id.clone(),
                        chunk,
                        sent_at_ms,
                    }))
                    .is_err()
                {
                    return;
                }
                index += 1;
                if index < total_chunks {
                    // Gentle pacing keeps the link buffers bounded and gives
                    // the user a real progress/cancel window for large files.
                    tokio::time::sleep(Duration::from_millis(18)).await;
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
        let payload = ChatPayload {
            text: String::new(),
            sent_at_ms,
            attachment: Some(chunk.clone()),
            attachment_cancel: None,
            deleted_ids: Vec::new(),
        };
        let Ok(json) = serde_json::to_vec(&payload) else {
            return;
        };
        let Ok(frame) =
            crate::rooms::frames::seal(&room_id, &sender_id, sequence, &json, &room_key)
        else {
            return;
        };
        let frame_b64 = encode_b64(&frame);
        session.next_seq = sequence.wrapping_add(1);
        let decoded = DecodedChat {
            sender_id: sender_id.clone(),
            sequence,
            text: String::new(),
            sent_at_ms,
            attachment: Some(chunk),
            attachment_cancel: None,
            deleted_ids: Vec::new(),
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
        let _ = broadcast_chat_frame(session, &frame_b64, None);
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
                }) {
                    message.status = Some("sent".to_owned());
                }
                persist_session_store(session);
            }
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
        };
        let outcome = ingest_decoded_frame(session, &frame_b64, decoded, true);
        if outcome.accepted() {
            let _ = broadcast_chat_frame(session, &frame_b64, None);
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
                match session.role {
                    Role::Owner => owner_remove_member(session, target, flag),
                    Role::Guest => {
                        if !session.admins.iter().any(|id| id == &session.member_id) {
                            return Err("Удалять участников могут только владелец и админы".to_owned());
                        }
                        if target == session.member_id || target == session.owner_id || target.is_empty() {
                            return Err("Этого участника нельзя удалить".to_owned());
                        }
                        let bytes = serde_json::to_vec(&LinkMessage::AdminAction {
                            v: PROTOCOL_VERSION,
                            action: crate::rooms::protocol::AdminAction::RemoveMember {
                                member_id: target.to_owned(),
                                ban: flag,
                            },
                        })
                        .map_err(|error| error.to_string())?;
                        let Some(link) = session.link_handle.as_ref() else {
                            return Err("Соединение с владельцем ещё не установлено".to_owned());
                        };
                        link.send(bytes).map_err(err_text)
                    }
                }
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
                if !session.guest_links.contains_key(target) {
                    return Err("Участник уже не в комнате".to_owned());
                }
                session.admins.retain(|id| id != target);
                if flag {
                    session.admins.push(target.to_owned());
                }
                if let Some(store) = session.store.as_mut() {
                    store.data.admins = session.admins.clone();
                }
                broadcast_roster(session);
                persist_session_store(session);
                Ok(())
            }
            "delete_message" => self.delete_message(target),
            "delete_room" => self.delete_room(),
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
        let is_owner = session.role == Role::Owner;
        let is_admin = session.admins.iter().any(|id| id == &session.member_id);
        if !is_owner && !is_admin && sender_id != session.member_id {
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
        };
        let outcome = ingest_decoded_frame(session, &frame_b64, decoded, true);
        if outcome.accepted() {
            let _ = broadcast_chat_frame(session, &frame_b64, None);
            persist_session_store(session);
        }
        Ok(())
    }

    fn delete_room(&mut self) -> Result<(), String> {
        let Some(session) = self.session.as_ref() else {
            return Err("Нет активной комнаты".to_owned());
        };
        if session.role != Role::Owner {
            return Err("Удалить комнату может только владелец".to_owned());
        }
        let room_id = session.room_link.room_id.clone();
        for (_, handle) in self.uploads.drain() {
            handle.abort();
        }
        let Some(session) = self.session.take() else {
            return Ok(());
        };
        if session.phase == Phase::Connected {
            let bye = bye_bytes("Владелец удалил комнату");
            for state in session.guest_links.values() {
                state.link.send_then_close(bye.clone());
            }
        }
        drop(session);
        if !room_id.is_empty() {
            delete_room_dir(&room_id).map_err(err_text)?;
        }
        Ok(())
    }

    fn transfer_owner(&mut self, target: &str) -> Result<(), String> {
        let Some(session) = self.session.as_ref() else {
            return Err("Нет активной комнаты".to_owned());
        };
        if session.role != Role::Owner || session.phase != Phase::Connected {
            return Err("Передать комнату может только владелец".to_owned());
        }
        if target.is_empty() || target == session.member_id {
            return Err("Нельзя передать комнату самому себе".to_owned());
        }
        if !session.guest_links.contains_key(target) {
            return Err("Участник уже не в комнате".to_owned());
        }
        self.finish_owner_exit(Some(target))
    }

    /// Owner leaves: hand the hub over to an admin/guest (if anyone is in the
    /// room) so the room keeps working without the owner, wipe local history
    /// and turn this device's saved room into a guest entry for later return.
    fn finish_owner_exit(&mut self, preferred: Option<&str>) -> Result<(), String> {
        for (_, handle) in self.uploads.drain() {
            handle.abort();
        }
        let Some(mut session) = self.session.take() else {
            return Ok(());
        };
        if session.role != Role::Owner {
            self.session = Some(session);
            return Err("Передать комнату может только владелец".to_owned());
        }
        let mut transferred = false;
        if session.phase == Phase::Connected && !session.guest_links.is_empty() {
            let successor = preferred
                .filter(|id| session.guest_links.contains_key(*id))
                .map(str::to_owned)
                .or_else(|| preferred.map(|_| String::new()))
                .or_else(|| {
                    session
                        .guest_links
                        .keys()
                        .filter(|id| session.admins.contains(id))
                        .min()
                        .cloned()
                })
                .or_else(|| session.guest_links.keys().min().cloned());
            if let Some(successor) = successor
                && !successor.is_empty()
                && start_owner_transfer(&mut session, &successor).is_ok()
            {
                transferred = true;
                let old_owner_id = session.member_id.clone();
                if let Some(store) = session.store.as_mut() {
                    store.data.role = Role::Guest;
                    store.data.member_key = old_owner_id.clone();
                    store.data.member_id = old_owner_id.clone();
                    if !store.data.own_ids.iter().any(|id| id == &old_owner_id) {
                        store.data.own_ids.push(old_owner_id.clone());
                    }
                    store.data.nickname = session.nickname.clone();
                    store.data.history.clear();
                }
                wipe_media_dir(&session.room_link.room_id);
                if session.store_persisted {
                    let _ = persist_session_store(&mut session);
                }
            }
        }
        if !transferred {
            wipe_local_history(&mut session);
            if session.store_persisted {
                let _ = persist_session_store(&mut session);
            }
        }
        drop(session);
        Ok(())
    }

    fn disconnect(&mut self) -> Result<(), String> {
        let Some(is_owner) = self.session.as_ref().map(|session| session.role == Role::Owner) else {
            return Ok(());
        };
        if is_owner {
            return self.finish_owner_exit(None);
        }
        for (_, handle) in self.uploads.drain() {
            handle.abort();
        }
        let Some(mut session) = self.session.take() else {
            return Ok(());
        };
        if session.phase == Phase::Connected
            && let Some(link) = &session.link_handle
        {
            link.send_then_close(bye_bytes("Участник вышел из комнаты"));
        }
        // Tell the owner via VK signaling so pending requests and
        // approved-but-not-yet-connected members are cleaned up immediately.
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
        let Some(session) = self.session.as_mut() else {
            return;
        };
        match (session.role, session.phase) {
            (Role::Guest, Phase::WaitingApproval) => {
                // Repeat the sealed JoinRequest until the owner answers:
                // either side's first custom-data may be lost or sent before
                // the other side finished connecting to VK signaling.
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
            }
            (Role::Owner, Phase::Connected) => {
                // Drop requests from guests that stopped repeating them
                // (closed the app without sending Leave).
                let now = unix_ms();
                let before = session.pending.len();
                session
                    .pending
                    .retain(|request| now.saturating_sub(request.last_seen_ms) < PENDING_TTL_MS);
                if session.pending.len() != before {
                    self.publish_ui();
                }
            }
            _ => {}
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
            } => self.on_upload_chunk(generation, upload_id, chunk, sent_at_ms),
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
            Event::HubAllocated { generation, result } => {
                self.on_hub_allocated(generation, result)
            }
            Event::HubLinkReady {
                generation,
                guest_id,
                instance_id,
                nickname,
                link,
                owner_relay_addr,
                guest_relay_addr,
            } => self.on_hub_link_ready(
                generation,
                guest_id,
                instance_id,
                nickname,
                link,
                owner_relay_addr,
                guest_relay_addr,
            ),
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
                session.nickname_owners = session
                    .store
                    .as_ref()
                    .map(|store| store.data.nickname_owners.clone())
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
                session.room_link = prepared.link;
                session.password_key = prepared.password_key;
                session.signal = Some(prepared.signal);
                session.call = Some(prepared.call.clone());
                session.signaling_reconnecting = false;
                session.turn = Some(prepared.call.turn);
                session.store = Some(prepared.store);
                session.guest_net = Some(GuestPendingNet {
                    allocation: prepared.allocation,
                    keys: prepared.keys,
                    request_blob: prepared.request_blob,
                    last_sent: Instant::now(),
                });
                session.phase = Phase::WaitingApproval;
                session.status = Some("Заявка отправлена. Ожидание подтверждения владельца…".to_owned());
                session.error = None;
            }
            Err(reason) => {
                fail_session(session, format!("Не удалось подключиться к комнате: {reason}"));
            }
        }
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
                session.link_handle = Some(connected.link);
                if was_connecting {
                    session.status =
                        Some("Соединение с владельцем установлено, загрузка истории…".to_owned());
                }
            }
            Err(reason) => {
                if session.phase == Phase::Connecting {
                    fail_session(session, format!("Не удалось подключиться к владельцу: {reason}"));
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
        if session.generation != generation
            || session.role != Role::Owner
            || session.phase != Phase::Connected
        {
            return;
        }
        let guest_id = ready.guest_id;
        if session.guest_links.contains_key(&guest_id) {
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
        session.guest_links.insert(
            guest_id.clone(),
            GuestLinkState {
                instance_id: ready.instance_id,
                relay_addr: ready.guest_relay_addr,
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
        session.members.push(RosterEntry {
            id: guest_id.clone(),
            nickname,
            is_owner: false,
        });

        let welcome = LinkMessage::Welcome {
            v: PROTOCOL_VERSION,
            room_id: session.room_link.room_id.clone(),
            you_id: guest_id.clone(),
            owner_id: session.owner_id.clone(),
            owner_nickname: session.owner_nickname.clone(),
            roster: session.members.clone(),
            known_names: session.known_names.clone(),
            admins: session.admins.clone(),
        };
        let history = session
            .store
            .as_ref()
            .map(|store| store.data.history.clone())
            .unwrap_or_default();
        if let Some(state) = session.guest_links.get(&guest_id) {
            let _ = send_link_message(&state.link, &welcome);
            send_history(&state.link, history);
        }
        let roster_message = LinkMessage::Roster {
            v: PROTOCOL_VERSION,
            roster: session.members.clone(),
            admins: session.admins.clone(),
        };
        for state in session.guest_links.values() {
            let _ = send_link_message(&state.link, &roster_message);
        }
        session.status = None;
        persist_session_store(session);
    }

    fn on_approve_failed(&mut self, generation: u64, _instance_id: String, reason: String) {
        let Some(session) = self.session.as_mut() else {
            return;
        };
        if session.generation != generation
            || session.role != Role::Owner
            || session.phase != Phase::Connected
        {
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
            OwnerJoin(SignalPayload),
            OwnerLeave(String),
            OwnerHubJoin(SignalPayload),
            GuestApproved(SignalPayload),
            GuestRejected { instance_id: String, reason: String },
            GuestHubOffer(SignalPayload),
            GuestHubReady(SignalPayload),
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
                (Role::Guest, Phase::Connected) | (Role::Guest, Phase::Connecting) => true,
                _ => false,
            };
            if !usable {
                return;
            }
            let payload = open_signal(&session.password_key, &session.room_link.room_id, &blob)
                .ok()
                .and_then(|plain| serde_json::from_slice::<SignalPayload>(&plain).ok());
            match (session.role, payload) {
                (Role::Owner, Some(payload @ SignalPayload::JoinRequest { .. })) => {
                    Parsed::OwnerJoin(payload)
                }
                (Role::Owner, Some(SignalPayload::Leave { instance_id, .. })) => {
                    Parsed::OwnerLeave(instance_id)
                }
                (Role::Owner, Some(payload @ SignalPayload::HubJoin { .. })) => {
                    Parsed::OwnerHubJoin(payload)
                }
                (Role::Guest, Some(payload @ SignalPayload::JoinApproved { .. }))
                    if session.phase == Phase::WaitingApproval =>
                {
                    Parsed::GuestApproved(payload)
                }
                (
                    Role::Guest,
                    Some(SignalPayload::JoinRejected {
                        instance_id,
                        reason,
                        ..
                    }),
                ) if session.phase == Phase::WaitingApproval => Parsed::GuestRejected {
                    instance_id,
                    reason,
                },
                (Role::Guest, Some(payload @ SignalPayload::HubOffer { .. })) => {
                    Parsed::GuestHubOffer(payload)
                }
                (Role::Guest, Some(payload @ SignalPayload::HubReady { .. })) => {
                    Parsed::GuestHubReady(payload)
                }
                _ => Parsed::None,
            }
        };

        match parsed {
            Parsed::None => {}
            Parsed::OwnerJoin(payload) => {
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
                    self.owner_join_request(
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
            Parsed::OwnerLeave(instance_id) => self.owner_leave(&instance_id),
            Parsed::OwnerHubJoin(payload) => {
                if let SignalPayload::HubJoin {
                    v,
                    guest_id,
                    instance_id,
                    nickname,
                    relay_addr,
                } = payload
                {
                    self.owner_accept_hub_join(v, guest_id, instance_id, nickname, relay_addr);
                }
            }
            Parsed::GuestHubOffer(payload) => {
                if let SignalPayload::HubOffer {
                    v,
                    owner_id,
                    owner_nickname,
                    owner_instance_id,
                } = payload
                {
                    self.guest_migrate_to_hub(v, owner_id, owner_nickname, owner_instance_id);
                }
            }
            Parsed::GuestHubReady(payload) => {
                if let SignalPayload::HubReady {
                    v,
                    guest_id,
                    owner_relay_addr,
                } = payload
                {
                    self.guest_hub_ready(v, guest_id, owner_relay_addr);
                }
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
                if session.role == Role::Owner {
                    session.pending.clear();
                }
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
                        if session.role == Role::Owner {
                            if session.claim_started_at_ms == 0 {
                                session.claim_started_at_ms = unix_ms();
                            }
                            send_owner_claim(session, true);
                        }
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

    fn owner_accept_hub_join(
        &mut self,
        v: u8,
        guest_id: String,
        instance_id: String,
        nickname: String,
        relay_addr: String,
    ) {
        if v != PROTOCOL_VERSION || guest_id.is_empty() || instance_id.is_empty() {
            return;
        }
        let Ok(guest_relay_addr) = relay_addr.parse::<SocketAddr>() else {
            return;
        };
        if guest_relay_addr.port() == 0 || guest_relay_addr.ip().is_unspecified() {
            return;
        }
        let Ok(nickname) = normalize_nickname(&nickname) else {
            return;
        };
        let tx = self.tx.clone();
        let job = {
            let Some(session) = self.session.as_mut() else {
                return;
            };
            if session.role != Role::Owner || session.phase != Phase::Connected {
                return;
            }
            if session.guest_links.contains_key(&guest_id)
                || !session.members.iter().any(|member| member.id == guest_id)
            {
                return;
            }
            let Some(turn) = session.turn.clone() else {
                return;
            };
            let Some(signal) = session.signal.clone() else {
                return;
            };
            session
                .known_names
                .entry(guest_id.clone())
                .or_insert_with(|| nickname.clone());
            HubAcceptJob {
                generation: session.generation,
                guest_id,
                instance_id,
                nickname,
                guest_relay_addr,
                room_id: session.room_link.room_id.clone(),
                room_key: session.room_key,
                password_key: session.password_key,
                owner_id: session.owner_id.clone(),
                turn,
                signal,
            }
        };
        tokio::spawn(run_hub_accept(job, tx));
    }

    fn guest_migrate_to_hub(
        &mut self,
        v: u8,
        owner_id: String,
        owner_nickname: String,
        owner_instance_id: String,
    ) {
        if v != PROTOCOL_VERSION || owner_id.is_empty() {
            return;
        }
        let tx = self.tx.clone();
        let job = {
            let Some(session) = self.session.as_mut() else {
                return;
            };
            if session.role != Role::Guest
                || !matches!(session.phase, Phase::Connected | Phase::Connecting)
            {
                return;
            }
            if session.owner_id == owner_id {
                return;
            }
            let Some(turn) = session.turn.clone() else {
                return;
            };
            session.owner_id = owner_id;
            session.owner_nickname = owner_nickname;
            session.owner_instance_id = owner_instance_id;
            session.migrating = true;
            session.phase = Phase::Connecting;
            session.status = Some("Переход к новому владельцу…".to_owned());
            session.hub_allocation = None;
            if let Some(link) = session.link_handle.take() {
                link.shutdown();
            }
            session.guest_net = None;
            (session.generation, turn)
        };
        tokio::spawn(run_guest_hub_allocate(job.0, job.1, tx));
    }

    fn on_hub_allocated(
        &mut self,
        generation: u64,
        result: Result<(Arc<TurnAllocation>, SocketAddr), String>,
    ) {
        let Some(session) = self.session.as_mut() else {
            return;
        };
        if session.generation != generation || session.role != Role::Guest || !session.migrating {
            return;
        }
        match result {
            Ok((allocation, relay_addr)) => {
                let payload = SignalPayload::HubJoin {
                    v: PROTOCOL_VERSION,
                    guest_id: session.member_id.clone(),
                    instance_id: session.instance_id.clone(),
                    nickname: session.nickname.clone(),
                    relay_addr: relay_addr.to_string(),
                };
                if let Some(signal) = session.signal.as_ref() {
                    let _ = send_signal_payload(
                        signal,
                        &session.password_key,
                        &session.room_link.room_id,
                        &payload,
                    );
                }
                session.hub_allocation = Some((allocation, relay_addr));
            }
            Err(reason) => {
                fail_session(
                    session,
                    format!("Не удалось перейти к новому владельцу: {reason}"),
                );
            }
        }
    }

    fn guest_hub_ready(&mut self, v: u8, guest_id: String, owner_relay_addr: String) {
        if v != PROTOCOL_VERSION {
            return;
        }
        let tx = self.tx.clone();
        let job = {
            let Some(session) = self.session.as_mut() else {
                return;
            };
            if session.role != Role::Guest
                || !session.migrating
                || session.member_id != guest_id
            {
                return;
            }
            let Ok(owner_relay) = owner_relay_addr.parse::<SocketAddr>() else {
                return;
            };
            let Some((allocation, _)) = session.hub_allocation.take() else {
                return;
            };
            let keys =
                link_keys_for_guest(&session.room_key, &session.member_id, &session.owner_id);
            (session.generation, allocation, owner_relay, keys)
        };
        tokio::spawn(run_guest_hub_connect(job.0, job.1, job.2, job.3, tx));
    }

    #[allow(clippy::too_many_arguments)]
    fn on_hub_link_ready(
        &mut self,
        generation: u64,
        guest_id: String,
        instance_id: String,
        nickname: String,
        link: LinkHandle,
        _owner_relay_addr: SocketAddr,
        guest_relay_addr: SocketAddr,
    ) {
        let Some(session) = self.session.as_mut() else {
            link.shutdown();
            return;
        };
        if session.generation != generation
            || session.role != Role::Owner
            || session.phase != Phase::Connected
        {
            link.shutdown();
            return;
        }
        if session.guest_links.contains_key(&guest_id) {
            link.shutdown();
            return;
        }
        session
            .known_names
            .insert(guest_id.clone(), nickname.clone());
        if !session.members.iter().any(|member| member.id == guest_id) {
            session.members.push(RosterEntry {
                id: guest_id.clone(),
                nickname,
                is_owner: false,
            });
        }
        session.guest_links.insert(
            guest_id.clone(),
            GuestLinkState {
                instance_id,
                relay_addr: guest_relay_addr,
                link: link.clone(),
                last_seq: 0,
                approval_blob: String::new(),
            },
        );
        let welcome = LinkMessage::Welcome {
            v: PROTOCOL_VERSION,
            room_id: session.room_link.room_id.clone(),
            you_id: guest_id,
            owner_id: session.owner_id.clone(),
            owner_nickname: session.owner_nickname.clone(),
            roster: session.members.clone(),
            known_names: session.known_names.clone(),
            admins: session.admins.clone(),
        };
        let _ = send_link_message(&link, &welcome);
        let roster = LinkMessage::Roster {
            v: PROTOCOL_VERSION,
            roster: session.members.clone(),
            admins: session.admins.clone(),
        };
        for state in session.guest_links.values() {
            let _ = send_link_message(&state.link, &roster);
        }
        persist_session_store(session);
    }

    fn on_link_message(&mut self, generation: u64, link_id: String, bytes: Vec<u8>) {
        let Some(session) = self.session.as_mut() else {
            return;
        };
        if session.generation != generation {
            return;
        }
        match (session.role, session.phase) {
            (Role::Owner, Phase::Connected) => {
                owner_on_link_message(session, &link_id, &bytes);
            }
            (Role::Guest, Phase::Connecting) | (Role::Guest, Phase::Connected) => {
                if link_id != LINK_OWNER_ID {
                    return;
                }
                if let GuestOutcome::End(reason) = guest_on_link_message(session, &bytes) {
                    fail_session(session, reason);
                }
            }
            _ => {}
        }
    }

    fn on_link_closed(&mut self, generation: u64, link_id: String, reason: String) {
        let Some(session) = self.session.as_mut() else {
            return;
        };
        if session.generation != generation {
            return;
        }
        match (session.role, session.phase) {
            (Role::Owner, Phase::Connected) => {
                if session.guest_links.contains_key(&link_id) {
                    crate::log_error!("[chat] связь с участником {link_id} потеряна: {reason}");
                    owner_remove_guest(session, &link_id);
                }
            }
            (Role::Guest, Phase::Connecting) | (Role::Guest, Phase::Connected) => {
                if link_id == LINK_OWNER_ID {
                    fail_session(session, format!("Соединение с владельцем потеряно: {reason}"));
                }
            }
            _ => {}
        }
    }

    // -----------------------------------------------------------------------
    // Owner-side signaling/link handlers
    // -----------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    #[allow(clippy::too_many_arguments)]
    fn owner_join_request(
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
        if session.role != Role::Owner || session.phase != Phase::Connected {
            return;
        }
        let wanted_nick = nickname.trim().to_lowercase();
        if session.banned.iter().any(|item| item == &wanted_nick) {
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
        // The guest repeats its request until it receives JoinApproved. If it
        // is already an approved member, the approval was probably lost in VK
        // signaling: send it again.
        if let Some(existing) = session
            .guest_links
            .values()
            .find(|state| state.instance_id == instance_id)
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
        // Room owner counts toward MAX_MEMBERS as well.
        if 1 + session.guest_links.len() + session.pending.len() >= MAX_MEMBERS {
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

    fn owner_leave(&mut self, instance_id: &str) {
        let Some(session) = self.session.as_mut() else {
            return;
        };
        if session.role != Role::Owner || session.phase != Phase::Connected {
            return;
        }
        session
            .pending
            .retain(|request| request.instance_id != instance_id);
        let guest_id = session
            .guest_links
            .iter()
            .find(|(_, state)| state.instance_id == instance_id)
            .map(|(guest_id, _)| guest_id.clone());
        if let Some(guest_id) = guest_id {
            owner_remove_guest(session, &guest_id);
        }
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
        session.owner_id = owner_id.clone();
        session.owner_nickname = owner_nickname;
        session.owner_instance_id = owner_instance_id;
        session.room_key = room_key;
        session.owner_relay = Some(owner_relay);
        session.phase = Phase::Connecting;
        session.status = Some("Подтверждение получено, подключение к владельцу…".to_owned());
        session.error = None;

        let keys = link_keys_for_guest(&room_key, &guest_id, &owner_id);
        let job = GuestConnectJob {
            generation: session.generation,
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
            "Владелец отклонил заявку".to_owned()
        } else {
            reason.to_owned()
        };
        fail_session(session, reason);
    }
}

// ---------------------------------------------------------------------------
// Owner-side link message handling
// ---------------------------------------------------------------------------

fn owner_on_link_message(session: &mut ActiveSession, link_id: &str, bytes: &[u8]) {
    let Ok(message) = serde_json::from_slice::<LinkMessage>(bytes) else {
        return;
    };
    match message {
        LinkMessage::Chat { v, frame } => {
            if v == PROTOCOL_VERSION {
                owner_on_chat(session, link_id, frame);
            }
        }
        LinkMessage::Bye { .. } => {
            if session.guest_links.contains_key(link_id) {
                owner_remove_guest(session, link_id);
            }
        }
        LinkMessage::AdminAction { v, action } => {
            if v == PROTOCOL_VERSION
                && session.role == Role::Owner
                && session.admins.iter().any(|id| id == link_id)
            {
                match action {
                    crate::rooms::protocol::AdminAction::RemoveMember { member_id, ban } => {
                        if member_id != session.member_id && member_id != link_id {
                            let _ = owner_remove_member(session, &member_id, ban);
                        }
                    }
                }
            }
        }
        _ => {}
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

fn broadcast_roster(session: &ActiveSession) {
    let roster = LinkMessage::Roster {
        v: PROTOCOL_VERSION,
        roster: session.members.clone(),
        admins: session.admins.clone(),
    };
    for state in session.guest_links.values() {
        let _ = send_link_message(&state.link, &roster);
    }
}

fn normalized_nickname(name: &str) -> String {
    name.trim().to_lowercase()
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

/// Queue a Takeover message to the chosen successor over the owner's link.
fn start_owner_transfer(session: &mut ActiveSession, successor_id: &str) -> Result<(), String> {
    if session.role != Role::Owner || session.phase != Phase::Connected {
        return Err("Передать комнату может только владелец подключённой комнаты".to_owned());
    }
    if successor_id == session.member_id {
        return Err("Нельзя передать комнату самому себе".to_owned());
    }
    let Some(state) = session.guest_links.get(successor_id) else {
        return Err("Участник уже не в комнате".to_owned());
    };
    let new_owner_nickname = session
        .known_names
        .get(successor_id)
        .cloned()
        .or_else(|| {
            session
                .members
                .iter()
                .find(|entry| entry.id == successor_id)
                .map(|entry| entry.nickname.clone())
        })
        .unwrap_or_else(|| successor_id.to_owned());
    let members: Vec<RosterEntry> = session
        .members
        .iter()
        .filter(|entry| !entry.is_owner && entry.id != successor_id)
        .cloned()
        .collect();
    let admins: Vec<String> = session
        .admins
        .iter()
        .filter(|id| id.as_str() != successor_id)
        .cloned()
        .collect();
    let takeover = LinkMessage::Takeover {
        v: PROTOCOL_VERSION,
        new_owner_nickname,
        members,
        admins,
        banned: session.banned.clone(),
        known_names: session.known_names.clone(),
        nickname_owners: session.nickname_owners.clone(),
    };
    send_link_message(&state.link, &takeover).map_err(err_text)
}

/// Owner-side removal of an approved member (optionally banning the nickname).
fn owner_remove_member(session: &mut ActiveSession, member_id: &str, ban: bool) -> Result<(), String> {
    if session.role != Role::Owner || session.phase != Phase::Connected {
        return Err("Управлять участниками может только владелец подключённой комнаты".to_owned());
    }
    if member_id == session.member_id {
        return Err("Нельзя удалить самого владельца".to_owned());
    }
    let Some(state) = session.guest_links.remove(member_id) else {
        return Err("Участник уже не в комнате".to_owned());
    };
    let nickname = session
        .known_names
        .get(member_id)
        .cloned()
        .or_else(|| {
            session
                .members
                .iter()
                .find(|entry| entry.id == member_id)
                .map(|entry| entry.nickname.clone())
        })
        .unwrap_or_else(|| member_id.to_owned());
    if ban {
        let key = normalized_nickname(&nickname);
        if !key.is_empty() && !session.banned.iter().any(|item| item == &key) {
            session.banned.push(key);
        }
    }
    let reason = if ban {
        "Вы забанены в комнате"
    } else {
        "Вас удалили из комнаты"
    };
    state.link.send_then_close(bye_bytes(reason));
    session.members.retain(|entry| entry.id != member_id);
    session.admins.retain(|id| id != member_id);
    broadcast_roster(session);
    if let Some(store) = session.store.as_mut() {
        store.data.admins = session.admins.clone();
        store.data.banned = session.banned.clone();
    }
    persist_session_store(session);
    Ok(())
}

/// Send one sealed chat frame over the session: guests send it to the owner,
/// the owner relays it to every connected guest (optionally except one).
fn broadcast_chat_frame(
    session: &mut ActiveSession,
    frame_b64: &str,
    except: Option<&str>,
) -> Result<(), String> {
    match session.role {
        Role::Owner => {
            let message = LinkMessage::Chat {
                v: PROTOCOL_VERSION,
                frame: frame_b64.to_owned(),
            };
            for (guest_id, state) in session.guest_links.iter() {
                if except == Some(guest_id.as_str()) {
                    continue;
                }
                let _ = send_link_message(&state.link, &message);
            }
            Ok(())
        }
        Role::Guest => {
            let bytes = serde_json::to_vec(&LinkMessage::Chat {
                v: PROTOCOL_VERSION,
                frame: frame_b64.to_owned(),
            })
            .map_err(|error| error.to_string())?;
            let Some(link) = session.link_handle.as_ref() else {
                return Err("Соединение с владельцем ещё не установлено".to_owned());
            };
            link.send(bytes).map_err(err_text)
        }
    }
}

fn owner_on_chat(session: &mut ActiveSession, link_id: &str, frame: String) {
    let Ok(decoded) =
        decode_chat_frame(&session.room_link.room_id, &session.room_key, &frame)
    else {
        return;
    };
    // The link authenticates the guest; the frame sender must match it and
    // its sequence number must be strictly increasing.
    if decoded.sender_id != link_id {
        return;
    }
    let sequence = decoded.sequence;
    let Some(state) = session.guest_links.get_mut(link_id) else {
        return;
    };
    if sequence <= state.last_seq {
        return;
    }
    state.last_seq = sequence;

    if !decoded.deleted_ids.is_empty() {
        let is_admin = session.admins.iter().any(|id| id == link_id);
        let own_only = decoded
            .deleted_ids
            .iter()
            .all(|id| message_sender(session, id).as_deref() == Some(link_id));
        if !is_admin && !own_only {
            return;
        }
    }
    let outcome = ingest_decoded_frame(session, &frame, decoded, false);
    if !outcome.accepted() {
        return;
    }
    if outcome.should_persist() {
        persist_session_store(session);
    }

    let message = LinkMessage::Chat {
        v: PROTOCOL_VERSION,
        frame,
    };
    for (guest_id, other) in session.guest_links.iter() {
        if guest_id != link_id {
            let _ = send_link_message(&other.link, &message);
        }
    }
}

fn owner_remove_guest(session: &mut ActiveSession, guest_id: &str) {
    if let Some(state) = session.guest_links.remove(guest_id) {
        state.link.shutdown();
    } else {
        return;
    }
    session.members.retain(|entry| entry.id != guest_id);
    let roster = LinkMessage::Roster {
        v: PROTOCOL_VERSION,
        roster: session.members.clone(),
        admins: session.admins.clone(),
    };
    for state in session.guest_links.values() {
        let _ = send_link_message(&state.link, &roster);
    }
    persist_session_store(session);
}

// ---------------------------------------------------------------------------
// Guest-side link message handling
// ---------------------------------------------------------------------------

fn guest_on_link_message(session: &mut ActiveSession, bytes: &[u8]) -> GuestOutcome {
    let Ok(message) = serde_json::from_slice::<LinkMessage>(bytes) else {
        return GuestOutcome::Continue;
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
        } => {
            guest_on_welcome(
                session,
                v,
                room_id,
                you_id,
                owner_id,
                owner_nickname,
                roster,
                known_names,
                admins,
            );
            GuestOutcome::Continue
        }
        LinkMessage::History { v, frames, done } => {
            guest_on_history(session, v, frames, done);
            GuestOutcome::Continue
        }
        LinkMessage::Roster { v, roster, admins } => {
            let outcome = guest_on_roster(session, v, roster, admins);
            if matches!(outcome, GuestOutcome::Continue) {
                persist_session_store(session);
            }
            outcome
        }
        LinkMessage::Chat { v, frame } => guest_on_chat(session, v, frame),
        LinkMessage::AdminAction { .. } => GuestOutcome::Continue,
        LinkMessage::Takeover {
            v,
            new_owner_nickname,
            members,
            admins,
            banned,
            known_names,
            nickname_owners,
        } => {
            guest_takeover(
                session,
                v,
                new_owner_nickname,
                members,
                admins,
                banned,
                known_names,
                nickname_owners,
            );
            GuestOutcome::Continue
        }
        LinkMessage::Bye { reason, .. } => GuestOutcome::End(if reason.trim().is_empty() {
            "Владелец закрыл комнату".to_owned()
        } else {
            reason
        }),
    }
}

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
) {
    if v != PROTOCOL_VERSION {
        return;
    }
    if session.phase != Phase::Connecting && session.phase != Phase::Connected {
        return;
    }
    if room_id != session.room_link.room_id
        || you_id != session.member_id
        || owner_id != session.owner_id
    {
        return;
    }
    let first = session.phase == Phase::Connecting;
    session.owner_nickname = owner_nickname;
    session.members = roster;
    if !session.owner_id.is_empty()
        && !session.members.iter().any(|entry| entry.id == session.owner_id)
    {
        session.members.insert(
            0,
            RosterEntry {
                id: session.owner_id.clone(),
                nickname: session.owner_nickname.clone(),
                is_owner: true,
            },
        );
    }
    if !session.members.iter().any(|entry| entry.id == session.member_id) {
        session.members.push(RosterEntry {
            id: session.member_id.clone(),
            nickname: session.nickname.clone(),
            is_owner: false,
        });
    }
    // Keep names remembered from earlier visits (for old messages), then let
    // the fresh roster from the owner override them.
    let mut merged_names = session.known_names.clone();
    merged_names.extend(known_names);
    session.known_names = merged_names;
    session.admins = admins;
    for entry in &session.members {
        session
            .known_names
            .insert(entry.id.clone(), entry.nickname.clone());
    }
    session
        .known_names
        .insert(session.owner_id.clone(), session.owner_nickname.clone());
    session
        .known_names
        .insert(session.member_id.clone(), session.nickname.clone());

    if let Some(store) = session.store.as_mut() {
        store.data.member_id = session.member_id.clone();
        store.data.owner_id = session.owner_id.clone();
        store.data.nickname = session.nickname.clone();
        store.data.room_key = hex::encode(session.room_key);
        store.data.known_names = session.known_names.clone();
        store.data.admins = session.admins.clone();
        store.data.mark_own(&session.member_id);
    }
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
        persist_session_store(session);
    }
    session.phase = Phase::Connected;
    session.migrating = false;
    session.status = None;
    session.error = None;
}

fn guest_on_history(session: &mut ActiveSession, v: u8, frames: Vec<String>, _done: bool) {
    if v != PROTOCOL_VERSION || session.phase != Phase::Connected {
        return;
    }
    let room_key = session.room_key;
    let room_id = session.room_link.room_id.clone();
    let mut changed = false;
    for frame in frames {
        // On re-entry the local history from the previous visit is already
        // in the store; the owner sends the full history again, so skip frames
        // that we already have instead of duplicating messages.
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

#[allow(clippy::too_many_arguments)]
fn guest_takeover(
    session: &mut ActiveSession,
    v: u8,
    new_owner_nickname: String,
    members: Vec<RosterEntry>,
    admins: Vec<String>,
    banned: Vec<String>,
    known_names: BTreeMap<String, String>,
    nickname_owners: BTreeMap<String, String>,
) {
    if v != PROTOCOL_VERSION || session.role != Role::Guest {
        return;
    }
    let new_owner_id = session.member_id.clone();
    let new_owner_nickname = if new_owner_nickname.trim().is_empty() {
        session.nickname.clone()
    } else {
        new_owner_nickname
    };
    session.role = Role::Owner;
    session.owner_id = new_owner_id.clone();
    session.owner_nickname = new_owner_nickname.clone();
    session.owner_instance_id = session.instance_id.clone();
    session.owner_signal_id = None;
    session.claim_started_at_ms = unix_ms();
    session.migrating = false;
    session.hub_allocation = None;
    if let Some(link) = session.link_handle.take() {
        link.shutdown();
    }
    session.guest_net = None;
    session.guest_links.clear();
    session.pending.clear();
    session.admins = admins;
    session.admins.retain(|id| id != &new_owner_id);
    session.banned = banned;
    session.nickname_owners = nickname_owners;
    for (id, name) in known_names {
        session.known_names.entry(id).or_insert(name);
    }
    session
        .known_names
        .insert(new_owner_id.clone(), new_owner_nickname.clone());
    let member_key = session
        .store
        .as_ref()
        .map(|store| store.data.member_key.clone())
        .unwrap_or_default();
    session
        .nickname_owners
        .entry(new_owner_nickname.trim().to_lowercase())
        .or_insert(member_key);
    let mut roster = vec![RosterEntry {
        id: new_owner_id.clone(),
        nickname: new_owner_nickname.clone(),
        is_owner: true,
    }];
    for entry in members {
        if entry.id != new_owner_id && !roster.iter().any(|known| known.id == entry.id) {
            roster.push(RosterEntry {
                id: entry.id,
                nickname: entry.nickname,
                is_owner: false,
            });
        }
    }
    session.members = roster;
    if let Some(store) = session.store.as_mut() {
        store.data.role = Role::Owner;
        store.data.owner_id = new_owner_id.clone();
        store.data.member_id = new_owner_id.clone();
        store.data.nickname = new_owner_nickname.clone();
        store.data.admins = session.admins.clone();
        store.data.banned = session.banned.clone();
        store.data.nickname_owners = session.nickname_owners.clone();
        store.data.known_names = session.known_names.clone();
        store.data.mark_own(&new_owner_id);
    }
    session.phase = Phase::Connected;
    session.status = None;
    session.error = None;
    persist_session_store(session);
    send_owner_claim(session, true);
    let offer = SignalPayload::HubOffer {
        v: PROTOCOL_VERSION,
        owner_id: new_owner_id,
        owner_nickname: new_owner_nickname,
        owner_instance_id: session.instance_id.clone(),
    };
    if let Some(signal) = session.signal.as_ref() {
        let _ = send_signal_payload(
            signal,
            &session.password_key,
            &session.room_link.room_id,
            &offer,
        );
    }
}

fn guest_on_roster(
    session: &mut ActiveSession,
    v: u8,
    roster: Vec<RosterEntry>,
    admins: Vec<String>,
) -> GuestOutcome {
    if v != PROTOCOL_VERSION || session.phase != Phase::Connected {
        return GuestOutcome::Continue;
    }
    if !roster.is_empty() && !roster.iter().any(|entry| entry.id == session.member_id) {
        return GuestOutcome::End("Владелец удалил вас из комнаты".to_owned());
    }
    session.members = roster;
    session.admins = admins;
    for entry in &session.members {
        session
            .known_names
            .insert(entry.id.clone(), entry.nickname.clone());
    }
    if let Some(store) = session.store.as_mut() {
        store.data.known_names = session.known_names.clone();
        store.data.admins = session.admins.clone();
    }
    GuestOutcome::Continue
}

fn guest_on_chat(session: &mut ActiveSession, v: u8, frame: String) -> GuestOutcome {
    if v != PROTOCOL_VERSION || session.phase != Phase::Connected {
        return GuestOutcome::Continue;
    }
    let Ok(decoded) =
        decode_chat_frame(&session.room_link.room_id, &session.room_key, &frame)
    else {
        return GuestOutcome::Continue;
    };
    // The owner never echoes our own frames back; ignore replays.
    if decoded.sender_id == session.member_id
        || session
            .store
            .as_ref()
            .is_some_and(|store| store.data.is_own(&decoded.sender_id))
    {
        return GuestOutcome::Continue;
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
            return GuestOutcome::Continue;
        }
    }
    let outcome = ingest_decoded_frame(session, &frame, decoded, false);
    if outcome.should_persist() {
        persist_session_store(session);
    }
    GuestOutcome::Continue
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
            member_key: "key-1".to_owned(),
        }
    }

    fn fake_guest(
        _guest_id: &str,
        instance_id: &str,
        approval_blob: &str,
    ) -> (GuestLinkState, mpsc::UnboundedReceiver<LinkCommand>) {
        let (link, rx) = LinkHandle::test_pair();
        (
            GuestLinkState {
                instance_id: instance_id.to_owned(),
                relay_addr: "203.0.113.5:50000".parse().unwrap(),
                link,
                last_seq: 0,
                approval_blob: approval_blob.to_owned(),
            },
            rx,
        )
    }

    #[test]
    fn owner_pending_requests_dedupe_capacity_duplicate_approval_and_leave() {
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
            // 17 connected guests are enough to fill the room together with
            // the owner and a few pending requests.
            for index in 0..17 {
                let (state, _rx) = fake_guest(
                    &format!("guest-{index}"),
                    &format!("inst-connected-{index}"),
                    "stored-approval",
                );
                session.guest_links.insert(format!("guest-{index}"), state);
            }
            let (state, rx) = fake_guest("guest-approved", "inst-approved", "APPROVAL-BLOB");
            session.guest_links.insert("guest-approved".to_owned(), state);
            approved_rx = rx;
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
        director.on_signaling_custom_data(generation + 1, sealed(&join_request("inst-x", "X"), &room_id));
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
        assert!(!session.guest_links.contains_key("guest-approved"));
        assert_eq!(session.guest_links.len(), 17);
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

    #[test]
    fn owner_relays_frames_with_sender_and_sequence_checks() {
        let (mut director, _messages) = owner_director();
        let (rx_a_holder, rx_b_holder);
        let room_id;
        {
            let session = director.session.as_mut().unwrap();
            room_id = session.room_link.room_id.clone();
            session.known_names.insert("guest-a".to_owned(), "Аня".to_owned());
            session.known_names.insert("guest-b".to_owned(), "Боря".to_owned());
            let (state_a, rx_a) = fake_guest("guest-a", "inst-a", "approval-a");
            let (state_b, rx_b) = fake_guest("guest-b", "inst-b", "approval-b");
            session.guest_links.insert("guest-a".to_owned(), state_a);
            session.guest_links.insert("guest-b".to_owned(), state_b);
            rx_a_holder = rx_a;
            rx_b_holder = rx_b;
        }
        let mut rx_a = rx_a_holder;
        let mut rx_b = rx_b_holder;

        let (frame1, _) = seal_chat_frame(&room_id, "guest-a", 1, "привет", &ROOM_KEY).unwrap();
        owner_on_link_message(
            director.session.as_mut().unwrap(),
            "guest-a",
            &link_chat_bytes(&frame1),
        );
        {
            let session = director.session.as_ref().unwrap();
            assert_eq!(session.messages.len(), 1);
            assert_eq!(session.messages[0].text, "привет");
            assert_eq!(session.messages[0].nickname, "Аня");
            assert!(!session.messages[0].mine);
        }
        match rx_b.try_recv() {
            Ok(LinkCommand::Send(bytes)) => {
                let message: LinkMessage = serde_json::from_slice(&bytes).unwrap();
                match message {
                    LinkMessage::Chat { frame, .. } => assert_eq!(frame, frame1),
                    _ => panic!("expected chat relay"),
                }
            }
            _ => panic!("other guest must receive the frame"),
        }
        // The sender does not get its own message echoed back.
        assert!(rx_a.try_recv().is_err());

        // Replaying the same frame is ignored (sequence is not increasing).
        owner_on_link_message(
            director.session.as_mut().unwrap(),
            "guest-a",
            &link_chat_bytes(&frame1),
        );
        assert_eq!(director.session.as_ref().unwrap().messages.len(), 1);
        assert!(rx_b.try_recv().is_err());

        // A frame claiming another sender on this link is ignored.
        let (spoofed, _) = seal_chat_frame(&room_id, "guest-b", 2, "spoof", &ROOM_KEY).unwrap();
        owner_on_link_message(
            director.session.as_mut().unwrap(),
            "guest-a",
            &link_chat_bytes(&spoofed),
        );
        assert_eq!(director.session.as_ref().unwrap().messages.len(), 1);
        assert!(rx_b.try_recv().is_err());

        // A fresh sequence number from the right sender is accepted.
        let (frame3, _) = seal_chat_frame(&room_id, "guest-a", 3, "ещё", &ROOM_KEY).unwrap();
        owner_on_link_message(
            director.session.as_mut().unwrap(),
            "guest-a",
            &link_chat_bytes(&frame3),
        );
        {
            let session = director.session.as_ref().unwrap();
            assert_eq!(session.messages.len(), 2);
            assert_eq!(session.messages[1].text, "ещё");
        }
        assert!(matches!(rx_b.try_recv(), Ok(LinkCommand::Send(_))));
        assert!(rx_a.try_recv().is_err());
    }

    #[test]
    fn guest_accepts_foreign_frames_only_and_rejection_fails_session() {
        let (mut director, _messages) = owner_director();
        let room_id = director
            .session
            .as_ref()
            .unwrap()
            .room_link
            .room_id
            .clone();
        let (signal, _signal_rx) = SignalHandle::test_pair();
        // Replace the owner session with a connected guest session.
        let mut guest = ActiveSession::new_guest(
            1,
            room_link(),
            "Гость".to_owned(),
            "inst-guest".to_owned(),
        );
        guest.password_key = PASSWORD_KEY;
        guest.room_key = ROOM_KEY;
        guest.member_id = "guest-1".to_owned();
        guest.owner_id = OWNER_ID.to_owned();
        guest.phase = Phase::Connected;
        guest.signal = Some(signal);
        guest
            .known_names
            .insert(OWNER_ID.to_owned(), "Владелец".to_owned());
        director.session = Some(guest);

        let (owner_frame, _) = seal_chat_frame(&room_id, OWNER_ID, 1, "здравствуйте", &ROOM_KEY).unwrap();
        let bytes = link_chat_bytes(&owner_frame);
        assert!(matches!(
            guest_on_link_message(director.session.as_mut().unwrap(), &bytes),
            GuestOutcome::Continue
        ));
        {
            let session = director.session.as_ref().unwrap();
            assert_eq!(session.messages.len(), 1);
            assert_eq!(session.messages[0].text, "здравствуйте");
            assert_eq!(session.messages[0].nickname, "Владелец");
            assert!(!session.messages[0].mine);
        }

        // Frames claiming our own sender id are ignored.
        let (own_frame, _) = seal_chat_frame(&room_id, "guest-1", 2, "своё", &ROOM_KEY).unwrap();
        guest_on_link_message(
            director.session.as_mut().unwrap(),
            &link_chat_bytes(&own_frame),
        );
        assert_eq!(director.session.as_ref().unwrap().messages.len(), 1);

        // Frames from another room cannot be decrypted.
        let (foreign_frame, _) =
            seal_chat_frame(&"f".repeat(32), OWNER_ID, 3, "чужое", &ROOM_KEY).unwrap();
        guest_on_link_message(
            director.session.as_mut().unwrap(),
            &link_chat_bytes(&foreign_frame),
        );
        assert_eq!(director.session.as_ref().unwrap().messages.len(), 1);

        // Bye ends the session with a failure the UI can show.
        let bye = serde_json::to_vec(&LinkMessage::Bye {
            v: PROTOCOL_VERSION,
            reason: "Владелец закрыл комнату".to_owned(),
        })
        .unwrap();
        match guest_on_link_message(director.session.as_mut().unwrap(), &bye) {
            GuestOutcome::End(reason) => assert_eq!(reason, "Владелец закрыл комнату"),
            GuestOutcome::Continue => panic!("Bye must end the guest session"),
        }

        // A sealed JoinRejected received while waiting for approval fails the
        // session with the owner's reason.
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
                reason: "Владелец отклонил заявку".to_owned(),
            },
            &room_id,
        );
        director.on_signaling_custom_data(2, blob);
        let session = director.session.as_ref().unwrap();
        assert_eq!(session.phase, Phase::Failed);
        assert_eq!(session.error.as_deref(), Some("Владелец отклонил заявку"));
    }

    #[test]
    fn poll_initializes_service_outside_tokio_runtime() {
        // Regression: `chat_poll` is a synchronous FRB call executed on the
        // bridge thread pool without a Tokio runtime context. The first call
        // must not panic and must return a valid idle snapshot.
        let raw = ChatService::global().poll(0);
        let value: serde_json::Value =
            serde_json::from_str(&raw).expect("initial poll returns snapshot JSON");
        assert_eq!(value["phase"], "idle");
        assert!(value["revision"].as_u64().unwrap() >= 1);

        // Commands issued from another runtime still reach the director.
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
