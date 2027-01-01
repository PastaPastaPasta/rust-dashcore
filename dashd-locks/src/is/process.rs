//! `NetInstantSend::ProcessInstantSendLock` (PLAN-LK1b §6, slice S4): a verified lock is stored or
//! parked, its transaction's non-locked tracking and recovered signatures are dropped, its block
//! conflicts are resolved on V, and, for a known transaction, the mempool's conflicts go and the
//! lock is announced; then it is relayed. While the listener lags V's tip, the resolution waits for
//! the notifications ([`IsLockProcessor::resolve_deferred_block_conflicts`]).
//!
//! The processor runs on NetInstantSend's worker, never on V. For a lock with block conflicts
//! [`IsChain::resolve_block_conflicts`] waits for V's `IsConflictInvalidate`, whose InstantSend
//! half ([`super::conflicts`]) runs inline in V's turn and reads the lock from
//! [`ResolvingLocks`]. The processor waits with no manager or store lock taken.
//!
//! The mempool, signal and relay calls are seams with no-op defaults until their slices wire them:
//! the mempool through `dashd_mempool::is::IsMempool` ([`super::mempool`]; the node passes the
//! pool once MP1a-9 builds it), `NotifyTransactionLock` through
//! [`IsNotify`] (S7), relay and the transaction request through [`IsPeers`] (S6).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use dash_consensus::primitives::{OutPoint, TxHash};
use dash_consensus::{BlockId, Tx};
use dash_kv::Result;
use dash_num::Hash256;
use dash_params::LlmqType;
use dash_primitives::BlockHash;
use dashd_chainstate::chain::{ActorReply, ChainHandle, IsResolution, WaitError};
use dashd_mempool::is::IsMempool;
use parking_lot::Mutex;

use super::listener::input_lock_request_id;
use super::manager::{IsManager, NodeId};
use super::mempool::remove_mempool_conflicts_for_lock;
use super::seams::{
    ChainLockReads, IsLockProcessor, IsPeers, IsSignerSeam, RecoveredSigs, SignRequestId, TxLookup,
};
use super::{IsLockHash, LockedTx, NotifiedTip, core_height, lock_inputs};

/// What `ProcessInstantSendLock` asks of V: dashd-node answers it over its chain handle.
pub trait IsChain: Send + Sync {
    /// `GetBlockHeight(hash)`'s `LookupBlockIndex`: the height of any block V knows, on the
    /// active chain or not. Core's block-height cache is not ported (`listener.rs`).
    /// Core: `instantsend/net_instantsend.cpp:40-55`.
    fn block_height(&self, hash: &BlockHash) -> Option<u32>;

    /// `ResolveBlockConflicts(islockHash, islock)`: V's `IsConflictInvalidate` for the lock,
    /// awaited. V answers InstantSend's half through [`super::conflicts::IsBlockConflicts`].
    /// False when the caller must not go on with the lock: a ChainLocked conflict removed it, or
    /// the node is shutting down, possibly because the resolution failed.
    // Core: v24.1.0-rc.3 instantsend/net_instantsend.cpp ResolveBlockConflicts
    fn resolve_block_conflicts(&self, lock: &IsLockHash, txid: &TxHash) -> bool;

    /// `ActiveTip()` under `cs_main`: read in V's turn, so a lock stored before the call is seen
    /// by every block V connects after the tip it returns. `None` with no tip yet, or once V has
    /// stopped.
    fn active_tip(&self) -> Option<BlockId>;

    /// For each of `tips`, whether the notifications up to `notified` cover it: `notified` has
    /// the fork of that tip and the active chain as an ancestor, or there is no fork. One answer
    /// per tip, in order, all read in one turn of V's. `None` once V has stopped.
    // Core: v24.1.0-rc.3 instantsend/net_instantsend.cpp ResolveDeferredBlockConflicts
    fn notified_covers(&self, notified: BlockId, tips: Vec<BlockId>) -> Option<Vec<bool>>;

