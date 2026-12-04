//! The headers manager on the header task (PLAN-r1 §2.2.3, §2.12; PLAN-S6 §2): its batches go
//! in through the ingress, and the task's replies come back to it, against a chain host on its
//! store.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use dash_consensus::Header;
use dashcore::network::message::NetworkMessage;
use dashcore::network::message_blockdata::Inventory;
use dashcore::Network;
use test_case::test_case;

use super::chain_io::{report_header_misbehaviour, ChainIo};
use super::BlockHeadersManager;
use crate::bridge::headers::{block_hash_from_base, header_from_base};
use crate::chain::CheckpointManager;
use crate::client::chain::tests::host::{core_hash, Host};
use crate::client::chain::tests::step::{bridged, mine};
use crate::client::chain::{HeaderMisbehaviour, HeaderSyncState, INGRESS_CAP};
use crate::network::{NetworkEvent, NetworkManager};
use crate::storage::{PersistentBlockHeaderStorage, PersistentMetadataStorage, StorageManager};
use crate::sync::{SyncEvent, SyncManager};
use crate::test_utils::{test_socket_address, MockNetworkManager};

type Manager = BlockHeadersManager<PersistentBlockHeaderStorage, PersistentMetadataStorage>;

/// A headers manager on a host's store, handing its batches to the host's task.
struct Run {
    host: Host,
    manager: Manager,
    mock: Arc<MockNetworkManager>,
    net: Arc<dyn NetworkManager>,
}

impl Run {
    /// The manager has started its sync on an Established host: its first `getheaders` asks
    /// from the anchor.
    async fn new() -> Run {
        let mut host = Host::new().await;
        let (ingress, replies, status) = host.chain_io();
        let manager = BlockHeadersManager::new(
            host.storage.block_headers(),
            host.storage.metadata(),
            CheckpointManager::for_network(Network::Regtest),
            Network::Regtest,
        )
        .await
        .unwrap()
        .with_chain(Some(ChainIo::new(ingress, replies, status)));
        let mock = Arc::new(MockNetworkManager::new());
        let net: Arc<dyn NetworkManager> = mock.clone();
        let mut run = Run {
            host,
            manager,
            mock,
            net,
        };
        run.manager.start_sync(&run.net).await.unwrap();
        run
    }

    fn io(&mut self) -> &mut ChainIo {
        self.manager.chain.as_mut().expect("the manager hands its batches to the task")
    }

    fn status(&mut self) -> HeaderSyncState {
        self.io().status()
    }

    async fn headers(&mut self, peer: SocketAddr, headers: &[Header]) -> Vec<SyncEvent> {
        let msg =
            NetworkMessage::Headers(headers.iter().map(|h| header_from_base(h.raw())).collect());
        self.manager.handle_message(peer, msg.into(), &self.net).await.unwrap()
    }

    /// Runs the task until it has answered every batch, the manager taking each reply.
    async fn settle(&mut self) {
        let wait = async {
            while !self.io().settled() {
                tokio::task::yield_now().await;
                self.manager.drain_chain(&self.net).await.unwrap();
            }
        };
        tokio::time::timeout(Duration::from_secs(60), wait).await.expect("the task answers");
    }

    /// The first locator hash of each `getheaders` sent through the broker since the last call.
    async fn asked_from(&self) -> Vec<dashcore::BlockHash> {
        let sent = self.mock.sent_messages().await;
        self.mock.clear_sent().await;
        sent.iter()
            .filter_map(|m| match m {
                NetworkMessage::GetHeaders(g) => Some(g.locator_hashes[0]),
                _ => None,
            })
            .collect()
    }

    /// The `getheaders` sent to one peer, as `(peer, first locator hash)`.
    async fn asked_of(&self) -> Vec<(SocketAddr, dashcore::BlockHash)> {
        let sent = self.mock.sent_to_messages().await;
        sent.iter()
            .filter_map(|(peer, m)| match m {
                NetworkMessage::GetHeaders(g) => Some((*peer, g.locator_hashes[0])),
                _ => None,
            })
            .collect()
    }
}

