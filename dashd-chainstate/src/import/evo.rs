//! The evo part of the import: Core's evodb rows into this store's (CH6b).
//!
//! Core keeps a masternode list as a diff per block and a snapshot every 576 blocks, the credit
//! pool every 576 blocks, and the mined commitments, hard-fork signals and quorum snapshots whole.
//! This store keeps a list record and the credit records of every block, so
//! [`EvoImport::finish`] walks the best chain from the first DIP0003 block and makes the rows that
//! connecting each block makes:
//! - the lists by applying Core's diffs. Each of Core's snapshots must be the list so reached, and
//!   the last list must have the merkle root in the tip's coinbase;
//! - the credit pool and the signals from the blocks since V20 and those of the pool's window
//!   before it, which are read for this. Each of Core's own rows must be the one so made;
//! - the commitments from Core's rows, whose mining and base blocks must be in the chain, with one
//!   height row each. Those of the blocks read must be the blocks' own.
//!
//! Core keeps the rows of blocks it disconnected; those are dropped. A node reads such a block's
//! rows only once the block connects again, which writes them.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::Arc;

use dash_consensus::BlockId;
use dash_consensus::ctx::{ChainAncestry, Deployment, DeploymentPos, DeploymentView, HeaderCtx};
use dash_consensus::deployments::{Deployments, VersionBitsCache};
use dash_consensus::hash::HashWriter;
use dash_consensus::primitives::{Block as FullBlock, P2pCommitment, decode_block};
use dash_dml::codec::core_disk::{decode_diff_d4, decode_list_s3};
use dash_dml::creditpool::{ConnectAt, CreditBlockData, CreditPool, PoolEras, connect_records};
use dash_dml::mnhf::{MnhfManager, MnhfView};
use dash_dml::store::{MemEvoStore, MinedCommitmentRecord};
use dash_dml::{DmlDelta, EvoDelta, MnList, MnListDiffRecord, merkle_root_mn_list_full};
use dash_evo::cbtx::check_mn_list_root;
use dash_num::{Arith256, CompactTarget};
use dash_params::{BuriedDeployment, ChainSetup, LlmqType};
use dash_primitives::{QuorumHash, SpecialPayload};
use dash_types::Numeric as _;

use super::*;
use crate::evo::codec::{
    decode_quorum_snapshot, encode_mnhf, encode_quorum_snapshot, quorum_snapshot_key,
    split_mined_key,
};
use crate::evo::{EvoCf, EvoCodec};

/// How often Core stores a list and a credit pool.
// Core: evo/deterministicmns.h DISK_SNAPSHOT_PERIOD, evo/creditpool.h at v24.0.7
const SNAPSHOT_PERIOD: u32 = 576;

/// The cycles before its own that a rotated quorum has members from, by their snapshots.
// Core: llmq/utils.cpp:484-505 at v24.0.7 ComputeQuorumMembersByQuarterRotation
const EARLIER_QUARTERS: usize = 3;

/// What [`EvoImport::finish`] asks the source for as it walks the chain.
pub trait EvoSource {
    type Error: From<ImportError>;

    /// Core's stored masternode list after `block` (`CDeterministicMNList`), where it has one.
    fn list_snapshot(&mut self, block: &BlockHash) -> Result<Option<Vec<u8>>, Self::Error>;

    /// The bytes of the block stored at `place`.
    fn block(&mut self, place: &StoredBlock) -> Result<Vec<u8>, Self::Error>;
}

/// The chain from genesis to the tip; a block's id is its height.
struct BestChain(Vec<BestBlock>);

struct BestBlock {
    hash: BlockHash,
    version: i32,
    time: u32,
    bits: u32,
    place: StoredBlock,
}

impl BestChain {
    fn tip(&self) -> u32 {
        self.0.len() as u32 - 1
    }

    fn at(&self, height: u32) -> &BestBlock {
        &self.0[height as usize]
    }
}

