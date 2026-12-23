use dash_consensus::TxRef;
use dash_consensus::primitives::TxHash;
use dashd_wallet_api::{Amount, BlockKey, IsMine, LedgerOps, TxAmounts, WalletError, WalletTx};

use crate::ops::Ops;
use crate::{Result, later};

impl LedgerOps for Ops<'_> {
    fn tx(&self, _txid: &TxHash) -> Option<WalletTx> {
        None
    }

    fn txs_ordered(&self, _f: &mut dyn FnMut(&WalletTx) -> bool) {}

    fn txs_newest_first(&self, _f: &mut dyn FnMut(&WalletTx) -> bool) {}

    fn tx_count(&self) -> usize {
        0
    }

    fn depth(&self, _tx: &WalletTx) -> i32 {
        0
    }

    fn blocks_to_maturity(&self, _tx: &WalletTx) -> i32 {
        0
    }

    fn conflicts(&self, _txid: &TxHash) -> Vec<TxHash> {
        Vec::new()
    }

    fn amounts(&self, _tx: &WalletTx, _filter: IsMine, _include_change: bool) -> TxAmounts {
        TxAmounts::default()
    }

    fn is_trusted(&self, _tx: &WalletTx) -> bool {
        false
    }

    fn credit(&self, _tx: &WalletTx, _filter: IsMine) -> Amount {
        0
    }

    fn debit(&self, _tx: &WalletTx, _filter: IsMine) -> Amount {
        0
    }

    fn is_from_me(&self, _tx: &WalletTx, _filter: IsMine) -> bool {
        false
    }

    fn can_abandon(&self, _txid: &TxHash) -> bool {
        false
    }

    fn abandon(&mut self, _txid: &TxHash) -> Result<()> {
        Err(WalletError::InvalidAddressOrKey("Transaction not eligible for abandonment".into()))
    }

    fn set_tx_value(&mut self, _txid: &TxHash, _key: &str, _value: &str) -> Result<()> {
        Err(WalletError::InvalidAddressOrKey("Invalid or non-wallet transaction id".into()))
    }

    fn import_pruned_funds(&mut self, _tx: TxRef, _block: BlockKey, _pos: u32) -> Result<()> {
        later("imported transactions", "5")
    }

    fn remove_txs(&mut self, _txids: &[TxHash]) -> Result<Vec<TxHash>> {
        Ok(Vec::new())
    }

    fn resubmit(&mut self, _relay: bool, _force: bool) -> Vec<TxHash> {
        Vec::new()
    }
}
