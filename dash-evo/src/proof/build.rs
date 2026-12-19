use std::collections::BTreeSet;
use std::fmt;
use std::sync::Arc;

use dash_consensus::BlockId;
use dash_consensus::merkle::compute_merkle_root;
use dash_consensus::primitives::{
    Block, BlockHash, P2pCommitment, TxType, commitment_hash, header_bytes,
};
use dash_params::{LlmqType, Network};
use dash_pkc::bls::core::BlsSigValue;
use dash_pkc::bls::{BlsEagerSig, BlsSchemeKind, BlsSchemeSource};
use dash_primitives::QuorumHash;
use dash_types::Numeric as _;

use crate::cbtx::historical::{CarrierSource, CoinbaseClReader, HistoricalClError};
use crate::llmq::{
    BrokenInvariant, LlmqCtx, LlmqError, MemberError, MinedCommitment, MinedCommitmentReader,
    QuorumMaterializer, SIGN_HEIGHT_OFFSET, ScanCache, ScanEntry, is_quorum_rotation_enabled,
    scan_quorums_from, scan_store_block, select_from_scan,
};
use crate::locks::chainlock_request_id;
use crate::sml::SmlEntry;

use super::{
    MAX_PROOF_CERTIFICATES, MAX_PROOF_HEADERS, ProofCertificate, ProofError, ProofHeader,
    ProofLink, ProofState, ProofTransaction, coinbase, require,
};

/// The node reads a [`QuorumProofBuilder`] makes that dash-evo cannot compute.
pub trait ProofSource {
    type Error;
    /// `id`'s own block. `Ok(None)` wherever Core's read returns false: pruned, not stored, or a
    /// block whose hash is not `id`'s. `Err` only for a store fault.
    // Core: v24.0.7 src/llmq/quorumproofs.cpp:537 node::ReadBlockFromDisk;
    // src/node/blockstorage.cpp:854-868
    fn read_block(&self, id: BlockId) -> Result<Option<Arc<Block>>, Self::Error>;
    /// An entry for every masternode in `id`'s list, valid or not, in any order.
    // Core: v24.0.7 src/llmq/quorumproofs.cpp:555-556 GetListForBlock()->to_sml()
    fn masternode_list(&self, id: BlockId) -> Result<Vec<SmlEntry>, Self::Error>;
    /// Whether `id` is on the active chain that the mined-commitment reads follow.
    // Core: v24.0.7 src/llmq/quorumproofs.cpp:587 ActiveChain().Contains
    fn active_contains(&self, id: BlockId) -> Result<bool, Self::Error>;
    /// The block index for `hash`, or `Ok(None)` when `hash` is unknown. `Err` only for a store
    /// fault.
    // Core: v24.0.7 src/llmq/quorumproofs.cpp:621 m_blockman.LookupBlockIndex
    fn lookup(&self, hash: &BlockHash) -> Result<Option<BlockId>, Self::Error>;
    /// `id`'s 80-byte serialized block header, without reading the block body.
    // Core: v24.0.7 src/llmq/quorumproofs.cpp:672, :725 CBlockIndex::GetBlockHeader
    fn header(&self, id: BlockId) -> Result<ProofHeader, Self::Error>;
    /// Whether proof construction has been asked to stop.
    // Core: v24.0.7 src/llmq/quorumproofs.cpp:692 ShutdownRequested
    fn interrupted(&self) -> bool;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProofBuildError<E> {
    Proof(ProofError),
    Llmq(LlmqError<E>),
    ChainLock(HistoricalClError),
}

impl<E: fmt::Display> fmt::Display for ProofBuildError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Proof(err) => err.fmt(f),
            Self::Llmq(err) => err.fmt(f),
            Self::ChainLock(err) => err.fmt(f),
        }
    }
}

impl<E: std::error::Error + 'static> std::error::Error for ProofBuildError<E> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Proof(err) => Some(err),
            Self::Llmq(err) => Some(err),
            Self::ChainLock(err) => Some(err),
        }
    }
}

impl<E> From<ProofError> for ProofBuildError<E> {
    fn from(err: ProofError) -> Self {
        Self::Proof(err)
    }
}

