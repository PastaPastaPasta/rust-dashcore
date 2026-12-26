//! The evo section of `dumptxoutset`'s file (Core v24.1's `evo/snapshot_chain.cpp`): the snapshot
//! of the evo state at the coins' best block, built from this node's own stores, then checked
//! against its chain as the loading side checks it.
//!
//! It runs off V. [`EvoSectionInputs`] takes what only a V turn knows, the versionbits states at
//! the base; the rest comes from an [`EvoStore`] over the database snapshot the coins are read
//! from, the block index and the block files.

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use dash_chain::{ChainReader, Status};
use dash_consensus::deployments::ThresholdState;
use dash_consensus::hash::{sha256, sha256d};
use dash_consensus::primitives::Block;
use dash_consensus::{BlockId, BlsCtx, ChainAncestry as _};
use dash_dml::codec::{CodecError, canonical_mn_list_content_hash};
use dash_dml::creditpool::{CreditBlockData, credit_block_data, pool_after};
use dash_dml::netinfo::{CoreNetInfoValidity, NetInfoRules};
use dash_dml::snapshot::{
    EvoSnapshot, HistoricalMnListDiff, MinedQuorumCommitment, QuorumModifier, QuorumSnapshotData,
    QuorumSnapshotEntry, canonical_mn_ids, snapshot_commitment_count,
};
use dash_dml::store::{LruListCache, resolve_list};
use dash_dml::{EvoStore, MnList, StoreError};
use dash_evo::cbtx::CoinbaseFacts;
use dash_evo::llmq::{
    CompleteChain, LlmqCtx, LlmqError, LlmqSource, MemberError, QuorumSnapshot, SnapshotRows,
    WORK_DIFF_DEPTH, compute_by_quarter_rotation, hash_modifier_from_work_block,
    is_quorum_rotation_enabled, is_quorum_type_enabled, type_and_hash,
};
use dash_num::Hash256;
use dash_params::{BuriedDeployment, ChainSetup, LlmqParams, LlmqType};
use dash_primitives::{BlockHash, QuorumHash};
use dash_types::Numeric as _;

use super::deployments::FixedDeployments;
use super::node::{Ancestry, EvoBlocks};
use super::repair::PinnedRows;
use crate::chain::EvoReadCx;
use crate::chain::index::entry;
use crate::llmq::source::NodeLlmqSource;

mod checks;
mod plan;
mod scans;
#[cfg(test)]
mod tests;

use plan::Plan;

/// Why the section could not be built (Core's `EvoSectionFailure`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EvoSectionFailure {
    /// Data this node lacks, which a later attempt may have.
    MissingInput,
    /// Data this node has but cannot read, or that is inconsistent.
    LocalCorruption,
    /// A bug in this node.
    InternalError,
    /// The block's own context: no section can be made there.
    Disagreement,
}

impl EvoSectionFailure {
    /// `CreateUTXOSnapshot`'s name of it.
    // Core: v24.1 rpc/blockchain.cpp:3366; evo/snapshot_chain.cpp:457 EvoSectionFailureName
    fn name(self) -> &'static str {
        match self {
            Self::MissingInput => "missing input",
            Self::LocalCorruption => "local data unreadable or inconsistent",
            Self::InternalError => "internal error",
            Self::Disagreement => "not exportable at this block",
        }
    }
}

/// Why a dump has no evo section; the texts are `CreateUTXOSnapshot`'s.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum EvoSectionError {
    /// `BuildEvoSnapshot` failed.
    #[error("Unable to build the evo snapshot section ({}): {why}", failure.name())]
    Build {
        failure: EvoSectionFailure,
        why: String,
    },
    /// `PreflightEvoSnapshot` refused what was built.
    #[error("The evo snapshot section fails the chain checks: {0}")]
    Checks(String),
    /// The interruption point fired.
    #[error("interrupted")]
    Interrupted,
}

impl From<StoreError> for EvoSectionError {
    fn from(e: StoreError) -> Self {
        let (failure, why) = store_failure(e);
        Self::Build {
            failure,
            why,
        }
    }
}

