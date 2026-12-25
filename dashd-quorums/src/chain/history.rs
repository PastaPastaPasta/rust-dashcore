//! The signing history's reads over the node's V.

use std::collections::BTreeMap;
use std::sync::Arc;

use dash_consensus::primitives::P2pCommitment;
use dash_dml::StoreError;
use dash_evo::llmq::{MemberError, is_quorum_rotation_enabled, mined_indexed_until};
use dash_evo::types::ProTxHash;
use dash_params::LlmqParamsExt as _;
use dash_primitives::QuorumHash;
use dashd_chainstate::chain::{ChainQuery, OnVMembersError};
use tracing::debug;

use super::{ChainQuorums, store_error};
use crate::dkg::seams::BaseFacts;
use crate::dkg::signing_history::{HistoryQuorum, HistoryReads};
use crate::traits::{CleanupFacade, DkgChain};

impl ChainQuorums {
    /// One read of the signing history on V: a failure is logged and read as an unavailable
    /// history. None once a shutdown is requested, so that the node's stop does not wait for a
    /// whole gathering.
    fn history_turn<T: Send + 'static>(
        &self,
        f: impl FnOnce(&ChainQuery<'_>) -> Result<Option<T>, OnVMembersError> + Send + 'static,
    ) -> Option<T> {
        if self.interrupted() {
            return None;
        }
        self.on_v(move |_, q| f(q).map_err(store_error))?
            .inspect_err(|e| debug!(target: "llmq", "ChainQuorums::history_turn -- {e}"))
            .ok()?
    }
}

/// The signing history's reads, each at most one turn of V: a gathering lets V serve its other
/// callers in between, where Core lets go of `cs_main`. They wait on V, so only a thread that is
/// not V's makes them.
impl HistoryReads for ChainQuorums {
    fn gather_block(&self, base: &BaseFacts, height: i32) -> Option<BaseFacts> {
        let reader = self.chain.get()?.reader();
        let at = reader.ancestor(reader.lookup(&base.hash)?, u32::try_from(height).ok()?)?;
        let hash = reader.entry(at)?.hash;
        self.on_active_chain(&hash).then_some(BaseFacts {
            height,
            hash,
        })
    }

    /// Core gathers the block's commitments and tests that it is on the active chain under one
    /// `cs_main`; here one turn of V does.
    // Core: v24.1.0-rc.3 src/llmq/blockprocessor.cpp:1081-1102
    fn quorums(&self, at: &BaseFacts, window: i32) -> Option<Vec<HistoryQuorum>> {
        let hash = at.hash;
        self.history_turn(move |q| {
            let Some(at) = q.chain.reader().lookup(&hash) else {
                return Ok(None);
            };
            if !q.chain.active_contains_private(at) {
                return Ok(None);
            }
            let read = q.evo_view().with_qc(|qc| {
                let mut quorums = Vec::new();
                for (llmq_type, params) in qc.llmq.params().consensus.llmq_params() {
                    if params.is_single_member() {
                        continue;
                    }
                    let cycles =
                        (window / i32::from(params.dkg_interval) + 1).unsigned_abs() as usize;
                    let bases = if is_quorum_rotation_enabled(&qc.llmq, params, at)? {
                        let indexes = i32::from(params.signing_active_quorum_count);
                        let max = cycles * indexes.unsigned_abs() as usize;
                        mined_indexed_until(qc.mined, llmq_type, at, max, indexes)
                    } else {
                        qc.mined.mined_until(llmq_type, at, cycles)
                    };
                    for id in bases.map_err(MemberError::View)?.into_iter().rev() {
                        let header = qc.llmq.chain().header(id).map_err(MemberError::View)?;
                        quorums.push(HistoryQuorum {
                            llmq_type,
                            base: BaseFacts {
                                height: header.height as i32,
                                hash: header.hash,
                            },
                        });
                    }
                }
                Ok(quorums)
            })?;
            read.map(Some).map_err(OnVMembersError::Members)
        })
    }

    fn commitments(
        &self,
        at: &BaseFacts,
        quorums: &[HistoryQuorum],
    ) -> Option<Vec<Arc<P2pCommitment>>> {
        let hash = at.hash;
        let quorums = quorums.to_vec();
        self.history_turn(move |q| {
            let Some(at) = q.chain.reader().lookup(&hash) else {
                return Ok(None);
            };
            let read = q.evo_view().with_qc(|qc| {
                let read = |quorum: &HistoryQuorum| {
                    let base = QuorumHash::from(*quorum.base.hash.as_bytes());
                    let mined = qc.mined.mined_commitment(quorum.llmq_type, &base, at)?;
                    Ok(mined.map(|(commitment, _)| commitment))
                };
                quorums.iter().map(read).collect::<Result<Option<Vec<_>>, StoreError>>()
            })?;
            read.map_err(|e| OnVMembersError::Members(MemberError::View(e)))
        })
    }

    fn members(&self, quorum: &HistoryQuorum) -> Option<Vec<ProTxHash>> {
        if self.interrupted() {
            return None;
        }
        DkgChain::members(self, quorum.llmq_type, &quorum.base.hash)
            .inspect_err(|e| debug!(target: "llmq", "ChainQuorums::members -- {e}"))
            .ok()
    }

    fn since(&self, base: &BaseFacts, members: &[ProTxHash]) -> Option<BTreeMap<ProTxHash, i32>> {
        let (hash, members) = (base.hash, members.to_vec());
        self.history_turn(move |q| {
            let Some(base) = q.chain.reader().lookup(&hash) else {
                return Ok(None);
            };
            let list = q
                .evo_view()
                .list_for_block(base)
                .map_err(|e| OnVMembersError::Members(MemberError::View(e)))?;
            let since = members.iter().filter_map(|who| {
                let dmn = list.get(who)?;
                Some((*who, dmn.cold.registered_height.max(dmn.hot.pose_revived_height)))
            });
            Ok(Some(since.collect()))
        })
    }
}
