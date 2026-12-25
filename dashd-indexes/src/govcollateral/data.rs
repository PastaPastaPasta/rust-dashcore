// SPDX-License-Identifier: MIT

//! The collateral index's data object: one keyed row per collateral of a block above genesis,
//! deleted when the block is rewound.

use std::marker::PhantomData;

use dash_chain::{BlockRef, Needs};
use dash_consensus::Block;
use dash_consensus::tx::MAX_DIP0001_BLOCK_SIZE;
use dash_governance::collateral::CollateralInfo;
use dashd_chainstate::subscriber::{
    BlockRows, CfRange, ConnectedBlock, DisconnectedBlock, DurableBelow, Row, RowSchema, StateRead,
    SubscriberData, SubscriberError,
};
use dashd_store::KvEngine;

use super::{COLLATERAL, GOVCOLLATERAL_ROWS, NAME, codec};

/// Core's `GovCollateralIndex` as a subscriber's data object. It keeps no state beyond its rows.
pub struct GovCollateralData<E> {
    engine: PhantomData<fn() -> E>,
}

impl<E> GovCollateralData<E> {
    pub fn new() -> Self {
        Self {
            engine: PhantomData,
        }
    }
}

impl<E> Default for GovCollateralData<E> {
    fn default() -> Self {
        Self::new()
    }
}

/// The block's collaterals by transaction ID; none of genesis, whose outputs cannot be spent.
// Core: v24.1.0-rc.3 src/index/govcollateralindex.cpp:21-34, :93-94
fn collaterals(
    b: &BlockRef,
    data: Option<&Block>,
) -> Result<Vec<(Vec<u8>, CollateralInfo)>, SubscriberError> {
    if b.height == 0 {
        return Ok(Vec::new());
    }
    let block =
        data.ok_or_else(|| SubscriberError::Data(format!("{NAME}: no block data for {}", b.hash)))?;
    let rows = block.txs().iter().filter_map(|tx| {
        let info = CollateralInfo::indexed(tx, *b.hash.as_bytes())?;
        Some((tx.txid().as_bytes().to_vec(), info))
    });
    Ok(rows.collect())
}

/// What takes back the block's rows. One without data keeps them: they count only while it is on
/// V's chain.
// Core: v24.1.0-rc.3 src/index/govcollateralindex.cpp:120-130
fn deletes(b: &BlockRef, data: Option<&Block>) -> Result<Vec<Row>, SubscriberError> {
    if data.is_none() {
        return Ok(Vec::new());
    }
    Ok(collaterals(b, data)?.into_iter().map(|(k, _)| Row::Delete(COLLATERAL, k)).collect())
}

impl<E: KvEngine + 'static> SubscriberData for GovCollateralData<E> {
    type E = E;
    type State = ();

    fn name(&self) -> &'static str {
        NAME
    }

    fn needs(&self) -> Needs {
        Needs {
            block: true,
            undo: false,
        }
    }

    // Core: v24.1.0-rc.3 src/index/govcollateralindex.cpp:120-123
    fn rewind_needs(&self, has_data: bool) -> Needs {
        Needs {
            block: has_data,
            undo: false,
        }
    }

    fn start_height(&self) -> u32 {
        0
    }

    fn schema(&self) -> &'static RowSchema {
        &GOVCOLLATERAL_ROWS
    }

    fn initial_state(&self) {}

    // Core: v24.1.0-rc.3 src/index/govcollateralindex.cpp:91-109
    fn connect(&self, b: &ConnectedBlock<'_>, _: &()) -> Result<(BlockRows, ()), SubscriberError> {
        let rows = collaterals(&b.block, b.data)?;
        let put = rows.into_iter().map(|(k, info)| Row::Put(COLLATERAL, k, codec::encode(&info)));
        Ok((
            BlockRows {
                rows: put.collect(),
                file: None,
            },
            (),
        ))
    }

    // Core: v24.1.0-rc.3 src/index/govcollateralindex.cpp:111-134
    fn stage_disconnected(
        &self,
        b: &DisconnectedBlock<'_>,
        _: &(),
        _: &DurableBelow<'_, E>,
    ) -> Result<(Vec<Row>, ()), SubscriberError> {
        Ok((deletes(&b.block, b.data)?, ()))
    }

    fn archive(&self, _: &[Row]) -> Vec<Row> {
        Vec::new()
    }

    fn encode_state(&self, _: &()) -> Vec<Row> {
        Vec::new()
    }

    fn decode_state(
        &self,
        _: &[StateRead],
        _: &DurableBelow<'_, E>,
    ) -> Result<(), SubscriberError> {
        Ok(())
    }

    fn height_ranges(&self, _: u32, _: u32) -> Vec<CfRange> {
        Vec::new()
    }

    /// A burn's row entry is shorter than its output, and a row's fixed part is less than twice
    /// the smallest transaction that has one.
    fn max_entry_bytes(&self) -> u64 {
        u64::from(MAX_DIP0001_BLOCK_SIZE) * 2
    }
}

