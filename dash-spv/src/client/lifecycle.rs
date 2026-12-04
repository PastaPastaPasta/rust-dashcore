//! Client lifecycle management.
//!
//! This module contains:
//! - Constructor (`new`)
//! - Shutdown logic (`stop`)
//! - Sync initiation (`start_sync`)
//! - Genesis block initialization
//! - Wallet data loading

use super::core::SyncLoop;
use super::core::SyncManagers;
use super::{ClientConfig, DashSpvClient, EventHandler};
use crate::chain::checkpoints::CheckpointManager;
use crate::error::{Result, SpvError};
use crate::network::NetworkManager;
use crate::sml_engine::MasternodeListEngine;
use crate::storage::{
    BlockHeaderStorage, DiskStorageManager, PersistentBlockHeaderStorage,
    PersistentMetadataStorage, StorageManager,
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

        // Detect and self-test the X11 backends before anything hashes (the genesis check below
        // is the first), whatever the log filter, and make a fallback visible (DEC-61).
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
        let mut storage = DiskStorageManager::new(&config).await?;

        let start_from_height = Self::resolve_start_height(&config, &wallet).await;

        // Initialize genesis block or checkpoint before creating managers,
        // so they can read the tip from storage during construction.
        Self::initialize_genesis_block(&config, start_from_height, &mut storage).await?;

        let masternode_engine = {
            if config.enable_masternodes {
                Some(storage.masternodes().read().await.engine())
            } else {
                None
            }
        };

        // Report the progress of the data already in storage before the first run.
        let initial_progress =
            Self::build_managers(&config, &storage, &wallet, masternode_engine.as_ref(), &sporks)
                .await?
                .progress();

        // Wrap storage in Arc<Mutex>
        let storage = Arc::new(Mutex::new(storage));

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
            sync_coordinator: Arc::new(Mutex::new(SyncCoordinator::new(initial_progress.clone()))),
            sync_loop: Arc::new(Mutex::new(None)),
            running: Arc::new(AtomicBool::new(false)),
            detached_tasks: Arc::new(Mutex::new(JoinSet::new())),
            event_handlers: Arc::new(event_handlers),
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

    /// Build the sync managers enabled by `config` on top of `storage`.
    async fn build_managers(
        config: &ClientConfig,
        storage: &DiskStorageManager,
        wallet: &Arc<RwLock<W>>,
        masternode_engine: Option<&Arc<RwLock<MasternodeListEngine<PersistentBlockHeaderStorage>>>>,
        sporks: &Arc<StaticSporks>,
    ) -> Result<SyncManagers<W>> {
        let mut managers: SyncManagers<W> = Managers::default();

        let checkpoint_manager = CheckpointManager::for_network(config.network);
        managers.block_headers = Some(
            BlockHeadersManager::new_with_chainlocks_enabled(
                storage.block_headers(),
                storage.metadata(),
                checkpoint_manager,
                config.network,
                effective_chainlocks_enabled(config),
            )
            .await?,
        );

        if config.enable_filters {
            managers.filter_headers = Some(
                FilterHeadersManager::new(storage.block_headers(), storage.filter_headers())
                    .await?
                    .with_chain(None),
            );
            managers.filters = Some(
                FiltersManager::new(
                    wallet.clone(),
                    storage.block_headers(),
                    storage.filter_headers(),
                    storage.filters(),
                    config
                        .start_from_height
                        .unwrap_or_else(|| config.network.hd_wallet_sync_floor()),
                )
                .await
                .with_chain(None),
            );
            managers.blocks = Some(
                BlocksManager::new(wallet.clone(), storage.block_headers(), storage.blocks())
                    .await
                    .with_chain(None),
            );
        }

        // Build masternode manager if enabled
        if let Some(masternode_list_engine) =
            masternode_engine.filter(|_| config.enable_masternodes)
        {
            managers.masternode = Some(
                MasternodesManager::new(
                    storage.block_headers(),
                    masternode_list_engine.clone(),
                    config.network,
                    Some(storage.masternodes()),
                )
                .await
                .with_chain(None),
            );
            managers.chainlock = Some(
                ChainLockManager::new_with_sporks(
                    storage.block_headers(),
                    storage.metadata(),
                    masternode_list_engine.clone(),
                    sporks.clone(),
                )
                .await,
            );
            if super::config::chainlocks_enabled_from_default(config) {
                tracing::info!("ChainLocks assumed enabled because sporks are not tracked");
            }
            managers.instantsend = Some(InstantSendManager::new(masternode_list_engine.clone()));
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
    async fn build_sync_managers(&self, config: &ClientConfig) -> Result<SyncManagers<W>> {
        let mut storage = self.storage.lock().await;
        let start_from_height = Self::resolve_start_height(config, &self.wallet).await;
        Self::initialize_genesis_block(config, start_from_height, &mut storage).await?;

        Self::build_managers(
            config,
            &storage,
            &self.wallet,
            self.masternode_engine.as_ref(),
            &self.sporks,
        )
        .await
    }

    /// The store a lagged ChainLock dispatch resyncs from: the metadata storage while
    /// `config` runs a ChainLock manager with ChainLocks on, so it can emit chainlocks.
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
    pub(super) async fn start_sync(&self, config: &ClientConfig) -> Result<()> {
        let managers = self.build_sync_managers(config).await?;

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
    pub async fn try_stop(&self) -> Result<()> {
        let mut sync_loop = self.sync_loop.lock().await;
        let stopped = match sync_loop.take() {
            Some(running) => self.stop_locked(running).await,
            None => Ok(()),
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

        // Shut down sync coordinator: signals cancellation and waits for manager
        // tasks to drain before we tear down the network and storage layers.
        if let Err(e) = self.sync_coordinator.lock().await.shutdown().await {
            tracing::warn!("Error shutting down sync coordinator: {}", e);
        }

        // Stop the network
        self.network.stop().await;

        // Only now, so the handlers hear the peers the network just dropped.
        monitor_shutdown.cancel();
        for monitor in monitors {
            if let Err(e) = monitor.await {
                tracing::warn!("Event monitor task failed: {}", e);
            }
        }

        // Stop storage to ensure all data is persisted
        self.storage.lock().await.try_stop().await?;
        tracing::info!("Storage stopped - all data persisted");
        Ok(())
    }

    /// Initialize genesis block or checkpoint in storage.
    ///
    /// Called before creating managers so they can read the tip during construction.
    async fn initialize_genesis_block(
        config: &ClientConfig,
        start_from_height: Option<u32>,
        storage: &mut DiskStorageManager,
    ) -> Result<()> {
        // Check if we already have any headers in storage
        let current_tip = storage.get_tip_height().await;

        if current_tip.is_some() {
            // We already have headers, genesis block should be at height 0
            tracing::debug!("Headers already exist in storage, skipping genesis initialization");
            return Ok(());
        }

        // Check if we should use a checkpoint instead of genesis
        if let Some(start_height) = start_from_height {
            let checkpoint_manager = CheckpointManager::for_network(config.network);

            // Find the best checkpoint at or before the requested height
            if let Some(checkpoint) = checkpoint_manager.last_checkpoint_before_height(start_height)
            {
                tracing::info!(
                    "🚀 Starting sync from checkpoint at height {} instead of genesis (requested start height: {})",
                    checkpoint.height(),
                    start_height
                );

                storage
                    .store_headers_at_height(checkpoint.headers(), checkpoint.start_height())
                    .await?;

                tracing::info!(
                    "✅ Initialized from checkpoint at height {}, skipping {} headers",
                    checkpoint.height(),
                    checkpoint.start_height()
                );

                return Ok(());
            }
        }

        // Get the genesis block hash for this network
        let genesis_hash = config.network.known_genesis_block_hash();

        tracing::info!(
            "Initializing genesis block for network {:?}: {}",
            config.network,
            genesis_hash
        );

        let genesis_header = dashcore::blockdata::constants::genesis_block(config.network).header;

        // Verify the header produces the expected genesis hash
        let calculated_hash = genesis_header.block_hash();
        if calculated_hash != genesis_hash {
            return Err(SpvError::Config(format!(
                "Genesis header hash mismatch! Expected: {}, Calculated: {}",
                genesis_hash, calculated_hash
            )));
        }

        tracing::debug!("Using genesis block header with hash: {}", calculated_hash);

        // Store the genesis header at height 0
        storage
            .store_headers(&[crate::types::HashedBlockHeader::from(genesis_header)])
            .await
            .map_err(SpvError::Storage)?;

        // Verify it was stored correctly
        let stored_height = storage.get_tip_height().await;
        tracing::info!(
            "✅ Genesis block initialized at height 0, storage reports tip height: {:?}",
            stored_height
        );

        Ok(())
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
    use crate::network::InboundMessage;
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
        let fork = client.tip_header().await.expect("anchored at the checkpoint").height();

        let engine = client.masternode_list_engine().expect("masternodes are enabled");
        for height in [fork - 1, fork, fork + 1, fork + 2] {
            let list = MasternodeList::empty(BlockHash::dummy(height), height);
            engine.write().await.masternode_lists.insert(height, list);
        }

        client.truncate_chain_above(fork).await.expect("nothing refuses the fork");

        let heights: Vec<_> = engine.read().await.masternode_lists.keys().copied().collect();
        assert_eq!(heights, vec![fork - 1, fork]);
    }

    /// Counts the warnings whose message contains `needle`.
    struct Warnings {
        needle: &'static str,
        seen: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl tracing::Subscriber for Warnings {
        fn register_callsite(
            &self,
            _: &'static tracing::Metadata<'static>,
        ) -> tracing::subscriber::Interest {
            tracing::subscriber::Interest::sometimes()
        }
        fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
            true
        }
        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn event(&self, event: &tracing::Event<'_>) {
            struct Message(String);
            impl tracing::field::Visit for Message {
                fn record_debug(
                    &mut self,
                    field: &tracing::field::Field,
                    value: &dyn std::fmt::Debug,
                ) {
                    if field.name() == "message" {
                        self.0 = format!("{value:?}");
                    }
                }
            }
            if *event.metadata().level() != tracing::Level::WARN {
                return;
            }
            let mut message = Message(String::new());
            event.record(&mut message);
            if message.0.contains(self.needle) {
                self.seen.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        }
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}
    }

    /// The reorg path used until the chain wiring follows a fork below the
    /// synced height of a wallet record written before the finality floor
    /// existed, when no ChainLock covers it: the wallet and the stored chain
    /// are truncated, and nothing warns that the fork was not followed.
    #[tokio::test]
    async fn a_fork_below_an_old_records_synced_height_is_followed() {
        let not_followed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let _counting = tracing::subscriber::set_default(Warnings {
            needle: "not followed",
            seen: Arc::clone(&not_followed),
        });
        tracing::callsite::rebuild_interest_cache();

        let temp_dir = TempDir::new().unwrap();
        let mut config = ClientConfig::mainnet()
            .without_filters()
            .without_masternodes()
            .with_storage_path(temp_dir.path());
        config.start_from_height = Some(2_500_000);
        let mut manager = WalletManager::<ManagedWalletInfo>::new(config.network);
        let wallet_id = manager
            .create_wallet_from_mnemonic(
                "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon \
                 abandon about",
                0,
                key_wallet::wallet::initialization::WalletAccountCreationOptions::Default,
            )
            .expect("wallet");
        let wallet = Arc::new(RwLock::new(manager));
        let client = DashSpvClient::new(config, MockNetworkManager::new(), wallet.clone(), vec![])
            .await
            .expect("client construction must succeed");
        let anchor = client.tip_header().await.expect("anchored at the checkpoint");
        let fork = anchor.height();
        let mut prev = *anchor.hash();
        let mut above = Vec::new();
        for nonce in 1..=5u32 {
            let header = dashcore::block::Header {
                prev_blockhash: prev,
                nonce,
                ..*anchor.header()
            };
            prev = header.block_hash();
            above.push(crate::types::HashedBlockHeader::from(header));
        }
        client.storage.lock().await.store_headers(&above).await.expect("stores the branch");
        assert_eq!(client.tip_header().await.unwrap().height(), fork + 5);
        {
            let mut wallet = wallet.write().await;
            let info = wallet.get_wallet_info_mut(&wallet_id).expect("wallet info");
            info.metadata.last_processed_height = fork + 5;
            info.metadata.synced_height = fork + 5;
            info.metadata.finality_floor = None;
            info.metadata.inherited_synced_height = None;
        }

        client.run().await.expect("client must start");
        let loop_id = client.sync_loop.lock().await.as_ref().expect("running").id;
        client.handle_fork(fork, loop_id).await.expect("recovers");

        assert_eq!(not_followed.load(std::sync::atomic::Ordering::Relaxed), 0);
        let metadata =
            wallet.read().await.get_wallet_info(&wallet_id).expect("wallet info").metadata.clone();
        assert_eq!((metadata.last_processed_height, metadata.synced_height), (fork, fork));
        assert_eq!(client.tip_header().await.unwrap().height(), fork);
        client.stop().await;
    }

    #[tokio::test]
    async fn chainlock_switch_uses_client_manager_wiring() {
        async fn outcome(config: ClientConfig) -> (usize, bool, bool) {
            let dir = TempDir::new().unwrap();
            let config = config.without_filters().with_storage_path(dir.path());
            let wallet =
                Arc::new(RwLock::new(WalletManager::<ManagedWalletInfo>::new(config.network)));
            let client = DashSpvClient::new(config, MockNetworkManager::new(), wallet, vec![])
                .await
                .unwrap();
            let config = client.config.read().await.clone();
            let mut managers = client.build_sync_managers(&config).await.unwrap();
            let header_gate = managers.block_headers.as_ref().unwrap().chainlocks_enabled();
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
            (manager.verification_attempts(), !events.is_empty(), header_gate)
        }

        assert_eq!(
            outcome(ClientConfig::testnet().with_chainlocks_enabled(Some(false))).await,
            (0, false, false)
        );
        assert_eq!(outcome(ClientConfig::testnet()).await, (1, true, true));
        assert_eq!(outcome(ClientConfig::regtest()).await, (0, false, false));
        assert_eq!(
            outcome(ClientConfig::regtest().with_chainlocks_enabled(Some(true))).await,
            (1, true, true)
        );
        assert_eq!(
            outcome(ClientConfig::mainnet().with_chainlocks_enabled(Some(false))).await,
            (1, true, true)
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
}
