//! Inventory relay: each peer's known filter, transaction trickle queue, BIP35 replies,
//! privacy-gated transaction serving and `SendMessages` section 8's shared inventory batch.
//!
//! Dash builds every peer's `TxRelay` (np:446), so `GetInvRelay()` is never null: every peer has
//! an [`InvRelay`], in a leaf cell shared by the peer map's slot and the state like `block_inv`.
//! [`relay_inv`] reaches every peer while the actor holds the source's state: state → map → cell.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use dash_coinjoin::relay::{DsqRelay, WantsDsq as QueueWish, dsq_relay};
use dash_consensus::tx::max_block_size;
use dash_consensus::{CoreSerialize, Tx, TxRef};
use dash_evo::locks::RecoveredSig;
use dash_num::Hash256;
use dash_p2p::bloom::RollingBloom;
use dash_p2p::policy::{self, Throw};
use dash_p2p::{CommandString, NetCore, OutMsg, PeerHandle, PeerId};
use dash_p2p_core::{DsQueue, InvType, Inventory};
use dash_primitives::TxHash;
use dash_types::Hashable;
use dash_types::Numeric;
use parking_lot::Mutex;

use super::eviction::fully_connected;
use super::logic::out_msg;
use super::logic::{PeerLogic, PeerMap, PeerSlot};
use super::peer::PeerState;
use super::peer::WantsDsq;
use super::recsig::{
    RecsigPush, peer_reconstructs_islock_from_recsig, proactive_relay, qsigrec_msg, recsig_relay,
};
use super::registry::HandlerCx;
use super::seams::{InvBatch, TxInfo, TxPool};
use super::sync::INBOUND_INVENTORY_BROADCAST_INTERVAL_S;

/// The size of Core's `m_tx_inventory_known_filter`.
// Core: net_processing.cpp:314
const KNOWN_FILTER_ELEMENTS: u32 = 50_000;
/// Its false-positive rate.
const KNOWN_FILTER_FP_RATE: f64 = 0.000_001;

/// Core's `INVENTORY_BROADCAST_PER_SECOND`.
// Core: v24.0.2 src/net_processing.cpp:196
const INVENTORY_BROADCAST_PER_SECOND: u64 = 7;
/// Core's `INVENTORY_BROADCAST_MAX_PER_1MB_BLOCK`.
// Core: v24.0.2 src/net_processing.cpp:198
const INVENTORY_BROADCAST_MAX_PER_1MB_BLOCK: u64 =
    4 * INVENTORY_BROADCAST_PER_SECOND * INBOUND_INVENTORY_BROADCAST_INTERVAL_S as u64;

/// `INVENTORY_BROADCAST_MAX_PER_1MB_BLOCK * MaxBlockSize() / 1_000_000` with DIP0001 active.
// Core: v24.0.2 src/net_processing.cpp:6695; consensus/consensus.h:12 MaxBlockSize
const fn inventory_broadcast_base() -> usize {
    (INVENTORY_BROADCAST_MAX_PER_1MB_BLOCK * max_block_size(true) as u64 / 1_000_000) as usize
}

/// One trickle's cap: the base term, plus 5 per 1000 still queued, and at most 1000.
// Core: v24.0.2 src/net_processing.cpp:6695-6696
fn inventory_broadcast_max(queued: usize) -> usize {
    (inventory_broadcast_base() + queued / 1000 * 5).min(1000)
}

/// Core's `TxRelay` members under `m_tx_inventory_mutex`.
#[derive(Debug)]
pub struct InvRelay {
    /// The filter's tweak, `InitializeNode`'s second draw.
    tweak: u32,
    /// Core's `m_tx_relay` exists (`SetTxRelay`), mirrored from `PeerState::tx_relay` so
    /// transaction relay reads it under this leaf lock alone.
    pub tx_relay_enabled: bool,
    /// `m_next_inv_send_time != 0s`: the first trickle time has been drawn.
    pub started: bool,
    /// `m_tx_inventory_known_filter`, allocated at its first insert (D10).
    known: Option<RollingBloom>,
    /// `vInventoryOtherToSend`.
    other_to_send: Vec<Inventory>,
    /// `TxRelay::m_tx_inventory_to_send`, keyed by stable txid, under the same leaf lock
    /// as the known-inventory filter.
    pub tx_inventory_to_send: BTreeSet<TxHash>,
    /// `TxRelay::m_tx_inventory_immediate`: InstantSend-locked transactions to announce at the
    /// next pass, without waiting for a trickle.
    // Core: v24.1.0-rc.3 net_processing.cpp:330-331
    pub locked_to_send: Vec<TxHash>,
}

