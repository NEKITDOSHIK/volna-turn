// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
//! Messages exchanged between the UI-facing [`super::service::ChatService`],
//! the director actor and the background I/O tasks.

use super::crypto::{KeyPair, LinkKeys};
use super::room::RoomLink;
use super::signaling::SignalHandle;
use super::store::LocalStore;
use super::turn_link::LinkHandle;
use crate::net::turn::TurnAllocation;
use crate::vk::CallJoin;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot};

/// Everything the director actor accepts. Commands come from the frontend,
/// events from background tasks.
pub enum Message {
    Command(Command),
    Event(Event),
}

pub enum Command {
    CreateRoom {
        access_token: String,
        link: Option<String>,
        nickname: String,
        password: String,
        reply: oneshot::Sender<Result<(), String>>,
    },
    JoinRoom {
        access_token: String,
        link: String,
        nickname: String,
        password: String,
        reply: oneshot::Sender<Result<(), String>>,
    },
    Approve {
        instance_id: String,
        reply: oneshot::Sender<Result<(), String>>,
    },
    Reject {
        instance_id: String,
        reply: oneshot::Sender<Result<(), String>>,
    },
    SendText {
        text: String,
        reply: oneshot::Sender<Result<(), String>>,
    },
    SendAttachment {
        kind: String,
        name: String,
        mime: String,
        data: Vec<u8>,
        duration_ms: u64,
        reply: oneshot::Sender<Result<(), String>>,
    },
    CancelUpload {
        upload_id: String,
        reply: oneshot::Sender<Result<(), String>>,
    },
    RoomAction {
        action: String,
        target: String,
        flag: bool,
        reply: oneshot::Sender<Result<(), String>>,
    },
    Disconnect {
        reply: oneshot::Sender<Result<(), String>>,
    },
}

pub enum Event {
    /// One chunk of an outgoing attachment is ready to be sealed, stored and
    /// relayed by the director.
    UploadChunk {
        generation: u64,
        upload_id: String,
        chunk: super::protocol::AttachmentChunk,
        sent_at_ms: u64,
        /// Completed by the director once the chunk is sealed and handed to
        /// the links; the upload task uses it for backpressure.
        ack: oneshot::Sender<()>,
    },
    /// Owner preparation finished (VK call joined, signaling connected,
    /// local store persisted).
    OwnerPrepared {
        generation: u64,
        result: Result<OwnerPrepared, String>,
    },
    /// Guest preparation finished (VK call joined, signaling connected,
    /// relay allocated, join request sent).
    GuestPrepared {
        generation: u64,
        result: Result<GuestPrepared, String>,
    },
    /// Guest bound its TURN relay to the owner's relay and the link task runs.
    GuestLinkReady {
        generation: u64,
        result: Result<GuestConnected, String>,
    },
    /// Owner allocated a relay for an approved guest, bound it and sent
    /// `JoinApproved`.
    ApproveReady {
        generation: u64,
        instance_id: String,
        ready: ApprovedReady,
    },
    ApproveFailed {
        generation: u64,
        instance_id: String,
        reason: String,
    },
    SignalingCustomData {
        generation: u64,
        blob: String,
    },
    SignalingClosed {
        generation: u64,
        reason: String,
    },
    SignalingReconnected {
        generation: u64,
        result: Result<SignalHandle, String>,
    },
    /// A newly joined member allocated a relay to initiate a direct mesh link
    /// to an existing peer.
    PeerAllocated {
        generation: u64,
        target_id: String,
        result: Result<(Arc<TurnAllocation>, SocketAddr), String>,
    },
    /// The initiator bound its relay to the peer's relay and started the link.
    PeerLinkReady {
        generation: u64,
        peer_id: String,
        instance_id: String,
        nickname: String,
        result: Result<GuestConnected, String>,
    },
    /// An existing member accepted a `PeerJoin`, bound its relay to the
    /// joiner's relay and sent `PeerReady`.
    PeerAcceptReady {
        generation: u64,
        peer_id: String,
        instance_id: String,
        nickname: String,
        link: LinkHandle,
        relay_addr: SocketAddr,
    },
    PeerAcceptFailed {
        generation: u64,
        peer_id: String,
        reason: String,
    },
    /// One complete application message arrived over a reliable link.
    LinkMessage {
        generation: u64,
        link_id: String,
        bytes: Vec<u8>,
    },
    LinkClosed {
        generation: u64,
        link_id: String,
        reason: String,
    },
}

pub struct OwnerPrepared {
    pub call: CallJoin,
    pub link: RoomLink,
    pub password_key: [u8; 32],
    pub owner_signal_id: String,
    pub signal: SignalHandle,
    pub store: LocalStore,
}

pub struct GuestPrepared {
    pub call: CallJoin,
    pub link: RoomLink,
    pub password_key: [u8; 32],
    pub instance_id: String,
    pub nickname: String,
    pub keys: KeyPair,
    pub signal: SignalHandle,
    pub allocation: Arc<TurnAllocation>,
    pub relay_addr: SocketAddr,
    /// Password-sealed `JoinRequest` blob already sent; the director resends
    /// it periodically until approval.
    pub request_blob: String,
    pub store: LocalStore,
    /// Returning personal-chat member: go straight to Connected without
    /// sending a join request.
    pub resume: bool,
    pub personal: bool,
}

pub struct GuestConnected {
    pub peer_id: String,
    pub link: LinkHandle,
}

pub struct ApprovedReady {
    pub guest_id: String,
    pub instance_id: String,
    pub nickname: String,
    pub member_key: String,
    pub guest_relay_addr: SocketAddr,
    pub link: LinkHandle,
    /// The sealed `JoinApproved` blob; resent if the guest repeats its
    /// request (the first one may have been lost in VK signaling).
    pub approval_blob: String,
}

/// Parameters for creating a link task. Keys are already oriented for this
/// side of the link.
pub struct LinkTask {
    pub allocation: Arc<TurnAllocation>,
    pub receiver: crate::net::turn::TurnReceiver,
    pub keys: LinkKeys,
    pub generation: u64,
    pub link_id: String,
    pub tx: mpsc::UnboundedSender<Message>,
}
