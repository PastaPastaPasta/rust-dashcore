use dash_consensus::primitives::OutPoint;
use dashd_wallet_api::{Amount, AutoBackup, CoinJoinOps, Wallet as _, WalletKind};

use crate::ops::Ops;
use crate::{Result, later};

impl CoinJoinOps for Ops<'_> {
    fn coinjoin_salt(&self) -> [u8; 32] {
        [0; 32]
    }

    fn set_coinjoin_salt(&mut self, _salt: [u8; 32]) -> Result<()> {
        later("a CoinJoin salt", "WL6")
    }

    fn coinjoin_rounds(&self, _outpoint: &OutPoint) -> i32 {
        0
    }

    fn is_fully_mixed(&self, _outpoint: &OutPoint) -> bool {
        false
    }

    fn anonymizable_balance(&self, _skip_denominated: bool, _skip_unconfirmed: bool) -> Amount {
        0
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