/// A peer's [`InvRelay`] (Core's `m_tx_inventory_mutex`): a leaf lock.
pub type InvRelayCell = Arc<Mutex<InvRelay>>;

impl InvRelay {
    /// An empty relay state whose filter will use `tweak`.
    pub fn new(tweak: u32) -> Self {
        Self {
            tweak,
            tx_relay_enabled: false,
            started: false,
            known: None,
            other_to_send: Vec::new(),
            tx_inventory_to_send: BTreeSet::new(),
            locked_to_send: Vec::new(),
        }
    }

    /// Whether the known filter holds `hash`.
    pub fn is_known(&self, hash: &[u8; 32]) -> bool {
        self.known.as_ref().is_some_and(|f| f.contains(hash))
    }

    /// `m_tx_inventory_known_filter.insert(hash)` (Core's `AddKnownInv`, np:1180-1187).
    pub fn add_known(&mut self, hash: &[u8; 32]) {
        let tweak = self.tweak;
        self.known
            .get_or_insert_with(|| {
                RollingBloom::new(KNOWN_FILTER_ELEMENTS, KNOWN_FILTER_FP_RATE, tweak)
            })
            .insert(hash);
    }

    pub(super) fn finalize(&mut self) {
        self.tx_relay_enabled = false;
        self.started = false;
        self.known = None;
        self.other_to_send.clear();
        self.tx_inventory_to_send.clear();
        self.locked_to_send.clear();
    }

    /// Core v24.0.0 `src/net_processing.cpp:1228-1257`, `PushInv`.
    pub fn push_inv(&mut self, peer: PeerId, inv: &Inventory) {
        if inv.inv_type() == InvType::Block {
            tracing::info!("PushInv -- WARNING: using PushInv for BLOCK inv, peer={peer}");
            return;
        }
        let tx = matches!(inv.inv_type(), InvType::Tx | InvType::Dstx);
        if tx && !self.started {
            return;
        }
        if self.is_known(&inv.inv_hash().to_lendian()) {
            tracing::debug!(target: "net", "PushInv -- skipping known inv: {} peer={peer}", super::logic::CoreInv(inv));
            return;
        }
        tracing::debug!(target: "net", "PushInv -- adding new inv: {} peer={peer}", super::logic::CoreInv(inv));
        if tx {
            self.tx_inventory_to_send.insert(TxHash::from_lendian(inv.inv_hash().to_lendian()));
        } else {
            self.other_to_send.push(*inv);
        }
    }

    /// Section 8's loop over `vInventoryOtherToSend`: skips what the peer may not get or already
    /// knows, records the rest as known and appends it to `batch`; the queue is emptied.
    /// `block_relay_only` is the peer's `IsBlockRelayOnly()`.
    // Core: net_processing.cpp:6744-6766
    pub fn send_other(
        &mut self,
        batch: &mut InvBatch<'_>,
        relay_txs: bool,
        block_relay_only: bool,
    ) {
        let send_is = relay_txs && !block_relay_only;
        for inv in std::mem::take(&mut self.other_to_send) {
            let cmd = inv.inv_type().command();
            if !relay_txs && cmd.is_some_and(|c| policy::violates_blocks_only(&c)) {
                continue;
            }
            let hash = inv.inv_hash().to_lendian();
            if self.is_known(&hash) {
                continue;
            }
            if !send_is && inv.inv_type() == InvType::IsdLock {
                continue;
            }
            self.add_known(&hash);
            batch.push(inv);
        }
    }
}

/// Whether queuing `inv` wakes the message thread, so that it goes out now instead of after the
/// thread's idle wait: InstantSend locks and ChainLocks, which others wait for. A deliberate
/// difference, in time only: dashd's thread sends them after its wait.
pub(super) fn wakes(inv: &Inventory) -> bool {
    matches!(inv.inv_type(), InvType::IsdLock | InvType::ClSig)
}

