//! The masternodes manager as a chain subscriber (PLAN-r1 §2.5 rule 6, §4.3), against a
//! chain host on its store.

use std::sync::Arc;
use std::time::{Duration, Instant};

use dash_consensus::Header;
use dashcore::network::message::NetworkMessage;
use dashcore::network::message_sml::MnListDiff;
use dashcore::sml::masternode_list::MasternodeList;
use dashcore::Network;
use tokio::sync::RwLock;

use super::MasternodesManager;
use crate::client::chain::tests::host::{core_hash, moved, resync, Host};
use crate::client::chain::{ChainSub, ResyncWhy, SubKind};
use crate::network::NetworkManager;
use crate::sml_engine::MasternodeListEngine;
use crate::storage::{
    BlockHeaderStorage, PersistentBlockHeaderStorage, PersistentMasternodeStorage, StorageManager,
};
use crate::sync::{SyncEvent, SyncManager, SyncState};
use crate::test_utils::MockNetworkManager;

type Engine = Arc<RwLock<MasternodeListEngine<PersistentBlockHeaderStorage>>>;

/// A masternodes manager on a host's store, following a subscriber of its chain, whose engine
/// holds a list at every second block of the chain `a` it took.
struct Run {
    host: Host,
    manager: MasternodesManager<PersistentBlockHeaderStorage>,
    engine: Engine,
    storage: Option<Arc<RwLock<PersistentMasternodeStorage<PersistentBlockHeaderStorage>>>>,
    sub: ChainSub,
    mock: Arc<MockNetworkManager>,
    network: Arc<dyn NetworkManager>,
    a: Vec<Header>,
}

impl Run {
    async fn new() -> Run {
        let mut run = Self::start(None).await;
        let a = run.host.chain(10, 1).await;
        let advanced = moved(&mut run.sub, &a[9], None).await;
        run.lists_on(&a, (1..10).step_by(2)).await;
        run.manager.handle_chain_item(advanced, &run.network).await.unwrap();
        run.a = a;
        run
    }

    /// The manager has taken its first `Resync`; its engine is stored in `dir`, when given.
    async fn start(dir: Option<&std::path::Path>) -> Run {
        Self::start_on(Host::new().await, dir).await
    }

    async fn start_on(host: Host, dir: Option<&std::path::Path>) -> Run {
        let headers = host.storage.block_headers();
        let (engine, storage) = match dir {
            Some(dir) => {
                let storage =
                    PersistentMasternodeStorage::open(dir, Arc::clone(&headers), Network::Regtest)
                        .await;
                (storage.engine(), Some(Arc::new(RwLock::new(storage))))
            }
            None => {
                let engine = MasternodeListEngine::new_without_validation(
                    Network::Regtest,
                    Arc::clone(&headers),
                );
                (Arc::new(RwLock::new(engine)), None)
            }
        };
        let mut manager = MasternodesManager::new(
            headers,
            Arc::clone(&engine),
            Network::Regtest,
            storage.clone(),
        )
        .await
        .with_chain(Some(host.subscribe(SubKind::Masternodes)));
        let mut sub = manager.take_chain_sub().expect("the manager holds its subscriber");
        let mock = Arc::new(MockNetworkManager::new());
        let network: Arc<dyn NetworkManager> = mock.clone();
        let start = resync(&mut sub, ResyncWhy::Start).await;
        manager.handle_chain_item(start, &network).await.unwrap();
        Run {
            host,
            manager,
            engine,
            storage,
            sub,
            mock,
            network,
            a: Vec::new(),
        }
    }

    /// An empty list at each `headers[i]`, the first one above the anchor.
    async fn lists_on(&self, headers: &[Header], at: impl Iterator<Item = usize>) {
        let mut engine = self.engine.write().await;
        for i in at {
            let height = Host::anchor_height() + i as u32 + 1;
            engine
                .masternode_lists
                .insert(height, MasternodeList::empty(core_hash(&headers[i]), height));
        }
    }

    /// Each list the engine holds, with its encoding.
    async fn lists(&self) -> Vec<(u32, Vec<u8>)> {
        let engine = self.engine.read().await;
        engine
            .masternode_lists
            .iter()
            .map(|(&height, list)| {
                (height, bincode::encode_to_vec(list, bincode::config::standard()).unwrap())
            })
            .collect()
    }

    async fn quiet(&mut self) {
        let next = tokio::time::timeout(Duration::from_millis(200), self.sub.next()).await;
        assert!(next.is_err(), "{next:?}");
    }
}