    /// `m_chainman.m_interrupt`: whether the node's shutdown was requested.
    fn shutdown_requested(&self) -> bool;
}

/// [`IsChain`] over V's handle: the block tree read past V, and the resolution and the tip reads
/// sent to V and awaited. A V that stops first has reported its own fault.
pub struct VChain(pub ChainHandle);

/// V's answer, waited for; `None` when V stopped first.
fn answered<T>(what: std::fmt::Arguments<'_>, reply: ActorReply<T>) -> Option<T> {
    match reply.recv() {
        Ok(answer) => Some(answer),
        Err(WaitError::Disconnected) => {
            tracing::debug!(target: "instantsend", "NetInstantSend::{what}: V stopped");
            None
        }
        Err(e) => {
            tracing::error!("NetInstantSend::{what}: {e}");
            if cfg!(debug_assertions) {
                panic!("the processor must run on a thread that may wait on V: {e}");
            }
            None
        }
    }
}

/// Whether the processor goes on with a lock after V's answer; `None` when V stopped.
fn goes_on(resolution: Option<IsResolution>) -> bool {
    match resolution {
        Some(
            IsResolution::NoConflict
            | IsResolution::Invalidated {
                ..
            },
        ) => true,
        Some(IsResolution::LockRemoved | IsResolution::ShuttingDown) | None => false,
    }
}

impl IsChain for VChain {
    fn shutdown_requested(&self) -> bool {
        self.0.shutdown_requested()
    }

    fn block_height(&self, hash: &BlockHash) -> Option<u32> {
        let reader = self.0.reader();
        reader.lookup(hash).and_then(|id| reader.entry(id)).map(|e| e.height)
    }

    fn resolve_block_conflicts(&self, lock: &IsLockHash, txid: &TxHash) -> bool {
        let lock = Hash256::from(*lock);
        let reply = self.0.is_conflict_invalidate(lock, Hash256::from(*txid.as_bytes()));
        goes_on(answered(format_args!("ResolveBlockConflicts -- islock={lock}"), reply))
    }

    fn active_tip(&self) -> Option<BlockId> {
        let reply = self.0.query(|q| q.chain.private_tip().map(|(tip, _)| tip.id));
        answered(format_args!("ProcessInstantSendLock -- active tip"), reply)?
    }

    fn notified_covers(&self, notified: BlockId, tips: Vec<BlockId>) -> Option<Vec<bool>> {
        let reply = self.0.query(move |q| {
            let index = q.chain.reader();
            let covers = |tip| {
                let Some(fork) = q.chain.find_fork_private(tip) else {
                    return true;
                };
                index.entry(fork).and_then(|e| index.ancestor(notified, e.height)) == Some(fork)
            };
            tips.into_iter().map(covers).collect()
        });
        answered(format_args!("ResolveDeferredBlockConflicts"), reply)
    }
}

/// `GetMainSignals().NotifyTransactionLock(tx, islock)`, which S7 wires to the node's signals.
/// Core: `instantsend/net_instantsend.cpp:411`.
pub trait IsNotify: Send + Sync {
    /// Announce a lock for a known transaction.
    fn notify_transaction_lock(&self, _tx: &Arc<Tx>, _islock: &Arc<LockedTx>) {}
}

/// No signal listeners (S7 wires them).
#[derive(Clone, Copy, Debug, Default)]
pub struct NoNotify;

impl IsNotify for NoNotify {}

/// The locks whose block conflicts V is resolving, by hash: Core passes `*islock` into
/// `ResolveBlockConflicts`, while V's command carries only the hash.
#[derive(Debug, Default)]
pub struct ResolvingLocks(pub(super) Mutex<BTreeMap<IsLockHash, Arc<LockedTx>>>);

impl ResolvingLocks {
    /// The lock V is resolving under `hash`.
    pub fn get(&self, hash: &IsLockHash) -> Option<Arc<LockedTx>> {
        self.0.lock().get(hash).cloned()
    }

