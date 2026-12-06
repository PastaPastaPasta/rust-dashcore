//! The client's ChainLock manager applies each lock it accepts to the run's header task, so the
//! live chain's fork choice follows it (`chainlocked_branch_wins_over_more_work`, end to end).
//! Built through the client's own `open_chain` and `build_sync_managers`, with the lock's
//! signature check replaced.
//!
//! The fixture: A1…A6 on genesis, and B3, B4 on A2, with less work. The lock is on B4, so it
//! also locks B3, and A3 is the root of the branch it conflicts with.

use dash_chain::{ChainReadSnapshot, HeaderStop, Status};
use dashcore::blockdata::constants::genesis_block;
use dashcore::bls_sig_utils::BLSSignature;
use dashcore::ephemerealdata::chain_lock::ChainLock;
use dashcore::network::message::NetworkMessage;
use key_wallet::wallet::managed_wallet_info::ManagedWalletInfo;
use key_wallet_manager::WalletManager;
use tokio::sync::RwLock;

use super::host::core_hash;
use super::step::{bridged, mine, PEER, SPACING};
use super::*;
use crate::bridge::headers::BridgedHeaders;
use crate::client::chain_mode::ChainMode;
use crate::client::core::SyncManagers;
use crate::client::{ClientConfig, DashSpvClient};
use crate::network::{InboundMessage, NetworkManager};
use crate::storage::{
    MetadataStorage, PersistentBlockHeaderStorage, PersistentMetadataStorage, StorageManager,
};
use crate::sync::{ChainLockManager, SyncEvent, SyncManager, BEST_CHAINLOCK_METADATA_STORAGE_KEY};
use crate::test_utils::MockNetworkManager;

type Wallets = WalletManager<ManagedWalletInfo>;

/// One run of a regtest client with masternodes on, its ChainLock manager taken out of its
/// managers.
struct Run {
    client: DashSpvClient<Wallets, MockNetworkManager>,
    mode: ChainMode,
    managers: SyncManagers<Wallets>,
    cl: ChainLockManager<PersistentBlockHeaderStorage, PersistentMetadataStorage>,
    headers: HeaderHandle,
    network: Arc<dyn NetworkManager>,
    a: Vec<Header>,
    b: Vec<Header>,
    _dir: tempfile::TempDir,
}

impl Run {
    /// SPORK_19 at `chainlocks`; `stored` is written as the best lock of an earlier run before
    /// the managers are built. Every lock verifies.
    async fn new(chainlocks: bool, stored: Option<fn(&[Header]) -> ChainLock>) -> Run {
        let dir = tempfile::tempdir().unwrap();
        let config = ClientConfig::regtest()
            .without_filters()
            .with_chainlocks_enabled(Some(chainlocks))
            .with_storage_path(dir.path());
        assert!(config.enable_masternodes);
        let wallet = Arc::new(RwLock::new(Wallets::new(config.network)));
        let client =
            DashSpvClient::new(config, MockNetworkManager::new(), wallet, vec![]).await.unwrap();
        let genesis = genesis_block(dashcore::Network::Regtest).header;
        let a = mine(BlockHash::from(genesis.block_hash().to_byte_array()), genesis.time, 6, 1);
        let b = mine(a[1].hash(), genesis.time + 2 * SPACING, 2, 2);
        if let Some(stored) = stored {
            let bytes = serde_json::to_vec(&stored(&b)).unwrap();
            let metadata = client.storage.lock().await.metadata();
            let mut metadata = metadata.write().await;
            metadata.store_metadata(BEST_CHAINLOCK_METADATA_STORAGE_KEY, &bytes).await.unwrap();
        }
        let config = client.config.read().await.clone();
        let run = client.open_chain(&config).await.unwrap();
        let headers = run.host.handle();
        let mut mode = ChainMode::Chain(run);
        let mut managers = client.build_sync_managers(&config, &mut mode).await.unwrap();
        let mut cl = managers.chainlock.take().expect("masternodes are on");
        cl.verify_with(|_| true);
        Run {
            client,
            mode,
            managers,
            cl,
            headers,
            network: Arc::new(MockNetworkManager::new()),
            a,
            b,
            _dir: dir,
        }
    }

