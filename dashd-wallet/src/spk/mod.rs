//! Which scripts are the wallet's, and the descriptors they come from.

#[cfg_attr(not(test), expect(dead_code, reason = "slice 6 of WL2a imports descriptors"))]
pub(crate) mod descriptor;
mod pool;
pub(crate) mod registry;
pub(crate) mod rows;

use std::sync::Arc;

use dash_params::ChainSetup;
use dash_signing::key_io::KeyIoParams;

use crate::keys::KEY_MEMORY;

/// What a wallet's descriptors depend on besides their rows.
pub(crate) struct SpkParams {
    pub io: KeyIoParams,
    /// `ExtCoinType`.
    pub coin_type: u32,
    /// `-keypool`.
    pub keypool: u32,
}

impl SpkParams {
    pub fn new(params: &ChainSetup, keypool: u32) -> Arc<SpkParams> {
        let addr = &params.addr_params;
        Arc::new(SpkParams {
            io: KeyIoParams {
                pubkey_address: addr.pubkey_addr,
                script_address: addr.script_addr,
                secret_key: addr.secret_key,
                ext_public_key: addr.ext_pubkey,
                ext_secret_key: addr.ext_secret,
                platform_hrp: params.platform_hrp.map(str::to_owned),
                secret_memory: &KEY_MEMORY,
            },
            coin_type: addr.bip44_idx,
            keypool,
        })
    }
}