    /// Puts `lock` under `hash`, as a resolve in progress does: for tests outside this crate.
    #[cfg(any(test, feature = "test-support"))]
    pub fn insert(&self, hash: IsLockHash, lock: Arc<LockedTx>) {
        self.0.lock().insert(hash, lock);
    }
}

/// What [`IsProcessor`] is built from.
pub struct IsProcessorParts {
    pub manager: Arc<IsManager>,
    pub txs: Arc<dyn TxLookup>,
    pub chain: Arc<dyn IsChain>,
    pub chainlocks: Arc<dyn ChainLockReads>,
    pub recsigs: Arc<dyn RecoveredSigs>,
    pub peers: Arc<dyn IsPeers>,
    /// `m_signer`: none on a node that is not a masternode.
    pub signer: Option<Arc<dyn IsSignerSeam>>,
    /// `m_mempool`'s InstantSend surface: none until MP1a-9 wires the pool, which is Core with
    /// an empty mempool.
    pub mempool: Option<Arc<dyn IsMempool>>,
    pub notify: Arc<dyn IsNotify>,
    pub resolving: Arc<ResolvingLocks>,
    /// `m_notified_tip`, which the listener writes.
    pub notified: NotifiedTip,
    /// `llmqTypeDIP0024InstantSend`, the recovered signatures' type.
    pub is_llmq: LlmqType,
}

/// A processed lock whose block conflicts are resolved once the listener was notified up to
/// `tip`, the active tip read after the lock was stored or parked.
// Core: v24.1.0-rc.3 instantsend/net_instantsend.h DeferredConflictCheck
#[derive(Clone, Copy, Debug)]
struct DeferredConflictCheck {
    tip: BlockId,
    islock_hash: IsLockHash,
}

/// NetInstantSend's [`IsLockProcessor`]: `ProcessInstantSendLock` over S2's manager.
pub struct IsProcessor {
    parts: IsProcessorParts,
    /// `m_deferred_conflict_checks`, which only the worker's thread uses.
    deferred: Mutex<Vec<DeferredConflictCheck>>,
}

impl IsProcessor {
    /// The processor over `parts`.
    pub fn new(parts: IsProcessorParts) -> Self {
        IsProcessor {
            parts,
            deferred: Mutex::default(),
        }
    }

    /// `ResolveBlockConflicts(hash, *islock)`, with the lock readable by V's half for its turn.
    /// A lock without conflicts needs nothing of V, and V isn't asked. False when the caller must
    /// not go on with the lock.
    // Core: v24.1.0-rc.3 instantsend/net_instantsend.cpp ResolveBlockConflicts
    fn resolve_block_conflicts(&self, hash: &IsLockHash, islock: &Arc<LockedTx>) -> bool {
        if !self.parts.manager.has_is_conflicts(islock) {
            return true;
        }
        let resolving = &self.parts.resolving;
        resolving.0.lock().insert(*hash, Arc::clone(islock));
        let go_on = self.parts.chain.resolve_block_conflicts(hash, &islock.txid());
        resolving.0.lock().remove(hash);
        go_on
    }

    /// Whether the lock's conflicts wait for a notification: the listener has not been told of
    /// the active tip yet, so a block below it may hold a conflict nothing has recorded. The tip
    /// is read with the lock already stored, so a block connected later refuses a stored lock's
    /// conflict itself. A lock processed again gives up its earlier check. One the full queue
    /// dropped (not `stored`) is not deferred, so repeats of it cannot grow the checks past that
    /// queue's bound.
    // Core: v24.1.0-rc.3 instantsend/net_instantsend.cpp ProcessInstantSendLock
    fn defer_block_conflicts(&self, hash: &IsLockHash, stored: bool) -> bool {
        self.deferred.lock().retain(|check| check.islock_hash != *hash);
        if !stored {
            return false;
        }
        let Some(tip) = self.parts.chain.active_tip() else {
            return false;
        };
        if self.parts.notified.get() == Some(tip) {
            return false;
        }
        self.deferred.lock().push(DeferredConflictCheck {
            tip,
            islock_hash: *hash,
        });
        true
    }
}

