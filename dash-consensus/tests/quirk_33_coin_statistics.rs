//! Quirk 33, the oddities of Core's coin statistics (`coins.cpp:72`,
//! `index/coinstatsindex.cpp:205-210`), by hand. Core's own hashes of whole sets are in
//! `utxo_hash_vectors.rs`, and its per-block amounts in `dash-conformance`'s `coin_stats_goldens`.

use std::sync::Arc;

use dash_consensus::coins::stats::CoinStatsAccumulator;
use dash_consensus::coins::{BlockUndo, CoinRef, MuHash3072, TxUndo};
use dash_consensus::params::genesis_block;
use dash_consensus::primitives::{Header, OutPoint};
use dash_consensus::{Block, Tx, TxRef};
use dash_params::{ChainParamsBuilder, Network, Release};
use dash_primitives::{Transaction, TxHash, TxIn, TxOut, TxType};

const TRUE: &[u8] = &[0x51];
const RETURN: &[u8] = &[0x6a];

fn out(value: i64, script: &[u8]) -> TxOut {
    TxOut::from_duffs(value, script.to_vec().into())
}

fn tx(version: i16, tx_type: u16, inputs: Vec<TxIn>, outputs: Vec<TxOut>) -> TxRef {
    Arc::new(Tx::new(Transaction::new(version, TxType::new(tx_type), inputs, outputs, 0, vec![])))
}

#[test]
fn quirk_33_unspendable_outputs_and_unclaimed_rewards() {
    // An unspendable output is no coin. A block that creates more than it spends and mints, as an
    // asset unlock's does, has a negative unclaimed reward.
    let coinbase = tx(
        1,
        0,
        vec![TxIn::new(OutPoint::new(TxHash::from([0; 32]), u32::MAX), vec![1, 1].into(), 0)],
        vec![out(60, TRUE), out(40, RETURN)],
    );
    let unlock = tx(3, 9, vec![], vec![out(25, TRUE)]);
    let mut set = MuHash3072::new();
    for (tx, value, is_coinbase) in [(&coinbase, 60, true), (&unlock, 25, false)] {
        let coin = out(value, TRUE);
        let coin = CoinRef::from_output(&coin, 1, is_coinbase);
        set.insert_coin(&OutPoint::new(tx.txid(), 0), &coin);
    }
    let regtest = ChainParamsBuilder::new(Network::Regtest, Release::V24_0).build().unwrap();
    let header = Header::new(genesis_block(&regtest).header());
    let block = Block::new(header, vec![coinbase, unlock]);
    let undo = BlockUndo {
        txs: vec![TxUndo::default()],
    };
    let mut stats = CoinStatsAccumulator::new();
    stats.append_block(1, &block, &undo, 100).expect("the block's own undo");
    let totals = stats.totals();
    assert_eq!((totals.transaction_output_count, totals.total_amount), (2, 85));
    assert_eq!(totals.total_unspendables_scripts, 40);
    assert_eq!(totals.total_unspendables_unclaimed_rewards, -25);
    assert_eq!(stats.finalize(), set.finalize());
}
