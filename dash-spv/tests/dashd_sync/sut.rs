use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use dash_spv::client::config::MempoolStrategy;
use dash_spv::network::NetworkEvent;
use dash_spv::test_utils::{create_test_wallet, next_unused_receive_address, SYNC_TIMEOUT};
use dash_spv::{Network, ProgressPercentage, SyncProgress, SyncState};
use dashcore::{Address, Transaction, Txid};
use key_wallet::wallet::managed_wallet_info::wallet_info_interface::WalletInfoInterface;
use key_wallet::wallet::managed_wallet_info::ManagedWalletInfo;
use key_wallet_manager::{WalletId, WalletManager};
use tempfile::TempDir;
use tokio::sync::{broadcast, RwLock};

use super::helpers;
use super::rdashd_sut::RdashdSpv;
use super::setup::{
    client_has_transaction, create_and_start_client, create_test_config, ClientHandle, TestContext,
};

/// Backend selected by `SPV_IMPL`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum SpvImpl {
    InProcess,
    Rdashd(PathBuf),
}

impl SpvImpl {
    pub(super) fn from_env() -> Self {
        let spv_impl = std::env::var("SPV_IMPL").ok();
        let rdashd_path = std::env::var("RDASHD_PATH").ok();
        let dashd_front = std::env::var("DASHD_FRONT").ok();
        parse_spv_impl(spv_impl.as_deref(), rdashd_path.as_deref(), dashd_front.as_deref())
            .unwrap_or_else(|e| panic!("{e}"))
    }

    pub(super) fn is_rdashd(&self) -> bool {
        matches!(self, Self::Rdashd(_))
    }
}

fn parse_spv_impl(
    spv_impl: Option<&str>,
    rdashd_path: Option<&str>,
    dashd_front: Option<&str>,
) -> Result<SpvImpl, String> {
    match spv_impl {
        None | Some("dash-spv") => Ok(SpvImpl::InProcess),
        Some("rdashd") => {
            if let Some(front) = dashd_front.filter(|v| !v.is_empty()) {
                return Err(format!(
                    "SPV_IMPL=rdashd cannot be combined with DASHD_FRONT={front:?}; unset DASHD_FRONT"
                ));
            }
            let Some(path) = rdashd_path.filter(|v| !v.is_empty()) else {
                return Err(
                    "SPV_IMPL=rdashd requires RDASHD_PATH to be set (no fallback binary lookup)"
                        .to_owned(),
                );
            };
            Ok(SpvImpl::Rdashd(PathBuf::from(path)))
        }
        Some(other) => {
            Err(format!("SPV_IMPL must be unset, `dash-spv`, or `rdashd`, got {other:?}"))
        }
    }
}

