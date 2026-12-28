//! `InvalidateBlock`, the node half of `ResetBlockFailureFlags`, `PreciousBlock` (§4.6, §4.7),
//! and InstantSend's block conflicts (§5.6).
//!
//! `InvalidateBlock` is a class C operation: each iteration is one hold, with a release point
//! and Core's `LimitValidationInterfaceQueue` before it, and its final scope is one more hold.
//! `reconsiderblock`'s reset and `PreciousBlock`'s first scope are class M scopes: status and
//! table changes, then [`V::scope_end`]; their `ActivateBestChain` tails are class C.
//!
//! Core's line numbers without a version are v24.0.0's.

use std::collections::BTreeMap;

use dash_chain::{ResetReport, Status, Work};
use dash_consensus::BlockId;
use dash_num::Hash256;

use super::abc::{AbcFailure, InHold, TipDisconnect};
use super::actor::V;
use super::command::IsResolution;
use super::index::entry;
use super::seams::Fatal;
use crate::planted::planted;

/// `InvalidateBlock`'s `candidate_blocks_by_work` (`validation.cpp:3916-3933`), a multimap.
type ByWork = BTreeMap<Work, Vec<BlockId>>;

/// What `InvalidateBlock` keeps from one iteration to the next.
#[derive(Default)]
struct Progress {
    by_work: ByWork,
    disconnected: u32,
    /// The best header was stepped back.
    displaced_best_header: bool,
}

/// How one `InvalidateBlock` iteration ended.
enum Walk {
    /// The tip was disconnected and marked failed: the next `to_mark_failed`.
    Walked(BlockId),
    /// Core's `false`: the disconnect failed.
    Failed,
    /// `UpdateTip`'s throw with nothing queued (dashpay/dash#8098), leaving `InvalidateBlock`.
    Thrown(String),
}

impl InHold<'_, '_> {
    /// One `InvalidateBlock` iteration's `cs_main` scope (`validation.cpp:3953-4014` at v24.0.0)
    /// while `id` is in the active chain: the tip disconnected and marked failed, with the
    /// candidates Core adds as it goes. `kept` is set for the `Err` of a fault the failed
    /// disconnect's undo met, after which Core's `state` is still valid.
    fn invalidate_iteration(
        &mut self,
        id: BlockId,
        to_mark_failed: BlockId,
        progress: &mut Progress,
        kept: &mut bool,
    ) -> Result<Walk, Fatal> {
        let walk_tip = self.tip().expect("id is in the active chain");
        // :3951-3954
        if self.hold.chain().node_index()?.best_header_walk_back(id) {
            self.idx.set_best_invalid(Some(id));
            progress.displaced_best_header = true;
        }
        let mut pool = self.mempool.new_disconnect_pool();
        let ret = match self.disconnect_tip(Some(pool.as_mut())) {
            Ok(TipDisconnect::Done) => true,
            Ok(TipDisconnect::Failed(None)) => false,
            // Core's `false` (`:3977` at v24.0.0) reports nothing, but the fault its undo's log met
            // has latched the node: V stops on it here, its one report if nobody reported it
            // (OD-CP-30, CH7 D103), and none of its own for a write the latch refused, whose
            // store's report is the one (OD-CP-29, CH7 D102).
            Ok(TipDisconnect::Failed(Some(f))) => {
                self.reorg_drain(pool, false)?;
                *kept = true;
                return Err(f);
            }
            // dashpay/dash#8098: `UpdateTip`'s throw leaves InvalidateBlock with nothing queued,
            // before the drain, for its caller (BL-987).
            // Core: validation.cpp:3334, :3973, :3978-3980 at v24.0.3
            Ok(TipDisconnect::Thrown(msg)) => return Ok(Walk::Thrown(msg)),
            // An assert ends Core's process before the drain, as a coins read fault does in the
            // read (coins.cpp:356-369 at v24.0.0). Rust still consumes the queued transactions
            // without updating the pool.
            Err(f) if !f.caller_logs() => {
                let _ = pool.take();
                return Err(f);
            }
            Err(f) => {
                self.reorg_drain(pool, false)?;
                return Err(f);
            }
        };
        // :3965
        progress.disconnected += 1;
        self.reorg_drain(pool, progress.disconnected <= 10 && ret)?;
        if !ret {
            return Ok(Walk::Failed);
        }
        let prev = entry(self.reader, walk_tip).prev.expect("genesis is never disconnected");
        assert_eq!(self.tip(), Some(prev), "validation.cpp:3967");
        // :3969-3972
        if self.hold.chain().node_index()?.best_header_walk_back(walk_tip) {
            self.idx.set_best_invalid(Some(walk_tip));
            progress.displaced_best_header = true;
        }
        // :3990-3991 at v24.0.0
        let mut ix = self.hold.chain().node_index()?;
        ix.modify(walk_tip, |g| g.status = Status(g.status.bits() | Status::FAILED_VALID));
        if !(planted!(self.planted, P3b) && walk_tip != id) {
            ix.mark_dirty(walk_tip);
        }
        let marked = entry(self.reader, to_mark_failed);
        // Core: v24.1.0-rc.3 validation.cpp:4511-4516
        if marked.prev == Some(walk_tip) && marked.status.has(Status::FAILED_VALID) {
            let marked = marked.status;
            let swapped = (marked.bits() ^ Status::FAILED_VALID) | Status::FAILED_CHILD;
            ix.modify(to_mark_failed, |g| g.status = Status(swapped));
            if !planted!(self.planted, P3b) {
                ix.mark_dirty(to_mark_failed);
            }
        }
        self.idx.candidates_erase(walk_tip);
        self.idx.candidates_insert(self.reader, prev);
        // :3991-3999: the equal-or-more-work blocks no worse than the new tip.
        let floor = self.key(prev);
        for ids in progress.by_work.range_mut(floor.work..).map(|(_, ids)| ids) {
            ids.retain(|&c| {
                let admit = self.idx.key_of(self.reader, c) >= floor;
                if admit {
                    self.idx.candidates_insert(self.reader, c);
                }
                !admit
            });
        }
        progress.by_work.retain(|_, ids| !ids.is_empty());
        Ok(Walk::Walked(walk_tip))
    }

