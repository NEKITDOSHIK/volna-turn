// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
//! TURN helpers and the reliable-link I/O task.
//!
//! Each chat link is carried by a pair of TURN allocations: one allocated by
//! the owner for the guest and one allocated by the guest. Both sides bind a
//! TURN channel to the peer's relayed transport address and exchange
//! ChannelData datagrams; [`super::link::LinkCore`] turns that lossy datagram
//! channel into an encrypted, ordered message stream.

use super::events::{Event, LinkTask, Message};
use super::link::LinkCore;
use crate::net::packet::PacketPool;
use crate::net::turn::{TurnAllocation, TurnConnectTarget};
use crate::net::turn_endpoint::{TurnTransportMode, resolve_turn_endpoints};
use crate::vk::TurnCredentials;
use anyhow::{Result, bail};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

const LINK_TICK: Duration = Duration::from_millis(10);
/// Grace period for a graceful close (`SendThenClose`) to flush and get ACKed.
const GRACEFUL_CLOSE_WAIT: Duration = Duration::from_millis(1500);

/// Try every advertised TURN server (UDP first, then TCP/TLS) and return the
/// first allocation whose relay address was successfully reserved.
pub async fn allocate_relay(credentials: &TurnCredentials) -> Result<Arc<TurnAllocation>> {
    if credentials.username.is_empty() || credentials.password.is_empty() {
        bail!("пустые TURN-учётные данные");
    }
    let pool = PacketPool::new(64);
    let mut errors: Vec<String> = Vec::new();
    for mode in [TurnTransportMode::Udp, TurnTransportMode::TcpTls] {
        for address in credentials.server_addresses.iter() {
            if resolve_turn_endpoints(address, None, None, mode).is_err() {
                continue;
            }
            let target = TurnConnectTarget {
                address: address.as_ref(),
                override_host: None,
                override_port: None,
                transport_mode: mode,
            };
            match TurnAllocation::allocate_relay(
                target,
                credentials.username.clone(),
                credentials.password.clone(),
                pool.clone(),
            )
            .await
            {
                Ok(allocation) => return Ok(allocation),
                Err(error) => errors.push(format!("{address} ({}): {error:#}", mode.as_str())),
            }
        }
    }
    if errors.is_empty() {
        bail!("нет подходящих TURN-серверов");
    }
    bail!("не удалось выделить TURN-релей: {}", errors.join("; "))
}

pub enum LinkCommand {
    Send(Vec<u8>),
    SendThenClose(Vec<u8>),
    Shutdown,
}

/// Cheap-to-clone handle used by the director to push messages into a link.
#[derive(Clone)]
pub struct LinkHandle {
    tx: mpsc::UnboundedSender<LinkCommand>,
    /// Bytes handed to `send` that have not been moved into `LinkCore` yet.
    pending: Arc<AtomicUsize>,
    /// Bytes waiting in `LinkCore`'s orderly send queue beyond the window.
    core_pending: Arc<AtomicUsize>,
}

#[cfg(test)]
impl LinkHandle {
    /// Handle detached from any TURN allocation; returns queued commands.
    pub(super) fn test_pair() -> (LinkHandle, mpsc::UnboundedReceiver<LinkCommand>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (
            LinkHandle {
                tx,
                pending: Arc::new(AtomicUsize::new(0)),
                core_pending: Arc::new(AtomicUsize::new(0)),
            },
            rx,
        )
    }
}

impl LinkHandle {
    /// Queue one application message for reliable delivery.
    pub fn send(&self, message: Vec<u8>) -> Result<()> {
        let len = message.len();
        self.pending.fetch_add(len, Ordering::Relaxed);
        match self.tx.send(LinkCommand::Send(message)) {
            Ok(()) => Ok(()),
            Err(_) => {
                self.pending
                    .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
                        Some(value.saturating_sub(len))
                    })
                    .ok();
                Err(anyhow::anyhow!("соединение с участником закрыто"))
            }
        }
    }

    /// Queued bytes not yet in flight on the wire. Used to pace large uploads
    /// without overflowing the link or delaying cancellation frames.
    pub fn backlog_bytes(&self) -> usize {
        self.pending.load(Ordering::Relaxed) + self.core_pending.load(Ordering::Relaxed)
    }

    /// Queue a final message (usually `Bye`) and close once it is delivered
    /// or the grace period expires.
    pub fn send_then_close(&self, message: Vec<u8>) {
        let _ = self.tx.send(LinkCommand::SendThenClose(message));
    }

    /// Close immediately without notifying the peer.
    pub fn shutdown(&self) {
        let _ = self.tx.send(LinkCommand::Shutdown);
    }
}