/// Every test in `dashd_sync` that stays in-process under `SPV_IMPL=rdashd`, with its reason.
pub(super) const RDASHD_OUT: &[(&str, &str)] = &[
    (
        "tests_basic::test_sync_wallet_paid_past_the_gap_window_in_one_transaction",
        "needs WalletManager::take_persistence_receiver (TransactionDetected/BlockProcessed records); no RPC equivalent",
    ),
    (
        "tests_basic::sync_with_one_credit_per_manager",
        "scopes SUBSCRIPTION_CAP in-process and reads progress.blocks().downloaded()/processed(); no RPC equivalent",
    ),
    (
        "tests_basic::test_wallet_sync",
        "needs client.latest_coinbase(); no RPC equivalent and rdashd runs masternode sync",
    ),
    (
        "tests_basic::test_empty_wallet_manager_no_spurious_rescan",
        "needs SyncEvent::FiltersSyncComplete stream; no RPC equivalent",
    ),
    (
        "tests_restart::test_sync_restart_consistency",
        "needs NetworkEvent delivery after stop and corrupts on-disk header segments to assert StorageError::Corruption; no RPC equivalent",
    ),
    (
        "tests_restart::test_sync_with_multiple_restarts",
        "needs SyncEvent progress stream to pick restart points; no RPC equivalent",
    ),
    (
        "tests_restart::test_sync_restarts_same_client",
        "needs run() after stop() on one client object and SyncEvent::SyncComplete; no RPC equivalent",
    ),
    (
        "tests_restart::test_clear_storage_stops_running_client",
        "needs client.clear_storage(), is_running() and tip_header(); no RPC equivalent",
    ),
    (
        "tests_disconnect::test_sync_with_peer_disconnection",
        "picks disconnect points from the SyncEvent progress stream; no RPC equivalent",
    ),
    (
        "tests_disconnect::test_sync_with_peer_disconnection_non_exclusive",
        "needs a non-exclusive configured peer (-connect is exclusive in SPV mode) and the SyncEvent stream",
    ),
    (
        "tests_fork::test_sync_follows_reorg",
        "signs with the client wallet (build_and_sign), reads ChainTruncated events, PeerTracker and tip_header(); no RPC equivalent",
    ),
    (
        "tests_handshake::handshake_matches_core_outbound_against_dashd",
        "sets TransportPreference::V1Only through a sole Relay peer and asserts PeerTracker.connected == 1; no RPC equivalent",
    ),
    (
        "tests_handshake::k4_takes_our_ping_and_pong_in_either_order",
        "unit test of the local handshake frame checker; no SPV client",
    ),
    (
        "tests_handshake::k4_names_a_missing_ping",
        "unit test of the local handshake frame checker; no SPV client",
    ),
    (
        "tests_handshake::handshake_completes_over_v2_against_dashd",
        "sets TransportPreference::V2Only through a sole Relay peer (rdashd -spv has no V2Only switch) and asserts PeerTracker.connected == 1",
    ),
    (
        "tests_slow_peer::a_slow_peer_is_kept_through_its_first_round_trip",
        "replaces the sole peer with a Relay and asserts PeerTracker.connected == 1 and exact peer set; no RPC equivalent",
    ),
    (
        "tests_transaction::test_rescan_re_emits_a_record_grown_past_its_first_window",
        "needs WalletManager::take_persistence_receiver (BlockProcessed.updated); no RPC equivalent",
    ),
    (
        "tests_transaction::test_spend_change_balance",
        "signs with the client wallet (build_and_sign)",
    ),
    (
        "tests_transaction::test_concurrent_builds_do_not_double_spend",
        "signs with the client wallet (build_and_sign)",
    ),
    (
        "tests_transaction::test_spend_incoming_balance",
        "signs with the client wallet (build_and_sign)",
    ),
    (
        "tests_transaction::test_drain_account_into_another",
        "signs with the client wallet and needs a BIP32 account no -spvwallet form creates",
    ),
    (
        "tests_mempool::test_broadcast_transaction_network_acceptance",
        "needs broadcast_transaction_and_wait's BroadcastResult; sendrawtransaction returns only a txid",
    ),
    (
        "tests_multi_wallet::test_wallet_added_at_runtime_catches_up",
        "needs client.wallet() write access to add wallets at runtime; rdashd takes one -spvwallet",
    ),
    (
        "tests_multi_wallet::test_runtime_add_shared_block_two_wallets",
        "needs client.wallet() write access to add wallets at runtime; rdashd takes one -spvwallet",
    ),
    (
        "tests_multi_wallet::test_runtime_add_during_initial_sync",
        "needs client.wallet() write access to add wallets at runtime; rdashd takes one -spvwallet",
    ),
    (
        "tests_multi_wallet::test_runtime_add_with_tip_advance_during_rescan",
        "needs client.wallet() write access to add wallets at runtime; rdashd takes one -spvwallet",
    ),
    (
        "tests_multi_wallet::test_ensure_wallet_already_loaded_and_missing",
        "tests the dashd fixture; no SPV client",
    ),
    (
        "tests_multi_wallet::test_wallet_added_below_synced_wallet",
        "needs two wallets in one manager and DiskStorageManager checkpoint seeding",
    ),
    (
        "tests_multi_wallet::test_legacy_seeded_store_resets_to_the_start_height_anchor",
        "needs ClientConfig::start_from_height, client.legacy_opens() and DiskStorageManager; no RPC equivalent",
    ),
    (
        "tests_multi_wallet::test_wallet_born_below_the_anchor_gets_its_history",
        "rdashd refuses a wallet born below the store start by design and test reads DiskStorageManager",
    ),
    (
        "tests_node_start::start_moves_to_fresh_ports_when_its_p2p_port_is_taken",
        "tests the dashd fixture; no SPV client",
    ),
    (
        "tests_node_start::start_moves_to_fresh_ports_when_its_rpc_port_is_taken",
        "tests the dashd fixture; no SPV client",
    ),
    (
        "tests_node_start::start_fails_at_once_when_dashd_exits_for_another_reason",
        "tests the dashd fixture; no SPV client",
    ),
];

/// Returns `true` (and prints the reason) when `SPV_IMPL=rdashd` is active for an out test.
pub(super) fn check_out_under_rdashd() -> bool {
    if !SpvImpl::from_env().is_rdashd() {
        return false;
    }
    let thread = std::thread::current();
    let full = thread.name().expect("test thread has a name");
    let mut parts = full.split("::");
    let key = match (parts.next(), parts.next()) {
        (Some(module), Some(func)) => format!("{module}::{func}"),
        _ => full.to_owned(),
    };
    let reason = RDASHD_OUT
        .iter()
        .find(|(name, _)| *name == key)
        .unwrap_or_else(|| panic!("out_under_rdashd! called from unlisted test {key}"))
        .1;
    println!("[rdashd-out] {full}: {reason}");
    true
}

