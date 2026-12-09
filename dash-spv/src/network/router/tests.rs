use std::future::Future;
use std::num::NonZeroUsize;
use std::pin::Pin;
use std::sync::atomic::AtomicI64;
use std::sync::Barrier;
use std::time::Duration;

use dash_clock::{NodeSeconds, SystemClock};
use dash_p2p::handshake::{on_version, PeerNet};
use dash_p2p::{
    Address, Attach, ConnectionType, MemSocket, NetAddr, Permissions, Service, Step, Why,
};
use dashcore::consensus::deserialize;
use dashcore::hashes::sha256d;
use dashcore::network::message::NetworkMessage;
use dashcore::network::message_blockdata::GetHeadersMessage;
use dashcore::network::message_network::VersionMessage;
use dashcore::BlockHash;

use super::drain::{DRAIN_BUDGET, TIMER_TICK};
use super::*;
use crate::client::devnet::DevnetConfig;
use crate::network::hub::Offer;
use crate::network::ledger::{BlockReason, RoutePeer, SendOutcome};
use crate::network::{InboundMessage, MessageType, Priority, SubCap, Subscription, TokioClock};

const IP: [u8; 4] = [1, 2, 3, 4];
const IP2: [u8; 4] = [5, 6, 7, 8];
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

/// The Tokio clock, with a node time the test can move forward.
#[derive(Default)]
struct Shifted(AtomicI64);

impl Clock for Shifted {
    fn node_now(&self) -> NodeSeconds {
        NodeSeconds(SystemClock.node_now().0 + self.0.load(Ordering::Relaxed))
    }
    fn steady(&self) -> std::time::Instant {
        tokio::time::Instant::now().into_std()
    }
}

fn router_on(config: &ClientConfig, clock: Arc<dyn Clock>) -> SpvRouter {
    let deps = RouterDeps {
        rt: Handle::current(),
        resolver: Arc::new(NoResolver),
        clock,
    };
    SpvRouter::build(config, deps).expect("a router")
}

