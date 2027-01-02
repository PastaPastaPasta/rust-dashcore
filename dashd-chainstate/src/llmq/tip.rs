//! Quorum questions answered on the asking thread: [`TipQuorums`] reads the facade's quorum caches
//! at the published tip, as Core's `CQuorumManager` reads its caches under `m_cs_maps` on the
//! thread that asks. It builds nothing and reads no store. Where the caches don't have the whole
//! answer it gives none, and the caller asks V, which fills them.

use std::sync::Arc;

use dash_chain::{ChainReadSnapshot, ChainReader};
use dash_consensus::ctx::{Deployment, DeploymentView};
use dash_consensus::deployments::EhfReadError;
use dash_consensus::{BlockId, ChainAncestry};
use dash_evo::llmq::{
    BrokenInvariant, CompleteChain, LlmqCtx, LlmqError, MemberError, MinedCommitment,
    MinedCommitmentReader, MinedFamily, MinedIndexEntry, QuorumMaterializer, ScanCacheStore,
    ScanEntry as _, scan_store_block, select_quorum_for_signing,
};
use dash_params::{ChainSetup, LlmqType};
use dash_pkc::bls::BlsCtx;
use dash_primitives::{BlockHash, QuorumHash};

use super::facade::MembersFacade;
use super::quorum::QuorumPtr;
use crate::chain::seams::BuriedOnly;
use crate::evo::node::Ancestry;

/// The facade's quorum caches at one published tip. Each answer is the one V would give at that
/// tip; `None` is no answer.
pub struct TipQuorums<'a> {
    facade: &'a MembersFacade,
    params: &'a ChainSetup,
    reader: &'a ChainReader,
    snapshot: Arc<ChainReadSnapshot>,
}

impl<'a> TipQuorums<'a> {
    /// The caches at `reader`'s published tip; `None` before the chain has one, and once the node
    /// latch has tripped, when V serves route B no more (D74).
    pub fn new(
        facade: &'a MembersFacade,
        params: &'a ChainSetup,
        reader: &'a ChainReader,
    ) -> Option<Self> {
        let snapshot = reader.snapshot();
        (snapshot.has_tip() && !facade.latched()).then_some(Self {
            facade,
            params,
            reader,
            snapshot,
        })
    }

    /// The height of `quorum`'s base block; `None` for one outside the block index.
    pub fn base_height(&self, quorum: &QuorumPtr) -> Option<u32> {
        self.reader.entry(quorum.base).map(|base| base.height)
    }

    /// `GetQuorum(type, hash)` for a built quorum, as V looks it up: first `HasMinedCommitment`
    /// from the mined caches' map, whose block must be on the published chain, as the object
    /// cache keeps quorums of blocks a reorg disconnected; then the object. Both hits take their
    /// cache's recency stamp. The type needs no enabled check, as on V.
    // Core: v24.0.7 llmq/quorumsman.cpp:524-545, :560-579
    pub fn quorum(&self, llmq_type: LlmqType, hash: &QuorumHash) -> Option<QuorumPtr> {
        let mined = self.facade.mined_caches().blocks.get(llmq_type, hash).copied()?;
        let mined = self.reader.lookup(&mined)?;
        if !self.snapshot.active.contains(mined, self.reader) {
            return None;
        }
        let base_hash = BlockHash::from(*hash.as_bytes());
        self.facade.quorums().objects.get(llmq_type, &base_hash).cloned()
    }

    /// Whether `hash` is among the newest `keepOldConnections` quorums at the tip: Core's
    /// `IsQuorumActive`. The cached quorums are the newest of that scan.
    ///
    /// The cache has fewer than `keepOldConnections` only where the store block's chain mined
    /// fewer: the scan that wrote it looked for that many. V looks below the oldest again each
    /// time and finds nothing. For a quorum the cache has, this skips that second look, so a store
    /// fault in it is not reported here; for any other, V looks.
    // Core: v24.0.7 llmq/signing.cpp:701-712 IsQuorumActive, llmq/quorumsman.cpp:213-243
    pub fn is_active(&self, llmq_type: LlmqType, hash: &QuorumHash) -> Option<bool> {
        let keep = usize::from(self.params.consensus.llmq(llmq_type)?.keep_old_connections);
        self.at_tip(|ctx, tip| {
            let Some(store) = scan_store_block(ctx, llmq_type, tip, keep)? else {
                return Ok(false);
            };
            let store = self.reader.entry(store).ok_or(NOT_CACHED)?.hash;
            let mut caches = self.facade.quorums();
            let cached = caches.scans.get(llmq_type, &store).ok_or(NOT_CACHED)?;
            if cached.iter().take(keep).any(|q| q.quorum_hash() == *hash) {
                return Ok(true);
            }
            if cached.len() < keep {
                return Err(NOT_CACHED);
            }
            Ok(false)
        })
    }