macro_rules! out_under_rdashd {
    () => {
        if crate::sut::check_out_under_rdashd() {
            return;
        }
    };
}

/// What the ported tests read of `SyncProgress`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Progress {
    pub(super) headers: u32,
    pub(super) filter_headers: u32,
    pub(super) filters_committed: u32,
    pub(super) synced: bool,
    pub(super) mempool_synced: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct WalletBalance {
    pub(super) spendable: u64,
    pub(super) immature: u64,
}

/// Client state captured at `stop`: read after stop (in-process) or right before `stop` RPC (rdashd).
#[derive(Clone, Debug)]
pub(super) struct Stopped {
    pub(super) progress: Progress,
    pub(super) txids: HashSet<Txid>,
    pub(super) transaction_count: usize,
    pub(super) spendable: u64,
}

pub(super) enum WalletWait {
    MempoolTx,
    SyncedHeight(u32),
}

#[derive(Debug)]
pub(super) enum WalletSeen {
    MempoolTx(Txid),
    SyncedHeight(u32),
}

#[derive(Clone, Debug)]
pub(super) enum PeerWait {
    Connected,
    Disconnected(Option<SocketAddr>),
    AllDisconnected(Vec<SocketAddr>),
}

pub(super) enum WalletSrc<'a> {
    Ctx,
    Mnemonic(&'a str),
}

pub(super) enum StorageSrc {
    Ctx,
    Fresh,
}

pub(super) struct Spawn<'a> {
    pub(super) wallet: WalletSrc<'a>,
    pub(super) storage: StorageSrc,
    pub(super) extra_peers: Vec<SocketAddr>,
    pub(super) mempool: MempoolStrategy,
}

impl<'a> Spawn<'a> {
    pub(super) fn ctx() -> Self {
        Self {
            wallet: WalletSrc::Ctx,
            storage: StorageSrc::Ctx,
            extra_peers: Vec::new(),
            mempool: MempoolStrategy::FetchAll,
        }
    }

    pub(super) fn mnemonic(mnemonic: &'a str) -> Self {
        Self {
            wallet: WalletSrc::Mnemonic(mnemonic),
            storage: StorageSrc::Ctx,
            extra_peers: Vec::new(),
            mempool: MempoolStrategy::FetchAll,
        }
    }

    pub(super) fn mempool(strategy: MempoolStrategy) -> Self {
        Self {
            wallet: WalletSrc::Ctx,
            storage: StorageSrc::Fresh,
            extra_peers: Vec::new(),
            mempool: strategy,
        }
    }
}

#[async_trait]
pub(super) trait SpvUnderTest: Send {
    async fn stop(self: Box<Self>) -> Stopped;
    async fn wait_progress(
        &mut self,
        pred: &(dyn for<'p> Fn(&'p Progress) -> bool + Send + Sync),
        timeout: Duration,
    ) -> Result<Progress, Progress>;
    async fn wait_synced(&mut self, target: u32) {
        let ok = |p: &Progress| p.synced && p.headers >= target && p.filters_committed >= target;
        if let Err(last) = self.wait_progress(&ok, SYNC_TIMEOUT).await {
            panic!("Timeout waiting for sync to height {target}: {last:?}");
        }
    }
    async fn balance(&self) -> WalletBalance;
    async fn transaction_count(&self) -> usize;
    async fn has_transaction(&self, txid: &Txid) -> bool;
    async fn receive_address(&self) -> Address;
    async fn wait_wallet(&mut self, what: WalletWait, timeout: Duration) -> Option<WalletSeen>;
    async fn wait_peer(&mut self, what: PeerWait, timeout: Duration) -> bool;
    fn skip_peer_events(&mut self);
    async fn broadcast(&self, tx: &Transaction) -> Result<Txid, String>;
}

fn progress_of(p: &SyncProgress) -> Progress {
    Progress {
        headers: p.headers().ok().map(|h| h.current_height()).unwrap_or(0),
        filter_headers: p.filter_headers().ok().map(|f| f.current_height()).unwrap_or(0),
        filters_committed: p.filters().ok().map(|f| f.committed_height()).unwrap_or(0),
        synced: p.is_synced(),
        mempool_synced: p.mempool().ok().is_some_and(|m| m.state() == SyncState::Synced),
    }
}

struct InProcess {
    handle: ClientHandle,
    wallet: Arc<RwLock<WalletManager<ManagedWalletInfo>>>,
    wallet_id: WalletId,
    connected_peers: HashSet<SocketAddr>,
    _storage: Option<TempDir>,
}

impl InProcess {
    fn apply_network_event(&mut self, event: &NetworkEvent) {
        match event {
            NetworkEvent::PeerConnected(addr) => {
                self.connected_peers.insert(*addr);
            }
            NetworkEvent::PeerDisconnected(addr) => {
                self.connected_peers.remove(addr);
            }
            NetworkEvent::PeersUpdated {
                addresses,
                ..
            } => {
                self.connected_peers = addresses.iter().copied().collect();
            }
            _ => {}
        }
    }
}