impl<E> From<LlmqError<E>> for ProofBuildError<E> {
    fn from(err: LlmqError<E>) -> Self {
        Self::Llmq(err)
    }
}

impl<E> From<HistoricalClError> for ProofBuildError<E> {
    fn from(err: HistoricalClError) -> Self {
        Self::ChainLock(err)
    }
}

fn view_err<E>(err: E) -> ProofBuildError<E> {
    ProofBuildError::Llmq(MemberError::View(err))
}

// Core: v24.0.7 src/llmq/quorumproofs.h:63-66
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MasternodeLeaves {
    pub sml: Vec<SmlEntry>,
    pub leaves: Vec<[u8; 32]>,
}

// Core: v24.0.7 src/llmq/quorumproofs.cpp:690-731
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Route {
    pub links: Vec<ProofLink>,
    pub needed: P2pCommitment,
}

// Core: v24.0.7 src/llmq/quorumproofs.h:74-99
pub struct QuorumProofBuilder<'a, E> {
    ctx: LlmqCtx<'a, E>,
    mined: &'a dyn MinedCommitmentReader<Error = E>,
    source: &'a dyn ProofSource<Error = E>,
    tip: BlockId,
}

impl<'a, E: From<BrokenInvariant>> QuorumProofBuilder<'a, E> {
    /// `tip` is the active tip; every block a proof touches is an ancestor of it.
    // Core: v24.0.7 src/llmq/quorumproofs.h:84-85
    pub fn new(
        ctx: LlmqCtx<'a, E>,
        mined: &'a dyn MinedCommitmentReader<Error = E>,
        source: &'a dyn ProofSource<Error = E>,
        tip: BlockId,
    ) -> Self {
        Self {
            ctx,
            mined,
            source,
            tip,
        }
    }

    fn mined_for(&self, llmq_type: LlmqType, base: BlockId) -> Result<Option<MinedCommitment>, E> {
        let qhash = QuorumHash::from(*self.ctx.chain().header(base)?.hash.as_bytes());
        self.mined.mined_commitment(llmq_type, &qhash, self.tip)
    }

    // Core: v24.0.7 src/llmq/quorumproofs.cpp:527-544
    pub fn state_at(&self, index: Option<BlockId>) -> Result<ProofState, ProofBuildError<E>> {
        let id = index.ok_or(ProofError("invalid checkpoint block"))?;
        let header = self.ctx.chain().header(id).map_err(view_err)?;
        require(header.height > 0, "invalid checkpoint block")?;
        let network = match self.ctx.params().network {
            Network::Main => 0,
            Network::Testnet3 => 1,
            _ => return Err(ProofError("proofs support mainnet/testnet").into()),
        };
        let block = self
            .source
            .read_block(id)
            .map_err(view_err)?
            .filter(|b| !b.txs().is_empty())
            .ok_or(ProofError("historical block unavailable"))?;
        let cert = ProofCertificate {
            height: header.height,
            header: ProofHeader(header_bytes(block.header().raw())),
            signature: BlsEagerSig::new(BlsSigValue::invalid(), BlsSchemeKind::Basic),
        };
        let cb = coinbase(&ProofTransaction::build(&block, 0)?, &cert)?;
        Ok(ProofState {
            network,
            height: header.height,
            block_hash: *header.hash.as_bytes(),
            masternode_root: cb.merkle_root_mn_list,
            quorum_root: cb.merkle_root_quorums,
        })
    }

