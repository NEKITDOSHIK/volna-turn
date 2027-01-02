// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
//! Reliable ordered message link carried over an unreliable (lossy,
//! reordering, duplicating) datagram transport such as TURN ChannelData.
//!
//! Design: a tiny byte-stream protocol inspired by TCP.
//! * Every segment carries a byte sequence number, the receiver's cumulative
//!   ACK, an advertised receive window and optional payload.
//! * Every datagram is sealed with AES-256-GCM using a per-direction key
//!   derived from the room key; the header is authenticated as well.
//! * Retransmission uses a single retransmission timeout with exponential
//!   backoff; ACKs are sent as soon as data is received.
//! * Application messages are length-prefixed inside the ordered byte stream.
//!
//! The state machine is synchronous and takes `Instant` explicitly, so it is
//! fully deterministic and testable without real sockets or sleeping.

use super::crypto::{LinkKeys, random_bytes};
use aes_gcm::{
    Aes256Gcm, Nonce,
    aead::{Aead, KeyInit, Payload},
};
use anyhow::{Result, bail};
use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};

/// Maximum size of one application message (one link-level message).
pub const MAX_MESSAGE_BYTES: usize = 128 * 1024;

/// Fits a typical 1500-byte path MTU (and 1280-byte IPv6 minimum after TURN
/// framing) while keeping per-packet overhead low.
const MAX_SEGMENT_PAYLOAD: usize = 1100;
/// seq(4) + ack(4) + window(2) + flags(1)
const HEADER_LEN: usize = 11;
const FLAG_KEEPALIVE: u8 = 0x01;
/// Enough segments in flight for a large bandwidth-delay product, so a single
/// 44 KB attachment chunk fits into one round trip instead of stalling on the
/// old 44 KB window.
const WINDOW_SEGMENTS: usize = 512;
/// Receive buffer budget advertised through the flow-control window.
const RX_BUFFER_LIMIT: usize = 2 * 1024 * 1024;
/// Outgoing backlog limit (unsent + unacknowledged).
const TX_BUFFER_LIMIT: usize = 4 * 1024 * 1024;
const MAX_QUEUED_MESSAGES: usize = 4096;
const INITIAL_RTO: Duration = Duration::from_millis(300);
const MAX_RTO: Duration = Duration::from_millis(2000);
const ACK_DELAY: Duration = Duration::from_millis(10);
/// Idle keepalive interval. Longer than before to save battery and mobile
/// radio wakeups in always-connected personal chats; a dead link is still
/// detected after several missed keepalives and reconnected automatically.
const KEEPALIVE_INTERVAL: Duration = Duration::from_millis(8000);
/// A link with no valid incoming datagram for this long is considered dead.
pub const LINK_DEAD_AFTER: Duration = Duration::from_millis(60000);
const LINK_AAD: &[u8] = b"volna:link:v1";

struct TxSegment {
    seq: u32,
    payload: Vec<u8>,
    sent_at: Instant,
    #[allow(dead_code)]
    retransmits: u32,
}

/// Wrapping-aware comparison for 32-bit stream offsets.
fn seq_diff(a: u32, b: u32) -> i32 {
    a.wrapping_sub(b) as i32
}

pub struct LinkCore {
    tx_key: [u8; 32],
    rx_key: [u8; 32],
    tx_data: VecDeque<u8>,
    tx_next_seq: u32,
    tx_una: u32,
    tx_inflight: VecDeque<TxSegment>,
    peer_window_segments: usize,
    rto: Duration,
    ack_pending: bool,
    last_ack_sent: Option<Instant>,
    last_send: Option<Instant>,
    rx_next: u32,
    rx_ooo: BTreeMap<u32, Vec<u8>>,
    rx_ooo_bytes: usize,
    rx_bytes: Vec<u8>,
    rx_messages: VecDeque<Vec<u8>>,
    last_recv: Option<Instant>,
    created: Instant,
}

