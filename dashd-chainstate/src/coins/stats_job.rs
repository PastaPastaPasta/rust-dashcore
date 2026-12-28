//! `gettxoutsetinfo`'s scan of the coins database without an index (RP1a-1, DEC-594 #2): Core's
//! `ComputeUTXOStats` over `CoinsDB()` after `ForceFlushStateToDisk()`.
//!
//! V flushes and takes the snapshot in one class M turn, so no block connects between the two
//! (Core's flush and its `cs_main` read of the best block are two steps). A snapshot borrows its
//! engine, so it cannot leave V's turn: the scan's own thread holds the engine, takes the snapshot
//! and acknowledges it before V's turn ends, then walks it while V serves on.
//!
//! `dumptxoutset` (RP1b-1b) is the same scan with a [`CoinsDump`]: Core flushes, computes the
//! statistics and opens its cursor under one `cs_main`, so the file holds the coins the
//! statistics count. Here both walks read the one snapshot.

use std::io::Write;
use std::sync::Arc;

use dash_consensus::coins::stats::{CoinStatsHashType, UtxoSetScan, UtxoSetStats};
use dash_consensus::primitives::write_compact_size;
use dash_primitives::{BlockHash, TxHash};
use dash_types::Numeric as _;
use dashd_store::KvEngine;

use super::table::CoinsTable;
use crate::chain::reply::{ActorReply, ReplySender, reply, spawn_thread};
use crate::evo::section::{EvoSection, EvoSectionError, EvoSectionFacts, EvoSectionFailure};
use crate::flush::PruneHold;
use crate::store::{CoinsReadError, GuardedEngine, Meta};

/// A scan's result: the statistics, the block the coins are at (Core's `GetBestBlock()`) and the
/// column family's estimated size (`EstimateSize()`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CoinsStats {
    pub best_block: BlockHash,
    pub stats: UtxoSetStats,
    pub disk_size: u64,
    /// The evo section of a [`CoinsDump`]'s file.
    pub evo: Option<EvoSectionFacts>,
}

