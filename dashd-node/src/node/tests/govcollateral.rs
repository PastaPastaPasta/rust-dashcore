//! The governance collateral index an in-process regtest node starts at Step 8.

use std::sync::Arc;
use std::time::{Duration, Instant};

use dash_consensus::primitives::{OutPoint, Transaction, Tx, TxIn, TxOut, TxRef, TxType};
use dash_governance::collateral::CollateralInfo;
use dashd_indexes::govcollateral::{GOVCOLLATERAL_DB, StoredGovCollateral};
use dashd_indexes::{GovCollateralReader as _, IndexStatus};
use dashd_store::RocksEngine;

use super::mining::{accept, matured, mine};
use super::txindex::{indexed_at, started};
use super::*;
use crate::indexes::{GovCollateralHandle, govcollateral_dir};

const FEE: i64 = 100_000_000;

pub(super) fn index(node: &Node) -> GovCollateralHandle {
    node.steps.indexes().and_then(|i| i.govcollateral()).expect("the collateral index runs")
}

pub(super) fn wait_indexed(node: &Node, height: u32) {
    let index = index(node);
    let end = Instant::now() + Duration::from_secs(120);
    while !indexed_at(&index, height) {
        assert!(Instant::now() < end, "{:?}, not synced at {height}", index.summary());
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// `(prev, value)` burning `amount` to `hash`, the rest less a fee to a key hash.
fn burn((prev, value): (OutPoint, i64), hash: [u8; 32], amount: i64) -> TxRef {
    let key_hash = [&[0x76, 0xa9, 20][..], &[5; 20], &[0x88, 0xac]].concat();
    let outputs = vec![
        TxOut::from_duffs(amount, [&[0x6a, 32][..], &hash].concat().into()),
        TxOut::from_duffs(value - amount - 1_000, key_hash.into()),
    ];
    let input = TxIn::new(prev, Vec::new().into(), u32::MAX);
    Arc::new(Tx::new(Transaction::new(2, TxType::Spend, vec![input], outputs, 0, vec![])))
}

/// The node's index finds two proposal fees mined in one block and not a smaller burn; a reorg
/// that leaves the transactions out takes them away, and the block that mines them again brings
/// them back. The stop stores its rows, and the next start without `-txindex` or governance still
/// runs the index; a reorg there, below the stored best block, deletes the row from the DB.
// Core: v24.1.0-rc.3 src/index/govcollateralindex.cpp:91-134, :167-172; src/init.cpp:2267-2274
#[test]
fn a_collateral_is_found_while_its_block_is_on_the_chain() {
    let dir = tempfile::tempdir().unwrap();
    let (node, table, coins) = matured(dir.path(), &["-txindex=0"]);
    let (paid, small) = (burn(coins[0], [7; 32], FEE), burn(coins[1], [8; 32], FEE - 1));
    let second = burn(coins[2], [9; 32], FEE + 1);
    accept(&node, &paid);
    accept(&node, &second);
    accept(&node, &small);
    let first = mine(&table, 1).remove(0);
    wait_indexed(&node, 105);
    let row_of = |block: &str, hash: u8, amount: i64| CollateralInfo {
        block_hash: *block.parse::<dash_primitives::BlockHash>().unwrap().as_bytes(),
        outputs_standard: true,
        burns: vec![([hash; 32], amount)],
    };
    let row = |block: &str| row_of(block, 7, FEE);
    let find = |node: &Node, tx: &TxRef| index(node).find_collateral(&tx.txid()).unwrap();
    assert_eq!(find(&node, &paid), Some(row(&first)));
    assert_eq!(find(&node, &second), Some(row_of(&first, 9, FEE + 1)));
    assert_eq!(find(&node, &small), None, "below the fee");

    let v = node.steps.chain().unwrap().handle().clone();
    v.invalidate_block(first.parse().unwrap()).recv().unwrap().unwrap();
    for _ in 0..2 {
        crate::chain::tests::rpc(&table, "generateblock", r#"["raw(51)", []]"#).unwrap();
    }
    wait_indexed(&node, 106);
    assert_eq!([&paid, &second].map(|tx| find(&node, tx)), [None, None], "the reorg left them out");
    let again = mine(&table, 1).remove(0);
    wait_indexed(&node, 107);
    assert_eq!(find(&node, &paid), Some(row(&again)));
    assert_eq!(find(&node, &second), Some(row_of(&again, 9, FEE + 1)));

    let path = govcollateral_dir(&dir.path().join("regtest"));
    let stored = |node: Node, tx: &TxRef| {
        let status = index(&node) as Arc<dyn IndexStatus>;
        let mut node = node;
        node.shutdown();
        drop(node);
        let db = RocksEngine::open_read_only(&path, &GOVCOLLATERAL_DB).unwrap().expect("the DB");
        StoredGovCollateral::read_only(Arc::new(db), status).find_collateral(&tx.txid()).unwrap()
    };
    drop((table, v));
    assert_eq!(stored(node, &paid), Some(row(&again)));

    let node = started(dir.path(), &["-txindex=0", "-disablegovernance"]);
    wait_indexed(&node, 107);
    assert_eq!(find(&node, &paid), Some(row(&again)));
    let table = command_table(&node, dir.path());
    let v = node.steps.chain().unwrap().handle().clone();
    v.invalidate_block(again.parse().unwrap()).recv().unwrap().unwrap();
    for _ in 0..2 {
        crate::chain::tests::rpc(&table, "generateblock", r#"["raw(51)", []]"#).unwrap();
    }
    wait_indexed(&node, 108);
    assert_eq!(find(&node, &paid), None);
    drop((table, v));
    assert_eq!(stored(node, &paid), None, "the stored row went with its block");
}