impl ChainAncestry for BestChain {
    /// The chain work is left out: nothing here compares it.
    fn header(&self, id: BlockId) -> HeaderCtx {
        let block = self.at(id.0);
        // Core: chain.h CBlockIndex::GetMedianTimePast at v24.0.7
        let mut times: Vec<u32> =
            (id.0.saturating_sub(10)..=id.0).map(|height| self.at(height).time).collect();
        times.sort_unstable();
        HeaderCtx {
            height: id.0,
            hash: block.hash,
            time: block.time,
            bits: CompactTarget::new(block.bits),
            version: block.version,
            mtp: i64::from(times[times.len() / 2]),
            chain_work: Arith256::default(),
        }
    }

    fn ancestor(&self, id: BlockId, height: u32) -> Option<BlockId> {
        (height <= id.0).then_some(BlockId(height))
    }

    fn prev(&self, id: BlockId) -> Option<BlockId> {
        id.0.checked_sub(1).map(BlockId)
    }
}

/// An import taking the evo database's rows, in any order.
pub struct EvoImport<'a, E: KvEngine> {
    out: Writer<'a, E>,
    params: &'a ChainSetup,
    codec: EvoCodec,
    blocks: HashMap<BlockHash, Block>,
    chain: BestChain,
    diffs: HashMap<BlockHash, Box<[u8]>>,
    pools: HashMap<BlockHash, Box<[u8]>>,
    /// Each block's row and whether it is a legacy one.
    signals: HashMap<BlockHash, (bool, Box<[u8]>)>,
    /// The commitments each height mined.
    mined: BTreeMap<u32, Vec<MinedCommitmentRecord>>,
    /// Core's height rows: the base height by type, quorum index and mining height.
    mined_at: BTreeMap<(u8, Option<i32>, u32), i32>,
    quorum_snapshots: HashMap<[u8; 32], Box<[u8]>>,
}

fn inconsistent<T>(detail: String) -> Result<T> {
    Err(ImportError::Inconsistent(detail))
}

impl<'a, E: KvEngine> EvoImport<'a, E> {
    pub(super) fn new(
        out: Writer<'a, E>,
        blocks: HashMap<BlockHash, Block>,
        tip: &BlockHash,
        params: &'a ChainSetup,
        codec: EvoCodec,
    ) -> Self {
        let mut chain = Vec::new();
        let mut hash = *tip;
        while let Some(block) = blocks.get(&hash) {
            chain.push(BestBlock {
                hash,
                version: block.version,
                time: block.time,
                bits: block.bits,
                place: block.place().expect("checked: the best chain's data is stored"),
            });
            hash = block.prev;
        }
        chain.reverse();
        Self {
            out,
            params,
            codec,
            blocks,
            chain: BestChain(chain),
            diffs: HashMap::new(),
            pools: HashMap::new(),
            signals: HashMap::new(),
            mined: BTreeMap::new(),
            mined_at: BTreeMap::new(),
            quorum_snapshots: HashMap::new(),
        }
    }

    /// `block`'s height, if it is in the best chain.
    fn height(&self, block: &BlockHash) -> Option<u32> {
        let height = self.blocks.get(block)?.height;
        self.chain.0.get(height as usize).is_some_and(|b| b.hash == *block).then_some(height)
    }

    /// What `block` changed in the masternode list (`CDeterministicMNListDiff`).
    pub fn put_list_diff(&mut self, block: BlockHash, value: &[u8]) {
        if self.height(&block).is_some() {
            self.diffs.insert(block, value.into());
        }
    }

    /// The credit pool after `block` (`CCreditPool`).
    pub fn put_credit_pool(&mut self, block: BlockHash, value: &[u8]) {
        if self.height(&block).is_some() {
            self.pools.insert(block, value.into());
        }
    }

    /// The hard-fork signals known after `block`. A `legacy` row gives way to one that is not.
    pub fn put_signals(&mut self, block: BlockHash, legacy: bool, value: &[u8]) {
        if self.height(&block).is_some()
            && !(legacy && self.signals.get(&block).is_some_and(|(old, _)| !old))
        {
            self.signals.insert(block, (legacy, value.into()));
        }
    }

    /// A quorum snapshot (`CQuorumSnapshot`) under the hash of its type and cycle base.
    pub fn put_quorum_snapshot(&mut self, key: [u8; 32], value: &[u8]) {
        self.quorum_snapshots.insert(key, value.into());
    }