/// One quorum type of [`EvoSectionFacts`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EvoQuorumFacts {
    pub llmq_type: LlmqType,
    pub active_commitments: usize,
    pub safety_commitments: usize,
    /// The heights of the cycles whose quarters are carried, in the section's order, for a type
    /// with rotation enabled.
    pub rotation_cycles: Option<Vec<i32>>,
    /// The cycle heights of the bootstrap work.
    pub bootstrap_work: Vec<i32>,
}

/// What `dumptxoutset` reports of a section.
// Core: v24.1 rpc/blockchain.cpp:3272 EvoSnapshotSummary
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EvoSectionFacts {
    /// `GetEvoSnapshotHash`.
    pub hash: Hash256,
    pub version: u16,
    pub masternodes: usize,
    pub quorums: Vec<EvoQuorumFacts>,
    pub historical_mn_lists: usize,
    pub quorum_modifiers: usize,
    pub credit_history: usize,
    pub base_coinbase: bool,
    pub mnhf_signals: usize,
}

/// A checked section as the file holds it.
pub struct EvoSection {
    /// The block it was made at.
    pub base: BlockHash,
    pub bytes: Vec<u8>,
    pub facts: EvoSectionFacts,
}

/// A failure before it is known whether the build or the checks met it.
type Failure = (EvoSectionFailure, String);

fn fail<T>(failure: EvoSectionFailure, why: impl Into<String>) -> Result<T, Failure> {
    Err((failure, why.into()))
}

fn internal(e: impl ToString) -> Failure {
    (EvoSectionFailure::InternalError, e.to_string())
}

fn internal_what(e: CodecError) -> Failure {
    internal(e.core_what())
}

fn store_failure(e: StoreError) -> Failure {
    let failure = match e {
        StoreError::ListUnavailable(_) => EvoSectionFailure::MissingInput,
        StoreError::NotBuilt(_) => EvoSectionFailure::InternalError,
        _ => EvoSectionFailure::LocalCorruption,
    };
    (failure, e.to_string())
}

fn llmq_failure(e: LlmqError<StoreError>) -> Failure {
    match e {
        MemberError::View(e) => store_failure(e),
        MemberError::Ehf(_)
        | MemberError::BadSnapshot {
            ..
        } => (EvoSectionFailure::LocalCorruption, e.to_string()),
        e => internal(e),
    }
}

/// What a V turn gives a section at `base`.
pub struct EvoSectionInputs {
    deployments: FixedDeployments,
    net_info: NetInfoRules,
    blocks: Arc<dyn EvoBlocks>,
    base: BlockId,
    /// The period of each versionbits deployment that can still change state after the base.
    open_periods: Vec<i64>,
}

impl EvoSectionInputs {
    pub(crate) fn new(
        cx: EvoReadCx<'_>,
        base: BlockId,
        params: Arc<ChainSetup>,
        net_info: NetInfoRules,
        blocks: Arc<dyn EvoBlocks>,
    ) -> Result<Self, StoreError> {
        let mut open_periods = Vec::new();
        for &pos in params.release.deployments() {
            let answer = cx
                .deployments
                .try_versionbits(Some(base), pos)
                .map_err(|e| StoreError::read(format!("GetForBlock: {e}")))?
                .ok_or(StoreError::NotBuilt("versionbits states"))?;
            if matches!(answer.state, ThresholdState::Active | ThresholdState::Failed) {
                continue;
            }
            let window = params.deployment(pos).map_or(0, |d| d.window_size);
            open_periods.push(match window {
                0 => i64::from(params.consensus.miner_confirmation_window),
                window => window,
            });
        }
        Ok(Self {
            deployments: FixedDeployments::new(cx, base, params)?,
            net_info,
            blocks,
            base,
            open_periods,
        })
    }

    /// `netInfo->Validate()` under the chain's parameters, which the codec takes.
    fn net_info(&self) -> CoreNetInfoValidity {
        CoreNetInfoValidity {
            rules: self.net_info,
        }
    }