    /// `InvalidateBlock`'s final `cs_main` scope once `to_mark_failed` has left the active chain:
    /// a block that never was in it is marked failed unless it is already, the candidates are
    /// rescanned, the descendants are marked, and `UpdatedBlockTip` is signalled. The UI
    /// notification waits for the release (N1).
    // Core: v24.1.0-rc.3 validation.cpp:4543-4585
    fn invalidate_final(
        &mut self,
        to_mark_failed: BlockId,
        was_in_chain: bool,
        displaced_best_header: bool,
    ) -> Result<(), Fatal> {
        let mut status = entry(self.reader, to_mark_failed).status;
        let mut ix = self.hold.chain().node_index()?;
        if !was_in_chain && !status.has(Status::FAILED_MASK) {
            status = Status(status.bits() | Status::FAILED_VALID);
            ix.modify(to_mark_failed, |g| g.status = status);
            ix.mark_dirty(to_mark_failed);
            self.idx.candidates_erase(to_mark_failed);
        }
        if status.has(Status::FAILED_VALID) {
            ix.failed_blocks().insert(to_mark_failed);
        }
        // :4028-4032
        let tip = self.tip().expect("genesis is never invalidated");
        self.readd_candidates(tip);
        self.invalid_chain_found(to_mark_failed)?;
        if displaced_best_header {
            // Stepped back it is `to_mark_failed`'s parent; another branch may have more work.
            self.hold.chain().node_index()?.recalculate_best_header();
        }
        // :4035-4038
        let ibd = self.is_ibd();
        self.updated_block_tip(tip, None, ibd);
        // :4042-4044
        if was_in_chain {
            let prev = entry(self.reader, to_mark_failed).prev.expect("not genesis");
            self.ui.push((self.loading.sync_state(ibd), prev));
        }
        Ok(())
    }
}