    /// A height row: the block at `mined_height` mined a commitment for the quorum based at
    /// `base_height`.
    pub fn put_mined_at(
        &mut self,
        llmq_type: u8,
        index: Option<i32>,
        mined_height: u32,
        base_height: i32,
    ) {
        self.mined_at.insert((llmq_type, index, mined_height), base_height);
    }

    /// A mined commitment: Core's `CFinalCommitment`, then the hash of the block that mined it.
    pub fn put_mined(&mut self, llmq_type: u8, quorum: [u8; 32], value: &[u8]) -> Result<()> {
        let bad = |detail: String| ImportError::Row {
            what: "mined commitment",
            row: format!("of type {llmq_type} for {}", BlockHash::from(quorum)),
            detail,
        };
        let mut rest = value;
        let commitment = P2pCommitment::decode(&mut rest).map_err(|e| bad(e.to_string()))?;
        let block = <[u8; 32]>::try_from(rest)
            .map(BlockHash::from)
            .map_err(|_| bad(format!("{} bytes after the commitment", rest.len())))?;
        let mut canonical = Vec::new();
        commitment.write_core(&mut canonical);
        if canonical != value[..value.len() - rest.len()] {
            return Err(bad("not the encoding of its value".into()));
        }
        let quorum_hash = QuorumHash::from(quorum);
        let of = commitment.llmq_type();
        if of.to_base() != llmq_type || commitment.quorum_hash() != quorum_hash {
            return Err(bad("the commitment is another quorum's".into()));
        }
        if commitment.is_null() || self.params.consensus.llmq(of).is_none() {
            return Err(bad("no commitment this chain mines".into()));
        }
        let height = self
            .height(&block)
            .ok_or_else(|| bad(format!("mined by {block}, which is not in the best chain")))?;
        let base = self
            .height(&BlockHash::from(quorum))
            .filter(|base| *base < height)
            .ok_or_else(|| bad(format!("its base is not in the best chain below {height}")))?;
        self.mined.entry(height).or_default().push(MinedCommitmentRecord {
            llmq_type: of,
            quorum_hash,
            base_height: base,
            rotation_index: commitment.quorum_index(),
            commitment: Arc::new(commitment),
        });
        Ok(())
    }

