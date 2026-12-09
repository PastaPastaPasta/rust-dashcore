use std::future::Future;
use std::num::NonZeroUsize;
use std::pin::Pin;
use std::time::Duration;

use dash_p2p::handshake::{on_version, PeerNet};
use dash_p2p::{
    Address, Attach, ConnectionType, MemSocket, NetAddr, Permissions, Service, Step, Why,
};
use dashcore::consensus::deserialize;
use dashcore::network::message::NetworkMessage;
use dashcore::network::message_blockdata::GetHeadersMessage;
use dashcore::network::message_network::VersionMessage;
use dashcore::BlockHash;

use super::*;
use crate::client::devnet::DevnetConfig;
use crate::network::hub::Offer;
use crate::network::ledger::{RoutePeer, SendOutcome};
use crate::network::{InboundMessage, MessageType, Priority, SubCap, Subscription, TokioClock};

const IP: [u8; 4] = [1, 2, 3, 4];
const LOCAL: [u8; 4] = [127, 0, 0, 1];
const KICKS: [Misbehaviour; 2] = [Misbehaviour::InvalidCfHeaders, Misbehaviour::InvalidCfilter];
const OTHERS: [Misbehaviour; 8] = [
    Misbehaviour::InvalidHeader,
    Misbehaviour::InvalidMerkleProof,
    Misbehaviour::InvalidBlock,
    Misbehaviour::InvalidMnListDiff,
    Misbehaviour::InvalidQrInfo,
    Misbehaviour::InvalidClSig,
    Misbehaviour::InvalidIsLock,
    Misbehaviour::Undecodable,
];

struct NoResolver;

impl Resolver for NoResolver {
    fn resolve<'a>(
        &'a self,
        _host: &'a str,
        _max: usize,
        _allow_lookup: bool,
    ) -> Pin<Box<dyn Future<Output = Vec<NetAddr>> + Send + 'a>> {
        Box::pin(async { Vec::new() })
    }
}

/// A ledger route to `0` with room for anything.
struct Route(PeerId);

impl RoutePeer for Route {
    fn id(&self) -> PeerId {
        self.0
    }
    fn in_flight_bytes(&self) -> u64 {
        0
    }
    fn cap(&self) -> u64 {
        u64::MAX
    }
    fn serving_rate(&self) -> u64 {
        1
    }
}

fn router_with(config: &ClientConfig) -> SpvRouter {
    let deps = RouterDeps {
        rt: Handle::current(),
        resolver: Arc::new(NoResolver),
        clock: Arc::new(TokioClock),
    };
    SpvRouter::build(config, deps).expect("a router")
}

fn router() -> SpvRouter {
    router_with(&ClientConfig::regtest())
}

/// A connection to `ip` and its far end, which stays open while the caller keeps it.
fn attach(
    r: &SpvRouter,
    ip: [u8; 4],
    conn_type: ConnectionType,
    permissions: Permissions,
) -> (PeerHandle, MemSocket) {
    let (ours, theirs) = MemSocket::pair();
    let peer = r.core.attach(Attach {
        sock: Arc::new(ours),
        addr: Address {
            service: Service::new(NetAddr::ipv4(ip), 19899),
            ..Address::default()
        },
        addr_bind: Service::default(),
        dest: None,
        conn_type,
        inbound_onion: false,
        permissions,
        use_v2: false,
        grant: None,
        masternode: false,
        masternode_probe: false,
    });
    (peer, theirs)
}

fn ordinary(r: &SpvRouter, ip: [u8; 4]) -> (PeerHandle, MemSocket) {
    attach(r, ip, ConnectionType::OutboundFullRelay, Permissions::NONE)
}

fn report(r: &SpvRouter, peer: &PeerHandle) -> PeerRef {
    r.peer_ref(peer).expect("a tracked connection")
}