impl V {
    /// Core `InvalidateBlock` (`validation.cpp:3889-4046`), inside a class C operation. `false` is
    /// Core's `false` with a valid state (genesis, a failed disconnect, or the block back in the
    /// active chain); the inner `Err` is `UpdateTip`'s throw out of a disconnect with nothing
    /// queued, with its text (dashpay/dash#8098, BL-987); `Err` is `AbortNode`, which V has
    /// stopped on before its caller logs (CH3b D213), or one of Core's asserts. `kept` is set when
    /// the `Err` is a fault a failed disconnect's undo met, where Core's `false` leaves `state`
    /// valid (CH7 D102, D103).
    pub(super) fn invalidate_block(
        &mut self,
        id: BlockId,
        kept: &mut bool,
    ) -> Result<Result<bool, String>, Fatal> {
        let r = self.invalidate(id, kept);
        self.abort_at_fault(r)
    }

    fn invalidate(&mut self, id: BlockId, kept: &mut bool) -> Result<Result<bool, String>, Fatal> {
        debug_assert!(self.in_composite(), "m_chainstate_mutex (:3908)");
        // CH4-4: the read-ahead's path may lead through `id`.
        self.read_ahead.advance_epoch();
        let Some(parent) = entry(&self.reader, id).prev else {
            return Ok(Ok(false));
        };
        let mut to_mark_failed = id;
        let mut was_in_chain = false;
        let mut progress = Progress::default();
        // :3916-3933
        let floor = self.idx.key_of(&self.reader, parent);
        // The plant this operation runs with, read once: arming mid-walk changes no iteration.
        #[cfg(feature = "planted-bugs")]
        let planted = *self.planted.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        for c in self.chain.ids() {
            let e = entry(&self.reader, c);
            if !self.chain.active_contains_private(c)
                && self.idx.key(&e) >= floor
                && self.idx.is_candidate_eligible(&e)
            {
                progress.by_work.entry(e.chain_work).or_default().push(c);
            }
        }
        loop {
            // :3937-3940: Core's `cs_main` is free here (§2.4).
            if self.shutdown_requested() {
                break;
            }
            self.release_point()?;
            self.limit_queue()?;
            let mut h = self.hold();
            #[cfg(feature = "planted-bugs")]
            {
                h.planted = planted;
            }
            if !h.chain().active_contains_private(id) {
                let r = h.release();
                self.after_release(r);
                break;
            }
            was_in_chain = true;
            let walked = h.invalidate_iteration(id, to_mark_failed, &mut progress, kept)?;
            let r = h.release();
            self.after_release(r);
            match walked {
                Walk::Walked(walked) => to_mark_failed = walked,
                Walk::Failed => return Ok(Ok(false)),
                Walk::Thrown(msg) => return Ok(Err(msg)),
            }
        }
        // :4006
        self.check_block_index()?;
        let mut h = self.hold();
        #[cfg(feature = "planted-bugs")]
        {
            h.planted = planted;
        }
        // :4010-4013
        let interfered = h.chain().active_contains_private(to_mark_failed);
        if !interfered {
            h.invalidate_final(to_mark_failed, was_in_chain, progress.displaced_best_header)?;
        }
        let r = h.release();
        self.after_release(r);
        Ok(Ok(!interfered))
    }

    /// `reconsiderblock`'s `cs_main` scope (`rpc:2052-2060` at v24.0.0): Core
    /// `ResetBlockFailureFlags`.
    pub(super) fn reconsider_block(
        &mut self,
        id: BlockId,
        ignore_chainlocks: bool,
    ) -> Result<(), Fatal> {
        self.reset_failure_flags(id, ignore_chainlocks)?;
        self.scope_end();
        Ok(())
    }

    /// [`Self::reconsider_block`] without its publication.
    fn reset_failure_flags(&mut self, id: BlockId, ignore_chainlocks: bool) -> Result<(), Fatal> {
        // CH4-4: a reconsidered chain may beat the read-ahead's path.
        self.read_ahead.advance_epoch();
        let report = self.chain.node_index()?.reset_failure_flags(id, ignore_chainlocks);
        self.after_reset(&report);
        Ok(())
    }