/// Core's `RelayInv`: `PushInv` to every peer in the map (D11). Peers that connected but whose
/// state is not in the map yet, or has left it, are skipped, as Core's `m_peer_map` skips them.
// Core: net_processing.cpp:2546-2553 PeerManagerImpl::RelayInv
pub fn relay_inv(peers: &PeerMap, inv: &Inventory) {
    for (id, slot) in peers.lock().iter() {
        slot.inv_relay.lock().push_inv(*id, inv);
    }
}

/// The object used to decide whether a filtered relay is relevant to a peer.
pub enum Related<'a> {
    /// Test and update the peer's bloom filter with a full transaction.
    Tx(&'a Tx),
    /// Test the peer's bloom filter with a transaction hash only.
    Hash(TxHash),
}

/// Core's `RelayInvFiltered`, including the recsig reconstruction suppression for ISDLOCK. A
/// lock's transaction is announced with it, at once, if the `pool` has it; a version-2 asset
/// unlock waits for its trickle. The caller must hold no peer state lock.
// Core: v24.1.0-rc.3 net_processing.cpp:2806-2882
pub fn relay_inv_filtered(
    core: &NetCore,
    peers: &PeerMap,
    pool: &dyn TxPool,
    inv: &Inventory,
    related: Related<'_>,
) {
    let locked = match related {
        Related::Tx(tx)
            if inv.inv_type() == InvType::IsdLock
                && !tx.is_asset_unlock_with_stable_txid()
                && pool.exists(&tx.txid()) =>
        {
            Some(tx.txid())
        }
        _ => None,
    };
    for peer in core.peers().iter().filter(|peer| peer.can_relay()) {
        let Some(slot) = peers.lock().get(&peer.id()).cloned() else {
            continue;
        };
        let mut state = slot.state.lock();
        if !state.relay_txs {
            continue;
        }
        let relevant = match related {
            Related::Tx(tx) => {
                state.bloom.as_mut().is_none_or(|filter| filter.is_relevant_and_update(tx))
            }
            Related::Hash(hash) => {
                state.bloom.as_ref().is_none_or(|filter| filter.contains(hash.as_bytes()))
            }
        };
        if !relevant {
            continue;
        }
        if let Some(txid) = locked {
            let mut relay = slot.inv_relay.lock();
            if relay.started && !relay.is_known(&txid.to_lendian()) {
                relay.locked_to_send.push(txid);
            }
        }
        if inv.inv_type() == InvType::IsdLock
            && peer_reconstructs_islock_from_recsig(
                state.wants_recsigs,
                &peer.verified_proreg_hash(),
            )
        {
            continue;
        }
        drop(state);
        slot.inv_relay.lock().push_inv(peer.id(), inv);
    }
}

/// Relays a queue according to each peer's negotiated `senddsq` mode.
/// The caller must hold no peer state lock.
// Core v24.0.0: net_processing.cpp:2560-2585.
pub fn relay_dsq(core: &NetCore, peers: &PeerMap, dsq: &DsQueue) {
    let inv = Inventory::new(InvType::Dsq, dsq.hash());
    let slots: Vec<_> = peers.lock().iter().map(|(id, slot)| (*id, slot.clone())).collect();
    let mut send_all = Vec::new();
    for (id, slot) in slots {
        let wants = match slot.state.lock().wants_dsq {
            WantsDsq::None => QueueWish::None,
            WantsDsq::Inv => QueueWish::Inv,
            WantsDsq::All => QueueWish::All,
        };
        match dsq_relay(wants) {
            DsqRelay::Skip => {}
            DsqRelay::Inv => slot.inv_relay.lock().push_inv(id, &inv),
            DsqRelay::Message => send_all.push(id),
        }
    }
    for id in send_all {
        if let Some(peer) = core.peer(id).filter(fully_connected) {
            core.push(&peer, out_msg(CommandString::from_static("dsq"), dsq));
        }
    }
}

/// Core's `RelayRecoveredSig`: a `qsigrec` to every fully connected subscriber when proactive,
/// else the inventory on every subscriber's relay. The caller must hold no peer state lock.
// Core: v24.0.2 src/net_processing.cpp:2668-2689 PeerManagerImpl::RelayRecoveredSig
pub fn relay_recovered_sig(core: &NetCore, peers: &PeerMap, sig: &RecoveredSig, proactive: bool) {
    let proactive = proactive_relay(sig, proactive);
    let slots: BTreeMap<PeerId, PeerSlot> =
        peers.lock().iter().map(|(id, slot)| (*id, slot.clone())).collect();
    let facts: Vec<_> =
        slots.iter().map(|(id, slot)| (*id, slot.state.lock().wants_recsigs)).collect();
    let inv = Inventory::new(InvType::QuorumRecoveredSig, Hash256::from_lendian(sig.hash()));
    for (id, push) in recsig_relay(facts, proactive) {
        match push {
            RecsigPush::QsigRec => {
                if let Some(peer) = core.peer(id).filter(fully_connected) {
                    core.push(&peer, qsigrec_msg(sig));
                }
            }
            RecsigPush::Inv => slots[&id].inv_relay.lock().push_inv(id, &inv),
        }
    }
}

