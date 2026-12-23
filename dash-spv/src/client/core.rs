//! Core DashSpvClient struct definition and simple accessor methods.
//!
//! This module contains:
//! - The main `DashSpvClient` struct definition
//! - Simple getters for wallet and network
//! - State and header queries (is_running, tip_header, header_at, header_height)
//! - clear_storage
//! - Configuration updates

use dash_mnlist::LlmqConfig;
use dash_params::ChainSetup;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::{Mutex, RwLock};
use tokio::task::{JoinHandle, JoinSet};
use tokio_util::sync::CancellationToken;

use super::chain::WalletOpenCheck;
use super::chain_mode::ChainMode;
use super::SpvFailStop;
use super::{effective_chainlocks_enabled, ClientConfig};
use crate::error::{Result, SpvError, StorageResult};
use crate::network::NetworkManager;
use crate::storage::{
    BlockHeaderStorage, BlockHeaderTip, DiskStorageManager, PersistentBlockHeaderStorage,
    PersistentBlockStorage, PersistentFilterHeaderStorage, PersistentFilterStorage,
    PersistentMetadataStorage, StorageManager,
};
use crate::sync::{Managers, SyncCoordinator};
use crate::types::HashedBlockHeader;
use key_wallet_manager::WalletInterface;

pub(super) type SyncManagers<W> = Managers<
    PersistentBlockHeaderStorage,
    PersistentFilterHeaderStorage,
    PersistentFilterStorage,
    PersistentBlockStorage,
    PersistentMetadataStorage,
    W,
>;

/// Main Dash SPV client with generic trait-based architecture.
///
/// # Generic Design Philosophy
///
/// This struct uses two generic parameters (`W`, `N`) instead of concrete types or
/// trait objects. This design choice provides significant benefits for a library:
///
/// ## Benefits of Generic Architecture
///
/// ### 1. **Zero-Cost Abstraction** ⚡
/// - No runtime overhead from virtual dispatch (vtables)
/// - Compiler can fully inline and optimize across trait boundaries
/// - Critical for a wallet library where performance matters
///
/// ### 2. **Compile-Time Type Safety** ✅
/// - Errors caught at compile time, not runtime
/// - No possibility of trait object casting errors
/// - Strong guarantees about component compatibility
///
/// ### 3. **Library Flexibility** 🔌
/// - Users can plug in their own `WalletInterface` implementations
/// - Custom `NetworkManager` for specialized network requirements
/// - Essential for a reusable library
///
/// ### 4. **Testing Without Mocks** 🧪
/// - Test implementations (`MockNetworkManager`) are
///   first-class types, not runtime injections
/// - No conditional compilation or feature flags needed for tests
/// - Type system ensures test and production code are compatible
///
/// ### 5. **No Binary Bloat** 📦
/// - Despite being generic, production binaries contain only ONE instantiation
/// - Test-only implementations are behind `#[cfg(test)]` and don't ship
/// - Same binary size as trait objects, but with zero runtime cost
///
/// ## Type Parameters
///
/// - `W: WalletInterface` - Handles UTXO tracking, address management, transaction processing
/// - `N: NetworkManager` - Manages peer connections, message routing, network protocol; by default
///   [`SpvRouter`](crate::network::SpvRouter)
/// - Event handlers are stored as `Vec<Arc<dyn EventHandler>>`
///
/// ## Common Configurations
///
/// While this struct is generic, most users will use standard configurations:
///
/// ```ignore
/// // Production configuration
/// type StandardSpvClient = DashSpvClient<WalletManager>;
///
/// // Test configuration
/// type TestSpvClient = DashSpvClient<WalletManager, MockNetworkManager>;
/// ```
///
/// ## Why Not Trait Objects?
///
/// Using `Arc<dyn WalletInterface>` instead of generics would:
/// - Add 5-10% runtime overhead from vtable dispatch
/// - Prevent compiler optimizations across trait boundaries
/// - Make the codebase less flexible for library users
/// - Not reduce binary size (production has one instantiation anyway)
///
/// The generic design is an intentional, beneficial architectural choice for a library.
pub struct DashSpvClient<W: WalletInterface, N: NetworkManager = crate::network::SpvRouter> {
    pub(super) config: Arc<RwLock<ClientConfig>>,
    pub(super) llmq_config: Arc<LlmqConfig>,
    pub(super) chain_setup: Arc<ChainSetup>,
    pub(super) fail_stop: Arc<SpvFailStop>,
    /// SPORK_19, one instance per client (PLAN-r1 §2.2.4).
    pub(super) sporks: Arc<dash_chain::StaticSporks>,
    pub(super) network: Arc<N>,
    pub(super) storage: Arc<Mutex<DiskStorageManager>>,
    /// External wallet implementation (required)
    pub(super) wallet: Arc<RwLock<W>>,
    /// With masternodes on: Platform's lookups and the owner's handle from the last link.
    pub(super) masternodes: Option<Arc<super::quorum_lookup::MnQueries>>,
    pub(super) sync_coordinator: Arc<Mutex<SyncCoordinator>>,
    /// The running sync loop, `None` while stopped. A loop whose `shutdown` is
    /// cancelled has failed and waits to be torn down. `run` and `stop` hold
    /// the lock throughout, so they never overlap.
    pub(super) sync_loop: Arc<Mutex<Option<SyncLoop>>>,
    /// Whether the sync loop is running, readable without locking `sync_loop`.
    /// Set once `run` started it, cleared as soon as it stops or fails.
    pub(super) running: Arc<AtomicBool>,
    /// Tasks the sync loop detached, each holding a client clone. `stop` joins them.
    pub(super) detached_tasks: Arc<Mutex<JoinSet<()>>>,
    /// A header task whose stop timed out: `clear_storage` and `try_stop` wait for it before they
    /// touch the store. It tripped the fail-stop, so no `run` follows.
    pub(super) late_header_task: Arc<super::chain_mode::LateHeaderTask>,
    /// The generations of every chain this client's runs open or replace.
    pub(super) chain_gens: super::chain::GenSource,
    pub(super) event_handlers: Arc<Vec<Arc<dyn super::EventHandler>>>,
    /// The wallets' open check, one for the client's life (DEC-2271).
    pub(super) open_check: Arc<WalletOpenCheck>,
    #[cfg(test)]
    pub(super) mn_probe: Arc<super::chain::MnProbe>,
    /// Each chain open's legacy and first-open events, for tests.
    #[cfg(any(test, feature = "test-utils"))]
    pub(super) legacy_opens: Arc<parking_lot::Mutex<Vec<super::chain::LegacyOpen>>>,
    #[cfg(any(test, feature = "test-utils"))]
    pub(super) test_hooks: Arc<TestHooks>,
}

