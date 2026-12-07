//! Client lifecycle management.
//!
//! This module contains:
//! - Constructor (`new`)
//! - Shutdown logic (`stop`)
//! - Sync initiation (`start_sync`)
//! - Wallet data loading

use super::chain::{ChainHostSetup, MnNet, SpvChainHost, SubKind};
use super::chain_mode::{ChainMode, ChainRun};
use super::core::SyncLoop;
use super::core::SyncManagers;
use super::{ClientConfig, DashSpvClient, EventHandler};
use crate::chain::checkpoints::CheckpointManager;
use crate::error::{Result, SpvError};
use crate::network::NetworkManager;
use crate::sml_engine::MasternodeListEngine;
use crate::storage::{
    DiskStorageManager, PersistentBlockHeaderStorage, PersistentMetadataStorage, StorageManager,
};
use crate::sync::{
    BlockHeadersManager, BlocksManager, ChainLockManager, FilterHeadersManager, FiltersManager,
    InstantSendManager, Managers, MasternodesManager, MempoolManager, SyncCoordinator,
};
use dashcore::network::constants::NetworkExt;
use key_wallet_manager::WalletInterface;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use dash_chain::StaticSporks;
use dash_params::ChainSetup;
use tokio::sync::{Mutex, RwLock};
use tokio::task::JoinSet;

impl<W: WalletInterface, N: NetworkManager> DashSpvClient<W, N> {
    /// Create a new SPV client with the given configuration, network and wallet.
    pub async fn new(
        config: ClientConfig,
        network: N,
        wallet: Arc<RwLock<W>>,
        event_handlers: Vec<Arc<dyn EventHandler>>,
    ) -> Result<Self> {
        tracing::info!("{}", crate::version_info());

        // Detect and self-test the X11 backends before anything hashes, whatever the log
        // filter, and make a fallback visible (DEC-61).
        let x11 = dash_x11::init();
        tracing::info!("Using the dash-x11 {x11} X11 implementation");
        if x11.fell_back() {
            tracing::warn!("X11 is slower than it should be, a faster implementation failed its self-test: {x11}");
        }

        // Validate configuration
        config.validate().map_err(SpvError::Config)?;
        let llmq_config = super::llmq::llmq_config(&config)?;
        let chain_setup = Arc::clone(llmq_config.params_arc());
        let sporks = chain_sporks(&config, &chain_setup);
        config.apply_global_overrides().map_err(SpvError::Config)?;
        // Nothing is written here: the first run's chain host open writes the anchor (Q-8).
        let storage = DiskStorageManager::new(&config).await?;

        let masternode_engine = {
            if config.enable_masternodes {
                Some(storage.masternodes().read().await.engine())
            } else {
                None
            }
        };

        // Report the progress of the data already in storage before the first run.
        let mut stored = ChainMode::Headers(storage.block_headers());
        let engine = masternode_engine.as_ref();
        let initial_progress =
            Self::build_managers(&config, &storage, &wallet, engine, &sporks, &mut stored)
                .await?
                .progress();

        // Wrap storage in Arc<Mutex>
        let storage = Arc::new(Mutex::new(storage));
        let masternodes = config.enable_masternodes.then(Arc::default);

        let client = Self {
            config: Arc::new(RwLock::new(config)),
            llmq_config,
            chain_setup,
            fail_stop: super::SpvFailStop::shared(),
            sporks,
            network: Arc::new(network),
            storage,
            wallet,
            masternode_engine,
            masternodes,
            sync_coordinator: Arc::new(Mutex::new(SyncCoordinator::new(initial_progress.clone()))),
            sync_loop: Arc::new(Mutex::new(None)),
            running: Arc::new(AtomicBool::new(false)),
            detached_tasks: Arc::new(Mutex::new(JoinSet::new())),
            late_header_task: Arc::default(),
            chain_gens: Default::default(),
            event_handlers: Arc::new(event_handlers),
            open_check: Arc::default(),
            #[cfg(test)]
            mn_probe: Arc::default(),
            #[cfg(any(test, feature = "test-utils"))]
            legacy_opens: Arc::default(),
        };

        // Load wallet data from storage
        client.load_wallet_data().await?;

        // Emit initial progress so callers get immediate feedback
        for event_handler in client.event_handlers.iter() {
            event_handler.on_progress(&initial_progress);
        }

        Ok(client)
    }

