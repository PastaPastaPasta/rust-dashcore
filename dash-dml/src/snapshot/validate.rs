//! `EvoSnapshot::Validate` and the diff-chain replay it runs (`snapshot.cpp`:31-125, 153-393),
//! with `CDeterministicMNList::ApplyDiffForSnapshot` (`deterministicmns.cpp`:417-459). Every
//! refusal is Core's `what()`.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use dash_consensus::primitives::canonical::TRANSACTION_COINBASE;
use dash_consensus::tx::MAX_TX_EXTRA_PAYLOAD;
use dash_consensus::{Tx, money_range};
use dash_evo::llmq::SnapshotSkipMode;
use dash_params::LlmqTypeExt;
use dash_primitives::BlockHash;
use dash_types::Numeric;

use super::codec::{
    bootstrap_key, commitment_key, history_key, is_indexed, is_strictly_sorted_by, modifier_key,
    quorum_key, rotation_key, sorted_by,
};
use super::{
    EVO_SNAPSHOT_VERSION, EvoSnapshot, MAX_BOOTSTRAP_WORK, MAX_COINBASE_BRANCH, MAX_COINBASE_BYTES,
    MAX_CREDIT_HISTORY, MAX_MNHF_SIGNALS, MAX_MODIFIERS, MAX_QUORUM_SIZE, MAX_RANGES,
    MAX_RECONSTRUCTION_RECORDS, MAX_SKIPLIST_ENTRIES, MinedQuorumCommitment, QuorumSnapshotData,
    max_historical_mn_lists, max_historical_mn_operations, max_rotation_snapshots,
    snapshot_commitment_count, snapshot_llmq_params,
};
use crate::codec::{
    CodecError, MAX_MNS, NetInfoValidity, PrefixRuns, Reader, canonical_mn_list_content_hash,
    check_canonical_invariants, check_canonical_list, check_mn_encoding, check_prefix_runs,
    check_state_diff_encoding,
};
use crate::diff::MnListDiff;
use crate::list::MnList;
use crate::types::Dmn;

/// The commitment versions Core defines (`LEGACY_BLS_NON_INDEXED` .. `BASIC_BLS_INDEXED`).
const COMMITMENT_VERSIONS: std::ops::RangeInclusive<u16> = 1..=4;

/// `ValidateCommitments`: one of a type's two commitment sets. `quorum_hashes` spans both sets;
/// the quorum indexes are distinct within a set only.
// Core: evo/snapshot.cpp:31 ValidateCommitments
fn validate_commitments(
    data: &QuorumSnapshotData,
    commitments: &[MinedQuorumCommitment],
    quorum_hashes: &mut BTreeSet<[u8; 32]>,
    require_canonical_order: bool,
) -> Result<(), CodecError> {
    if require_canonical_order && !is_strictly_sorted_by(commitments, commitment_key) {
        return Err(CodecError::new("noncanonical evo quorum commitments"));
    }
    let params = snapshot_llmq_params(data.llmq_type)?;
    let mut quorum_indexes = BTreeSet::new();
    for entry in commitments {
        let qc = &entry.commitment;
        let indexed = is_indexed(qc.version());
        if qc.signers().num_bits() != qc.valid_members().num_bits()
            || qc.signers().num_bits() == 0
            || qc.signers().num_bits() > MAX_QUORUM_SIZE as u64
        {
            return Err(CodecError::new("invalid evo quorum commitment sizes"));
        }
        if !COMMITMENT_VERSIONS.contains(&qc.version()) {
            return Err(CodecError::new("unknown evo quorum commitment version"));
        }
        if entry.quorum_base_block_hash.is_null()
            || entry.work_block_hash.is_null()
            || entry.mined_block_hash.is_null()
        {
            return Err(CodecError::new("null evo quorum commitment block hash"));
        }
        if qc.llmq_type() != data.llmq_type {
            return Err(CodecError::new("mismatched evo quorum commitment type"));
        }
        if qc.quorum_hash().as_bytes() != entry.quorum_base_block_hash.as_bytes() {
            return Err(CodecError::new("mismatched evo quorum commitment base hash"));
        }
        if indexed != data.rotation_enabled {
            return Err(CodecError::new("mismatched evo quorum rotation version"));
        }
        // Core's `quorumIndex` is 0 unless an indexed version read it.
        let index = qc.quorum_index().unwrap_or(0);
        if indexed
            && (index < 0 || i32::from(index) >= i32::from(params.signing_active_quorum_count))
        {
            return Err(CodecError::new("invalid evo quorum index"));
        }
        if !quorum_hashes.insert(*entry.quorum_base_block_hash.as_bytes()) {
            return Err(CodecError::new("duplicate evo quorum base hash"));
        }
        if indexed && !quorum_indexes.insert(index) {
            return Err(CodecError::new("duplicate evo quorum index"));
        }
    }
    Ok(())
}