/// Applies inventory effects from a subsystem that has no sending peer.
pub(super) fn post_process_inventory(
    peers: &PeerMap,
    requests: Option<&Mutex<super::txrequest::TxRequestTracker>>,
    inventory: &[Inventory],
) {
    for inv in inventory {
        if let Some(requests) = requests {
            requests.lock().forget_tx_hash(inv);
        }
        relay_inv(peers, inv);
    }
}

/// Core v24.0.0 `src/net_processing.cpp:3626-3640`, `GetTxAnnouncement`.
fn tx_announcement(tx: &Tx, version: i32) -> Inventory {
    let (kind, hash) = if tx.is_asset_unlock_with_stable_txid() && version >= 70242 {
        (InvType::AssetUnlock, tx.instance_hash())
    } else {
        (InvType::Tx, tx.txid())
    };
    Inventory::new(kind, Hash256::from_lendian(hash.to_lendian()))
}

struct TxAnnouncements<'a> {
    heap: Vec<TxHash>,
    pool: &'a dyn TxPool,
}

impl<'a> TxAnnouncements<'a> {
    fn new(heap: Vec<TxHash>, pool: &'a dyn TxPool) -> Self {
        let mut result = Self {
            heap,
            pool,
        };
        for i in (0..result.heap.len() / 2).rev() {
            result.sift_down(i);
        }
        result
    }

    fn sift_down(&mut self, mut parent: usize) {
        loop {
            let mut child = parent * 2 + 1;
            if child >= self.heap.len() {
                break;
            }
            if child + 1 < self.heap.len()
                && self
                    .pool
                    .compare_depth_and_score(&self.heap[child + 1], &self.heap[child])
                    .is_lt()
            {
                child += 1;
            }
            if !self.pool.compare_depth_and_score(&self.heap[child], &self.heap[parent]).is_lt() {
                break;
            }
            self.heap.swap(parent, child);
            parent = child;
        }
    }

    fn pop(&mut self) -> Option<TxHash> {
        if self.heap.is_empty() {
            return None;
        }
        let result = self.heap.swap_remove(0);
        self.sift_down(0);
        Some(result)
    }
}

impl PeerLogic {
    /// Core v24.0.0 `src/net_processing.cpp:2650-2666`, `RelayTransaction`.
    pub fn relay_transaction(&self, txid: TxHash) {
        let kind = if self.seams.coinjoin.dstx_by_hash(&txid).is_some() {
            InvType::Dstx
        } else {
            InvType::Tx
        };
        let inv = Inventory::new(kind, Hash256::from_lendian(txid.to_lendian()));
        for (id, slot) in self.peers.lock().iter() {
            let mut relay = slot.inv_relay.lock();
            if relay.tx_relay_enabled {
                relay.push_inv(*id, &inv);
            }
        }
    }

    /// Core v24.0.2 `src/net_processing.cpp:2478-2518`, `AskPeersForTransaction`: up to four
    /// peers whose known filter holds `txid`, a peer without transaction relay holding nothing
    /// (`IsInvInFilter`, np:2520-2527), each asked unless its state went meanwhile.
    pub fn ask_peers_for_transaction(&self, txid: TxHash) {
        let hash = txid.to_lendian();
        let to_ask: Vec<PeerId> = self
            .peers
            .lock()
            .iter()
            .filter(|(_, slot)| {
                let relay = slot.inv_relay.lock();
                relay.tx_relay_enabled && relay.is_known(&hash)
            })
            .map(|(id, _)| *id)
            .take(4)
            .collect();
        let inv = Inventory::new(InvType::Tx, Hash256::from_lendian(hash));
        let now_us = self.core.clock().node_now_micros();
        for id in to_ask {
            if self.state_of(id).is_none() {
                continue;
            }
            tracing::info!(
                "PeerManagerImpl::AskPeersForTransaction -- txid={txid}: asking other peer {id} for correct TX"
            );
            self.object_request.lock().received_inv(id, &inv, true, now_us);
        }
    }