    // Core: v24.0.7 src/llmq/quorumproofs.cpp:479-517;
    // src/llmq/blockprocessor.cpp:835-849, :874-888
    pub fn active_commitments(
        &self,
        index: Option<BlockId>,
    ) -> Result<Vec<P2pCommitment>, ProofBuildError<E>> {
        let id = index.ok_or(ProofError("missing block index"))?;
        let mut items = Vec::new();
        for (ty, p) in self.ctx.params().consensus.llmq_params() {
            let count = usize::from(p.signing_active_quorum_count);
            let bases = if is_quorum_rotation_enabled(&self.ctx, p, id)? {
                (0..count)
                    .filter_map(|i| self.mined.nth_mined_by_index(ty, id, i as i16, 0).transpose())
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(view_err)?
            } else {
                self.mined.mined_until(ty, id, count).map_err(view_err)?
            };
            for base in bases {
                let (qc, _) = self
                    .mined_for(ty, base)
                    .map_err(view_err)?
                    .filter(|(qc, mined)| !qc.is_null() && mined.as_bytes() != &[0; 32])
                    .ok_or(ProofError("missing active commitment"))?;
                items.push((commitment_hash(&qc), items.len(), qc));
            }
        }
        items.sort_by_key(|&(h, pos, _)| (h, pos));
        let (hashes, sorted): (Vec<_>, Vec<_>) =
            items.into_iter().map(|(h, _, qc)| (h, (*qc).clone())).unzip();
        let (root, mutated) = compute_merkle_root(hashes);
        let quorum_root = self.state_at(index)?.quorum_root;
        require(root == quorum_root && !mutated, "active quorum root mismatch")?;
        Ok(sorted)
    }

    // Core: v24.0.7 src/llmq/quorumproofs.cpp:546-565;
    // src/evo/simplifiedmns.cpp:73-80; src/evo/deterministicmns.cpp:255-272
    pub fn masternode_leaves_at(
        &self,
        index: Option<BlockId>,
    ) -> Result<MasternodeLeaves, ProofBuildError<E>> {
        let id = index.ok_or(ProofError("missing block index"))?;
        let mut sml = self.source.masternode_list(id).map_err(view_err)?;
        sml.sort_by_key(|e| *e.pro_reg_tx_hash.as_bytes());
        let leaves: Vec<[u8; 32]> = sml.iter().map(|e| *e.hash().as_bytes()).collect();
        let root = self.state_at(index)?.masternode_root;
        let (computed, mutated) = compute_merkle_root(leaves.clone());
        require(computed == root && !mutated, "masternode root mismatch")?;
        Ok(MasternodeLeaves {
            sml,
            leaves,
        })
    }

    // Core: v24.0.7 src/llmq/quorumproofs.cpp:567-599;
    // src/llmq/quorumsman.cpp:326-464, :892-939
    pub fn chainlock_signing_commitment(
        &self,
        height: i32,
    ) -> Result<Option<P2pCommitment>, ProofBuildError<E>> {
        let ty = self.ctx.params().consensus.llmq_type_chain_locks;
        let (Some(p), Some(start_h)) = (
            self.ctx.params().consensus.llmq(ty),
            height.checked_sub(SIGN_HEIGHT_OFFSET as i32).and_then(|h| u32::try_from(h).ok()),
        ) else {
            return Ok(None);
        };
        let Some(start) = self.ctx.chain().ancestor(self.tip, start_h).map_err(view_err)? else {
            return Ok(None);
        };
        require(
            self.source.active_contains(start).map_err(view_err)?,
            "proof chain changed during construction",
        )?;
        let rotation = is_quorum_rotation_enabled(&self.ctx, p, start)?;
        let pool = usize::from(p.signing_active_quorum_count);
        let Some(store) = scan_store_block(&self.ctx, ty, start, pool)? else {
            return Ok(None);
        };
        let (ctx, mined, tip, mut mat) = (&self.ctx, self.mined, self.tip, Materializer(self));
        let out = scan_quorums_from(ctx, mined, ty, tip, store, pool, ScanCache::Bypass, &mut mat)?;
        let sel = chainlock_request_id(height);
        Ok(select_from_scan(ty, p, rotation, &out.result, &sel).map(|entry| (*entry.1).clone()))
    }

    // Core: v24.0.7 src/llmq/quorumproofs.cpp:601-604
    pub fn on_branch(&self, id: BlockId) -> Result<bool, ProofBuildError<E>> {
        let height = self.ctx.height(id)?;
        Ok(self.ctx.chain().ancestor(self.tip, height).map_err(view_err)? == Some(id))
    }