/// `Validate`'s checks on the base coinbase alone. A 64-byte transaction could pass for an inner
/// merkle node. The CbTx's version and height come before its scheme-dependent fields, so the
/// height is read without knowing the scheme.
// Core: evo/snapshot.cpp:227-243
fn check_base_coinbase(coinbase: &Tx, base_height: i32) -> Result<(), CodecError> {
    let size = coinbase.size() as usize;
    if !coinbase.is_coinbase()
        || coinbase.tx_type().to_base() != TRANSACTION_COINBASE
        || coinbase.extra_payload().len() > MAX_TX_EXTRA_PAYLOAD
        || size <= 64
        || size > MAX_COINBASE_BYTES
    {
        return Err(CodecError::new("invalid evo snapshot base coinbase"));
    }
    let mut payload: &[u8] = coinbase.extra_payload();
    let mut r = Reader::new(&mut payload, None);
    r.u16()?;
    if r.i32()? != base_height {
        return Err(CodecError::new("evo snapshot base coinbase height mismatch"));
    }
    Ok(())
}

/// `ValidateHashPrefixRuns` over the leading 64 bits of `hashes`.
fn check_hash_prefix_runs(hashes: impl Iterator<Item = u64>) -> Result<(), CodecError> {
    let mut prefixes: Vec<u64> = hashes.collect();
    prefixes.sort_unstable();
    check_prefix_runs(prefixes.into_iter())
}

impl MnList {
    /// `ApplyDiffForSnapshot(block_hash, height, total_registered_count, diff)`: a historical
    /// diff spanning many blocks. The removals, then every updated masternode taken out before
    /// any is put back (surviving masternodes may have exchanged unique properties between the
    /// endpoints), then the additions, without bumping the counter; then the counter. On `Err`
    /// the list is in an unspecified state, as Core's is (the replay discards it).
    // Core: evo/deterministicmns.cpp:417 CDeterministicMNList::ApplyDiffForSnapshot
    fn apply_diff_for_snapshot(
        &mut self,
        block_hash: BlockHash,
        height: i32,
        total_registered_count: u32,
        diff: &MnListDiff,
    ) -> Result<(), CodecError> {
        if height < 0 {
            return Err(CodecError::new("negative historical MN-list height"));
        }
        if diff.added.iter().any(|dmn| {
            self.get_by_internal_id(dmn.internal_id).is_some()
                || self.get(&dmn.pro_tx_hash).is_some()
        }) {
            return Err(CodecError::new("historical MN-diff addition reuses an existing identity"));
        }
        self.set_position(block_hash, height);
        let list_error = |e: crate::list::MnListError| CodecError::new(e.core_message());
        for id in &diff.removed {
            let pro_tx = self
                .get_by_internal_id(*id)
                .ok_or_else(|| {
                    CodecError::new(format!(
                        "ApplyDiffForSnapshot: can't find a removed masternode, id={id}"
                    ))
                })?
                .pro_tx_hash;
            self.remove_mn(&pro_tx).map_err(list_error)?;
        }
        // Core walks `updatedMNs`, a salted `unordered_map` filled in ascending id order. In
        // libstdc++ each new node goes before its bucket's first, so up to two updates are always
        // walked in descending order, and more are unless ids share a bucket (O9b-S6a-notes D22).
        // The order only decides which refusal is reported when several apply.
        let mut updated = Vec::with_capacity(diff.updated.len());
        for (id, state) in diff.updated.iter().rev() {
            let old = Arc::clone(self.get_by_internal_id(*id).ok_or_else(|| {
                CodecError::new(format!(
                    "ApplyDiffForSnapshot: can't find an updated masternode, id={id}"
                ))
            })?);
            let (hot, cold) = state.apply(&old.hot, &old.cold);
            self.remove_mn(&old.pro_tx_hash).map_err(list_error)?;
            updated.push(Arc::new(Dmn {
                hot,
                cold,
                ..Dmn::clone(&old)
            }));
        }
        for dmn in updated.into_iter().chain(diff.added.iter().cloned()) {
            self.add_mn(dmn, false).map_err(list_error)?;
        }
        self.set_total_registered(total_registered_count);
        self.mark_decoded();
        Ok(())
    }
}