    /// Forget every transaction inventory variant for a stable txid and its current instance.
    pub fn forget_tx(&self, txid: TxHash) {
        match self.seams.txpool.info(&txid) {
            Some(info) => self.forget_transaction(&info.tx),
            None => self.forget_transaction_hash(txid),
        }
    }

    /// Core v24.0.0 `src/net_processing.cpp:1767-1786`, `ReattemptInitialBroadcast`.
    pub fn reattempt_initial_broadcast(&self) {
        for txid in self.seams.txpool.unbroadcast() {
            if self.seams.txpool.exists(&txid) {
                self.relay_transaction(txid);
            } else {
                self.seams.txpool.remove_unbroadcast(&txid, true);
            }
        }
    }

    /// Core v24.0.0 `src/net_processing.cpp:3611-3624`, `CanAnnounceDstxTo`.
    fn announcement(&self, tx: &Tx, peer: &PeerHandle) -> Inventory {
        let inv = tx_announcement(tx, peer.common_version().get());
        if self.seams.coinjoin.dstx_by_hash(&tx.txid()).is_some()
            && ((tx.raw().inputs().len() == tx.raw().outputs().len()
                && tx.raw().inputs().len()
                    <= self.core.config().params.pool_max_participants as usize * 9)
                || peer.common_version().get() >= 70241)
        {
            Inventory::new(InvType::Dstx, inv.inv_hash())
        } else {
            inv
        }
    }

    /// Core's `FindTxForGetData`: a transaction the pool had before this peer's last round of
    /// announcements, one that is InstantSend-locked (announced without waiting for a round), or
    /// one of the newest block. `Err` is a lock read that threw.
    // Core: v24.1.0-rc.3 net_processing.cpp:3137-3167
    fn find_tx_for_getdata(&self, st: &PeerState, hash: &TxHash) -> Result<Option<TxRef>, Throw> {
        let pool = &self.seams.txpool;
        if let Some(info) = pool.info_for_relay(hash, st.last_inv_sequence) {
            return Ok(Some(info.tx));
        }
        if let Some(info) = pool.info(hash) {
            if !info.tx.is_asset_unlock_with_stable_txid() && self.seams.islocks.is_locked(hash)? {
                return Ok(Some(info.tx));
            }
        } else if let Some(txid) = pool.asset_unlock_by_instance_hash(hash)
            && let Some(info) = pool.info_for_relay(&txid, st.last_inv_sequence)
        {
            return Ok(Some(info.tx));
        }
        Ok(self.signals.recent_tx(hash))
    }

    /// Core's `ProcessGetData` for a transaction: whether it was sent.
    // Core: v24.1.0-rc.3 net_processing.cpp:3205-3222
    pub(super) fn process_tx_getdata(
        &self,
        cx: &mut HandlerCx<'_>,
        inv: &Inventory,
    ) -> Result<bool, Throw> {
        let hash = TxHash::from_lendian(inv.inv_hash().to_lendian());
        let Some(tx) = self.find_tx_for_getdata(cx.state, &hash)? else {
            return Ok(false);
        };
        let dstx = (inv.inv_type() == InvType::Dstx)
            .then(|| self.seams.coinjoin.dstx_by_hash(&hash))
            .flatten();
        if let Some(payload) = dstx {
            cx.push(OutMsg::new(CommandString::DSTX, payload));
        } else {
            cx.push(OutMsg::new(CommandString::TX, tx.core_serialize()));
        }
        self.seams.txpool.remove_unbroadcast(&tx.txid(), false);
        Ok(true)
    }