/// What the dashd suites set on a client and read back from it.
#[cfg(any(test, feature = "test-utils"))]
#[derive(Default)]
pub(super) struct TestHooks {
    pub(super) mn_log: parking_lot::Mutex<super::chain::MnRequestLog>,
    pub(super) packs: parking_lot::Mutex<Option<Vec<dash_chain::AnchorPack>>>,
}

/// The background task of a running client.
pub(super) struct SyncLoop {
    /// Tells this loop apart from the ones `run` starts after it.
    pub(super) id: u64,
    pub(super) task: JoinHandle<()>,
    /// Stops the loop and the tasks that act on its events.
    pub(super) shutdown: CancellationToken,
    /// The tasks delivering events to the handlers. They outlive the loop, so the
    /// handlers also hear the peers the network drops while it stops.
    pub(super) monitors: Vec<JoinHandle<()>>,
    /// Stops `monitors`.
    pub(super) monitor_shutdown: CancellationToken,
    /// The run's header chain.
    pub(super) chain: ChainMode,
}

impl<W: WalletInterface, N: NetworkManager> Clone for DashSpvClient<W, N> {
    fn clone(&self) -> Self {
        Self {
            config: Arc::clone(&self.config),
            llmq_config: Arc::clone(&self.llmq_config),
            chain_setup: Arc::clone(&self.chain_setup),
            fail_stop: Arc::clone(&self.fail_stop),
            sporks: Arc::clone(&self.sporks),
            network: Arc::clone(&self.network),
            storage: Arc::clone(&self.storage),
            wallet: Arc::clone(&self.wallet),
            masternodes: self.masternodes.clone(),
            sync_coordinator: Arc::clone(&self.sync_coordinator),
            sync_loop: Arc::clone(&self.sync_loop),
            running: Arc::clone(&self.running),
            detached_tasks: Arc::clone(&self.detached_tasks),
            late_header_task: Arc::clone(&self.late_header_task),
            chain_gens: self.chain_gens.clone(),
            event_handlers: Arc::clone(&self.event_handlers),
            open_check: Arc::clone(&self.open_check),
            #[cfg(test)]
            mn_probe: self.mn_probe.clone(),
            #[cfg(any(test, feature = "test-utils"))]
            legacy_opens: Arc::clone(&self.legacy_opens),
            #[cfg(any(test, feature = "test-utils"))]
            test_hooks: Arc::clone(&self.test_hooks),
        }
    }
}

