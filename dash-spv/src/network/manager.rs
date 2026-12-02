use std::{
    collections::{HashMap, HashSet, VecDeque},
    net::SocketAddr,
    sync::{
        atomic::{AtomicU32, AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};

// Tokio's clock, so tests can pause time to drive the request-timeout machinery.
use tokio::time::Instant;

use dashcore::network::constants::ServiceFlags;
use dashcore::network::message::NetworkMessage;
use dashcore::network::message_filter::GetCFilters;
use dashcore::{BlockHash, Header};
use futures::stream::{FuturesUnordered, StreamExt};
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::sync::{broadcast, Mutex, Notify};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// Bounded concurrent handshakes per probe round.
const CONNECT_CHUNK: usize = 16;

/// A peer is "very bad", taken only as a last resort when the set would otherwise be
/// empty, at a handshake ping of this multiple of the best ping seen, and never below
/// [`BAD_LAG_FLOOR_MS`]. Relative, so a slow link (every peer far away) still fills
/// the set instead of probing forever for a peer that does not exist.
const BAD_LAG_MULTIPLIER: u32 = 3;
const BAD_LAG_FLOOR_MS: u32 = 1000;

/// Shortest time between two slow-peer swaps.
const SWAP_COOLDOWN: Duration = Duration::from_secs(60);

/// How often the supervisor re-checks a below-cap set and probes to keep filling.
const FILL_TICK: Duration = Duration::from_secs(2);

const DIAL_MARGIN: usize = 2;
const CONNECT_DEADLINE: Duration = Duration::from_secs(20);

/// How long the router sleeps on a full-capacity stall before re-evaluating. It
/// wakes early whenever a response frees a slot or the timeout monitor kicks a
/// peer; this is just a backstop so it never sleeps on a notify that never comes.
const STALL_CHECK: Duration = Duration::from_secs(5);

/// A request unanswered this long is treated as dead: the timeout monitor re-queues
/// it and kicks the peer holding it. Deliberately aggressive: replacing a peer that
/// stopped answering is faster than waiting for it; merely-slow peers are already
/// throttled by their per-peer cap.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// A far peer gets this many handshake pings instead, when that is longer: its round
/// trip alone can eat most of [`REQUEST_TIMEOUT`], leaving no room to queue work there.
const REQUEST_TIMEOUT_LAGS: u32 = 6;

/// The request timeout for a peer with handshake ping `lag_ms`.
fn request_timeout(lag_ms: u32) -> Duration {
    REQUEST_TIMEOUT.max(Duration::from_millis(lag_ms as u64) * REQUEST_TIMEOUT_LAGS)
}

/// How long a peer's reader may wait for queue space, with work on the wire and no reply
/// settled, before that work goes to other peers (BL-1070, DEC-2276).
fn wait_ceiling(lag_ms: u32) -> Duration {
    (request_timeout(lag_ms) * ANSWER_TIMEOUTS).max(Duration::from_secs(60))
}

const MAX_ADDR_PER_MESSAGE: usize = 1000;

/// How often the timeout monitor scans the outstanding-request registry.
const TIMEOUT_CHECK: Duration = Duration::from_secs(1);

use crate::error::{NetworkError, NetworkResult};
use crate::network::bans::{Ban, Bans};
use crate::network::inbox::Inbox;
use crate::network::ledger::{Broker, RequestKey, ANSWER_TIMEOUTS};
use crate::network::peer_set::{Admission, PeerSet};
use crate::network::TransportPreference;
use crate::network::{Misbehaviour, NetworkManager, PeerRef, PeerRefInner};
use crate::{
    network::{
        costs::ResponseCosts,
        discovery::PeerDiscoverer,
        peer::{ConnectedPeer, DisconnectedPeer, PeerEvent, PeerHandle, PeerId, INITIAL_CAP_BYTES},
    },
    ClientConfig,
};
use async_trait::async_trait;

/// A peer message plus whatever the network layer worked out while decoding it.
#[derive(Debug, Clone)]
pub struct InboundMessage {
    msg: NetworkMessage,
    header_hashes: Option<Vec<BlockHash>>,
}

impl InboundMessage {
    pub fn new(msg: NetworkMessage) -> Self {
        Self {
            msg,
            header_hashes: None,
        }
    }

    /// Headers message carrying the hashes computed during DIP-25 decompression (which
    /// must hash every header to rebuild `prev_blockhash`), so they are not hashed twice.
    pub fn new_headers(headers_with_hashes: Vec<(Header, BlockHash)>) -> Self {
        let (headers, hashes) = headers_with_hashes.into_iter().unzip();
        Self {
            msg: NetworkMessage::Headers(headers),
            header_hashes: Some(hashes),
        }
    }

    pub fn header_hashes(&self) -> Option<&[BlockHash]> {
        self.header_hashes.as_deref()
    }

    pub fn into_inner(self) -> NetworkMessage {
        self.msg
    }
}

impl std::ops::Deref for InboundMessage {
    type Target = NetworkMessage;

    fn deref(&self) -> &Self::Target {
        &self.msg
    }
}

impl From<NetworkMessage> for InboundMessage {
    fn from(msg: NetworkMessage) -> Self {
        Self::new(msg)
    }
}

/// An inbound message on its way to its subscribers. `Arc` so the pump does not
/// deep-copy a `block`/`cfilter` payload per subscriber.
pub type Inbound = (SocketAddr, Arc<InboundMessage>);
type Subscribers = Mutex<HashMap<MessageType, Vec<UnboundedSender<Inbound>>>>;

/// Message kinds a sync manager can subscribe to; the pump routes by mapping `cmd()` back to one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MessageType {
    Headers,
    Inv,
    CfHeaders,
    CFilter,
    Block,
    MnListDiff,
    QrInfo,
    Tx,
    IsDLock,
    ChainLock,
    MerkleBlock,
    NotFound,
}

impl MessageType {
    pub const ALL: [Self; 12] = [
        Self::Headers,
        Self::Inv,
        Self::CfHeaders,
        Self::CFilter,
        Self::Block,
        Self::MnListDiff,
        Self::QrInfo,
        Self::Tx,
        Self::IsDLock,
        Self::ChainLock,
        Self::MerkleBlock,
        Self::NotFound,
    ];

    pub fn cmd(self) -> &'static str {
        match self {
            MessageType::Headers => "headers",
            MessageType::Inv => "inv",
            MessageType::CfHeaders => "cfheaders",
            MessageType::CFilter => "cfilter",
            MessageType::Block => "block",
            MessageType::MnListDiff => "mnlistdiff",
            MessageType::QrInfo => "qrinfo",
            MessageType::Tx => "tx",
            MessageType::IsDLock => "isdlock",
            MessageType::ChainLock => "clsig",
            MessageType::MerkleBlock => "merkleblock",
            MessageType::NotFound => "notfound",
        }
    }

    pub fn from_cmd(cmd: &str) -> Option<MessageType> {
        Some(match cmd {
            "headers" => MessageType::Headers,
            "inv" => MessageType::Inv,
            "cfheaders" => MessageType::CfHeaders,
            "cfilter" => MessageType::CFilter,
            "block" => MessageType::Block,
            "mnlistdiff" => MessageType::MnListDiff,
            "qrinfo" => MessageType::QrInfo,
            "tx" => MessageType::Tx,
            "isdlock" => MessageType::IsDLock,
            "clsig" => MessageType::ChainLock,
            "merkleblock" => MessageType::MerkleBlock,
            "notfound" => MessageType::NotFound,
            _ => return None,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NetworkEvent {
    PeersUpdated {
        /// Addresses of every connected peer.
        addresses: Vec<SocketAddr>,
        /// Best tip height advertised across those peers.
        best_height: u32,
    },
    PeerConnected(SocketAddr),
    PeerDisconnected(SocketAddr),
}

pub struct NetworkState {
    pub(crate) connected: PeerSet,
    pub discoverer: Mutex<PeerDiscoverer>,
    pub bans: Bans,
    pub broker: Broker,
    pub subscribers: Subscribers,
    pub inbound: Inbox,
    /// Peers whose reader waited past [`wait_ceiling`], or that still owe the answer to a
    /// filter range moved off them: they are sent no new work.
    pub wait_overdue: parking_lot::Mutex<HashSet<PeerId>>,
    pub bytes: AtomicU64,
    pub global_cap: AtomicU64,
    pub peer_wake: Notify,
    pub costs: Arc<ResponseCosts>,
    pub max_peers: usize,
    pub required_services: ServiceFlags,
    pub user_agent: String,
    pub transport_preference: TransportPreference,
}

impl NetworkState {
    /// PLAN-r3 §2.5.5's legacy rule, judged by what `peer` captured at connect: a manual or
    /// local peer loses only that connection; any other peer's address is banned and every
    /// connection at it closed.
    pub(crate) async fn misbehaving(&self, peer: &PeerRef, why: Misbehaviour) {
        let PeerRefInner::Legacy {
            id,
            manual,
            local,
        } = peer.handle;
        tracing::warn!(target: "dash_spv::network", "{} misbehaved: {:?}", peer.addr, why);
        let exempt = manual || local;
        if !exempt {
            self.bans.ban(peer.addr, Ban::Misbehaved).await;
        }
        for p in self.connected.read().await.iter() {
            if p.id() == id || (!exempt && p.addr() == peer.addr) {
                p.close();
            }
        }
    }
}

pub struct PeerNetworkManager {
    state: Arc<NetworkState>,
    shutdown: CancellationToken,
    session: Mutex<CancellationToken>,
}

impl Drop for PeerNetworkManager {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

impl PeerNetworkManager {
    pub async fn new(config: &ClientConfig) -> Self {
        let max_peers = config.max_peers.max(1) as usize;
        // NETWORK is unconditional: the block pipeline asks for full blocks at
        // arbitrary historical heights (and the gap-limit rescan far more so), which
        // a NETWORK_LIMITED peer stops serving past its last ~288 blocks.
        let mut required_services = ServiceFlags::NETWORK;
        // A filter-syncing client can only use peers that serve compact filters
        // (BIP157 — the same flag also covers compact filter headers).
        if config.enable_filters {
            required_services |= ServiceFlags::COMPACT_FILTERS;
        }
        // Mempool tracking sends `mempool` to every activated peer, and `filterload`
        // too under the BloomFilter strategy. A peer with bloom filters disabled
        // answers the first by dropping us and the second, per BIP111, by banning us.
        if config.enable_mempool_tracking {
            required_services |= ServiceFlags::BLOOM;
        }

        let state = Arc::new(NetworkState {
            connected: PeerSet::new(30),
            discoverer: Mutex::new(PeerDiscoverer::new(config)),
            bans: Bans::new(config.peers.iter().copied()),
            broker: Broker::new(),
            subscribers: Mutex::new(HashMap::new()),
            inbound: Inbox::new(),
            wait_overdue: parking_lot::Mutex::default(),
            bytes: AtomicU64::new(0),
            global_cap: AtomicU64::new(MIN_CAP_BYTES * max_peers as u64),
            peer_wake: Notify::new(),
            costs: Arc::new(ResponseCosts::new()),
            max_peers,
            required_services,
            user_agent: config.user_agent.clone(),
            transport_preference: config.transport_preference,
        });
        let shutdown = CancellationToken::new();

        spawn_pump(state.clone(), shutdown.clone());
        spawn_router(state.clone(), shutdown.clone());
        spawn_timeout_monitor(state.clone(), shutdown.clone());
        spawn_flow_controller(state.clone(), shutdown.clone());

        PeerNetworkManager {
            state,
            session: Mutex::new(shutdown.child_token()),
            shutdown,
        }
    }
}

#[async_trait]
impl NetworkManager for PeerNetworkManager {
    /// Connect to peers and announce them. Separate from `new` so `PeerConnected` and
    /// `PeersUpdated` fire only after the sync managers have subscribed; otherwise they
    /// are lost and e.g. the mempool never sends `filterload`.
    async fn start(&self) {
        let session = {
            let mut session = self.session.lock().await;
            if session.is_cancelled() {
                *session = self.shutdown.child_token();
            }
            session.clone()
        };
        // Non-blocking: the supervisor connects peers in the background and announces each,
        // so sync starts on the first decent one.
        spawn_peer_supervisor(self.state.clone(), session);
    }

    /// Disconnect and announce every peer, and forget the requests in play, so none
    /// of them reaches the peers of the next `start()`.
    async fn stop(&self) {
        tracing::info!(target: "dash_spv::network", "network manager stopping: cancelling peers");
        self.session.lock().await.cancel();
        let disconnected = self.state.connected.clear().await;
        tracing::info!(
            target: "dash_spv::network",
            "network manager stopping: disconnected {} peer(s) {:?}",
            disconnected.len(),
            disconnected,
        );
        self.state.broker.clear().await;
    }

    /// Ask the broker to make a request. De-duplicated by [`RequestKey`]: a request already
    /// queued, on the wire or answered but not yet released is a no-op, so pipelines can
    /// re-declare their whole wanted set every tick. Keyless messages (tx, mempool,
    /// control `getdata`) are queued untracked.
    async fn enqueue(&self, height: u32, msg: NetworkMessage) {
        self.state.broker.enqueue(height, msg).await;
    }

    async fn enqueue_filters(&self, request: GetCFilters, filters: u32) {
        let height = request.start_height;
        self.state
            .broker
            .enqueue_filters(height, NetworkMessage::GetCFilters(request), filters)
            .await;
    }

    /// Send to one specific peer, bypassing the router. Needed for messages that set
    /// state on that remote node (`filterload`/`filterclear`/`mempool` enable relay for
    /// THAT peer). Returns false if the peer is not connected or the write failed.
    async fn send_to(&self, addr: SocketAddr, msg: NetworkMessage) -> bool {
        // Drop the peer-set lock before writing: holding it across a socket write blocks
        // the router, monitor, supervisor and bandwidth controller for up to `WRITE_TIMEOUT`.
        let handle = {
            let peers = self.state.connected.read().await;
            peers.iter().find(|p| p.addr() == addr).map(|p| p.handle())
        };
        let Some(peer) = handle else {
            return false;
        };

        match peer.send(&msg).await {
            Ok(()) => true,
            Err(e) => {
                tracing::warn!(target: "dash_spv::network", "send to {addr} failed: {e}");
                false
            }
        }
    }

    async fn release_request(&self, key: RequestKey) {
        self.state.broker.release(&key).await;
    }

    /// Broadcast a message to all connected peers
    async fn broadcast(&self, msg: NetworkMessage) -> NetworkResult<()> {
        let handles: Vec<PeerHandle> =
            self.state.connected.read().await.iter().map(|p| p.handle()).collect();
        if handles.is_empty() {
            return Err(NetworkError::ConnectionFailed("No connected peers".to_string()));
        }

        let mut writes: FuturesUnordered<_> = handles.iter().map(|peer| peer.send(&msg)).collect();
        let mut delivered = 0;
        while let Some(result) = writes.next().await {
            if result.is_ok() {
                delivered += 1;
            }
        }
        if delivered == 0 {
            return Err(NetworkError::ConnectionFailed("All broadcast sends failed".to_string()));
        }
        Ok(())
    }

    /// Inject a message into the local pump as if it arrived from a peer, so
    /// managers process it through the same path. Uses the `0.0.0.0:0` sentinel
    /// address that managers treat as locally-originated.
    fn dispatch_local(&self, msg: NetworkMessage) -> bool {
        self.state.inbound.push_local(msg.into())
    }

    async fn subscribe(&self, kinds: &[MessageType]) -> UnboundedReceiver<Inbound> {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut subscribers = self.state.subscribers.lock().await;
        for kind in kinds.iter().copied().collect::<HashSet<_>>() {
            subscribers.entry(kind).or_default().push(tx.clone());
        }
        rx
    }

    fn tip(&self) -> u32 {
        self.state.connected.best_tip()
    }

    async fn connected_count(&self) -> u32 {
        self.state.connected.len().await as u32
    }

    fn disconnects(&self) -> u64 {
        self.state.connected.disconnects()
    }

    async fn connected_peers(&self) -> Vec<SocketAddr> {
        self.state.connected.addresses().await
    }

    async fn ban_peer(&self, addr: SocketAddr) {
        self.state.bans.ban(addr, Ban::Misbehaved).await;
        for peer in self.state.connected.read().await.iter().filter(|p| p.addr() == addr) {
            peer.close();
        }
    }

    fn misbehaving(&self, peer: &PeerRef, why: Misbehaviour) {
        let (state, peer) = (self.state.clone(), peer.clone());
        tokio::spawn(async move { state.misbehaving(&peer, why).await });
    }

    fn events(&self) -> broadcast::Receiver<NetworkEvent> {
        self.state.connected.subscribe()
    }
}

fn spawn_router(state: Arc<NetworkState>, shutdown: CancellationToken) -> JoinHandle<()> {
    tokio::spawn(async move {
        let NetworkState {
            broker,
            connected,
            costs,
            global_cap,
            wait_overdue,
            ..
        } = &*state;
        loop {
            if shutdown.is_cancelled() {
                break;
            }
            // Wait for work. `notify` fires both when a message is queued and
            // when a response frees a peer slot.
            if broker.len() == 0 {
                tokio::select! {
                    _ = shutdown.cancelled() => break,
                    _ = broker.notified() => continue,
                }
            }

            let peers: Vec<PeerHandle> = connected
                .read()
                .await
                .iter()
                .filter(|p| !wait_overdue.lock().contains(&p.id()))
                .map(|p| p.handle())
                .collect();
            let sent = broker.route(&peers, global_cap.load(Ordering::Relaxed), costs).await;
            drop(peers);

            if sent == 0 {
                // Every peer is at its in-flight cap: wait for a response or a kicked peer to free
                // a slot (both notify). The sleep is only a backstop against a missed wake.
                tokio::select! {
                    _ = shutdown.cancelled() => break,
                    _ = broker.notified() => {},
                    _ = tokio::time::sleep(STALL_CHECK) => {},
                }
            }
        }
    })
}

/// How often the flow controller re-measures rates and re-sizes the byte caps.
const FLOW_TICK: Duration = Duration::from_millis(250);

/// Weight of a new tick in the rate and in-flight averages (~1 s horizon).
const FLOW_EMA_ALPHA: f64 = 0.25;

/// Ticks of round-trip samples the base round trip is the minimum of (30 s).
const BASE_RTT_TICKS: u64 = 120;

/// Shortest period between adjustments, in ticks; otherwise two round trips.
const MIN_PERIOD_TICKS: u32 = 4;

/// Smallest cap of a peer (and of the link, per peer): one response always fits.
const MIN_CAP_BYTES: u64 = INITIAL_CAP_BYTES;

/// Linear probe per second, per peer: linear in time, not per adjustment, so a far
/// peer (adjusted once per two long round trips) ramps as fast as a near one.
const CAP_STEP_BYTES_PER_SEC: f64 = 512.0 * 1024.0;

/// Added in-flight must buy at least this share of a proportional rate gain, or the
/// path is full and the addition only queued.
const MIN_ELASTICITY: f64 = 0.3;

/// In-flight growth below this is noise, not an experiment to judge.
const MIN_GROWTH: f64 = 0.05;

/// Queue at the bottleneck, as a fraction of the bandwidth-delay product, above which
/// the cap is cut by the excess (TCP Vegas' beta) whatever the rate did.
const QUEUE_HIGH: f64 = 1.0;

/// Queue floor in bytes: responses are lumpy (a filter batch can be 1 MB), so a small
/// bandwidth-delay product must still absorb a couple.
const QUEUE_FLOOR_BYTES: f64 = 1024.0 * 1024.0;

/// Ticks a peer must have been bandwidth bound before its rate is compared, and the
/// span its serving rate is averaged over, so a momentary dip never condemns it.
const SERVING_SAMPLE_TICKS: u32 = 120;

/// A peer serving below this fraction of the best connected peer's rate is slow.
const SLOW_RATE_FRACTION: f64 = 0.25;

/// Unblocked ticks after a wait before the limiter's rate is sampled again: the smallest n
/// with (1 - [`FLOW_EMA_ALPHA`])^n below 5%, so the waited ticks no longer weigh on it.
const REFILL_TICKS: u32 = 11;

/// Sizes a byte cap from throughput alone. Grows it linearly while each addition of
/// in-flight bytes still buys proportionally more bytes/s; once the rate stops
/// following, scales it back by how much of the addition did not pay. As a guard,
/// by Little's law the round trip is `in_flight / rate` and its 30 s minimum the
/// path's base, so `in_flight - rate · base_rtt` is what sits queued (TCP Vegas):
/// more than a bandwidth-delay product of it cuts the cap by the excess.
struct ByteLimiter {
    cap: f64,
    min_cap: f64,
    /// Bytes/s and bytes in flight, averaged over ticks.
    rate: f64,
    in_flight: f64,
    last_bytes: u64,
    /// Monotonic window of (tick, round trip) giving the minimum over the last
    /// [`BASE_RTT_TICKS`].
    rtts: VecDeque<(u64, f64)>,
    ticks: u64,
    base_rtt: f64,
    /// Rate and in-flight at the last adjustment, to judge what it bought.
    prev_rate: f64,
    prev_in_flight: f64,
    since_adjust: u32,
    /// Whether the cap was ever cut: until then it is still ramping, and the rate it
    /// allows says nothing about the peer.
    found_ceiling: bool,
}

impl ByteLimiter {
    fn new(cap: u64, last_bytes: u64) -> Self {
        Self {
            cap: cap as f64,
            min_cap: cap as f64,
            rate: 0.0,
            in_flight: 0.0,
            last_bytes,
            rtts: VecDeque::new(),
            ticks: 0,
            base_rtt: 0.0,
            prev_rate: 0.0,
            prev_in_flight: 0.0,
            since_adjust: 0,
            found_ceiling: false,
        }
    }

    fn rtt(&self) -> f64 {
        self.in_flight / self.rate.max(1.0)
    }

    /// One tick with the cumulative bytes received and the bytes in flight now;
    /// `step` is the linear growth per second.
    fn tick(&mut self, bytes: u64, in_flight: u64, step: f64) -> u64 {
        let tick_s = FLOW_TICK.as_secs_f64();
        let got = bytes.saturating_sub(self.last_bytes) as f64;
        self.last_bytes = bytes;
        self.rate += FLOW_EMA_ALPHA * (got / tick_s - self.rate);
        self.in_flight += FLOW_EMA_ALPHA * (in_flight as f64 - self.in_flight);
        self.ticks += 1;

        // Nothing asked or nothing arriving says nothing about the path.
        if in_flight == 0 || self.rate < 1.0 || self.in_flight < 1.0 {
            return self.cap as u64;
        }
        let rtt = self.rtt();
        while self.rtts.back().is_some_and(|&(_, r)| r >= rtt) {
            self.rtts.pop_back();
        }
        self.rtts.push_back((self.ticks, rtt));
        while self.rtts.front().is_some_and(|&(t, _)| t + BASE_RTT_TICKS < self.ticks) {
            self.rtts.pop_front();
        }
        self.base_rtt = self.rtts.front().map_or(rtt, |&(_, r)| r);

        // One adjustment per two round trips, so each judges the last one's effect.
        self.since_adjust += 1;
        let period = ((2.0 * rtt / tick_s).ceil() as u32).max(MIN_PERIOD_TICKS);
        if self.since_adjust < period {
            return self.cap as u64;
        }
        let step = step * self.since_adjust as f64 * tick_s;
        self.since_adjust = 0;
        let (prev_rate, prev_in_flight) = (self.prev_rate, self.prev_in_flight);
        self.prev_rate = self.rate;
        self.prev_in_flight = self.in_flight;

        let bdp = self.rate * self.base_rtt;
        let queued = self.in_flight - bdp;
        let high = (bdp * QUEUE_HIGH).max(QUEUE_FLOOR_BYTES);
        let growth = if prev_in_flight > 0.0 {
            self.in_flight / prev_in_flight - 1.0
        } else {
            0.0
        };
        let gain = if prev_rate > 0.0 {
            self.rate / prev_rate - 1.0
        } else {
            0.0
        };
        // Growth needs the cap to be what limits us; an under-used cap proves nothing.
        let limited = in_flight as f64 + step >= self.cap;
        if queued > high {
            self.cap -= queued - high;
            self.found_ceiling = true;
        } else if growth > MIN_GROWTH && gain < growth * MIN_ELASTICITY {
            self.cap *= (1.0 + gain.max(0.0)) / (1.0 + growth);
            self.found_ceiling = true;
        } else if limited {
            self.cap += step;
        }
        self.cap = self.cap.max(self.min_cap);
        self.cap as u64
    }
}

/// A peer's limiter plus how fast it serves while bandwidth bound, for eviction.
struct PeerFlow {
    limiter: ByteLimiter,
    serving_rate: f64,
    serving_ticks: u32,
    /// Unblocked ticks since the reader last waited, saturated at [`REFILL_TICKS`].
    unblocked: u32,
}

impl PeerFlow {
    fn new(bytes: u64) -> Self {
        Self {
            limiter: ByteLimiter::new(MIN_CAP_BYTES, bytes),
            serving_rate: 0.0,
            serving_ticks: 0,
            unblocked: REFILL_TICKS,
        }
    }

    /// One tick with the peer's cumulative bytes received, its bytes in flight now,
    /// whether the client's own cap holds back work and whether the peer's reader waited
    /// for queue space. Returns its new cap.
    fn tick(&mut self, bytes: u64, in_flight: u64, link_full: bool, blocked: bool) -> u64 {
        // The router sends a peer work until it reaches its cap or the link cap binds.
        // Short of both, its rate shows how much it was asked for, not its bandwidth.
        // PLAN-r3 §2.5.6: blocked time is excluded from the measured rate, including the
        // limiter's average over it until it refills (DEC-2237).
        self.unblocked = if blocked {
            0
        } else {
            (self.unblocked + 1).min(REFILL_TICKS)
        };
        let bound = self.unblocked >= REFILL_TICKS
            && in_flight > 0
            && (in_flight >= self.limiter.cap as u64 || link_full);
        let cap = self.limiter.tick(bytes, in_flight, CAP_STEP_BYTES_PER_SEC);
        if bound {
            self.serving_ticks += 1;
            let alpha = 1.0 / self.serving_ticks.min(SERVING_SAMPLE_TICKS) as f64;
            self.serving_rate += alpha * (self.limiter.rate - self.serving_rate);
        }
        cap
    }

    /// Returns the peer's serving rate in bytes/s, 0 until measured.
    fn serving_rate(&self) -> u64 {
        let measured = self.limiter.found_ceiling && self.serving_ticks >= SERVING_SAMPLE_TICKS;
        if measured {
            self.serving_rate as u64
        } else {
            0
        }
    }
}

/// Whether `peer`'s reader waits for queue space, or started waiting since `seen` last
/// recorded its count. Leaves the liveness monitor's [`Inbox::read_blocked`] state alone.
/// The flag is read before the count, so a wait that ends between the reads is caught by
/// the flag and one that starts between them by the count.
fn waited_since(seen: &mut HashMap<PeerId, u64>, inbox: &Inbox, peer: PeerId) -> bool {
    let waiting = inbox.waiting(peer);
    #[cfg(test)]
    inbox.between_reads();
    let waits = inbox.waits(peer);
    let moved = seen.insert(peer, waits).unwrap_or(0) != waits;
    moved || waiting
}

/// Sizes the byte caps of every peer and of the client's own link, each with a
/// [`ByteLimiter`] on its own throughput: the router sends while both have room.
/// Also reports how fast each peer serves while bandwidth bound, for [`underserving_peer`].
fn spawn_flow_controller(state: Arc<NetworkState>, shutdown: CancellationToken) -> JoinHandle<()> {
    tokio::spawn(async move {
        let NetworkState {
            bytes,
            global_cap,
            connected,
            peer_wake,
            broker,
            costs,
            inbound,
            wait_overdue,
            ..
        } = &*state;
        let mut global = ByteLimiter::new(MIN_CAP_BYTES, bytes.load(Ordering::Relaxed));
        let mut peers: HashMap<PeerId, PeerFlow> = HashMap::new();
        let mut waits: HashMap<PeerId, u64> = HashMap::new();
        let mut last_underserving: Option<SocketAddr> = None;
        // Bytes read, in flight and cap at each peer's last `peer_speed` line. A peer is
        // reported again only once one of them changes, so an idle client stays quiet.
        let mut reported: HashMap<PeerId, (u64, u64, u64)> = HashMap::new();
        let mut reported_bandwidth = None;
        let mut ticks = 0u64;
        let mut ticker = tokio::time::interval(FLOW_TICK);
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => break,
                _ = ticker.tick() => {}
            }
            ticks += 1;

            let g = connected.read().await;
            if g.is_empty() {
                continue;
            }
            let live: HashSet<PeerId> = g.iter().map(|p| p.id()).collect();
            peers.retain(|id, _| live.contains(id));
            waits.retain(|id, _| live.contains(id));

            let in_flights: Vec<u64> = g.iter().map(ConnectedPeer::in_flight_bytes).collect();
            let total_in_flight: u64 = in_flights.iter().sum();
            let link_full = total_in_flight >= global_cap.load(Ordering::Relaxed);
            for (p, &in_flight) in g.iter().zip(&in_flights) {
                let flow = peers.entry(p.id()).or_insert_with(|| PeerFlow::new(p.bytes_read()));
                let blocked = waited_since(&mut waits, inbound, p.id());
                p.set_cap(flow.tick(p.bytes_read(), in_flight, link_full, blocked));
                p.set_serving_rate(flow.serving_rate());
            }

            global.min_cap = (MIN_CAP_BYTES * g.len() as u64) as f64;
            global.cap = global.cap.max(global.min_cap);
            let step = CAP_STEP_BYTES_PER_SEC * g.len() as f64;
            let cap = global.tick(bytes.load(Ordering::Relaxed), total_in_flight, step);
            global_cap.store(cap, Ordering::Relaxed);

            if ticks.is_multiple_of(2) {
                let caps: u64 = g.iter().map(|p| p.cap()).sum();
                reported.retain(|id, _| live.contains(id));
                let mut any_reported = false;
                for p in g.iter() {
                    let flow = &peers[&p.id()];
                    let snapshot = (p.bytes_read(), p.in_flight_bytes(), p.cap());
                    if reported.insert(p.id(), snapshot) == Some(snapshot) {
                        continue;
                    }
                    any_reported = true;
                    tracing::debug!(
                        target: "peer_speed",
                        "peer {}: cap={} KB in_flight={} KB rate={:.2} MB/s rtt={:.0}ms base={:.0}ms lag={}ms total={:.1} MB",
                        p.addr(),
                        p.cap() >> 10,
                        p.in_flight_bytes() >> 10,
                        flow.limiter.rate / 1e6,
                        flow.limiter.rtt() * 1e3,
                        flow.limiter.base_rtt * 1e3,
                        p.lag_ms(),
                        p.bytes_read() as f64 / 1e6,
                    );
                }
                let bind = if total_in_flight >= cap.min(caps) {
                    if cap <= caps {
                        "global"
                    } else {
                        "peers"
                    }
                } else {
                    "work"
                };
                let snapshot =
                    Some((bytes.load(Ordering::Relaxed), total_in_flight, cap, caps, g.len()));
                if any_reported || reported_bandwidth != snapshot {
                    reported_bandwidth = snapshot;
                    tracing::debug!(
                        target: "peer_speed",
                        "bandwidth: {:.1} MB/s bind={} | global_cap={} sum_peer_cap={} in_flight={} KB | rtt={:.0}ms base={:.0}ms | peers={} | resp KB {:?}",
                        global.rate / 1e6,
                        bind,
                        cap >> 10,
                        caps >> 10,
                        total_in_flight >> 10,
                        global.rtt() * 1e3,
                        global.base_rtt * 1e3,
                        g.len(),
                        costs.expected_kb(),
                    );
                }
            }

            // Only the transition wakes the supervisor, so a peer with no replacement
            // is not re-probed every tick.
            let underserving = underserving_peer(&g, inbound);
            let handles: Vec<PeerHandle> = g
                .iter()
                .filter(|p| !wait_overdue.lock().contains(&p.id()))
                .map(|p| p.handle())
                .collect();
            drop(g);
            if broker.len() == 0 {
                if let Some(height) = broker.hedge(&handles).await {
                    tracing::debug!(target: "dash_spv::network", "endgame: hedged block {}", height);
                }
            }
            if let Some(slow) = underserving.filter(|slow| Some(slow.addr) != last_underserving) {
                tracing::debug!(
                    target: "dash_spv::network",
                    "{} serving at {:.2} MB/s vs best {:.2} MB/s — a replacement is worth probing for",
                    slow.addr,
                    slow.rate as f64 / 1e6,
                    slow.best as f64 / 1e6,
                );
                peer_wake.notify_one();
            }
            last_underserving = underserving.map(|slow| slow.addr);
        }
    })
}

/// Sort key for a connected peer's handshake ping: lower is better, and an
/// unmeasured lag (0) sorts as worst.
fn lag_key(peer: &ConnectedPeer) -> u32 {
    match peer.lag_ms() {
        0 => u32::MAX,
        ms => ms,
    }
}

/// The peer supervisor: the single task that owns the connected-peer set, keeping it
/// filled toward `max_peers` with the lowest-latency peers it can find.
///
/// - Below cap it probes candidates in parallel and accepts those with handshake
///   ping under the bad-lag threshold ([`BAD_LAG_MULTIPLIER`]), announcing each so sync
///   starts on the first. A very
///   bad peer is taken only when the set would otherwise be empty.
/// - At cap it waits to be woken by a lost or underserving peer, then probes for a
///   replacement. No periodic improvement pass: each probe costs a full handshake.
/// - Probed-but-unused peers are closed and remembered in the discoverer so
///   later rounds reconnect the best without probing blindly.
struct Supervisor {
    state: Arc<NetworkState>,
    shutdown: CancellationToken,
    /// Lowest handshake ping seen, the reference for the bad-lag threshold.
    best_lag_ms: AtomicU32,
    /// When a slow peer was last swapped out, for [`SWAP_COOLDOWN`].
    last_swap: Mutex<Option<Instant>>,
}

impl Supervisor {
    async fn run(self) {
        loop {
            self.repair_round().await;

            let short = self.state.connected.read().await.len() < self.state.max_peers;

            tokio::select! {
                _ = self.shutdown.cancelled() => break,
                _ = self.state.peer_wake.notified() => {}
                _ = tokio::time::sleep(FILL_TICK), if short => {}
            }
        }
    }

    async fn next_candidates(&self, want: usize) -> Vec<DisconnectedPeer> {
        let mut out = self.state.discoverer.lock().await.get(want).await;
        let live: HashSet<SocketAddr> =
            self.state.connected.read().await.iter().map(|p| p.addr()).collect();
        let banned = self.state.bans.banned().await;
        let mut seen = HashSet::new();
        out.retain(|p| {
            !live.contains(&p.addr()) && !banned.contains(&p.addr()) && seen.insert(p.addr())
        });
        out
    }

    /// Closes probed-but-unused peers and remembers them for the next round.
    async fn stash_backups(&self, peers: impl IntoIterator<Item = ConnectedPeer>) {
        let mut discoverer = self.state.discoverer.lock().await;
        for peer in peers {
            peer.close();
            discoverer.probed(peer.addr(), peer.lag_ms());
        }
    }

    /// One pass at whatever the peer set needs: fill a deficit, replace a peer that is
    /// underserving the rest, or both.
    async fn repair_round(&self) {
        let (deficit, slow) = {
            let peers = self.state.connected.read().await;
            let deficit = self.state.max_peers.saturating_sub(peers.len());
            // Only look for a laggard once full: below cap every arrival is wanted anyway.
            // Each swap re-sends the work the old peer held, so at most one per cooldown.
            let cooled = self.last_swap.lock().await.is_none_or(|t| t.elapsed() >= SWAP_COOLDOWN);
            let slow = (deficit == 0 && cooled)
                .then(|| underserving_peer(&peers, &self.state.inbound))
                .flatten()
                .map(|slow| slow.id);
            (deficit, slow)
        };
        if deficit == 0 && slow.is_none() {
            return;
        }

        // Scale the probe to the need: a few candidates to find one replacement, a
        // full chunk when several slots are open and sync is waiting on them.
        let want = (deficit.max(1) + DIAL_MARGIN).min(CONNECT_CHUNK);
        let batch = self.next_candidates(want).await;
        if batch.is_empty() {
            return;
        }

        // Take each peer as soon as ITS handshake lands rather than waiting for the batch,
        // so one unreachable address doesn't delay sync. Completion order is itself a
        // latency ranking; the rest of the batch is drained only to bank backups.
        let mut inflight: FuturesUnordered<_> = batch
            .into_iter()
            .map(|c| {
                let addr = c.addr();
                let connect = c.connect(self.state.clone(), self.shutdown.clone());
                async move {
                    let result = tokio::select! {
                        _ = self.shutdown.cancelled() => Err(NetworkError::Timeout),
                        result = tokio::time::timeout(CONNECT_DEADLINE, connect) => {
                            result.unwrap_or(Err(NetworkError::Timeout))
                        }
                    };
                    (addr, result)
                }
            })
            .collect();

        let mut accepted = 0usize;
        let mut replaced: Option<SocketAddr> = None;
        let mut leftover: Vec<ConnectedPeer> = Vec::new();
        while let Some((addr, result)) = inflight.next().await {
            let Ok(peer) = result else {
                self.state.bans.ban(addr, Ban::DialFailed).await;
                continue;
            };
            self.state.bans.dialed(addr).await;
            let handle = peer.handle();
            self.state.connected.raise_best_tip(peer.version().start_height.max(0) as u32);

            let lag = peer.lag_ms();
            if lag > 0 {
                self.best_lag_ms.fetch_min(lag, Ordering::Relaxed);
            }
            let bad_lag = self
                .best_lag_ms
                .load(Ordering::Relaxed)
                .saturating_mul(BAD_LAG_MULTIPLIER)
                .max(BAD_LAG_FLOOR_MS);
            if lag == 0 || lag >= bad_lag {
                leftover.push(peer);
                continue;
            }

            let new_addr = peer.addr();
            let slow = swap_victim(slow, replaced.is_some(), &self.state.inbound);
            match self.state.connected.admit(peer, &self.shutdown, self.state.max_peers, slow).await
            {
                Admission::Joined => accepted += 1,
                Admission::Swapped(old) => {
                    replaced = Some(new_addr);
                    tracing::info!(
                        target: "dash_spv::network",
                        "peer supervisor: swapped out slow {} for {}",
                        old.addr(),
                        new_addr,
                    );
                    // Close it: the pump requeues every request routed to THIS connection, as for any
                    // lost peer. Safe because the departure names a connection, not an address, so a
                    // reconnection to the same peer is not disturbed.
                    old.close();
                    *self.last_swap.lock().await = Some(Instant::now());
                }
                Admission::Full(peer) => {
                    leftover.push(peer);
                    continue;
                }
                Admission::Stopped(peer) => {
                    peer.close();
                    continue;
                }
            }
            let _ = handle.send(&NetworkMessage::GetAddr).await;
        }

        // Last resort: never sit at zero peers. If nothing decent connected and the
        // set is empty, take the least-bad handshake we got so sync can start; a
        // later round upgrades it once a decent peer appears.
        if accepted == 0 && self.state.connected.read().await.is_empty() && !leftover.is_empty() {
            leftover.sort_by_key(lag_key);
            let peer = leftover.remove(0);
            let (addr, lag) = (peer.addr(), peer.lag_ms());
            let handle = peer.handle();
            match self.state.connected.admit(peer, &self.shutdown, self.state.max_peers, None).await
            {
                Admission::Joined => {
                    tracing::warn!(
                        target: "dash_spv::network",
                        "no decent peer available; accepting {} (ping {}ms) as last resort",
                        addr,
                        lag,
                    );
                    let _ = handle.send(&NetworkMessage::GetAddr).await;
                    accepted += 1;
                }
                Admission::Full(peer) => leftover.push(peer),
                // Nothing is swapped out without a slow peer to name.
                Admission::Swapped(peer) | Admission::Stopped(peer) => peer.close(),
            }
        }

        self.stash_backups(leftover).await;

        if accepted > 0 {
            tracing::info!(
                target: "dash_spv::network",
                "peer supervisor: +{} peers -> {}",
                accepted,
                self.state.connected.read().await.len(),
            );
        }
    }
}

/// The address `admit` may swap out: the slow peer named before the round, unless the round
/// already swapped one or that peer's reader has started waiting since (DEC-2196 (b)).
fn swap_victim(slow: Option<PeerId>, replaced: bool, inbox: &Inbox) -> Option<SocketAddr> {
    slow.filter(|id| !replaced && !inbox.waiting(*id)).map(|id| id.addr())
}

/// A peer underserving the rest, with its serving rate and the best one in bytes/s.
#[derive(Clone, Copy)]
struct SlowPeer {
    id: PeerId,
    addr: SocketAddr,
    rate: u64,
    best: u64,
}

/// The connected peer clearly underserving the rest, if any: serving bytes at a small
/// fraction of the best connected peer's rate while bandwidth bound. Relative, so a slow
/// client link (every peer slow alike) never condemns anyone. A peer whose reader waits
/// for queue space is neither ranked nor named (PLAN-r3 §2.5.6).
fn underserving_peer(peers: &[ConnectedPeer], inbox: &Inbox) -> Option<SlowPeer> {
    let measured: Vec<(PeerId, u64)> = peers
        .iter()
        .filter_map(|p| {
            let rate = p.serving_rate();
            (rate > 0 && !inbox.waiting(p.id())).then_some((p.id(), rate))
        })
        .collect();
    // Comparing needs a reference point: with fewer than two measured peers there
    // is no "the rest" to be slow against.
    if measured.len() < 2 {
        return None;
    }
    let best = measured.iter().map(|&(_, r)| r).max().expect("non-empty");
    let (id, worst) = measured.iter().copied().min_by_key(|&(_, r)| r).expect("non-empty");
    ((worst as f64) < best as f64 * SLOW_RATE_FRACTION).then_some(SlowPeer {
        id,
        addr: id.addr(),
        rate: worst,
        best,
    })
}

fn spawn_peer_supervisor(state: Arc<NetworkState>, shutdown: CancellationToken) -> JoinHandle<()> {
    tokio::spawn(
        Supervisor {
            state,
            shutdown,
            best_lag_ms: AtomicU32::new(u32::MAX),
            last_swap: Mutex::new(None),
        }
        .run(),
    )
}

/// Time requests out and evict the peers that stalled on them.
///
/// A peer is a culprit when it has in-flight work, and for a full [`REQUEST_TIMEOUT`]
/// since it was given that work no bytes have arrived from it and none of its replies
/// was settled, or when one of its requests made no progress for that long. Liveness is
/// per peer, not per request age: a healthy peer draining a deep backlog keeps sending
/// bytes even while its oldest request waits.
///
/// A culprit is kicked immediately and ALL its on-wire requests are re-queued for
/// other peers; leaving it connected would just route the freed work back to it.
/// The supervisor refills the set.
fn spawn_timeout_monitor(state: Arc<NetworkState>, shutdown: CancellationToken) -> JoinHandle<()> {
    tokio::spawn(async move {
        let NetworkState {
            broker,
            connected,
            peer_wake,
            max_peers,
            bans,
            inbound,
            wait_overdue,
            ..
        } = &*state;
        let mut ticker = tokio::time::interval(TIMEOUT_CHECK);
        // Per-peer liveness: (bytes read, replies settled, when the peer last made
        // progress or was idle, the time credited to its reader's waits since its last
        // settled reply).
        let mut progress: HashMap<PeerId, (u64, u64, Instant, Duration)> = HashMap::new();
        let mut last_tick = Instant::now();
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => break,
                _ = ticker.tick() => {}
            }

            let now = Instant::now();
            let since_last = now.duration_since(last_tick);
            last_tick = now;
            // PLAN-r3 §2.2.6: a connection whose reader waits for the pump is skipped by
            // liveness, and its wait does not count once it resumes.
            let blocked = inbound.read_blocked();

            // Judged on the peer's own counters, not just the registry: streaming in-flight
            // bytes are freed on the peer separately, so a wedged peer can sit at its cap
            // with no registry entries. Pending work with no new bytes and no settled reply
            // for REQUEST_TIMEOUT means stuck, whatever the registry thinks.
            let (mut culprits, streaming, overdue) = {
                let peers = connected.read().await;
                let live: HashSet<PeerId> = peers.iter().map(|p| p.id()).collect();
                progress.retain(|addr, _| live.contains(addr));
                let mut culprits = HashSet::new();
                let mut streaming = Vec::new();
                let mut overdue = HashSet::new();
                for peer in peers.iter() {
                    let addr = peer.id();
                    let bytes = peer.bytes_read();
                    let settled = peer.settled_replies();
                    let in_flight = peer.in_flight_bytes();
                    let entry =
                        progress.entry(addr).or_insert((bytes, settled, now, Duration::ZERO));
                    let grew = bytes > entry.0;
                    // BL-1070: the wait exemption is bounded. Past the ceiling the peer is
                    // still not blamed, but its work goes to other peers.
                    if settled > entry.1 {
                        entry.3 = Duration::ZERO;
                    }
                    if in_flight > 0 && blocked.contains(&addr) {
                        entry.3 += since_last;
                    }
                    if entry.3 > wait_ceiling(peer.lag_ms()) {
                        overdue.insert(addr);
                    }
                    // Small unrelated messages arrive whole, so only bytes of a message
                    // still arriving are progress on a request.
                    if grew && peer.partial_message() {
                        streaming.push(addr);
                    }
                    // An idle peer owes no bytes, so its silence before it gets work
                    // must not count against its first request. A reply settled with no
                    // new bytes was read earlier and decoded late: the wait was the
                    // client's.
                    if grew || settled > entry.1 || in_flight == 0 || blocked.contains(&addr) {
                        entry.2 = now;
                    }
                    (entry.0, entry.1) = (bytes, settled);
                    if in_flight > 0 && now.duration_since(entry.2) > request_timeout(peer.lag_ms())
                    {
                        culprits.insert(addr);
                    }
                }
                (culprits, streaming, overdue)
            };
            let mut excluded = broker.owing_moved_filters();
            excluded.extend(&overdue);
            *wait_overdue.lock() = excluded;
            for peer in &overdue {
                let moved = broker.requeue_peer(*peer).await;
                if moved > 0 {
                    tracing::info!(
                        target: "dash_spv::network",
                        "{peer}'s reader waited past the ceiling: {moved} request(s) moved to other peers",
                    );
                }
            }
            broker.receiving(&streaming).await;
            for peer in &blocked {
                broker.progress(*peer).await;
            }
            // A request that stopped making progress also condemns its peer: the
            // per-peer byte check above sees unrelated traffic and judges it healthy.
            let timeouts: HashMap<PeerId, Duration> = connected
                .read()
                .await
                .iter()
                .map(|p| (p.id(), request_timeout(p.lag_ms())))
                .collect();
            culprits.extend(
                broker.expire(|peer| timeouts.get(peer).copied().unwrap_or(REQUEST_TIMEOUT)).await,
            );

            if culprits.is_empty() {
                continue;
            }

            // Drop culprits still in the set (some may already be gone) before their work
            // is re-queued, so the router cannot hand it back to them.
            let (kicked, remaining) = connected.remove(&culprits).await;
            for peer in &kicked {
                peer.close();
            }
            // Re-queue every on-wire request of a culprit (fresh ones too: the connection is
            // going away), keeping keys as Queued so de-dup holds.
            let retried = broker.requeue_from(&culprits).await;
            let dropped = kicked.len();
            for peer in &culprits {
                bans.ban(peer.addr(), Ban::Kicked).await;
            }
            // The set is now short: wake the supervisor, which otherwise idles.
            if dropped > 0 && remaining < *max_peers {
                peer_wake.notify_one();
            }

            tracing::warn!(
                target: "dash_spv::network",
                "request timeout: kicked {} peer(s) {:?}, retried {} request(s)",
                dropped,
                culprits,
                retried,
            );
            broker.wake();
        }
    })
}

fn spawn_pump(state: Arc<NetworkState>, shutdown: CancellationToken) -> JoinHandle<()> {
    tokio::spawn(async move {
        let NetworkState {
            inbound,
            subscribers,
            connected,
            broker,
            peer_wake,
            max_peers,
            discoverer,
            ..
        } = &*state;
        // Per-peer received-message counter to check load balance across peers.
        let mut recv_by_peer: HashMap<SocketAddr, u64> = HashMap::new();
        let mut total_recv: u64 = 0;
        let mut addr_answered: HashSet<PeerId> = HashSet::new();
        loop {
            let pass = tokio::select! {
                _ = shutdown.cancelled() => break,
                pass = inbound.pass() => pass,
            };
            for event in pass {
                match event {
                    PeerEvent::Message(peer, msg) => {
                        let addr = peer.addr();
                        *recv_by_peer.entry(addr).or_insert(0) += 1;
                        total_recv += 1;

                        if let NetworkMessage::NotFound(inv) = &*msg {
                            broker.not_found(peer, inv).await;
                        }

                        // A block is settled on arrival, not when its manager gets to it, and
                        // the first copy of a hedged block settles it. A filter range is
                        // answered once its whole batch arrives.
                        if let NetworkMessage::Block(block) = &*msg {
                            broker.block_arrived(peer, block.block_hash()).await;
                        }
                        if let NetworkMessage::CFilter(filter) = &*msg {
                            broker.filter_arrived(peer, filter.block_hash).await;
                        }

                        // Peers answer in order, so any answer means the peer is working
                        // through its queue: refresh all its requests, or one waiting behind
                        // big answers on a slow link would be judged stalled.
                        if matches!(
                            *msg,
                            NetworkMessage::CFilter(_)
                                | NetworkMessage::CFHeaders(_)
                                | NetworkMessage::Block(_)
                                | NetworkMessage::Headers(_)
                                | NetworkMessage::Headers2(_)
                        ) {
                            broker.progress(peer).await;
                        }
                        if total_recv.is_multiple_of(250_000) {
                            let mut dist: Vec<(SocketAddr, u64)> =
                                recv_by_peer.iter().map(|(a, c)| (*a, *c)).collect();
                            dist.sort_by_key(|(_, c)| std::cmp::Reverse(*c));
                            tracing::info!(
                                target: "filt_depth",
                                "recv balance ({} peers, {} total): {:?}",
                                dist.len(),
                                total_recv,
                                dist,
                            );
                            let lat: Vec<(SocketAddr, u64, String)> = connected
                                .read()
                                .await
                                .iter()
                                .map(|p| {
                                    let (n, avg, max) = p.latency_stats();
                                    (p.addr(), n, format!("avg={avg:.1}ms max={max:.1}ms"))
                                })
                                .collect();
                            tracing::info!(
                                target: "filt_depth",
                                "peer latency: {:?}",
                                lat,
                            );
                        }
                        // Addr gossip feeds the discovery pool, otherwise it stays frozen at the seeds and
                        // one DNS lookup. Both spellings: a peer that ignored `sendaddrv2` answers
                        // `getaddr` with legacy `addr`.
                        let gossiped: Option<Vec<(SocketAddr, u32)>> = match &*msg {
                            NetworkMessage::AddrV2(addrs)
                                if addrs.len() <= MAX_ADDR_PER_MESSAGE =>
                            {
                                Some(
                                    addrs
                                        .iter()
                                        .filter(|a| a.services.has(ServiceFlags::NETWORK))
                                        .filter_map(|a| Some((a.socket_addr().ok()?, a.time)))
                                        .collect(),
                                )
                            }
                            NetworkMessage::Addr(addrs) if addrs.len() <= MAX_ADDR_PER_MESSAGE => {
                                Some(
                                    addrs
                                        .iter()
                                        .filter(|(_, a)| a.services.has(ServiceFlags::NETWORK))
                                        .filter_map(|(time, a)| {
                                            Some((a.socket_addr().ok()?, *time))
                                        })
                                        .collect(),
                                )
                            }
                            _ => None,
                        }
                        .filter(|_| addr_answered.insert(peer));
                        if let Some(gossiped) = gossiped {
                            let learned = discoverer.lock().await.learn(gossiped);
                            if learned > 0 {
                                tracing::debug!(
                                    target: "dash_spv::network",
                                    "learned {} new peer address(es) from {}",
                                    learned,
                                    addr
                                );
                                // Fresh candidates are what a short set is waiting for.
                                if connected.read().await.len() < *max_peers {
                                    peer_wake.notify_one();
                                }
                            }
                        }

                        let mt = MessageType::from_cmd(msg.cmd());
                        // Early router wake on inbound traffic (`release_request` notifies again for the
                        // real capacity). `cfilter` is skipped: only the last of ~1000 frees anything.
                        if mt != Some(MessageType::CFilter) {
                            broker.wake();
                        }

                        {
                            let mut subscribers = subscribers.lock().await;
                            if let Some(list) = mt.and_then(|t| subscribers.get_mut(&t)) {
                                let last = list.len().saturating_sub(1);
                                let mut msg = Some(Arc::new(msg));
                                let mut idx = 0;

                                list.retain(|tx| {
                                    // Give the *last* subscriber our reference instead of a clone. Heavy types have
                                    // one subscriber, so the manager gets refcount 1 and can take the payload uncopied.
                                    let shared = if idx == last {
                                        msg.take().expect("taken once, on the final subscriber")
                                    } else {
                                        Arc::clone(
                                            msg.as_ref().expect("held until the final subscriber"),
                                        )
                                    };
                                    idx += 1;

                                    tx.send((addr, shared)).is_ok()
                                });
                            }
                        }
                    }
                    PeerEvent::Disconnected(peer) => {
                        addr_answered.remove(&peer);
                        let addr = peer.addr();
                        // By CONNECTION: this event can arrive for one that already left the set while
                        // the supervisor reconnected to the same address; matching by address would
                        // evict the live one. One that already left was announced by whoever removed
                        // it, and a probed backup never joined.
                        let departed = HashSet::from([peer]);
                        let (removed, remaining) = connected.remove(&departed).await;

                        if remaining < *max_peers {
                            peer_wake.notify_one();
                        }

                        // Requeue the departed peer's in-flight requests; the timeout monitor only watches
                        // connected peers, so they would otherwise leak in the registry.
                        let retried = broker.requeue_from(&departed).await;

                        if removed.is_empty() {
                            tracing::debug!(
                                target: "dash_spv::network",
                                "connection to {} closed outside the peer set | {} request(s) re-queued",
                                addr,
                                retried,
                            );
                        } else {
                            tracing::info!(
                                target: "dash_spv::network",
                                "peer disconnected: {} | {} peers remaining | {} request(s) re-queued",
                                addr,
                                remaining,
                                retried,
                            );
                        }
                        broker.wake();
                    }
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::ClientConfig;
    use crate::network::inbox::{LOCAL_QUEUE_LEN, RECV_FLOOD_SIZE};
    use crate::test_utils::test_socket_address;
    use dashcore::consensus::encode::serialize;
    use dashcore::network::message::RawNetworkMessage;
    use dashcore::network::message_blockdata::Inventory;
    use dashcore::network::message_filter::{CFilter, GetCFilters};
    use dashcore::{BlockHash, Network, Txid};
    use futures::FutureExt;
    use test_case::test_case;
    use tokio::io::AsyncWriteExt;
    use tokio::net::tcp::OwnedWriteHalf;
    use tokio::task;
    use tokio::time;

    fn get_cfilters(start: u32) -> NetworkMessage {
        NetworkMessage::GetCFilters(GetCFilters {
            filter_type: 0,
            start_height: start,
            stop_hash: BlockHash::dummy(9),
        })
    }

    fn block(n: u32) -> Inventory {
        Inventory::Block(BlockHash::dummy(n))
    }

    fn conn(addr: u8, n: u64) -> PeerId {
        PeerId::for_test(test_socket_address(addr), n)
    }

    /// `start()` is never called, so nothing touches the network.
    async fn broker() -> PeerNetworkManager {
        let config = ClientConfig::regtest().with_restrict_to_configured_peers(true);
        PeerNetworkManager::new(&config).await
    }

    /// Lets the spawned tasks run what the last time advance made due.
    async fn settle() {
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
    }

    /// The events received until none arrives for a while.
    async fn drain(events: &mut broadcast::Receiver<NetworkEvent>) -> Vec<NetworkEvent> {
        let mut received = Vec::new();
        while let Ok(event) = tokio::time::timeout(Duration::from_millis(200), events.recv()).await
        {
            received.push(event.expect("channel open"));
        }
        received
    }

    /// A peer's flow, driven tick by tick as the flow controller would.
    struct Served {
        flow: PeerFlow,
        bytes: u64,
        cap: u64,
    }

    impl Served {
        fn new() -> Self {
            Self {
                flow: PeerFlow::new(0),
                bytes: 0,
                cap: MIN_CAP_BYTES,
            }
        }

        fn tick(&mut self, delivered: u64, in_flight: u64, link_full: bool) {
            self.bytes += delivered;
            self.cap = self.flow.tick(self.bytes, in_flight, link_full, false);
        }

        /// `ticks` ticks at its cap with nothing arriving, its reader `blocked` or not.
        fn stall(&mut self, ticks: u32, mut blocked: impl FnMut() -> bool) {
            for _ in 0..ticks {
                let blocked = blocked();
                self.cap = self.flow.tick(self.bytes, self.cap, false, blocked);
            }
        }

        /// Bulk download at `rate` bytes/s. The router keeps the peer at its own cap, or
        /// at half of it when the client's link cap binds first.
        fn bulk(&mut self, rate: u64, link_full: bool, ticks: u32) {
            let delivered = (rate as f64 * FLOW_TICK.as_secs_f64()) as u64;
            for _ in 0..ticks {
                let in_flight = if link_full {
                    self.cap / 2
                } else {
                    self.cap
                };
                self.tick(delivered, in_flight, link_full);
            }
        }

        /// Small replies as at the chain tip, each answered `latency` ticks after its
        /// request and followed by ten quiet seconds.
        fn replies(&mut self, latency: u32, count: u32) {
            const REPLY_BYTES: u64 = 4 * 1024;
            for _ in 0..count {
                for _ in 1..latency {
                    self.tick(0, REPLY_BYTES, false);
                }
                self.tick(REPLY_BYTES, 0, false);
                for _ in 0..40 {
                    self.tick(0, 0, false);
                }
            }
        }
    }

    /// Only a peer serving all the work its caps allow is compared. Small replies at the
    /// tip measure the round trip, so a far peer must not look slow for them.
    #[test_case(1_000_000, false, true => None; "latency bound replies at the tip")]
    #[test_case(100_000, false, false => Some(1); "a slow peer at its own cap")]
    #[test_case(100_000, true, false => Some(1); "a slow peer held back by the link cap")]
    #[tokio::test]
    async fn only_bandwidth_bound_service_condemns_a_peer(
        second_rate: u64,
        link_full: bool,
        then_idle: bool,
    ) -> Option<usize> {
        let mut served = [Served::new(), Served::new()];
        for (s, rate) in served.iter_mut().zip([1_000_000, second_rate]) {
            s.bulk(rate, link_full, SERVING_SAMPLE_TICKS * 10);
            assert!(s.flow.serving_rate() > 0, "a bandwidth bound peer is measured");
        }
        if then_idle {
            served[0].replies(1, 50);
            served[1].replies(8, 50);
        }
        let mut peers = Vec::new();
        for (n, s) in served.iter().enumerate() {
            let peer = ConnectedPeer::for_test(conn(n as u8, 0)).await;
            peer.set_serving_rate(s.flow.serving_rate());
            peers.push(peer);
        }
        let slow = underserving_peer(&peers, &Inbox::new())?;
        peers.iter().position(|p| p.addr() == slow.addr)
    }

    /// Two peers measured at the same bulk rate.
    fn measured_pair() -> [Served; 2] {
        let mut served = [Served::new(), Served::new()];
        for s in &mut served {
            s.bulk(1_000_000, false, SERVING_SAMPLE_TICKS * 10);
            assert!(s.flow.serving_rate() > 0);
        }
        served
    }

    /// Ticks in which the peer's reader waited take no serving sample, so its rate stays
    /// what it was. The same ticks unblocked decay it.
    #[test]
    fn blocked_ticks_take_no_serving_sample() {
        let [mut blocked, mut unblocked] = measured_pair();
        let rate = blocked.flow.serving_rate();
        let samples = blocked.flow.serving_ticks;
        blocked.stall(SERVING_SAMPLE_TICKS * 10, || true);
        assert_eq!(blocked.flow.serving_rate(), rate);
        assert_eq!(blocked.flow.serving_ticks, samples);

        unblocked.stall(SERVING_SAMPLE_TICKS * 10, || false);
        assert!(unblocked.flow.serving_rate() < rate / 4, "the control stall decays the rate");
    }

    /// A peer that never waited is sampled from its first bound tick, as before DEC-2237.
    #[test]
    fn never_waiting_peer_samples_from_its_first_bound_tick() {
        let mut served = Served::new();
        served.tick(0, 0, false);
        assert_eq!(served.flow.serving_ticks, 0, "an idle tick is not bound");
        served.tick(1000, served.cap, false);
        assert_eq!(served.flow.serving_ticks, 1);
    }

    /// DEC-2237: long waits with one unblocked tick at its cap between them, beside a peer
    /// twice as fast that never waits. The limiter's average still spans the waits on that
    /// tick, so it is not sampled, and the slower peer is not named.
    #[tokio::test]
    async fn alternating_waits_do_not_condemn_the_slower_peer() {
        const RATE: u64 = 1_000_000;
        let per_tick = (RATE as f64 * FLOW_TICK.as_secs_f64()) as u64;
        let [mut a, mut b] = [Served::new(), Served::new()];
        a.bulk(RATE, false, SERVING_SAMPLE_TICKS * 10);
        b.bulk(2 * RATE, false, SERVING_SAMPLE_TICKS * 10);
        for _ in 0..150 {
            a.stall(8, || true);
            a.bytes += per_tick;
            a.cap = a.flow.tick(a.bytes, a.cap, false, true);
            a.tick(per_tick, a.cap, false);
            b.bulk(2 * RATE, false, 10);
        }
        let rate = a.flow.serving_rate();
        assert!(rate.abs_diff(RATE) < RATE / 20, "the waits pulled A's rate to {rate}");

        let mut peers = Vec::new();
        for (n, served) in [a, b].iter().enumerate() {
            let peer = ConnectedPeer::for_test(conn(n as u8, 0)).await;
            peer.set_serving_rate(served.flow.serving_rate());
            peers.push(peer);
        }
        assert!(underserving_peer(&peers, &Inbox::new()).is_none());
    }

    /// A peer whose reader waits for a long stall of the pump, at its cap with nothing
    /// arriving, is not named underserving during or after the wait, so the supervisor
    /// swaps nothing out. The flow controller learns of the wait from the inbox's counter
    /// and leaves the liveness monitor's view alone.
    #[tokio::test]
    async fn waiting_peer_is_not_swapped_out() {
        let net = broker().await;
        let ids = [conn(1, 0), conn(2, 0)];
        let mut peers = Vec::new();
        for id in ids {
            peers.push(ConnectedPeer::for_test(id).await);
        }
        let inbox = &net.state.inbound;
        let open = CancellationToken::new();
        let ping = |n| InboundMessage::from(NetworkMessage::Ping(n));
        assert!(!inbox.push(ids[0], ping(0), RECV_FLOOD_SIZE + 1, &open).now_or_never().unwrap());
        let mut waiting = Box::pin(inbox.push(ids[0], ping(1), 1, &open));
        assert!(waiting.as_mut().now_or_never().is_none());

        let [mut a, mut b] = measured_pair();
        let mut seen = HashMap::new();
        a.stall(SERVING_SAMPLE_TICKS * 10, || waited_since(&mut seen, inbox, ids[0]));
        b.bulk(1_000_000, false, SERVING_SAMPLE_TICKS * 10);
        let rates = |peers: &[ConnectedPeer], a: &Served, b: &Served| {
            peers[0].set_serving_rate(a.flow.serving_rate());
            peers[1].set_serving_rate(b.flow.serving_rate());
        };
        rates(&peers, &a, &b);
        assert!(underserving_peer(&peers, inbox).is_none(), "named while waiting");
        peers[0].set_serving_rate(1);
        assert!(underserving_peer(&peers, inbox).is_none(), "a waiting peer was ranked");

        assert_eq!(inbox.pass().now_or_never().map(|pass| pass.len()), Some(1));
        assert!(waiting.now_or_never().expect("resumed"));
        assert!(waited_since(&mut seen, inbox, ids[0]), "a wait that ended since the last tick");
        assert!(!waited_since(&mut seen, inbox, ids[0]));
        assert_eq!(inbox.read_blocked(), HashSet::from([ids[0]]), "the monitor's view was cleared");
        a.bulk(1_000_000, false, 4);
        b.bulk(1_000_000, false, 4);
        rates(&peers, &a, &b);
        assert!(underserving_peer(&peers, inbox).is_none(), "named after the wait");
    }

    /// `repair_round` checks the named peer again at admit time: a peer whose reader started
    /// waiting since it was named, or a second swap in one round, swaps nothing out.
    #[test]
    fn swap_recheck_skips_a_peer_that_started_waiting() {
        let inbox = Inbox::new();
        let open = CancellationToken::new();
        let slow = conn(1, 0);
        assert_eq!(swap_victim(Some(slow), false, &inbox), Some(slow.addr()));
        assert_eq!(swap_victim(Some(slow), true, &inbox), None, "a second swap in the round");
        assert_eq!(swap_victim(None, false, &inbox), None);

        let ping = |n| InboundMessage::from(NetworkMessage::Ping(n));
        assert!(!inbox.push(slow, ping(0), RECV_FLOOD_SIZE + 1, &open).now_or_never().unwrap());
        let mut waiting = Box::pin(inbox.push(slow, ping(1), 1, &open));
        assert!(waiting.as_mut().now_or_never().is_none());
        assert_eq!(swap_victim(Some(slow), false, &inbox), None, "swapped out while waiting");
    }

    /// The r3 interleaving: the reader waits at one tick, and its wait ends between the
    /// flow controller's two reads at the next. That tick still counts as blocked.
    #[test]
    fn wait_ending_between_the_reads_blocks_the_tick() {
        let inbox = Arc::new(Inbox::new());
        let open = CancellationToken::new();
        let peer = conn(1, 0);
        let ping = |n| InboundMessage::from(NetworkMessage::Ping(n));
        assert!(!inbox.push(peer, ping(0), RECV_FLOOD_SIZE + 1, &open).now_or_never().unwrap());
        let mut waiting = {
            let (inbox, open) = (inbox.clone(), open.clone());
            Box::pin(async move { inbox.push(peer, ping(1), 1, &open).await })
        };
        assert!(waiting.as_mut().now_or_never().is_none());
        let mut seen = HashMap::new();
        assert!(waited_since(&mut seen, &inbox, peer), "the tick the wait started");

        let pump = inbox.clone();
        inbox.on_between_reads(move || {
            assert_eq!(pump.pass().now_or_never().map(|pass| pass.len()), Some(1));
            assert_eq!(waiting.now_or_never(), Some(true), "the wait ended");
        });
        assert!(waited_since(&mut seen, &inbox, peer), "a wait that ended between the reads");
        assert!(!inbox.waiting(peer), "the hook ran");
        assert!(!waited_since(&mut seen, &inbox, peer));
    }

    #[test]
    fn headers_carry_the_hashes_computed_while_decompressing_them() {
        let header = Header::dummy(1);
        let hash = header.block_hash();
        let msg = InboundMessage::new_headers(vec![(header, hash)]);

        assert_eq!(msg.header_hashes(), Some([hash].as_slice()));
        assert_eq!(*msg, NetworkMessage::Headers(vec![header]));
        assert_eq!(InboundMessage::new(NetworkMessage::Verack).header_hashes(), None);
    }

    enum Departure {
        Drop,
        Kick,
        Stop,
    }

    /// Subscribers mirror the peer set from these events, so every departure is
    /// announced exactly once, every `PeersUpdated` lists the peers the other events
    /// left, and the last list is empty, which is what the sync layer acts on. A connection's own disconnect arriving after it left the set
    /// stays silent, and a handshake completing while `stop` runs never joins.
    #[test_case(Departure::Drop, 2; "the peers drop")]
    #[test_case(Departure::Kick, 2; "the timeout monitor kicks them")]
    #[test_case(Departure::Stop, 2; "the network stops")]
    #[test_case(Departure::Stop, 0; "the network stops while connecting its first peers")]
    #[tokio::test(start_paused = true)]
    async fn a_departed_peer_is_announced_once(departure: Departure, joined: u8) {
        let net = broker().await;
        let session = net.session.lock().await.clone();
        let mut events = net.events();
        let peers: Vec<PeerId> = (1..=joined).map(|n| conn(n, 0)).collect();
        for (start, id) in peers.iter().enumerate() {
            let peer = ConnectedPeer::for_test(*id).await;
            let admitted =
                net.state.connected.admit(peer, &session, net.state.max_peers, None).await;
            assert!(matches!(admitted, Admission::Joined));
            net.state.broker.mark_on_wire(&get_cfilters(start as u32), *id).await;
        }
        let disconnect_all = || {
            for id in &peers {
                net.state.inbound.inject(PeerEvent::Disconnected(*id));
            }
        };

        let mut late = None;
        match departure {
            Departure::Drop => disconnect_all(),
            Departure::Kick => tokio::time::advance(REQUEST_TIMEOUT + TIMEOUT_CHECK * 2).await,
            Departure::Stop => {
                net.stop().await;
                // A handshake that completed while `stop` ran.
                let peer = ConnectedPeer::for_test(conn(9, 0)).await;
                late = Some(
                    net.state.connected.admit(peer, &session, net.state.max_peers, None).await,
                );
            }
        }
        let received = drain(&mut events).await;
        let mut tracked = HashSet::new();
        for event in &received {
            match event {
                NetworkEvent::PeerConnected(addr) => {
                    tracked.insert(*addr);
                }
                NetworkEvent::PeerDisconnected(addr) => {
                    tracked.remove(addr);
                }
                NetworkEvent::PeersUpdated {
                    addresses,
                    ..
                } => {
                    let listed: HashSet<_> = addresses.iter().copied().collect();
                    assert_eq!(listed, tracked, "got {received:?}");
                }
            }
        }
        assert!(tracked.is_empty(), "connected peers never announced as gone: {received:?}");
        let mut departed: Vec<_> = received
            .iter()
            .filter_map(|event| match event {
                NetworkEvent::PeerDisconnected(addr) => Some(*addr),
                _ => None,
            })
            .collect();
        departed.sort();
        let expected: Vec<_> = peers.iter().map(|id| id.addr()).collect();
        assert_eq!(departed, expected, "got {received:?}");
        let last_listed = received.iter().rev().find_map(|event| match event {
            NetworkEvent::PeersUpdated {
                addresses,
                ..
            } => Some(addresses.clone()),
            _ => None,
        });
        assert_eq!(last_listed, (joined > 0).then(Vec::new), "got {received:?}");
        assert!(late.is_none_or(|admitted| matches!(admitted, Admission::Stopped(_))));

        disconnect_all();
        let late = drain(&mut events).await;
        assert!(late.is_empty(), "late disconnects were announced again: {late:?}");
        assert_eq!(net.connected_count().await, 0);
    }

    enum Feed {
        Nothing,
        /// A complete answer from this peer every second.
        Answers(u8),
        /// More bytes of one long message from this peer every second.
        Streams(u8),
        /// Small complete messages, such as pings, from this peer every second.
        Chatters(u8),
    }

    /// Peer 1 carries a request for `secs` seconds beside idle peer 2.
    #[test_case(Feed::Nothing, 11, true; "a silent request")]
    #[test_case(Feed::Answers(1), 20, false; "the carrier answering keeps it alive")]
    #[test_case(Feed::Answers(2), 11, true; "another peer answering is not progress")]
    #[test_case(Feed::Streams(1), 55, false; "the carrier streaming one long answer keeps it alive")]
    #[test_case(Feed::Streams(1), 61, true; "the carrier streaming one answer past the bound stalls")]
    #[test_case(Feed::Streams(2), 11, true; "another peer streaming is not progress")]
    #[test_case(Feed::Chatters(1), 11, true; "the carrier sending only small messages stalls")]
    #[tokio::test(start_paused = true)]
    async fn the_timeout_monitor_requeues_stalled_requests(feed: Feed, secs: u64, stalls: bool) {
        let net = broker().await;
        let session = net.session.lock().await.clone();
        let mut far_ends = Vec::new();
        for n in 1..=2 {
            let (peer, far) = ConnectedPeer::for_test_reading(conn(n, 0), net.state.clone()).await;
            far_ends.push(far);
            let admitted =
                net.state.connected.admit(peer, &session, net.state.max_peers, None).await;
            assert!(matches!(admitted, Admission::Joined));
        }
        net.state.broker.mark_on_wire(&get_cfilters(0), conn(1, 0)).await;
        let framed = |payload| {
            serialize(&RawNetworkMessage {
                magic: Network::Regtest.magic(),
                payload,
            })
        };
        let long_answer = framed(NetworkMessage::CFilter(CFilter {
            filter_type: 0,
            block_hash: BlockHash::dummy(1),
            filter: vec![0; 100_000],
        }));
        let ping = framed(NetworkMessage::Ping(1));

        for second in 0..secs as usize {
            tokio::time::advance(TIMEOUT_CHECK).await;
            match feed {
                Feed::Nothing => {}
                Feed::Answers(peer) => {
                    let piece = NetworkMessage::CFilter(CFilter {
                        filter_type: 0,
                        block_hash: BlockHash::dummy(1),
                        filter: vec![0u8; 4],
                    });
                    net.state.inbound.inject(PeerEvent::Message(conn(peer, 0), piece.into()));
                }
                // A kicked peer's socket is closed, so a write after the kick fails.
                Feed::Streams(peer) => {
                    let piece = &long_answer[second * 1000..(second + 1) * 1000];
                    let _ = far_ends[peer as usize - 1].write_all(piece).await;
                }
                Feed::Chatters(peer) => {
                    let _ = far_ends[peer as usize - 1].write_all(&ping).await;
                }
            }
            settle().await;
        }

        // A stalled request is re-queued and may already be routed to peer 2.
        let carrier = net.state.broker.carrier_of(&RequestKey::CFilters(0)).await;
        assert_eq!(carrier == Some(conn(1, 0)), !stalls, "carrier {carrier:?}");
    }

    async fn bytes_read(net: &PeerNetworkManager, addr: SocketAddr) -> u64 {
        let peers = net.state.connected.read().await;
        peers.iter().find(|p| p.addr() == addr).map(|p| p.bytes_read()).expect("connected")
    }

    /// `count` framed filters of about 100 kB each, the nth for `BlockHash::dummy(n)`.
    fn filter_frames(count: u32) -> Vec<Vec<u8>> {
        (0..count)
            .map(|n| {
                serialize(&RawNetworkMessage {
                    magic: Network::Regtest.magic(),
                    payload: NetworkMessage::CFilter(CFilter {
                        filter_type: 0,
                        block_hash: BlockHash::dummy(n),
                        filter: vec![0; 100_000],
                    }),
                })
            })
            .collect()
    }

    /// A joined peer with a real reader, and its socket's far end.
    async fn reading_peer(net: &PeerNetworkManager, id: PeerId) -> (PeerHandle, OwnedWriteHalf) {
        let session = net.session.lock().await.clone();
        let (peer, far) = ConnectedPeer::for_test_reading(id, net.state.clone()).await;
        let handle = peer.handle();
        let admitted = net.state.connected.admit(peer, &session, net.state.max_peers, None).await;
        assert!(matches!(admitted, Admission::Joined));
        (handle, far)
    }

    fn write_frames(
        mut far: OwnedWriteHalf,
        frames: Vec<Vec<u8>>,
    ) -> JoinHandle<std::io::Result<OwnedWriteHalf>> {
        tokio::spawn(async move {
            for f in frames {
                far.write_all(&f).await?;
            }
            Ok(far)
        })
    }

    /// Receives filters `0..count` and asserts they arrive in that order.
    async fn receive_in_order(filters: &mut UnboundedReceiver<Inbound>, count: u32) {
        for n in 0..count {
            let (_, msg) = time::timeout(Duration::from_secs(30), filters.recv())
                .await
                .expect("the pump drains the queue")
                .expect("subscribed");
            assert!(
                matches!(&**msg, NetworkMessage::CFilter(f) if f.block_hash == BlockHash::dummy(n)),
                "message {n} out of order"
            );
        }
    }

    /// One `notfound` reaches the broker once, which requeues the block it names once, and
    /// the reader settles one of its records per item named, not every record for it.
    #[tokio::test]
    async fn one_notfound_reaches_the_broker_once() {
        let net = broker().await;
        let id = conn(1, 0);
        // Not in the peer set, so the router sends the requeued block nowhere.
        let (peer, mut far) = ConnectedPeer::for_test_reading(id, net.state.clone()).await;
        let handle = peer.handle();
        let mut notfound = net.subscribe(&[MessageType::NotFound]).await;
        let get_block = NetworkMessage::GetData(vec![block(1)]);
        let tx = Inventory::Transaction(Txid::from_byte_array([1; 32]));
        handle.send(&get_block).await.expect("written");
        net.state.broker.mark_on_wire(&get_block, id).await;
        let mut charged = vec![handle.in_flight_bytes()];
        for _ in 0..2 {
            handle.send(&NetworkMessage::GetData(vec![tx])).await.expect("written");
            charged.push(handle.in_flight_bytes());
        }
        let tx_cost = charged[2] - charged[1];
        assert!(tx_cost > 0 && charged[1] - charged[0] == tx_cost);

        let notfound_frame = |inv: Inventory| {
            serialize(&RawNetworkMessage {
                magic: Network::Regtest.magic(),
                payload: NetworkMessage::NotFound(vec![inv]),
            })
        };
        far.write_all(&notfound_frame(block(1))).await.expect("written");
        notfound.recv().await.expect("the pump delivered it");
        assert_eq!(net.state.broker.not_found_calls(), 1);
        let key = RequestKey::Block(BlockHash::dummy(1));
        assert_eq!(net.state.broker.queued_attempts(&key).await, Some(1), "requeued once");

        let before = handle.in_flight_bytes();
        far.write_all(&notfound_frame(tx)).await.expect("written");
        notfound.recv().await.expect("the pump delivered it");
        assert_eq!(net.state.broker.not_found_calls(), 2);
        assert_eq!(handle.in_flight_bytes(), before - tx_cost, "one record settled");
        drop(peer);
    }

    /// A peer that sends more than its queue's budget while the pump stands still stops
    /// being read, and loses nothing once the pump drains its queue.
    #[tokio::test]
    async fn reader_stops_on_full_queue() {
        let net = broker().await;
        let id = conn(1, 0);
        let (handle, far) = reading_peer(&net, id).await;
        let mut filters = net.subscribe(&[MessageType::CFilter]).await;
        let frames = filter_frames(24);
        let frame = frames[0].len() as u64;
        let total: u64 = frames.iter().map(|f| f.len() as u64).sum();
        assert!(total > 2 * RECV_FLOOD_SIZE);

        let inbox = &net.state.inbound;
        let held = inbox.hold().await;
        let writer = write_frames(far, frames);
        inbox.until(|inbox| inbox.waiting(id)).await;
        let queued = inbox.queued_bytes(id);
        assert!(queued > RECV_FLOOD_SIZE && queued <= RECV_FLOOD_SIZE + frame, "queued {queued}");
        let read = bytes_read(&net, id.addr()).await;
        for _ in 0..16 {
            task::yield_now().await;
        }
        assert_eq!(bytes_read(&net, id.addr()).await, read, "a waiting reader reads nothing");
        assert!(read < total, "the rest stays in the socket");
        assert_eq!(inbox.queued_bytes(id), queued);

        drop(held);
        receive_in_order(&mut filters, 24).await;
        let _far = writer.await.expect("writer task").expect("every byte written");
        assert_eq!(net.connected_count().await, 1);
        assert!(!handle.is_closed());
        assert!(net.state.bans.banned().await.is_empty());
    }

    /// A peer whose reader waits for a stalled pump is neither kicked, banned nor blamed for
    /// its charged request, however long the pump stalls, and loses nothing afterwards.
    #[tokio::test]
    async fn waiting_reader_is_not_kicked_while_the_pump_stalls() {
        let net = broker().await;
        let id = conn(1, 0);
        let (handle, far) = reading_peer(&net, id).await;
        let mut filters = net.subscribe(&[MessageType::CFilter]).await;
        let _ = handle.send(&get_cfilters(0)).await;
        assert!(handle.in_flight_bytes() > 0);
        net.state.broker.mark_on_wire(&get_cfilters(0), id).await;

        let inbox = &net.state.inbound;
        let held = inbox.hold().await;
        let writer = write_frames(far, filter_frames(24));
        inbox.until(|inbox| inbox.waiting(id)).await;

        // Past the request timeout, its answer timeouts and two pings.
        time::pause();
        for _ in 0..30 * REQUEST_TIMEOUT.as_secs() {
            time::advance(TIMEOUT_CHECK).await;
            settle().await;
        }
        assert!(inbox.waiting(id));
        assert_eq!(net.connected_count().await, 1, "kicked while waiting for the pump");
        assert!(!handle.is_closed());
        assert!(net.state.bans.banned().await.is_empty());
        assert_eq!(net.state.broker.carrier_of(&RequestKey::CFilters(0)).await, Some(id));
        assert!(net.state.broker.expire(|_| REQUEST_TIMEOUT).await.is_empty());

        drop(held);
        time::resume();
        receive_in_order(&mut filters, 24).await;
        let _far = writer.await.expect("writer task").expect("every byte written");
        assert_eq!(net.connected_count().await, 1);
        assert!(!handle.is_closed());
        assert!(net.state.bans.banned().await.is_empty());
    }

    /// Peer A carries key K while its reader waits for the held pump, beside idle peer B.
    /// Runs `ticks` monitor ticks, settling one of A's replies before tick `settle_at`, and
    /// returns K's carrier after each. A stays connected, open and unbanned throughout.
    async fn carriers_while_waiting(ticks: u64, settle_at: Option<u64>) -> Vec<Option<PeerId>> {
        let net = broker().await;
        let session = net.session.lock().await.clone();
        let (a, b) = (conn(1, 0), conn(2, 0));
        let mut handles = Vec::new();
        for id in [a, b] {
            let peer = ConnectedPeer::for_test(id).await;
            handles.push(peer.handle());
            let admitted =
                net.state.connected.admit(peer, &session, net.state.max_peers, None).await;
            assert!(matches!(admitted, Admission::Joined));
        }
        let inbox = &net.state.inbound;
        let held = inbox.hold().await;
        let _ = handles[0].send(&get_cfilters(0)).await;
        let _ = handles[0].send(&get_cfilters(1000)).await;
        net.state.broker.mark_on_wire(&get_cfilters(0), a).await;
        let open = CancellationToken::new();
        let ping = |n| InboundMessage::from(NetworkMessage::Ping(n));
        assert!(!inbox.push(a, ping(0), RECV_FLOOD_SIZE + 1, &open).await);
        let mut waiting = Box::pin(inbox.push(a, ping(1), 1, &open));
        assert!(waiting.as_mut().now_or_never().is_none());
        let reply = NetworkMessage::CFilter(CFilter {
            filter_type: 0,
            block_hash: BlockHash::dummy(9),
            filter: vec![0u8; 4],
        });

        let mut carriers = Vec::new();
        for tick in 1..=ticks {
            if settle_at == Some(tick) {
                handles[0].settle_for_test(&reply).await;
            }
            time::advance(TIMEOUT_CHECK).await;
            settle().await;
            carriers.push(net.state.broker.carrier_of(&RequestKey::CFilters(0)).await);
        }
        assert!(inbox.waiting(a));
        assert_eq!(net.connected_count().await, 2, "a peer was kicked");
        assert!(handles.iter().all(|h| !h.is_closed()));
        assert!(net.state.bans.banned().await.is_empty());
        drop(held);
        carriers
    }

    /// BL-1070 / DEC-2276: up to the ceiling a waiting reader keeps its peer's request;
    /// one tick past it, the request goes to the other peer and the waiting peer stays.
    #[tokio::test(start_paused = true)]
    async fn waiting_peer_loses_its_request_past_the_ceiling() {
        let ceiling = wait_ceiling(1).as_secs();
        let carriers = carriers_while_waiting(ceiling + 1, None).await;
        let (before, past) = carriers.split_at(ceiling as usize);
        assert!(before.iter().all(|c| *c == Some(conn(1, 0))), "moved before the ceiling");
        assert_eq!(past, [Some(conn(2, 0))], "kept past the ceiling");
    }

    /// A settled reply restarts the ceiling: the request stays until a full ceiling has
    /// passed since that reply.
    #[tokio::test(start_paused = true)]
    async fn waiting_peer_that_settles_keeps_its_request() {
        let ceiling = wait_ceiling(1).as_secs();
        let settle_at = ceiling - 20;
        let carriers = carriers_while_waiting(settle_at + ceiling, Some(settle_at)).await;
        let (before, past) = carriers.split_at(carriers.len() - 1);
        assert!(before.iter().all(|c| *c == Some(conn(1, 0))), "the reply did not reset it");
        assert_eq!(past, [Some(conn(2, 0))]);
    }

    fn filter_range(start: u32, stop: u32) -> NetworkMessage {
        NetworkMessage::GetCFilters(GetCFilters {
            filter_type: 0,
            start_height: start,
            stop_hash: BlockHash::dummy(stop),
        })
    }

    fn cfilter(n: u32) -> NetworkMessage {
        NetworkMessage::CFilter(CFilter {
            filter_type: 0,
            block_hash: BlockHash::dummy(n),
            filter: vec![0u8; 4],
        })
    }

    async fn joined_for_test(net: &PeerNetworkManager, ids: &[PeerId]) -> Vec<PeerHandle> {
        let session = net.session.lock().await.clone();
        let mut handles = Vec::new();
        for id in ids {
            let peer = ConnectedPeer::for_test(*id).await;
            handles.push(peer.handle());
            let admitted =
                net.state.connected.admit(peer, &session, net.state.max_peers, None).await;
            assert!(matches!(admitted, Admission::Joined));
        }
        handles
    }

    /// Review r1's minor. Range K (filters 1-2) moves off waiting peer A past the ceiling,
    /// and A settles, which resets its ceiling. A gets no new work until K's stop filter
    /// from A is in. R2 (filters 4-5) still lands on A, as a stale router snapshot can send
    /// it, before K's late filters are pumped, then R2's batch. K's filters count for no
    /// range, so R2 is answered and its slow release past the timeout blames nobody.
    #[tokio::test(start_paused = true)]
    async fn late_filters_of_a_moved_range_do_not_blame_their_peer() {
        let net = broker().await;
        let (a, b) = (conn(1, 0), conn(2, 0));
        let handles = joined_for_test(&net, &[a, b]).await;
        let (k, r2) = (filter_range(0, 2), filter_range(3, 5));
        let (key_k, key_r2) = (RequestKey::CFilters(0), RequestKey::CFilters(3));
        let mut filters = net.subscribe(&[MessageType::CFilter]).await;
        let inbox = &net.state.inbound;
        let held = inbox.hold().await;
        let _ = handles[0].send(&k).await;
        net.state.broker.mark_sized_on_wire(&k, a, Some(2)).await;
        let open = CancellationToken::new();
        let ping = |n| InboundMessage::from(NetworkMessage::Ping(n));
        assert!(!inbox.push(a, ping(0), RECV_FLOOD_SIZE + 1, &open).await);
        let mut waiting = Box::pin(inbox.push(a, ping(1), 1, &open));
        assert!(waiting.as_mut().now_or_never().is_none());

        for _ in 0..=wait_ceiling(1).as_secs() {
            time::advance(TIMEOUT_CHECK).await;
            settle().await;
        }
        assert_eq!(net.state.broker.carrier_of(&key_k).await, Some(b), "moved past the ceiling");
        net.state.broker.release(&key_k).await;
        handles[1].settle_for_test(&cfilter(2)).await;
        // A's reader reads K's answer and settles it, but the pump has not reached it yet.
        handles[0].settle_for_test(&cfilter(2)).await;
        for _ in 0..3 {
            time::advance(TIMEOUT_CHECK).await;
            settle().await;
            assert!(net.state.wait_overdue.lock().contains(&a), "new work before K's answer");
        }

        net.state.broker.mark_sized_on_wire(&r2, a, Some(2)).await;
        drop(held);
        assert!(waiting.await, "A's reader resumes");
        for n in [1, 2] {
            inbox.inject(PeerEvent::Message(a, cfilter(n).into()));
            filters.recv().await.expect("the pump delivered it");
            assert_eq!(net.state.broker.owing_moved_filters().contains(&a), n == 1);
        }
        time::advance(TIMEOUT_CHECK).await;
        settle().await;
        assert!(!net.state.wait_overdue.lock().contains(&a), "still excluded after K's answer");
        for n in [4, 5] {
            inbox.inject(PeerEvent::Message(a, cfilter(n).into()));
            filters.recv().await.expect("the pump delivered it");
        }
        assert_eq!(net.state.broker.carrier_of(&key_r2).await, Some(a));

        for _ in 0..=REQUEST_TIMEOUT.as_secs() + 1 {
            time::advance(TIMEOUT_CHECK).await;
            settle().await;
        }
        assert_eq!(net.connected_count().await, 2, "kicked for a moved range's late filters");
        assert!(handles.iter().all(|h| !h.is_closed()));
        assert!(net.state.bans.banned().await.is_empty());
    }

    /// Review r2's minor. Range K (filters 1-2) moves off waiting peer A to B, and B also has
    /// R3 (filters 4-5) on its wire. A's copy of K completes it, so K is released while B
    /// still owes it. B gets no new work until K's stop filter from B is pumped, and no
    /// longer. B's late K filters count for no range, so R3 is answered by its own batch,
    /// and its slow release past the timeout blames nobody.
    #[tokio::test(start_paused = true)]
    async fn late_filters_of_a_released_range_do_not_blame_its_new_carrier() {
        let net = broker().await;
        let (a, b) = (conn(1, 0), conn(2, 0));
        let handles = joined_for_test(&net, &[a, b]).await;
        let (k, r3) = (filter_range(0, 2), filter_range(3, 5));
        let (key_k, key_r3) = (RequestKey::CFilters(0), RequestKey::CFilters(3));
        let mut filters = net.subscribe(&[MessageType::CFilter]).await;
        let inbox = &net.state.inbound;
        let held = inbox.hold().await;
        let _ = handles[0].send(&k).await;
        net.state.broker.mark_sized_on_wire(&k, a, Some(2)).await;
        let open = CancellationToken::new();
        let ping = |n| InboundMessage::from(NetworkMessage::Ping(n));
        assert!(!inbox.push(a, ping(0), RECV_FLOOD_SIZE + 1, &open).await);
        let mut waiting = Box::pin(inbox.push(a, ping(1), 1, &open));
        assert!(waiting.as_mut().now_or_never().is_none());

        for _ in 0..=wait_ceiling(1).as_secs() {
            time::advance(TIMEOUT_CHECK).await;
            settle().await;
        }
        assert_eq!(net.state.broker.carrier_of(&key_k).await, Some(b), "moved past the ceiling");
        net.state.broker.mark_sized_on_wire(&r3, b, Some(2)).await;
        handles[0].settle_for_test(&cfilter(2)).await;
        handles[1].settle_for_test(&cfilter(2)).await;
        drop(held);
        assert!(waiting.await, "A's reader resumes");
        for n in [1, 2] {
            inbox.inject(PeerEvent::Message(a, cfilter(n).into()));
            filters.recv().await.expect("the pump delivered it");
        }
        // A's copy completed K's batch, so the filter manager releases K.
        net.state.broker.release(&key_k).await;
        for _ in 0..3 {
            time::advance(TIMEOUT_CHECK).await;
            settle().await;
            assert!(net.state.wait_overdue.lock().contains(&b), "new work before K's answer");
        }

        for n in [1, 2] {
            inbox.inject(PeerEvent::Message(b, cfilter(n).into()));
            filters.recv().await.expect("the pump delivered it");
            assert_eq!(net.state.broker.owing_moved_filters().contains(&b), n == 1);
        }
        time::advance(TIMEOUT_CHECK).await;
        settle().await;
        assert!(!net.state.wait_overdue.lock().contains(&b), "still excluded after K's answer");
        for n in [4, 5] {
            inbox.inject(PeerEvent::Message(b, cfilter(n).into()));
            filters.recv().await.expect("the pump delivered it");
        }
        assert_eq!(net.state.broker.carrier_of(&key_r3).await, Some(b));

        for _ in 0..=REQUEST_TIMEOUT.as_secs() + 1 {
            time::advance(TIMEOUT_CHECK).await;
            settle().await;
        }
        assert_eq!(net.connected_count().await, 2, "kicked for a released range's late filters");
        assert!(handles.iter().all(|h| !h.is_closed()));
        assert!(net.state.bans.banned().await.is_empty());
    }

    /// Review r3's major. B has R0 (filters 7-8) on its wire when range K (filters 1-2) moves
    /// off waiting peer A to B. A's copy of K completes it, so K is released while B still
    /// owes R0 and K. B's R0 filters end R0, whose normal release leaves B free for new
    /// work. K's late filters then count for no range, so a later range's batch answers it,
    /// and its slow release past the timeout blames nobody.
    #[tokio::test(start_paused = true)]
    async fn releasing_a_range_behind_an_older_one_keeps_its_carrier_routable() {
        let net = broker().await;
        let (a, b) = (conn(1, 0), conn(2, 0));
        let handles = joined_for_test(&net, &[a, b]).await;
        let (k, r0, r3) = (filter_range(0, 2), filter_range(6, 8), filter_range(3, 5));
        let (key_k, key_r0, key_r3) =
            (RequestKey::CFilters(0), RequestKey::CFilters(6), RequestKey::CFilters(3));
        let mut filters = net.subscribe(&[MessageType::CFilter]).await;
        let inbox = &net.state.inbound;
        let held = inbox.hold().await;
        let _ = handles[0].send(&k).await;
        net.state.broker.mark_sized_on_wire(&k, a, Some(2)).await;
        let open = CancellationToken::new();
        let ping = |n| InboundMessage::from(NetworkMessage::Ping(n));
        assert!(!inbox.push(a, ping(0), RECV_FLOOD_SIZE + 1, &open).await);
        let mut waiting = Box::pin(inbox.push(a, ping(1), 1, &open));
        assert!(waiting.as_mut().now_or_never().is_none());

        for _ in 0..wait_ceiling(1).as_secs() - 5 {
            time::advance(TIMEOUT_CHECK).await;
            settle().await;
        }
        assert_eq!(net.state.broker.carrier_of(&key_k).await, Some(a));
        net.state.broker.mark_sized_on_wire(&r0, b, Some(2)).await;
        for _ in 0..=5 {
            time::advance(TIMEOUT_CHECK).await;
            settle().await;
        }
        assert_eq!(net.state.broker.carrier_of(&key_k).await, Some(b), "moved past the ceiling");
        handles[0].settle_for_test(&cfilter(2)).await;
        handles[1].settle_for_test(&cfilter(2)).await;
        drop(held);
        assert!(waiting.await, "A's reader resumes");
        for n in [1, 2] {
            inbox.inject(PeerEvent::Message(a, cfilter(n).into()));
            filters.recv().await.expect("the pump delivered it");
        }
        // A's copy completed K's batch, so the filter manager releases K.
        net.state.broker.release(&key_k).await;

        for n in [7, 8] {
            inbox.inject(PeerEvent::Message(b, cfilter(n).into()));
            filters.recv().await.expect("the pump delivered it");
        }
        // R0's batch is complete, so the filter manager releases R0.
        net.state.broker.release(&key_r0).await;
        time::advance(TIMEOUT_CHECK).await;
        settle().await;
        assert!(!net.state.wait_overdue.lock().contains(&b), "excluded after R0's answer");
        for n in [1, 2] {
            inbox.inject(PeerEvent::Message(b, cfilter(n).into()));
            filters.recv().await.expect("the pump delivered it");
        }
        assert!(!net.state.broker.owing_moved_filters().contains(&b), "owing past K's stop");

        net.state.broker.mark_sized_on_wire(&r3, b, Some(2)).await;
        for n in [4, 5] {
            inbox.inject(PeerEvent::Message(b, cfilter(n).into()));
            filters.recv().await.expect("the pump delivered it");
        }
        assert_eq!(net.state.broker.carrier_of(&key_r3).await, Some(b));
        for _ in 0..=REQUEST_TIMEOUT.as_secs() + 1 {
            time::advance(TIMEOUT_CHECK).await;
            settle().await;
            assert!(!net.state.wait_overdue.lock().contains(&b), "B excluded for good");
        }
        assert_eq!(net.connected_count().await, 2, "kicked for an answered range");
        assert!(handles.iter().all(|h| !h.is_closed()));
        assert!(net.state.bans.banned().await.is_empty());
    }

    /// While A owes a moved range's answer, neither the router nor the endgame hedge sends
    /// it anything new, though B can take it.
    #[tokio::test(start_paused = true)]
    async fn a_peer_owing_a_moved_range_gets_no_new_work() {
        let net = broker().await;
        let (a, b) = (conn(1, 0), conn(2, 0));
        let handles = joined_for_test(&net, &[a, b]).await;
        net.state.broker.mark_on_wire(&get_cfilters(0), a).await;
        // The monitor's order: excluded first, then requeued.
        net.state.wait_overdue.lock().insert(a);
        assert_eq!(net.state.broker.requeue_peer(a).await, 1);
        for n in 1..=2 {
            net.state.broker.enqueue(n, NetworkMessage::GetData(vec![block(n)])).await;
        }
        settle().await;
        for key in [
            RequestKey::CFilters(0),
            RequestKey::Block(BlockHash::dummy(1)),
            RequestKey::Block(BlockHash::dummy(2)),
        ] {
            assert_eq!(net.state.broker.carrier_of(&key).await, Some(b), "{key:?} not on B");
        }
        assert_eq!(handles[0].in_flight_bytes(), 0, "the router sent A new work");

        // B answers nothing for 3 s, past the 2 s hedge delay, so block 1 would be hedged.
        for _ in 0..12 {
            time::advance(FLOW_TICK).await;
            settle().await;
            assert!(net.state.wait_overdue.lock().contains(&a));
        }
        assert_eq!(handles[0].in_flight_bytes(), 0, "the hedge sent A new work");
        assert_eq!(net.connected_count().await, 2);
    }

    /// A reader that waited for the pump for a whole timeout and resumed just before a
    /// monitor tick is not a culprit at that tick. Its own silence after the wait still counts.
    #[tokio::test(start_paused = true)]
    async fn wait_time_does_not_count_after_resume() {
        let net = broker().await;
        let session = net.session.lock().await.clone();
        let id = conn(1, 0);
        let peer = ConnectedPeer::for_test(id).await;
        let handle = peer.handle();
        let admitted = net.state.connected.admit(peer, &session, net.state.max_peers, None).await;
        assert!(matches!(admitted, Admission::Joined));
        time::advance(TIMEOUT_CHECK + TIMEOUT_CHECK / 2).await;
        settle().await;

        let inbox = &net.state.inbound;
        let open = CancellationToken::new();
        let ping = |n| InboundMessage::from(NetworkMessage::Ping(n));
        let held = inbox.hold().await;
        let _ = handle.send(&get_cfilters(0)).await;
        net.state.broker.mark_on_wire(&get_cfilters(0), id).await;
        assert!(!inbox.push(id, ping(0), RECV_FLOOD_SIZE + 1, &open).await);
        let mut waiting = Box::pin(inbox.push(id, ping(1), 1, &open));
        assert!(waiting.as_mut().now_or_never().is_none());
        for _ in 0..REQUEST_TIMEOUT.as_secs() {
            time::advance(TIMEOUT_CHECK).await;
            settle().await;
        }

        drop(held);
        settle().await;
        assert!(waiting.await, "the reader resumed half a tick before the next tick");
        for second in 1..=REQUEST_TIMEOUT.as_secs() + 1 {
            time::advance(TIMEOUT_CHECK).await;
            settle().await;
            assert_eq!(net.connected_count().await, 1, "kicked {second}s after the wait");
        }
        time::advance(TIMEOUT_CHECK).await;
        settle().await;
        assert_eq!(net.connected_count().await, 0, "silent with work past the timeout");
    }

    /// A connection closed while its reader waits for space still delivers the frame the
    /// reader was waiting to queue, then departs with nothing after it.
    #[tokio::test]
    async fn cancel_while_waiting_keeps_the_frame() {
        let net = broker().await;
        let id = conn(1, 0);
        let (_handle, far) = reading_peer(&net, id).await;
        let mut filters = net.subscribe(&[MessageType::CFilter]).await;
        let mut events = net.events();
        let frames = filter_frames(24);
        let frame = frames[0].len() as u64;

        let inbox = &net.state.inbound;
        let held = inbox.hold().await;
        let _writer = write_frames(far, frames);
        inbox.until(|inbox| inbox.waiting(id)).await;
        let queued = inbox.queued_bytes(id) / frame;
        net.state.connected.read().await.iter().for_each(|p| p.close());
        settle().await;
        assert_eq!(inbox.queued_bytes(id), (queued + 1) * frame, "the waiting frame was dropped");

        drop(held);
        receive_in_order(&mut filters, queued as u32 + 1).await;
        let departed = drain(&mut events).await;
        assert!(
            departed
                .iter()
                .any(|e| matches!(e, NetworkEvent::PeerDisconnected(a) if *a == id.addr())),
            "got {departed:?}"
        );
        assert!(filters.try_recv().is_err(), "a message after the disconnect");
        assert!(!inbox.has_queue(id), "an event followed the connection's Disconnected");
    }

    /// A reader that waited longer than two ping intervals restarts its ping interval
    /// when it resumes, so the missed ticks don't fire back to back and close the peer.
    #[tokio::test]
    async fn ping_interval_restarts_after_a_wait() {
        let net = broker().await;
        let id = conn(1, 0);
        let (handle, far) = reading_peer(&net, id).await;
        let probe = filter_frames(1);
        let count = (RECV_FLOOD_SIZE / probe[0].len() as u64 + 2) as u32;
        let frames = filter_frames(count);
        let total: u64 = frames.iter().map(|f| f.len() as u64).sum();

        let inbox = &net.state.inbound;
        let held = inbox.hold().await;
        let _writer = write_frames(far, frames);
        inbox.until(|inbox| inbox.waiting(id)).await;
        assert_eq!(bytes_read(&net, id.addr()).await, total, "the waiting frame is the last");

        time::pause();
        for _ in 0..30 * REQUEST_TIMEOUT.as_secs() {
            time::advance(TIMEOUT_CHECK).await;
            settle().await;
        }
        drop(held);
        settle().await;
        assert!(!inbox.waiting(id));
        for _ in 0..5 {
            time::advance(TIMEOUT_CHECK).await;
            settle().await;
        }
        assert_eq!(net.connected_count().await, 1, "closed by the missed pings");
        assert!(!handle.is_closed());
    }

    /// A timeout kick re-queues the stalled peer's work only once that peer is closed and out
    /// of the set, so no router snapshot can hand the work back. Holding the filter queue
    /// stops the monitor at that point. The work then goes to the peer that stays.
    #[tokio::test(start_paused = true)]
    async fn a_kicked_peer_gets_none_of_its_requeued_work() {
        let net = broker().await;
        let session = net.session.lock().await.clone();
        let mut handles = Vec::new();
        for n in 1..=2 {
            let peer = ConnectedPeer::for_test(conn(n, 0)).await;
            handles.push(peer.handle());
            let admitted =
                net.state.connected.admit(peer, &session, net.state.max_peers, None).await;
            assert!(matches!(admitted, Admission::Joined));
        }
        net.state.broker.mark_on_wire(&get_cfilters(0), conn(1, 0)).await;

        let held = net.state.broker.hold_queue_of(&get_cfilters(0)).await;
        time::advance(REQUEST_TIMEOUT + TIMEOUT_CHECK * 2).await;
        for _ in 0..4 {
            task::yield_now().await;
        }
        let key = RequestKey::CFilters(0);
        assert_eq!(
            net.state.broker.state_of(&key).await,
            Some("queued"),
            "the monitor reached the re-queue"
        );
        assert_eq!(net.connected_count().await, 1, "re-queued before the kick");
        assert!(handles[0].is_closed(), "re-queued before the stalled peer was closed");
        drop(held);
        for _ in 0..4 {
            task::yield_now().await;
        }

        assert_eq!(net.state.broker.state_of(&key).await, Some("on_wire"));
        assert_eq!(handles[0].in_flight_bytes(), 0, "work went back to the kicked peer");
        assert!(handles[1].in_flight_bytes() > 0, "the peer that stays carries the work");
    }

    /// Declares a range of `filters` filters on a peer's wire, has the peer send only the
    /// range's stop filter, and returns the peers still connected once it timed out.
    async fn connected_after_a_stop_filter(filters: u32) -> u32 {
        let net = broker().await;
        let session = net.session.lock().await.clone();
        let id = conn(1, 0);
        let peer = ConnectedPeer::for_test(id).await;
        let admitted = net.state.connected.admit(peer, &session, net.state.max_peers, None).await;
        assert!(matches!(admitted, Admission::Joined));
        tokio::time::advance(TIMEOUT_CHECK).await;
        tokio::task::yield_now().await;
        net.state.broker.mark_sized_on_wire(&get_cfilters(0), id, Some(filters)).await;
        let last = NetworkMessage::CFilter(CFilter {
            filter_type: 0,
            block_hash: BlockHash::dummy(9),
            filter: vec![0u8; 4],
        });
        net.state.inbound.inject(PeerEvent::Message(id, last.into()));
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;

        tokio::time::advance(REQUEST_TIMEOUT + TIMEOUT_CHECK * 2).await;
        tokio::task::yield_now().await;
        net.connected_count().await
    }

    /// A filter range whose whole batch arrived is retried past the timeout, and its peer
    /// stays connected.
    #[tokio::test(start_paused = true)]
    async fn an_answered_filter_range_does_not_get_its_peer_kicked() {
        assert_eq!(connected_after_a_stop_filter(1).await, 1, "kicked for a range it had answered");
    }

    /// A peer that sends a range's stop filter but not the rest of its batch is kicked.
    #[tokio::test(start_paused = true)]
    async fn a_peer_that_sends_only_a_ranges_stop_filter_is_kicked() {
        assert_eq!(connected_after_a_stop_filter(3).await, 0, "kept a peer that skipped a range");
    }

    /// A peer that was silent while idle is timed from the request it is given, and
    /// kicked only when it stays silent with that work for the full timeout.
    #[tokio::test(start_paused = true)]
    async fn the_timeout_monitor_times_an_idle_peer_from_its_first_request() {
        let net = broker().await;
        let session = net.session.lock().await.clone();
        let id = conn(1, 0);
        let peer = ConnectedPeer::for_test(id).await;
        let handle = peer.handle();
        let admitted = net.state.connected.admit(peer, &session, net.state.max_peers, None).await;
        assert!(matches!(admitted, Admission::Joined));

        for _ in 0..3 {
            tokio::time::advance(REQUEST_TIMEOUT).await;
            tokio::task::yield_now().await;
        }
        // Only the charge matters here: the loopback has no reader to answer it.
        let _ = handle.send(&get_cfilters(0)).await;
        assert!(handle.in_flight_bytes() > 0);

        tokio::time::advance(TIMEOUT_CHECK * 2).await;
        tokio::task::yield_now().await;
        assert_eq!(net.connected_count().await, 1, "kicked right after its first request");

        tokio::time::advance(REQUEST_TIMEOUT).await;
        tokio::task::yield_now().await;
        assert_eq!(net.connected_count().await, 0, "a peer silent with work stays connected");
    }

    /// A reply settled with no new bytes is progress: the reader decoded it from bytes it
    /// read earlier, so the wait was the client's. A peer that stops answering is still
    /// kicked once its last settled reply is older than the timeout.
    #[tokio::test(start_paused = true)]
    async fn the_timeout_monitor_counts_settled_replies_as_progress() {
        let net = broker().await;
        let session = net.session.lock().await.clone();
        let peer = ConnectedPeer::for_test(conn(1, 0)).await;
        let handle = peer.handle();
        let admitted = net.state.connected.admit(peer, &session, net.state.max_peers, None).await;
        assert!(matches!(admitted, Admission::Joined));
        tokio::time::advance(TIMEOUT_CHECK).await;
        tokio::task::yield_now().await;

        let _ = handle.send(&get_cfilters(0)).await;
        let _ = handle.send(&get_cfilters(1000)).await;
        tokio::time::advance(REQUEST_TIMEOUT - TIMEOUT_CHECK).await;
        tokio::task::yield_now().await;

        let reply = NetworkMessage::CFilter(CFilter {
            filter_type: 0,
            block_hash: BlockHash::dummy(9),
            filter: vec![0u8; 4],
        });
        let _ = handle.send(&get_cfilters(2000)).await;
        handle.settle_for_test(&reply).await;
        tokio::time::advance(REQUEST_TIMEOUT - TIMEOUT_CHECK).await;
        tokio::task::yield_now().await;
        assert_eq!(net.connected_count().await, 1, "kicked while its replies were settling");

        tokio::time::advance(REQUEST_TIMEOUT + TIMEOUT_CHECK * 2).await;
        tokio::task::yield_now().await;
        assert_eq!(net.connected_count().await, 0, "a peer that stopped answering stays connected");
    }

    /// A routable address, so a report about it is neither manual nor local.
    fn routable(port: u16) -> SocketAddr {
        SocketAddr::from(([192, 0, 2, 1], port))
    }

    /// A network whose configured peers are `configured`, with `count` joined connections
    /// at `addr`, numbered from 0.
    async fn connections_at(
        configured: &[SocketAddr],
        addr: SocketAddr,
        count: u64,
    ) -> (PeerNetworkManager, Vec<PeerHandle>) {
        let mut config = ClientConfig::regtest().with_restrict_to_configured_peers(true);
        config.peers = configured.to_vec();
        let net = PeerNetworkManager::new(&config).await;
        let session = net.session.lock().await.clone();
        let mut handles = Vec::new();
        for n in 0..count {
            let peer = ConnectedPeer::for_test(PeerId::for_test(addr, n)).await;
            handles.push(peer.handle());
            let admitted =
                net.state.connected.admit(peer, &session, net.state.max_peers, None).await;
            assert!(matches!(admitted, Admission::Joined));
        }
        (net, handles)
    }

    /// Reports connection 0 and waits until the report closed it.
    async fn report_first(net: &PeerNetworkManager, handles: &[PeerHandle], report: &PeerRef) {
        net.misbehaving(report, Misbehaviour::InvalidBlock);
        while !handles[0].is_closed() {
            task::yield_now().await;
        }
    }

    #[tokio::test]
    async fn ordinary_report_bans_and_closes_every_connection_at_the_address() {
        let addr = routable(1);
        let (net, handles) = connections_at(&[], addr, 2).await;
        let report = PeerRef::legacy(PeerId::for_test(addr, 0), &net.state.bans);
        report_first(&net, &handles, &report).await;
        assert!(handles[1].is_closed(), "the other connection at the address stayed open");
        assert_eq!(net.state.bans.banned().await, HashSet::from([addr]));
    }

    /// A manual (configured) peer is disconnected though Core keeps it, and not banned.
    #[tokio::test]
    async fn pinned_report_closes_only_its_connection() {
        let addr = routable(2);
        let (net, handles) = connections_at(&[addr], addr, 2).await;
        let report = PeerRef::legacy(PeerId::for_test(addr, 0), &net.state.bans);
        report_first(&net, &handles, &report).await;
        assert!(!handles[1].is_closed());
        assert!(net.state.bans.banned().await.is_empty());
    }

    /// The exemption comes from the reported connection: a replacement at the same address
    /// captured as pinned does not exempt an ordinary connection's report.
    #[tokio::test]
    async fn pinned_replacement_does_not_exempt_an_ordinary_report() {
        let addr = routable(3);
        let (net, handles) = connections_at(&[], addr, 2).await;
        let pinned = PeerRef::legacy(PeerId::for_test(addr, 1), &Bans::new([addr]));
        assert!(matches!(
            pinned.handle,
            PeerRefInner::Legacy {
                manual: true,
                ..
            }
        ));
        let report = PeerRef::legacy(PeerId::for_test(addr, 0), &net.state.bans);
        report_first(&net, &handles, &report).await;
        assert!(handles[1].is_closed(), "the pinned replacement stayed open");
        assert_eq!(net.state.bans.banned().await, HashSet::from([addr]));
    }

    /// A local peer is disconnected but not banned, as Core's `IsLocal` rule.
    #[tokio::test]
    async fn local_report_closes_only_its_connection() {
        let addr = test_socket_address(4);
        let (net, handles) = connections_at(&[], addr, 2).await;
        let report = PeerRef::legacy(PeerId::for_test(addr, 0), &net.state.bans);
        report_first(&net, &handles, &report).await;
        assert!(!handles[1].is_closed());
        assert!(net.state.bans.banned().await.is_empty());
    }

    /// A frame the reader cannot decode reports its connection as `Undecodable`, so every
    /// connection at its address closes and the address is banned.
    #[tokio::test]
    async fn undecodable_frame_reports_through_misbehaving() {
        let addr = routable(5);
        let (net, handles) = connections_at(&[], addr, 1).await;
        let (reading, mut far) = reading_peer(&net, PeerId::for_test(addr, 1)).await;
        let mut events = net.events();
        let mut frame = serialize(&RawNetworkMessage {
            magic: Network::Regtest.magic(),
            payload: NetworkMessage::Ping(1),
        });
        frame[20] ^= 0xff;
        far.write_all(&frame).await.expect("written");
        // The reading connection's departure. The other connection at the address stays in
        // the set, so the address is not announced as disconnected.
        loop {
            let event = time::timeout(Duration::from_secs(30), events.recv()).await;
            if let NetworkEvent::PeersUpdated {
                ..
            } = event.expect("the reader left").unwrap()
            {
                break;
            }
        }
        assert!(handles[0].is_closed(), "the other connection at the address stayed open");
        assert!(reading.is_closed());
        assert_eq!(net.state.bans.banned().await, HashSet::from([addr]));
    }

    #[test_case(&[&[MessageType::Inv], &[MessageType::Inv]], 0, &[1, 1]; "every subscriber of the type")]
    #[test_case(&[&[MessageType::Inv; 3]], 0, &[1]; "a repeated type delivers once")]
    #[test_case(&[&[MessageType::Headers]], 0, &[0]; "other types are filtered out")]
    #[test_case(&[&[MessageType::Inv], &[MessageType::Inv]], 1, &[1]; "a dropped subscriber does not break the others")]
    #[tokio::test]
    async fn dispatch_local_delivers_to_subscribers(
        subscriptions: &[&[MessageType]],
        dropped: usize,
        expected: &[usize],
    ) {
        let net = broker().await;
        let mut receivers = Vec::new();
        for kinds in subscriptions {
            receivers.push(net.subscribe(kinds).await);
        }
        receivers.drain(..dropped);

        assert!(net.dispatch_local(NetworkMessage::Inv(vec![block(1)])));

        for (rx, &want) in receivers.iter_mut().zip(expected) {
            let mut got = 0;
            while let Ok(Some((peer, msg))) =
                tokio::time::timeout(Duration::from_millis(100), rx.recv()).await
            {
                assert!(peer.ip().is_unspecified() && peer.port() == 0, "local sentinel address");
                assert!(matches!(**msg, NetworkMessage::Inv(_)));
                got += 1;
            }
            assert_eq!(got, want);
        }
    }

    /// While the pump stands still the local queue refuses a message once it holds 64, and it
    /// takes one again once the pump drained it.
    #[tokio::test]
    async fn dispatch_local_reports_a_full_queue() {
        let net = broker().await;
        let mut invs = net.subscribe(&[MessageType::Inv]).await;
        let held = net.state.inbound.hold().await;
        let inv = || NetworkMessage::Inv(vec![block(1)]);
        for n in 0..LOCAL_QUEUE_LEN {
            assert!(net.dispatch_local(inv()), "refused message {n}");
        }
        assert!(!net.dispatch_local(inv()), "a full local queue took one more");

        drop(held);
        for _ in 0..LOCAL_QUEUE_LEN {
            invs.recv().await.expect("subscribed");
        }
        assert!(net.dispatch_local(inv()));
    }

    #[tokio::test]
    async fn reports_no_peers_and_no_tip_before_start() {
        let net = broker().await;
        assert_eq!(net.connected_count().await, 0);
        assert_eq!(net.tip(), 0);
        assert!(net.broadcast(NetworkMessage::MemPool).await.is_err());
    }

    #[test_case("headers" => Some(MessageType::Headers))]
    #[test_case("clsig" => Some(MessageType::ChainLock))]
    #[test_case("ping" => None)]
    #[test_case("Headers" => None; "case sensitive")]
    fn message_type_from_cmd(cmd: &str) -> Option<MessageType> {
        MessageType::from_cmd(cmd)
    }
}