    /// Resolve where to anchor the chain.
    ///
    /// An explicit `start_from_height` always wins. Otherwise fall back to the wallet
    /// birth height so we don't sync headers and filter headers from genesis when the
    /// wallet only cares about recent blocks. The wallet-derived height is floored at
    /// the network minimum: no HD/BIP39 wallet can predate mainnet's activation height,
    /// so a low or zero birth height must never drag mainnet sync below it.
    async fn resolve_start_height(config: &ClientConfig, wallet: &RwLock<W>) -> Option<u32> {
        match config.start_from_height {
            Some(height) => Some(height),
            None => {
                let birth_height = wallet.read().await.earliest_required_height().await;
                let start = birth_height.max(config.network.hd_wallet_sync_floor());
                (start > 0).then_some(start)
            }
        }
    }

    /// Build the sync managers enabled by `config` on top of `storage`, each with its chain
    /// input from `mode`.
    async fn build_managers(
        config: &ClientConfig,
        storage: &DiskStorageManager,
        wallet: &Arc<RwLock<W>>,
        masternode_engine: Option<&Arc<RwLock<MasternodeListEngine<PersistentBlockHeaderStorage>>>>,
        sporks: &Arc<StaticSporks>,
        mode: &mut ChainMode,
    ) -> Result<SyncManagers<W>> {
        let mut managers: SyncManagers<W> = Managers::default();

        let checkpoint_manager = CheckpointManager::for_network(config.network);
        managers.block_headers = Some(
            BlockHeadersManager::new(
                storage.block_headers(),
                storage.metadata(),
                checkpoint_manager,
            )
            .await?
            .with_chain(mode.chain_io()?),
        );

        if config.enable_filters {
            managers.filter_headers = Some(
                FilterHeadersManager::new(storage.block_headers(), storage.filter_headers())
                    .await?
                    .with_chain(mode.subscribe(SubKind::FilterHeaders)),
            );
            let filters = FiltersManager::new(
                wallet.clone(),
                storage.block_headers(),
                storage.filter_headers(),
                storage.filters(),
            )
            .await
            .with_chain(mode.filters_chain());
            // One applied set for both, under its lock order: the set, then the wallets (Q-1).
            let applied = filters.applied.clone();
            managers.blocks = Some(
                BlocksManager::new(wallet.clone(), storage.block_headers(), storage.blocks())
                    .await
                    .with_chain(mode.subscribe(SubKind::Blocks).map(|sub| (sub, applied))),
            );
            managers.filters = Some(filters);
        }

        // Build masternode manager if enabled. On a chain the masternode sync is dash-mnlist's:
        // the manager routes its replies, and the lock managers wait for its owner.
        if let Some(masternode_list_engine) =
            masternode_engine.filter(|_| config.enable_masternodes)
        {
            let route = mode.mn_route();
            let masternodes = MasternodesManager::new(
                storage.block_headers(),
                masternode_list_engine.clone(),
                config.network,
                Some(storage.masternodes()),
            )
            .await;
            managers.masternode = Some(match route.clone() {
                Some(route) => masternodes.with_route(route),
                None => masternodes.with_chain(mode.subscribe(SubKind::Masternodes)),
            });
            let mut chainlock = ChainLockManager::new_with_sporks(
                storage.block_headers(),
                storage.metadata(),
                masternode_list_engine.clone(),
                sporks.clone(),
            )
            .await;
            if let ChainMode::Chain(run) = mode {
                if let Some(mn) = &mut run.mn {
                    mn.restored = Some(chainlock.restore_signal());
                    chainlock.set_verified_sender(mn.verified.clone());
                }
            }
            let instantsend = InstantSendManager::new(masternode_list_engine.clone());
            let (chainlock, instantsend) = match &route {
                Some(route) => (
                    chainlock
                        .with_seam(route.seam())
                        .with_chain(mode.subscribe(SubKind::ChainLocks)),
                    instantsend.with_seam(route.seam()),
                ),
                None => (chainlock, instantsend),
            };
            managers.chainlock = Some(chainlock);
            if super::config::chainlocks_enabled_from_default(config) {
                tracing::info!("ChainLocks assumed enabled because sporks are not tracked");
            }
            managers.instantsend = Some(instantsend);
        }

        // Build mempool manager if tracking is enabled
        if config.enable_mempool_tracking {
            let initial_hash = wallet.read().await.monitor_hash();
            managers.mempool = Some(MempoolManager::new(
                wallet.clone(),
                config.mempool_strategy,
                config.max_mempool_transactions,
                initial_hash,
                config.broadcast_config(),
            ));
        }

        Ok(managers)
    }

