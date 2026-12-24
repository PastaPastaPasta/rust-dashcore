//! The wallet of a light client, which looks for the wallet's blocks itself.
//!
//! The stored best block is the last one up to which it has looked at every block. The last block
//! says nothing of that: a block that has something for the wallet is applied as soon as it is
//! found, and a block below it may be found later.

use dash_consensus::primitives::BlockHash;
use dashd_wallet_api::{BlockKey, InfoOps as _, WalletError};

use super::Ending;
use crate::Result;
use crate::ops::Ops;
use crate::wallet::LoadedWallet;

impl Ops<'_> {
    pub fn is_light(&self) -> bool {
        self.wallet.chain.scans_for_wallets()
    }

    /// The height of the stored best block, or of its last ancestor on the active chain.
    fn best_height(&self) -> Option<i32> {
        let locator = self.state.locator();
        let chain = &self.wallet.chain;
        (!locator.is_empty()).then(|| chain.find_locator_fork(locator)).flatten()
    }

    /// The last block that has nothing for keys made at `time`; `None` without a chain. An error
    /// when the chain starts after it.
    fn last_before(&self, time: i64) -> Result<Option<BlockKey>> {
        let chain = &self.wallet.chain;
        let Some(first) = self.first_owed(time) else {
            return Ok(chain.tip());
        };
        let height = (first.height - 1).max(0);
        let hash = chain.block_hash(height).ok_or_else(|| {
            WalletError::Wallet(format!(
                "The light client's chain starts at block {}, and wallet \"{}\" may have \
                 transactions before it.",
                first.height,
                self.wallet.name()
            ))
        })?;
        Ok(Some(BlockKey {
            hash,
            height,
        }))
    }

    /// The block to go back to, with a scan owed since `owed`. `None` when the best block is not
    /// after it.
    fn back_to(&self, owed: Option<i64>) -> Result<Option<BlockKey>> {
        let best = self.best_height();
        let since = match best {
            Some(_) => owed,
            None => owed.into_iter().chain(self.birth_time()).min(),
        };
        let before = match since {
            Some(time) => self.last_before(time)?,
            None if best.is_none() => self.wallet.chain.tip(),
            None => None,
        };
        Ok(before.filter(|before| best.is_none_or(|best| before.height < best)))
    }

    /// The light client has looked at every block up to the locator's first. As its answer to a
    /// request that is an earlier block than the stored one. The mark goes in the same write once
    /// the best block says what the mark does.
    pub fn found_up_to(&mut self, locator: &[BlockHash]) -> Result<()> {
        if locator.is_empty() {
            return Ok(());
        }
        let height = self.wallet.chain.find_locator_fork(locator);
        let before = self.state.scan_owed().map(|owed| self.last_before(owed));
        let is_settled = match (height, before) {
            (Some(height), Some(Ok(Some(before)))) => height <= before.height,
            _ => false,
        };
        self.state.write(|state| {
            state.put_locator(locator)?;
            if is_settled {
                state.put_scan_owed(None)?;
            }
            Ok(())
        })
    }

    /// The chain goes back to `to`. The best block does not go forward, where blocks may be left
    /// to look at. What the stored locator has above `to` goes too: that branch may come back.
    pub fn rewind_best_block(&mut self, to: &BlockKey) -> Result<()> {
        let best = self.best_height().map(|best| best.min(to.height));
        match best.and_then(|best| self.wallet.chain.block_hash(best)) {
            Some(best) => self.write_best_block_at(&best).map(drop),
            None => Ok(()),
        }
    }

    /// Stores the best block of a wallet that has none on this chain, and goes back for a rescan
    /// that is owed. Nothing happens before the chain has a block.
    pub fn place(&mut self) -> Result<()> {
        let Some(tip) = self.wallet.chain.tip() else {
            return Ok(());
        };
        match self.back_to(self.state.scan_owed())? {
            Some(before) => {
                let locator = self.wallet.chain.active_chain_locator(&before.hash);
                self.found_up_to(&locator)?;
            }
            None => self.owe_nothing()?,
        }
        self.state.set_last_block(tip);
        Ok(())
    }

    /// [`place`](Self::place) as soon as there is a chain.
    pub fn place_when_lost(&mut self) -> Result<()> {
        match self.best_height() {
            Some(_) => Ok(()),
            None => self.place(),
        }
    }
}

impl LoadedWallet {
    /// What a load does instead of reading blocks. Returns the warnings.
    pub(super) fn place(&self) -> Result<Vec<String>> {
        self.locked(|ops| match ops.place() {
            // It has what it had before the import.
            Err(WalletError::Wallet(why)) if ops.best_height().is_some() => {
                ops.owe_nothing()?;
                ops.place()?;
                Ok(vec![why])
            }
            placed => placed.map(|()| Vec::new()),
        })
    }

    /// Asks the light client for the blocks that may have something for keys made at `time`. The
    /// mark is written first, so that the next load makes up for a request that got lost.
    pub(super) fn request_since(&self, time: i64) -> Result<()> {
        let request = self.locked(|ops| {
            let owed = ops.state.scan_owed().map_or(time, |owed| owed.min(time));
            let back_to = ops.back_to(Some(owed));
            match back_to {
                Err(_) => ops.settle_owed(Ending::Aborted)?,
                Ok(None) if ops.wallet.chain.tip().is_some() => ops.owe_nothing()?,
                Ok(_) => ops.state.write(|state| state.put_scan_owed(Some(owed)))?,
            }
            Ok(back_to)
        })?;
        if let Some(before) = request? {
            self.chain.request_scan(self.name(), before.height + 1);
        }
        Ok(())
    }
}
