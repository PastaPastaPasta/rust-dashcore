//! The metadata and Platform quorum services for Core's platform-ban processor.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use dash_dml::StoreError;
use dash_evo::types::ProTxHash;
use dash_p2p::policy::Throw;
use dash_p2p_core::PlatformBan;
use dash_params::LlmqType;
use dashd_masternode::meta::MasternodeMetaMan;
use dashd_p2p::processing::peer::assert_no_header_cell;
use dashd_p2p::processing::seams::{
    PlatformBans, PlatformQuorumRead, PlatformQuorums, PlatformSigningRead,
};
use dashd_quorums::traits::PlatformQuorums as QuorumLookup;

pub(super) struct NodePlatformBans(pub Arc<MasternodeMetaMan>);

impl PlatformBans for NodePlatformBans {
    fn already_have(&self, hash: &[u8; 32]) -> bool {
        self.0.already_have_platform_ban(hash)
    }

    fn set(&self, hash: [u8; 32], ban: PlatformBan) -> bool {
        let protx = ProTxHash::from(*ban.pro_tx_hash().as_bytes());
        self.0.set_platform_ban(hash, &protx, ban.requested_height(), ban)
    }

    fn get(&self, hash: &[u8; 32]) -> Option<PlatformBan> {
        self.0.platform_ban(hash)
    }
}

/// The blocking route-B reads run on a worker so msghand can drain V's signal queue.
// Core: v24.1.0-rc.3 net_processing.cpp:4103-4111, :4126-4129
pub(crate) struct NodePlatformQuorums {
    pub lookup: Arc<dyn QuorumLookup + Send + Sync>,
    pub runtime: tokio::runtime::Handle,
}

impl NodePlatformQuorums {
    fn read<T: Send + 'static>(
        &self,
        read: impl FnOnce(&dyn QuorumLookup) -> Result<T, StoreError> + Send + 'static,
    ) -> Pin<Box<dyn Future<Output = Result<T, Throw>> + Send>> {
        assert_no_header_cell();
        let lookup = Arc::clone(&self.lookup);
        let read = self.runtime.spawn_blocking(move || read(&*lookup));
        Box::pin(async move {
            match read.await {
                Ok(answer) => answer.map_err(|e| Throw::dbwrapper_error(e.to_string())),
                Err(e) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
                Err(e) => Err(Throw::dbwrapper_error(e.to_string())),
            }
        })
    }
}

impl PlatformQuorums for NodePlatformQuorums {
    fn quorum_pubkey(&self, llmq_type: LlmqType, hash: [u8; 32]) -> PlatformQuorumRead {
        self.read(move |q| q.quorum_public_key(llmq_type, &hash.into()))
    }

    fn is_signing_quorum(
        &self,
        llmq_type: LlmqType,
        hash: [u8; 32],
        height: u32,
        count: usize,
    ) -> PlatformSigningRead {
        self.read(move |q| q.is_signing_quorum(llmq_type, &hash.into(), height, count))
    }
}

#[cfg(test)]
mod tests;