    /// Ends the evo rows: walks the chain and writes this store's, then begins the coins.
    pub fn finish<S: EvoSource>(mut self, source: &mut S) -> Result<CoinsImport<'a, E>, S::Error> {
        self.pair_height_rows()?;
        self.write_quorum_snapshots()?;
        self.walk(source)?;
        let height = self.chain.tip();
        Ok(CoinsImport::new(self.out, self.chain.at(height).hash, height))
    }

    /// Each commitment has its height row, and no height row is without one.
    fn pair_height_rows(&mut self) -> Result<()> {
        for (&height, records) in &self.mined {
            for record in records {
                let index = record.rotation_index.map(i32::from);
                let row = self.mined_at.remove(&(record.llmq_type.to_base(), index, height));
                if row.is_none_or(|base| i64::from(base) != i64::from(record.base_height)) {
                    return inconsistent(format!(
                        "the commitment for quorum {} at height {}, mined at {height}, has the \
                         height row {row:?}",
                        record.quorum_hash, record.base_height
                    ));
                }
            }
        }
        match self.mined_at.len() {
            0 => Ok(()),
            n => inconsistent(format!("evodb has {n} quorum height rows with no commitment")),
        }
    }

    /// Core keys a quorum snapshot by the hash of its type and cycle base, so the bases are tried:
    /// every block of the index at a height a cycle of a rotating type begins at. The last cycles
    /// that mined a commitment must each have one, as the next cycle's members come from them.
    // Core: llmq/snapshot.cpp:299-329 at v24.0.7
    fn write_quorum_snapshots(&mut self) -> Result<()> {
        let rotating: Vec<(LlmqType, u32)> = self
            .params
            .consensus
            .llmq_params()
            .filter(|(_, llmq)| llmq.use_rotation)
            .map(|(llmq_type, llmq)| (llmq_type, u32::from(llmq.dkg_interval).max(1)))
            .collect();
        let mut found = HashSet::new();
        for (hash, block) in &self.blocks {
            for &(llmq_type, interval) in &rotating {
                if self.quorum_snapshots.is_empty() || !block.height.is_multiple_of(interval) {
                    continue;
                }
                let mut key = HashWriter::new();
                key.input(&[llmq_type.to_base()]);
                key.input(hash.as_bytes());
                let Some(value) = self.quorum_snapshots.remove(&key.finish()) else {
                    continue;
                };
                let bad = |detail: String| ImportError::Row {
                    what: "quorum snapshot",
                    row: format!("of type {} at {hash}", llmq_type.to_base()),
                    detail,
                };
                let snapshot = decode_quorum_snapshot(&value).map_err(|e| bad(e.to_string()))?;
                let row = encode_quorum_snapshot(&snapshot);
                if *row != *value {
                    return Err(bad("not the encoding of its value".into()));
                }
                self.out.put(cf("llmq_snapshot"), &quorum_snapshot_key(llmq_type, hash), &row)?;
                found.insert((llmq_type, *hash));
            }
        }
        for &(llmq_type, interval) in &rotating {
            let cycles: BTreeSet<u32> = self
                .mined
                .values()
                .flatten()
                .filter(|record| record.llmq_type == llmq_type)
                .map(|record| record.base_height - record.base_height % interval)
                .collect();
            for &height in cycles.iter().rev().take(EARLIER_QUARTERS) {
                let hash = self.chain.at(height).hash;
                if !found.contains(&(llmq_type, hash)) {
                    return inconsistent(format!(
                        "evodb has no quorum snapshot of type {} at {hash}, height {height}",
                        llmq_type.to_base()
                    ));
                }
            }
        }
        match self.quorum_snapshots.len() {
            0 => Ok(()),
            n => inconsistent(format!("{n} quorum snapshots are of no cycle of the block index")),
        }
    }

    fn walk<S: EvoSource>(&mut self, source: &mut S) -> Result<(), S::Error> {
        let Self {
            out,
            params,
            codec,
            chain,
            diffs,
            pools,
            signals,
            mined,
            ..
        } = self;
        let (params, chain, tip) = (*params, &*chain, chain.tip());
        let (manager, versionbits, no_rows) =
            (MnhfManager::new(), VersionBitsCache::new(), MemEvoStore::new());
        let store = no_rows.view(chain);
        let mnhf = MnhfView {
            manager: &manager,
            params,
            chain,
            store: &store,
        };
        let deployments = Deployments::new(params, chain, &mnhf, &versionbits);
        let buried = |id, deployment| deployments.active_at(id, Deployment::Buried(deployment));

        let first = params.consensus.deployment_height(BuriedDeployment::Dip0003).to_u32().max(1);
        // Core never connects genesis, so with DIP0003 active there its list is made up.
        // Core: evo/deterministicmns.cpp:883-888 at v24.0.7
        let mut list = Arc::new(if buried(BlockId(0), BuriedDeployment::Dip0003) {
            MnList::new(chain.at(0).hash, 0, 0)
        } else {
            MnList::default_pre_dip3()
        });
        let mut pool = CreditPool::default();
        let v20_from = params.consensus.deployment_height(BuriedDeployment::V20).to_u32();
        let period = u32::try_from(params.credit_pool_period_blocks).unwrap_or(0).max(1);
        // The credit data of the window: the blocks `period` to 1 below the next.
        let mut window: VecDeque<CreditBlockData> = VecDeque::new();
        for height in first..=tip {
            let (id, at) = (BlockId(height), chain.at(height));
            let fault = |detail: String| {
                ImportError::Inconsistent(format!("block {} at height {height}: {detail}", at.hash))
            };
            let v20 = buried(id, BuriedDeployment::V20);
            let block = if height >= v20_from.saturating_sub(period) || height == tip {
                Some(read_block(at, &source.block(&at.place)?).map_err(fault)?)
            } else {
                None
            };

            let periodic = height.is_multiple_of(SNAPSHOT_PERIOD);
            let snapshot = periodic || height == first;
            let theirs = if snapshot {
                source.list_snapshot(&at.hash)?
            } else {
                None
            };
            if theirs.is_none() && periodic {
                return Err(fault("evodb has no masternode list".into()).into());
            }
            let diff = diffs
                .remove(&at.hash)
                .ok_or_else(|| fault("evodb has no masternode list diff".into()))?;
            let (record, next) =
                next_list(&list, at.hash, height, &diff, theirs.as_deref()).map_err(fault)?;
            list = Arc::new(next);

            let mut delta = EvoDelta {
                block: at.hash,
                height,
                dml: Some(DmlDelta {
                    block: at.hash,
                    height: height as i32,
                    record: Arc::new(record),
                    snapshot: snapshot.then(|| Arc::clone(&list)),
                }),
                mined_commitments: mined.remove(&height).unwrap_or_default(),
                // As of a block with no unlock; a coinbase has no balance before V20.
                credit_data: Some(CreditBlockData::default()),
                credit_pool: None,
                mnhf_signals: None,
                erased_mined: Vec::new(),
                evo_tip: Some(at.hash),
            };
            if let Some(block) = &block {
                check_commitments(block, &delta.mined_commitments).map_err(fault)?;
                let v24 = deployments
                    .try_active_after(chain.prev(id), Deployment::Versionbits(DeploymentPos::V24))
                    .map_err(|e| fault(e.to_string()))?;
                let connect_at = ConnectAt {
                    dip3: true,
                    v20,
                    eras: PoolEras {
                        v24,
                        withdrawals: buried(id, BuriedDeployment::Withdrawals),
                    },
                };
                // The window starts below DIP0003 while it is not full.
                let start = (height >= period).then(|| {
                    let full = window.len() == period as usize;
                    window.front().filter(|_| full).copied().unwrap_or_default()
                });
                let records = connect_records(block, connect_at, &pool, start.as_ref());
                delta.credit_data = records.data;
                delta.credit_pool = records.pool.map(Arc::new);
            }
            if let (Some(made), Some(block)) = (&delta.credit_pool, &block) {
                pool = (**made).clone().map_err(|e| fault(format!("the credit pool: {e:?}")))?;
                if let Some(row) = pools.remove(&at.hash)
                    && !is_encoding(&row, |out| pool.encode(out))
                {
                    return Err(fault("evodb's credit pool is not the blocks'".into()).into());
                }
                let row = mnhf
                    .process_block(block, id, false)
                    .map_err(|e| fault(format!("the hard-fork signals: {e:?}")))?
                    .row
                    .expect("V20 is active");
                let mn_rr = buried(id, BuriedDeployment::MnRr);
                match signals.remove(&at.hash).filter(|(legacy, _)| !(*legacy && mn_rr)) {
                    Some((_, theirs)) if *theirs != *encode_mnhf(&row) => {
                        let detail = "evodb's hard-fork signals are not the blocks'";
                        return Err(fault(detail.into()).into());
                    }
                    None if height == tip => {
                        return Err(fault("evodb has no hard-fork signals".into()).into());
                    }
                    _ => {}
                }
                delta.mnhf_signals = Some(row);
            }
            if window.len() == period as usize {
                window.pop_front();
            }
            window.push_back(delta.credit_data.unwrap_or_default());
            if let Some(block) = block.as_ref().filter(|_| height == tip) {
                check_root(block, &list).map_err(fault)?;
            }
            let rows = codec.rows(&delta).map_err(|e| fault(e.to_string()))?;
            for (kind, block, value) in &rows.by_hash {
                out.put(EvoCf::cf(*kind), kind.key(block).as_bytes(), value)?;
            }
            for (key, value) in rows.mined.iter().chain(&rows.index) {
                let (family, key) = split_mined_key(key);
                out.put(family.cf(), key, value)?;
            }
        }
        let left = [
            ("masternode list diffs", diffs.len()),
            ("credit pools", pools.len()),
            ("mined commitments", mined.len()),
        ];
        if let Some((what, n)) = left.into_iter().find(|(_, n)| *n > 0) {
            let detail = format!("evodb has {n} {what} the best chain has no place for");
            return Err(ImportError::Inconsistent(detail).into());
        }
        Ok(())
    }
}