impl<W: WalletInterface, N: NetworkManager> DashSpvClient<W, N> {
    /// The LLMQ parameters fixed when this client was constructed.
    pub fn llmq_config(&self) -> &Arc<LlmqConfig> {
        &self.llmq_config
    }

    /// The chain parameters fixed when this client was constructed.
    pub fn chain_setup(&self) -> &Arc<ChainSetup> {
        &self.chain_setup
    }

    /// The fail-stop latch shared with dash-chain for this client.
    pub fn fail_stop(&self) -> &Arc<SpvFailStop> {
        &self.fail_stop
    }

    // ============ Simple Getters ============

    /// Get a reference to the wallet.
    pub fn wallet(&self) -> &Arc<RwLock<W>> {
        &self.wallet
    }

    /// Get the network configuration.
    pub async fn network(&self) -> dashcore::Network {
        self.config.read().await.network
    }

    // ============ State Queries ============

    /// Check if the client is running. Does not wait for an ongoing `run` or `stop`.
    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Acquire)
    }

    pub async fn tip_header(&self) -> Option<BlockHeaderTip> {
        self.storage.lock().await.get_tip().await
    }

    /// The height the stored header chain is anchored at, `None` before its first run. A run with
    /// a wallet born below it ends to lower the anchor.
    pub async fn anchor_height(&self) -> Option<u32> {
        let store = self.storage.lock().await.spv_store();
        store.view().meta.map(|meta| meta.anchor.1)
    }

    pub async fn header_at(&self, height: u32) -> StorageResult<Option<HashedBlockHeader>> {
        self.storage.lock().await.get_header(height).await
    }

    pub async fn header_height(&self, hash: &dashcore::BlockHash) -> StorageResult<Option<u32>> {
        self.storage.lock().await.get_header_height_by_hash(hash).await
    }

    // ============ Storage Operations ============

    /// Each chain open's legacy and first-open events so far (DEC-2241, Q-8).
    #[cfg(any(test, feature = "test-utils"))]
    pub fn legacy_opens(&self) -> Vec<super::chain::LegacyOpen> {
        self.legacy_opens.lock().clone()
    }

    /// The masternode request log this client's later runs record into.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn mn_request_log(&self) -> super::chain::MnRequestLog {
        self.test_hooks.mn_log.lock().clone()
    }

    /// Has this client's later runs record into `log`, such as an earlier client's on the same
    /// storage.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn set_mn_request_log(&self, log: super::chain::MnRequestLog) {
        *self.test_hooks.mn_log.lock() = log;
    }

    /// Has this client's later runs select their anchor from `packs` in place of the network's
    /// embedded checkpoints.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn set_anchor_packs(&self, packs: Vec<dash_chain::AnchorPack>) {
        *self.test_hooks.packs.lock() = Some(packs);
    }

    /// Stop the client and clear all persisted storage (headers, filters, state, sync state)
    /// and the in-memory state derived from it. A failed stop fails it, with nothing cleared; so
    /// does a fail-stop that tripped during the stop, once: a second call clears.
    pub async fn clear_storage(&self) -> Result<()> {
        self.try_stop().await?;

        self.network.reset_addresses().await;
        self.storage.lock().await.clear().await?;
        if let Some(masternodes) = &self.masternodes {
            masternodes.clear();
        }

        self.sync_coordinator.lock().await.reset_progress();

        Ok(())
    }

    // ============ Configuration ============

    /// Update the client configuration.
    pub async fn update_config(&self, new_config: ClientConfig) -> Result<()> {
        // Validate new configuration
        new_config.validate().map_err(SpvError::Config)?;

        let mut config = self.config.write().await;

        // Ensure network hasn't changed
        if new_config.network != config.network {
            return Err(SpvError::Config("Cannot change network on running client".to_string()));
        }
        if new_config.chain_args != config.chain_args {
            return Err(SpvError::Config("Cannot change chain_args on running client".to_string()));
        }
        if new_config.devnet != config.devnet {
            return Err(SpvError::Config("Cannot change devnet on running client".to_string()));
        }
        if effective_chainlocks_enabled(&new_config) != effective_chainlocks_enabled(&config) {
            return Err(SpvError::Config(
                "Cannot change chainlocks_enabled on running client".to_string(),
            ));
        }
        if new_config.enable_masternodes != config.enable_masternodes {
            return Err(SpvError::Config(
                "Cannot change enable_masternodes on running client".to_string(),
            ));
        }

        // Update configuration
        *config = new_config;

        Ok(())
    }
}
