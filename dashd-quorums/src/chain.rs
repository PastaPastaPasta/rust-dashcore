//! The manager's chain seams over the node's V: route B's quorum reads
//! (`dashd_chainstate::chain::OnVBinding`), through a chain handle bound once V has started.

use std::sync::{Arc, OnceLock};

use dash_consensus::BlockId;
use dash_dml::{NodeMemberError, StoreError};
use dash_evo::llmq::MemberError;
use dash_evo::types::ProTxHash;
use dash_llmq::dkg::bls::BlsPkValue;
use dash_llmq::quorum::{QuorumDbKey, quorum_db_key};
use dash_params::{ChainSetup, LlmqType};
use dash_primitives::{BlockHash, QuorumHash};
use dashd_chainstate::chain::{ChainHandle, ChainQuery, OlderQuorums, OnV, OnVMembersError};
use dashd_chainstate::llmq::facade::MembersFacade;
use dashd_chainstate::llmq::quorum::{NodeQuorum, QuorumPtr};
use dashd_chainstate::llmq::tip::TipQuorums;
use tracing::debug;

use crate::tip::{QuorumScan, ScanError, Scanned, ScannedQuorum, TypeScan};
use crate::traits::{CleanupFacade, DkgChain, QuorumLookup};
#[cfg(feature = "testkit-seams")]
use crate::traits::{MinedQuorum, ShareSeamView};

#[cfg(feature = "dkg-runtime")]
mod history;

/// Quorums a cleanup scan reads in one V turn past those the scan cache holds: it asks for two
/// months of them, and Core builds them on its worker pool, outside `cs_main`.
// Core: v24.0.7 src/llmq/net_quorum.cpp:731-756
const QUORUMS_PER_TURN: usize = 4;

/// Route B behind [`QuorumLookup`], [`CleanupFacade`] and the share seam's view. The manager is
/// built before V starts, so V's handle is bound later ([`Self::bind`]). Until then, and once V
/// has stopped, a lookup is an error, a cleanup scan fails (so its job erases nothing) and the
/// share seam reads nothing.
///
/// Its methods must not be called from the chain actor's own thread: they wait on that actor,
/// and a call from it never returns.
#[derive(Default)]
pub struct ChainQuorums {
    chain: OnceLock<ChainHandle>,
    /// V's members facade and the chain's parameters ([`Self::bind_caches`]).
    caches: OnceLock<(Arc<MembersFacade>, Arc<ChainSetup>)>,
}

impl ChainQuorums {
    /// Seams with no V bound.
    pub fn new() -> Self {
        Self::default()
    }

    /// Binds V's handle, once; a second bind is ignored.
    pub fn bind(&self, chain: ChainHandle) {
        if self.chain.set(chain).is_err() {
            debug!(target: "llmq", "ChainQuorums::bind -- already bound");
        }
    }

    /// Binds the members facade V validates with, once, so that the signing lookups its caches can
    /// answer don't wait for V ([`Self::at_tip`]). Without it each of them goes to V.
    pub fn bind_caches(&self, facade: Arc<MembersFacade>, params: Arc<ChainSetup>) {
        if self.caches.set((facade, params)).is_err() {
            debug!(target: "llmq", "ChainQuorums::bind_caches -- already bound");
        }
    }

    /// `f` over the built quorums at the published tip, on this thread; `None` when V must answer,
    /// also once it was asked to stop, so that a lookup fails when V does.
    pub(crate) fn at_tip<T>(&self, f: impl FnOnce(&TipQuorums<'_>) -> Option<T>) -> Option<T> {
        static SWITCH: OnceLock<Option<std::path::PathBuf>> = OnceLock::new();
        let switch = SWITCH.get_or_init(|| std::env::var_os("LAT_SWITCH").map(Into::into));
        if switch.as_ref().is_some_and(|off| off.exists()) {
            return None;
        }
        let chain = self.chain.get().filter(|chain| !chain.stop_requested())?;
        let (facade, params) = self.caches.get()?;
        f(&TipQuorums::new(facade, params, chain.reader())?)
    }

    /// `f` on V through route B; `None` when no V is bound or V has stopped.
    pub(crate) fn on_v<T: Send + 'static>(
        &self,
        f: impl for<'v> FnOnce(&OnV<'v>, &ChainQuery<'_>) -> T + Send + 'static,
    ) -> Option<T> {
        self.chain.get()?.on_v(f).recv().ok()
    }