    /// Build the sync managers, resuming from wherever storage left off.
    pub(super) async fn build_sync_managers(
        &self,
        config: &ClientConfig,
        mode: &mut ChainMode,
    ) -> Result<SyncManagers<W>> {
        let storage = self.storage.lock().await;
        let engine = self.masternode_engine.as_ref();
        Self::build_managers(config, &storage, &self.wallet, engine, &self.sporks, mode).await
    }

    /// Opens the store's header chain for a run: the store's only header writer (DEC-2394).
    /// With masternodes on, the initial sync's driver runs on it, its requests sent on the
    /// client's network.
    pub(super) async fn open_chain(&self, config: &ClientConfig) -> Result<ChainRun> {
        let birth = Self::resolve_start_height(config, &self.wallet).await;
        let fail = Arc::clone(&self.fail_stop);
        let llmq = Arc::clone(&self.llmq_config);
        let setup = ChainHostSetup {
            #[cfg(test)]
            mn_probe: Some(self.mn_probe.clone()),
            #[cfg(any(test, feature = "test-utils"))]
            legacy_opens: Arc::clone(&self.legacy_opens),
            gens: self.chain_gens.clone(),
            ..ChainHostSetup::new(config.clone(), llmq, birth, fail, Arc::clone(&self.sporks))
        };
        let store = self.storage.lock().await.spv_store();
        let mut host = SpvChainHost::open(store.clone(), setup.clone()).await?;
        let net = MnNet {
            network: self.network.clone(),
            clock: Arc::clone(&config.clock),
            #[cfg(any(test, feature = "test-utils"))]
            log: Default::default(),
            #[cfg(any(test, feature = "test-utils"))]
            tie: None,
        };
        let mn = match config.enable_masternodes {
            true => host.drive_run(store, setup, net).map(Box::new),
            false => None,
        };
        let (fail, late) = (Arc::clone(&self.fail_stop), Arc::clone(&self.late_header_task));
        Ok(ChainRun::new(host, mn, fail, late))
    }

    /// The store a lagged ChainLock dispatch resyncs from without a masternode route: the
    /// metadata storage while `config` runs a ChainLock manager with ChainLocks on, so it can
    /// emit chainlocks. With none the dispatch does not resync a chainlock.
    pub(super) async fn chain_lock_resync_store(
        &self,
        config: &ClientConfig,
    ) -> Option<Arc<RwLock<PersistentMetadataStorage>>> {
        match self.masternode_engine {
            Some(_) if config.enable_masternodes && effective_chainlocks_enabled(config) => {
                Some(self.storage.lock().await.metadata())
            }
            _ => None,
        }
    }

    /// Start the sync managers, the network and the storage worker.
    pub(super) async fn start_sync(
        &self,
        config: &ClientConfig,
        mode: &mut ChainMode,
    ) -> Result<()> {
        let managers = self.build_sync_managers(config, mode).await?;

        // Start all sync tasks before connecting to the network to make sure initial connection
        // events are handled correctly in the sync coordinator.
        let network: Arc<dyn NetworkManager> = self.network.clone();
        if let Err(e) = self.sync_coordinator.lock().await.start(managers, &network).await {
            tracing::error!("Failed to start sync coordinator: {}", e);
            return Err(SpvError::Sync(e));
        }

        self.network.start().await;

        // Start persisting last, so a failed start leaves nothing to stop.
        self.storage.lock().await.start().await;

        Ok(())
    }

    /// Stop the SPV client. Returns once nothing the client started holds its
    /// storage any more, unless a storage job outlived the stop's wait. A failed stop is
    /// logged; [`try_stop`](Self::try_stop) returns it.
    pub async fn stop(&self) {
        if let Err(e) = self.try_stop().await {
            tracing::error!("Stopping the client: {e}");
        }
    }

