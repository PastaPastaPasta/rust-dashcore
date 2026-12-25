//! `PreflightEvoSnapshot`: the checks the loading side makes of a section against its chain, made
//! before it is written.

use std::collections::{BTreeMap, BTreeSet};

use dash_consensus::BlockId;
use dash_dml::MnList;
use dash_dml::creditpool::{CreditBlockData, CreditPool};
use dash_dml::snapshot::{
    EvoSnapshot, MAX_CREDIT_HISTORY, MAX_RECONSTRUCTION_RECORDS, MinedQuorumCommitment,
    QuorumSnapshotData, snapshot_commitment_count,
};
use dash_evo::llmq::{WORK_DIFF_DEPTH, commitment_version, is_legacy_rotation_cycle, verify_sizes};
use dash_params::{BuriedDeployment, LlmqParams, LlmqType};
use dash_primitives::SpecialPayload;
use dash_types::Numeric as _;

use super::{EvoSectionFailure, Failure, SectionCx, fail, internal, root_from_branch};

fn refuse<T>(why: impl Into<String>) -> Result<T, Failure> {
    fail(EvoSectionFailure::Disagreement, why)
}

/// `required`'s work blocks and modifiers across the types, as the plans name them.
#[derive(Default)]
struct Required {
    work: BTreeSet<[u8; 32]>,
    modifiers: BTreeSet<(u8, [u8; 32])>,
}