impl EvoSnapshot {
    /// `ReconstructHistoricalMNLists`: the diff chain replayed newest first from the base list,
    /// each list checked as Core checks it and compared with its `canonical_list_hash`. The
    /// lists are keyed by their block hash's bytes. `max_records` is Core's record budget
    /// ([`MAX_RECONSTRUCTION_RECORDS`] by default).
    ///
    /// # Errors
    ///
    /// Core's `error`, the `what()` of the exception it caught.
    // Core: evo/snapshot.cpp:153 ReconstructHistoricalMNLists
    pub fn reconstruct_historical_mn_lists(
        &self,
        net: &dyn NetInfoValidity,
        max_records: usize,
    ) -> Result<BTreeMap<[u8; 32], MnList>, String> {
        let what = |e: CodecError| e.core_what();
        let refuse = |text: &str| Err(CodecError::new(text).core_what());
        let mut lists = BTreeMap::new();
        let mut current = self.mn_list.clone();
        let mut previous_hash = self.base_block_hash;
        let mut previous_height = current.height();
        let mut records_processed = 0usize;
        let mut bytes = Vec::new();
        let history = sorted_by(&self.historical_mn_list_diffs, history_key);
        for entry in history {
            // Newest first: every target is a block not yet seen, and the registration counter,
            // which only grows on-chain, does not grow.
            if entry.previous_block_hash != previous_hash
                || entry.block_hash.is_null()
                || entry.block_hash == self.base_block_hash
                || lists.contains_key(entry.block_hash.as_bytes())
                || entry.height < 0
                || entry.height >= previous_height
                || entry.total_registered_count > current.total_registered()
                || entry.canonical_list_hash.is_null()
            {
                return refuse("broken historical MN-list diff chain");
            }
            records_processed += current.len() + entry.diff.added.len();
            if records_processed > max_records {
                return refuse("historical MN-list reconstruction record budget exceeded");
            }
            check_hash_prefix_runs(
                current.iter().chain(&entry.diff.added).map(|dmn| dmn.pro_tx_hash.immer_hash()),
            )
            .map_err(what)?;
            for dmn in &entry.diff.added {
                check_mn_encoding(dmn, &mut bytes).map_err(what)?;
            }
            // Updates in Core's order, as `apply_diff_for_snapshot` walks them (D22).
            for (_, state) in entry.diff.updated.iter().rev() {
                check_state_diff_encoding(state).map_err(what)?;
            }
            // Its exceptions are `std::runtime_error`s, whose `what()` is their text.
            current
                .apply_diff_for_snapshot(
                    entry.block_hash,
                    entry.height,
                    entry.total_registered_count,
                    &entry.diff,
                )
                .map_err(|e| e.to_string())?;
            check_canonical_invariants(&current, net, PrefixRuns::Bounded).map_err(what)?;
            // An update can combine individually bounded fields into an oversized masternode.
            for (id, _) in entry.diff.updated.iter().rev() {
                let dmn =
                    current.get_by_internal_id(*id).expect("ApplyDiffForSnapshot put it back");
                check_mn_encoding(dmn, &mut bytes).map_err(what)?;
            }
            if canonical_mn_list_content_hash(&current) != entry.canonical_list_hash {
                return refuse("historical MN-list diff hash mismatch");
            }
            lists.insert(*entry.block_hash.as_bytes(), current.clone());
            previous_hash = entry.block_hash;
            previous_height = entry.height;
        }
        Ok(lists)
    }