    /// Stop the SPV client, returning a failed storage stop; the client is stopped either way.
    /// After a failed flush, what was stored since the last flush may be lost. After
    /// [`StopTimedOut`](crate::error::StorageError::StopTimedOut) the flush ran, but a storage
    /// job still holds the data directory: don't reopen or delete it until the job has ended.
    /// That job's write lands after the flush and may be lost.
    ///
    /// After [`HeaderTaskStopTimedOut`](crate::error::SyncError::HeaderTaskStopTimedOut) the
    /// header task did not end within 30 s and may still write: the fail-stop is tripped and the
    /// storage drain is skipped, so what was stored since the last flush may be lost. `run` and
    /// `clear_storage` fail the same way until the task has ended, `clear_storage` with nothing
    /// cleared. A later `try_stop` runs the skipped drain once it has.
    ///
    /// With masternodes on, an error the masternode sync's stop finds (its owner's fault, or its
    /// driver's) has tripped the fail-stop, and the stop returns it after the storage drain. The
    /// driver's error while the client runs instead ends the run, as any sync loop failure does:
    /// it trips the fail-stop, goes to `on_error` and the client stops itself.
    pub async fn try_stop(&self) -> Result<()> {
        let mut sync_loop = self.sync_loop.lock().await;
        let stopped = match sync_loop.take() {
            Some(running) => self.stop_locked(running).await,
            None => self.drain_after_late_header_task().await,
        };
        drop(sync_loop);

        // Joined under the lock, so a concurrent `stop` waits for them too. A
        // task only stops the loop that spawned it, which has already spawned
        // all it does, so none waits on a loop that waits on this lock.
        let mut tasks = self.detached_tasks.lock().await;
        while let Some(result) = tasks.join_next().await {
            if let Err(e) = result {
                tracing::warn!("Detached client task failed: {}", e);
            }
        }
        stopped
    }

    /// The storage drain a timed-out stop skipped, once its header task has ended.
    async fn drain_after_late_header_task(&self) -> Result<()> {
        if self.late_header_task.wait().await? {
            self.storage.lock().await.try_stop().await?;
        }
        Ok(())
    }

    /// Stop the client if its sync loop `loop_id` failed. A loop that was
    /// stopped or replaced by a later `run` in the meantime is left alone.
    pub(super) async fn stop_failed(&self, loop_id: u64) {
        let mut sync_loop = self.sync_loop.lock().await;
        if let Some(failed) = sync_loop.take_if(|running| running.id == loop_id) {
            if let Err(e) = self.stop_locked(failed).await {
                tracing::error!("Stopping the failed client: {e}");
            }
        }
    }

    /// Recover from a fork the sync loop `loop_id` detected at `fork_height`:
    /// stop the client, drop the stored chain and what the wallets recorded
    /// above the fork, and run again, so the client syncs onto the branch the
    /// network follows. A loop that was stopped or replaced in the meantime is
    /// left alone.
    ///
    /// Boxed because the client it runs again can recover from a fork too.
    pub(super) fn handle_fork(
        &self,
        fork_height: u32,
        loop_id: u64,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + '_>> {
        Box::pin(async move {
            let mut sync_loop = self.sync_loop.lock().await;
            let Some(forked) = sync_loop.take_if(|running| running.id == loop_id) else {
                return Ok(());
            };
            self.stop_locked(forked).await?;

            tracing::warn!("Fork at height {}, dropping the stored chain above it", fork_height);
            if let Err(e) = self.truncate_chain_above(fork_height).await {
                tracing::warn!("Fork at height {} not followed: {}", fork_height, e);
            }

            self.run_locked(&mut sync_loop).await
        })
    }

