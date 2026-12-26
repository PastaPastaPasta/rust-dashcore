//! `CheckScanCoverage`: the quorum scans a chainstate loaded from the section must answer from
//! the commitments it carries.

use std::collections::BTreeSet;

use dash_consensus::{BlockId, ChainAncestry as _};
use dash_dml::EvoStore;
use dash_dml::snapshot::{EvoSnapshot, snapshot_commitment_count};
use dash_evo::cbtx::{CoinbaseFacts, nonnull_coinbase_chainlock};
use dash_evo::llmq::{SIGN_HEIGHT_OFFSET, scan_store_block};
use dash_params::{BuriedDeployment, LlmqParams, LlmqType};
use dash_types::Numeric as _;

use super::{EvoSectionFailure, Failure, SectionCx, internal, llmq_failure};

/// `ScanSequence`: one mined-commitment family's quorums, newest first, and whether none older
/// exists.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ScanSequence {
    pub(super) records: Vec<BlockId>,
    pub(super) complete: bool,
}

/// `TraverseScanSequences`: the newest `count` quorums of a scan, or `None` where the sequences
/// can't prove them. A rotated type's go rank by rank, each quorum index in ascending order.
// Core: v24.1 llmq/blockprocessor.cpp:1247 TraverseScanSequences
pub(super) fn traverse(
    indexed: bool,
    sequences: &[ScanSequence],
    count: usize,
) -> Option<Vec<BlockId>> {
    if !indexed {
        let Some(sequence) = sequences.first() else {
            return Some(Vec::new());
        };
        let proven = sequence.records.len() >= count || sequence.complete;
        return proven.then(|| sequence.records.iter().take(count).copied().collect());
    }
    let mut found = Vec::new();
    for rank in 0.. {
        let mut any = false;
        for sequence in sequences {
            if found.len() == count {
                return Some(found);
            }
            match sequence.records.get(rank) {
                Some(&quorum) => {
                    any = true;
                    found.push(quorum);
                }
                None if sequence.complete => {}
                None => return None,
            }
        }
        if !any {
            break;
        }
    }
    Some(found)
}