    /// Core's reply to a BIP35 `mempool` request. `Err` is a lock read that threw.
    // Core: v24.1.0-rc.3 net_processing.cpp:6918-6959
    fn send_mempool(
        &mut self,
        st: &mut PeerState,
        batch: &mut InvBatch<'_>,
        bls: dash_consensus::BlsCtx,
    ) -> Result<(), Throw> {
        let peer = batch.peer();
        let entries = self.seams.txpool.info_all();
        st.send_mempool = false;
        for info in entries {
            st.inv_relay.lock().tx_inventory_to_send.remove(&info.tx.txid());
            if st.bloom.as_mut().is_some_and(|filter| !filter.is_relevant_and_update(&info.tx)) {
                continue;
            }
            let inv = self.announcement(&info.tx, peer);
            st.inv_relay.lock().add_known(&inv.inv_hash().to_lendian());
            batch.push(inv);
            if let Some(hash) = self.seams.islocks.islock_hash_by_txid(&info.tx.txid())? {
                st.inv_relay.lock().add_known(&hash);
                if !st.wants_recsigs || peer.verified_proreg_hash() == [0; 32] {
                    batch.push(Inventory::new(InvType::IsdLock, Hash256::from_lendian(hash)));
                }
            }
        }
        if let Some(clsig) = self.seams.chainlocks.best_chainlock(bls)
            && let Some(hash) =
                dash_evo::locks::clsig_hash(&clsig, dash_evo::locks::ClsigHashSchemes::both(bls))
        {
            st.inv_relay.lock().add_known(&hash);
            batch.push(Inventory::new(InvType::ClSig, Hash256::from_lendian(hash)));
        }
        Ok(())
    }

    /// Core's `announce_tx`: queues the inventory of a pool transaction the peer doesn't know
    /// and its filter matches; false when there was nothing to announce.
    // Core: v24.1.0-rc.3 net_processing.cpp:6961-6985
    fn announce_tx(&self, st: &mut PeerState, batch: &mut InvBatch<'_>, info: &TxInfo) -> bool {
        let inv = self.announcement(&info.tx, batch.peer());
        let hash = inv.inv_hash().to_lendian();
        if st.inv_relay.lock().is_known(&hash)
            || st.bloom.as_mut().is_some_and(|filter| !filter.is_relevant_and_update(&info.tx))
        {
            return false;
        }
        st.inv_relay.lock().add_known(&hash);
        batch.push(inv);
        true
    }

    /// The transaction part of an inventory pass: locked transactions always; the `mempool` reply
    /// and the queued announcements on a `trickle`. `Err` is a lock read of the `mempool` reply
    /// that threw.
    // Core: v24.1.0-rc.3 net_processing.cpp:6912-7036
    pub(super) fn send_transactions(
        &mut self,
        st: &mut PeerState,
        batch: &mut InvBatch<'_>,
        trickle: bool,
        bls: dash_consensus::BlsCtx,
    ) -> Result<(), Throw> {
        if trickle && !st.relay_txs {
            st.inv_relay.lock().tx_inventory_to_send.clear();
        }
        if trickle && st.send_mempool {
            self.send_mempool(st, batch, bls)?;
        }
        let locked = std::mem::take(&mut st.inv_relay.lock().locked_to_send);
        if st.relay_txs {
            for txid in &locked {
                if let Some(info) = self.seams.txpool.info(txid)
                    && self.announce_tx(st, batch, &info)
                {
                    st.inv_relay.lock().tx_inventory_to_send.remove(txid);
                }
            }
        }
        if !trickle {
            return Ok(());
        }
        // Core holds `cs_main` from here to the end of the round, so nothing enters the pool in
        // between. Here it can: what enters after this read stays queued for the next round, as
        // the peer could not get it before.
        let sequence = self.seams.txpool.sequence();
        let candidates = st.inv_relay.lock().tx_inventory_to_send.iter().copied().collect();
        let pool = Arc::clone(&self.seams.txpool);
        let mut candidates = TxAnnouncements::new(candidates, &*pool);
        let broadcast_max = inventory_broadcast_max(candidates.heap.len());
        let mut relayed = 0;
        while relayed < broadcast_max
            && let Some(txid) = candidates.pop()
        {
            if let Some(info) = self.seams.txpool.info_for_relay(&txid, sequence) {
                st.inv_relay.lock().tx_inventory_to_send.remove(&txid);
                relayed += usize::from(self.announce_tx(st, batch, &info));
            } else if !self.seams.txpool.exists(&txid) {
                st.inv_relay.lock().tx_inventory_to_send.remove(&txid);
            }
        }
        st.last_inv_sequence = sequence;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::inventory_broadcast_base;
    use dash_consensus::tx::max_block_size;

    #[test]
    fn inventory_broadcast_base_is_140_per_megabyte_of_max_block_size() {
        let max = usize::try_from(max_block_size(true)).unwrap();
        assert_eq!(inventory_broadcast_base(), 140 * max / 1_000_000);
    }
}
