// SPDX-License-Identifier: MIT

use std::collections::HashSet;
use std::sync::Arc;

use dash_consensus::{Block, decode_tx};
use dash_primitives::{BlockHash, Transaction};
use dashd_indexes::testing::MemFilterIndex;
use dashd_indexes::{BlockFilter, FilterHeader};
use dashd_rpc::blockchain::{BlockReadError, FilterScan as _, ScanBlock, block_read_error};

use super::super::tests::chain_with_branch;
use super::super::tests::index_store_errors::filter_handle;
use super::ChainSlot;

fn at(blocks: &[Arc<Block>], height: usize) -> ScanBlock {
    ScanBlock {
        height: height as u32,
        hash: blocks[height].hash(),
    }
}

/// A transaction whose one output pays `script`.
fn paying(script: &[u8]) -> Transaction {
    let mut raw = [&1i32.to_le_bytes()[..], &[1], &[0; 32], &[0xff; 4], &[0], &[0xff; 4]].concat();
    raw.push(1);
    raw.extend(0i64.to_le_bytes());
    raw.push(script.len() as u8);
    raw.extend(script);
    raw.extend(0u32.to_le_bytes());
    decode_tx(&mut raw.as_slice()).expect("a transaction").value().raw().clone()
}

/// An index of `blocks`, each filter holding `0x51` and the block's own position.
fn index(blocks: &[Arc<Block>]) -> MemFilterIndex {
    let mut index = MemFilterIndex::default();
    for (i, block) in blocks.iter().enumerate() {
        let txs = [paying(&[0x51]), paying(&[1, i as u8])];
        let filter = BlockFilter::build(&block.hash(), &txs, |_| Ok::<Vec<u8>, ()>(Vec::new()));
        index.entries.insert(block.hash(), (filter.unwrap(), FilterHeader::default()));
    }
    index
}

#[test]
fn a_scan_walks_the_active_chain_and_matches_the_index_filters() {
    let (mut v, writer, active, _) = chain_with_branch();
    let (handle, _host) = filter_handle(Arc::new(index(&active[..5])));
    let slot = ChainSlot::default();
    assert!(slot.scan_bounds(None, None).is_none(), "no chain yet");
    slot.attach(&writer.chain, &writer.signals, writer.files.clone(), None, None);
    slot.attach_indexes(None, Some(handle), None);
    let on = |height| at(&active, height);

    assert_eq!(slot.scan_bounds(None, None), Some((Some(on(0)), Some(on(5)))));
    assert_eq!(slot.scan_bounds(Some(2), Some(4)), Some((Some(on(2)), Some(on(4)))));
    assert_eq!(slot.scan_bounds(Some(-1), Some(6)), Some((None, None)));

    let scan = |start, end, needles: &[&[u8]]| {
        let needles: Vec<Vec<u8>> = needles.iter().map(|n| n.to_vec()).collect();
        slot.scan_filters(start, end, &needles).unwrap()
    };
    let hashes = |heights: &[usize]| heights.iter().map(|h| on(*h).hash).collect::<Vec<_>>();
    assert_eq!(scan(1, on(4), &[&[0x51]]), hashes(&[1, 2, 3, 4]));
    assert_eq!(scan(0, on(4), &[&[1, 3], &[1, 0], &[1, 9]]), hashes(&[0, 3]));
    assert!(scan(0, on(4), &[]).is_empty());
    // Block 5 is not in the index, so its range has no answer.
    assert!(scan(0, on(5), &[&[0x51]]).is_empty());

    // Genesis is read without undo data, which it has none of.
    let script = active[0].txs()[0].outputs()[0].script_pubkey().as_bytes().to_vec();
    let has = |needle: Vec<u8>| slot.block_has_any(&on(0).hash, &HashSet::from([needle]));
    assert_eq!(has(script), Ok(true));
    assert_eq!(has(vec![0x51, 0x52]), Ok(false));
    let unknown = slot.block_has_any(&BlockHash::from([7; 32]), &HashSet::new());
    assert_eq!(unknown, Err(block_read_error(BlockReadError::NotFound)));

    drop((slot, writer));
    assert!(v.stop().is_some_and(|exit| exit.fatal.is_none()));
}