impl LinkCore {
    pub fn new(keys: LinkKeys) -> Self {
        let now = Instant::now();
        Self {
            tx_key: keys.send_key,
            rx_key: keys.recv_key,
            tx_data: VecDeque::new(),
            tx_next_seq: 0,
            tx_una: 0,
            tx_inflight: VecDeque::new(),
            peer_window_segments: WINDOW_SEGMENTS,
            rto: INITIAL_RTO,
            ack_pending: false,
            last_ack_sent: None,
            last_send: None,
            rx_next: 0,
            rx_ooo: BTreeMap::new(),
            rx_ooo_bytes: 0,
            rx_bytes: Vec::new(),
            rx_messages: VecDeque::new(),
            last_recv: None,
            created: now,
        }
    }

    /// Queue one application message for reliable delivery.
    pub fn queue_message(&mut self, message: &[u8]) -> Result<bool> {
        if message.len() > MAX_MESSAGE_BYTES {
            bail!("сообщение слоя связи слишком большое");
        }
        let backlog = self.tx_data.len()
            + self
                .tx_inflight
                .iter()
                .map(|segment| segment.payload.len())
                .sum::<usize>();
        if backlog + message.len() + 4 > TX_BUFFER_LIMIT {
            bail!("очередь отправки переполнена");
        }
        self.tx_data
            .extend((message.len() as u32).to_be_bytes().iter().copied());
        self.tx_data.extend(message.iter().copied());
        Ok(true)
    }

    /// Feed one received datagram. Authentication failures are silently
    /// dropped (spoofed/corrupted UDP datagrams); a validly authenticated but
    /// malformed stream is a hard error.
    pub fn on_datagram(&mut self, raw: &[u8], now: Instant) -> Result<()> {
        if raw.len() < 12 + HEADER_LEN + 16 {
            return Ok(());
        }
        let (nonce, ciphertext) = raw.split_at(12);
        let Ok(nonce) = <[u8; 12]>::try_from(nonce) else {
            return Ok(());
        };
        let cipher = Aes256Gcm::new_from_slice(&self.rx_key)
            .map_err(|_| anyhow::anyhow!("некорректный ключ канала"))?;
        let Ok(plain) = cipher.decrypt(
            &Nonce::from(nonce),
            Payload {
                msg: ciphertext,
                aad: LINK_AAD,
            },
        ) else {
            return Ok(());
        };
        if plain.len() < HEADER_LEN {
            bail!("пакет канала короче заголовка");
        }
        let seq = u32::from_be_bytes(plain[0..4].try_into().expect("4 bytes"));
        let ack = u32::from_be_bytes(plain[4..8].try_into().expect("4 bytes"));
        let window = u16::from_be_bytes(plain[8..10].try_into().expect("2 bytes")) as usize;
        let flags = plain[10];
        let payload = &plain[HEADER_LEN..];

        self.last_recv = Some(now);
        self.peer_window_segments = window.clamp(1, WINDOW_SEGMENTS);

        // Cumulative acknowledgement: everything below `ack` is delivered.
        if seq_diff(ack, self.tx_una) > 0 && seq_diff(ack, self.tx_next_seq) <= 0 {
            while let Some(front) = self.tx_inflight.front() {
                let end = front.seq.wrapping_add(front.payload.len() as u32);
                if seq_diff(end, ack) <= 0 {
                    self.tx_inflight.pop_front();
                } else {
                    break;
                }
            }
            self.tx_una = ack;
            self.rto = INITIAL_RTO;
        }

        if payload.is_empty() {
            let _ = flags; // keepalive / pure ACK
            return Ok(());
        }
        // Any data segment (new, duplicate or out of order) needs an ACK.
        self.ack_pending = true;
        if seq == self.rx_next {
            self.rx_bytes.extend_from_slice(payload);
            self.rx_next = self.rx_next.wrapping_add(payload.len() as u32);
            loop {
                let next = self.rx_next;
                let Some(buffered) = self.rx_ooo.remove(&next) else {
                    break;
                };
                self.rx_ooo_bytes = self.rx_ooo_bytes.saturating_sub(buffered.len());
                self.rx_bytes.extend_from_slice(&buffered);
                self.rx_next = self.rx_next.wrapping_add(buffered.len() as u32);
            }
            self.extract_messages()?;
        } else if seq_diff(seq, self.rx_next) > 0 {
            let ahead = seq_diff(seq, self.rx_next) as usize;
            if ahead <= RX_BUFFER_LIMIT
                && !self.rx_ooo.contains_key(&seq)
                && self.rx_ooo_bytes + payload.len() <= RX_BUFFER_LIMIT
            {
                self.rx_ooo.insert(seq, payload.to_vec());
                self.rx_ooo_bytes += payload.len();
            }
        }
        Ok(())
    }