    /// [`Self::build`]'s section encoded, with what the RPC reports of it.
    pub(crate) fn section(
        &self,
        store: &dyn EvoStore,
        interrupted: &dyn Fn() -> bool,
    ) -> Result<EvoSection, EvoSectionError> {
        let section = self.build(store, interrupted)?;
        let reader = &self.deployments.reader;
        let height = |hash| reader.lookup(hash).map(|id| entry(reader, id).height.cast_signed());
        let quorums = section.quorums.iter().map(|data| EvoQuorumFacts {
            llmq_type: data.llmq_type,
            active_commitments: data.active_commitments.len(),
            safety_commitments: data.safety_commitments.len(),
            rotation_cycles: data.rotation_enabled.then(|| {
                let cycles = data.rotation_snapshots.iter();
                cycles.filter_map(|e| height(&e.cycle_base_block_hash)).collect()
            }),
            bootstrap_work: data.bootstrap_work.iter().map(|b| b.cycle_base_height).collect(),
        });
        let mut bytes = Vec::new();
        section.encode(&mut bytes);
        let facts = EvoSectionFacts {
            hash: Hash256::from(sha256(&bytes)),
            version: section.version,
            masternodes: section.mn_list.len(),
            quorums: quorums.collect(),
            historical_mn_lists: section.historical_mn_list_diffs.len(),
            quorum_modifiers: section.quorum_modifiers.len(),
            credit_history: section.credit_history.len(),
            base_coinbase: section.base_coinbase.is_some(),
            mnhf_signals: section.mnhf_signals.len(),
        };
        Ok(EvoSection {
            base: entry(reader, self.base).hash,
            bytes,
            facts,
        })
    }

    /// The section at the base over `store`, complete and checked: `BuildEvoSnapshot`, then
    /// `PreflightEvoSnapshot`. `interrupted` is read between its parts.
    // Core: v24.1 rpc/blockchain.cpp:3355-3374
    pub(crate) fn build(
        &self,
        store: &dyn EvoStore,
        interrupted: &dyn Fn() -> bool,
    ) -> Result<EvoSnapshot, EvoSectionError> {
        let deployments = &self.deployments;
        let chain = Ancestry(&deployments.reader);
        let complete = CompleteChain::<StoreError>::new(&chain);
        let build = |(failure, why)| match interrupted() {
            true => EvoSectionError::Interrupted,
            false => EvoSectionError::Build {
                failure,
                why,
            },
        };
        let llmq = LlmqCtx::new(&deployments.params, &complete, deployments, BlsCtx::BASIC)
            .map_err(|e| build(internal(format!("LLMQ parameters: {e:?}"))))?;
        let lists = LruListCache::new();
        let cx = SectionCx {
            inputs: self,
            params: &deployments.params,
            llmq,
            chain: &chain,
            lists: &lists,
            store,
            base: self.base,
            base_height: chain.header(self.base).height.cast_signed(),
            interrupted,
        };
        let section = cx.build().map_err(build)?;
        cx.preflight(&section).map_err(|(_, why)| match interrupted() {
            true => EvoSectionError::Interrupted,
            false => EvoSectionError::Checks(why),
        })?;
        Ok(section)
    }
}

/// One section's reads.
struct SectionCx<'a> {
    inputs: &'a EvoSectionInputs,
    params: &'a ChainSetup,
    llmq: LlmqCtx<'a, StoreError>,
    chain: &'a Ancestry<'a>,
    lists: &'a LruListCache,
    store: &'a dyn EvoStore,
    base: BlockId,
    base_height: i32,
    interrupted: &'a dyn Fn() -> bool,
}

