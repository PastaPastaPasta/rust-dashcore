//! The wallet of a light client, which looks for the wallet's blocks itself.
//!
//! The stored best block is the last one up to which it has looked at every block. The last block
//! says nothing of that: a block that has something for the wallet is applied as soon as it is
//! found, and a block below it may be found later.

use dash_consensus::primitives::BlockHash;
use dashd_wallet_api::{BlockKey, InfoOps as _, ScanProgress, Wallet as _, WalletError};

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
            let name = self.wallet.name();
            WalletError::Wallet(format!(
                "The light client's chain starts at block {}, and wallet \"{name}\" may have \
                 transactions before it. Load the wallet in a full node until that has caught up, \
                 or delete the light client's directory \"spv\" and start again with \
                 -wallet={name}.",
                first.height,
            ))
        })?;
        Ok(Some(BlockKey {
            hash,
            height,
        }))
    }

    /// The light client has looked at every block up to the locator's first. As its answer to a
    /// request that is no later block than the stored one, and then the mark goes in the same
    /// write once the best block says what the mark does.
    pub fn found_up_to(&mut self, locator: &[BlockHash]) -> Result<()> {
        if locator.is_empty() {
            return Ok(());
        }
        let owed = self.state.scan_owed().map(|owed| self.last_before(owed));
        let before = owed.and_then(Result::ok).flatten();
        let is_answer = before.is_some_and(|before| {
            let found = self.wallet.chain.find_locator_fork(locator);
            let most = self.best_height().map_or(before.height, |best| best.min(before.height));
            found.is_some_and(|found| found <= most)
        });
        self.state.write(|state| {
            state.put_locator(locator)?;
            if is_answer {
                state.put_scan_owed(None)?;
            }
            Ok(())
        })?;
        if is_answer || before.is_none() {
            self.note_place();
        }
        Ok(())
    }

    /// Notes for [`scanning`](dashd_wallet_api::Wallet::scanning) how far the light client is.
    fn note_place(&self) {
        if let (Some(best), Some(tip)) = (self.best_height(), self.wallet.chain.tip()) {
            self.wallet.scan.looked_up_to(best, tip.height);
        }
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
    /// owed since `owed`. Nothing happens before the chain has a block.
    fn place(&mut self, owed: Option<i64>) -> Result<()> {
        let Some(tip) = self.wallet.chain.tip() else {
            return Ok(());
        };
        let best = self.best_height();
        let since = match best {
            Some(_) => owed,
            None => owed.into_iter().chain(self.birth_time()).min(),
        };
        let before = match since {
            Some(time) => self.last_before(time)?,
            None => best.is_none().then_some(tip),
        };
        match before.filter(|before| best.is_none_or(|best| before.height < best)) {
            Some(before) => {
                let locator = self.wallet.chain.active_chain_locator(&before.hash);
                self.found_up_to(&locator)?;
            }
            None if owed.is_some() => self.owe_nothing()?,
            None => {}
        }
        self.state.set_last_block(tip);
        self.note_place();
        Ok(())
    }

    /// [`place`](Self::place) as soon as there is a chain.
    pub fn place_when_lost(&mut self) -> Result<()> {
        match self.best_height() {
            Some(_) => Ok(()),
            None => self.place(self.state.scan_owed()),
        }
    }
}

impl LoadedWallet {
    /// What a load does instead of reading blocks. Returns the warnings. The mark of a rescan that
    /// this chain has not the blocks for stays: a chain that has them makes up for it.
    pub(super) fn place(&self) -> Result<Vec<String>> {
        self.locked(|ops| {
            let owed = ops.state.scan_owed();
            let missing = match owed.map(|owed| ops.last_before(owed)) {
                Some(Err(why)) if ops.best_height().is_some() => Some(why.to_string()),
                _ => None,
            };
            ops.place(owed.filter(|_| missing.is_none()))?;
            Ok(missing.into_iter().collect())
        })
    }

    /// Asks the light client for the blocks that may have something for keys made at `time`. The
    /// mark is written first, so that the next load makes up for a request that got lost. The
    /// light client also answers when it has yet to come to these blocks.
    pub(super) fn request_since(&self, time: i64) -> Result<()> {
        let request = self.locked(|ops| {
            let owed = ops.state.scan_owed();
            // A mark that this chain has not the blocks for is no part of the request.
            let is_kept = owed.is_some_and(|owed| ops.last_before(owed).is_err());
            let since = owed.filter(|_| !is_kept).map_or(time, |owed| owed.min(time));
            let before = ops.last_before(since);
            match &before {
                Err(_) => ops.settle_owed(Ending::Aborted)?,
                // The kept mark is the only one, so the best block stands for the request.
                Ok(Some(before)) if is_kept => ops.rewind_best_block(before)?,
                Ok(_) if is_kept || owed == Some(since) => {}
                Ok(_) => ops.state.write(|state| state.put_scan_owed(Some(since)))?,
            }
            if let (Ok(Some(before)), Some(tip)) = (&before, ops.wallet.chain.tip()) {
                let best = ops.best_height().map_or(before.height, |best| best.min(before.height));
                ops.wallet.scan.looked_up_to(best, tip.height);
            }
            Ok(before)
        })?;
        if let Some(before) = request? {
            self.chain.request_scan(self.name(), before.height + 1);
        }
        Ok(())
    }

    /// The scan of a light client, which goes on in the background.
    pub(crate) fn light_scan(&self) -> Option<ScanProgress> {
        let tip = self.chain.scans_for_wallets().then(|| self.chain.tip()).flatten()?;
        self.scan.behind(tip.height)
    }
}
