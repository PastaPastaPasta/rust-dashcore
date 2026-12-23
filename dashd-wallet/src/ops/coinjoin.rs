use dash_consensus::primitives::OutPoint;
use dashd_wallet_api::{Amount, AutoBackup, CoinJoinOps, Wallet as _, WalletKind};

use crate::Result;
use crate::ops::Ops;

impl CoinJoinOps for Ops<'_> {
    fn coinjoin_salt(&self) -> [u8; 32] {
        self.state.coinjoin_salt()
    }

    fn set_coinjoin_salt(&mut self, salt: [u8; 32]) -> Result<()> {
        self.state.write(|state| state.set_coinjoin_salt(salt))
    }

    fn coinjoin_rounds(&self, outpoint: &OutPoint) -> i32 {
        self.state.coinjoin_rounds(outpoint)
    }

    fn is_fully_mixed(&self, outpoint: &OutPoint) -> bool {
        self.state.is_fully_mixed(outpoint)
    }

    fn anonymizable_balance(&self, skip_denominated: bool, skip_unconfirmed: bool) -> Amount {
        self.state.anonymizable_balance(skip_denominated, skip_unconfirmed)
    }

    fn keys_left_since_backup(&self) -> i64 {
        0
    }

    fn clear_keys_left(&mut self) -> Result<()> {
        Ok(())
    }

    fn auto_backup_state(&self) -> AutoBackup {
        match self.wallet.kind() {
            WalletKind::Descriptor => AutoBackup::NotNeeded,
            WalletKind::Legacy => AutoBackup::Off,
        }
    }
}