/// `ClearConflicting(to_delete)`: each conflicting transaction leaves the non-locked graph
/// without retrying its children, and the signer forgets its inputs' requests.
/// Core: `instantsend/net_instantsend.cpp:465-473`.
pub(super) fn clear_conflicting<'a>(
    manager: &IsManager,
    signer: Option<&Arc<dyn IsSignerSeam>>,
    txs: impl Iterator<Item = &'a Arc<Tx>>,
) {
    for tx in txs {
        manager.remove_non_locked_tx(&tx.txid(), false, false);
        if let Some(signer) = signer {
            signer.clear_inputs(ids_from_lockable(&lock_inputs(tx)).into_iter().collect());
        }
    }
}

/// `GetIdsFromLockable(inputs)`: each input's request id, once.
/// Core: `instantsend/net_instantsend.cpp:227-235`.
pub(super) fn ids_from_lockable(inputs: &[OutPoint]) -> BTreeSet<SignRequestId> {
    inputs.iter().map(input_lock_request_id).collect()
}

/// `TruncateRecoveredSigsForInputs(islock)`: the signer forgets the inputs' requests, then each
/// input's recovered signature is truncated. Core: `instantsend/net_instantsend.cpp:645-654`.
pub(super) fn truncate_recovered_sigs_for_inputs(
    signer: Option<&dyn IsSignerSeam>,
    recsigs: &dyn RecoveredSigs,
    llmq: LlmqType,
    inputs: &[OutPoint],
) -> Result<()> {
    let ids = ids_from_lockable(inputs);
    if let Some(signer) = signer {
        signer.clear_inputs(ids.iter().copied().collect());
    }
    for id in &ids {
        recsigs.truncate(llmq, id)?;
    }
    Ok(())
}

impl IsLockProcessor for IsProcessor {
    fn shutdown_requested(&self) -> bool {
        self.parts.chain.shutdown_requested()
    }