/// PLAN-r1 §4.3: a masternodes subscriber whose feed is closed across a reorg gets one
/// `Resync`; the engine drops its lists above the fork and ends where a straight run ends.
#[tokio::test]
async fn lagging_masternodes_resyncs_once_and_matches_a_straight_run() {
    let anchor = Host::anchor_height();
    let mut runs = Vec::new();
    for lag in [false, true] {
        let mut run = Run::new().await;
        if lag {
            run.host.lag(SubKind::Masternodes);
        }
        let b = run.host.branch(&run.a, 4, 8, 2).await;
        let next = match lag {
            true => resync(&mut run.sub, ResyncWhy::Lag).await,
            false => moved(&mut run.sub, &b[7], Some(anchor + 4)).await,
        };
        run.manager.handle_chain_item(next, &run.network).await.unwrap();
        run.quiet().await;
        let lists = run.lists().await;
        let heights: Vec<u32> = lists.iter().map(|(h, _)| *h).collect();
        assert_eq!(heights, [anchor + 2, anchor + 4], "lagged: {lag}");
        assert_eq!(run.manager.progress.current_height(), anchor + 4);
        runs.push(lists);
    }
    assert_eq!(runs[0], runs[1]);
}

/// PLAN-r1 §2.5 rule 6: a reorg's rewind keeps every list at or below the fork as it was and
/// drops each one above it, in one step that asks for nothing and applies nothing. A list for
/// the new branch comes only through the anchored MnListDiff path.
#[tokio::test]
async fn mn_reorg_rewind_removes_only_above_fork() {
    let anchor = Host::anchor_height();
    let fork = anchor + 4;
    let mut run = Run::new().await;
    let kept: Vec<_> = run.lists().await.into_iter().filter(|(h, _)| *h <= fork).collect();
    assert_eq!(kept.len(), 2);

    let b = run.host.branch(&run.a, 4, 8, 2).await;
    let reorg = moved(&mut run.sub, &b[7], Some(fork)).await;
    let events = run.manager.handle_chain_item(reorg, &run.network).await.unwrap();
    assert!(events.is_empty(), "{events:?}");
    assert_eq!(run.lists().await, kept, "only the lists above the fork go");
    assert!(run.mock.sent_messages().await.is_empty(), "the rewind asks for nothing");
    assert!(run.mock.released_keys().await.is_empty());

    run.manager.set_state(SyncState::Synced);
    run.manager.send_tip_mnlistdiff_update(Instant::now(), &run.network).await.unwrap();
    let requests: Vec<_> = run
        .mock
        .sent_messages()
        .await
        .into_iter()
        .filter_map(|msg| match msg {
            NetworkMessage::GetMnListD(get) => Some((get.base_block_hash, get.block_hash)),
            _ => None,
        })
        .collect();
    let (base, tip) = (core_hash(&run.a[3]), core_hash(&b[7]));
    assert_eq!(requests, [(base, tip)], "the tip update starts at the newest kept list");
    let diff = MnListDiff {
        base_block_hash: base,
        block_hash: tip,
        ..MnListDiff::dummy_between(0, 0)
    };
    let peer = crate::test_utils::test_socket_address(1);
    let msg = NetworkMessage::MnListDiff(Box::new(diff));
    run.manager.handle_message(peer, msg.into(), &run.network).await.unwrap();
    let heights: Vec<u32> = run.lists().await.iter().map(|(h, _)| *h).collect();
    assert_eq!(heights.last(), Some(&(anchor + 12)), "one list at the new tip");
    assert_eq!(heights.iter().filter(|&&h| h > fork).count(), 1);
}

/// F1 case A: a reorg above the last notice the manager handled arrives folded into
/// `Advanced`; the engine's newest list, built past that notice on the old branch, still has
/// the engine drop its lists above the fork.
#[tokio::test]
async fn mn_rewind_on_a_reorg_folded_into_advanced() {
    let anchor = Host::anchor_height();
    let mut run = Run::start(None).await;
    let a = run.host.chain(4, 1).await;
    let advanced = moved(&mut run.sub, &a[3], None).await;
    run.manager.handle_chain_item(advanced, &run.network).await.unwrap();
    let more = run.host.branch(&a, 4, 6, 1).await;
    let x = [&a[..], &more[..]].concat();
    run.lists_on(&x, (1..10).step_by(2)).await;
    let b = run.host.branch(&x, 6, 8, 2).await;
    let folded = moved(&mut run.sub, &b[7], None).await;
    run.manager.handle_chain_item(folded, &run.network).await.unwrap();
    let heights: Vec<u32> = run.lists().await.iter().map(|(h, _)| *h).collect();
    assert_eq!(heights, [anchor + 2, anchor + 4, anchor + 6]);
    assert_eq!(run.manager.progress.current_height(), anchor + 6);
}