impl SectionCx<'_> {
    /// The base's ancestor at a height. There is none below the genesis block or above the base.
    fn ancestor(&self, height: i32) -> Option<BlockId> {
        self.chain.ancestor(self.base, u32::try_from(height).ok()?)
    }

    fn hash(&self, id: BlockId) -> BlockHash {
        self.chain.header(id).hash
    }

    fn height(&self, id: BlockId) -> i32 {
        self.chain.header(id).height.cast_signed()
    }

    fn deployment_height(&self, d: BuriedDeployment) -> i64 {
        i64::from(self.params.consensus.deployment_height(d).to_u32())
    }

    /// `DeploymentActiveAt` for a block at `height`.
    fn active_at(&self, height: i32, d: BuriedDeployment) -> bool {
        i64::from(height) >= self.deployment_height(d)
    }

    /// `DeploymentActiveAfter` for a block at `height`: V20's is known for a cycle that isn't
    /// mined yet (Core's `V20ActiveAfterHeight`).
    fn active_after(&self, height: i32, d: BuriedDeployment) -> bool {
        i64::from(height) + 1 >= self.deployment_height(d)
    }

    fn check_interrupted(&self) -> Result<(), Failure> {
        match (self.interrupted)() {
            true => fail(EvoSectionFailure::InternalError, "interrupted"),
            false => Ok(()),
        }
    }

    fn type_enabled(&self, llmq_type: LlmqType, prev: Option<BlockId>) -> Result<bool, Failure> {
        is_quorum_type_enabled(&self.llmq, llmq_type, prev).map_err(llmq_failure)
    }

    fn rotation_enabled(&self, params: &LlmqParams, at: BlockId) -> Result<bool, Failure> {
        is_quorum_rotation_enabled(&self.llmq, params, at).map_err(llmq_failure)
    }

    /// The block's body, or why there is none: one this node lacks may come back, one it has is
    /// unreadable.
    fn body(&self, id: BlockId) -> Result<Arc<Block>, EvoSectionFailure> {
        let reader = self.chain.0;
        self.inputs.blocks.read(reader, id).ok_or_else(|| {
            match entry(reader, id).status.has(Status::HAVE_DATA) {
                true => EvoSectionFailure::LocalCorruption,
                false => EvoSectionFailure::MissingInput,
            }
        })
    }

    // Core: v24.1 evo/snapshot_chain.cpp:491 BuildEvoSnapshot
    fn build(&self) -> Result<EvoSnapshot, Failure> {
        self.check_interrupted()?;
        let base_hash = self.hash(self.base);
        let mut result = EvoSnapshot {
            base_block_hash: base_hash,
            ..EvoSnapshot::default()
        };
        let net = self.inputs.net_info();
        if !self.active_at(self.base_height, BuriedDeployment::Dip0003) {
            result.mn_list = MnList::new(base_hash, self.base_height, 0);
            result.validate(false, &net).map_err(internal_what)?;
            return Ok(result);
        }
        self.check_next_cycle_context()?;
        self.check_evo_tip(&base_hash)?;
        let base_list = self.list(self.base)?;
        let unreadable = |failure| (failure, "evo snapshot base block is unreadable".into());
        let base_block = self.body(self.base).map_err(unreadable)?;
        let Some(coinbase) = base_block.txs().first() else {
            return Err(unreadable(EvoSectionFailure::LocalCorruption));
        };
        result.base_coinbase = Some(Arc::clone(coinbase));
        result.base_coinbase_branch = coinbase_branch(&base_block);

        let mut rows = SectionRows::default();
        let mut historical = BTreeMap::new();
        for (llmq_type, params) in self.params.consensus.llmq_params() {
            self.check_interrupted()?;
            let Some((data, plan)) = self.quorum_data(llmq_type, params, &mut rows)? else {
                continue;
            };
            for &(work, cycle_height) in &plan.work_blocks {
                let work_block_hash = self.hash(work);
                result.quorum_modifiers.push(QuorumModifier {
                    llmq_type,
                    work_block_hash,
                    modifier: self.work_modifier(llmq_type, params, cycle_height, None)?,
                });
                if work != self.base {
                    historical.insert((self.height(work), work_block_hash), work);
                }
            }
            result.quorums.push(data);
        }

        // The lists newest first, each a diff from the one before it.
        let mut history = Vec::with_capacity(historical.len());
        for (&(height, hash), &work) in historical.iter().rev() {
            self.check_interrupted()?;
            history.push((hash, height, self.list(work)?));
        }
        let ids = canonical_mn_ids(
            std::iter::once(&*base_list).chain(history.iter().map(|(_, _, list)| &**list)),
        );
        let count = u32::try_from(ids.len()).map_err(internal)?;
        let renumber = |list: &MnList| {
            list.renumbered(|dmn| ids[&dmn.pro_tx_hash], count)
                .map_err(|e| internal(e.core_message()))
        };
        result.mn_list = renumber(&base_list)?;
        let mut previous = (base_hash, result.mn_list.clone());
        for (block_hash, height, list) in history {
            let list = renumber(&list)?;
            result.historical_mn_list_diffs.push(HistoricalMnListDiff {
                previous_block_hash: previous.0,
                block_hash,
                height,
                total_registered_count: list.total_registered(),
                canonical_list_hash: canonical_mn_list_content_hash(&list),
                diff: previous.1.diff_to(&list),
            });
            previous = (block_hash, list);
        }

        let [v20, v24] = [BuriedDeployment::V20, BuriedDeployment::V24]
            .map(|deployment| self.active_at(self.base_height, deployment));
        result.credit_pool =
            pool_after(self.store, &base_hash, self.base_height.cast_unsigned(), v20, v24)
                .map_err(store_failure)?
                .map_err(internal)?;
        let window = self.params.credit_pool_period_blocks;
        for height in (self.base_height - window + 1).max(0)..=self.base_height {
            result.credit_history.push(self.credit_entry(height)?);
        }
        if v20 && self.base_height > 0 {
            let signals = self.store.mnhf_signals(&base_hash).map_err(store_failure)?;
            let Some(signals) = signals else {
                return fail(
                    EvoSectionFailure::LocalCorruption,
                    format!("MNHF signals unavailable for block {base_hash}"),
                );
            };
            result.mnhf_signals = signals.iter().collect();
        }
        result.sort();
        result.validate(false, &net).map_err(internal_what)?;
        self.check_scan_coverage(&result, Some(self.store))?;
        Ok(result)
    }

    /// The store is at the base: its evo best block is the coins'.
    fn check_evo_tip(&self, base_hash: &BlockHash) -> Result<(), Failure> {
        let tip = self.store.best_block().map_err(store_failure)?;
        // Genesis writes no evo best block.
        match tip {
            Some(tip) if tip == *base_hash => Ok(()),
            None if self.base_height == 0 => Ok(()),
            tip => fail(
                EvoSectionFailure::LocalCorruption,
                format!(
                    "the evo state is at {}, the coins at {base_hash}",
                    tip.map_or_else(|| "no block".into(), |t| t.to_string())
                ),
            ),
        }
    }

    /// `GetListForBlock(id)`, bound to its block: a list below DIP3 is the empty list there.
    // Core: v24.1 evo/snapshot_chain.cpp:142 BoundList
    fn list(&self, id: BlockId) -> Result<Arc<MnList>, Failure> {
        let list = resolve_list(id, self.chain, &self.inputs.deployments, self.store, self.lists)
            .map_err(store_failure)?;
        Ok(match list.block_hash().is_null() {
            true => Arc::new(MnList::new(self.hash(id), self.height(id), 0)),
            false => list,
        })
    }

    /// The commitments at the base of one type: the active ones and the ones kept for safety.
    fn commitments(
        &self,
        llmq_type: LlmqType,
        params: &LlmqParams,
        rotation: bool,
    ) -> Result<(Vec<BlockId>, Vec<BlockId>), Failure> {
        let unreadable = |_| {
            let id = llmq_type.to_base();
            let why = format!("the llmqType={id} mined commitment index is unreadable");
            (EvoSectionFailure::LocalCorruption, why)
        };
        let active_count = usize::from(params.signing_active_quorum_count);
        if !rotation {
            let total = snapshot_commitment_count(params, false).map_err(internal)?;
            let mut active =
                self.store.mined_until(llmq_type, self.base, total).map_err(unreadable)?;
            let safety = active.split_off(active.len().min(active_count));
            return Ok((active, safety));
        }
        // The newest commitment of every quorum index, and the one before it.
        let (mut active, mut safety) = (Vec::new(), Vec::new());
        for index in 0..params.signing_active_quorum_count {
            let index = index.cast_signed();
            let newest =
                self.store.newest_by_index(llmq_type, self.base, index, 2).map_err(unreadable)?;
            active.extend(newest.first());
            safety.extend(newest.get(1));
        }
        Ok((active, safety))
    }

    /// One type's part of the section and what it depends on; `None` for a type that forms no
    /// quorum at the base and has no commitment left.
    fn quorum_data(
        &self,
        llmq_type: LlmqType,
        params: &LlmqParams,
        rows: &mut SectionRows,
    ) -> Result<Option<(QuorumSnapshotData, Plan)>, Failure> {
        let rotation_enabled = self.rotation_enabled(params, self.base)?;
        let (active, safety) = self.commitments(llmq_type, params, rotation_enabled)?;
        if active.is_empty()
            && safety.is_empty()
            && !self.type_enabled(llmq_type, Some(self.base))?
        {
            return Ok(None);
        }
        let carried: Vec<BlockId> = active.iter().chain(&safety).copied().collect();
        let plan = self.plan(llmq_type, params, &carried)?;
        let read = |quorums: Vec<BlockId>| {
            quorums
                .into_iter()
                .map(|quorum| self.commitment(llmq_type, params, rotation_enabled, quorum))
                .collect::<Result<Vec<_>, _>>()
        };
        let (active_commitments, safety_commitments) = (read(active)?, read(safety)?);
        let mut rotation_snapshots = Vec::with_capacity(plan.rotation_cycles.len());
        for &cycle in &plan.rotation_cycles {
            let height = self.height(cycle);
            let work = self.ancestor(height - WORK_DIFF_DEPTH.cast_signed());
            let snapshot = self.quarter(llmq_type, params, cycle, rows)?;
            let (Some(work), Some(snapshot)) = (work, snapshot) else {
                return fail(
                    EvoSectionFailure::LocalCorruption,
                    format!("rotation quarter for applicable cycle {height} is unavailable"),
                );
            };
            rotation_snapshots.push(QuorumSnapshotEntry {
                cycle_base_block_hash: self.hash(cycle),
                work_block_hash: self.hash(work),
                snapshot,
            });
        }
        let data = QuorumSnapshotData {
            llmq_type,
            rotation_enabled,
            active_commitments,
            safety_commitments,
            rotation_snapshots,
            bootstrap_work: plan.bootstrap_work.clone(),
        };
        Ok(Some((data, plan)))
    }

    /// The mined commitment of a quorum the index lists, whose record must then be there.
    fn commitment(
        &self,
        llmq_type: LlmqType,
        params: &LlmqParams,
        rotation: bool,
        quorum: BlockId,
    ) -> Result<MinedQuorumCommitment, Failure> {
        let quorum_base_block_hash = self.hash(quorum);
        let row = self
            .store
            .mined_commitment(
                llmq_type,
                &QuorumHash::from(*quorum_base_block_hash.as_bytes()),
                self.base,
            )
            .map_err(store_failure)?;
        let Some((commitment, mined_block_hash)) = row else {
            return fail(
                EvoSectionFailure::LocalCorruption,
                format!("mined quorum commitment not found for {quorum_base_block_hash}"),
            );
        };
        let Some(work) = self.ancestor(self.work_height(params, rotation, self.height(quorum)))
        else {
            return Err(internal("mined quorum commitment below its work depth"));
        };
        Ok(MinedQuorumCommitment {
            quorum_base_block_hash,
            work_block_hash: self.hash(work),
            commitment: (*commitment).clone(),
            mined_block_hash,
        })
    }

    /// The quarter stored when its cycle connected, or, when only that row is lost, the same
    /// computation again from complete inputs.
    fn quarter(
        &self,
        llmq_type: LlmqType,
        params: &LlmqParams,
        cycle: BlockId,
        rows: &mut SectionRows,
    ) -> Result<Option<QuorumSnapshot>, Failure> {
        let cycle_hash = self.hash(cycle);
        let mut view = rows.over(self.store);
        if let Some(stored) = view.get(llmq_type, &cycle_hash).map_err(store_failure)? {
            return Ok(Some(stored));
        }
        for k in 1..=3 {
            let previous = self.height(cycle) - k * i32::from(params.dkg_interval);
            let Some(previous) = self.applicable_cycle(llmq_type, params, previous)? else {
                continue;
            };
            let input = view.get(llmq_type, &self.hash(previous)).map_err(store_failure)?;
            if input.is_none() {
                return Ok(None);
            }
        }
        let blocks = CheckedBlocks {
            blocks: &*self.inputs.blocks,
            unreadable: OnceLock::new(),
        };
        let source = NodeLlmqSource::new(
            self.chain,
            &self.inputs.deployments,
            self.store,
            self.lists,
            &blocks,
            self.chain.0,
        );
        let computed =
            compute_by_quarter_rotation(&self.llmq, &source, &mut view, llmq_type, cycle);
        if let Some(&work) = blocks.unreadable.get() {
            return Err(self.unreadable_work(work));
        }
        computed.map_err(llmq_failure)?;
        view.get(llmq_type, &cycle_hash).map_err(store_failure)
    }

    /// `BlockDataReadError`: this node has the block, but the read failed.
    // Core: v24.1 llmq/utils.cpp:106 ModifierFromWorkBlockData
    fn unreadable_work(&self, work: BlockId) -> Failure {
        (
            EvoSectionFailure::LocalCorruption,
            format!("quorum work block {} cannot be read", self.hash(work)),
        )
    }

    /// The modifier of the cycle at `cycle_height`, from the work block's data or, when this node
    /// lacks the block, from `carried`.
    // Core: v24.1 evo/snapshot_chain.cpp:98 ExactWorkModifier
    fn work_modifier(
        &self,
        llmq_type: LlmqType,
        params: &LlmqParams,
        cycle_height: i32,
        carried: Option<Hash256>,
    ) -> Result<Hash256, Failure> {
        let Some(work) = self.ancestor(cycle_height - WORK_DIFF_DEPTH.cast_signed()) else {
            return Err(internal("evo quorum modifier work block is not an ancestor of the base"));
        };
        let modifier = if self.active_after(self.height(work), BuriedDeployment::V20) {
            let block = match (self.body(work), carried) {
                (Ok(block), _) => block,
                (Err(EvoSectionFailure::MissingInput), Some(carried)) => return Ok(carried),
                (Err(EvoSectionFailure::MissingInput), None) => {
                    return fail(
                        EvoSectionFailure::MissingInput,
                        "quorum work block data unavailable for its exact score modifier",
                    );
                }
                (Err(_), _) => return Err(self.unreadable_work(work)),
            };
            hash_modifier_from_work_block(&self.llmq, &OneBlock(&block), llmq_type, work)
        } else if params.use_rotation {
            type_and_hash(&self.llmq, llmq_type, work)
        } else {
            let Some(cycle) = self.ancestor(cycle_height) else {
                return Err(internal("pre-v20 modifier of a cycle above the base is undecidable"));
            };
            type_and_hash(&self.llmq, llmq_type, cycle)
        };
        Ok(Hash256::from(modifier.map_err(llmq_failure)?.0))
    }

    /// The credit-pool window's entry of the ancestor at `height`.
    // Core: v24.1 evo/creditpool.cpp:336 CCreditPoolManager::ReadHistoryEntry
    fn credit_entry(&self, height: i32) -> Result<CreditBlockData, Failure> {
        self.check_interrupted()?;
        if !self.active_at(height, BuriedDeployment::Dip0003) {
            return Ok(CreditBlockData::default());
        }
        let id = self.ancestor(height).ok_or_else(|| internal("no credit-pool window block"))?;
        let block = |what| format!("credit-pool window block {} {what}", self.hash(id));
        let body = self.body(id).map_err(|failure| (failure, block("is unreadable")))?;
        match credit_block_data(&body, true) {
            Ok(Some(credit)) => Ok(credit.data),
            Ok(None) => fail(EvoSectionFailure::LocalCorruption, block("has no valid CbTx")),
            Err(e) => fail(EvoSectionFailure::LocalCorruption, e.to_string()),
        }
    }
}