/// Closes `peer` and waits, on the paused clock, until the router has finalized it. `finalize`
/// drops the connection from `conns` first, so this relies on the current-thread runtime.
async fn finalized(r: &SpvRouter, peer: &PeerHandle) {
    r.core.disconnect(peer.id(), Why::Processor("test"));
    tokio::time::timeout(Duration::from_secs(60), async {
        while r.shared.conns.lock().contains_key(&peer.id()) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("finalized");
}

fn discouraged(r: &SpvRouter, ip: [u8; 4]) -> bool {
    r.core.banlist().is_discouraged(&NetAddr::ipv4(ip))
}

#[tokio::test]
async fn build_sets_spv_net_config() {
    let compressed = ServiceFlags::NODE_HEADERS_COMPRESSED;
    for (preference, services) in [
        (TransportPreference::V2Preferred, compressed | ServiceFlags::NODE_P2P_V2),
        (TransportPreference::V2Only, compressed | ServiceFlags::NODE_P2P_V2),
        (TransportPreference::V1Only, compressed),
    ] {
        let mut config = ClientConfig::regtest();
        config.transport_preference = preference;
        let r = router_with(&config);
        let cfg = r.core.config();
        assert_eq!(cfg.local_services, services, "{preference:?}");
        assert!(!cfg.priority_queues);
        assert!(!cfg.v1_retry);
        assert_eq!(cfg.send_buffer_max, 256 * 1024);
        assert_eq!(cfg.recv_flood_size, 1024 * 1024);
        assert_eq!(cfg.params.network, dash_params::Network::Regtest);
    }
}

/// O7: dash-spv records no messages.
#[tokio::test]
async fn hub_sets_no_capture() {
    assert!(router().core.config().capture.is_none());
}

/// C4: our `version` carries our tip and `enable_mempool_tracking` as its relay flag.
#[tokio::test(start_paused = true)]
async fn initialize_pushes_version_with_tip_and_relay() {
    for relay in [false, true] {
        let mut config = ClientConfig::regtest();
        config.enable_mempool_tracking = relay;
        let r = router_with(&config);
        r.shared.local_tip.store(1234, Ordering::Relaxed);
        let (peer, _far) = ordinary(&r, IP);
        assert!(r.peer_ref(&peer).is_some(), "initialize tracks the connection");
        let sent = peer.queued_sends().msgs;
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].command.as_str(), "version");
        let version: VersionMessage = deserialize(&sent[0].payload).expect("a version");
        assert_eq!(version.start_height, 1234);
        assert_eq!(version.relay, relay);
        assert_eq!(r.host().reject_incoming_txs(&peer), !relay);
    }
}

/// D17: a finalized connection's requests and charges are resolved and its hub delivery
/// closed, and its loss is counted before the events announcing it.
#[tokio::test(start_paused = true)]
async fn finalize_resolves_ledger_hub_and_charges() {
    let r = router();
    let (peer, _far) = ordinary(&r, IP);
    let from = report(&r, &peer);
    let id = from.id();
    let book = {
        let mut conns = r.shared.conns.lock();
        let conn = conns.get_mut(&peer.id()).expect("tracked");
        conn.admitted = true;
        conn.book.clone()
    };

    let ledger = r.shared.ledger.clone();
    let kinds = [MessageType::Headers];
    let sub =
        Subscription::new(&r.shared.hub, &kinds, SubCap::for_kind(kinds[0]), ledger.clone(), {
            Arc::new(|| {})
        });
    let headers = GetHeadersMessage::new(vec![BlockHash::all_zeros()], BlockHash::all_zeros());
    sub.request(0, NetworkMessage::GetHeaders(headers), Priority::Headers).expect("admitted");
    let [(conn, attempt, msg)] =
        ledger.route(&[Route(id)], u64::MAX, &r.shared.costs).try_into().expect("one send");
    let sent = ledger.attach(attempt, conn, book.charge_tracked(&msg)).expect("live");
    assert_eq!(sent.send_if_live(Duration::from_secs(10), |_, _| {}), SendOutcome::Sent);
    assert!(book.in_flight_bytes() > 0);

    let _full = r.shared.hub.subscribe(&[MessageType::Inv], SubCap::from(NonZeroUsize::MIN));
    let offer = || {
        let msg = Arc::new(InboundMessage::new(NetworkMessage::Inv(Vec::new())));
        r.shared.hub.offer(from.clone(), MessageType::Inv, msg, 1, None).ok()
    };
    assert_eq!(offer(), Some(Offer::Delivered));
    assert_eq!(offer(), Some(Offer::Parked));
    assert_eq!(offer(), None, "the connection is parked");

    finalized(&r, &peer).await;
    assert_eq!(book.in_flight_bytes(), 0, "its charges were released");
    let other = Route(PeerId::for_test(id.addr(), u64::MAX - 1));
    assert_eq!(ledger.route(&[other], u64::MAX, &r.shared.costs).len(), 1, "requeued");
    assert_eq!(offer(), Some(Offer::Parked), "its parked delivery is closed");
    assert_eq!(r.disconnects(), 1);
    let addr = id.addr();
    assert_eq!(
        *r.shared.sent.lock(),
        [
            (NetworkEvent::PeerDisconnected(addr), 1),
            (
                NetworkEvent::PeersUpdated {
                    addresses: Vec::new(),
                    best_height: 0,
                },
                1
            ),
        ]
    );
}