/// The production branch: with engine storage, the chain arm's rewind goes through it and is
/// stored. An engine left with no list drops its snapshot.
#[tokio::test]
async fn mn_rewind_through_engine_storage_is_stored() {
    let anchor = Host::anchor_height();
    let dir = tempfile::tempdir().unwrap();
    let mut run = Run::start(Some(dir.path())).await;
    let a = run.host.chain(10, 1).await;
    let advanced = moved(&mut run.sub, &a[9], None).await;
    run.manager.handle_chain_item(advanced, &run.network).await.unwrap();
    run.lists_on(&a, [5, 7, 9].into_iter()).await;
    run.storage.as_ref().unwrap().write().await.persist().await.unwrap();
    let snapshot = dir.path().join("mn_engine").join("engine.dat");
    assert!(snapshot.exists());

    let b = run.host.branch(&a, 4, 8, 2).await;
    let reorg = moved(&mut run.sub, &b[7], Some(anchor + 4)).await;
    run.manager.handle_chain_item(reorg, &run.network).await.unwrap();
    assert!(run.lists().await.is_empty());
    assert!(!snapshot.exists(), "the rewind is stored");
}

/// F7: during a lag across a reorg, lists of the new branch were written up to its tip while
/// two older lists of the old branch stayed. The `Resync` truncates at the fork of the lowest
/// list off the chain, though the newest is on it.
#[tokio::test]
async fn mn_resync_truncates_at_the_lowest_list_off_the_chain() {
    let anchor = Host::anchor_height();
    let mut run = Run::start(None).await;
    let a = run.host.chain(10, 1).await;
    let advanced = moved(&mut run.sub, &a[9], None).await;
    run.manager.handle_chain_item(advanced, &run.network).await.unwrap();
    run.lists_on(&a, [1, 3, 5, 7].into_iter()).await;
    run.host.lag(SubKind::Masternodes);
    let b = run.host.branch(&a, 4, 8, 2).await;
    run.lists_on(&[&a[..4], &b[..]].concat(), [11].into_iter()).await;
    let next = resync(&mut run.sub, ResyncWhy::Lag).await;
    run.manager.handle_chain_item(next, &run.network).await.unwrap();
    let heights: Vec<u32> = run.lists().await.iter().map(|(h, _)| *h).collect();
    assert_eq!(heights, [anchor + 2, anchor + 4]);
    assert_eq!(run.manager.progress.current_height(), anchor + 4);
}

/// Q10: a generation replaced at a lower anchor. Its `BlockHeadersStored`, taken before the
/// generation's `Resync`, reports a tip below the manager's, which follows it down: no list
/// counts above it. The `Resync` then drops every list off the new chain.
#[tokio::test]
async fn masternodes_follow_a_lower_tip_across_a_generation() {
    let anchor = Host::anchor_height();
    let mut run = Run::start_on(Host::replaceable().await, None).await;
    let a = run.host.chain(10, 1).await;
    let advanced = moved(&mut run.sub, &a[9], None).await;
    run.lists_on(&a, (1..10).step_by(2)).await;
    run.manager.handle_chain_item(advanced, &run.network).await.unwrap();
    let stored = SyncEvent::BlockHeadersStored {
        tip_height: anchor + 10,
    };
    run.manager.handle_sync_event(&stored, &run.network).await.unwrap();
    assert_eq!(run.manager.progress.block_header_tip_height(), anchor + 10);
    // As if the lists up to a[8] were synced.
    run.manager.progress.update_current_height(anchor + 9);

    run.host.replace().await;
    let lower = run.host.storage.block_headers().read().await.get_tip_height().await.unwrap();
    assert!(lower < anchor, "{lower}");
    let stored = SyncEvent::BlockHeadersStored {
        tip_height: lower,
    };
    run.manager.handle_sync_event(&stored, &run.network).await.unwrap();
    assert_eq!(run.manager.progress.block_header_tip_height(), lower);
    assert!(run.manager.progress.current_height() <= lower);

    let next = resync(&mut run.sub, ResyncWhy::Generation).await;
    run.manager.handle_chain_item(next, &run.network).await.unwrap();
    assert!(
        run.lists().await.iter().all(|(height, _)| *height <= lower),
        "{:?}",
        run.lists().await
    );
    assert!(run.manager.progress.current_height() <= lower);
}