impl SectionCx<'_> {
    /// Proves the scans the block after the base makes: its ChainLock's, for every height it may
    /// certify, and its asset unlocks'. With `full`, this node's complete commitment index, the
    /// proven quorums must also be that index's.
    // Core: v24.1 evo/snapshot_chain.cpp:236 CheckScanCoverage
    pub(super) fn check_scan_coverage(
        &self,
        snapshot: &EvoSnapshot,
        full: Option<&dyn EvoStore>,
    ) -> Result<(), Failure> {
        let mut checked = BTreeSet::new();
        for (llmq_type, start, count) in self.scan_requests(snapshot)? {
            let Some(params) = self.params.consensus.llmq(llmq_type) else {
                continue;
            };
            let cutoff = scan_store_block(&self.llmq, llmq_type, start, count);
            let Some(cutoff) = cutoff.map_err(llmq_failure)? else {
                continue;
            };
            let height = self.height(cutoff);
            if !checked.insert((llmq_type.to_base(), height, count)) {
                continue;
            }
            let id = llmq_type.to_base();
            let sequences = self.carried_sequences(snapshot, llmq_type, params, height)?;
            let Some(proven) = traverse(params.use_rotation, &sequences, count) else {
                return Err(internal(format!(
                    "evo snapshot cannot prove the llmqType={id} scan of {count} from height \
                     {height}"
                )));
            };
            let Some(full) = full else {
                continue;
            };
            let unreadable = |_| {
                let why = format!("the llmqType={id} mined commitment index is unreadable");
                (EvoSectionFailure::LocalCorruption, why)
            };
            let complete = |records| ScanSequence {
                records,
                complete: true,
            };
            let all = if params.use_rotation {
                (0..params.signing_active_quorum_count)
                    .map(|i| full.newest_by_index(llmq_type, cutoff, i.cast_signed(), count))
                    .map(|records| records.map(complete))
                    .collect::<Result<Vec<_>, _>>()
            } else {
                full.mined_until(llmq_type, cutoff, count).map(|records| vec![complete(records)])
            };
            let all = all.map_err(unreadable)?;
            if traverse(params.use_rotation, &all, count) != Some(proven) {
                return Err(internal(format!(
                    "evo snapshot llmqType={id} scan from height {height} differs from the full \
                     index"
                )));
            }
        }
        Ok(())
    }

    /// The scans to prove: type, start block and count.
    fn scan_requests(
        &self,
        snapshot: &EvoSnapshot,
    ) -> Result<Vec<(LlmqType, BlockId, usize)>, Failure> {
        let consensus = &self.params.consensus;
        let mut requests = Vec::new();
        // Without V20 after the base, the next block's CbTx carries no ChainLock to verify.
        let chainlocks = consensus.llmq_type_chain_locks;
        if let Some(params) = consensus.llmq(chainlocks)
            && self.active_after(self.base_height, BuriedDeployment::V20)
        {
            // The next block may certify any height from the base's certified one on; with no
            // certificate at the base, any height at all.
            let certified = snapshot.base_coinbase.clone().and_then(|coinbase| {
                let facts = CoinbaseFacts::First(coinbase);
                nonnull_coinbase_chainlock(&facts, self.base_height.cast_unsigned(), true)
            });
            let first = certified.map_or(0, |(_, diff)| self.base_height - diff.cast_signed() - 1);
            let count = usize::from(params.signing_active_quorum_count);
            // Coverage only grows with the cutoff, and the cutoff with the start, so only the
            // first start of each context needs proving: whether the type is enabled, and whether
            // the scan starts below the first mining window.
            let mut context = None;
            let offset = SIGN_HEIGHT_OFFSET.cast_signed();
            for height in first.max(offset)..=self.base_height {
                self.check_interrupted()?;
                let start = self
                    .ancestor(height - offset)
                    .ok_or_else(|| internal("no scan start at or below the base"))?;
                let enabled = self.type_enabled(chainlocks, Some(start))?;
                let scans = scan_store_block(&self.llmq, chainlocks, start, count)
                    .map_err(llmq_failure)?
                    .is_some();
                if context.replace((enabled, scans)) != Some((enabled, scans)) && scans {
                    requests.push((chainlocks, start, count));
                }
            }
        }
        let platform = consensus.llmq_type_platform;
        if let Some(params) = consensus.llmq(platform) {
            let count = usize::from(params.signing_active_quorum_count) + 1;
            requests.push((platform, self.base, count));
        }
        Ok(requests)
    }

    /// The carried commitments of a type in the family its scans read, up to those mined at
    /// `cutoff`: one sequence a quorum index with rotation, one otherwise. A sequence holding fewer
    /// than the section selects is complete.
    // Core: v24.1 evo/snapshot_chain.cpp:204 CarriedScanRecords, :334 EvoSnapshotScanCoverage
    fn carried_sequences(
        &self,
        snapshot: &EvoSnapshot,
        llmq_type: LlmqType,
        params: &LlmqParams,
        cutoff: i32,
    ) -> Result<Vec<ScanSequence>, Failure> {
        let (sequences, selected) = if params.use_rotation {
            (usize::from(params.signing_active_quorum_count), 2)
        } else {
            (1, snapshot_commitment_count(params, false).map_err(internal)?)
        };
        let mut records: Vec<Vec<(i32, BlockId)>> = vec![Vec::new(); sequences];
        // Without rotation at the base there is no indexed commitment at or below it, and scans of
        // a rotating type read only those.
        let data = snapshot
            .quorums
            .iter()
            .find(|q| q.llmq_type == llmq_type && q.rotation_enabled == params.use_rotation);
        let entries =
            data.iter().flat_map(|q| q.active_commitments.iter().chain(&q.safety_commitments));
        for entry in entries {
            let index = match params.use_rotation {
                true => usize::try_from(entry.commitment.quorum_index().unwrap_or(0)).ok(),
                false => Some(0),
            };
            let reader = self.chain.0;
            let blocks = reader
                .lookup(&entry.mined_block_hash)
                .zip(reader.lookup(&entry.quorum_base_block_hash));
            if let (Some(sequence), Some((mined, quorum))) =
                (index.and_then(|i| records.get_mut(i)), blocks)
            {
                sequence.push((self.chain.header(mined).height.cast_signed(), quorum));
            }
        }
        Ok(records
            .into_iter()
            .map(|mut sequence| {
                sequence.sort_by_key(|&(mined, _)| std::cmp::Reverse(mined));
                ScanSequence {
                    complete: sequence.len() < selected,
                    records: sequence
                        .into_iter()
                        .filter(|&(mined, _)| mined <= cutoff)
                        .map(|(_, quorum)| quorum)
                        .collect(),
                }
            })
            .collect())
    }
}
