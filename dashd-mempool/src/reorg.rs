//! `MaybeUpdateMempoolForReorg` (`validation.cpp:425-525` at v24.0.0) on the held pool, in Core's
//! order: [`readd_disconnected`] puts each disconnected transaction back through
//! `AcceptToMemoryPool` or removes it with its descendants, then [`finish_reorg`] fixes the
//! re-added entries' in-pool descendants (`UpdateTransactionsFromBlock`), runs `removeForReorg`
//! with `filter_final_and_mature`, and `LimitMempoolSize`. Every removal and admission, and each
//! re-add's flush signal, reaches `signals` as it occurs.

use std::collections::BTreeSet;

use dash_consensus::TxRef;
use dash_params::ChainSetup;
use dash_primitives::TxHash;
use dashd_chainstate::chain::{AdmissionFault, Fatal, ReorgCx};

use crate::accept::chain::is_provider_type;
use crate::accept::finalize::{limit_mempool_size, uncache_all};
use crate::accept::reorg_filter::{filter_final_and_mature, test_lock_point_validity};
use crate::accept::single::{accept_single_transaction, log_refusal};
use crate::accept::special::check_special_tx_at_tip;
use crate::accept::{
    AcceptArgs, AcceptChain, AcceptSignals, StatelessRecord, announce_removals, with_coins,
};
use crate::pool::PoolState;
use crate::types::{MemPoolRemovalReason, MempoolAcceptResultType};

/// What the steps before it leave for [`finish_reorg`]: `vHashUpdate`, the re-added txids in
/// re-add order; the provider transactions [`check_provider_txs`] refused; and the fault that
/// stopped them, if one did.
#[derive(Default)]
pub struct Readded {
    pub update: Vec<TxHash>,
    pub refused: BTreeSet<TxHash>,
    pub fault: Option<Fatal>,
}

/// The re-add loop over `queued` (`disconnectpool.take()`), in reverse: without `add`
/// (`fAddToMempool` false), for a coinbase, or for a transaction `AcceptToMemoryPool` at `add`'s
/// time with `bypass_limits` does not admit, `removeRecursive(tx, REORG)`; otherwise a
/// transaction now held joins `vHashUpdate`. A refused admission is logged as Core logs it and
/// its newly cached coins are uncached; its verdict is otherwise ignored. A fault stops the loop
/// and is returned with what was re-added before it, so the pool is still finished; a fault in
/// the re-add's PERIODIC flush comes after its admission, so that re-add is counted first.
// Core: validation.cpp:439-458, :1743-1754 at v24.0.0
pub fn readd_disconnected(
    state: &mut PoolState,
    queued: &[TxRef],
    mut add: Option<(&mut dyn AcceptChain, i64)>,
    signals: &mut dyn AcceptSignals,
) -> Readded {
    let mut update = Vec::new();
    for tx in queued.iter().rev() {
        let mut flush_fault = None;
        let admitted = match add.as_mut() {
            Some((chain, now)) if !tx.is_coinbase() => {
                match readd_one(state, &mut **chain, *now, tx, signals) {
                    Ok((admitted, fault)) => {
                        flush_fault = fault;
                        admitted
                    }
                    Err(fault) => {
                        return Readded {
                            update,
                            fault: Some(fault),
                            ..Readded::default()
                        };
                    }
                }
            }
            _ => false,
        };
        if !admitted {
            state.remove_recursive(tx, MemPoolRemovalReason::Reorg);
            announce_removals(state, signals);
        } else if state.exists(&tx.txid()) {
            update.push(tx.txid());
        }
        if flush_fault.is_some() {
            return Readded {
                update,
                fault: flush_fault,
                ..Readded::default()
            };
        }
    }
    Readded {
        update,
        ..Readded::default()
    }
}

/// Whether [`check_provider_txs`] has anything to check.
pub fn has_provider_tx(state: &PoolState) -> bool {
    provider_txs(state).next().is_some()
}

// Core: v24.1.0-rc.3 src/evo/specialtx.cpp:28-43 IsProviderTx
fn provider_txs(state: &PoolState) -> impl Iterator<Item = (&TxHash, &TxRef)> {
    state
        .entries()
        .iter()
        .map(|(txid, entry)| (txid, entry.tx()))
        .filter(|(_, tx)| tx.is_special_tx_version() && is_provider_type(tx.tx_type()))
}

/// `filter_final_and_mature`'s `CheckSpecialTx(tx, tip, GetSpecialTxRules(tip), CoinsTip(),
/// /*check_sigs=*/true)` of every provider transaction in the pool, as the reorg may have changed
/// the masternode list under it. It reads nothing of the pool, so it runs in `chain`'s turn ahead
/// of [`finish_reorg`], which removes what it refuses. A missing MNHF row refuses, as it does a
/// re-add (CH7 D131).
// Core: v24.1.0-rc.3 src/validation.cpp:446-453
pub fn check_provider_txs(state: &PoolState, readded: &mut Readded, chain: &mut dyn AcceptChain) {
    for (txid, tx) in provider_txs(state) {
        let checked = match chain.special_tx_rules() {
            Ok(rules) => check_special_tx_at_tip(chain, tx, rules).map(|verdict| verdict.is_ok()),
            Err(AdmissionFault::Unavailable(_)) => Ok(false),
            Err(AdmissionFault::DbError(_)) => Err(Fatal::assert("reorg: an IS read thrown")),
            Err(AdmissionFault::Fatal(fatal)) => Err(fatal),
        };
        match checked {
            Ok(true) => {}
            Ok(false) => {
                readded.refused.insert(*txid);
            }
            Err(fault) => {
                readded.fault = Some(fault);
                return;
            }
        }
    }
}