    /// [`Self::on_v`] for a call that can build quorums, which are built on this thread after
    /// V's turn (BL-1072); a build's error is the call's.
    pub(crate) fn on_v_built<T: Send + 'static>(
        &self,
        f: impl for<'v> FnOnce(&OnV<'v>, &ChainQuery<'_>) -> Result<T, OnVMembersError> + Send + 'static,
    ) -> Option<Result<T, OnVMembersError>> {
        self.chain.get()?.on_v_built(f).recv().ok().map(|r| r.and_then(|r| r))
    }

    /// `LookupBlockIndex(hash)` on the active chain of V's published view; false with no V bound.
    pub fn on_active_chain(&self, hash: &BlockHash) -> bool {
        let Some(chain) = self.chain.get() else {
            return false;
        };
        let reads = chain.view_handle();
        reads.lookup(hash).is_some_and(|id| reads.contains(&reads.view(), id))
    }

    /// Whether `tip` is on the active chain of V's published view; false with no V bound. V
    /// publishes a tip before its event.
    pub fn is_active(&self, tip: BlockId) -> bool {
        let reads = self.chain.get().map(ChainHandle::view_handle);
        reads.is_some_and(|reads| reads.contains(&reads.view(), tip))
    }

    /// Route B's `cached_quorum`; `None` with no V running.
    pub fn cached(&self, llmq_type: LlmqType, quorum_hash: &QuorumHash) -> Option<Arc<NodeQuorum>> {
        let hash = *quorum_hash;
        self.on_v(move |o, q| q.bind(o).cached_quorum(llmq_type, &hash).map(|q| q.0)).flatten()
    }

    /// Route B's `ScanQuorums(type, tip, count)` for each of `types` at a tip V reported, with its
    /// rotation flag there, in their order: one question to V, unless a type has a quorum that
    /// isn't built ([`ChainHandle::on_v_built_each`]).
    /// A reorg can take `tip` off the active chain first. Core's scan reads the active chain's
    /// rows even then. Ours finds none above the fork, so it is refused: the new tip has its own
    /// event.
    ///
    /// A type's answer is [`ScanError::VGone`] when no V runs it, [`ScanError::StaleTip`] when
    /// `tip` left the active chain, and [`ScanError::Read`] with the store error when its scan
    /// fails.
    pub fn scan_tip(
        &self,
        tip: BlockId,
        types: &[(LlmqType, usize)],
    ) -> Vec<TypeScan<Arc<NodeQuorum>>> {
        let mut scans = Vec::with_capacity(types.len());
        let gone = || Err(ScanError::VGone);
        let Some(chain) = self.chain.get() else {
            return types.iter().map(|_| gone()).collect();
        };
        let reader = chain.reader();
        let scanned = |(quorums, rotation_enabled): (Vec<QuorumPtr>, bool)| {
            let quorums: Vec<_> = quorums
                .into_iter()
                .map(|q| (BlockHash::from(*q.commitment.quorum_hash().as_bytes()), q.0))
                .collect();
            let connections = quorums.iter().map(|(hash, q)| ScannedQuorum {
                quorum_hash: *hash,
                base_hash: q.base_hash,
                base_height: reader.entry(q.base).map_or(-1, |e| e.height as i32),
                members: q.members.iter().map(|m| *m.pro_tx_hash.as_bytes()).collect(),
            });
            Scanned {
                connections: QuorumScan {
                    quorums: connections.collect(),
                    rotation_enabled,
                },
                quorums,
            }
        };
        while scans.len() < types.len() {
            let rest = types[scans.len()..].to_vec();
            let turn = chain.on_v_built_each(rest, move |o, q, (llmq_type, count)| {
                let on_chain = q.chain.active_contains_private(tip);
                let scan = || q.bind(o).scan_quorums_with_rotation(llmq_type, tip, count);
                on_chain.then(scan).transpose()
            });
            let Some(answers) = turn.recv().ok().filter(|answers| !answers.is_empty()) else {
                scans.resize_with(types.len(), gone);
                break;
            };
            scans.extend(answers.into_iter().map(|answer| {
                let answer = answer.and_then(|answer| answer);
                let found = answer.map_err(|e| ScanError::Read(store_error(e).to_string()))?;
                found.map(&scanned).ok_or(ScanError::StaleTip)
            }));
        }
        scans
    }

    /// One turn of a scan from `tip`, refused once `tip` has left the active chain.
    fn scan_turn<T: Send + 'static>(
        &self,
        tip: BlockId,
        f: impl for<'v> FnOnce(&OnV<'v>, &ChainQuery<'_>) -> Result<T, OnVMembersError> + Send + 'static,
    ) -> Result<T, ScanError> {
        self.on_v_built(move |o, q| {
            q.chain.active_contains_private(tip).then(|| f(o, q)).transpose()
        })
        .ok_or(ScanError::VGone)?
        .map_err(|e| ScanError::Read(store_error(e).to_string()))?
        .ok_or(ScanError::StaleTip)
    }

    /// One type's scan in several turns, each quorum through `f` as it is read, so that V
    /// serves its other callers in between. A requested shutdown ends it before its next turn, as
    /// Core's interrupt ends the cleanup, so the node's stop does not wait for the whole scan.
    ///
    /// # Errors
    ///
    /// As an answer of [`Self::scan_tip`], and [`ScanError::VGone`] once a shutdown is requested.
    // Core: v24.0.7 src/llmq/net_quorum.cpp:735, :758
    fn scan_in_turns<T>(
        &self,
        llmq_type: LlmqType,
        tip: BlockId,
        count: usize,
        mut f: impl FnMut(&NodeQuorum) -> T,
    ) -> Result<Vec<T>, ScanError> {
        let running = || (!self.interrupted()).then_some(()).ok_or(ScanError::VGone);
        running()?;
        let (newest, mut older) =
            self.scan_turn(tip, move |o, q| q.bind(o).scan_newest(llmq_type, tip, count))?;
        let mut scanned: Vec<T> = newest.iter().map(|q| f(q)).collect();
        while let Some(mut pages) = older.take() {
            running()?;
            let max = (count - scanned.len()).min(QUORUMS_PER_TURN);
            let (read, pages) = self.scan_turn(tip, move |o, q| {
                let read = q.bind(o).scan_older(llmq_type, &mut pages, max)?;
                Ok((read, pages))
            })?;
            let read = match read {
                OlderQuorums::Read(read) => read,
                OlderQuorums::Missing => return Ok(Vec::new()),
                OlderQuorums::ChainLeft => return Err(ScanError::StaleTip),
            };
            scanned.extend(read.iter().map(|q| f(q)));
            older = (read.len() == max && scanned.len() < count).then_some(pages);
        }
        Ok(scanned)
    }
}