/// The node's blocks, with the first one it has but could not read. The quorum computation takes
/// such a block for a pruned one, whose modifier is its hash; Core gives the section up.
struct CheckedBlocks<'a> {
    blocks: &'a dyn EvoBlocks,
    unreadable: OnceLock<BlockId>,
}

impl EvoBlocks for CheckedBlocks<'_> {
    fn read(&self, reader: &ChainReader, id: BlockId) -> Option<Arc<Block>> {
        let block = self.blocks.read(reader, id);
        if block.is_none() && entry(reader, id).status.has(Status::HAVE_DATA) {
            let _first = self.unreadable.set(id);
        }
        block
    }
}

/// The quarters computed for this section, over the stored rows: nothing is written.
#[derive(Default)]
struct SectionRows(BTreeMap<(u8, [u8; 32]), QuorumSnapshot>);

impl SectionRows {
    fn over<'a>(&'a mut self, store: &'a dyn EvoStore) -> RowsOver<'a> {
        RowsOver {
            computed: self,
            stored: PinnedRows(store),
        }
    }
}

struct RowsOver<'a> {
    computed: &'a mut SectionRows,
    stored: PinnedRows<'a>,
}

impl SnapshotRows for RowsOver<'_> {
    type Error = StoreError;

    fn get(
        &self,
        llmq_type: LlmqType,
        cycle_base: &BlockHash,
    ) -> Result<Option<QuorumSnapshot>, StoreError> {
        match self.computed.0.get(&(llmq_type.to_base(), *cycle_base.as_bytes())) {
            Some(computed) => Ok(Some(computed.clone())),
            None => self.stored.get(llmq_type, cycle_base),
        }
    }

    fn store(
        &mut self,
        llmq_type: LlmqType,
        cycle_base: &BlockHash,
        snapshot: &QuorumSnapshot,
    ) -> Result<(), StoreError> {
        let key = (llmq_type.to_base(), *cycle_base.as_bytes());
        self.computed.0.insert(key, snapshot.clone());
        Ok(())
    }
}