    async fn send(&self, headers: &[Header]) -> HeadersReply {
        self.headers.headers(PEER, bridged(headers)).await.unwrap()
    }

    /// A1, A2, B3, B4: B4 is the tip.
    async fn send_b(&self) {
        let lighter = [&self.a[..2], &self.b[..]].concat();
        let reply = self.send(&lighter).await;
        assert_eq!((reply.stop, reply.snap.tip.tip_hash), (None, self.b[1].hash()));
    }

    /// The chain as published.
    async fn snap(&self) -> Arc<ChainReadSnapshot> {
        self.headers.headers(PEER, BridgedHeaders::default()).await.unwrap().snap
    }

    async fn masternodes_ready(&mut self) -> Vec<SyncEvent> {
        let ready = SyncEvent::MasternodeStateUpdated {
            height: 0,
            qr_info_result: None,
        };
        self.cl.handle_sync_event(&ready, &self.network).await.unwrap()
    }

    async fn headers_stored(&mut self, tip_height: u32) -> Vec<SyncEvent> {
        let stored = SyncEvent::BlockHeadersStored {
            tip_height,
        };
        self.cl.handle_sync_event(&stored, &self.network).await.unwrap()
    }

    /// `lock` as a peer's `clsig`.
    async fn clsig(&mut self, lock: &ChainLock) -> Vec<SyncEvent> {
        let msg = InboundMessage::new(NetworkMessage::CLSig(lock.clone()));
        self.cl.handle_message(super::client_rig::peer(), msg, &self.network).await.unwrap()
    }

    /// `h`'s status in the published chain; `None` while the chain does not hold it.
    fn status(&self, h: &Header) -> Option<Status> {
        let ChainMode::Chain(run) = &self.mode else {
            unreachable!("the run has a chain")
        };
        let SourceState::Live {
            reader,
            ..
        } = run.host.source().borrow().state.clone()
        else {
            panic!("not live");
        };
        let id = reader.try_lookup(&h.hash()).unwrap()?;
        Some(reader.try_entry(id).unwrap().expect("stored").status)
    }

    fn conflicting(&self, h: &Header) -> bool {
        self.status(h).is_some_and(|s| s.has(Status::CONFLICT_CHAINLOCK))
    }

    /// A3…A6 arrive. Either the tip stays on B4 behind the lock on it, A3 is refused and marked
    /// `BLOCK_CONFLICT_CHAINLOCK` as the root of the branch the lock conflicts with, and nothing
    /// above it is kept (true); or the tip moves to A6 with nothing marked (false).
    async fn heavier_arrives(&self) -> bool {
        let reply = self.send(&self.a[2..]).await;
        let kept = reply.snap.tip.tip_hash == self.b[1].hash();
        if kept {
            assert!(
                matches!(
                    reply.stop,
                    Some(HeaderStop::Invalid {
                        index: 0,
                        ..
                    })
                ),
                "A3 is refused: {:?}",
                reply.stop
            );
            assert_eq!(reply.snap.cl_floor.map(|r| r.hash), Some(self.b[1].hash()));
            assert!(self.conflicting(&self.a[2]));
            assert_eq!(self.status(&self.a[3]), None);
        } else {
            assert_eq!((reply.stop, reply.snap.tip.tip_hash), (None, self.a[5].hash()));
            assert_eq!(reply.snap.cl_floor, None);
            assert!(self.a[2..].iter().all(|h| self.status(h).is_some() && !self.conflicting(h)));
        }
        assert!(!self.conflicting(&self.a[1]));
        assert!(!self.client.fail_stop.is_tripped());
        kept
    }

    async fn stop(self) {
        drop((self.cl, self.managers, self.headers));
        self.mode.stop().await.unwrap();
    }
}

/// The lock on B4.
fn lock_on_b(b: &[Header]) -> ChainLock {
    ChainLock {
        block_height: 4,
        block_hash: core_hash(&b[1]),
        signature: BLSSignature::from([0; 96]),
    }
}