    /// The node half of Core's `ResetBlockFailureFlags` (`validation.cpp:4186-4230`), after
    /// SB4's index half: `m_best_invalid` cleared if it was reset, the promoted children out of
    /// the candidates, and each reconsidered entry with its transactions offered to
    /// `TryAddBlockIndexCandidate`.
    pub(super) fn after_reset(&mut self, report: &ResetReport) {
        if self.idx.best_invalid().is_some_and(|b| report.reconsidered.contains(&b)) {
            self.idx.set_best_invalid(None);
        }
        for &p in &report.promoted {
            self.idx.candidates_erase(p);
        }
        let tip = self.chain.private_tip().map(|(t, _)| t.id);
        for &r in &report.reconsidered {
            if self.idx.is_candidate_eligible(&entry(&self.reader, r)) {
                self.idx.try_add_candidate(&self.reader, r, tip);
            }
        }
    }

    /// Core `PreciousBlock`'s `cs_main` scope (`validation.cpp:3862-3884`): `false` is its early
    /// return for a block with less work than the tip (`:3864-3867`), which changes nothing and
    /// skips ABC.
    pub(super) fn precious_block(&mut self, id: BlockId) -> bool {
        let tip = self.chain.private_tip().expect("init connected genesis").0.id;
        let tip_work = entry(&self.reader, tip).chain_work;
        let e = entry(&self.reader, id);
        if e.chain_work < tip_work {
            return false;
        }
        let seq = self.idx.take_precious_sequence_id(tip_work);
        self.idx.candidates_erase(id);
        self.idx.set_sequence_id(&self.reader, id, seq);
        if self.idx.is_candidate_eligible(&e) {
            self.idx.candidates_insert(&self.reader, id);
            self.idx.prune_block_index_candidates(&self.reader, tip);
        }
        self.scope_end();
        true
    }

    /// `NetInstantSend::ResolveBlockConflicts` inside a class C operation, with InstantSend's half
    /// asked through the [`IsConflicts`](super::seams::IsConflicts) seam (D42): a ChainLocked
    /// conflict removes the lock (ChainLocks win); otherwise each conflicting block is invalidated,
    /// then reset, or passed by `ActivateBestChain` when the lock's transaction is known.
    /// Serializing Core's per-block scopes in one command is one of Core's schedules. A call that
    /// fails ends it, in [`IsResolution::ShuttingDown`] or a fatal error
    /// ([`Self::give_up_conflicts`]).
    // Core: v24.1.0-rc.3 instantsend/net_instantsend.cpp ResolveBlockConflicts
    pub(super) fn resolve_block_conflicts(
        &mut self,
        lock: &Hash256,
        txid: &Hash256,
    ) -> Result<IsResolution, Fatal> {
        let conflicts = self.is.retrieve_conflicts(lock);
        if conflicts.is_empty() {
            return Ok(IsResolution::NoConflict);
        }
        let mut blocks = Vec::with_capacity(conflicts.len());
        for hash in conflicts {
            let id = self.reader.lookup(&hash).ok_or_else(|| {
                Fatal::new(format!("an InstantSend conflict in unknown block {hash}"))
            })?;
            blocks.push((hash, id));
        }
        // is:588-607 at v24.0.0
        for &(hash, id) in &blocks {
            if self.chain.has_chainlock(entry(&self.reader, id).height, &hash)? {
                tracing::info!(
                    "NetInstantSend::ResolveBlockConflicts -- txid={txid}, islock={lock}: at \
                     least one conflicted TX already got a ChainLock"
                );
                self.is.remove_conflicting_lock(lock);
                return Ok(IsResolution::LockRemoved);
            }
        }
        let has_tx = self.is.has_tx_for_lock(lock);
        for (hash, id) in blocks {
            self.is.clear_conflicting(lock, &hash);
            tracing::info!("NetInstantSend::ResolveBlockConflicts -- invalidating block {hash}");
            let what = "NetInstantSend::ResolveBlockConflicts -- InvalidateBlock";
            let mut kept = false;
            let invalidated = match self.invalidate_block(id, &mut kept) {
                Ok(Err(msg)) => return Err(Fatal::assert(format!("DisconnectTip: {msg}"))),
                Ok(Ok(done)) => Ok(done),
                // Core's process ended in the call, or SB4's contract broke, after which nothing
                // is flushed.
                Err(f) if f.is_contract() || (!kept && !f.caller_logs()) => {
                    return Err(logged_after_stop(what, kept, f));
                }
                Err(f) => Err(f),
            };
            if !has_tx {
                tracing::info!("NetInstantSend::ResolveBlockConflicts -- resetting block {hash}");
                self.reset_failure_flags(id, false)?;
                // V has stopped on an `Err`: the reset is for the shutdown flush, and readers keep
                // the last view.
                if invalidated.is_ok() {
                    self.scope_end();
                }
            }
            match invalidated {
                Ok(true) => {}
                Ok(false) => return self.give_up_conflicts(what, "Valid"),
                Err(f) => return Err(logged_after_stop(what, kept, f)),
            }
        }
        if has_tx {
            let what = "NetInstantSend::ResolveBlockConflicts -- ActivateBestChain";
            self.activate_best_chain(None).map_err(|f| logged_after_stop(what, false, f))?;
            match self.abc_failed.take() {
                Some(AbcFailure::Error(state)) => return self.give_up_conflicts(what, &state),
                // Core: util/thread.cpp:23-26 at v24.0.3
                Some(AbcFailure::Thrown(e)) => {
                    return Err(Fatal::assert(format!("\"isman\" raised an exception\n{e}")));
                }
                None => {}
            }
        }
        Ok(IsResolution::Invalidated {
            activated: has_tx,
        })
    }

