//! Which scripts are the wallet's, for the ledger.

use dashd_wallet_api::{IsMine, Script, WalletError};

use crate::Result;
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
        match (self.legacy(), self.registry().find(script)) {
            (Some(legacy), _) => legacy.is_mine(script),
            (None, Some(_)) => IsMine::SPENDABLE,
            (None, None) => IsMine::empty(),
        }
    }

    /// `MarkUnusedAddresses` of every source that has `script`: moves its pool past it and tops it
    /// up, as part of the write that is under way. The addresses that the pool passed are returned.
    /// `time` is the block's [`max_time`](dashd_wallet_api::BlockInfo::max_time) when it was seen in
    /// one, which gives a legacy key its birth when that was later.
    // Core: wallet/scriptpubkeyman.cpp:317, :2447, wallet/wallet.cpp:4586
    pub fn use_script(&mut self, script: &[u8], time: Option<i64>) -> Result<Vec<UsedScript>> {
        if self.legacy().is_some() {
            return self.use_legacy_script(script, time);
        }
        let Some((source, index)) = self.registry().find(script) else {
            return Ok(Vec::new());
        };
        let (id, internal) = (*source.descriptor.id(), source.active);
        let size = self.params.keypool;
        let (passed, topped_up) = self.change_descriptor(&id, |descriptor, find| {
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
        let used = passed.into_iter().map(|script| UsedScript {
            script,
            internal,
        });
        Ok(used.collect())
    }
}
