//! `evodb repair`'s rebuild of a block's list off V: Core's `build_list_func` over a pinned view.

use std::sync::Arc;

use dash_consensus::ctx::{Deployment, DeploymentView};
use dash_consensus::{BlockId, BlsCtx};
use dash_dml::netinfo::NetInfoRules;
use dash_dml::store::LruListCache;
use dash_dml::{
    DmlBuildError, DmlParams, DmlRules, Dmn, EvoStore, MnList, NoCoins, NoTrace, PrevBlock,
    RebuildError, StoreError, build_new_list_from_block,
};
use dash_evo::EffectSink;
use dash_evo::llmq::{
    CompleteChain, LlmqCtx, MemberError, QuorumMemberSource, QuorumMembers, QuorumSnapshot,
    SnapshotRows,
};
use dash_params::{BuriedDeployment, ChainSetup, LlmqType};
use dash_primitives::BlockHash;

use super::deployments::FixedDeployments;
use super::node::{Ancestry, EvoBlocks};
use crate::chain::EvoReadCx;
use crate::llmq::members::uncached_members;
use crate::llmq::source::NodeLlmqSource;

/// What `evodb repair` builds each block's list with off V: the chain's parameters, the block
/// files, the index, and deployments fixed in the V turn that made it.
pub struct DmlRebuild {
    dml: DmlParams,
    net_info: NetInfoRules,
    blocks: Arc<dyn EvoBlocks>,
    lists: LruListCache,
    /// Fixed on the stop block's chain.
    pub(crate) deployments: FixedDeployments,
}

impl DmlRebuild {
    /// Fixes the deployments on `stop`'s chain from V's answers.
    pub(crate) fn new(
        cx: EvoReadCx<'_>,
        stop: BlockId,
        (params, dml, net_info): (Arc<ChainSetup>, DmlParams, NetInfoRules),
        blocks: Arc<dyn EvoBlocks>,
    ) -> Result<Self, StoreError> {
        Ok(Self {
            dml,
            net_info,
            blocks,
            lists: LruListCache::new(),
            deployments: FixedDeployments::new(cx, stop, params)?,
        })
    }

    /// The list after block `hash` built over `prev` from its block, with Core's dummy coins
    /// view and the members of `store`'s lists; its hash set.
    // Core: rpc/evo.cpp:2063 build_list_func; evo/deterministicmns.cpp:1427-1449
    pub fn rebuild(
        &self,
        store: &dyn EvoStore,
        hash: BlockHash,
        prev: &MnList,
    ) -> Result<MnList, RebuildError> {
        let deployments = &self.deployments;
        let reader = &deployments.reader;
        let read = || {
            let at = reader.entry(reader.lookup(&hash)?)?;
            Some((self.blocks.read(reader, at.id).ok()??, reader.entry(at.prev?)?))
        };
        let (block, parent) = read().ok_or(RebuildError::ReadBlock)?;
        let chain = Ancestry(reader);
        let complete = CompleteChain::<StoreError>::new(&chain);
        let ctx = LlmqCtx::new(&deployments.params, &complete, deployments, BlsCtx::BASIC)
            .map_err(|e| {
                RebuildError::Store(StoreError::inconsistent(format!("LLMQ parameters: {e:?}")))
            })?;
        let src =
            NodeLlmqSource::new(&chain, deployments, store, &self.lists, &*self.blocks, reader);
        let after = |d| deployments.active_after(Some(parent.id), d);
        let rules = DmlRules {
            params: &self.dml,
            net_info: &self.net_info,
            v19: after(Deployment::Buried(BuriedDeployment::V19)),
            mn_rr: after(Deployment::Buried(BuriedDeployment::MnRr)),
            v24: after(Deployment::Buried(BuriedDeployment::V24)),
        };
        let prev_block = PrevBlock {
            id: parent.id,
            hash: parent.hash,
            height: parent.height as i32,
            chain: &chain,
        };
        let members = PinnedMembers(&ctx, &src, store);
        match build_new_list_from_block(
            &block,
            prev_block,
            prev,
            &NoCoins,
            &members,
            &rules,
            &mut Vec::new(),
            &mut NoTrace,
        ) {
            Ok(built) => Ok(built.list.with_block_hash(hash)),
            Err(DmlBuildError::Invalid(e)) => Err(RebuildError::Build(e.to_string())),
            Err(DmlBuildError::Exception(e)) => Err(RebuildError::Exception(e.to_string())),
            Err(DmlBuildError::Store(StoreError::Decode(what))) => {
                Err(RebuildError::Exception(what.into_owned()))
            }
            Err(DmlBuildError::Store(e)) => Err(RebuildError::Store(e)),
        }
    }
}

/// A rebuild's members: Core's computation without the members caches, over the pinned view's
/// lists and quorum snapshot rows. A rotation's stored row is dropped: repair writes only diffs.
struct PinnedMembers<'a>(&'a LlmqCtx<'a, StoreError>, &'a NodeLlmqSource<'a>, &'a dyn EvoStore);

impl QuorumMemberSource for PinnedMembers<'_> {
    type Entry = Arc<Dmn>;
    type Error = StoreError;

    fn members(
        &self,
        llmq_type: LlmqType,
        base: BlockId,
        _: &mut dyn EffectSink,
    ) -> Result<QuorumMembers<Arc<Dmn>>, MemberError<StoreError>> {
        uncached_members(self.0, self.1, &mut PinnedRows(self.2), llmq_type, base)
    }
}

pub(crate) struct PinnedRows<'a>(pub(crate) &'a dyn EvoStore);

impl SnapshotRows for PinnedRows<'_> {
    type Error = StoreError;

    fn get(
        &self,
        llmq_type: LlmqType,
        cycle_base: &BlockHash,
    ) -> Result<Option<QuorumSnapshot>, StoreError> {
        match self.0.quorum_snapshot(llmq_type, cycle_base) {
            Ok(row) => Ok(row.map(|s| (*s).clone())),
            Err(StoreError::Decode(_)) => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn store(&mut self, _: LlmqType, _: &BlockHash, _: &QuorumSnapshot) -> Result<(), StoreError> {
        Ok(())
    }
}