impl SectionCx<'_> {
    // Core: v24.1 evo/snapshot_chain.cpp:931 PreflightEvoSnapshot
    pub(super) fn preflight(&self, snapshot: &EvoSnapshot) -> Result<(), Failure> {
        self.validate_against_chain(snapshot)?;
        if !self.active_at(self.base_height, BuriedDeployment::Dip0003) {
            return Ok(());
        }
        self.verify_base_block(snapshot)
    }

    // Core: v24.1 evo/snapshot_chain.cpp:908 VerifyEvoSnapshotBaseBlock
    fn verify_base_block(&self, snapshot: &EvoSnapshot) -> Result<(), Failure> {
        self.check_coinbase_proof(snapshot)?;
        let coinbase = snapshot.base_coinbase.as_ref();
        let Some(Ok(decoded)) = coinbase.and_then(|tx| tx.payload()) else {
            return refuse("evo snapshot base coinbase has no valid CbTx payload");
        };
        match decoded.payload() {
            SpecialPayload::CoinbaseCommitment(cbtx) if decoded.is_complete() => snapshot
                .verify_cbtx(cbtx, &self.inputs.net_info())
                .map_err(|e| (EvoSectionFailure::Disagreement, e.to_string())),
            _ => refuse("evo snapshot base coinbase has no valid CbTx payload"),
        }
    }

    fn check_coinbase_proof(&self, snapshot: &EvoSnapshot) -> Result<(), Failure> {
        let base = crate::chain::index::entry(self.chain.0, self.base);
        let proven = snapshot.base_coinbase.as_ref().is_some_and(|coinbase| {
            let root =
                root_from_branch(*coinbase.txid().as_bytes(), &snapshot.base_coinbase_branch);
            root == *base.header.merkle_root().as_bytes()
        });
        match proven {
            true => Ok(()),
            false => refuse("evo snapshot base coinbase is not proven by the base header"),
        }
    }

    // Core: v24.1 evo/snapshot_chain.cpp:709 ValidateEvoSnapshotAgainstChain
    fn validate_against_chain(&self, snapshot: &EvoSnapshot) -> Result<(), Failure> {
        let base_hash = self.hash(self.base);
        if snapshot.base_block_hash != base_hash
            || *snapshot.mn_list.block_hash() != base_hash
            || snapshot.mn_list.height() != self.base_height
        {
            return refuse("evo snapshot base block/height mismatch");
        }
        let net = self.inputs.net_info();
        snapshot
            .validate(true, &net)
            .map_err(|e| (EvoSectionFailure::Disagreement, e.to_string()))?;
        if !self.active_at(self.base_height, BuriedDeployment::Dip0003) {
            return check_empty(snapshot);
        }
        self.check_next_cycle_context()?;
        self.check_coinbase_proof(snapshot)?;
        self.check_credit(snapshot)?;

        let mut lists = snapshot
            .reconstruct_historical_mn_lists(&net, MAX_RECONSTRUCTION_RECORDS)
            .map_err(|e| (EvoSectionFailure::Disagreement, e.to_string()))?;
        lists.insert(*base_hash.as_bytes(), snapshot.mn_list.clone());
        for entry in &snapshot.historical_mn_list_diffs {
            if self.on_chain(&entry.block_hash).map(|id| self.height(id)) != Some(entry.height) {
                return refuse("invalid historical evo MN list chain data");
            }
        }

        let actual: BTreeMap<u8, &QuorumSnapshotData> =
            snapshot.quorums.iter().map(|q| (q.llmq_type.to_base(), q)).collect();
        let mut known = 0;
        let mut required = Required::default();
        for (llmq_type, params) in self.params.consensus.llmq_params() {
            self.check_interrupted()?;
            let enabled = self.type_enabled(llmq_type, Some(self.base))?;
            let Some(data) = actual.get(&llmq_type.to_base()) else {
                match enabled {
                    true => return refuse("missing enabled evo quorum type"),
                    false => continue,
                }
            };
            known += 1;
            // A disabled type is carried only for the commitments it still adds to the CbTx's
            // quorum root.
            if !enabled && data.active_commitments.is_empty() {
                return refuse("empty disabled evo quorum type");
            }
            self.check_quorum_type(snapshot, llmq_type, params, data, &lists, &mut required)?;
        }
        if actual.len() != known {
            return refuse("unknown evo quorum type");
        }

        let historical: BTreeSet<[u8; 32]> =
            snapshot.historical_mn_list_diffs.iter().map(|h| *h.block_hash.as_bytes()).collect();
        required.work.remove(base_hash.as_bytes());
        if historical != required.work {
            return refuse("historical evo MN lists differ from the planned set");
        }
        let modifiers: BTreeSet<(u8, [u8; 32])> = snapshot
            .quorum_modifiers
            .iter()
            .map(|m| (m.llmq_type.to_base(), *m.work_block_hash.as_bytes()))
            .collect();
        if modifiers != required.modifiers {
            return refuse("evo quorum modifiers differ from the planned set");
        }
        self.check_scan_coverage(snapshot, None)
    }

    /// The credit-pool window: one entry a block up to the base, zero where no pool existed yet.
    fn check_credit(&self, snapshot: &EvoSnapshot) -> Result<(), Failure> {
        let window = self.params.credit_pool_period_blocks;
        let history = &snapshot.credit_history;
        let covered = usize::try_from(window.min(self.base_height + 1));
        if window <= 0
            || usize::try_from(window).is_ok_and(|w| w > MAX_CREDIT_HISTORY)
            || covered != Ok(history.len())
        {
            return refuse("evo credit history does not cover the credit-pool window");
        }
        let first = (self.base_height - window + 1).max(0);
        let early = (first..).zip(history);
        if early
            .take_while(|&(height, _)| !self.active_at(height, BuriedDeployment::V20))
            .any(|(_, entry)| *entry != CreditBlockData::default())
        {
            return refuse("evo credit history before v20 is not empty");
        }
        if !self.active_at(self.base_height, BuriedDeployment::V20)
            && snapshot.credit_pool != CreditPool::default()
        {
            return refuse("evo credit pool before v20 is not empty");
        }
        Ok(())
    }

    /// The block `hash` names, if it is the base or one of its ancestors.
    fn on_chain(&self, hash: &dash_primitives::BlockHash) -> Option<BlockId> {
        let id = self.chain.0.lookup(hash)?;
        (self.ancestor(self.height(id)) == Some(id)).then_some(id)
    }

    fn check_quorum_type(
        &self,
        snapshot: &EvoSnapshot,
        llmq_type: LlmqType,
        params: &LlmqParams,
        data: &QuorumSnapshotData,
        lists: &BTreeMap<[u8; 32], MnList>,
        required: &mut Required,
    ) -> Result<(), Failure> {
        let rotation = self.rotation_enabled(params, self.base)?;
        let active = usize::from(params.signing_active_quorum_count);
        let total = snapshot_commitment_count(params, rotation).map_err(internal)?;
        if data.rotation_enabled != rotation
            || data.active_commitments.len() > active
            || data.safety_commitments.len() > total - active
        {
            return refuse("evo quorum params/count mismatch");
        }

        let mut carried = Vec::new();
        let mut indexes = BTreeSet::new();
        for entry in &data.active_commitments {
            let quorum = self.check_commitment(entry, params, rotation)?;
            let index = entry.commitment.quorum_index().unwrap_or(0);
            let Some(quorum) = quorum.filter(|_| !rotation || indexes.insert(index)) else {
                return refuse("invalid active evo quorum commitment chain data");
            };
            carried.push(quorum);
        }
        for entry in &data.safety_commitments {
            let Some(quorum) = self.check_commitment(entry, params, rotation)? else {
                return refuse("invalid safety evo quorum commitment chain data");
            };
            carried.push(quorum);
        }

        let plan = self.plan(llmq_type, params, &carried)?;
        let planned: BTreeSet<[u8; 32]> =
            plan.rotation_cycles.iter().map(|&id| *self.hash(id).as_bytes()).collect();
        let cycles: BTreeSet<[u8; 32]> =
            data.rotation_snapshots.iter().map(|e| *e.cycle_base_block_hash.as_bytes()).collect();
        if cycles != planned {
            return refuse("evo rotation cycles differ from the planned set");
        }
        for entry in &data.rotation_snapshots {
            let work = self
                .on_chain(&entry.cycle_base_block_hash)
                .and_then(|id| self.ancestor(self.height(id) - WORK_DIFF_DEPTH.cast_signed()))
                .map(|id| self.hash(id));
            if work != Some(entry.work_block_hash) {
                return refuse("evo rotation cycle/work ancestor mismatch");
            }
            let list = lists.get(entry.work_block_hash.as_bytes());
            let members = entry.snapshot.active_quorum_members.len();
            let Some(list) = list.filter(|list| list.len() == members) else {
                return refuse("evo rotation bitset/work-block MN count mismatch");
            };
            // A cycle that keeps the walk before v24.1 stores no quarter when it has too few
            // masternodes.
            if is_legacy_rotation_cycle(self.params.network, &entry.cycle_base_block_hash)
                && list.iter().filter(|dmn| !dmn.hot.is_banned()).count()
                    < usize::from(params.size / 4)
            {
                return refuse(
                    "evo rotation quarter carried for a cycle the ordinary computation leaves \
                     without one",
                );
            }
        }
        if data.bootstrap_work != plan.bootstrap_work {
            return refuse("evo bootstrap work differs from the planned set");
        }

        for &(work, cycle_height) in &plan.work_blocks {
            let hash = self.hash(work);
            required.work.insert(*hash.as_bytes());
            required.modifiers.insert((llmq_type.to_base(), *hash.as_bytes()));
            let carried = snapshot
                .quorum_modifiers
                .iter()
                .find(|m| m.llmq_type == llmq_type && m.work_block_hash == hash);
            let Some(carried) = carried.map(|m| m.modifier) else {
                return refuse("missing planned evo quorum modifier");
            };
            if self.work_modifier(llmq_type, params, cycle_height, Some(carried))? != carried {
                return refuse("evo carried quorum modifier mismatch");
            }
        }
        Ok(())
    }

    /// The quorum of a commitment that is where its chain data says, mined in its cycle's window.
    // Core: v24.1 evo/snapshot_chain.cpp:56 ValidateCommitmentAgainstChain
    fn check_commitment(
        &self,
        entry: &MinedQuorumCommitment,
        params: &LlmqParams,
        rotation: bool,
    ) -> Result<Option<BlockId>, Failure> {
        let (Some(quorum), Some(mined)) =
            (self.on_chain(&entry.quorum_base_block_hash), self.on_chain(&entry.mined_block_hash))
        else {
            return Ok(None);
        };
        let interval = i32::from(params.dkg_interval);
        let (height, mined) = (self.height(quorum), self.height(mined));
        let offset = height % interval;
        let index = i32::from(entry.commitment.quorum_index().unwrap_or(0));
        let placed = match rotation {
            true => index == offset && index < i32::from(params.signing_active_quorum_count),
            false => offset == 0 && index == 0,
        };
        let window =
            i32::from(params.dkg_mining_window_start)..=i32::from(params.dkg_mining_window_end);
        let version =
            commitment_version(rotation, self.active_after(height, BuriedDeployment::V19));
        let work = self.ancestor(self.work_height(params, rotation, height));
        let valid = placed
            && mined - mined % interval == height - offset
            && window.contains(&(mined % interval))
            && entry.commitment.version() == version
            && verify_sizes(params, &entry.commitment)
            && work.map(|id| self.hash(id)) == Some(entry.work_block_hash);
        Ok(valid.then_some(quorum))
    }
}

fn check_empty(snapshot: &EvoSnapshot) -> Result<(), Failure> {
    let empty = snapshot.quorums.is_empty()
        && snapshot.historical_mn_list_diffs.is_empty()
        && snapshot.quorum_modifiers.is_empty()
        && snapshot.mn_list.is_empty()
        && snapshot.mn_list.total_registered() == 0
        && snapshot.credit_pool == CreditPool::default()
        && snapshot.credit_history.is_empty()
        && snapshot.mnhf_signals.is_empty()
        && snapshot.base_coinbase.is_none()
        && snapshot.base_coinbase_branch.is_empty();
    match empty {
        true => Ok(()),
        false => refuse("nonempty pre-DIP3 evo snapshot"),
    }
}