/// A route-B call's fault as a store error, mapped as route C maps a seam's.
pub(crate) fn store_error(e: OnVMembersError) -> StoreError {
    match e {
        OnVMembersError::Params(e) => {
            StoreError::inconsistent(format!("LLMQ parameters out of domain: {e:?}"))
        }
        OnVMembersError::Members(e) => match NodeMemberError::from(e) {
            NodeMemberError::Store(e) => e,
            NodeMemberError::UnknownLlmqType(t) => {
                StoreError::inconsistent(format!("a quorum lookup of LLMQ type {t}"))
            }
        },
    }
}

impl QuorumLookup for ChainQuorums {
    /// Core's `GetQuorum(type, quorumHash)` through route B, which builds a missing object through
    /// the facade's quorum hook on this thread, after V's turn (BL-1072). The lookup runs on V's
    /// queue, behind V's other work: there is no fast path for a cached object yet.
    // Core: v24.0.0 src/llmq/quorumsman.cpp:491-512 GetQuorum
    fn quorum(
        &self,
        llmq_type: LlmqType,
        quorum_hash: &QuorumHash,
    ) -> Result<Option<Arc<NodeQuorum>>, StoreError> {
        let hash = *quorum_hash;
        let got = self.on_v_built(move |o, q| q.bind(o).quorum(llmq_type, &hash));
        let got = got.unwrap_or(Err(OnVMembersError::Members(MemberError::View(
            StoreError::NotBuilt("the quorum lookup of a node whose V is not running"),
        ))));
        got.map(|q| q.map(|q| q.0)).map_err(store_error)
    }

    fn quorum_public_key(
        &self,
        llmq_type: LlmqType,
        quorum_hash: &QuorumHash,
    ) -> Result<Option<BlsPkValue>, StoreError> {
        let hash = *quorum_hash;
        let got = self.on_v(move |o, q| q.bind(o).mined_commitment(llmq_type, &hash));
        let mined = got
            .unwrap_or(Err(OnVMembersError::Members(MemberError::View(StoreError::NotBuilt(
                "the commitment lookup of a node whose V is not running",
            )))))
            .map_err(store_error)?;
        Ok(mined.map(|qc| qc.bls().quorum_public_key.value().clone()))
    }

