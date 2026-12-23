use dash_consensus::TxRef;
use dash_consensus::primitives::OutPoint;
use dashd_wallet_api::{Balances, Coin, CoinFilter, CoinOps};

use crate::ops::Ops;
use crate::{Result, later};

impl CoinOps for Ops<'_> {
    fn balances(&self, _min_depth: i32, _avoid_reuse: bool, _add_locked: bool) -> Balances {
        Balances::default()
    }

    fn available_coins(&self, _filter: &CoinFilter) -> Vec<Coin> {
        Vec::new()
    }

    fn txo(&self, _outpoint: &OutPoint) -> Option<Coin> {
        None
    }

    fn is_spent(&self, outpoint: &OutPoint) -> bool {
        self.state.is_spent(outpoint)
    }

    fn unspent_outpoints(&self, f: &mut dyn FnMut(&TxRef, u32)) {
        let ledger = self.state.ledger();
        for outpoint in ledger.utxos() {
            if let Some(entry) = ledger.get(&outpoint.txid()) {
                f(&entry.tx.tx, outpoint.index());
            }
        }
    }

    fn lock_coin(&mut self, _outpoint: &OutPoint, _persist: bool) -> Result<bool> {
        later("locked coins", "5")
    }

    fn unlock_coin(&mut self, _outpoint: &OutPoint, _persist: bool) -> Result<bool> {
        Ok(false)
    }

    fn unlock_all_coins(&mut self) -> Result<()> {
        Ok(())
    }

    fn locked_coins(&self) -> Vec<OutPoint> {
        Vec::new()
    }

    fn is_locked_coin(&self, _outpoint: &OutPoint) -> bool {
        false
    }
}
