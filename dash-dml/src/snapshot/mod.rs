//! Core's `evo::EvoSnapshot` (`evo/snapshot.{h,cpp}` at v24.1.0-rc.3): the Dash-derived state an
//! assumeutxo snapshot carries (O9b S6a, V241-38), with its canonical encoding, its bounded
//! decoder, `Validate`, `GetEvoSnapshotHash` and [`EvoSnapshot::verify_cbtx`]. Line numbers in
//! this module are v24.1.0-rc.3's.
//!
//! The decode domain is Core's: every bound, order and value rule refuses where Core's
//! `Unserialize` does, with the `what()` of the `std::ios_base::failure` Core throws (Core throws
//! nothing else on this path). [`EvoSnapshot::decode`] ends, as Core's does, with
//! [`EvoSnapshot::validate`] in canonical-order mode, which replays the historical diff chain
//! (`ReconstructHistoricalMNLists`), so a decoded snapshot's lists are all reconstructible.
//!
//! What `Validate` needs from the chain's parameters is Core's static LLMQ table
//! ([`available_params`], as Core's `SnapshotLLMQParams` reads it) and, for the masternodes'
//! network info, the [`NetInfoValidity`] the caller passes (Core's `netInfo->Validate()` under the
//! running chain's `Params()`).

use std::collections::{BTreeMap, BTreeSet};

use dash_consensus::TxRef;
use dash_consensus::primitives::P2pCommitment;
use dash_num::Hash256;
use dash_params::{LlmqParams, available_params};
use dash_params::{LlmqType, LlmqTypeExt};
use dash_primitives::BlockHash;

use crate::ProTxHash;
use crate::codec::{CodecError, NetInfoValidity};
use crate::creditpool::{CreditBlockData, CreditPool};
use crate::diff::MnListDiff;
use crate::list::MnList;

mod checks;
mod codec;
mod validate;

pub use dash_evo::llmq::QuorumSnapshot;

/// `EVO_SNAPSHOT_VERSION`.
pub const EVO_SNAPSHOT_VERSION: u16 = 4;
/// `EVO_SNAPSHOT_MAX_RANGES`: the most ranges the credit pool's index set holds.
pub const MAX_RANGES: u64 = 100_000;
/// `EVO_SNAPSHOT_MAX_MODIFIERS`.
pub const MAX_MODIFIERS: usize = 4_096;
/// `EVO_SNAPSHOT_MAX_SKIPLIST_ENTRIES`: a decode ceiling on a rotation skip list.
pub const MAX_SKIPLIST_ENTRIES: usize = 1_000_000;
/// `EVO_SNAPSHOT_MAX_QUORUM_SIZE`: the allocation ceiling on a commitment's bitsets.
pub const MAX_QUORUM_SIZE: usize = 10_000;
/// `EVO_SNAPSHOT_MAX_RECONSTRUCTION_RECORDS`: the masternode records the diff-chain replay may
/// visit.
pub const MAX_RECONSTRUCTION_RECORDS: usize = 8_000_000;
/// `EVO_SNAPSHOT_MAX_COINBASE_BYTES`.
pub const MAX_COINBASE_BYTES: usize = 1_000_000;
/// `EVO_SNAPSHOT_MAX_COINBASE_BRANCH`.
pub const MAX_COINBASE_BRANCH: usize = 32;
/// `EVO_SNAPSHOT_MAX_CREDIT_HISTORY`: the longest `CreditPoolPeriodBlocks()` of any network.
pub const MAX_CREDIT_HISTORY: usize = 576;
/// `EVO_SNAPSHOT_MAX_BOOTSTRAP_WORK`: the base's cycle and the next one.
pub const MAX_BOOTSTRAP_WORK: usize = 2;
/// `VERSIONBITS_NUM_BITS`: the MNHF signals a snapshot can hold, one per bit.
pub const MAX_MNHF_SIGNALS: usize = dash_consensus::deployments::VERSIONBITS_NUM_BITS as usize;

/// `MinedQuorumCommitment`: a commitment with the blocks that place it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MinedQuorumCommitment {
    /// `quorum_base_block_hash`.
    pub quorum_base_block_hash: BlockHash,
    /// `work_block_hash`: the block whose masternode list built the quorum.
    pub work_block_hash: BlockHash,
    /// `commitment`, with the side-car of the objects read.
    pub commitment: P2pCommitment,
    /// `mined_block_hash`.
    pub mined_block_hash: BlockHash,
}