    /// Drops what the wallets, the stored chain and the masternode engine hold
    /// above `height`.
    ///
    /// The wallets go first: a wallet refusing the fork leaves storage as it
    /// is, and storage failing after them keeps the fork unstored, so it is
    /// detected and retried. The storage truncates the engine it shares with
    /// the client.
    async fn truncate_chain_above(
        &self,
        height: u32,
    ) -> std::result::Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.wallet.write().await.truncate_above(height)?;
        StorageManager::truncate_above(&mut *self.storage.lock().await, height).await?;
        Ok(())
    }

    /// Stop `sync_loop` and everything it drives, returning a failed storage flush. The caller
    /// holds the lock.
    pub(super) async fn stop_locked(
        &self,
        SyncLoop {
            id: _,
            task,
            shutdown,
            monitors,
            monitor_shutdown,
            mut chain,
        }: SyncLoop,
    ) -> Result<()> {
        // Stop the sync loop before tearing anything down so it cannot lock the
        // sync coordinator again. This prevents a tick from racing against the
        // shutdown below.
        self.running.store(false, Ordering::Release);
        shutdown.cancel();
        if let Err(e) = task.await {
            tracing::warn!("Sync loop task failed: {}", e);
        }

        // So a header step parked on a subscriber's pump returns (Q3).
        chain.stop_subscribers();

        // The masternode sync before the managers, so the lock arms close on the owner's
        // dropped sender, and its `sync_wal` before the storage stop.
        let masternodes_stopped = chain.stop_masternodes().await;

        // Shut down sync coordinator: signals cancellation and waits for manager
        // tasks to drain before we tear down the network and storage layers.
        if let Err(e) = self.sync_coordinator.lock().await.shutdown().await {
            tracing::warn!("Error shutting down sync coordinator: {}", e);
        }

        // Nothing writes the store after the header task. If it may still write, the stop
        // fails after the network and monitors, with no storage drain.
        let chain_stopped = chain.stop().await;

        // Stop the network
        self.network.stop().await;

        // Only now, so the handlers hear the peers the network just dropped.
        monitor_shutdown.cancel();
        for monitor in monitors {
            if let Err(e) = monitor.await {
                tracing::warn!("Event monitor task failed: {}", e);
            }
        }

        chain_stopped?;

        // Stop storage to ensure all data is persisted
        self.storage.lock().await.try_stop().await?;
        tracing::info!("Storage stopped - all data persisted");
        masternodes_stopped
    }

    /// Load wallet data from storage.
    pub(super) async fn load_wallet_data(&self) -> Result<()> {
        tracing::info!("Loading wallet data from storage...");

        let _wallet = self.wallet.read().await;

        // The wallet implementation is responsible for managing its own persistent state
        // The SPV client will notify it of new blocks/transactions through the WalletInterface
        tracing::info!("Wallet data loading is handled by the wallet implementation");

        Ok(())
    }
}

/// The client's one SPORK_19 instance (PLAN-r1 §2.2.4): `config`'s effective setting,
/// hard-wired on for mainnet.
pub(crate) fn chain_sporks(config: &ClientConfig, setup: &ChainSetup) -> Arc<StaticSporks> {
    Arc::new(StaticSporks::for_network(setup, Some(effective_chainlocks_enabled(config))))
}