/// Our `version` carries our own tip, and `PeersUpdated` the peers' best height, never ours.
#[tokio::test(start_paused = true)]
async fn version_carries_local_tip_and_peers_updated_the_peer_tip() {
    let r = router();
    r.shared.local_tip.store(1234, Ordering::Relaxed);
    r.shared.peer_tip.store(5678, Ordering::Relaxed);
    let (peer, _far) = ordinary(&r, IP);
    let sent = peer.queued_sends().msgs;
    let version: VersionMessage = deserialize(&sent[0].payload).expect("a version");
    assert_eq!(version.start_height, 1234);
    r.shared.conns.lock().get_mut(&peer.id()).expect("tracked").admitted = true;
    finalized(&r, &peer).await;
    let updated = NetworkEvent::PeersUpdated {
        addresses: Vec::new(),
        best_height: 5678,
    };
    assert_eq!(r.shared.sent.lock().last().map(|(event, _)| event), Some(&updated));
}

/// A wrong devnet name scores 100 in `on_version`, which disconnects the peer itself. The legacy
/// network never checks the name, so the router adds no penalty (D22, DEC-2645 (3)).
#[tokio::test(start_paused = true)]
async fn handshake_misbehaviour_gets_no_penalty() {
    let config = ClientConfig::new(dashcore::Network::Devnet).with_devnet(DevnetConfig::new("a"));
    let r = router_with(&config);
    let (peer, _far) = ordinary(&r, IP);
    let mut payload = Vec::new();
    payload.extend(ProtocolVersion::V24_0.get().to_le_bytes());
    payload.extend(ServiceFlags::NODE_NETWORK.get().to_le_bytes());
    payload.extend(0i64.to_le_bytes());
    // addrMe's services, address and port, then addrFrom's.
    payload.extend([0; 26 + 26]);
    payload.extend(1u64.to_le_bytes());
    payload.push(7);
    payload.extend(b"/other/");
    let inputs = VersionInputs {
        our_services: ServiceFlags::NODE_HEADERS_COMPRESSED,
        best_height: 0,
        relay: false,
        now: 0,
    };
    let identity = &r.shared.identity;
    let mut net = PeerNet::new(0);
    let step = on_version(&r.core, &peer, identity, &inputs, &mut net, &payload, &mut r.host());
    assert_eq!(step, Step::Disconnect);
    assert!(peer.disconnect_requested());
    assert!(!discouraged(&r, IP));
}

/// C1: a report about a finalized connection discourages its address through the handle it
/// captured and disconnects the replacement there, as Core's `DisconnectNode(addr)` does. The
/// legacy network bans the address for every one of these kinds, `Undecodable` included.
#[tokio::test(start_paused = true)]
async fn ordinary_late_report_discourages_and_disconnects_replacement() {
    for why in OTHERS {
        let r = router();
        let (first, _a) = ordinary(&r, IP);
        let from = report(&r, &first);
        finalized(&r, &first).await;
        let (replacement, _b) = ordinary(&r, IP);
        r.misbehaving(&from, why);
        assert!(discouraged(&r, IP), "{why:?}");
        assert!(replacement.disconnect_requested(), "{why:?}");
    }
}

/// C1: a manual peer's report, made after a replacement at its address connected, closes only
/// the reported connection: the address is not discouraged and the replacement stays (R8).
#[tokio::test(start_paused = true)]
async fn manual_late_report_leaves_replacement() {
    let r = router();
    let (first, _a) = attach(&r, IP, ConnectionType::Manual, Permissions::NONE);
    let from = report(&r, &first);
    let (replacement, _b) = ordinary(&r, IP);
    r.misbehaving(&from, Misbehaviour::InvalidBlock);
    assert!(first.disconnect_requested());
    assert!(!discouraged(&r, IP));
    assert!(!replacement.disconnect_requested());
}

/// C1: a manual peer reported after its connection left and an ordinary replacement took its
/// address: the stale handle neither discourages the address nor closes the replacement.
#[tokio::test(start_paused = true)]
async fn manual_report_after_its_connection_left_leaves_replacement() {
    let r = router();
    let (first, _a) = attach(&r, IP, ConnectionType::Manual, Permissions::NONE);
    let from = report(&r, &first);
    finalized(&r, &first).await;
    let (replacement, _b) = ordinary(&r, IP);
    r.misbehaving(&from, Misbehaviour::InvalidBlock);
    assert!(!discouraged(&r, IP));
    assert!(!replacement.disconnect_requested());
}

/// C2: a kick reported after its connection left leaves the replacement at its address
/// connected; the address still backs off.
#[tokio::test(start_paused = true)]
async fn kick_report_after_its_connection_left_leaves_replacement() {
    for why in KICKS {
        let r = router();
        let (first, _a) = ordinary(&r, IP);
        let from = report(&r, &first);
        finalized(&r, &first).await;
        let (replacement, _b) = ordinary(&r, IP);
        r.misbehaving(&from, why);
        assert!(!replacement.disconnect_requested(), "{why:?}");
        assert!(!discouraged(&r, IP), "{why:?}");
        assert!(r.shared.backoff.lock().contains_key(&from.addr()), "{why:?}");
    }
}

