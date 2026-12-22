use dash_consensus::TxRef;
use dash_consensus::primitives::TxHash;
use dash_consensus::tx::COINBASE_MATURITY;
use dashd_wallet_api::{Amount, BlockKey, IsMine, LedgerOps, TxAmounts, WalletTx};

use crate::ops::Ops;
use crate::{Result, later};

impl LedgerOps for Ops<'_> {
    fn tx(&self, txid: &TxHash) -> Option<WalletTx> {
        self.state.ledger().get(txid).map(|entry| entry.tx.clone())
    }

    fn txs_ordered(&self, f: &mut dyn FnMut(&WalletTx) -> bool) {
        self.state.ledger().ordered().all(|entry| f(&entry.tx));
    }

    fn txs_newest_first(&self, f: &mut dyn FnMut(&WalletTx) -> bool) {
        self.state.ledger().ordered().rev().all(|entry| f(&entry.tx));
    }

    fn tx_count(&self) -> usize {
        self.state.ledger().len()
    }

    fn depth(&self, tx: &WalletTx) -> i32 {
        self.state.depth(&tx.state)
    }

    fn blocks_to_maturity(&self, tx: &WalletTx) -> i32 {
        match tx.tx.is_coinbase() {
            true => (COINBASE_MATURITY as i32 + 1 - self.state.depth(&tx.state)).max(0),
            false => 0,
        }
    }

    fn conflicts(&self, txid: &TxHash) -> Vec<TxHash> {
        self.state.ledger().conflicts(txid).into_iter().collect()
    }

    fn amounts(&self, _tx: &WalletTx, _filter: IsMine, _include_change: bool) -> TxAmounts {
        TxAmounts::default()
    }

    fn is_trusted(&self, _tx: &WalletTx) -> bool {
        false
    }

    fn credit(&self, tx: &WalletTx, filter: IsMine) -> Amount {
        if self.blocks_to_maturity(tx) > 0 {
            return 0;
        }
        let own = tx.tx.outputs().iter().filter(|output| {
            self.state.is_mine(output.script_pubkey().as_bytes()).intersects(filter)
        });
        own.map(|output| output.value()).sum()
    }

    fn debit(&self, tx: &WalletTx, filter: IsMine) -> Amount {
        self.state.debit(&tx.tx, filter)
    }

    fn is_from_me(&self, tx: &WalletTx, filter: IsMine) -> bool {
        self.debit(tx, filter) > 0
    }

    fn can_abandon(&self, txid: &TxHash) -> bool {
        self.state.can_abandon(txid)
    }

    fn abandon(&mut self, txid: &TxHash) -> Result<()> {
        self.state.abandon(txid)
    }

    fn set_tx_value(&mut self, txid: &TxHash, key: &str, value: &str) -> Result<()> {
        self.state.set_tx_value(txid, key, value)
    }

    fn import_pruned_funds(&mut self, _tx: TxRef, _block: BlockKey, _pos: u32) -> Result<()> {
        later("imported transactions", "5")
    }

    fn remove_txs(&mut self, _txids: &[TxHash]) -> Result<Vec<TxHash>> {
        later("the removal of transactions", "5")
    }

    fn resubmit(&mut self, relay: bool, force: bool) -> Vec<TxHash> {
        self.state.resubmit(relay, force)
    }
}