pub(crate) fn effective_chainlocks_enabled(config: &ClientConfig) -> bool {
    if config.network == dashcore::Network::Mainnet {
        true
    } else {
        config
            .chainlocks_enabled
            .or_else(|| super::default_chainlocks_enabled(config.network))
            .unwrap_or(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::event_handler::{resync_chain_lock, ChainView};
    use crate::network::InboundMessage;
    use crate::storage::MetadataStorage;
    use crate::sync::{SyncEvent, SyncManager};
    use crate::test_utils::MockNetworkManager;
    use dashcore::bls_sig_utils::BLSSignature;
    use dashcore::ephemerealdata::chain_lock::ChainLock;
    use dashcore::network::message::NetworkMessage;
    use dashcore::sml::masternode_list::MasternodeList;
    use dashcore::BlockHash;
    use key_wallet::wallet::managed_wallet_info::ManagedWalletInfo;
    use key_wallet_manager::WalletManager;
    use tempfile::TempDir;

    /// Following a fork drops the masternode lists built above it, so they stop
    /// answering for blocks that left the chain.
    #[tokio::test]
    async fn following_a_fork_drops_the_masternode_lists_above_it() {
        let temp_dir = TempDir::new().unwrap();
        let mut config =
            ClientConfig::mainnet().without_filters().with_storage_path(temp_dir.path());
        config.start_from_height = Some(2_500_000);
        let wallet = Arc::new(RwLock::new(WalletManager::<ManagedWalletInfo>::new(config.network)));
        let client = DashSpvClient::new(config, MockNetworkManager::new(), wallet, vec![])
            .await
            .expect("client construction must succeed");
        let fork = 2_500_000;

        let engine = client.masternode_list_engine().expect("masternodes are enabled");
        for height in [fork - 1, fork, fork + 1, fork + 2] {
            let list = MasternodeList::empty(BlockHash::dummy(height), height);
            engine.write().await.masternode_lists.insert(height, list);
        }

        client.truncate_chain_above(fork).await.expect("nothing refuses the fork");

        let heights: Vec<_> = engine.read().await.masternode_lists.keys().copied().collect();
        assert_eq!(heights, vec![fork - 1, fork]);
    }

    #[tokio::test]
    async fn chainlock_switch_uses_client_manager_wiring() {
        async fn outcome(config: ClientConfig) -> (usize, bool) {
            let dir = TempDir::new().unwrap();
            let config = config.without_filters().with_storage_path(dir.path());
            let wallet =
                Arc::new(RwLock::new(WalletManager::<ManagedWalletInfo>::new(config.network)));
            let client = DashSpvClient::new(config, MockNetworkManager::new(), wallet, vec![])
                .await
                .unwrap();
            let config = client.config.read().await.clone();
            let mut mode = ChainMode::Headers(client.storage.lock().await.block_headers());
            let mut managers = client.build_sync_managers(&config, &mut mode).await.unwrap();
            let manager = managers.chainlock.as_mut().unwrap();
            let network: Arc<dyn NetworkManager> = client.network.clone();
            manager
                .handle_sync_event(
                    &SyncEvent::MasternodeStateUpdated {
                        height: 0,
                        qr_info_result: None,
                    },
                    &network,
                )
                .await
                .unwrap();
            let events = manager
                .handle_message(
                    "127.0.0.1:1".parse().unwrap(),
                    InboundMessage::new(NetworkMessage::CLSig(ChainLock {
                        block_height: 100,
                        block_hash: dashcore::BlockHash::all_zeros(),
                        signature: BLSSignature::from([0; 96]),
                    })),
                    &network,
                )
                .await
                .unwrap();
            (manager.verification_attempts(), !events.is_empty())
        }

        assert_eq!(
            outcome(ClientConfig::testnet().with_chainlocks_enabled(Some(false))).await,
            (0, false)
        );
        assert_eq!(outcome(ClientConfig::testnet()).await, (1, true));
        assert_eq!(outcome(ClientConfig::regtest()).await, (0, false));
        assert_eq!(
            outcome(ClientConfig::regtest().with_chainlocks_enabled(Some(true))).await,
            (1, true)
        );
        assert_eq!(
            outcome(ClientConfig::mainnet().with_chainlocks_enabled(Some(false))).await,
            (1, true)
        );
    }

    /// A lagged ChainLock dispatch reads the stored chainlock only where a ChainLock
    /// manager with ChainLocks on runs, the only source of the chainlocks it applies.
    #[tokio::test]
    async fn chain_lock_resync_reads_the_store_only_with_chain_locks_on() {
        async fn reads_with(
            config: ClientConfig,
            gate: impl FnOnce(ClientConfig) -> ClientConfig,
        ) -> bool {
            let dir = TempDir::new().unwrap();
            let config = config.without_filters().with_storage_path(dir.path());
            let wallet =
                Arc::new(RwLock::new(WalletManager::<ManagedWalletInfo>::new(config.network)));
            let client =
                DashSpvClient::new(config.clone(), MockNetworkManager::new(), wallet, vec![])
                    .await
                    .unwrap();
            client.chain_lock_resync_store(&gate(config)).await.is_some()
        }
        async fn reads(config: ClientConfig) -> bool {
            reads_with(config, |config| config).await
        }

        assert!(!reads(ClientConfig::testnet().with_chainlocks_enabled(Some(false))).await);
        assert!(reads(ClientConfig::testnet()).await);
        assert!(!reads(ClientConfig::regtest()).await);
        assert!(reads(ClientConfig::regtest().with_chainlocks_enabled(Some(true))).await);
        assert!(
            !reads(
                ClientConfig::regtest().with_chainlocks_enabled(Some(true)).without_masternodes()
            )
            .await
        );
        assert!(reads(ClientConfig::mainnet().with_chainlocks_enabled(Some(false))).await);
        assert!(!reads_with(ClientConfig::testnet(), |config| config.without_masternodes()).await);
    }

    /// Without a masternode route a lagged ChainLock dispatch resyncs from the metadata row, as
    /// the old engine's CL manager writes it.
    #[tokio::test]
    async fn without_a_masternode_route_the_chain_lock_resync_reads_the_row() {
        let lock = ChainLock {
            block_height: 100,
            block_hash: dashcore::BlockHash::all_zeros(),
            signature: BLSSignature::from([0; 96]),
        };
        for chain in [false, true] {
            let dir = TempDir::new().unwrap();
            let client = plain_client(&dir).await;
            let config = client.config.read().await.clone();
            let metadata = client.storage.lock().await.metadata();
            let bytes = serde_json::to_vec(&lock).unwrap();
            let key = crate::sync::BEST_CHAINLOCK_METADATA_STORAGE_KEY;
            metadata.write().await.store_metadata(key, &bytes).await.unwrap();
            let mode = if chain {
                ChainMode::Chain(client.open_chain(&config).await.unwrap())
            } else {
                ChainMode::Headers(client.storage.lock().await.block_headers())
            };
            assert!(mode.mn_route().is_none());
            let resync = mode.chain_lock_resync(metadata);
            let read = resync_chain_lock("test", Some(&resync)).await;
            assert_eq!(read, Some(lock.clone()), "chain {chain}");
            mode.stop().await.unwrap();
        }
    }

    /// A regtest client with no masternodes, on a fresh store.
    async fn plain_client(
        dir: &TempDir,
    ) -> DashSpvClient<WalletManager<ManagedWalletInfo>, MockNetworkManager> {
        let config = ClientConfig::regtest().without_masternodes().with_storage_path(dir.path());
        let wallet = Arc::new(RwLock::new(WalletManager::<ManagedWalletInfo>::new(config.network)));
        DashSpvClient::new(config, MockNetworkManager::new(), wallet, vec![]).await.unwrap()
    }

    /// DEC-2317: one `ChainMode` builds both the ChainLock dispatch's view and the filters
    /// manager's checkpoints, so neither follows the chain without the other.
    #[tokio::test]
    async fn one_switch_builds_the_dispatch_view_and_the_filters_checkpoints_together() {
        for chain in [false, true] {
            let dir = TempDir::new().unwrap();
            let client = plain_client(&dir).await;
            let config = client.config.read().await.clone();
            let mut mode = if chain {
                ChainMode::Chain(client.open_chain(&config).await.unwrap())
            } else {
                ChainMode::Headers(client.storage.lock().await.block_headers())
            };
            let view = mode.dispatch_view();
            let managers = client.build_sync_managers(&config, &mut mode).await.unwrap();
            let follows = managers.filters.as_ref().expect("filters on").follows_chain();
            assert_eq!(
                (matches!(view, ChainView::Chain(_)), follows),
                (chain, chain),
                "the dispatch view and the filters checkpoints, chain {chain}"
            );
            drop(managers);
            mode.stop().await.unwrap();
        }
    }

    /// Q-1: the client's blocks manager applies blocks under the filters manager's applied set,
    /// so neither applies a block the other has.
    #[tokio::test]
    async fn the_blocks_manager_shares_the_filters_managers_applied_set() {
        let dir = TempDir::new().unwrap();
        let client = plain_client(&dir).await;
        let config = client.config.read().await.clone();
        let mut mode = ChainMode::Chain(client.open_chain(&config).await.unwrap());
        let managers = client.build_sync_managers(&config, &mut mode).await.unwrap();
        let filters = managers.filters.as_ref().unwrap().applied.clone();
        let blocks = managers.blocks.as_ref().unwrap().applied.clone().expect("a chain");
        assert!(Arc::ptr_eq(&filters, &blocks));
        drop(managers);
        mode.stop().await.unwrap();
    }
}