/// The chain moves to `a[0]` under the manager's first request, which its peer then answers
/// with `a[..3]`: the manager asks next from `a[2]`, while the published tip is `a[0]`.
async fn asking_above_the_published_tip() -> (Run, Vec<Header>) {
    let mut run = Run::new().await;
    let anchor = run.status().tip;
    assert_eq!(run.asked_from().await, [block_hash_from_base(&anchor.hash)]);
    let a = Host::mined(5, 1);
    run.host.send(&a[..1]).await;
    assert_eq!(run.status().tip.hash, a[0].hash());
    run.headers(test_socket_address(1), &a[..3]).await;
    assert_eq!(run.asked_from().await, [core_hash(&a[2])]);
    run.settle().await;
    let s = run.status();
    assert_eq!(s.tip.hash, a[2].hash());
    assert!(!s.caught_up, "the first round, asked at the anchor, was dropped: {s:?}");
    (run, a)
}

/// `Round.asked` (PLAN-S6 §2): the reply to a request declared from `a[2]` while the chain
/// published `a[0]` carries `a[0]`'s state, what the request was built from, not its locator's.
/// When the task takes it, its tip is `a[2]`, so the round is dropped and nothing is caught up.
#[tokio::test]
async fn tip_round_carries_published_asked_not_locator() {
    let (mut run, _) = asking_above_the_published_tip().await;
    run.headers(test_socket_address(1), &[]).await;
    run.settle().await;
    let s = run.status();
    assert!(!s.caught_up, "a round asked under a[0] applied at a[2]: {s:?}");
}

/// A round dropped by the task's `asks_now` leaves the sync unfinished: once the task has
/// answered every batch, the manager asks again from the published tip, once for that state,
/// and that round finishes it.
#[tokio::test]
async fn stale_asked_round_is_dropped() {
    let (mut run, a) = asking_above_the_published_tip().await;
    let tip_height = run.status().tip.height;
    run.headers(test_socket_address(1), &[]).await;
    run.settle().await;

    let events = run.manager.tick(&run.net).await.unwrap();
    assert!(events.is_empty(), "complete on a dropped round: {events:?}");
    assert_eq!(run.asked_from().await, [core_hash(&a[2])], "asked again from the tip");
    run.manager.pipeline.mark_tip_complete();
    assert!(run.manager.pipeline.is_complete());
    assert!(run.manager.tick(&run.net).await.unwrap().is_empty());
    assert!(run.manager.pipeline.is_complete(), "reopened the tip twice for the same state");
    assert!(run.asked_from().await.is_empty(), "asked again twice for one state");
    run.manager.pipeline.reset_tip_segment();

    run.headers(test_socket_address(1), &[]).await;
    run.settle().await;
    let events = run.manager.tick(&run.net).await.unwrap();
    assert!(
        matches!(events[..], [SyncEvent::BlockHeaderSyncComplete { tip_height: h, .. }] if h == tip_height),
        "{events:?}"
    );
    assert!(run.status().caught_up);
}

/// An `inv` of a hash the chain does not hold is published as observed before the manager
/// returns: a round asked before it cannot catch the chain up.
#[tokio::test]
async fn inv_unknown_hash_is_observed_before_return() {
    let mut run = Run::new().await;
    let before = run.status();
    let unknown = core_hash(&Host::mined(1, 9)[0]);
    let inv = NetworkMessage::Inv(vec![Inventory::Block(unknown)]);
    run.manager.handle_message(test_socket_address(1), inv.into(), &run.net).await.unwrap();
    let after = run.status();
    assert!(after.observed > before.observed, "{before:?} -> {after:?}");
    assert!(after.behind && !after.caught_up, "{after:?}");
}