#[cfg(test)]
mod tests {
    use dash_consensus::{BlockId, TxRef};
    use dash_governance::object::PROPOSAL_FEE;
    use dash_primitives::BlockHash;
    use dashd_store::MemoryEngine;

    use super::*;
    use crate::spentindex::fixture;

    fn at(height: u32) -> BlockRef {
        BlockRef {
            id: BlockId(height),
            hash: BlockHash::from([height as u8 + 0x40; 32]),
            height,
        }
    }

    fn burn(value: i64, hash: u8) -> TxRef {
        fixture::pay(value, &[&[0x6a, 32][..], &[hash; 32]].concat())
    }

    fn rows(b: BlockRef, block: Option<&Block>) -> Result<Vec<Row>, SubscriberError> {
        let b = ConnectedBlock {
            block: b,
            data: block,
            undo: None,
        };
        GovCollateralData::<MemoryEngine>::new().connect(&b, &()).map(|(rows, ())| {
            assert_eq!(rows.file, None);
            rows.rows
        })
    }

    #[test]
    fn a_block_puts_a_row_for_each_collateral() {
        let (paid, short) = (burn(PROPOSAL_FEE, 1), burn(PROPOSAL_FEE - 1, 2));
        let other = burn(3 * PROPOSAL_FEE, 3);
        let txs = vec![fixture::coinbase(7), paid.clone(), short, other.clone()];
        let block = fixture::block(txs);
        let info = |hash: u8, value| CollateralInfo {
            block_hash: *at(7).hash.as_bytes(),
            outputs_standard: true,
            burns: vec![([hash; 32], value)],
        };
        let key = |tx: &TxRef| tx.txid().as_bytes().to_vec();
        let put = rows(at(7), Some(&block)).unwrap();
        assert_eq!(
            put,
            [
                Row::Put(COLLATERAL, key(&paid), codec::encode(&info(1, PROPOSAL_FEE))),
                Row::Put(COLLATERAL, key(&other), codec::encode(&info(3, 3 * PROPOSAL_FEE))),
            ]
        );
        let d = GovCollateralData::<MemoryEngine>::new();
        assert!(put.iter().map(Row::bytes).sum::<u64>() <= d.max_entry_bytes());
    }

    #[test]
    fn genesis_has_no_rows_and_any_other_block_needs_its_data() {
        let block = fixture::block(vec![burn(PROPOSAL_FEE, 1)]);
        assert_eq!(rows(at(0), Some(&block)).unwrap(), []);
        assert_eq!(rows(at(0), None).unwrap(), []);
        assert!(matches!(rows(at(1), None), Err(SubscriberError::Data(_))));
        assert_eq!(rows(at(1), Some(&block)).unwrap().len(), 1);
    }

    #[test]
    fn a_rewind_deletes_a_block_s_rows_only_if_it_has_the_block() {
        let paid = burn(PROPOSAL_FEE, 1);
        let block = fixture::block(vec![fixture::coinbase(7), paid.clone()]);
        let key = paid.txid().as_bytes().to_vec();
        assert_eq!(deletes(&at(7), Some(&block)).unwrap(), [Row::Delete(COLLATERAL, key)]);
        assert_eq!(deletes(&at(7), None).unwrap(), []);
        let d = GovCollateralData::<MemoryEngine>::new();
        assert_eq!([true, false].map(|has| d.rewind_needs(has).block), [true, false]);
    }

    #[test]
    fn the_schema_is_one_keyed_column_family_with_no_state_and_a_prune_lock() {
        let d = GovCollateralData::<MemoryEngine>::new();
        assert_eq!(d.schema().keyed_cfs, [COLLATERAL]);
        assert!(d.schema().state_keys.is_empty() && !d.schema().inexact_only());
        assert!(d.allow_prune() && d.mandatory());
        assert_eq!((d.name(), d.start_height()), ("govcollateralindex", 0));
        assert_eq!(
            d.needs(),
            Needs {
                block: true,
                undo: false
            }
        );
    }
}