fn accepted(events: &[SyncEvent], lock: &ChainLock) -> bool {
    matches!(
        events,
        [SyncEvent::ChainLockReceived { chain_lock, validated: true }] if chain_lock == lock
    )
}

/// A peer's lock on the lighter branch, the tip, keeps the tip there when the heavier branch
/// arrives, and A's block at the lock's height is marked conflicting.
#[tokio::test]
async fn a_peers_chainlock_holds_the_live_tip_against_more_work() {
    let mut r = Run::new(true, None).await;
    r.send_b().await;
    r.masternodes_ready().await;
    let lock = lock_on_b(&r.b);
    assert!(accepted(&r.clsig(&lock).await, &lock));
    assert!(r.heavier_arrives().await, "the tip stays on the locked branch");
    r.stop().await;
}

/// With SPORK_19 off the manager drops the lock and the header task enforces none: the tip moves
/// to the heavier branch and nothing is marked.
#[tokio::test]
async fn with_chainlocks_off_the_heavier_branch_wins() {
    let mut r = Run::new(false, None).await;
    r.send_b().await;
    r.masternodes_ready().await;
    assert!(r.clsig(&lock_on_b(&r.b)).await.is_empty());
    assert!(!r.heavier_arrives().await, "the tip moves to the heavier branch");
    r.stop().await;
}

/// A lock that arrives before its header is applied when the header's arrival accepts it.
#[tokio::test]
async fn a_lock_deferred_for_its_header_is_applied_once_accepted() {
    let mut r = Run::new(true, None).await;
    r.masternodes_ready().await;
    let reply = r.send(&r.a[..2]).await;
    assert_eq!(reply.snap.tip.tip_hash, r.a[1].hash());
    let lock = lock_on_b(&r.b);
    assert!(!accepted(&r.clsig(&lock).await, &lock), "B4 is not stored yet");
    assert_eq!(r.snap().await.cl_floor, None);
    let reply = r.send(&r.b).await;
    assert_eq!(reply.snap.tip.tip_hash, r.b[1].hash());
    assert!(accepted(&r.headers_stored(4).await, &lock));
    assert!(r.heavier_arrives().await, "the tip stays on the locked branch");
    r.stop().await;
}

/// A lock that arrives before the masternode lists are ready is applied when their readiness
/// accepts it.
#[tokio::test]
async fn a_lock_deferred_for_the_masternode_lists_is_applied_once_accepted() {
    let mut r = Run::new(true, None).await;
    r.send_b().await;
    let lock = lock_on_b(&r.b);
    assert!(!accepted(&r.clsig(&lock).await, &lock), "the lists are not ready");
    assert_eq!(r.cl.verification_attempts(), 0);
    assert_eq!(r.snap().await.cl_floor, None);
    assert!(accepted(&r.masternodes_ready().await, &lock));
    assert_eq!(r.cl.verification_attempts(), 1);
    assert!(r.heavier_arrives().await, "the tip stays on the locked branch");
    r.stop().await;
}

/// The best lock an earlier run stored is not applied at start, even once the masternode lists
/// are ready; a lock this run accepts is.
#[tokio::test]
async fn the_stored_best_lock_is_not_applied_at_start() {
    let mut r = Run::new(true, Some(lock_on_b)).await;
    r.send_b().await;
    let stored = lock_on_b(&r.b);
    assert!(accepted(&r.masternodes_ready().await, &stored), "the stored lock is re-sent");
    assert_eq!(r.cl.verification_attempts(), 0);
    assert!(!r.heavier_arrives().await, "the tip moves to the heavier branch");

    let on_a5 = ChainLock {
        block_height: 5,
        block_hash: core_hash(&r.a[4]),
        signature: BLSSignature::from([0; 96]),
    };
    assert!(accepted(&r.clsig(&on_a5).await, &on_a5));
    let floor = r.snap().await.cl_floor.map(|f| (f.height, f.hash));
    assert_eq!(floor, Some((5, r.a[4].hash())), "this run's lock is applied");
    r.stop().await;
}