fn router_with(config: &ClientConfig) -> SpvRouter {
    router_on(config, Arc::new(TokioClock))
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
/// removes the connection from `conns` in its last critical section.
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
        assert!(RouterHost.reject_incoming_txs(&peer), "no senddsq");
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
        conn.admitted = Some(0);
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
    let (peer, _far) = ordinary(&r, IP);
    let sent = peer.queued_sends().msgs;
    let version: VersionMessage = deserialize(&sent[0].payload).expect("a version");
    assert_eq!(version.start_height, 1234);
    r.shared.admit(&peer, 5678);
    let updated = NetworkEvent::PeersUpdated {
        addresses: vec![addr_of(&r, &peer)],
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
    let step = on_version(&r.core, &peer, identity, &inputs, &mut net, &payload, &mut RouterHost);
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

/// The far end of a connection, speaking V1 on regtest.
struct Far {
    sock: MemSocket,
    magic: [u8; 4],
    buf: Vec<u8>,
    got: Vec<(String, Vec<u8>)>,
}

impl Far {
    fn new(r: &SpvRouter, sock: MemSocket) -> Self {
        Self {
            sock,
            magic: r.core.config().params.message_start,
            buf: Vec::new(),
            got: Vec::new(),
        }
    }

    fn send(&self, cmd: &str, payload: &[u8]) {
        let mut name = [0u8; 12];
        name[..cmd.len()].copy_from_slice(cmd.as_bytes());
        let mut frame = self.magic.to_vec();
        frame.extend(name);
        frame.extend((payload.len() as u32).to_le_bytes());
        frame.extend(&sha256d::Hash::hash(payload).as_byte_array()[..4]);
        frame.extend(payload);
        self.sock.inject(&frame);
    }

    /// Every message the router sent so far.
    fn got(&mut self) -> &[(String, Vec<u8>)] {
        self.buf.extend(self.sock.drain());
        while self.buf.len() >= 24 {
            let len = u32::from_le_bytes(self.buf[16..20].try_into().expect("4 bytes")) as usize;
            if self.buf.len() < 24 + len {
                break;
            }
            let cmd = String::from_utf8_lossy(&self.buf[4..16]).trim_end_matches('\0').to_string();
            self.got.push((cmd, self.buf[24..24 + len].to_vec()));
            self.buf.drain(..24 + len);
        }
        &self.got
    }

    fn count(&mut self, cmd: &str) -> usize {
        self.got().iter().filter(|(c, _)| c == cmd).count()
    }

    fn last(&mut self, cmd: &str) -> Option<Vec<u8>> {
        self.got().iter().rev().find(|(c, _)| c == cmd).map(|(_, payload)| payload.clone())
    }
}

/// Waits on the paused clock until `done`.
async fn until(mut done: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(600), async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("in time");
}

/// A full node's `version` at `height`.
fn version_payload(r: &SpvRouter, height: i32) -> Vec<u8> {
    let services = ServiceFlags::NODE_NETWORK | ServiceFlags::NODE_HEADERS_COMPRESSED;
    let mut payload = Vec::new();
    payload.extend(ProtocolVersion::V24_0.get().to_le_bytes());
    payload.extend(services.get().to_le_bytes());
    payload.extend(r.core.clock().node_now().0.to_le_bytes());
    payload.extend([0; 26 + 26]);
    payload.extend(7u64.to_le_bytes());
    payload.push(0);
    payload.extend(height.to_le_bytes());
    payload.push(1);
    payload
}

/// An outbound connection to `ip` whose peer completed the handshake at `height`.
async fn handshaken(r: &SpvRouter, ip: [u8; 4], height: i32) -> (PeerHandle, Far) {
    let (peer, sock) = ordinary(r, ip);
    let far = Far::new(r, sock);
    far.send("version", &version_payload(r, height));
    far.send("verack", &[]);
    until(|| peer.successfully_connected()).await;
    (peer, far)
}

/// How many messages the drain has taken from `peer`.
fn pops(r: &SpvRouter, peer: &PeerHandle) -> usize {
    r.shared.popped.lock().iter().filter(|&&id| id == peer.id()).count()
}

/// Waits until the drain has taken `n` more messages from `peer` and its replies are written.
async fn taken(r: &SpvRouter, peer: &PeerHandle, from: usize, n: usize) {
    until(|| pops(r, peer) >= from + n || peer.disconnect_requested()).await;
    until(|| peer.send_queue_empty() || peer.disconnect_requested()).await;
}

fn addr_of(r: &SpvRouter, peer: &PeerHandle) -> SocketAddr {
    r.shared.conns.lock()[&peer.id()].id.addr()
}

/// The events sent, each `PeersUpdated`'s addresses sorted.
fn events(r: &SpvRouter) -> Vec<(NetworkEvent, u64)> {
    let mut sent = r.shared.sent.lock().clone();
    for (event, _) in &mut sent {
        if let NetworkEvent::PeersUpdated {
            addresses,
            ..
        } = event
        {
            addresses.sort();
        }
    }
    sent
}

fn updated(mut addresses: Vec<SocketAddr>, best_height: u32) -> NetworkEvent {
    addresses.sort();
    NetworkEvent::PeersUpdated {
        addresses,
        best_height,
    }
}

fn counted(n: &AtomicU64) -> u64 {
    n.load(Ordering::Relaxed)
}

/// `n` v1 `addr` entries at routable addresses, stamped `time`.
fn addr_payload(n: u16, time: u32) -> Vec<u8> {
    let mut payload = if n < 0xfd {
        vec![n as u8]
    } else {
        let mut v = vec![0xfd];
        v.extend(n.to_le_bytes());
        v
    };
    for i in 0..n {
        payload.extend(time.to_le_bytes());
        payload.extend(ServiceFlags::NODE_NETWORK.get().to_le_bytes());
        payload.extend([0; 10]);
        payload.extend([0xff, 0xff, 8, 8, (i >> 8) as u8, i as u8]);
        payload.extend(9999u16.to_be_bytes());
    }
    payload
}

/// Blocks `peers` from the drain until their far ends' frames are queued, so a pass finds them
/// all at once.
async fn queued_while_blocked(r: &SpvRouter, peers: &[(&PeerHandle, &Far, usize)]) {
    let now = r.core.clock().steady();
    for (peer, far, n) in peers {
        r.shared.ledger.block(report(r, peer).id(), BlockReason::Park, now);
        for i in 0..*n {
            far.send("ping", &(i as u64).to_le_bytes());
        }
    }
    until(|| {
        peers.iter().all(|(peer, far, _)| far.sock.in_flight() == 0 && !peer.recv_queue_empty())
    })
    .await;
    r.shared.popped.lock().clear();
    for (peer, _, _) in peers {
        r.shared.ledger.unblock(report(r, peer).id(), BlockReason::Park, now);
    }
}

/// The handshake runs through dash-p2p over a socket: the connection is announced at the
/// peer's height, and the router never asks for CoinJoin queues, with mempool tracking or not.
#[tokio::test(start_paused = true)]
async fn handshake_completes_over_memsocket() {
    for relay in [false, true] {
        let mut config = ClientConfig::regtest();
        config.enable_mempool_tracking = relay;
        let r = router_with(&config);
        let (peer, mut far) = handshaken(&r, IP, 100).await;
        until(|| far.count("ping") == 1).await;
        let sent: Vec<_> = far.got().iter().map(|(cmd, _)| cmd.as_str()).collect();
        assert_eq!(&sent[..3], ["version", "sendaddrv2", "verack"], "{relay}");
        assert!(sent.contains(&"sendheaders2"), "{sent:?}");
        assert!(!sent.contains(&"senddsq"), "{sent:?}");
        let addr = addr_of(&r, &peer);
        assert_eq!(r.connected_peers(), [addr]);
        assert_eq!(
            events(&r),
            [(NetworkEvent::PeerConnected(addr), 0), (updated(vec![addr], 100), 0)]
        );
    }
}

/// A connection is announced, counted and listed from its handshake on, not from its attach.
#[tokio::test(start_paused = true)]
async fn admission_follows_the_handshake() {
    let r = router();
    let (peer, sock) = ordinary(&r, IP);
    let mut far = Far::new(&r, sock);
    far.send("version", &version_payload(&r, 5));
    until(|| far.count("verack") == 1).await;
    assert!(r.peer_ref(&peer).is_some(), "tracked");
    assert_eq!(r.connected_count(), 0);
    assert!(r.connected_peers().is_empty());
    assert!(events(&r).is_empty());
    far.send("verack", &[]);
    until(|| r.connected_count() == 1).await;
    let addr = addr_of(&r, &peer);
    assert_eq!(events(&r), [(NetworkEvent::PeerConnected(addr), 0), (updated(vec![addr], 5), 0)]);
}

/// B1/R5: the gates never refuse transactions, so a requested `qrinfo` or `mnlistdiff` reaches
/// the registry with mempool tracking off.
#[tokio::test(start_paused = true)]
async fn requested_qrinfo_admitted_with_mempool_off() {
    let mut config = ClientConfig::regtest();
    config.enable_mempool_tracking = false;
    let r = router_with(&config);
    let (peer, far) = handshaken(&r, IP, 1).await;
    let from = pops(&r, &peer);
    far.send("qrinfo", &[]);
    far.send("mnlistdiff", &[]);
    taken(&r, &peer, from, 2).await;
    assert!(!peer.disconnect_requested());
    assert_eq!(counted(&r.shared.counts.deferred), 2);
}

/// The registry's ignored and unknown commands are counted and dropped, never penalised.
#[tokio::test(start_paused = true)]
async fn sendcmpct_cmpctblock_dsq_ignored_and_counted() {
    let r = router();
    let (peer, far) = handshaken(&r, IP, 1).await;
    let from = pops(&r, &peer);
    for cmd in ["sendcmpct", "cmpctblock", "dsq", "nonsense"] {
        far.send(cmd, &[1, 2, 3]);
    }
    taken(&r, &peer, from, 4).await;
    let counts = &r.shared.counts;
    assert_eq!((counted(&counts.ignored), counted(&counts.unknown)), (3, 1));
    assert!(!peer.disconnect_requested());
    assert!(!discouraged(&r, IP));
}

/// A peer's ping is answered with its nonce, and the peer's answer to ours is recorded.
#[tokio::test(start_paused = true)]
async fn ping_answered_and_pong_recorded() {
    let r = router();
    let (peer, mut far) = handshaken(&r, IP, 1).await;
    until(|| far.count("ping") == 1).await;
    let from = pops(&r, &peer);
    far.send("ping", &42u64.to_le_bytes());
    taken(&r, &peer, from, 1).await;
    assert_eq!(far.last("pong"), Some(42u64.to_le_bytes().to_vec()));
    assert_eq!(peer.min_ping_us(), i64::MAX);
    let nonce = far.last("ping").expect("our ping");
    far.send("pong", &nonce);
    taken(&r, &peer, from, 2).await;
    assert_ne!(peer.min_ping_us(), i64::MAX, "the pong is recorded");
}

/// Pings reach a read-blocked connection, whose input waits until it is unblocked.
#[tokio::test(start_paused = true)]
async fn ping_sent_to_a_read_blocked_connection() {
    let clock = Arc::new(Shifted::default());
    let r = router_on(&ClientConfig::regtest(), clock.clone());
    let (peer, mut far) = handshaken(&r, IP, 1).await;
    until(|| far.count("ping") == 1).await;
    let nonce = far.last("ping").expect("our ping");
    far.send("pong", &nonce);
    until(|| peer.min_ping_us() != i64::MAX).await;

    let id = report(&r, &peer).id();
    r.shared.ledger.block(id, BlockReason::Park, clock.steady());
    far.send("ping", &7u64.to_le_bytes());
    clock.0.store(121, Ordering::Relaxed);
    tokio::time::sleep(TIMER_TICK * 2).await;
    until(|| peer.send_queue_empty()).await;
    assert_eq!(far.count("ping"), 2, "pinged while read-blocked");
    assert_eq!(far.count("pong"), 0, "its input waits");
    r.shared.ledger.unblock(id, BlockReason::Park, clock.steady());
    until(|| far.count("pong") == 1).await;
}

/// One message per connection per round.
#[tokio::test(start_paused = true)]
async fn drain_is_fair_across_connections() {
    let r = router();
    let (a, sa) = ordinary(&r, IP);
    let (b, sb) = ordinary(&r, IP2);
    let (fa, fb) = (Far::new(&r, sa), Far::new(&r, sb));
    queued_while_blocked(&r, &[(&a, &fa, 5), (&b, &fb, 3)]).await;
    NetEvents::wake(&*r.shared);
    until(|| r.shared.popped.lock().len() == 8).await;
    let (a, b) = (a.id(), b.id());
    assert_eq!(*r.shared.popped.lock(), [a, b, a, b, a, b, a, a]);
}

/// A pass takes at most `DRAIN_BUDGET` messages, then the drain yields before the next.
#[tokio::test(start_paused = true)]
async fn drain_yields_after_its_budget() {
    let r = router();
    let (peer, sock) = ordinary(&r, IP);
    let far = Far::new(&r, sock);
    queued_while_blocked(&r, &[(&peer, &far, 100)]).await;
    NetEvents::wake(&*r.shared);
    let mut taken = 0;
    for _ in 0..1000 {
        tokio::task::yield_now().await;
        taken = r.shared.popped.lock().len();
        if taken > 0 {
            break;
        }
    }
    assert_eq!(taken, DRAIN_BUDGET, "the first pass yields at its budget");
    until(|| r.shared.popped.lock().len() == 100).await;
}

/// A message queued after the drain's final scan, before it parks, ends the park at once, with
/// no timer wake.
#[tokio::test(start_paused = true)]
async fn no_wake_is_lost_between_scan_and_park() {
    let r = router();
    let (peer, sock) = ordinary(&r, IP);
    let far = Far::new(&r, sock);
    tokio::time::sleep(Duration::from_millis(10)).await;
    let start = tokio::time::Instant::now();
    NetEvents::wake(&*r.shared);
    far.send("ping", &[0; 8]);
    for _ in 0..1000 {
        if !r.shared.popped.lock().is_empty() {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(*r.shared.popped.lock(), [peer.id()]);
    assert!(start.elapsed() < TIMER_TICK);
}

/// m-3: an admission while a finalize cleans up is announced wholly before the loss, one after
/// it wholly after; each `PeersUpdated` lists the announced set, and a change that leaves no
/// peer counts the loss first.
#[tokio::test(start_paused = true)]
async fn admission_racing_a_finalize_keeps_the_announcements_in_order() {
    for during in [true, false] {
        let r = router();
        let (a, _fa) = ordinary(&r, IP);
        let (b, _fb) = ordinary(&r, IP2);
        let (addr_a, addr_b) = (addr_of(&r, &a), addr_of(&r, &b));
        r.shared.admit(&a, 10);
        r.shared.sent.lock().clear();
        let pause = Arc::new(Barrier::new(2));
        if during {
            *r.shared.finalize_pause.lock() = Some(pause.clone());
        }
        let (shared, core, gone) = (r.shared.clone(), r.core.clone(), a.clone());
        let finalize = std::thread::spawn(move || shared.finalize(&core, &gone));
        if during {
            pause.wait();
            assert!(r.peer_ref(&a).is_none(), "closing: out of routing");
            r.shared.admit(&b, 20);
            pause.wait();
        }
        finalize.join().expect("finalize");
        if during {
            assert_eq!(
                events(&r),
                [
                    (NetworkEvent::PeerConnected(addr_b), 0),
                    (updated(vec![addr_a, addr_b], 20), 0),
                    (NetworkEvent::PeerDisconnected(addr_a), 0),
                    (updated(vec![addr_b], 20), 0),
                ]
            );
        } else {
            r.shared.admit(&b, 20);
            assert_eq!(
                events(&r),
                [
                    (NetworkEvent::PeerDisconnected(addr_a), 1),
                    (updated(vec![], 0), 1),
                    (NetworkEvent::PeerConnected(addr_b), 1),
                    (updated(vec![addr_b], 20), 1),
                ]
            );
        }
    }
}

/// n-1: `admit` passes over a connection that a finalize is closing, so it is never counted or
/// announced.
#[tokio::test(start_paused = true)]
async fn admit_skips_a_closing_connection() {
    let r = router();
    let (a, _fa) = ordinary(&r, IP);
    let pause = Arc::new(Barrier::new(2));
    *r.shared.finalize_pause.lock() = Some(pause.clone());
    let (shared, core, gone) = (r.shared.clone(), r.core.clone(), a.clone());
    let finalize = std::thread::spawn(move || shared.finalize(&core, &gone));
    pause.wait();
    r.shared.admit(&a, 5);
    let during = (r.connected_count(), events(&r));
    pause.wait();
    finalize.join().expect("finalize");
    assert_eq!(during, (0, vec![]), "not admitted while closing");
    assert!(events(&r).is_empty(), "nothing announced");
}

/// Yields, never moving the paused clock, until `done` or for a bounded number of turns.
async fn yielded(mut done: impl FnMut() -> bool) {
    for _ in 0..1000 {
        if done() {
            return;
        }
        tokio::task::yield_now().await;
    }
}

/// Neon m-1: a `verack` that ends a pass is followed by the first `ping` in that pass, as
/// Core's `SendMessages` runs after `ProcessMessages`.
#[tokio::test(start_paused = true)]
async fn first_ping_follows_the_verack_in_its_pass() {
    let r = router();
    let (peer, sock) = ordinary(&r, IP);
    let mut far = Far::new(&r, sock);
    far.send("version", &version_payload(&r, 1));
    until(|| far.count("verack") == 1).await;
    let (from, start) = (pops(&r, &peer), tokio::time::Instant::now());
    far.send("verack", &[]);
    yielded(|| far.count("ping") == 1).await;
    assert_eq!(pops(&r, &peer), from + 1);
    assert_eq!(far.count("ping"), 1, "pinged in the verack's pass");
    assert_eq!(start.elapsed(), Duration::ZERO);
}

/// Neon m-1: a `pong` queued before the pass that runs past the ping deadline is taken first,
/// so it is recorded and the peer is not dropped for a ping timeout.
#[tokio::test(start_paused = true)]
async fn pong_queued_at_the_ping_deadline_is_recorded() {
    let clock = Arc::new(Shifted::default());
    let r = router_on(&ClientConfig::regtest(), clock.clone());
    let (peer, mut far) = handshaken(&r, IP, 1).await;
    until(|| far.count("ping") == 1).await;
    let id = report(&r, &peer).id();
    r.shared.ledger.block(id, BlockReason::Park, clock.steady());
    let nonce = far.last("ping").expect("our ping");
    far.send("pong", &nonce);
    until(|| far.sock.in_flight() == 0 && !peer.recv_queue_empty()).await;
    let from = pops(&r, &peer);
    clock.0.store(20 * 60 + 1, Ordering::Relaxed);
    r.shared.ledger.unblock(id, BlockReason::Park, clock.steady());
    NetEvents::wake(&*r.shared);
    yielded(|| pops(&r, &peer) > from || peer.disconnect_requested()).await;
    assert!(!peer.disconnect_requested(), "no ping timeout");
    assert_eq!(pops(&r, &peer), from + 1);
    assert_ne!(peer.min_ping_us(), i64::MAX, "the pong is recorded");
}

/// Opus m-1: a dropped router frees its shared state once the drain is aborted, with a
/// handshaken connection or none; the connection table keeps no peer that points back at it.
#[tokio::test(start_paused = true)]
async fn dropped_router_frees_its_shared_state() {
    for connected in [true, false] {
        let r = router();
        let far = if connected {
            Some(handshaken(&r, IP, 1).await.1)
        } else {
            None
        };
        let shared = Arc::downgrade(&r.shared);
        drop(r);
        yielded(|| shared.upgrade().is_none()).await;
        assert!(shared.upgrade().is_none(), "freed, connected: {connected}");
        drop(far);
    }
}

/// `PeersUpdated` carries the best height among the connected peers' versions, lowered again
/// when that peer leaves.
#[tokio::test(start_paused = true)]
async fn peers_updated_carries_the_best_connected_height() {
    let r = router();
    let (a, _fa) = handshaken(&r, IP, 100).await;
    let (b, _fb) = handshaken(&r, IP2, 300).await;
    let (addr_a, addr_b) = (addr_of(&r, &a), addr_of(&r, &b));
    assert_eq!(events(&r).last().map(|(e, _)| e.clone()), Some(updated(vec![addr_a, addr_b], 300)));
    finalized(&r, &b).await;
    assert_eq!(events(&r).last().map(|(e, _)| e.clone()), Some(updated(vec![addr_a], 100)));
    assert_eq!(r.shared.peer_tip.load(Ordering::Relaxed), 100);
}

/// Q10: `addr` fills AddrMan, its relay list goes nowhere, and an oversized one is only logged.
#[tokio::test(start_paused = true)]
async fn addr_relay_list_is_dropped() {
    let r = router();
    let (a, mut fa) = handshaken(&r, IP, 1).await;
    let (_b, mut fb) = handshaken(&r, IP2, 1).await;
    let now = r.core.clock().node_now().0 as u32;
    fa.send("addr", &addr_payload(1, now));
    fa.send("addr", &addr_payload(3, now));
    fa.send("ping", &9u64.to_le_bytes());
    until(|| fa.count("pong") == 1).await;
    assert!(r.core.addrman().size(None, None) > 0, "AddrMan took the addresses");
    assert_eq!((fa.count("addr"), fb.count("addr")), (0, 0));
    let from = pops(&r, &a);
    fa.send("addr", &addr_payload(1001, now));
    taken(&r, &a, from, 1).await;
    assert!(!a.disconnect_requested());
    assert!(!discouraged(&r, IP));
}