    // Core: v24.1.0-rc.3 instantsend/net_instantsend.cpp ProcessInstantSendLock
    fn process_instant_send_lock(
        &self,
        from: NodeId,
        hash: &IsLockHash,
        islock: &Arc<LockedTx>,
        legacy: bool,
    ) -> Result<()> {
        let p = &self.parts;
        let txid = islock.txid();
        tracing::debug!(
            target: "instantsend",
            "NetInstantSend::ProcessInstantSendLock -- txid={}, islock={}: processing islock, \
             peer={}",
            txid,
            Hash256::from(*hash),
            from,
        );
        if let Some(signer) = &p.signer {
            signer.clear_lock(Arc::clone(islock));
        }
        if !p.manager.pre_verify_is_lock(hash, islock, from)? {
            return Ok(());
        }
        let found = p.txs.get_transaction(&txid);
        if let Some((tx, _)) = &found
            && islock.inputs() != lock_inputs(tx).as_slice()
        {
            tracing::info!(
                "NetInstantSend::ProcessInstantSendLock -- txid={}, islock={}: lock inputs do \
                 not match the transaction, peer={}",
                txid,
                Hash256::from(*hash),
                from,
            );
            return Ok(());
        }
        // A mempool hit has the null `hashBlock`, whose height is `nullopt`.
        let block = found.as_ref().and_then(|(_, block)| *block);
        let mined_height = block.and_then(|b| p.chain.block_height(&b)).map(core_height).zip(block);
        let mut left_mempool = false;
        let mut stored = true;
        match &found {
            Some(_) => {
                if let Some((height, block)) = mined_height
                    && p.chainlocks.has_chain_lock(height, &block)
                {
                    tracing::debug!(
                        target: "instantsend",
                        "NetInstantSend::ProcessInstantSendLock -- txlock={}, islock={}: \
                         dropping islock as it already got a ChainLock in block {}, peer={}",
                        txid,
                        Hash256::from(*hash),
                        block,
                        from,
                    );
                    return Ok(());
                }
                let height = mined_height.map(|(h, _)| h);
                // Core: v24.0.5 src/instantsend/net_instantsend.cpp:396-399
                if let Some(mempool) = &p.mempool {
                    let mut written = None;
                    let present = mempool.pin_instant_send_locked(&txid, &mut || {
                        let result = p.manager.write_new_is_lock(hash, islock, height);
                        let ok = result.is_ok();
                        written = Some(result);
                        ok
                    });
                    written.expect("pin_instant_send_locked runs the lock write")?;
                    left_mempool = block.is_none() && !present;
                } else {
                    p.manager.write_new_is_lock(hash, islock, height)?;
                }
            }
            None => {
                stored = p.manager.add_pending_is_lock(*hash, Arc::clone(islock), from, legacy);
                // The transaction may have arrived since it was looked up, too early to find this
                // lock. The lock then comes back through here, this time with its transaction.
                // Core: v24.0.5 instantsend/net_instantsend.cpp:400-404
                if let Some(arrived) = p.mempool.as_ref().and_then(|m| m.get(&txid))
                    && p.manager.attach_is_lock_to_tx(&arrived).is_some()
                {
                    return Ok(());
                }
            }
        }
        p.manager.remove_non_locked_tx(&txid, true, false);
        truncate_recovered_sigs_for_inputs(
            p.signer.as_deref(),
            &*p.recsigs,
            p.is_llmq,
            islock.inputs(),
        )?;
        if !self.defer_block_conflicts(hash, stored) && !self.resolve_block_conflicts(hash, islock)
        {
            return Ok(());
        }
        match &found {
            Some((tx, _)) => {
                if let Some(mempool) = &p.mempool {
                    remove_mempool_conflicts_for_lock(
                        &**mempool,
                        &p.manager,
                        p.signer.as_ref(),
                        hash,
                        islock,
                    );
                }
                tracing::debug!(
                    target: "instantsend",
                    "NetInstantSend::ProcessInstantSendLock -- notify about lock {} for tx {}",
                    Hash256::from(*hash),
                    tx.txid(),
                );
                p.notify.notify_transaction_lock(tx, islock);
                if let Some(mempool) = &p.mempool {
                    mempool.add_transactions_updated(1);
                }
                p.peers.relay_inv_filtered_tx(hash, tx);
            }
            None => p.peers.relay_inv_filtered_txid(hash, &txid),
        }
        // Core: v24.0.5 instantsend/net_instantsend.cpp:429
        if found.is_none() || left_mempool {
            p.peers.ask_peers_for_transaction(&txid);
        }
        Ok(())
    }

    /// A check is dropped with its lock: when the lock is gone, or queued for verification again
    /// because its transaction arrived, which resolves its conflicts when it is processed.
    // Core: v24.1.0-rc.3 instantsend/net_instantsend.cpp ResolveDeferredBlockConflicts
    fn resolve_deferred_block_conflicts(&self) -> Result<()> {
        let Some(notified) = self.parts.notified.get() else {
            return Ok(());
        };
        let checks = std::mem::take(&mut *self.deferred.lock());
        if checks.is_empty() {
            return Ok(());
        }
        let tips = checks.iter().map(|check| check.tip).collect();
        let covered = self.parts.chain.notified_covers(notified, tips);
        let covered = covered.unwrap_or_else(|| vec![false; checks.len()]);
        debug_assert_eq!(covered.len(), checks.len());
        let (ready, waiting): (Vec<_>, Vec<_>) =
            checks.into_iter().zip(covered).partition(|(_, covered)| *covered);
        self.deferred.lock().extend(waiting.into_iter().map(|(check, _)| check));
        for (check, _) in ready {
            let hash = check.islock_hash;
            if let Some(islock) = self.parts.manager.get_processed_is_lock(&hash)? {
                self.resolve_block_conflicts(&hash, &islock);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "process_tests.rs"]
mod tests;