/// C1: the exemption is the reported connection's: a noban replacement at the address does not
/// exempt an ordinary connection's report.
#[tokio::test(start_paused = true)]
async fn noban_replacement_does_not_exempt_ordinary_report() {
    let r = router();
    let (first, _a) = ordinary(&r, IP);
    let from = report(&r, &first);
    finalized(&r, &first).await;
    let (replacement, _b) = attach(&r, IP, ConnectionType::OutboundFullRelay, Permissions::NO_BAN);
    r.misbehaving(&from, Misbehaviour::InvalidBlock);
    assert!(discouraged(&r, IP));
    assert!(replacement.disconnect_requested());
}

/// A noban or local peer's report closes only the reported connection and discourages nothing
/// (R8).
#[tokio::test(start_paused = true)]
async fn noban_and_local_reports_close_only_their_connection() {
    for (ip, permissions) in [(IP, Permissions::NO_BAN), (LOCAL, Permissions::NONE)] {
        let r = router();
        let (first, _a) = attach(&r, ip, ConnectionType::OutboundFullRelay, permissions);
        let (second, _b) = ordinary(&r, ip);
        r.misbehaving(&report(&r, &first), Misbehaviour::InvalidBlock);
        assert!(first.disconnect_requested(), "{ip:?}");
        assert!(!second.disconnect_requested(), "{ip:?}");
        assert!(!discouraged(&r, ip), "{ip:?}");
    }
}

/// A noban or local peer reported after its connection left and an ordinary connection took its
/// address: the stale handle neither discourages the address nor closes that connection (R8).
#[tokio::test(start_paused = true)]
async fn noban_and_local_reports_after_their_connection_left_leave_replacement() {
    for (ip, permissions) in [(IP, Permissions::NO_BAN), (LOCAL, Permissions::NONE)] {
        let r = router();
        let (first, _a) = attach(&r, ip, ConnectionType::OutboundFullRelay, permissions);
        let from = report(&r, &first);
        finalized(&r, &first).await;
        let (replacement, _b) = ordinary(&r, ip);
        r.misbehaving(&from, Misbehaviour::InvalidBlock);
        assert!(!replacement.disconnect_requested(), "{ip:?}");
        assert!(!discouraged(&r, ip), "{ip:?}");
    }
}

/// D2: a handle compares by its connection, so two connections at one address differ.
#[tokio::test]
async fn router_handle_compares_by_connection() {
    let r = router();
    let (first, _a) = ordinary(&r, IP);
    let (second, _b) = ordinary(&r, IP);
    assert_eq!(first.addr().service, second.addr().service);
    assert_eq!(RouterHandle(first.clone()), RouterHandle(first.clone()));
    assert_ne!(RouterHandle(first), RouterHandle(second));
}

/// C2: a filter kind kicks only its connection and backs its address off for ten minutes,
/// never discouraging it.
#[tokio::test(start_paused = true)]
async fn kick_kind_disconnects_only_its_connection() {
    for why in KICKS {
        let r = router();
        let (first, _a) = ordinary(&r, IP);
        let (second, _b) = ordinary(&r, IP);
        let from = report(&r, &first);
        let until = r.core.clock().steady() + Duration::from_secs(10 * 60);
        r.misbehaving(&from, why);
        assert!(first.disconnect_requested(), "{why:?}");
        assert!(!second.disconnect_requested(), "{why:?}");
        assert!(!discouraged(&r, IP), "{why:?}");
        assert_eq!(r.shared.backoff.lock().get(&from.addr()), Some(&until), "{why:?}");
    }
}

/// C2: a filter kind leaves a manual or local peer connected, with no back-off.
#[tokio::test(start_paused = true)]
async fn kick_kind_spares_manual_and_local() {
    for why in KICKS {
        for (ip, conn_type) in
            [(IP, ConnectionType::Manual), (LOCAL, ConnectionType::OutboundFullRelay)]
        {
            let r = router();
            let (peer, _far) = attach(&r, ip, conn_type, Permissions::NONE);
            r.misbehaving(&report(&r, &peer), why);
            assert!(!peer.disconnect_requested(), "{why:?} {conn_type:?}");
            assert!(r.shared.backoff.lock().is_empty(), "{why:?} {conn_type:?}");
            assert!(!discouraged(&r, ip), "{why:?} {conn_type:?}");
        }
    }
}
