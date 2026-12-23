//! The key pools of a descriptor wallet: hand-out, return and top-up.

use dashd_wallet_api::{Pool, Script, WalletError};

use crate::Result;
use crate::spk::descriptor::{AddressError, TopUpError};
use crate::spk::registry::SourceId;
use crate::state::WalletState;

impl WalletState {
    /// `TopUpKeyPool`, to `-keypool` keys when `size` is `None` or 0. False when a descriptor could
    /// not be topped up; the others are.
    // Core: wallet/wallet.cpp:2719
    pub fn top_up(&mut self, size: Option<u32>) -> Result<bool> {
        let size = size.filter(|size| *size > 0).unwrap_or(self.params.keypool);
        let active: Vec<_> = self.registry().active().map(|s| *s.descriptor.id()).collect();
        self.write(|state| {
            let mut all = true;
            for id in active {
                let done = state.change_descriptor(&id, |descriptor, find| {
                    descriptor.top_up(size, find).map(|change| ((), change))
                })?;
                match done {
                    Ok(()) => {}
                    Err(TopUpError::NoKey) => all = false,
                    Err(TopUpError::Changed(text)) => return Err(WalletError::Misc(text.into())),
                }
            }
            Ok(all)
        })
    }

    /// `GetReservedDestination`: the script of the next address of `pool`, which nobody gets
    /// again unless [`give_back`](Self::give_back) follows.
    // Core: wallet/wallet.cpp:2822, wallet/scriptpubkeyman.cpp:2206, :2329
    pub fn hand_out(&mut self, pool: Pool) -> Result<(SourceId, u32, Script)> {
        let ran_out = |text: String| WalletError::KeypoolRanOut(text);
        let Some(source) = self.registry().pool(pool) else {
            return Err(ran_out("Error: No addresses available.".into()));
        };
        let id = *source.descriptor.id();
        let (size, has_keys) = (self.params.keypool, self.keys().master().is_some());
        self.write(|state| {
            let (index, script) = state
                .change_descriptor(&id, |descriptor, find| {
                    descriptor
                        .new_destination(size, has_keys, find)
                        .map(|(index, script, change)| ((index, script), change))
                })?
                .map_err(|e| match e {
                    AddressError::Changed(text) => WalletError::Misc(text.into()),
                    e => ran_out(e.to_string()),
                })?;
            Ok((id, index, script))
        })
    }

    /// `ReturnDestination`: only the last one handed out is handed out again.
    // Core: wallet/scriptpubkeyman.cpp:2337
    pub fn give_back(&mut self, id: &SourceId, index: u32) -> Result<()> {
        self.write(|state| {
            // Err: it is not the last one.
            let _ = state.change_descriptor(id, |descriptor, _| {
                descriptor.return_destination(index).map(|change| ((), change)).ok_or(())
            })?;
            Ok(())
        })
    }
}