    fn is_signing_quorum(
        &self,
        llmq_type: LlmqType,
        quorum_hash: &QuorumHash,
        height: u32,
        count: usize,
    ) -> Result<bool, StoreError> {
        let hash = *quorum_hash;
        let got = self.on_v_built(move |o, q| {
            let Some(start) = q.chain.ancestor_private(height) else {
                return Ok(false);
            };
            let scanned = q.bind(o).scan_quorums(llmq_type, start, count)?;
            Ok(scanned.iter().any(|q| q.commitment.quorum_hash() == hash))
        });
        got.unwrap_or(Err(OnVMembersError::Members(MemberError::View(StoreError::NotBuilt(
            "the quorum scan of a node whose V is not running",
        )))))
        .map_err(store_error)
    }
}

impl CleanupFacade for ChainQuorums {
    /// The entry's predecessor and hash from V's block index; with no V bound, none and the null
    /// hash, which no cache entry has.
    fn ancestors(&self, id: BlockId) -> (Option<BlockId>, BlockHash) {
        let entry = self.chain.get().and_then(|chain| chain.reader().entry(id));
        entry.map_or((None, BlockHash::from([0; 32])), |e| (e.prev, e.hash))
    }

    /// Core's `ScanQuorums(type, pIndex, count)` through route B (the cached overload, which
    /// builds each quorum through the facade's hook), each quorum keyed as `MakeQuorumKey` keys
    /// it; `None` when the scan fails, `tip` left the active chain or no V runs it.
    // Core: v24.0.0 src/llmq/net_quorum.cpp:747-752, src/llmq/quorums.cpp:20-29 MakeQuorumKey
    fn scan(
        &self,
        llmq_type: LlmqType,
        tip: BlockId,
        count: usize,
    ) -> Option<Vec<(BlockHash, QuorumDbKey)>> {
        self.scan_in_turns(llmq_type, tip, count, |q| {
            let members: Vec<_> = q.members.iter().map(|m| m.pro_tx_hash).collect();
            (q.base_hash, quorum_db_key(llmq_type, &q.commitment.quorum_hash(), &members))
        })
        .inspect_err(|e| debug!(target: "llmq", "ChainQuorums::scan -- {e:?}"))
        .ok()
    }

    /// The node's shutdown flag; also set with no V bound.
    fn interrupted(&self) -> bool {
        self.chain.get().is_none_or(|chain| chain.shutdown_requested())
    }
}

impl DkgChain for ChainQuorums {
    /// Route B's `GetAllQuorumMembers(type, base, false)` for the indexed block `base`; an error
    /// for a block the index does not hold or with no V running. It waits on V, so a quorum build
    /// hook, which runs on V, must not reach it.
    // Core: v24.0.0 src/llmq/dkgsessionmgr.cpp:147, :196
    fn members(&self, llmq_type: LlmqType, base: &BlockHash) -> Result<Vec<ProTxHash>, StoreError> {
        let id =
            self.chain.get().and_then(|chain| chain.reader().lookup(base)).ok_or_else(|| {
                StoreError::inconsistent(format!("a DKG base block {base} not indexed"))
            })?;
        let got = self.on_v(move |o, q| {
            let members = q.bind(o).members(llmq_type, id, false).map_err(store_error)?;
            Ok(members.iter().map(|m| m.pro_tx_hash).collect())
        });
        got.unwrap_or(Err(StoreError::NotBuilt("the DKG members of a node whose V is not running")))
    }

    fn height(&self, hash: &BlockHash) -> Option<u32> {
        let reader = self.chain.get()?.reader();
        reader.entry(reader.lookup(hash)?).map(|e| e.height)
    }

    /// The published tip's height; `None` with no V bound.
    fn active_height(&self) -> Option<i32> {
        let chain = self.chain.get()?;
        Some(i32::try_from(chain.reader().snapshot().tip.tip_height).unwrap_or(i32::MAX))
    }
}

#[cfg(feature = "testkit-seams")]
impl ShareSeamView for ChainQuorums {
    /// Route B's `mined_quorum`; `Ok(None)` with no V running.
    fn mined_quorum(
        &self,
        llmq_type: LlmqType,
        quorum_hash: &QuorumHash,
    ) -> Result<Option<MinedQuorum>, StoreError> {
        let hash = *quorum_hash;
        let got = self.on_v(move |o, q| {
            let mined = q.bind(o).mined_quorum(llmq_type, &hash).map_err(store_error)?;
            Ok(mined.map(|(commitment, members)| MinedQuorum {
                commitment,
                members,
            }))
        });
        got.unwrap_or(Ok(None))
    }

    /// Route B's `cached_quorum`; `None` with no V running.
    fn cached_quorum(&self, llmq_type: LlmqType, quorum_hash: &QuorumHash) -> Option<QuorumPtr> {
        let hash = *quorum_hash;
        self.on_v(move |o, q| q.bind(o).cached_quorum(llmq_type, &hash)).flatten()
    }
}