#[async_trait]
impl SpvUnderTest for InProcess {
    async fn stop(mut self: Box<Self>) -> Stopped {
        self.handle.stop_checked().await;
        let progress = progress_of(&self.handle.client.progress().await);
        let (txids, transaction_count, spendable) = {
            let reader = self.wallet.read().await;
            let info = reader.get_wallet_info(&self.wallet_id).expect("Wallet info not found");
            let mut txids = HashSet::new();
            for account in info.accounts().all_accounts() {
                txids.extend(account.transactions().keys().copied());
            }
            for tx in info.immature_transactions() {
                txids.insert(tx.txid());
            }
            let transaction_count = info
                .accounts()
                .all_accounts()
                .iter()
                .flat_map(|a| a.transactions().keys())
                .collect::<HashSet<_>>()
                .len();
            let spendable = reader
                .get_wallet_balance(&self.wallet_id)
                .expect("Failed to get wallet balance")
                .spendable();
            (txids, transaction_count, spendable)
        };
        self.handle.shutdown().await;
        Stopped {
            progress,
            txids,
            transaction_count,
            spendable,
        }
    }

    async fn wait_progress(
        &mut self,
        pred: &(dyn for<'p> Fn(&'p Progress) -> bool + Send + Sync),
        timeout: Duration,
    ) -> Result<Progress, Progress> {
        let deadline = tokio::time::sleep(timeout);
        tokio::pin!(deadline);
        loop {
            let snap = progress_of(&self.handle.progress_receiver.borrow_and_update());
            if pred(&snap) {
                return Ok(snap);
            }
            tokio::select! {
                _ = &mut deadline => {
                    return Err(progress_of(&self.handle.progress_receiver.borrow()));
                }
                changed = self.handle.progress_receiver.changed() => {
                    if changed.is_err() {
                        return Err(progress_of(&self.handle.progress_receiver.borrow()));
                    }
                }
            }
        }
    }

    async fn balance(&self) -> WalletBalance {
        let reader = self.wallet.read().await;
        let bal = reader.get_wallet_balance(&self.wallet_id).expect("Failed to get wallet balance");
        WalletBalance {
            spendable: bal.spendable(),
            immature: bal.immature(),
        }
    }

    async fn transaction_count(&self) -> usize {
        helpers::count_wallet_transactions(&self.wallet, &self.wallet_id).await
    }

    async fn has_transaction(&self, txid: &Txid) -> bool {
        client_has_transaction(&self.handle.client, &self.wallet_id, txid).await
    }

    async fn receive_address(&self) -> Address {
        next_unused_receive_address(&self.wallet, &self.wallet_id).await
    }

    async fn wait_wallet(&mut self, what: WalletWait, timeout: Duration) -> Option<WalletSeen> {
        match what {
            WalletWait::MempoolTx => {
                helpers::wait_for_mempool_tx(&mut self.handle.wallet_event_receiver, timeout)
                    .await
                    .map(WalletSeen::MempoolTx)
            }
            WalletWait::SyncedHeight(target) => {
                if timeout >= SYNC_TIMEOUT {
                    helpers::wait_for_wallet_synced(&self.wallet, &self.wallet_id, target).await;
                    Some(WalletSeen::SyncedHeight(target))
                } else {
                    tokio::time::timeout(
                        timeout,
                        helpers::wait_for_wallet_synced(&self.wallet, &self.wallet_id, target),
                    )
                    .await
                    .ok()
                    .map(|()| WalletSeen::SyncedHeight(target))
                }
            }
        }
    }

    async fn wait_peer(&mut self, what: PeerWait, timeout: Duration) -> bool {
        let deadline = tokio::time::sleep(timeout);
        tokio::pin!(deadline);
        match what {
            PeerWait::Connected => loop {
                tokio::select! {
                    _ = &mut deadline => return false,
                    res = self.handle.network_event_receiver.recv() => match res {
                        Ok(event) => {
                            self.apply_network_event(&event);
                            if matches!(event, NetworkEvent::PeerConnected(_)) {
                                return true;
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => return false,
                    }
                }
            },
            PeerWait::Disconnected(target) => loop {
                tokio::select! {
                    _ = &mut deadline => return false,
                    res = self.handle.network_event_receiver.recv() => match res {
                        Ok(event) => {
                            self.apply_network_event(&event);
                            if matches!(
                                event,
                                NetworkEvent::PeerDisconnected(addr)
                                    if target.is_none_or(|t| t == addr)
                            ) {
                                return true;
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => return false,
                    }
                }
            },
            PeerWait::AllDisconnected(addrs) => {
                loop {
                    match self.handle.network_event_receiver.try_recv() {
                        Ok(event) => self.apply_network_event(&event),
                        Err(broadcast::error::TryRecvError::Lagged(_)) => continue,
                        Err(_) => break,
                    }
                }
                let wanted: HashSet<SocketAddr> = addrs.into_iter().collect();
                let mut remaining: HashSet<SocketAddr> =
                    wanted.iter().copied().filter(|a| self.connected_peers.contains(a)).collect();
                while !remaining.is_empty() {
                    tokio::select! {
                        _ = &mut deadline => return false,
                        res = self.handle.network_event_receiver.recv() => match res {
                            Ok(event) => {
                                self.apply_network_event(&event);
                                match event {
                                    NetworkEvent::PeerDisconnected(addr) => {
                                        remaining.remove(&addr);
                                    }
                                    NetworkEvent::PeerConnected(addr) if wanted.contains(&addr) => {
                                        remaining.insert(addr);
                                    }
                                    _ => {}
                                }
                            }
                            Err(broadcast::error::RecvError::Lagged(_)) => continue,
                            Err(broadcast::error::RecvError::Closed) => return false,
                        }
                    }
                }
                true
            }
        }
    }

    fn skip_peer_events(&mut self) {
        loop {
            match self.handle.network_event_receiver.try_recv() {
                Ok(event) => self.apply_network_event(&event),
                Err(broadcast::error::TryRecvError::Lagged(_)) => continue,
                Err(_) => break,
            }
        }
    }

    async fn broadcast(&self, tx: &Transaction) -> Result<Txid, String> {
        self.handle
            .client
            .broadcast_transaction(tx)
            .await
            .map(|()| tx.txid())
            .map_err(|e| e.to_string())
    }
}

impl TestContext {
    pub(super) async fn spawn(&self, spawn: Spawn<'_>) -> Option<Box<dyn SpvUnderTest>> {
        match SpvImpl::from_env() {
            SpvImpl::InProcess => Some(self.spawn_in_process(spawn).await),
            SpvImpl::Rdashd(binary) => {
                if spawn.mempool == MempoolStrategy::BloomFilter {
                    return None;
                }
                let datadir = match spawn.storage {
                    StorageSrc::Ctx => Some(self.storage_dir.path().join("rdashd")),
                    StorageSrc::Fresh => None,
                };
                let mnemonic = match spawn.wallet {
                    WalletSrc::Ctx => self.dashd.wallet.mnemonic.as_str(),
                    WalletSrc::Mnemonic(m) => m,
                };
                let mut peers = vec![self.dashd.addr];
                peers.extend(spawn.extra_peers);
                let sut = RdashdSpv::spawn(&binary, datadir, mnemonic, &peers)
                    .await
                    .unwrap_or_else(|e| panic!("{e}"));
                Some(Box::new(sut))
            }
        }
    }

    async fn spawn_in_process(&self, spawn: Spawn<'_>) -> Box<dyn SpvUnderTest> {
        let (mut config, temp_storage) = match spawn.storage {
            StorageSrc::Ctx => (self.client_config.clone(), None),
            StorageSrc::Fresh => {
                let dir = TempDir::new().expect("Failed to create client temp dir");
                let cfg = create_test_config(dir.path().to_path_buf(), self.dashd.addr);
                (cfg, Some(dir))
            }
        };
        config.mempool_strategy = spawn.mempool;
        for peer in spawn.extra_peers {
            config.add_peer(peer);
        }

        let (wallet, wallet_id) = match (spawn.wallet, &temp_storage) {
            (WalletSrc::Ctx, None) => (Arc::clone(&self.wallet), self.wallet_id),
            (WalletSrc::Ctx, Some(_)) => {
                create_test_wallet(&self.dashd.wallet.mnemonic, Network::Regtest)
            }
            (WalletSrc::Mnemonic(m), _) => create_test_wallet(m, Network::Regtest),
        };

        let handle = create_and_start_client(&config, Arc::clone(&wallet)).await;
        Box::new(InProcess {
            handle,
            wallet,
            wallet_id,
            connected_peers: HashSet::new(),
            _storage: temp_storage,
        })
    }

    pub(super) fn assert_stopped_synced(&self, stopped: &Stopped, tip: u32) {
        assert_eq!(stopped.progress.headers, tip, "Header height mismatch");
        assert_eq!(stopped.progress.filter_headers, tip, "Filter header height mismatch");

        let spv_txids: HashSet<String> = stopped.txids.iter().map(ToString::to_string).collect();
        let expected_txids: HashSet<String> = self
            .dashd
            .wallet
            .transactions
            .iter()
            .filter_map(|tx| tx.get("txid").and_then(|v| v.as_str()).map(String::from))
            .collect();

        let missing: Vec<_> = expected_txids.difference(&spv_txids).collect();
        let extra: Vec<_> = spv_txids.difference(&expected_txids).collect();
        assert!(
            missing.is_empty(),
            "SPV wallet is missing {} transactions: {:?}",
            missing.len(),
            missing
        );
        assert!(
            extra.is_empty(),
            "SPV wallet has {} unexpected transactions: {:?}",
            extra.len(),
            extra
        );

        let expected_balance = self.dashd.wallet.utxo_balance();
        assert_eq!(stopped.spendable, expected_balance, "Wallet balance mismatch");
        tracing::info!(
            "Wallet validation passed: {} transactions, balance={}",
            spv_txids.len(),
            stopped.spendable
        );
    }
}

/// Waits for the wallet's `synced_height` to reach `target`.
pub(super) async fn wait_wallet_synced(client: &mut dyn SpvUnderTest, target: u32) {
    match client.wait_wallet(WalletWait::SyncedHeight(target), SYNC_TIMEOUT).await {
        Some(WalletSeen::SyncedHeight(got)) => {
            assert!(got >= target, "wallet synced_height {got} < {target}");
        }
        other => panic!("wallet did not reach synced_height {target}: {other:?}"),
    }
}

/// Spawns the FetchAll client and, on backends that support it, the BloomFilter peer.
pub(super) async fn spawn_both(
    ctx: &TestContext,
    extra_peers: Vec<SocketAddr>,
) -> (Box<dyn SpvUnderTest>, Option<Box<dyn SpvUnderTest>>) {
    let mut fa_spawn = Spawn::mempool(MempoolStrategy::FetchAll);
    fa_spawn.extra_peers = extra_peers.clone();
    let mut bf_spawn = Spawn::mempool(MempoolStrategy::BloomFilter);
    bf_spawn.extra_peers = extra_peers;
    let fa = ctx.spawn(fa_spawn).await.expect("FetchAll client");
    let bf = ctx.spawn(bf_spawn).await;
    (fa, bf)
}

pub(super) async fn wait_synced_both(
    a: &mut dyn SpvUnderTest,
    b: Option<&mut (dyn SpvUnderTest + 'static)>,
    target: u32,
) {
    match b {
        Some(b) => {
            tokio::join!(a.wait_synced(target), b.wait_synced(target));
        }
        None => a.wait_synced(target).await,
    }
}

pub(super) async fn wait_mempool_synced_both(
    a: &mut dyn SpvUnderTest,
    b: Option<&mut (dyn SpvUnderTest + 'static)>,
) {
    let pred = |p: &Progress| p.mempool_synced;
    let timeout = Duration::from_secs(30);
    match b {
        Some(b) => {
            let (ra, rb) =
                tokio::join!(a.wait_progress(&pred, timeout), b.wait_progress(&pred, timeout));
            assert!(ra.is_ok(), "Client A: expected mempool to reach Synced state: {ra:?}");
            assert!(rb.is_ok(), "Client B: expected mempool to reach Synced state: {rb:?}");
        }
        None => {
            let ra = a.wait_progress(&pred, timeout).await;
            assert!(ra.is_ok(), "Client A: expected mempool to reach Synced state: {ra:?}");
        }
    }
}

pub(super) async fn wait_mempool_tx_both(
    a: &mut dyn SpvUnderTest,
    b: Option<&mut (dyn SpvUnderTest + 'static)>,
    timeout: Duration,
) -> Option<Txid> {
    let extract = |seen| match seen {
        Some(WalletSeen::MempoolTx(txid)) => Some(txid),
        _ => None,
    };
    match b {
        Some(b) => {
            let (ra, rb) = tokio::join!(
                a.wait_wallet(WalletWait::MempoolTx, timeout),
                b.wait_wallet(WalletWait::MempoolTx, timeout),
            );
            match (extract(ra), extract(rb)) {
                (Some(ta), Some(tb)) => {
                    assert_eq!(ta, tb, "Clients detected different txids");
                    Some(ta)
                }
                (None, None) => None,
                (ta, tb) => panic!("Strategy mismatch: client_a={ta:?}, client_b={tb:?}"),
            }
        }
        None => extract(a.wait_wallet(WalletWait::MempoolTx, timeout).await),
    }
}

pub(super) async fn wait_mempool_txs_both(
    a: &mut dyn SpvUnderTest,
    b: Option<&mut (dyn SpvUnderTest + 'static)>,
    count: usize,
    timeout: Duration,
) -> HashSet<Txid> {
    async fn collect_n(
        client: &mut dyn SpvUnderTest,
        count: usize,
        timeout: Duration,
    ) -> HashSet<Txid> {
        let mut txids = HashSet::new();
        for _ in 0..count {
            let Some(WalletSeen::MempoolTx(txid)) =
                client.wait_wallet(WalletWait::MempoolTx, timeout).await
            else {
                panic!("Expected TransactionDetected event");
            };
            txids.insert(txid);
        }
        txids
    }

    match b {
        Some(b) => {
            let (ta, tb) = tokio::join!(collect_n(a, count, timeout), collect_n(b, count, timeout));
            assert_eq!(ta, tb, "Clients detected different txid sets");
            ta
        }
        None => collect_n(a, count, timeout).await,
    }
}

pub(super) async fn assert_no_mempool_tx_both(
    a: &mut dyn SpvUnderTest,
    b: Option<&mut (dyn SpvUnderTest + 'static)>,
    wait: Duration,
) {
    if let Some(txid) = wait_mempool_tx_both(a, b, wait).await {
        panic!("Unexpected TransactionDetected event with txid: {txid}");
    }
}

pub(super) async fn wait_peer_both(
    a: &mut dyn SpvUnderTest,
    b: Option<&mut (dyn SpvUnderTest + 'static)>,
    what: PeerWait,
    timeout: Duration,
) -> bool {
    match b {
        Some(b) => {
            let (ra, rb) =
                tokio::join!(a.wait_peer(what.clone(), timeout), b.wait_peer(what, timeout));
            ra && rb
        }
        None => a.wait_peer(what, timeout).await,
    }
}

pub(super) async fn stop_both(a: Box<dyn SpvUnderTest>, b: Option<Box<dyn SpvUnderTest>>) {
    a.stop().await;
    if let Some(b) = b {
        b.stop().await;
    }
}

/// Discovers every test function (`module::fn_name -> body`) across `tests_*.rs` in `dir`.
fn discover_suite_tests(dir: &Path) -> BTreeMap<String, String> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("read {}: {e}", dir.display()))
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("tests_") && n.ends_with(".rs"))
        })
        .collect();
    files.sort();

    let mut tests = BTreeMap::new();
    for path in files {
        let module = path.file_stem().unwrap().to_str().unwrap().to_owned();
        let src = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
        for (name, body) in extract_test_functions(&src) {
            tests.insert(format!("{module}::{name}"), body);
        }
    }
    tests
}

fn extract_test_functions(src: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut depth: i32 = 0;
    let mut attr_brackets: i32 = 0;
    let mut in_block_comment = false;
    let mut in_string = false;
    let mut pending_test = false;
    let mut current: Option<(String, String, bool)> = None;

    for line in src.lines() {
        let trimmed = line.trim();
        let start_depth = depth;

        if start_depth == 0 && !in_block_comment && current.is_none() {
            if attr_brackets > 0 || trimmed.starts_with("#[") {
                if trimmed.contains("test]")
                    || trimmed.contains("test(")
                    || trimmed.contains("test_case(")
                {
                    pending_test = true;
                }
                for b in trimmed.bytes() {
                    match b {
                        b'[' => attr_brackets += 1,
                        b']' => attr_brackets = (attr_brackets - 1).max(0),
                        _ => {}
                    }
                }
            } else if pending_test {
                if let Some(rest) =
                    trimmed.strip_prefix("async fn ").or_else(|| trimmed.strip_prefix("fn "))
                {
                    let name = rest.split(['(', '<', ' ']).next().unwrap_or("").to_owned();
                    pending_test = false;
                    current = Some((name, String::new(), false));
                } else if !trimmed.is_empty() && !trimmed.starts_with("//") {
                    pending_test = false;
                }
            }
        }

        if let Some((_, ref mut body, _)) = current {
            body.push_str(line);
            body.push('\n');
        }

        depth = update_brace_depth(line, depth, &mut in_block_comment, &mut in_string);
        let done = if let Some((_, _, opened)) = current.as_mut() {
            if depth > 0 {
                *opened = true;
            }
            *opened && depth == 0
        } else {
            false
        };
        if done {
            let (name, body, _) = current.take().unwrap();
            out.push((name, body));
        }
    }
    out
}

fn update_brace_depth(
    line: &str,
    mut depth: i32,
    in_block_comment: &mut bool,
    in_string: &mut bool,
) -> i32 {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if *in_block_comment {
            if i + 1 < bytes.len() && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                *in_block_comment = false;
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if *in_string {
            if bytes[i] == b'\\' {
                i += 2;
                continue;
            }
            if bytes[i] == b'"' {
                *in_string = false;
            }
            i += 1;
            continue;
        }
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            break;
        }
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            *in_block_comment = true;
            i += 2;
            continue;
        }
        match bytes[i] {
            b'"' => *in_string = true,
            b'\'' => {
                // Skip simple char literals like `'{'` or `'\''` without confusing lifetimes.
                if i + 2 < bytes.len() && bytes[i + 1] != b'\\' && bytes[i + 2] == b'\'' {
                    i += 3;
                    continue;
                }
                if i + 3 < bytes.len() && bytes[i + 1] == b'\\' && bytes[i + 3] == b'\'' {
                    i += 4;
                    continue;
                }
            }
            b'{' => depth += 1,
            b'}' => depth -= 1,
            _ => {}
        }
        i += 1;
    }
    depth
}

fn verify_classification(
    tests: &BTreeMap<String, String>,
    out_list: &[(&str, &str)],
) -> Result<(usize, usize), Vec<String>> {
    let mut errors = Vec::new();
    let mut out_set = BTreeSet::new();

    for &(name, reason) in out_list {
        if !out_set.insert(name) {
            errors.push(format!("duplicate RDASHD_OUT entry: {name}"));
        }
        if reason.trim().is_empty() {
            errors.push(format!("empty RDASHD_OUT reason for: {name}"));
        }
        if !tests.contains_key(name) {
            errors.push(format!("RDASHD_OUT entry does not exist in suite: {name}"));
        }
    }

    let mut in_count = 0usize;
    let mut out_count = 0usize;
    for (name, body) in tests {
        let has_out_guard = body.contains("out_under_rdashd!");
        if out_set.contains(name.as_str()) {
            out_count += 1;
            if !has_out_guard {
                errors.push(format!("RDASHD_OUT test missing out_under_rdashd!(): {name}"));
            }
        } else {
            in_count += 1;
            if has_out_guard {
                errors.push(format!(
                    "test calls out_under_rdashd!() but is not in RDASHD_OUT: {name}"
                ));
            }
            let uses_sut = body.contains(".spawn(") || body.contains("spawn_both(");
            if !uses_sut {
                errors.push(format!(
                    "unlisted test is neither ported to SpvUnderTest nor in RDASHD_OUT: {name}"
                ));
            }
            for forbidden in [
                "spawn_new_client(",
                "spawn_client(",
                "create_and_start_client(",
                "DashSpvClient::",
            ] {
                if body.contains(forbidden) {
                    errors.push(format!(
                        "ported test still calls in-process API `{forbidden}`: {name}"
                    ));
                }
            }
        }
    }

    if errors.is_empty() {
        Ok((in_count, out_count))
    } else {
        Err(errors)
    }
}

#[test]
fn every_dashd_sync_test_is_classified() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/dashd_sync");
    let tests = discover_suite_tests(&dir);
    assert!(!tests.is_empty(), "discovered no tests in {}", dir.display());
    match verify_classification(&tests, RDASHD_OUT) {
        Ok((in_count, out_count)) => {
            println!(
                "rdashd -spv suite: {in_count} in, {out_count} out (total {})",
                in_count + out_count
            );
        }
        Err(errors) => {
            panic!("dashd_sync classification ratchet failed:\n- {}", errors.join("\n- "));
        }
    }
}

#[test]
fn spv_impl_env_parsing() {
    assert_eq!(parse_spv_impl(None, None, None), Ok(SpvImpl::InProcess));
    assert_eq!(parse_spv_impl(Some("dash-spv"), None, None), Ok(SpvImpl::InProcess));
    assert_eq!(
        parse_spv_impl(Some("rdashd"), Some("/bin/rdashd"), None),
        Ok(SpvImpl::Rdashd(PathBuf::from("/bin/rdashd")))
    );
    assert_eq!(
        parse_spv_impl(Some("rdashd"), Some("/bin/rdashd"), Some("")),
        Ok(SpvImpl::Rdashd(PathBuf::from("/bin/rdashd")))
    );
    assert!(parse_spv_impl(Some("rdashd"), None, None).unwrap_err().contains("RDASHD_PATH"));
    assert!(parse_spv_impl(Some("rdashd"), Some(""), None).unwrap_err().contains("RDASHD_PATH"));
    assert!(parse_spv_impl(Some("rdashd"), Some("/bin/rdashd"), Some("rdashd"))
        .unwrap_err()
        .contains("DASHD_FRONT"));
    assert!(parse_spv_impl(Some("other"), None, None).unwrap_err().contains("SPV_IMPL"));
    assert!(parse_spv_impl(Some(""), None, None).unwrap_err().contains("SPV_IMPL"));
}

#[test]
fn classification_ratchet_rejects_unlisted_and_stale_entries() {
    let mut tests = BTreeMap::new();
    tests.insert("tests_x::unlisted".to_owned(), "{ ctx.spawn_new_client().await; }".to_owned());
    let errs = verify_classification(&tests, &[]).unwrap_err();
    assert!(errs.iter().any(|e| e.contains("unlisted")), "{errs:?}");

    let mut tests = BTreeMap::new();
    tests.insert("tests_x::ported".to_owned(), "{ ctx.spawn(Spawn::ctx()).await; }".to_owned());
    let errs = verify_classification(&tests, &[("tests_x::ghost", "gone")]).unwrap_err();
    assert!(errs.iter().any(|e| e.contains("does not exist")), "{errs:?}");
}
