//! The headers manager's way to the header task (PLAN-r1 §2.2.3, §2.12): its batches go in
//! through the ingress, in order, each with its connection's [`PeerId`]; the task's replies come
//! back here, as the one request and the one misbehaviour choke point.

use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::Arc;

use dash_chain::PeerId;
use dashcore::network::message::NetworkMessage;
use dashcore::network::message_blockdata::GetHeadersMessage;
use tokio::sync::watch;

use crate::bridge::headers::{block_hash_from_base, BridgedHeaders};
use crate::client::chain::{
    Asked, HeaderIngress, HeaderMisbehaviour, HeaderSyncState, IngressReplies, Offered, Refused,
    Round,
};
use crate::error::{SyncError, SyncResult};
use crate::network::NetworkManager;

/// The header task's ingress, its replies and its published state, as the headers manager uses
/// them.
pub(crate) struct ChainIo {
    ingress: HeaderIngress,
    replies: IngressReplies,
    status: watch::Receiver<HeaderSyncState>,
    /// Each connected peer's id, new for each connection: a reconnect is another peer.
    ids: HashMap<SocketAddr, PeerId>,
    peers: HashMap<PeerId, SocketAddr>,
    next: i64,
    /// Batches not handed over yet, in order: none is offered while the ingress keeps one, so
    /// the ingress never drops a batch the pipeline has let go.
    waiting: VecDeque<(PeerId, BridgedHeaders, Option<Round>)>,
    /// Batches handed to the ingress, and the task's replies taken: one for each.
    offered: u64,
    answered: u64,
}

impl ChainIo {
    #[cfg_attr(not(test), expect(dead_code, reason = "the client wires the chain in at the flip"))]
    pub(crate) fn new(
        ingress: HeaderIngress,
        replies: IngressReplies,
        status: watch::Receiver<HeaderSyncState>,
    ) -> Self {
        Self {
            ingress,
            replies,
            status,
            ids: HashMap::new(),
            peers: HashMap::new(),
            next: 0,
            waiting: VecDeque::new(),
            offered: 0,
            answered: 0,
        }
    }

    /// The published state, copied: no borrow outlives the call.
    pub(super) fn status(&self) -> HeaderSyncState {
        *self.status.borrow()
    }

    /// What a `getheaders` asks now, for its [`Round`].
    pub(super) fn asked(&self) -> Asked {
        self.status().asked()
    }

    fn id(&mut self, addr: SocketAddr) -> PeerId {
        if let Some(id) = self.ids.get(&addr) {
            return *id;
        }
        self.next += 1;
        let id = PeerId(self.next);
        self.ids.insert(addr, id);
        self.peers.insert(id, addr);
        id
    }

    /// Ends `addr`'s connection: its replies still to come are neither answered nor scored. Its
    /// batches waiting stay: the pipeline has moved past them.
    pub(super) fn forget(&mut self, addr: &SocketAddr) {
        if let Some(id) = self.ids.remove(addr) {
            self.peers.remove(&id);
        }
    }

    /// Hands `headers` from `addr` to the task after those waiting, with `round` for the sync
    /// peer's reply.
    pub(super) fn offer(
        &mut self,
        addr: SocketAddr,
        headers: BridgedHeaders,
        round: Option<Round>,
    ) -> SyncResult<()> {
        let id = self.id(addr);
        self.waiting.push_back((id, headers, round));
        self.hand_over()
    }

    fn hand_over(&mut self) -> SyncResult<()> {
        self.ingress.resume().map_err(stopped)?;
        while !self.ingress.holding() {
            let Some((id, headers, round)) = self.waiting.pop_front() else {
                break;
            };
            let offered = match round {
                Some(round) => self.ingress.reply(id, headers, round),
                None => self.ingress.offer(id, headers),
            };
            if offered.map_err(stopped)? == Offered::Dropped {
                return Err(SyncError::InvalidState("the header ingress dropped a batch".into()));
            }
            self.offered += 1;
        }
        Ok(())
    }

    /// Whether the task has answered every batch: its published state follows them all.
    pub(super) fn settled(&self) -> bool {
        self.waiting.is_empty() && self.answered == self.offered
    }

    /// A peer announced a hash the chain does not hold: published before this returns.
    pub(super) fn unknown_hash(&self) {
        self.ingress.unknown_hash();
    }

    /// Hands over what waits and answers the task's replies: an unconnecting batch's
    /// `getheaders` to its peer, and each misbehaviour reported once.
    pub(super) async fn drain(&mut self, network: &Arc<dyn NetworkManager>) -> SyncResult<()> {
        self.hand_over()?;
        while let Ok(answer) = self.replies.try_recv() {
            self.answered += 1;
            let reply = answer.reply.map_err(|e| SyncError::InvalidState(e.to_string()))?;
            let Some(&addr) = self.peers.get(&answer.peer) else {
                continue;
            };
            if let Some(Refused::Unconnecting {
                locator,
            }) = &reply.refused
            {
                let locator = locator.iter().map(block_hash_from_base).collect();
                let get = GetHeadersMessage::new(locator, dashcore::BlockHash::all_zeros());
                network.send_to(addr, NetworkMessage::GetHeaders(get)).await;
            }
            if let Some(m) = reply.misbehaviour {
                report_header_misbehaviour(network, addr, m).await;
            }
        }
        Ok(())
    }
}

/// The one misbehaviour choke point (PLAN-r1 §2.2.3, rule 1): every weight is logged, and only
/// weight 100 bans, until SB16 S4 adds scores.
pub(super) async fn report_header_misbehaviour(
    network: &Arc<dyn NetworkManager>,
    addr: SocketAddr,
    m: HeaderMisbehaviour,
) {
    tracing::warn!("peer {addr} misbehaved with headers: {} (weight {})", m.reason, m.weight);
    if m.weight >= 100 {
        network.ban_peer(addr).await;
    }
}

fn stopped(e: crate::error::SpvError) -> SyncError {
    SyncError::InvalidState(format!("header task: {e}"))
}