/// A source holding one block already read: a modifier reads nothing else.
struct OneBlock<'a>(&'a Block);

impl LlmqSource<MnList> for OneBlock<'_> {
    type Error = StoreError;

    fn mn_list(&self, _: BlockId) -> Result<Option<Arc<MnList>>, StoreError> {
        Ok(None)
    }

    fn coinbase_facts(&self, _: BlockId) -> Result<Option<CoinbaseFacts>, StoreError> {
        Ok(Some(CoinbaseFacts::of(Some(self.0))))
    }
}

fn node_hash(left: &[u8; 32], right: &[u8; 32]) -> [u8; 32] {
    let mut data = [0; 64];
    data[..32].copy_from_slice(left);
    data[32..].copy_from_slice(right);
    sha256d(&data)
}

/// `TransactionMerklePath(block, 0)`: the coinbase's branch, leaf to root.
// Core: v24.1 consensus/merkle.cpp TransactionMerklePath
fn coinbase_branch(block: &Block) -> Vec<[u8; 32]> {
    branch_of_first(block.txs().iter().map(|tx| *tx.txid().as_bytes()).collect())
}

/// The merkle branch of `level`'s first leaf.
fn branch_of_first(mut level: Vec<[u8; 32]>) -> Vec<[u8; 32]> {
    let mut branch = Vec::new();
    while level.len() > 1 {
        branch.push(level[1]);
        level = level.chunks(2).map(|pair| node_hash(&pair[0], pair.last().unwrap())).collect();
    }
    branch
}

/// `ComputeMerkleRootFromBranch(leaf, branch, 0)`.
fn root_from_branch(leaf: [u8; 32], branch: &[[u8; 32]]) -> [u8; 32] {
    branch.iter().fold(leaf, |hash, node| node_hash(&hash, node))
}