    fn extract_messages(&mut self) -> Result<()> {
        loop {
            if self.rx_messages.len() >= MAX_QUEUED_MESSAGES {
                break;
            }
            if self.rx_bytes.len() < 4 {
                break;
            }
            let length = u32::from_be_bytes(self.rx_bytes[0..4].try_into().expect("4 bytes")) as usize;
            if length > MAX_MESSAGE_BYTES {
                bail!("некорректная длина сообщения канала: {length}");
            }
            if self.rx_bytes.len() < 4 + length {
                break;
            }
            let message = self.rx_bytes[4..4 + length].to_vec();
            self.rx_bytes.drain(..4 + length);
            self.rx_messages.push_back(message);
        }
        Ok(())
    }

    /// Produce all datagrams that should be sent now: new segments within the
    /// window, retransmissions whose timer expired, pending ACKs and a
    /// keepalive when the link has been idle.
    pub fn poll_transmit(&mut self, now: Instant) -> Vec<Vec<u8>> {
        let mut out: Vec<Vec<u8>> = Vec::new();
        let ack = self.rx_next;
        let window = self.advertised_window();
        let tx_key = self.tx_key;

        let max_inflight = WINDOW_SEGMENTS.min(self.peer_window_segments.max(4));
        while !self.tx_data.is_empty() && self.tx_inflight.len() < max_inflight {
            let length = self.tx_data.len().min(MAX_SEGMENT_PAYLOAD);
            let payload: Vec<u8> = self.tx_data.drain(..length).collect();
            let seq = self.tx_next_seq;
            self.tx_next_seq = self.tx_next_seq.wrapping_add(length as u32);
            out.push(build_datagram(&tx_key, seq, ack, window, 0, &payload));
            self.tx_inflight.push_back(TxSegment {
                seq,
                payload,
                sent_at: now,
                retransmits: 0,
            });
        }

        let rto = self.rto;
        let mut timed_out = false;
        for segment in self.tx_inflight.iter_mut() {
            if now.saturating_duration_since(segment.sent_at) >= rto {
                out.push(build_datagram(
                    &tx_key,
                    segment.seq,
                    ack,
                    window,
                    0,
                    &segment.payload,
                ));
                segment.sent_at = now;
                segment.retransmits = segment.retransmits.saturating_add(1);
                timed_out = true;
            }
        }
        if timed_out {
            self.rto = (self.rto * 2).min(MAX_RTO);
        }

        if self.ack_pending
            && self
                .last_ack_sent
                .is_none_or(|sent| now.saturating_duration_since(sent) >= ACK_DELAY)
        {
            out.push(build_datagram(&tx_key, self.tx_next_seq, ack, window, 0, &[]));
            self.ack_pending = false;
            self.last_ack_sent = Some(now);
        }

        let idle = self
            .last_send
            .is_none_or(|sent| now.saturating_duration_since(sent) >= KEEPALIVE_INTERVAL);
        if idle && out.is_empty() {
            out.push(build_datagram(
                &tx_key,
                self.tx_next_seq,
                ack,
                window,
                FLAG_KEEPALIVE,
                &[],
            ));
        }
        if !out.is_empty() {
            self.last_send = Some(now);
        }
        out
    }

    fn advertised_window(&self) -> u16 {
        let used = self.rx_bytes.len() + self.rx_ooo_bytes;
        let free = RX_BUFFER_LIMIT.saturating_sub(used);
        (free / MAX_SEGMENT_PAYLOAD).clamp(1, WINDOW_SEGMENTS) as u16
    }