    /// `Validate(require_canonical_order)`: every invariant that needs no chainstate, in Core's
    /// order. The decoder runs it in canonical-order mode, which also requires every collection
    /// in its canonical order.
    // Core: evo/snapshot.cpp:218 EvoSnapshot::Validate
    pub fn validate(
        &self,
        require_canonical_order: bool,
        net: &dyn NetInfoValidity,
    ) -> Result<(), CodecError> {
        if self.version != EVO_SNAPSHOT_VERSION {
            return Err(CodecError::new("unsupported evo snapshot version"));
        }
        if self.base_block_hash.is_null() || *self.mn_list.block_hash() != self.base_block_hash {
            return Err(CodecError::new("evo snapshot base block mismatch"));
        }
        check_canonical_list(&self.mn_list, net, PrefixRuns::Bounded)?;
        if let Some(coinbase) = &self.base_coinbase {
            check_base_coinbase(coinbase, self.mn_list.height())?;
            if self.base_coinbase_branch.len() > MAX_COINBASE_BRANCH {
                return Err(CodecError::new("oversized evo snapshot base coinbase branch"));
            }
        } else if !self.base_coinbase_branch.is_empty()
            || !self.mn_list.is_empty()
            || !self.quorums.is_empty()
        {
            return Err(CodecError::new("evo snapshot state without a base coinbase"));
        }
        if self.quorums.len() > dash_params::LlmqType::AVAILABLE.len()
            || self.historical_mn_list_diffs.len() > max_historical_mn_lists()
            || self.quorum_modifiers.len() > MAX_MODIFIERS
            || self.mnhf_signals.len() > MAX_MNHF_SIGNALS
        {
            return Err(CodecError::new("oversized evo snapshot collection"));
        }
        // The decoder charges the same amounts while streaming: without this a snapshot could
        // validate, be hashed and be written, yet not decode from its own bytes.
        let operations: usize = self
            .historical_mn_list_diffs
            .iter()
            .map(|h| h.diff.added.len() + h.diff.updated.len() + h.diff.removed.len())
            .sum();
        if operations > max_historical_mn_operations() {
            return Err(CodecError::new("historical MN-diff operation budget exceeded"));
        }
        let pool = &self.credit_pool;
        if !money_range(pool.locked)
            || !money_range(pool.current_limit)
            || !money_range(pool.lately_unlocked)
            || pool.current_limit > pool.locked
        {
            return Err(CodecError::new("invalid evo snapshot credit pool amounts"));
        }
        if pool.indexes.range_count() as u64 > MAX_RANGES {
            return Err(CodecError::new("oversized CRangesSet range count"));
        }
        if self.credit_history.len() > MAX_CREDIT_HISTORY {
            return Err(CodecError::new("oversized evo snapshot credit history"));
        }
        let mut window_unlocked = 0i64;
        for entry in &self.credit_history {
            window_unlocked = window_unlocked
                .checked_add(entry.unlocked)
                .filter(|&sum| {
                    money_range(entry.balance) && money_range(entry.unlocked) && money_range(sum)
                })
                .ok_or_else(|| CodecError::new("invalid evo snapshot credit history amount"))?;
        }
        if window_unlocked != pool.lately_unlocked
            || self.credit_history.last().is_some_and(|entry| entry.balance != pool.locked)
        {
            return Err(CodecError::new(
                "evo snapshot credit history disagrees with the credit pool",
            ));
        }
        for (&bit, &height) in &self.mnhf_signals {
            if usize::from(bit) >= MAX_MNHF_SIGNALS || height < 0 || height > self.mn_list.height()
            {
                return Err(CodecError::new("invalid evo snapshot MNHF signal"));
            }
        }
        if require_canonical_order
            && (!is_strictly_sorted_by(&self.quorums, quorum_key)
                || !is_strictly_sorted_by(&self.historical_mn_list_diffs, history_key)
                || !is_strictly_sorted_by(&self.quorum_modifiers, modifier_key))
        {
            return Err(CodecError::new("noncanonical evo snapshot top-level order"));
        }

        let historical = self
            .reconstruct_historical_mn_lists(net, MAX_RECONSTRUCTION_RECORDS)
            .map_err(CodecError::new)?;
        let mut required_modifiers = BTreeSet::new();
        let mut quorum_types = BTreeSet::new();
        for data in &self.quorums {
            let params = snapshot_llmq_params(data.llmq_type)?;
            if !quorum_types.insert(data.llmq_type.to_base())
                || (data.rotation_enabled && !params.use_rotation)
            {
                return Err(CodecError::new("invalid evo quorum type"));
            }
            let active = usize::from(params.signing_active_quorum_count);
            let total = snapshot_commitment_count(&params, data.rotation_enabled)?;
            let max_snapshots = if data.rotation_enabled {
                max_rotation_snapshots(&params)
            } else {
                0
            };
            if data.active_commitments.len() > active
                || data.safety_commitments.len() > total.saturating_sub(active)
                || data.rotation_snapshots.len() > max_snapshots
                || data.bootstrap_work.len() > MAX_BOOTSTRAP_WORK
            {
                return Err(CodecError::new("invalid params-derived evo per-type quorum counts"));
            }
            let mut quorum_hashes = BTreeSet::new();
            for commitments in [&data.active_commitments, &data.safety_commitments] {
                validate_commitments(
                    data,
                    commitments,
                    &mut quorum_hashes,
                    require_canonical_order,
                )?;
            }
            for entry in data.active_commitments.iter().chain(&data.safety_commitments) {
                required_modifiers
                    .insert((data.llmq_type.to_base(), *entry.work_block_hash.as_bytes()));
            }
            if require_canonical_order
                && !is_strictly_sorted_by(&data.rotation_snapshots, rotation_key)
            {
                return Err(CodecError::new("noncanonical evo quorum rotation snapshots"));
            }
            let mut cycle_hashes = BTreeSet::new();
            for entry in &data.rotation_snapshots {
                let snapshot = &entry.snapshot;
                // Only the first skip-list entry is absolute. Later ones are relative to it and
                // may be negative, except in mode 4, whose later entries are forward steps.
                let steps_back = snapshot.skip_mode() == Some(SnapshotSkipMode::ShortQuarters)
                    && snapshot.skip_list.iter().skip(1).any(|&delta| delta <= 0);
                if entry.cycle_base_block_hash.is_null()
                    || entry.work_block_hash.is_null()
                    || !cycle_hashes.insert(*entry.cycle_base_block_hash.as_bytes())
                    || (!historical.contains_key(entry.work_block_hash.as_bytes())
                        && entry.work_block_hash != self.base_block_hash)
                    || snapshot.skip_mode().is_none()
                    || snapshot.active_quorum_members.len() > MAX_MNS
                    || snapshot.skip_list.len() > MAX_SKIPLIST_ENTRIES
                    || snapshot.skip_list.first().is_some_and(|&first| first < 0)
                    || steps_back
                {
                    return Err(CodecError::new("invalid evo quorum rotation snapshot"));
                }
                required_modifiers
                    .insert((data.llmq_type.to_base(), *entry.work_block_hash.as_bytes()));
            }
            if require_canonical_order
                && !is_strictly_sorted_by(&data.bootstrap_work, bootstrap_key)
            {
                return Err(CodecError::new("noncanonical evo bootstrap work order"));
            }
            let mut bootstrap_heights = BTreeSet::new();
            for entry in &data.bootstrap_work {
                if entry.cycle_base_height < 0
                    || entry.work_block_hash.is_null()
                    || !bootstrap_heights.insert(entry.cycle_base_height)
                {
                    return Err(CodecError::new("invalid evo bootstrap work entry"));
                }
                required_modifiers
                    .insert((data.llmq_type.to_base(), *entry.work_block_hash.as_bytes()));
            }
        }
        // Every commitment, rotation snapshot and bootstrap entry needs its work block's list, and
        // no other. A work block equal to the base reads the base list.
        let required_work_hashes: BTreeSet<&[u8; 32]> = required_modifiers
            .iter()
            .map(|(_, hash)| hash)
            .filter(|hash| *hash != self.base_block_hash.as_bytes())
            .collect();
        if !historical.keys().eq(required_work_hashes) {
            return Err(CodecError::new("missing or extra historical MN-list diff target"));
        }
        let mut actual_modifiers = BTreeSet::new();
        for entry in &self.quorum_modifiers {
            snapshot_llmq_params(entry.llmq_type)?;
            if entry.work_block_hash.is_null()
                || entry.modifier.is_null()
                || !actual_modifiers
                    .insert((entry.llmq_type.to_base(), *entry.work_block_hash.as_bytes()))
            {
                return Err(CodecError::new("invalid or duplicate evo quorum modifier"));
            }
        }
        if actual_modifiers != required_modifiers {
            return Err(CodecError::new("missing or extra evo quorum modifier"));
        }
        Ok(())
    }
}
