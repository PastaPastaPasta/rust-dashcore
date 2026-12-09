//! The wallets' checkpoints against the chain restored at open: a wallet whose checkpoint left
//! the active chain rewinds to the first block of its locator still on it.

use std::sync::atomic::{AtomicBool, Ordering};

use dash_chain::AncestryError;
use dash_primitives::BlockHash;
use dashcore::prelude::CoreBlockHeight;
use key_wallet_manager::{RewindKind, WalletInterface};
use tokio::sync::RwLock;

use super::{ChainGen, PinnedChain};
use crate::client::SpvFailStop;
use crate::error::{SpvError, SyncError};

/// One client's open check of its wallets' locators. It logs a wallet without a locator once
/// per instance, so the client keeps one instance for its life: an instance built per call
/// logs on every open, and the filters manager reads [`Self::placed`] from the same instance.
#[derive(Default)]
pub(crate) struct WalletOpenCheck {
    /// A wallet without a locator has been logged, once per client.
    unlocated_logged: AtomicBool,
    /// The generation of the pin the client's last open check placed the wallets on: set as the
    /// check begins, before any wallet is read, at every open, and by the filters manager mid-run.
    pub(crate) placed: parking_lot::Mutex<Option<ChainGen>>,
}

impl WalletOpenCheck {
    /// Places every wallet's locator on `pin`'s active chain, then rewinds each wallet whose
    /// locator's first entry is off it, with one [`RewindKind::Open`] call, to the first entry
    /// on it, or to the chain's anchor when none is. A wallet whose first entry is on it is
    /// left alone, and a wallet without a locator resumes as it is.
    ///
    /// A failed chain read trips `fail` and returns the error before any wallet is rewound; a
    /// failed rewind trips it too.
    pub(crate) async fn rewind_wallets_to_chain<W: WalletInterface>(
        &self,
        pin: &PinnedChain,
        wallet: &RwLock<W>,
        fail: &SpvFailStop,
    ) -> Result<(), SpvError> {
        self.rewind_wallets_placed(pin, wallet, fail, |_, _| true).await
    }

    /// [`Self::rewind_wallets_to_chain`] for the wallets `place` takes only.
    pub(crate) async fn rewind_wallets_placed<W: WalletInterface>(
        &self,
        pin: &PinnedChain,
        wallet: &RwLock<W>,
        fail: &SpvFailStop,
        mut place: impl FnMut(&W, &key_wallet_manager::WalletId) -> bool,
    ) -> Result<(), SpvError> {
        *self.placed.lock() = Some(pin.gen);
        let mut wallet = wallet.write().await;
        let mut rewinds = Vec::new();
        let ids = wallet.wallets_behind(CoreBlockHeight::MAX);
        for wallet_id in ids.into_iter().filter(|id| place(&wallet, id)) {
            let locator: Vec<BlockHash> = wallet
                .wallet_synced_locator(&wallet_id)
                .unwrap_or_default()
                .iter()
                .map(|hash| BlockHash::from(hash.to_byte_array()))
                .collect();
            if locator.is_empty() {
                if !self.unlocated_logged.swap(true, Ordering::Relaxed) {
                    tracing::warn!("a wallet has no checkpoint locator: it is left unchecked");
                }
                continue;
            }
            match rewind_height(pin, &locator) {
                Ok(Some(height)) => rewinds.push((wallet_id, height)),
                Ok(None) => {}
                Err(e) => return Err(stop(fail, format!("the wallet open check: {e}"))),
            }
        }
        for (wallet_id, height) in rewinds {
            if let Err(e) = wallet.rewind_wallet_above(&wallet_id, height, RewindKind::Open) {
                return Err(stop(fail, format!("the open rewind of a wallet to {height}: {e}")));
            }
        }
        Ok(())
    }
}

/// The height a wallet with `locator` rewinds to: its first entry on the pinned active chain's,
/// or `None` when that is the locator's first.
fn rewind_height(pin: &PinnedChain, locator: &[BlockHash]) -> Result<Option<u32>, AncestryError> {
    let fork = pin.find_fork(locator)?;
    if pin.lookup(&locator[0])? == Some(fork) {
        return Ok(None);
    }
    Ok(Some(pin.entry(fork)?.height))
}

fn stop(fail: &SpvFailStop, why: String) -> SpvError {
    fail.trip(why.clone());
    SyncError::InvalidState(why).into()
}
