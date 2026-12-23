//! Lock state and the gate every secret-reading path goes through.
//!
//! Always compiled: without the `encryption` feature an encrypted wallet is always locked.

use super::{Wallet, WalletType};
use crate::crypto::{CryptoError, LockState, SecretUse};

impl Wallet {
    /// Whether the wallet's secrets are encrypted, and how far they are unlocked.
    pub fn lock_state(&self) -> LockState {
        match &self.wallet_type {
            WalletType::Mnemonic {
                ..
            }
            | WalletType::Seed {
                ..
            }
            | WalletType::ExtendedPrivKey(_)
            | WalletType::ExternalSignable
            | WalletType::WatchOnly
            | WalletType::Seedless
            | WalletType::MnemonicWithPassphrase {
                ..
            } => LockState::Unencrypted,
            WalletType::Encrypted(encrypted) => encrypted.lock_state(),
        }
    }

    /// Checks that the wallet's secrets may be used for `use_`: always for an
    /// unencrypted or fully unlocked wallet; for CoinJoin and key-pool top-up only
    /// while unlocked for mixing; never while locked. Says nothing about whether
    /// the wallet holds secrets at all.
    pub fn require(&self, use_: SecretUse) -> Result<(), CryptoError> {
        self.lock_state().require(use_)
    }
}