/// Headers that connect to nothing the chain holds go to the task as they came; its
/// `Unconnecting` reply sends `getheaders` from its locator to that peer, and only to it.
#[tokio::test]
async fn unconnecting_reply_sends_getheaders_with_locator_to_that_peer() {
    let mut run = Run::new().await;
    let tip = run.status().tip;
    let orphans = mine(dash_primitives::BlockHash::from([7; 32]), 1_000_000, 2, 3);
    let peer = test_socket_address(2);
    run.headers(peer, &orphans).await;
    run.settle().await;
    assert_eq!(run.asked_of().await, [(peer, block_hash_from_base(&tip.hash))]);
    assert!(run.mock.banned_peers().await.is_empty());
}

/// Forgetting a disconnected peer drops its replies still to come, but not its batch: the task
/// still takes it, and no `getheaders` goes to the address the peer had.
#[tokio::test]
async fn disconnect_forgets_the_peer_and_keeps_its_batch() {
    let mut run = Run::new().await;
    let orphans = mine(dash_primitives::BlockHash::from([7; 32]), 1_000_000, 2, 3);
    let peer = test_socket_address(2);
    run.headers(peer, &orphans).await;
    let gone = NetworkEvent::PeerDisconnected(peer);
    run.manager.handle_network_event(&gone, &run.net).await.unwrap();
    run.settle().await;
    assert!(run.asked_of().await.is_empty(), "asked a gone peer");
}

/// The one misbehaviour choke point (rule 1): only weight 100 bans.
#[test_case(100, true; "weight 100")]
#[test_case(20, false; "weight 20")]
#[test_case(10, false; "weight 10")]
#[test_case(0, false; "weight 0")]
#[tokio::test]
async fn only_weight_100_bans(weight: u32, banned: bool) {
    let mock = Arc::new(MockNetworkManager::new());
    let net: Arc<dyn NetworkManager> = mock.clone();
    let peer = test_socket_address(3);
    let m = HeaderMisbehaviour {
        result: None,
        reason: "test".into(),
        weight,
    };
    report_header_misbehaviour(&net, peer, m).await;
    assert_eq!(mock.banned_peers().await, [peer][..usize::from(banned)]);
}

/// S4b m2: the ingress never drops a batch the pipeline has let go, so no batch after a dropped
/// one is blamed: with the task not running, the batches past the ingress's queue wait in
/// order, every one is taken, and nobody is banned.
#[tokio::test]
async fn batch_after_a_dropped_one_blames_nobody_until_the_reask_answers() {
    let mut run = Run::new().await;
    let a = Host::mined(2 * (INGRESS_CAP as u32 + 2), 1);
    let peer = test_socket_address(1);
    for (k, batch) in a.chunks(2).enumerate() {
        let offered = run.io().offer(peer, bridged(batch), None);
        assert!(offered.is_ok(), "batch {k}: {offered:?}");
    }
    run.settle().await;
    assert_eq!(run.status().tip.hash, a.last().unwrap().hash());
    assert!(run.mock.banned_peers().await.is_empty());
    assert!(run.asked_of().await.is_empty());
}

/// Once the task has answered every batch, a complete tip segment follows the published tip:
/// after another peer moved the chain to `a[2]`, the sync peer's `a[3]` is the segment's next
/// header, and its next request asks from `a[3]`, not from the tip the segment had.
#[tokio::test]
async fn the_tip_segment_follows_the_published_tip() {
    let mut run = Run::new().await;
    run.asked_from().await;
    let peer = test_socket_address(1);
    run.headers(peer, &[]).await;
    run.settle().await;
    assert!(run.status().caught_up);
    let a = Host::mined(4, 1);
    run.host.send(&a[..3]).await;
    run.manager.tick(&run.net).await.unwrap();

    run.headers(peer, &a[3..]).await;
    run.settle().await;
    assert_eq!(run.status().tip.hash, a[3].hash());
    assert!(!run.manager.pipeline.tip_segment_has_pending_request());
    assert!(run.manager.pipeline.reset_tip_segment());
    run.manager.send_pending(&run.net).await.unwrap();
    assert_eq!(run.asked_from().await, [core_hash(&a[3])]);
}