/// `AcceptToMemoryPool(*this, tx, GetTime(), /*bypass_limits=*/true, /*test_accept=*/false)`:
/// whether it was VALID. As every `AcceptToMemoryPool` call, it ends with the uncache of a
/// refusal's coins and `FlushStateToDisk(PERIODIC)`, here the hold's, which reads the usage of
/// the pool this re-add holds. The flush's fault is returned beside the verdict, as the
/// admission it follows stands. A missing MNHF row is not admitted, with no log line, uncache or
/// flush, and the drain goes on. Core's `EvoDbMissingStateError` leaves the drain and the step
/// that called it instead (`validation.cpp:451`, `:3691`, `:3979`, `:4140` at v24.0.3; a
/// departure, CH7 D131).
// Core: validation.cpp:449-451, :1732-1761 at v24.0.2
fn readd_one(
    state: &mut PoolState,
    chain: &mut dyn AcceptChain,
    now: i64,
    tx: &TxRef,
    signals: &mut dyn AcceptSignals,
) -> Result<(bool, Option<Fatal>), Fatal> {
    let record = StatelessRecord::new(tx, state.options());
    let args = AcceptArgs::single_accept(now, true, false);
    let mut uncache = Vec::new();
    let result = match accept_single_transaction(
        state,
        &mut *chain,
        signals,
        tx,
        &record,
        &args,
        &mut uncache,
    ) {
        Ok(result) => result,
        Err(AdmissionFault::Unavailable(_)) => return Ok((false, None)),
        Err(AdmissionFault::DbError(_)) => return Err(Fatal::assert("readd: an IS read thrown")),
        Err(AdmissionFault::Fatal(fatal)) => return Err(fatal),
    };
    let valid = result.result_type == MempoolAcceptResultType::Valid;
    if !valid {
        log_refusal(tx, &result);
        if !uncache.is_empty() {
            with_coins(chain, |coins| {
                uncache_all(coins, &uncache);
                Ok(())
            })?;
        }
    }
    let usage = state.dynamic_memory_usage() as u64;
    let flushed = chain.flush_periodic_in_hold(usage, &mut |event| signals.flushed(event));
    Ok((valid, flushed.err()))
}

/// The rest of `MaybeUpdateMempoolForReorg` after the re-add: `UpdateTransactionsFromBlock`
/// over `readded.update`, which runs even after a re-add fault so the pool's links and package
/// state stay consistent; then, without a fault, `removeForReorg(filter_final_and_mature)` over
/// `cx` and `readded.refused`, and `LimitMempoolSize`, which uncaches through `cx`.
///
/// # Errors
///
/// The re-add's fault, the filter's (before it applies anything) or its final assert, or the
/// uncache's coins fault.
// Core: validation.cpp:460-524 at v24.0.2
pub fn finish_reorg(
    state: &mut PoolState,
    params: &ChainSetup,
    readded: Readded,
    cx: &mut dyn ReorgCx,
    signals: &mut dyn AcceptSignals,
) -> Result<(), Fatal> {
    state.update_transactions_from_block(&readded.update);
    announce_removals(state, signals);
    if let Some(fault) = readded.fault {
        return Err(fault);
    }
    let filtered = remove_for_reorg(state, params, readded.refused, cx);
    announce_removals(state, signals);
    filtered?;
    let limited = limit_mempool_size(state, |outpoints| cx.uncache(outpoints));
    announce_removals(state, signals);
    limited
}

/// `removeForReorg(chain, filter_final_and_mature)`: every entry not already in `refused` filtered
/// before any is removed, recalculated lock points applied to the entries they belong to, then
/// each removed entry with its descendants, then Core's assert that every remaining entry's lock
/// points are valid.
///
/// # Errors
///
/// The filter's fault, before anything is applied, or the final assert.
// Core: txmempool.cpp:937-956, validation.cpp:476-522 at v24.0.0
fn remove_for_reorg(
    state: &mut PoolState,
    params: &ChainSetup,
    refused: BTreeSet<TxHash>,
    cx: &mut dyn ReorgCx,
) -> Result<(), Fatal> {
    let mut remove = refused;
    let mut updates = Vec::new();
    for (txid, entry) in state.entries() {
        if remove.contains(txid) {
            continue;
        }
        let (removed, lock_points) = filter_final_and_mature(params, &*state, entry, cx)?;
        if let Some(lock_points) = lock_points {
            updates.push((*txid, lock_points));
        }
        if removed {
            remove.insert(*txid);
        }
    }
    for (txid, lock_points) in updates {
        state.update_lock_points(txid, lock_points);
    }
    let mut all = BTreeSet::new();
    for txid in remove {
        all.extend(state.calculate_descendants(txid));
    }
    state.remove_staged(&all, false, MemPoolRemovalReason::Reorg);
    for entry in state.entries().values() {
        if !test_lock_point_validity(&*cx, &entry.metadata().lock_points) {
            return Err(Fatal::assert("removeForReorg: TestLockPointValidity of a kept entry"));
        }
    }
    Ok(())
}

#[cfg(all(test, feature = "test-support"))]
#[path = "reorg_tests.rs"]
mod tests;