    /// `SelectQuorumForSigning` at the tip ([`select_quorum_for_signing`]) over the cached scan.
    // Core: v24.0.7 llmq/quorumsman.cpp:774-845
    pub fn select_for_signing(
        &self,
        llmq_type: LlmqType,
        selection_hash: &[u8; 32],
        sign_height: i32,
        sign_offset: i32,
    ) -> Option<Option<QuorumPtr>> {
        self.at_tip(|ctx, tip| {
            let caches = CachesOnly {
                facade: self.facade,
                chain: &Ancestry(self.reader),
            };
            let (mut scans, mut quorums) = (caches, caches);
            let selection = select_quorum_for_signing(
                ctx,
                &caches,
                &mut scans,
                &mut quorums,
                llmq_type,
                tip,
                selection_hash,
                sign_height,
                sign_offset,
            )?;
            Ok(selection.quorum)
        })
    }

    /// `f` over the LLMQ context at the tip.
    fn at_tip<T>(
        &self,
        f: impl FnOnce(&LlmqCtx<'_, NotCached>, BlockId) -> Result<T, LlmqError<NotCached>>,
    ) -> Option<T> {
        let ancestry = Ancestry(self.reader);
        let chain = CompleteChain::new(&ancestry);
        let deployments = NoVersionbits(BuriedOnly {
            params: self.params,
            chain: &ancestry,
        });
        let ctx = LlmqCtx::new(self.params, &chain, &deployments, BlsCtx::BASIC).ok()?;
        f(&ctx, self.snapshot.active.tip()).ok()
    }
}

/// The buried deployments, which the chain's heights alone decide. Only V has a versionbits
/// deployment's state, so a type one enables is V's question.
struct NoVersionbits<'a>(BuriedOnly<'a>);

impl DeploymentView for NoVersionbits<'_> {
    fn active_after(&self, prev: Option<BlockId>, deployment: Deployment) -> bool {
        self.0.active_after(prev, deployment)
    }

    fn active_at(&self, block: BlockId, deployment: Deployment) -> bool {
        self.0.active_at(block, deployment)
    }

    fn try_active_after(
        &self,
        prev: Option<BlockId>,
        deployment: Deployment,
    ) -> Result<bool, EhfReadError> {
        match deployment {
            Deployment::Buried(_) => Ok(self.0.active_after(prev, deployment)),
            Deployment::Versionbits(_) => Err(EhfReadError::new("only V has versionbits states")),
        }
    }
}

/// What a scan needs is not in the caches, so V must answer.
#[derive(Debug)]
struct NotCached;

const NOT_CACHED: LlmqError<NotCached> = MemberError::View(NotCached);

impl From<BrokenInvariant> for NotCached {
    fn from(_: BrokenInvariant) -> Self {
        NotCached
    }
}

/// A scan's stores with nothing behind the scan cache: each read past it is [`NotCached`].
#[derive(Clone, Copy)]
struct CachesOnly<'a> {
    facade: &'a MembersFacade,
    chain: &'a Ancestry<'a>,
}

impl ScanCacheStore<QuorumPtr> for CachesOnly<'_> {
    fn get(&mut self, llmq_type: LlmqType, store: &BlockHash) -> Option<Vec<QuorumPtr>> {
        self.facade.quorums().scans.get(llmq_type, store).cloned()
    }

    fn insert(&mut self, _: LlmqType, _: BlockHash, _: Vec<QuorumPtr>) {
        debug_assert!(false, "a scan writes only what it read past the cache");
    }
}

impl QuorumMaterializer for CachesOnly<'_> {
    type Quorum = QuorumPtr;
    type Error = NotCached;

    fn get_quorum(
        &mut self,
        _: LlmqType,
        _: BlockId,
        _: bool,
    ) -> Result<Option<QuorumPtr>, LlmqError<NotCached>> {
        Err(NOT_CACHED)
    }
}

impl MinedCommitmentReader for CachesOnly<'_> {
    type Error = NotCached;

    fn chain(&self) -> &dyn ChainAncestry {
        self.chain
    }

    fn mined_commitment(
        &self,
        _: LlmqType,
        _: &QuorumHash,
        _: BlockId,
    ) -> Result<Option<MinedCommitment>, NotCached> {
        Err(NotCached)
    }

    fn mined_index(
        &self,
        _: LlmqType,
        _: MinedFamily,
        _: BlockId,
        _: u32,
        _: usize,
    ) -> Result<Vec<MinedIndexEntry>, NotCached> {
        Err(NotCached)
    }
}
