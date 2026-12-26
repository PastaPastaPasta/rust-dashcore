// SPDX-License-Identifier: MIT

//! `scanblocks`' chain and filter index reads.

use std::collections::HashSet;

use dash_chain::{BlockId, ChainReader};
use dash_consensus::coins::BlockUndo;
use dash_primitives::BlockHash;
use dashd_indexes::{
    Ancestry, BlockRef as IndexBlock, FilterIndexReader as _, FilterQuery, FilterType,
    block_has_any,
};
use dashd_rpc::blockchain::{
    FilterScan, NodeChain as _, ScanBlock, ScanBounds, block_read_error, no_chainman,
    undo_read_error,
};
use dashd_rpc::protocol::RpcError;

use super::{ChainSlot, index_read_rpc};

impl FilterScan for ChainSlot {
    fn scan_bounds(&self, start: Option<i32>, stop: Option<i32>) -> Option<ScanBounds> {
        let chain = self.slot().as_ref()?.chain.clone();
        let bounds = chain.query(move |q| {
            let reader = q.chain.reader();
            let at = |height: i32| {
                let id = q.chain.ancestor_private(u32::try_from(height).ok()?)?;
                reader.entry(id).map(|e| ScanBlock {
                    height: e.height,
                    hash: e.hash,
                })
            };
            let (tip, _) = q.chain.private_tip()?;
            Some((at(start.unwrap_or(0)), at(stop.unwrap_or(i32::try_from(tip.height).ok()?))))
        });
        bounds.recv().ok().flatten()
    }

    fn scan_filters(
        &self,
        start: u32,
        end: ScanBlock,
        needles: &[Vec<u8>],
    ) -> Result<Vec<BlockHash>, String> {
        let Ok(index) = self.filter_index(FilterType::Basic.name()) else {
            return Ok(Vec::new());
        };
        let Some(reader) = self.slot().as_ref().map(|w| w.chain.reader().clone()) else {
            return Ok(Vec::new());
        };
        let tree = Tree(reader);
        let Some(end) = tree.block(&end.hash) else {
            return Ok(Vec::new());
        };
        let Some(filters) = index_read_rpc(index.filter_range(start, &end, &tree))? else {
            return Ok(Vec::new());
        };
        let mut query = FilterQuery::new();
        for needle in needles {
            query.push(needle);
        }
        let mut found = Vec::new();
        for (height, filter) in (start..).zip(filters) {
            if filter.match_any(&query).map_err(|e| e.to_string())? {
                found.extend(tree.ancestor(&end, height).map(|block| block.hash));
            }
        }
        Ok(found)
    }

    fn block_has_any(
        &self,
        block: &BlockHash,
        needles: &HashSet<Vec<u8>>,
    ) -> Result<bool, RpcError> {
        let chainman = self.chainman().ok_or_else(no_chainman)?;
        let (facts, block) = chainman.read_block(block).map_err(block_read_error)?;
        // The genesis block has no undo data.
        let undo = match facts.height {
            0 => BlockUndo::default(),
            _ => chainman.read_undo(&facts.hash).map_err(undo_read_error)?,
        };
        let spent = undo.txs.iter().flat_map(|tx| &tx.coins);
        Ok(block_has_any(
            block.txs().iter().map(|tx| tx.raw()),
            spent.map(|coin| coin.script_pubkey().as_slice()),
            |element| needles.contains(element),
        ))
    }
}

/// The block index's `GetAncestor`.
struct Tree(ChainReader);

impl Tree {
    fn block(&self, hash: &BlockHash) -> Option<IndexBlock> {
        self.entry(self.0.lookup(hash)?)
    }

    fn entry(&self, id: BlockId) -> Option<IndexBlock> {
        self.0.entry(id).map(|e| IndexBlock {
            id,
            hash: e.hash,
            height: e.height,
        })
    }
}

impl Ancestry for Tree {
    fn ancestor(&self, block: &IndexBlock, height: u32) -> Option<IndexBlock> {
        self.entry(self.0.ancestor(block.id, height)?)
    }
}

#[cfg(test)]
mod tests;