/// Spawn the I/O task driving `task.allocation` and `task.receiver`.
pub fn spawn_link(task: LinkTask) -> LinkHandle {
    let LinkTask {
        allocation,
        mut receiver,
        keys,
        generation,
        link_id,
        tx,
    } = task;
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<LinkCommand>();
    let pending = Arc::new(AtomicUsize::new(0));
    let core_pending = Arc::new(AtomicUsize::new(0));
    let handle = LinkHandle {
        tx: cmd_tx,
        pending: pending.clone(),
        core_pending: core_pending.clone(),
    };
    tokio::spawn(async move {
        let pool = PacketPool::new(256);
        let mut core = LinkCore::new(keys);
        let mut ticker = tokio::time::interval(LINK_TICK);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut close_deadline: Option<Instant> = None;
        let mut closing_gracefully = false;
        let mut event_reason: Option<String> = None;
        let mut datagrams: Vec<Vec<u8>> = Vec::new();
        // Application messages waiting to enter LinkCore's bounded send
        // buffer. Decoupling the two keeps large history syncs (thousands of
        // frames) from overflowing the congestion window bookkeeping.
        let mut outbox: std::collections::VecDeque<Vec<u8>> = std::collections::VecDeque::new();
        let mut cmd_closed = false;

        loop {
            while let Some(front) = outbox.front() {
                let len = front.len();
                match core.queue_message(front) {
                    Ok(_) => {
                        outbox.pop_front();
                        pending
                            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
                                Some(value.saturating_sub(len))
                            })
                            .ok();
                    }
                    Err(_) => break,
                }
            }
            core_pending.store(core.pending_bytes(), Ordering::Relaxed);

            // Hand delivered application messages to the director.
            while let Some(message) = core.poll_received() {
                if tx
                    .send(Message::Event(Event::LinkMessage {
                        generation,
                        link_id: link_id.clone(),
                        bytes: message,
                    }))
                    .is_err()
                {
                    event_reason = Some("сервис чата остановлен".to_owned());
                    break;
                }
            }
            if event_reason.is_some() {
                break;
            }

            // Transmit new segments, retransmissions, ACKs and keepalives.
            let now = Instant::now();
            datagrams.clear();
            datagrams.extend(core.poll_transmit(now));
            for raw in datagrams.drain(..) {
                let Some(mut packet) = pool.try_acquire() else {
                    // Pool exhausted: treat as a dropped datagram; the link
                    // layer will retransmit it.
                    break;
                };
                let area = packet.read_area();
                if raw.len() > area.len() {
                    continue;
                }
                area[..raw.len()].copy_from_slice(&raw);
                if packet.set_read_len(raw.len()).is_err() {
                    continue;
                }
                if let Err(error) = allocation.send(packet).await {
                    event_reason = Some(format!("TURN: {error:#}"));
                    break;
                }
            }
            if event_reason.is_some() {
                break;
            }
            core_pending.store(core.pending_bytes(), Ordering::Relaxed);

            if closing_gracefully {
                let idle = outbox.is_empty() && core.is_idle();
                let expired = close_deadline.is_some_and(|deadline| Instant::now() >= deadline);
                if idle || expired {
                    break;
                }
            } else if core.is_dead(now) {
                event_reason = Some("соединение с участником потеряно".to_owned());
                break;
            }

            tokio::select! {
                biased;
                // The director drops its `LinkHandle` right after queueing a
                // final `SendThenClose`; keep running until the message is
                // flushed (or the grace period expires) after the channel is
                // closed. `cmd_closed` disables this branch so the loop does
                // not spin on repeated `None`s.
                cmd = cmd_rx.recv(), if !cmd_closed => match cmd {
                    Some(LinkCommand::Send(message)) if !closing_gracefully => {
                        outbox.push_back(message);
                    }
                    Some(LinkCommand::SendThenClose(message)) if !closing_gracefully => {
                        outbox.push_back(message);
                        closing_gracefully = true;
                        close_deadline = Some(Instant::now() + GRACEFUL_CLOSE_WAIT);
                    }
                    Some(LinkCommand::Shutdown) => break,
                    Some(_) => {}
                    None => cmd_closed = true,
                },
                incoming = receiver.recv() => match incoming {
                    Ok(packet) => {
                        // Tampered/spoofed datagrams are ignored by the link
                        // core; only a malformed *authenticated* stream is an
                        // error.
                        if let Err(error) = core.on_datagram(packet.as_slice(), Instant::now()) {
                            event_reason = Some(format!("ошибка канала: {error:#}"));
                            break;
                        }
                    }
                    Err(error) => {
                        if !closing_gracefully {
                            event_reason = Some(format!("TURN: {error:#}"));
                        }
                        break;
                    }
                },
                _ = ticker.tick() => {}
            }
        }

        // The I/O task is gone: queued bytes will never be sent. Reset the
        // backlog counters so upload pacing waiting on a stale handle (for
        // example a peer link replaced after a reconnect) is never blocked.
        pending.store(0, Ordering::Relaxed);
        core_pending.store(0, Ordering::Relaxed);
        allocation.deallocate().await;
        if let Some(reason) = event_reason {
            let _ = tx.send(Message::Event(Event::LinkClosed {
                generation,
                link_id,
                reason,
            }));
        }
    });
    handle
}