    pub fn poll_received(&mut self) -> Option<Vec<u8>> {
        self.rx_messages.pop_front()
    }

    /// True when nothing valid was received from the peer for too long.
    pub fn is_dead(&self, now: Instant) -> bool {
        let reference = self.last_recv.unwrap_or(self.created);
        now.saturating_duration_since(reference) > LINK_DEAD_AFTER
    }

    /// True once at least one valid datagram was received from the peer.
    pub fn is_connected(&self) -> bool {
        self.last_recv.is_some()
    }

    /// Bytes waiting in the orderly send queue (excluding segments already in
    /// flight, which the window/retransmission logic is actively draining).
    pub fn pending_bytes(&self) -> usize {
        self.tx_data.len()
    }

    /// True when there is nothing left to send and nothing unacknowledged.
    pub fn is_idle(&self) -> bool {
        self.tx_data.is_empty() && self.tx_inflight.is_empty() && !self.ack_pending
    }
}

fn build_datagram(
    tx_key: &[u8; 32],
    seq: u32,
    ack: u32,
    window: u16,
    flags: u8,
    payload: &[u8],
) -> Vec<u8> {
    let mut plain = Vec::with_capacity(HEADER_LEN + payload.len());
    plain.extend_from_slice(&seq.to_be_bytes());
    plain.extend_from_slice(&ack.to_be_bytes());
    plain.extend_from_slice(&window.to_be_bytes());
    plain.push(flags);
    plain.extend_from_slice(payload);
    let nonce_bytes: [u8; 12] = random_bytes();
    let cipher = Aes256Gcm::new_from_slice(tx_key).expect("32-byte key");
    let ciphertext = cipher
        .encrypt(
            &Nonce::from(nonce_bytes),
            Payload {
                msg: &plain,
                aad: LINK_AAD,
            },
        )
        .expect("AES-GCM encryption with valid nonce");
    let mut out = Vec::with_capacity(12 + ciphertext.len());
    out.extend_from_slice(&nonce_bytes);
    out.extend_from_slice(&ciphertext);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rooms::crypto::derive_link_keys;

    /// Deterministic LCG so the lossy network simulation is reproducible.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            self.0 >> 11
        }
        fn below(&mut self, bound: u64) -> u64 {
            self.next() % bound.max(1)
        }
    }

    struct InFlight {
        due: Instant,
        to_b: bool,
        raw: Vec<u8>,
    }

    fn lossy_channel_delivers_messages_in_order() {
        let room_key = [42u8; 32];
        let owner_keys = derive_link_keys(&room_key, "guest-1", "owner-1");
        let guest_keys = crate::rooms::crypto::link_keys_for_guest(&room_key, "guest-1", "owner-1");
        let mut a = LinkCore::new(owner_keys);
        let mut b = LinkCore::new(guest_keys);
        let base = Instant::now();
        // Both cores stamp `created` with Instant::now() close to `base`.
        let mut now = base;
        let mut rng = Rng(0xC0FFEE);

        let big: Vec<u8> = (0..40_000u32).map(|index| (index % 251) as u8).collect();
        a.queue_message(b"hello").unwrap();
        a.queue_message(&big).unwrap();
        a.queue_message(b"world").unwrap();
        b.queue_message(b"reply-from-guest").unwrap();

        let mut wire: Vec<InFlight> = Vec::new();
        let mut got_b: Vec<Vec<u8>> = Vec::new();
        let mut got_a: Vec<Vec<u8>> = Vec::new();
        let mut delivered_any = false;

        let mut step = 0u32;
        while now.saturating_duration_since(base) < Duration::from_secs(60)
            && (got_b.len() < 3 || got_a.len() < 1 || !delivered_any)
        {
            // Blackout for the first 600ms: forces retransmission timeouts.
            let blackout = now.saturating_duration_since(base) < Duration::from_millis(600);
            for raw in a.poll_transmit(now) {
                if blackout || rng.below(100) < 20 {
                    continue; // dropped
                }
                let copies = if rng.below(100) < 10 { 2 } else { 1 };
                for _ in 0..copies {
                    wire.push(InFlight {
                        due: now + Duration::from_millis(5 + rng.below(55)),
                        to_b: true,
                        raw: raw.clone(),
                    });
                }
            }
            for raw in b.poll_transmit(now) {
                if blackout || rng.below(100) < 20 {
                    continue;
                }
                let copies = if rng.below(100) < 10 { 2 } else { 1 };
                for _ in 0..copies {
                    wire.push(InFlight {
                        due: now + Duration::from_millis(5 + rng.below(55)),
                        to_b: false,
                        raw: raw.clone(),
                    });
                }
            }
            // Deliver everything that is due; shuffle order by due-time ties.
            let mut index = 0;
            while index < wire.len() {
                if wire[index].due <= now {
                    let packet = wire.swap_remove(index);
                    delivered_any = true;
                    if packet.to_b {
                        b.on_datagram(&packet.raw, now).unwrap();
                    } else {
                        a.on_datagram(&packet.raw, now).unwrap();
                    }
                } else {
                    index += 1;
                }
            }
            while let Some(message) = b.poll_received() {
                got_b.push(message);
            }
            while let Some(message) = a.poll_received() {
                got_a.push(message);
            }
            step = step.wrapping_add(1);
            now += Duration::from_millis(4);
            assert!(step < 100_000, "link did not converge");
        }

        assert_eq!(got_b.len(), 3, "all owner messages delivered");
        assert_eq!(got_b[0], b"hello");
        assert_eq!(got_b[1], big);
        assert_eq!(got_b[2], b"world");
        assert_eq!(got_a, vec![b"reply-from-guest".to_vec()]);
        // Once everything is delivered the link drains its retransmission queue.
        let end = now + Duration::from_secs(5);
        let mut at = now;
        while at < end && !(a.is_idle() && b.is_idle()) {
            for raw in a.poll_transmit(at) {
                b.on_datagram(&raw, at).unwrap();
            }
            for raw in b.poll_transmit(at) {
                a.on_datagram(&raw, at).unwrap();
            }
            at += Duration::from_millis(10);
        }
        assert!(a.is_idle(), "owner link drains");
        assert!(b.is_idle(), "guest link drains");
        assert!(!a.is_dead(at) && !b.is_dead(at));
    }

    #[test]
    fn lossy_reordering_duplicating_channel_is_reliable() {
        lossy_channel_delivers_messages_in_order();
    }

    #[test]
    fn tampered_or_foreign_datagrams_are_ignored() {
        let room_key = [7u8; 32];
        let owner_keys = derive_link_keys(&room_key, "g", "o");
        let other_keys = derive_link_keys(&[8u8; 32], "g", "o");
        let mut a = LinkCore::new(owner_keys.clone());
        let mut b = LinkCore::new(crate::rooms::crypto::link_keys_for_guest(&room_key, "g", "o"));
        let mut stranger = LinkCore::new(other_keys);
        let now = Instant::now();
        a.queue_message(b"secret").unwrap();
        let datagrams = a.poll_transmit(now);
        assert!(!datagrams.is_empty());

        let mut tampered = datagrams[0].clone();
        let last = tampered.len() - 1;
        tampered[last] ^= 0x55;
        b.on_datagram(&tampered, now).unwrap();
        assert!(b.poll_received().is_none());
        // Proper datagram still works after tampered one.
        b.on_datagram(&datagrams[0], now).unwrap();
        assert_eq!(b.poll_received().as_deref(), Some(&b"secret"[..]));

        // A datagram from a stranger (different keys) is dropped, not fatal.
        stranger.queue_message(b"evil").unwrap();
        let evil = stranger.poll_transmit(now);
        for raw in evil {
            b.on_datagram(&raw, now).unwrap();
        }
        assert!(b.poll_received().is_none());
    }

    #[test]
    fn message_size_limit_is_enforced() {
        let mut a = LinkCore::new(derive_link_keys(&[1u8; 32], "g", "o"));
        assert!(a.queue_message(&vec![0u8; MAX_MESSAGE_BYTES + 1]).is_err());
        assert!(a.queue_message(&vec![0u8; MAX_MESSAGE_BYTES]).is_ok());
    }
}