    /// Core's `give_up` in `ResolveBlockConflicts`, after `what`'s `false` with `state`: nothing
    /// more once a shutdown was requested, but for V's stop on a failure somebody else has reported
    /// (CH3b D213, D237); else a fatal error, on which V stops and the node shuts down normally.
    /// Core goes on with the lock after a stall on its own evo state; V has none, as such a fault
    /// is an `AbortNode` here. The lock's worker reads the node's flag alone: V's own stop sets it
    /// with V's latch, and the node joins the worker before it stops V.
    // Core: v24.1.0-rc.3 instantsend/net_instantsend.cpp ResolveBlockConflicts
    fn give_up_conflicts(&mut self, what: &str, state: &str) -> Result<IsResolution, Fatal> {
        self.stop_if_latched(what, state)?;
        tracing::info!("{what} failed: {state}");
        if self.shutdown_requested() {
            return Ok(IsResolution::ShuttingDown);
        }
        self.abort_at_fault(Err(Fatal::new(format!(
            "NetInstantSend::ResolveBlockConflicts -- resolving a block conflict failed: {state}"
        ))))
    }

    /// V's stop on a failure the store latch holds (CH3b D213, D237), after `what`'s `false` with
    /// `state`: once whoever latched it has reported it, `what`'s line follows, but not after one
    /// of Core's asserts, which ended Core's process.
    pub(super) fn stop_if_latched(&mut self, what: &str, state: &str) -> Result<(), Fatal> {
        let latched = self.admit_deferred();
        self.abort_at_fault(latched).inspect_err(|f| {
            if f.caller_logs() {
                tracing::info!("{what} failed: {state}");
            }
        })
    }
}

/// `f`, on which V has stopped where it arose ([`V::abort_at_fault`], D213), once its caller
/// `what` has logged Core's `false`: v24.1's callers then return, as the node is shutting down, where
/// v24.0.7's asserted. The line carries the `AbortNode`'s message, or `Valid` for a fault the undo
/// of a failed disconnect met (`kept`), which leaves Core's fresh state valid (CH7 D102, D103;
/// BL-778). One of Core's asserts or a coins read fault ended Core's process first: no line.
pub(super) fn logged_after_stop(what: &str, kept: bool, f: Fatal) -> Fatal {
    if kept {
        tracing::info!("{what} failed: Valid");
    } else if f.caller_logs() {
        tracing::info!("{what} failed: {f}");
    }
    f
}