/// `QuorumSnapshotEntry`: one rotation cycle's `CQuorumSnapshot`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuorumSnapshotEntry {
    /// `cycle_base_block_hash`.
    pub cycle_base_block_hash: BlockHash,
    /// `work_block_hash`.
    pub work_block_hash: BlockHash,
    /// `snapshot`.
    pub snapshot: QuorumSnapshot,
}

/// `HistoricalMNListDiff`: one link of the chain from the base list back to a work block's list.
#[derive(Clone, Debug, Default)]
pub struct HistoricalMnListDiff {
    /// `previous_block_hash`: the newer list's block.
    pub previous_block_hash: BlockHash,
    /// `block_hash`: the list this diff reconstructs.
    pub block_hash: BlockHash,
    /// `height`.
    pub height: i32,
    /// `total_registered_count` of the reconstructed list.
    pub total_registered_count: u32,
    /// `canonical_list_hash`: `CanonicalMNListHash` of the reconstructed list.
    pub canonical_list_hash: Hash256,
    /// `diff`: the newer list to the older one.
    pub diff: MnListDiff,
}

/// `QuorumModifier`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuorumModifier {
    /// `llmq_type`.
    pub llmq_type: LlmqType,
    /// `work_block_hash`.
    pub work_block_hash: BlockHash,
    /// `modifier`.
    pub modifier: Hash256,
}

/// `BootstrapWork`: a work block carried for the base's cycle or the next one, which no carried
/// commitment or rotation snapshot names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BootstrapWork {
    /// `cycle_base_height`.
    pub cycle_base_height: i32,
    /// `work_block_hash`.
    pub work_block_hash: BlockHash,
}

/// `QuorumSnapshotData`: one LLMQ type's commitments and rotation snapshots.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuorumSnapshotData {
    /// `llmq_type`.
    pub llmq_type: LlmqType,
    /// `rotation_enabled`.
    pub rotation_enabled: bool,
    /// `active_commitments`.
    pub active_commitments: Vec<MinedQuorumCommitment>,
    /// `safety_commitments`.
    pub safety_commitments: Vec<MinedQuorumCommitment>,
    /// `rotation_snapshots`.
    pub rotation_snapshots: Vec<QuorumSnapshotEntry>,
    /// `bootstrap_work`.
    pub bootstrap_work: Vec<BootstrapWork>,
}

/// `EvoSnapshot`. The collections may be held in any order; the encoder sorts them
/// ([`EvoSnapshot::encode`]), and only [`EvoSnapshot::validate`]'s canonical mode requires the
/// order.
#[derive(Clone)]
pub struct EvoSnapshot {
    /// `version`.
    pub version: u16,
    /// `base_block_hash`.
    pub base_block_hash: BlockHash,
    /// `mn_list`: the base block's list.
    pub mn_list: MnList,
    /// `base_coinbase`: the base block's coinbase, absent exactly when DIP3 is inactive there.
    pub base_coinbase: Option<TxRef>,
    /// `base_coinbase_branch`: the coinbase's merkle branch to the base header, leaf to root.
    pub base_coinbase_branch: Vec<[u8; 32]>,
    /// `quorums`.
    pub quorums: Vec<QuorumSnapshotData>,
    /// `historical_mn_list_diffs`.
    pub historical_mn_list_diffs: Vec<HistoricalMnListDiff>,
    /// `quorum_modifiers`.
    pub quorum_modifiers: Vec<QuorumModifier>,
    /// `credit_pool`.
    pub credit_pool: CreditPool,
    /// `credit_history`: the window entries of the blocks ending at the base, oldest first
    /// (Core's `CreditHistoryEntry`).
    pub credit_history: Vec<CreditBlockData>,
    /// `mnhf_signals`: bit to mined height (Core's `std::map<uint8_t, int>`).
    pub mnhf_signals: BTreeMap<u8, i32>,
}

impl Default for EvoSnapshot {
    /// Core's default-constructed snapshot: the current version, a null base and the pre-DIP3
    /// default list.
    fn default() -> Self {
        EvoSnapshot {
            version: EVO_SNAPSHOT_VERSION,
            base_block_hash: BlockHash::default(),
            mn_list: MnList::default_pre_dip3(),
            base_coinbase: None,
            base_coinbase_branch: Vec::new(),
            quorums: Vec::new(),
            historical_mn_list_diffs: Vec::new(),
            quorum_modifiers: Vec::new(),
            credit_pool: CreditPool::default(),
            credit_history: Vec::new(),
            mnhf_signals: BTreeMap::new(),
        }
    }
}