/// Why a scan has no result: Core's `ComputeUTXOStats` returning `false` ("Unable to read UTXO
/// set"), or the RPC's interruption point.
#[derive(Debug, thiserror::Error)]
pub enum CoinsStatsError {
    /// A read failed or a record does not decode; the latch has tripped.
    #[error(transparent)]
    Read(#[from] CoinsReadError),
    /// The coins have no best block, which a flushed chainstate always has.
    #[error("the coins have no best block")]
    NoBestBlock,
    /// The interruption point fired (shutdown).
    #[error("interrupted")]
    Interrupted,
    /// A [`CoinsDump`]'s file could not be written.
    #[error("writing the snapshot: {0}")]
    Write(#[from] std::io::Error),
    /// A [`CoinsDump`] has no evo section.
    #[error(transparent)]
    Evo(#[from] EvoSectionError),
    /// The scan's thread ended without a result.
    #[error("the scan's thread is gone")]
    Gone,
}

/// `dumptxoutset`'s file, which a scan writes from its snapshot once the statistics and the evo
/// section are done: Core's `SnapshotMetadata`, the coins in the cursor's order grouped by
/// transaction, then the evo section behind its marker.
// Core: v24.1 rpc/blockchain.cpp:3315-3477 CreateUTXOSnapshot; node/utxo_snapshot.h
pub struct CoinsDump {
    /// The file, open for writing; the scan's thread closes it before it sends the result.
    pub file: Box<dyn Write + Send>,
    /// The network's message start, which the file names.
    pub magic: [u8; 4],
    /// Runs on the scan's thread before the first byte is written, with the coins' best block:
    /// Core's `LOG_TIME_SECONDS` scope starts there.
    pub on_start: Box<dyn FnOnce(&BlockHash) + Send>,
    /// The evo section at the same block, made beside the statistics; V fills it in.
    section: Option<SectionReply>,
}

type SectionReply = ActorReply<Result<EvoSection, EvoSectionError>>;

impl CoinsDump {
    pub fn new(
        file: Box<dyn Write + Send>,
        magic: [u8; 4],
        on_start: Box<dyn FnOnce(&BlockHash) + Send>,
    ) -> Self {
        Self {
            file,
            magic,
            on_start,
            section: None,
        }
    }

    /// Where the dump's evo section is to be sent.
    pub(crate) fn expect_section(&mut self) -> ReplySender<Result<EvoSection, EvoSectionError>> {
        let (done, section) = reply();
        self.section = Some(section);
        done
    }
}

/// A scan running on its own thread, its snapshot taken.
pub struct CoinsStatsJob {
    result: ActorReply<Result<CoinsStats, CoinsStatsError>>,
    snapshot_epoch: Option<u64>,
    /// Keeps the block files a dump's evo section reads; V hands it to the section.
    pub(crate) prune_hold: Option<PruneHold>,
    /// The copy point's counter snapshot (CH5-5 §2.2), for `gettxoutsetinfo`'s reply.
    #[cfg(feature = "test-hooks")]
    live_copy: Option<dashd_store::livecopy::CopyPointSnapshot>,
}

impl CoinsStatsJob {
    /// The copy point's counter snapshot, if its flush ran the live-copy barrier.
    #[cfg(feature = "test-hooks")]
    pub fn live_copy(&self) -> Option<dashd_store::livecopy::CopyPointSnapshot> {
        self.live_copy.clone()
    }

    #[cfg(feature = "test-hooks")]
    pub(crate) fn set_live_copy(&mut self, s: Option<dashd_store::livecopy::CopyPointSnapshot>) {
        self.live_copy = s;
    }

    /// The engine epoch the scan's snapshot is at; `None` if its thread died before taking it.
    pub fn snapshot_epoch(&self) -> Option<u64> {
        self.snapshot_epoch
    }

    /// The scan's result, once it is done.
    ///
    /// # Errors
    ///
    /// [`CoinsStatsError`]; `Gone` too for a caller LO-9 bars from waiting.
    pub fn wait(self) -> Result<CoinsStats, CoinsStatsError> {
        self.result.recv().unwrap_or(Err(CoinsStatsError::Gone))
    }
}

/// Starts a scan of `db`'s coins with `hash_type`, returning once its snapshot is taken, then
/// writes `dump`'s file from the same snapshot. `interrupted` is Core's `rpc_interruption_point`,
/// checked at each coin of the statistics and every 5000th of the file. The thread drops its
/// snapshot, engine and file before it sends the result, so once `wait` returns it holds none
/// (shutdown's flushes and the engine's close follow the RPC worker's answer).
///
/// # Errors
///
/// The scan's thread could not be spawned.
pub(crate) fn start_coins_stats<E: KvEngine + 'static>(
    db: Arc<GuardedEngine<E>>,
    hash_type: CoinStatsHashType,
    interrupted: Arc<dyn Fn() -> bool + Send + Sync>,
    dump: Option<CoinsDump>,
) -> std::io::Result<CoinsStatsJob> {
    let (taken_tx, taken) = reply();
    let (result_tx, result) = reply();
    // Detached: `wait` reads its result. The thread never waits on V, so V may wait for the
    // snapshot (LO-9).
    let _detached = spawn_thread("coinstats", move || {
        let snap = db.snapshot();
        taken_tx.send(snap.epoch());
        let stats = scan(&db, &snap, hash_type, &*interrupted);
        let stats = match dump {
            Some(mut dump) => {
                // Waited for whatever the statistics gave: its thread holds the engine too.
                let section = dump.section.take().and_then(|section| section.recv().ok());
                stats.and_then(|stats| {
                    let section = section.ok_or(CoinsStatsError::Gone)??;
                    if section.base != stats.best_block {
                        let (section, coins) = (section.base, stats.best_block);
                        let why = format!("it is of block {section}, the coins of block {coins}");
                        let failure = EvoSectionFailure::InternalError;
                        return Err(EvoSectionError::Build {
                            failure,
                            why,
                        }
                        .into());
                    }
                    write_dump(&snap, &stats, dump, &section, &*interrupted)?;
                    Ok(CoinsStats {
                        evo: Some(section.facts),
                        ..stats
                    })
                })
            }
            None => stats,
        };
        drop(snap);
        drop(db);
        result_tx.send(stats);
    })?;
    // A thread that dies before its snapshot leaves `wait` its `Gone`.
    let snapshot_epoch = taken.recv().ok();
    Ok(CoinsStatsJob {
        result,
        snapshot_epoch,
        prune_hold: None,
        #[cfg(feature = "test-hooks")]
        live_copy: None,
    })
}

// Core: kernel/coinstats.cpp:116-154 at v24.0.0 ComputeUTXOStats, :156-158 (the best block's entry)
fn scan<E: KvEngine>(
    db: &GuardedEngine<E>,
    snap: &crate::store::GuardedSnapshot<'_, E>,
    hash_type: CoinStatsHashType,
    interrupted: &dyn Fn() -> bool,
) -> Result<CoinsStats, CoinsStatsError> {
    let best_block = Meta::read(snap)?.tip.ok_or(CoinsStatsError::NoBestBlock)?;
    let table = CoinsTable::default();
    let mut scan = UtxoSetScan::new(hash_type);
    for item in table.cursor(snap) {
        if interrupted() {
            return Err(CoinsStatsError::Interrupted);
        }
        let (key, coin) = item?;
        scan.push(&key.outpoint(), &coin.as_ref());
    }
    Ok(CoinsStats {
        best_block,
        stats: scan.finish(),
        disk_size: table.estimate_size(db)?,
        evo: None,
    })
}

/// `SNAPSHOT_MAGIC_BYTES`.
const SNAPSHOT_MAGIC: [u8; 5] = *b"utxo\xff";
/// `SnapshotMetadata::VERSION`.
const SNAPSHOT_VERSION: u16 = 2;
/// `EVO_SNAPSHOT_MARKER`: "DASHEVO".
const EVO_SNAPSHOT_MARKER: u64 = 0x004f_5645_4853_4144;

/// The file's metadata and coins, from the snapshot `stats` counted, then `section`.
// Core: v24.1 rpc/blockchain.cpp:3382-3459; node/utxo_snapshot.h SnapshotMetadata
fn write_dump<E: KvEngine>(
    snap: &crate::store::GuardedSnapshot<'_, E>,
    stats: &CoinsStats,
    dump: CoinsDump,
    section: &EvoSection,
    interrupted: &dyn Fn() -> bool,
) -> Result<(), CoinsStatsError> {
    let CoinsDump {
        file,
        magic,
        on_start,
        ..
    } = dump;
    on_start(&stats.best_block);
    let mut out = std::io::BufWriter::new(file);
    out.write_all(&SNAPSHOT_MAGIC)?;
    out.write_all(&SNAPSHOT_VERSION.to_le_bytes())?;
    out.write_all(&magic)?;
    out.write_all(&stats.best_block.to_lendian())?;
    // Core's `coins_count`, one a coin, is `nTransactionOutputs` without an index.
    out.write_all(&stats.stats.txouts.to_le_bytes())?;
    // The coins of one transaction, which the cursor gives together: its txid, their count, then
    // each output's index and coin.
    let mut group = CoinGroup::default();
    for (iter, item) in CoinsTable::default().cursor(snap).enumerate() {
        if iter % 5000 == 0 && interrupted() {
            return Err(CoinsStatsError::Interrupted);
        }
        let (key, coin) = item?;
        let outpoint = key.outpoint();
        if group.txid != Some(outpoint.txid()) {
            group.write(&mut out)?;
            group.txid = Some(outpoint.txid());
        }
        group.count += 1;
        write_compact_size(u64::from(outpoint.index()), &mut group.coins);
        coin.as_ref().write(&mut group.coins);
    }
    group.write(&mut out)?;
    out.write_all(&EVO_SNAPSHOT_MARKER.to_le_bytes())?;
    out.write_all(&section.bytes)?;
    out.flush()?;
    Ok(())
}

/// A transaction's coins, collected until the next one starts.
#[derive(Default)]
struct CoinGroup {
    txid: Option<TxHash>,
    count: u64,
    coins: Vec<u8>,
}

impl CoinGroup {
    /// Writes the group, if there is one, and empties it.
    fn write(&mut self, out: &mut impl Write) -> std::io::Result<()> {
        let Some(txid) = self.txid.take() else {
            return Ok(());
        };
        let mut head = txid.as_bytes().to_vec();
        write_compact_size(self.count, &mut head);
        out.write_all(&head)?;
        out.write_all(&self.coins)?;
        self.count = 0;
        self.coins.clear();
        Ok(())
    }
}