    // Core: v24.0.7 src/llmq/quorumproofs.cpp:606-625
    pub fn mined_commitment_block(
        &self,
        kind: LlmqType,
        quorum: &QuorumHash,
    ) -> Result<Option<BlockId>, ProofBuildError<E>> {
        let Some((qc, mined_hash)) =
            self.mined.mined_commitment(kind, quorum, self.tip).map_err(view_err)?
        else {
            return Ok(None);
        };
        if qc.is_null() {
            return Ok(None);
        }
        let Some(mined) = self.source.lookup(&mined_hash).map_err(view_err)? else {
            return Ok(None);
        };
        if !self.on_branch(mined)? {
            return Ok(None);
        }
        Ok(Some(mined))
    }

    // Core: v24.0.7 src/llmq/quorumproofs.cpp:633-661
    pub fn mining_transaction(
        &self,
        mined: BlockId,
        kind: LlmqType,
        quorum: &QuorumHash,
    ) -> Result<ProofTransaction, ProofBuildError<E>> {
        let block = self
            .source
            .read_block(mined)
            .map_err(view_err)?
            .ok_or(ProofError("mining block unavailable"))?;
        for (i, tx) in block.txs().iter().enumerate().skip(1) {
            if tx.tx_type() != TxType::QuorumCommitment {
                continue;
            }
            let raw = tx.extra_payload();
            if raw.len() < 2 + 4 + 2 + 1 + 32
                || raw[2 + 4 + 2] != kind.to_base()
                || &raw[2 + 4 + 2 + 1..2 + 4 + 2 + 1 + 32] != quorum.as_bytes()
            {
                continue;
            }
            if let Some(Ok(decoded)) = tx.payload()
                && decoded.is_complete()
                && let Some(qc) = decoded.commitment()
                && !qc.is_null()
                && qc.llmq_type() == kind
                && qc.quorum_hash() == *quorum
            {
                let index = u32::try_from(i).map_err(|_| ProofError("transaction index"))?;
                return Ok(ProofTransaction::build(&block, index)?);
            }
        }
        Err(ProofError("mining transaction unavailable").into())
    }