/// Whether `write` makes `row`.
fn is_encoding(row: &[u8], write: impl FnOnce(&mut Vec<u8>)) -> bool {
    let mut made = Vec::with_capacity(row.len());
    write(&mut made);
    made == row
}

/// The block at `at`, whole and with the transactions its header commits to.
fn read_block(at: &BestBlock, mut bytes: &[u8]) -> Result<FullBlock, String> {
    let block = decode_block(&mut bytes).map_err(|e| e.to_string())?.into_value();
    if !bytes.is_empty() || block.hash() != at.hash {
        return Err("the block file holds another block".into());
    }
    if block.merkle() != (block.header().raw().merkle_root(), false) {
        return Err("its transactions are not those of its merkle root".into());
    }
    Ok(block)
}

/// The list after a block, from its parent's and Core's `diff`, with the record of the change.
/// `theirs` is Core's own list after the block.
fn next_list(
    prev: &MnList,
    block: BlockHash,
    height: u32,
    mut diff: &[u8],
    theirs: Option<&[u8]>,
) -> Result<(MnListDiffRecord, MnList), String> {
    let decoded = decode_diff_d4(&mut diff).map_err(|e| format!("its list diff: {}", e.0))?;
    if !diff.is_empty() {
        return Err(format!("its list diff has {} trailing bytes", diff.len()));
    }
    let mut next = prev.clone();
    next.apply_diff(block, height as i32, &decoded)
        .map_err(|e| format!("its list diff does not apply: {}", e.core_message()))?;
    let mut record = MnListDiffRecord::build(prev, &next);
    if let Some(mut bytes) = theirs {
        let theirs = decode_list_s3(&mut bytes).map_err(|e| format!("its list: {}", e.0))?;
        let ids = |list: &MnList| {
            list.iter().map(|dmn| (dmn.pro_tx_hash, dmn.internal_id)).collect::<BTreeMap<_, _>>()
        };
        if !bytes.is_empty() || !next.is_equal(&theirs) || ids(&next) != ids(&theirs) {
            return Err("evodb's masternode list is not the one its diffs make".into());
        }
        // A masternode registered and spent in one block took an id, and is in no diff.
        if theirs.total_registered() > next.total_registered() {
            record.total_registered_after = theirs.total_registered();
            next = prev.clone();
            next.apply_record(block, &record).map_err(|e| e.core_message())?;
        }
    }
    Ok((record, next))
}

