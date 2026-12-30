// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
//! Director actor message handlers (commands from the frontend and events
//! from background tasks). Everything here is synchronous and short: I/O and
//! waiting happen in the tasks.

use super::*;
use crate::chat::crypto::{decode_b64, decode_hex_32, link_keys_for_guest, open_signal, random_bytes, random_hex};
use crate::chat::events::{ApprovedReady, GuestConnected, GuestPrepared, LINK_OWNER_ID, OwnerPrepared};
use crate::chat::protocol::{approval_aad, LinkMessage, SignalPayload, RosterEntry, PROTOCOL_VERSION};
use crate::chat::store::Role;
use crate::chat::tasks::{
    run_approve, run_connect_guest, run_prepare_guest, run_prepare_owner, ApproveJob, GuestConnectJob,
    GuestJob, OwnerJob,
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
        // A brand-new VK call can only be created by a logged-in account;
        // a room built on an existing call link works anonymously.
        if parsed.is_none() && access_token.is_empty() {
            return Err(
                "Для создания нового VK-звонка нужен вход в VK. Войдите в VK или вставьте ссылку на существующий звонок."
                    .to_owned(),
            );
        }
        let generation = self.next_generation;
        self.next_generation = self.next_generation.wrapping_add(1);
        let owner_id = format!("owner-{}", random_hex(8));
        let owner_instance_id = format!("inst-{}", random_hex(12));
        let room_key: [u8; 32] = random_bytes();
        let link_input = parsed.as_ref().map(|parsed| parsed.link.clone());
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
            session.status = Some("Создание комнаты и подключение к VK…".to_owned());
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
        let generation = self.next_generation;
        self.next_generation = self.next_generation.wrapping_add(1);
        let instance_id = format!("inst-{}", random_hex(12));
        let mut session = ActiveSession::new_guest(
            generation,
            parsed.clone(),
            nickname.clone(),
            instance_id.clone(),
        );
        session.status = Some("Подключение к VK-звонку…".to_owned());
        self.session = Some(session);
        tokio::spawn(run_prepare_guest(
            GuestJob {
                generation,
                access_token,
                link_input: parsed.link,
                nickname,
                password,
                instance_id,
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
                    sender_id,
                    nickname,
                    text,
                    sent_at_ms,
                    mine: true,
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
                    sender_id,
                    nickname,
                    text,
                    sent_at_ms,
                    mine: true,
                });
                persist_session_store(session);
            }
        }
        Ok(())
    }

    fn disconnect(&mut self) -> Result<(), String> {
        let Some(session) = self.session.take() else {
            return Ok(());
        };
        match session.role {
            Role::Owner => {
                if session.phase == Phase::Connected {
                    let bye = bye_bytes("Владелец закрыл комнату");
                    for state in session.guest_links.values() {
                        state.link.send_then_close(bye.clone());
                    }
                }
            }
            Role::Guest => {
                if session.phase == Phase::Connected
                    && let Some(link) = &session.link_handle
                {
                    link.send_then_close(bye_bytes("Участник вышел из комнаты"));
                }
                // Also tell the owner via VK signaling so pending requests and
                // approved-but-not-yet-connected members are cleaned up
                // immediately, even if the final link message is lost.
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
            }
        }
        // `session` is dropped here: signaling sockets and link tasks close.
        let must_delete = session.store_persisted && !session.room_link.room_id.is_empty();
        let room_id = session.room_link.room_id.clone();
        drop(session);
        if must_delete {
            delete_room_dir(&room_id).map_err(|error| {
                format!("Не удалось удалить локальные данные комнаты: {error:#}")
            })?;
        }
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
                session.turn = Some(prepared.call.turn);
                session.store = Some(prepared.store);
                session.known_names = BTreeMap::from([(
                    session.member_id.clone(),
                    session.nickname.clone(),
                )]);
                session.members = vec![RosterEntry {
                    id: session.member_id.clone(),
                    nickname: session.nickname.clone(),
                    is_owner: true,
                }];
                session.phase = Phase::Connected;
                session.error = None;
                // Only now, once the room is really active, write the
                // encrypted store to disk (and remember that it exists so
                // Disconnect deletes it).
                if persist_session_store(session) {
                    session.status = None;
                } else {
                    session.status = Some(
                        "Не удалось сохранить локальную историю на диск: она будет доступна только до выхода из комнаты"
                            .to_owned(),
                    );
                }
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
        session.guest_links.insert(
            guest_id.clone(),
            GuestLinkState {
                instance_id: ready.instance_id,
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
        enum Parsed {
            None,
            OwnerJoin(SignalPayload),
            OwnerLeave(String),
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
                (Role::Guest, Some(payload @ SignalPayload::JoinApproved { .. })) => {
                    Parsed::GuestApproved(payload)
                }
                (
                    Role::Guest,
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
            Parsed::OwnerJoin(payload) => {
                if let SignalPayload::JoinRequest {
                    v,
                    instance_id,
                    nickname,
                    pubkey,
                    relay_addr,
                    sent_at_ms,
                } = payload
                {
                    self.owner_join_request(v, instance_id, nickname, pubkey, relay_addr, sent_at_ms);
                }
            }
            Parsed::OwnerLeave(instance_id) => self.owner_leave(&instance_id),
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
        let Some(session) = self.session.as_mut() else {
            return;
        };
        if session.generation != generation {
            return;
        }
        match (session.role, session.phase) {
            (Role::Guest, Phase::Preparing)
            | (Role::Guest, Phase::WaitingApproval)
            | (Role::Owner, Phase::Preparing) => {
                fail_session(session, format!("VK-сигналинг закрыт: {reason}"));
            }
            (Role::Owner, Phase::Connected) => {
                // Existing links keep working, but no new guests can join.
                session.signal = None;
                session.pending.clear();
                session.status =
                    Some("VK-сигналинг закрыт: новые участники не смогут подключиться".to_owned());
            }
            _ => {}
        }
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
    fn owner_join_request(
        &mut self,
        v: u8,
        instance_id: String,
        nickname: String,
        pubkey: String,
        relay_addr: String,
        sent_at_ms: u64,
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
        _ => {}
    }
}

fn owner_on_chat(session: &mut ActiveSession, link_id: &str, frame: String) {
    let Ok((sender, sequence, text, sent_at_ms)) =
        decode_chat_frame(&session.room_link.room_id, &session.room_key, &frame)
    else {
        return;
    };
    // The link authenticates the guest; the frame sender must match it and
    // its sequence number must be strictly increasing.
    if sender != link_id {
        return;
    }
    let Some(state) = session.guest_links.get_mut(link_id) else {
        return;
    };
    if sequence <= state.last_seq {
        return;
    }
    state.last_seq = sequence;

    if let Some(store) = session.store.as_mut() {
        store.push_frame(&frame);
    }
    let nickname = session
        .known_names
        .get(link_id)
        .cloned()
        .unwrap_or_else(|| link_id.to_owned());
    session.push_message(UiMessage {
        sender_id: link_id.to_owned(),
        nickname,
        text,
        sent_at_ms,
        mine: false,
    });
    persist_session_store(session);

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
            );
            GuestOutcome::Continue
        }
        LinkMessage::History { v, frames, done } => {
            guest_on_history(session, v, frames, done);
            GuestOutcome::Continue
        }
        LinkMessage::Roster { v, roster } => {
            let outcome = guest_on_roster(session, v, roster);
            if matches!(outcome, GuestOutcome::Continue) {
                persist_session_store(session);
            }
            outcome
        }
        LinkMessage::Chat { v, frame } => guest_on_chat(session, v, frame),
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
    session.known_names = known_names;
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
        .entry(session.member_id.clone())
        .or_insert_with(|| session.nickname.clone());

    if let Some(store) = session.store.as_mut() {
        store.data.member_id = session.member_id.clone();
        store.data.owner_id = session.owner_id.clone();
        store.data.nickname = session.nickname.clone();
        store.data.room_key = hex::encode(session.room_key);
        store.data.known_names = session.known_names.clone();
    }
    if first {
        session.messages.clear();
        if let Some(store) = session.store.as_ref() {
            let decoded = decode_history(&store.data);
            for message in decoded {
                session.push_message(message);
            }
        }
        persist_session_store(session);
    }
    session.phase = Phase::Connected;
    session.status = None;
    session.error = None;
}

fn guest_on_history(session: &mut ActiveSession, v: u8, frames: Vec<String>, _done: bool) {
    if v != PROTOCOL_VERSION || session.phase != Phase::Connected {
        return;
    }
    let room_key = session.room_key;
    let room_id = session.room_link.room_id.clone();
    for frame in frames {
        let Ok((sender, _sequence, text, sent_at_ms)) =
            decode_chat_frame(&room_id, &room_key, &frame)
        else {
            continue;
        };
        if let Some(store) = session.store.as_mut() {
            store.push_frame(&frame);
        }
        let nickname = session
            .known_names
            .get(&sender)
            .cloned()
            .unwrap_or_else(|| sender.clone());
        let mine = sender == session.member_id;
        session.push_message(UiMessage {
            sender_id: sender,
            nickname,
            text,
            sent_at_ms,
            mine,
        });
    }
    if !session.messages.is_empty() || session.store.is_some() {
        persist_session_store(session);
    }
}

fn guest_on_roster(session: &mut ActiveSession, v: u8, roster: Vec<RosterEntry>) -> GuestOutcome {
    if v != PROTOCOL_VERSION || session.phase != Phase::Connected {
        return GuestOutcome::Continue;
    }
    if !roster.is_empty() && !roster.iter().any(|entry| entry.id == session.member_id) {
        return GuestOutcome::End("Владелец удалил вас из комнаты".to_owned());
    }
    session.members = roster;
    for entry in &session.members {
        session
            .known_names
            .insert(entry.id.clone(), entry.nickname.clone());
    }
    if let Some(store) = session.store.as_mut() {
        store.data.known_names = session.known_names.clone();
    }
    GuestOutcome::Continue
}

fn guest_on_chat(session: &mut ActiveSession, v: u8, frame: String) -> GuestOutcome {
    if v != PROTOCOL_VERSION || session.phase != Phase::Connected {
        return GuestOutcome::Continue;
    }
    let Ok((sender, _sequence, text, sent_at_ms)) =
        decode_chat_frame(&session.room_link.room_id, &session.room_key, &frame)
    else {
        return GuestOutcome::Continue;
    };
    // The owner never echoes our own frames back; ignore replays.
    if sender == session.member_id {
        return GuestOutcome::Continue;
    }
    if let Some(store) = session.store.as_mut() {
        store.push_frame(&frame);
    }
    let nickname = session
        .known_names
        .get(&sender)
        .cloned()
        .unwrap_or_else(|| sender.clone());
    session.push_message(UiMessage {
        sender_id: sender,
        nickname,
        text,
        sent_at_ms,
        mine: false,
    });
    persist_session_store(session);
    GuestOutcome::Continue
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::crypto::seal_signal;
    use crate::chat::room::parse_room_link;
    use crate::chat::signaling::SignalHandle;
    use crate::chat::turn_link::{LinkCommand, LinkHandle};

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
