//! The fast import of a Dash Core data directory (CH6b; A1 §2.10): Core's block index, evo state
//! and coins transcoded into an empty chainstate, not rebuilt from the block files as `-importcoredatadir`
//! does, and checked against what the source node itself reported.
//!
//! `-importmode=fast` stays refused until an import that stops or crashes at any point is tested
//! to start over.

use std::fmt;
use std::path::Path;

use dash_consensus::coins::stats::UtxoSetStats;
use dash_consensus::primitives::BlockHash;
use dash_coreimport::block_tree::{BlockTreeRow, CoreBlockTree};
use dash_coreimport::blockfiles::places::{BlockReader, Place, check_places};
use dash_coreimport::chainstate::CoreChainstate;
use dash_coreimport::evo_rows::{CoreEvoDb, EvoRow};
use dash_coreimport::source_report::{CoinTotals, SourceReport};
use dash_params::ChainSetup;
use dashd_chainstate::evo::EvoCodec;
use dashd_chainstate::import::{
    ChainstateImport, CheckedImport, EvoSource, ImportError, StoredBlock,
};
use dashd_chainstate::store::GuardedEngine;
use dashd_store::KvEngine;

/// Why a fast import stopped. The destination is unfinished, and the next start empties it.
#[derive(Debug)]
pub enum FastImportError {
    /// The source does not read, or its report does not describe what was read.
    Source(dash_coreimport::Error),
    Import(ImportError),
}

impl fmt::Display for FastImportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Source(e) => e.fmt(f),
            Self::Import(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for FastImportError {}

impl From<dash_coreimport::Error> for FastImportError {
    fn from(e: dash_coreimport::Error) -> Self {
        Self::Source(e)
    }
}

impl From<ImportError> for FastImportError {
    fn from(e: ImportError) -> Self {
        Self::Import(e)
    }
}

/// Transcodes the block index, the evo state and the coins of the stopped Core node whose network
/// directory is `source` into `db`, an empty chainstate of the chain `params` describe, whose
/// lists `codec` writes. It checks the coins against `report`, and that `blocks` holds the block
/// files the index names. The caller commits the result.
pub fn transcode<'a, E: KvEngine>(
    source: &Path,
    blocks: &Path,
    report: &SourceReport,
    params: &'a ChainSetup,
    codec: EvoCodec,
    db: &'a GuardedEngine<E>,
) -> Result<CheckedImport<'a, E>, FastImportError> {
    refuse_snapshot(source)?;
    let chainstate = CoreChainstate::open(&source.join("chainstate"))?;
    // Before the long part: a report collected too early is the likely mistake.
    report.check_tip(chainstate.best_block())?;
    let evodb = CoreEvoDb::open(&source.join("evodb"))?;
    if evodb.best_block() != chainstate.best_block() {
        return Err(dash_coreimport::Error::Inconsistent(
            "evodb and the chainstate are at different blocks: start and stop the source node \
             again"
                .into(),
        )
        .into());
    }
    let tree = CoreBlockTree::open(&source.join("blocks/index"))?;
    let mut rows = tree.rows()?;
    let mut evo_rows = evodb.rows()?;
    let mut coins = chainstate.coins()?;
    let mut import = ChainstateImport::begin(db)?;
    while let Some(row) = rows.next_row()? {
        match row {
            BlockTreeRow::Block {
                hash,
                record,
            } => import.put_block(&BlockHash::from(hash), record)?,
            BlockTreeRow::File {
                number,
                info,
            } => import.put_file(number, info)?,
            BlockTreeRow::LastFile(number) => import.set_last_file(number),
        }
    }
    let stored = import.stored().into_iter().map(|b| Place {
        file: b.file,
        data_pos: b.data_pos,
        undo_pos: b.undo_pos,
        merkle: b.merkle,
    });
    check_places(blocks, params.message_start, &mut stored.collect::<Vec<_>>())?;
    let genesis = BlockHash::from(*params.consensus.hash_genesis_block.as_bytes());
    let tip = BlockHash::from(*chainstate.best_block());
    let mut import = import.evo(&tip, &genesis, params, codec)?;
    while let Some(row) = evo_rows.next_row()? {
        match row {
            EvoRow::ListDiff {
                block,
                value,
            } => import.put_list_diff(block.into(), value),
            // Read when the import reaches its block.
            EvoRow::ListSnapshot {
                ..
            } => {}
            EvoRow::Mined {
                llmq_type,
                quorum,
                value,
            } => import.put_mined(llmq_type, quorum, value)?,
            EvoRow::MinedAt {
                llmq_type,
                index,
                mined_height,
                base_height,
            } => import.put_mined_at(llmq_type, index, mined_height, base_height),
            EvoRow::QuorumSnapshot {
                key,
                value,
            } => import.put_quorum_snapshot(key, value),
            EvoRow::CreditPool {
                block,
                value,
            } => import.put_credit_pool(block.into(), value),
            EvoRow::Signals {
                block,
                legacy,
                value,
            } => import.put_signals(block.into(), legacy, value),
        }
    }
    let mut import = import.finish(&mut SourceNode {
        evodb: &evodb,
        blocks: BlockReader::new(blocks, params.message_start),
    })?;
    while let Some((key, value)) = coins.next_coin()? {
        import.put_coin(key, value)?;
    }
    let checked = import.finish();
    report.check_coins(&totals(&checked))?;
    Ok(checked)
}

/// What the evo state is made from besides the evo database's rows.
struct SourceNode<'a> {
    evodb: &'a CoreEvoDb,
    blocks: BlockReader<'a>,
}

impl EvoSource for SourceNode<'_> {
    type Error = FastImportError;

    fn list_snapshot(&mut self, block: &BlockHash) -> Result<Option<Vec<u8>>, FastImportError> {
        Ok(self.evodb.list_snapshot(block.as_bytes())?)
    }

    fn block(&mut self, place: &StoredBlock) -> Result<Vec<u8>, FastImportError> {
        Ok(self.blocks.read(place.file, place.data_pos)?)
    }
}

/// A node that loaded a UTXO snapshot has two chainstates until it has checked the snapshot's, and
/// `chainstate` is then the one behind.
// Core: node/utxo_snapshot.h SNAPSHOT_CHAINSTATE_SUFFIX at v24.0.7
fn refuse_snapshot(source: &Path) -> Result<(), dash_coreimport::Error> {
    let path = source.join("chainstate_snapshot");
    match std::fs::symlink_metadata(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(dash_coreimport::Error::Io {
            path,
            source,
        }),
        Ok(_) => Err(dash_coreimport::Error::Inconsistent(
            "Dash Core is still checking a loaded UTXO snapshot (chainstate_snapshot)".into(),
        )),
    }
}

fn totals<E: KvEngine>(import: &CheckedImport<'_, E>) -> CoinTotals {
    let UtxoSetStats {
        transactions,
        txouts,
        bogosize,
        total_amount,
        hash,
    } = *import.stats();
    CoinTotals {
        height: import.height(),
        best_block: *import.tip().as_bytes(),
        txouts,
        bogosize,
        transactions: Some(transactions),
        // An overflow is no amount a report holds.
        total_amount: total_amount.unwrap_or(-1),
        muhash: hash.expect("the import's scan hashes"),
    }
}