/// Whether the commitments `block` mines are `rows`.
fn check_commitments(block: &FullBlock, rows: &[MinedCommitmentRecord]) -> Result<(), String> {
    let mut mined = 0;
    for payload in block.txs().iter().filter_map(|tx| tx.payload()?.ok()) {
        let Some(commitment) = payload.commitment().filter(|c| !c.is_null()) else {
            continue;
        };
        mined += 1;
        if !rows.iter().any(|row| *row.commitment == *commitment) {
            return Err(format!(
                "evodb has no commitment for its quorum {} of type {}",
                commitment.quorum_hash(),
                commitment.llmq_type().to_base()
            ));
        }
    }
    if mined != rows.len() {
        return Err(format!("it mines {mined} commitments, and evodb has {}", rows.len()));
    }
    Ok(())
}

/// Whether `list` has the root the coinbase of its block commits to.
fn check_root(block: &FullBlock, list: &MnList) -> Result<(), String> {
    let payload = block.txs().first().and_then(|tx| tx.payload()?.ok());
    let Some(SpecialPayload::CoinbaseCommitment(cbtx)) = payload.map(|p| p.payload()) else {
        return Err("its coinbase commits to no masternode list".into());
    };
    let root = merkle_root_mn_list_full(list).map_err(|e| e.reject_reason().to_string())?;
    check_mn_list_root(cbtx, &root)
        .map_err(|_| "the masternode list has not the merkle root of its coinbase".into())
}
