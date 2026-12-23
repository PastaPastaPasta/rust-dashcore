//! What the ledger does to the wallet's coins besides counting them. WL2a slice 5 fills these in.

use dash_consensus::TxRef;
use dash_consensus::primitives::{OutPoint, TxHash};

use crate::Result;
use crate::state::WalletState;

impl WalletState {
    /// With `avoid_reuse`, marks the scripts that the inputs were paid to as used.
    // Core: wallet/wallet.cpp:1094-1104
    pub fn mark_reused(&mut self, _tx: &TxRef) -> Result<()> {
        Ok(())
    }

    /// A coin that is spent is no longer locked.
    // Core: wallet/wallet.cpp:816-826
    pub fn unlock_spent(&mut self, _outpoint: &OutPoint) -> Result<()> {
        Ok(())
    }

    /// Locks those of the wallet's outputs that are a masternode's collateral.
    // Core: wallet/wallet.cpp:2944
    pub fn lock_collaterals(&mut self, _outputs: &[OutPoint]) -> Result<()> {
        Ok(())
    }

    /// Locks the outputs of a new transaction that are under the dust threshold.
    // Core: wallet/wallet.cpp:2976
    pub fn lock_dust_of(&mut self, _txid: &TxHash) -> Result<()> {
        Ok(())
    }

    /// Locks those of `outputs`, which are unspent again, that are a masternode's collateral or
    /// under the dust threshold.
    // Core: wallet/wallet.cpp:1268-1278
    pub fn lock_restored(&mut self, outputs: &[OutPoint]) -> Result<()> {
        self.lock_collaterals(outputs)
    }
}