impl EvoSnapshot {
    /// `GetEvoSnapshotHash`: [`EvoSnapshot::validate`] (not in canonical mode), then the single
    /// SHA256 of the encoding.
    // Core: evo/snapshot.cpp:395 GetEvoSnapshotHash
    pub fn hash(&self, net: &dyn NetInfoValidity) -> Result<Hash256, CodecError> {
        self.validate(false, net)?;
        let mut bytes = Vec::new();
        self.encode(&mut bytes);
        Ok(Hash256::from(dash_consensus::hash::sha256(&bytes)))
    }
}

/// `CanonicalMNIds`: the internal ids a snapshot carries for the masternodes of `lists`, each
/// proTxHash's rank among all of them. Every carried list's registration counter is their number.
// Core: evo/snapshot.cpp:142 CanonicalMNIds
pub fn canonical_mn_ids<'a>(
    lists: impl IntoIterator<Item = &'a MnList>,
) -> BTreeMap<ProTxHash, u64> {
    let hashes: BTreeSet<ProTxHash> =
        lists.into_iter().flat_map(|list| list.iter().map(|dmn| dmn.pro_tx_hash)).collect();
    hashes.into_iter().zip(0..).collect()
}

/// `SnapshotLLMQParams`: Core's static table entry for `llmq_type`, whatever the running chain
/// overrides.
// Core: evo/snapshot.h:207 SnapshotLLMQParams
fn snapshot_llmq_params(llmq_type: LlmqType) -> Result<LlmqParams, CodecError> {
    available_params(llmq_type).ok_or_else(|| CodecError::new("unknown evo snapshot LLMQ type"))
}

/// `SnapshotCommitmentCount`: the most commitments (active and safety) a type carries.
// Core: evo/snapshot.h:215 SnapshotCommitmentCount
pub fn snapshot_commitment_count(
    params: &LlmqParams,
    rotation_enabled: bool,
) -> Result<usize, CodecError> {
    let active = usize::from(params.signing_active_quorum_count);
    if rotation_enabled && usize::from(params.keep_old_connections) > 2 * active {
        return Err(CodecError::new("rotated LLMQ retention exceeds two cycles"));
    }
    Ok(commitment_count(params, rotation_enabled))
}

// Core: evo/snapshot.h:153 SnapshotCommitmentCountFor
fn commitment_count(params: &LlmqParams, rotation_enabled: bool) -> usize {
    let active = usize::from(params.signing_active_quorum_count);
    if rotation_enabled {
        2 * active
    } else {
        (active + 1).max(usize::from(params.keep_old_connections))
    }
}

/// `EvoSnapshotMaxRotationSnapshots`: three per commitment cycle, and h..h-3C.
// Core: evo/snapshot.h:161 EvoSnapshotMaxRotationSnapshots
fn max_rotation_snapshots(params: &LlmqParams) -> usize {
    3 * commitment_count(params, true) + 4
}

/// `EvoSnapshotMaxWorkBlocks`: the work blocks one type can need, in every mode it can run in.
// Core: evo/snapshot.h:167 EvoSnapshotMaxWorkBlocks
fn max_work_blocks(params: &LlmqParams) -> usize {
    let plain = commitment_count(params, false) + 2;
    if params.use_rotation {
        plain.max(4 * commitment_count(params, true) + 6)
    } else {
        plain
    }
}

/// `EvoSnapshotMaxHistoricalMNLists`: the distinct work-block lists a snapshot can need.
// Core: evo/snapshot.h:179 EvoSnapshotMaxHistoricalMNLists
pub fn max_historical_mn_lists() -> usize {
    LlmqType::AVAILABLE
        .into_iter()
        .map(|llmq_type| max_work_blocks(&available_params(llmq_type).expect("a table type")))
        .sum()
}

/// `EvoSnapshotMaxHistoricalMNOperations`: 4,096 operations per historical list.
// Core: evo/snapshot.h:232 EvoSnapshotMaxHistoricalMNOperations
pub fn max_historical_mn_operations() -> usize {
    max_historical_mn_lists() * 4_096
}

#[cfg(test)]
mod tests;