#[tokio::test]
async fn announced_headers_finish_sync_once() {
    let mut run = Run::new().await;
    let peer = test_socket_address(1);
    let a = Host::mined(1, 1);
    let inv = NetworkMessage::Inv(vec![Inventory::Block(core_hash(&a[0]))]);
    run.manager.handle_message(peer, inv.into(), &run.net).await.unwrap();
    let mut events = run.headers(peer, &a).await;
    run.settle().await;
    // The first empty reply was requested before the header was stepped.
    events.extend(run.headers(peer, &[]).await);
    run.settle().await;
    events.extend(run.manager.tick(&run.net).await.unwrap());
    events.extend(run.headers(peer, &[]).await);
    run.settle().await;
    events.extend(run.manager.tick(&run.net).await.unwrap());
    events.extend(run.manager.tick(&run.net).await.unwrap());
    assert_eq!(
        events.iter().filter(|e| matches!(e, SyncEvent::BlockHeaderSyncComplete { .. })).count(),
        1
    );
}

#[tokio::test]
async fn an_unanswered_inv_is_reasked_after_sync() {
    let mut run = Run::new().await;
    tokio::time::pause();
    let peer = test_socket_address(1);
    let mut events = run.headers(peer, &[]).await;
    run.settle().await;
    events.extend(run.manager.tick(&run.net).await.unwrap());
    assert!(events.iter().any(|e| matches!(e, SyncEvent::BlockHeaderSyncComplete { .. })));
    let a = Host::mined(1, 1);
    let inv = NetworkMessage::Inv(vec![Inventory::Block(core_hash(&a[0]))]);
    run.manager.handle_message(peer, inv.into(), &run.net).await.unwrap();
    run.mock.clear_sent().await;
    run.manager.tick(&run.net).await.unwrap();
    assert!(run.asked_from().await.is_empty(), "the announcement is still fresh");
    tokio::time::advance(
        super::sync_manager::UNSOLICITED_HEADERS_WAIT_TIMEOUT + Duration::from_millis(1),
    )
    .await;
    run.manager.tick(&run.net).await.unwrap();
    assert_eq!(run.asked_from().await.len(), 1, "the stale announcement is asked for");
}

fn two_segments(run: &mut Run, checkpoint: &Header) {
    use super::segment_state::SegmentState;
    let tip = run.status().tip;
    let end = core_hash(checkpoint);
    run.manager.pipeline.set_segments_for_test(vec![
        SegmentState::new(
            0,
            tip.height,
            block_hash_from_base(&tip.hash),
            Some(tip.height + 1),
            Some(end),
        ),
        SegmentState::new(1, tip.height + 1, end, None, None),
    ]);
}

#[tokio::test]
async fn empty_tip_reply_waits_for_lower_segment() {
    let mut run = Run::new().await;
    let a = Host::mined(2, 1);
    let peer = test_socket_address(1);
    two_segments(&mut run, &a[0]);
    run.manager.send_pending(&run.net).await.unwrap();
    run.headers(peer, &a[1..]).await;
    run.headers(peer, &[]).await;
    run.settle().await;
    assert!(!run.status().caught_up, "lower segment still pending");
    run.headers(peer, &a[..1]).await;
    run.settle().await;
    assert_eq!(run.status().tip.hash, a[1].hash());
    run.manager.tick(&run.net).await.unwrap();
    run.headers(peer, &[]).await;
    run.settle().await;
    assert!(run.status().caught_up);
}

#[tokio::test]
async fn a_completed_chain_round_owns_the_completion_decision() {
    let mut run = Run::new().await;
    run.headers(test_socket_address(1), &[]).await;
    run.settle().await;
    assert!(run.status().caught_up);
    let tip = block_hash_from_base(&run.status().tip.hash);
    run.manager.pending_announcements.insert(tip, tokio::time::Instant::now());
    let events = run.manager.finalize_sync_if_complete(&run.net).await.unwrap();
    assert!(matches!(events.as_slice(), [SyncEvent::BlockHeaderSyncComplete { .. }]));
}
