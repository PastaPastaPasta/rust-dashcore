mod chain_tip;
mod chain_work;
mod checkpoint;
mod context;
mod event_handler;
mod filter;
mod front;
mod fs_helpers;
mod header_storage;
mod lag_harness;
pub(crate) mod log_lines;
pub(crate) mod masternode_network;
mod network;
mod node;
mod relay;
mod suite_net;
mod types;
pub mod v2_fixture;
mod wallet;

use std::time::Duration;

tokio::task_local! {
    pub static SUBSCRIPTION_CAP: crate::network::SubCap;
}

#[cfg(test)]
tokio::task_local! {
    pub(crate) static FAIL_TIP_LOCATOR: ();
}

/// Default timeout for sync operations in integration tests.
pub const SYNC_TIMEOUT: Duration = Duration::from_secs(180);

pub use context::DashdTestContext;
pub use event_handler::TestEventHandler;
pub use fs_helpers::{retain_test_dir, retain_test_dir_now};
pub use header_storage::MockHeaderStorage;
pub use lag_harness::{lag_harness, LagHarness};
pub use log_lines::{at_line, AtLine};
pub use masternode_network::{
    ControllerInfo, MasternodeInfo, MasternodeSetup, MasternodeTestContext, NetworkMetadata,
};
pub use network::{test_socket_address, MockNetworkManager};
pub use node::{
    find_available_port, DashCoreConfig, DashCoreNode, NodeImpl, TestChain, WalletFile,
};
pub use relay::{Frame, Relay, CORE_INBOUND, CORE_OUTBOUND};
pub use suite_net::{assert_no_dial_of_the_other_network, SuiteNetwork};
pub use wallet::{
    create_test_wallet, default_test_account_options, init_test_logging,
    next_unused_receive_address,
};

/// Storage types for tests and benches that open the client's storage directly.
pub use crate::storage::{
    BlockHeaderStorage, BlockStorage, DiskStorageManager, FilterHeaderStorage, FilterStorage,
    MetadataStorage, PersistentBlockHeaderStorage, PersistentBlockStorage,
    PersistentFilterHeaderStorage, PersistentFilterStorage, PersistentMetadataStorage,
    PersistentStorage, SpvStore, StorageManager,
};

/// The SPV store's row bounds and schema, for tests that read the store's view or its engine
/// directly.
pub use crate::storage::store::{Bounds, Subscriber, SPV_SCHEMA};

/// The masternode owner's status of a running client, once its masternode sync has linked the
/// owner: its snapshot holds the newest list and its quorums' states.
pub async fn masternode_status<W, N>(
    client: &crate::client::DashSpvClient<W, N>,
) -> Option<tokio::sync::watch::Receiver<crate::client::mn_status::MnStatus>>
where
    W: key_wallet_manager::WalletInterface,
    N: crate::network::NetworkManager,
{
    client.masternode_status().await
}