    /// The B-only route from `needed`, the target's signer, back to a seed. `chainlocks` reads
    /// this builder's tip chain, and `checkpoint` is on that branch below `target_height`.
    // Core: v24.0.7 src/llmq/quorumproofs.cpp:671-674, :688-731
    pub fn route<C: CarrierSource>(
        &self,
        chainlocks: &mut CoinbaseClReader<C>,
        checkpoint: BlockId,
        target_height: u32,
        seed_hashes: &BTreeSet<QuorumHash>,
        mut needed: P2pCommitment,
    ) -> Result<Option<Route>, ProofBuildError<E>> {
        let kind = self.ctx.params().consensus.llmq_type_chain_locks;
        let checkpoint_height = self.ctx.height(checkpoint)?;
        let mut later = target_height;
        let mut remaining = MAX_PROOF_HEADERS;
        let mut links = Vec::new();
        while !seed_hashes.contains(&needed.quorum_hash()) {
            require(links.len() < MAX_PROOF_CERTIFICATES - 1, "certificate budget exhausted")?;
            require(!self.source.interrupted(), "proof construction interrupted")?;
            let mined = self
                .mined_commitment_block(kind, &needed.quorum_hash())?
                .ok_or(ProofError("mining block unavailable"))?;
            let mined_height = self.ctx.height(mined)?;
            if mined_height <= checkpoint_height {
                return Ok(None);
            }
            let mining = self.mining_transaction(mined, kind, &needed.quorum_hash())?;
            let mut best: Option<ProofLink> = None;
            let mut predecessor: Option<P2pCommitment> = None;
            let mut best_score = f64::INFINITY;
            let maximum = (i64::from(later) - 1)
                .min(i64::from(mined_height) + remaining as i64)
                .min(i64::from(i32::MAX));
            let max_i32 = i32::try_from(maximum).expect("between -1 and i32::MAX");
            let mut height = i64::from(mined_height);
            while height <= maximum {
                if height > i64::from(mined_height) + 8 && best.is_some() {
                    break;
                }
                let min_i32 = i32::try_from(height).expect("at most maximum");
                let Some(entry) = chainlocks.find(min_i32, max_i32)? else {
                    break;
                };
                let entry_h = i64::from(entry.height);
                if entry_h > i64::from(mined_height) + 8 && best.is_some() {
                    break;
                }
                height = entry_h + 1;
                let Some(signer) = self.chainlock_signing_commitment(entry.height)? else {
                    continue;
                };
                if signer.quorum_hash() == needed.quorum_hash() {
                    continue;
                }
                let Some(previous) = self.mined_commitment_block(kind, &signer.quorum_hash())?
                else {
                    continue;
                };
                let prev_height = self.ctx.height(previous)?;
                if prev_height >= mined_height
                    || (prev_height <= checkpoint_height
                        && !seed_hashes.contains(&signer.quorum_hash()))
                {
                    continue;
                }
                let cert_height = entry.height.cast_unsigned();
                let cert_block = self.ctx.ancestor_below(self.tip, cert_height)?;
                let cert_header = self.source.header(cert_block).map_err(view_err)?;
                let sig_bytes = entry.signed(self.ctx.bls())?;
                let signature =
                    BlsEagerSig::decode(&sig_bytes, BlsSchemeSource::Version(BlsSchemeKind::Basic))
                        .map_err(|_| HistoricalClError::InvalidSignature)?;
                let cert = ProofCertificate {
                    height: cert_height,
                    header: cert_header,
                    signature,
                };
                if !cert.verify(&signer, checkpoint_height, kind) {
                    continue;
                }
                let cost = 180
                    + 4
                    + mining.transaction.len()
                    + 9
                    + 32 * mining.path.siblings.len()
                    + 2
                    + 80 * (cert_height - mined_height) as usize;
                let progress = mined_height - checkpoint_height.max(prev_height);
                let score = route_score(cost, progress);
                if score >= best_score {
                    continue;
                }
                best_score = score;
                best = Some(ProofLink {
                    certificate: cert,
                    mining: mining.clone(),
                    ancestors: Vec::new(),
                });
                predecessor = Some(signer);
            }
            let (Some(mut link), Some(next_needed)) = (best, predecessor) else {
                return Err(ProofError("no B-only route within proof budget").into());
            };
            for h in mined_height..link.certificate.height {
                let ancestor = self.ctx.ancestor_below(self.tip, h)?;
                link.ancestors.push(self.source.header(ancestor).map_err(view_err)?);
            }
            remaining -= link.ancestors.len();
            later = link.certificate.height;
            needed = next_needed;
            links.push(link);
        }
        Ok(Some(Route {
            links,
            needed,
        }))
    }
}

#[allow(
    clippy::float_arithmetic,
    reason = "Core v24.0.7 src/llmq/quorumproofs.cpp:717 double heuristic score"
)]
fn route_score(cost: usize, progress: u32) -> f64 {
    (cost as f64) / f64::from(progress)
}

#[derive(Clone)]
struct ScannedCommitment(BlockId, Arc<P2pCommitment>);

impl ScanEntry for ScannedCommitment {
    fn base(&self) -> BlockId {
        self.0
    }
    fn quorum_hash(&self) -> QuorumHash {
        self.1.quorum_hash()
    }
    fn quorum_index(&self) -> i16 {
        self.1.quorum_index().unwrap_or(0)
    }
}

struct Materializer<'a, E>(&'a QuorumProofBuilder<'a, E>);

impl<E: From<BrokenInvariant>> QuorumMaterializer for Materializer<'_, E> {
    type Quorum = ScannedCommitment;
    type Error = E;

    // Core: v24.0.7 src/llmq/quorumsman.cpp:432-444; src/llmq/blockprocessor.cpp:731-740
    fn get_quorum(
        &mut self,
        llmq_type: LlmqType,
        base: BlockId,
        _populate_cache: bool,
    ) -> Result<Option<Self::Quorum>, LlmqError<E>> {
        let found = self.0.mined_for(llmq_type, base).map_err(MemberError::View)?;
        Ok(found.filter(|(qc, _)| !qc.is_null()).map(|(qc, _)| ScannedCommitment(base, qc)))
    }
}
