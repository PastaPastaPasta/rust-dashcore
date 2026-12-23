//! Which scripts are the wallet's, for the ledger.

use dashd_wallet_api::{IsMine, Script, WalletError};

use crate::Result;
use crate::spk::registry::SourceId;
use crate::state::WalletState;

/// Core's `WalletDestination`: an address that a transaction used.
// Core: wallet/scriptpubkeyman.h:39
pub(crate) struct UsedScript {
    pub script: Script,
    /// Whether it is for change; unknown when `None`.
    pub internal: Option<bool>,
}

impl WalletState {
    /// Core's `IsMine` of an output's script.
    // Core: wallet/wallet.cpp:1692
    pub fn is_mine(&self, script: &[u8]) -> IsMine {
        match self.registry().find(script) {
            Some(_) => IsMine::SPENDABLE,
            None => IsMine::empty(),
        }
    }

    /// `MarkUnusedAddresses` of every source that has `script`: moves its pool past it and tops it
    /// up, as part of the write that is under way. The addresses that the pool passed are returned.
    /// `time` is the block's [`max_time`](dashd_wallet_api::BlockInfo::max_time) when it was seen in
    /// one; descriptors have no use for it.
    // Core: wallet/scriptpubkeyman.cpp:317, :2447, wallet/wallet.cpp:4586
    pub fn use_script(&mut self, script: &[u8], _time: Option<i64>) -> Result<Vec<UsedScript>> {
        let places = self.registry().find_all(script);
        let places: Vec<_> =
            places.map(|(source, index)| (*source.descriptor.id(), index, source.active)).collect();
        let mut used = Vec::new();
        for (id, index, internal) in places {
            used.extend(self.use_index(&id, index)?.into_iter().map(|script| UsedScript {
                script,
                internal,
            }));
        }
        Ok(used)
    }

    /// Returns the scripts of the addresses that the pool passed.
    fn use_index(&mut self, id: &SourceId, index: u32) -> Result<Vec<Script>> {
        let size = self.params.keypool;
        let (passed, topped_up) = self.change_descriptor(id, |descriptor, find| {
            let used = descriptor.mark_used(index, size, find).ok_or_else(|| {
                WalletError::Misc(
                    "MarkUnusedAddresses: Unable to expand descriptor from cache".into(),
                )
            })?;
            Ok::<_, WalletError>(((used.destinations, used.top_up), used.change))
        })??;
        if let Err(e) = topped_up {
            tracing::info!("The key pool could not be topped up: {e}");
        }
        Ok(passed)
    }
}
