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
    ledger::wait_ceiling(request_timeout(lag_ms))
}

const MAX_ADDR_PER_MESSAGE: usize = 1000;

/// How often the timeout monitor scans the outstanding-request registry.
const TIMEOUT_CHECK: Duration = Duration::from_secs(1);

use crate::error::{NetworkError, NetworkResult};
use crate::network::bans::{Ban, Bans};
use crate::network::hub::{Conn, Offer};
use crate::network::inbox::Inbox;
use crate::network::ledger::{self, BlockReason, Broker, Horizon, RequestKey, RequestLedger};
use crate::network::peer_set::{Admission, PeerSet};
use crate::network::registry::{Registry, SpvRoute};
use crate::network::TransportPreference;
use crate::network::{
    CappedHub, Misbehaviour, NetworkManager, PeerRef, PeerRefInner, RequestId, SubCap, Subscription,
};
use crate::{
    network::{
        costs::{ChargeId, Ledger, ResponseCosts},
        discovery::PeerDiscoverer,
        peer::{ConnectedPeer, DisconnectedPeer, PeerEvent, PeerHandle, PeerId, INITIAL_CAP_BYTES},
    },
    ClientConfig,
};
use async_trait::async_trait;
use dash_clock::{Clock, NodeSeconds, SystemClock};
use dash_p2p_core::CommandString;

/// Tokio's clock as the request ledger's steady clock, so a paused test clock drives it.
pub(crate) struct TokioClock;

impl Clock for TokioClock {
    fn node_now(&self) -> NodeSeconds {
        SystemClock.node_now()
    }

    fn steady(&self) -> std::time::Instant {
        Instant::now().into_std()
    }
}

/// A peer message plus whatever the network layer worked out while decoding it.
#[derive(Debug, Clone)]
pub struct InboundMessage {
    msg: NetworkMessage,
    from: Option<PeerRef>,
    header_hashes: Option<Vec<BlockHash>>,
    pub(crate) wire: u64,
}

impl InboundMessage {
    pub fn new(msg: NetworkMessage) -> Self {
        Self {
            msg,
            from: None,
            header_hashes: None,
            wire: 0,
        }
    }

    /// Headers message carrying the hashes computed during DIP-25 decompression (which
    /// must hash every header to rebuild `prev_blockhash`), so they are not hashed twice.
    pub fn new_headers(headers_with_hashes: Vec<(Header, BlockHash)>) -> Self {
        let (headers, hashes) = headers_with_hashes.into_iter().unzip();
        Self {
            msg: NetworkMessage::Headers(headers),
            from: None,
            header_hashes: Some(hashes),
            wire: 0,
        }
    }

    pub(crate) fn sender(&self) -> Option<&PeerRef> {
        self.from.as_ref()
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub(crate) fn with_sender(mut self, peer: PeerRef) -> Self {
        self.from = Some(peer);
        self
    }

    pub(super) fn hash_capacity_bytes(&self) -> usize {
        self.header_hashes.as_ref().map_or(0, |v| v.capacity() * size_of::<BlockHash>())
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
pub type Inbound = (PeerRef, Arc<InboundMessage>);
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
    /// A subscriber stopped taking the message kinds `kinds`: once per stall.
    SubscriberStalled {
        kinds: Vec<MessageType>,
    },
}

pub struct NetworkState {
    pub(crate) connected: PeerSet,
    pub(crate) open: parking_lot::Mutex<HashSet<super::ConnId>>,
    pub discoverer: Mutex<PeerDiscoverer>,
    pub bans: Bans,
    pub broker: Broker,
    pub subscribers: Subscribers,
    /// Requests of capped subscriptions, beside the broker's until S4b-2b retires it.
    pub ledger: Arc<RequestLedger>,
    charge_owners: parking_lot::Mutex<HashMap<(PeerId, ChargeId), Arc<Ledger>>>,
    pub hub: Arc<CappedHub>,
    pub registry: parking_lot::Mutex<Registry>,
    #[cfg(test)]
    pub hub_offers: AtomicU64,
    /// Held by a test to stop the pump between a departure's two steps.
    #[cfg(test)]
    pub departing: Mutex<()>,
    /// Taken by the router between its peer snapshot and `route_ledger`: it signals the
    /// sender, then waits on the receiver.
    #[cfg(test)]
    pub before_route_ledger: parking_lot::Mutex<Option<RouterHold>>,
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
        if why.kicks() {
            if !exempt {
                self.bans.ban(peer.addr, Ban::Kicked).await;
                self.connected.read().await.iter().filter(|p| p.id() == id).for_each(|p| p.close());
            }
            return;
        }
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
    /// Where misbehaviour reports run, so a caller outside the runtime can report.
    runtime: tokio::runtime::Handle,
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

        let hub = Arc::new(CappedHub::new());
        let ledger = Arc::new(RequestLedger::new(Arc::new(TokioClock), hub.clone()));
        let state = Arc::new(NetworkState {
            connected: PeerSet::new(30),
            open: Default::default(),
            discoverer: Mutex::new(PeerDiscoverer::new(config)),
            bans: Bans::new(config.peers.iter().copied()),
            broker: Broker::new(),
            subscribers: Mutex::new(HashMap::new()),
            ledger: ledger.clone(),
            charge_owners: Default::default(),
            hub,
            registry: parking_lot::Mutex::default(),
            #[cfg(test)]
            hub_offers: AtomicU64::new(0),
            #[cfg(test)]
            departing: Mutex::new(()),
            #[cfg(test)]
            before_route_ledger: parking_lot::Mutex::default(),
            inbound: Inbox::with_ledger(ledger),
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
            runtime: tokio::runtime::Handle::current(),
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
        let session = self.session.lock().await;
        session.cancel();
        self.state.ledger.clear();
        release_charges(&self.state);
        let disconnected = self.state.connected.clear().await;
        for id in &disconnected {
            self.state.hub.disconnect(id.key());
        }
        tracing::info!(
            target: "dash_spv::network",
            "network manager stopping: disconnected {} peer(s) {:?}",
            disconnected.len(),
            disconnected.iter().map(|id| id.addr()).collect::<Vec<_>>(),
        );
        self.state.broker.clear().await;
    }

    /// Ask the broker to make a request. De-duplicated by [`RequestKey`]: a request already
    /// queued, on the wire or answered but not yet released is a no-op, so pipelines can
    /// re-declare their whole wanted set every tick. Keyless messages (tx, mempool,
    /// control `getdata`) are queued untracked. A key a capped request holds is refused.
    async fn enqueue(&self, height: u32, msg: NetworkMessage) {
        let ledger = &self.state.ledger;
        self.state.broker.enqueue_sized(height, msg, None, |msg| ledger.holds(msg)).await;
    }

    async fn enqueue_filters(&self, request: GetCFilters, filters: u32) {
        let (height, ledger) = (request.start_height, &self.state.ledger);
        let msg = NetworkMessage::GetCFilters(request);
        self.state.broker.enqueue_sized(height, msg, Some(filters), |m| ledger.holds(m)).await;
    }

    /// Send to one specific peer, bypassing the router. Needed for messages that set
    /// state on that remote node (`filterload`/`filterclear`/`mempool` enable relay for
    /// THAT peer). Returns false if the peer is not connected or the write failed.
    async fn send_to(&self, addr: SocketAddr, msg: NetworkMessage) -> bool {
        if ledger::untracked_refuses(&msg) {
            return false;
        }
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

    async fn send_on(&self, peer: &PeerRef, msg: NetworkMessage) -> bool {
        if ledger::untracked_refuses(&msg) || !self.connection_open(peer) {
            return false;
        }
        let handle = self
            .state
            .connected
            .read()
            .await
            .iter()
            .find(|p| p.id() == peer.id())
            .map(|p| p.handle());
        match handle {
            Some(handle) if !handle.is_closed() => handle.send(&msg).await.is_ok(),
            _ => false,
        }
    }

    fn connection_open(&self, peer: &PeerRef) -> bool {
        self.state.open.lock().contains(&peer.conn())
    }

    async fn release_request(&self, key: RequestKey) {
        self.state.broker.release(&key).await;
    }

    /// Broadcast a message to all connected peers
    async fn broadcast(&self, msg: NetworkMessage) -> NetworkResult<()> {
        if ledger::untracked_refuses(&msg) {
            return Err(NetworkError::ProtocolError("a tracked request kind".into()));
        }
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
        let Some(msg) = InboundMessage::normalize(msg) else {
            tracing::warn!("Local message refused during the consensus round trip");
            return false;
        };
        let queued = self.state.inbound.push_local(msg);
        if !queued {
            tracing::debug!("Local message refused because the queue is full");
        }
        queued
    }

    async fn subscribe(&self, kinds: &[MessageType]) -> UnboundedReceiver<Inbound> {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut subscribers = self.state.subscribers.lock().await;
        for kind in kinds.iter().copied().collect::<HashSet<_>>() {
            subscribers.entry(kind).or_default().push(tx.clone());
        }
        rx
    }

    async fn subscribe_capped(&self, kinds: &[MessageType], cap: SubCap) -> Subscription {
        let state = Arc::downgrade(&self.state);
        let wake = Arc::new(move || {
            if let Some(state) = state.upgrade() {
                state.broker.wake();
            }
        });
        Subscription::new(&self.state.hub, kinds, cap, self.state.ledger.clone(), wake)
    }

    fn request_answered(&self, id: RequestId) {
        self.state.ledger.request_answered(id);
        self.state.broker.wake();
    }

    fn cancel(&self, id: RequestId) {
        self.state.ledger.cancel(id);
        self.state.broker.wake();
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

    async fn connected_peer_refs(&self) -> Vec<PeerRef> {
        self.state
            .connected
            .read()
            .await
            .iter()
            .map(|p| PeerRef::legacy(p.id(), &self.state.bans))
            .collect()
    }

    fn misbehaving(&self, peer: &PeerRef, why: Misbehaviour) {
        let (state, peer, shutdown) = (self.state.clone(), peer.clone(), self.shutdown.clone());
        self.runtime.spawn(async move {
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => {}
                _ = state.misbehaving(&peer, why) => {}
            }
        });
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
            if broker.len() == 0 && state.ledger.is_empty() {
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
            #[cfg(test)]
            hold_router(&state).await;
            let sent = sent + route_ledger(&state, &peers).await;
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

#[cfg(test)]
type RouterHold = (tokio::sync::oneshot::Sender<()>, tokio::sync::oneshot::Receiver<()>);

#[cfg(test)]
async fn hold_router(state: &NetworkState) {
    let hold = state.before_route_ledger.lock().take();
    if let Some((reached, resume)) = hold {
        let _ = reached.send(());
        let _ = resume.await;
    }
}

/// Sends the ledger's requests (PLAN-r3 §2.5.3). Each reservation is attached or withdrawn
/// in the step that made it (O13), and withdrawn if the broker holds one of its keys.
async fn route_ledger(state: &NetworkState, peers: &[PeerHandle]) -> usize {
    let (ledger, costs) = (&state.ledger, &state.costs);
    if ledger.is_empty() {
        return 0;
    }
    // Held through the reservations, so a connection that leaves the set meanwhile is
    // reserved nothing after its departure resolves its slots.
    let connected = state.connected.read().await;
    let timeouts: HashMap<PeerId, Duration> =
        connected.iter().map(|p| (p.id(), request_timeout(p.lag_ms()))).collect();
    let peers: Vec<PeerHandle> =
        peers.iter().filter(|p| timeouts.contains_key(&p.id())).cloned().collect();
    let peers = &peers[..];
    ledger.end_pins_off(|pin| timeouts.contains_key(&pin));
    let cap = state.global_cap.load(Ordering::Relaxed);
    let mut writes = Vec::new();
    let routed = |held: &dyn Fn(&NetworkMessage) -> bool| {
        for (conn, attempt, msg) in
            ledger.route(peers, cap, costs).into_iter().chain(ledger.hedge(peers, costs))
        {
            let Some(peer) = peers.iter().find(|p| p.id() == conn && !p.is_closed() && !held(&msg))
            else {
                ledger.unreserve(attempt);
                continue;
            };
            let timeout = timeouts.get(&conn).copied().unwrap_or(REQUEST_TIMEOUT);
            let charges = peer.charge_tracked(&msg);
            state
                .charge_owners
                .lock()
                .extend(charges.iter().map(|(_, id)| ((conn, *id), peer.ledger.clone())));
            if let Some(reserved) = ledger.attach(attempt, conn, charges) {
                reserved.send_if_live(timeout, |_, msg| {
                    writes.push((peer.clone(), attempt, msg.clone()))
                });
            }
        }
    };
    state.broker.holding_keys(routed).await;
    drop(connected);
    let sent = writes.len();
    for (peer, attempt, msg) in writes {
        if peer.write(&msg).await.is_err() {
            ledger.unmark_sent(attempt);
        }
    }
    release_charges(state);
    sent
}

/// Releases the charges the ledger resolved without a reply (PLAN-r3 §2.2.7).
fn release_charges(state: &NetworkState) {
    let mut owners = state.charge_owners.lock();
    for key in state.ledger.take_released() {
        if let Some(book) = owners.remove(&key) {
            book.release_ids(&[key.1]);
        }
    }
}

/// Matches a reply in the ledger, then offers it to the hub if a capped subscriber wants its
/// kind (§2.5.2). Nothing is offered while the hub's budget is used up, which blocks every
/// connection. A parked delivery blocks only its connection, whose queue the inbox stops
/// taking from until the hub resumes it; a closing connection is never resumed, so it is
/// marked closed first and never parked (§2.2.6).
async fn offer_capped(
    state: &NetworkState,
    peer: PeerId,
    msg: &Arc<InboundMessage>,
    shutdown: &CancellationToken,
) {
    let (ledger, hub, wire) = (&state.ledger, &state.hub, msg.wire);
    let route = state.registry.lock().route(&CommandString::from_static(msg.cmd()));
    let (kind, matched, mut settle) = match (route, &***msg) {
        // The single ledger entry point for `notfound`: tracked records first, else one
        // untracked record per item it names.
        (SpvRoute::LedgerThen(kind), NetworkMessage::NotFound(inv)) => {
            let settled = ledger.not_found(peer, inv);
            if settled.is_empty() {
                let peers = state.connected.read().await;
                if let Some(book) = peers.iter().find(|p| p.id() == peer) {
                    book.handle().ledger.settle_untracked(msg, wire);
                }
            }
            (kind, None, settled)
        }
        (SpvRoute::Subscribed(kind), reply) => (kind, ledger.response(peer, reply), Vec::new()),
        _ => return,
    };
    let matched = matched.unwrap_or_default();
    settle.extend(matched.settle);
    if !settle.is_empty() || matched.accrue.is_some() {
        let mut owners = state.charge_owners.lock();
        for id in settle {
            if let Some(book) = owners.remove(&(peer, id)) {
                book.settle_id(id, wire);
            }
        }
        if let Some((id, book)) =
            matched.accrue.and_then(|id| owners.get(&(peer, id)).map(|b| (id, b)))
        {
            book.add_bytes(id, wire);
        }
    }
    if !hub.wants(kind) {
        return;
    }
    #[cfg(test)]
    state.hub_offers.fetch_add(1, Ordering::Relaxed);
    if !hub.may_poll() {
        ledger.block_all(BlockReason::Budget, TokioClock.steady());
        while !hub.may_poll() {
            tokio::select! {
                _ = shutdown.cancelled() => return,
                _ = hub.space().notified() => {}
            }
        }
        ledger.unblock_all(BlockReason::Budget, TokioClock.steady());
        state.broker.wake();
    }
    let closing = state.inbound.closing(peer);
    if closing {
        hub.disconnect(peer.key());
    }
    let from = msg.sender().cloned().unwrap_or_else(|| PeerRef::legacy(peer, &state.bans));
    let Some(bytes) = msg.retained_bytes() else {
        return;
    };
    let mut offer = hub.offer(from, kind, msg.clone(), bytes, matched.tag.map(|tag| (tag, ())));
    while let Err(p) = offer {
        tokio::select! {
            _ = shutdown.cancelled() => return,
            _ = hub.space().notified() => {}
        }
        offer = hub.offer(p.peer, p.kind, p.msg, p.bytes, p.request);
    }
    if matches!(offer, Ok(Offer::Parked)) && !closing {
        ledger.block(peer, BlockReason::Park, TokioClock.steady());
        state.inbound.park(peer);
    }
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
            for stalled in state.hub.stalled(now) {
                tracing::warn!(target: "dash_spv::network", "subscriber of {:?} stalled", stalled.kinds);
                connected.send(NetworkEvent::SubscriberStalled {
                    kinds: stalled.kinds,
                });
            }
            let since_last = now.duration_since(last_tick);
            last_tick = now;
            // PLAN-r3 §2.2.6: a connection whose reader waits for the pump is skipped by
            // liveness, and its wait does not count once it resumes.
            let mut blocked = inbound.read_blocked();

            // Judged on the peer's own counters, not just the registry: streaming in-flight
            // bytes are freed on the peer separately, so a wedged peer can sit at its cap
            // with no registry entries. Pending work with no new bytes and no settled reply
            // for REQUEST_TIMEOUT means stuck, whatever the registry thinks.
            let (mut culprits, streaming, overdue) = {
                let peers = connected.read().await;
                let live: HashSet<PeerId> = peers.iter().map(|p| p.id()).collect();
                progress.retain(|addr, _| live.contains(addr));
                // The pump takes nothing from a connection the hub holds back.
                let held = |id: &PeerId| state.ledger.deadline_horizon(*id) == Horizon::Blocked;
                blocked.extend(live.iter().copied().filter(held));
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
            // An orphan left unanswered is kicked as a timeout is: the 10-minute back-off,
            // never the misbehaviour ban (PLAN-r3 §2.2.4).
            let expired = state.ledger.expire();
            culprits.extend(expired.culprits.into_iter().chain(expired.unanswered));
            release_charges(&state);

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
            for resumed in state.hub.resumed() {
                state.ledger.unblock(resumed.id(), BlockReason::Park, TokioClock.steady());
                inbound.resume(resumed.id());
                broker.wake();
            }
            let pass = tokio::select! {
                _ = shutdown.cancelled() => break,
                _ = state.hub.space().notified() => continue,
                pass = inbound.pass() => pass,
            };
            for event in pass {
                match event {
                    PeerEvent::Message(peer, mut msg) => {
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

                        let from = PeerRef::legacy(peer, &state.bans);
                        msg.from = (peer != PeerId::synthetic(addr)).then(|| from.clone());
                        let msg = Arc::new(msg);
                        offer_capped(&state, peer, &msg, &shutdown).await;
                        {
                            let mut subscribers = subscribers.lock().await;
                            if let Some(list) = mt.and_then(|t| subscribers.get_mut(&t)) {
                                let last = list.len().saturating_sub(1);
                                let mut msg = Some(msg);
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

                                    tx.send((from.clone(), shared)).is_ok()
                                });
                            }
                        }
                    }
                    PeerEvent::Disconnected(peer) => {
                        state.open.lock().remove(&peer.key());
                        addr_answered.remove(&peer);
                        let addr = peer.addr();
                        // By CONNECTION: this event can arrive for one that already left the set while
                        // the supervisor reconnected to the same address; matching by address would
                        // evict the live one. One that already left was announced by whoever removed
                        // it, and a probed backup never joined.
                        let departed = HashSet::from([peer]);
                        let (removed, remaining) = connected.remove(&departed).await;
                        #[cfg(test)]
                        drop(state.departing.lock().await);
                        // After the removal, as the monitor does, so the router cannot hand the
                        // requeued work back to the departed connection.
                        state.ledger.disconnected(peer);
                        release_charges(&state);

                        if remaining < *max_peers {
                            peer_wake.notify_one();
                        }

                        // Requeue the departed peer's in-flight requests; the timeout monitor only watches
                        // connected peers, so they would otherwise leak in the registry.
                        let retried = broker.requeue_from(&departed).await;
                        state.hub.disconnect(peer.key());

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
    use crate::client::chain::{report_mn_misbehaviour, MnMisbehaviour};
    use crate::client::ClientConfig;
    use crate::network::hub::HUB_BYTES;
    use crate::network::inbox::{LOCAL_QUEUE_LEN, RECV_FLOOD_SIZE};
    use crate::network::{CappedInbound, FailReason, Priority, RequestError, Tag};
    use crate::test_utils::test_socket_address;
    use dash_evo::cbtx::CbTxProofError;
    use dash_mnlist::MnReject;
    use dashcore::consensus::encode::serialize;
    use dashcore::hash_types::FilterHeader;
    use dashcore::network::message::RawNetworkMessage;
    use dashcore::network::message_blockdata::Inventory;
    use dashcore::network::message_filter::{CFHeaders, CFilter, GetCFHeaders, GetCFilters};
    use dashcore::network::message_qrinfo::{GetQRInfo, QRInfo};
    use dashcore::network::message_sml::{GetMnListDiff, MnListDiff};
    use dashcore::{BlockHash, Network, Txid};
    use futures::FutureExt;
    use std::num::NonZeroUsize;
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

    fn get_mnlistd(n: u32) -> NetworkMessage {
        NetworkMessage::GetMnListD(GetMnListDiff {
            base_block_hash: BlockHash::dummy(0),
            block_hash: BlockHash::dummy(n),
        })
    }

    /// Every message kind a reply to which could settle a ledger slot (PLAN-r3 O8-O11).
    fn tracked_kinds() -> Vec<NetworkMessage> {
        let locator = |hashes| {
            dashcore::network::message_blockdata::GetHeadersMessage::new(
                hashes,
                BlockHash::dummy(0),
            )
        };
        vec![
            NetworkMessage::GetHeaders(locator(vec![BlockHash::dummy(1)])),
            NetworkMessage::GetHeaders2(locator(vec![])),
            get_cfheaders(1),
            get_cfilters(1),
            NetworkMessage::GetData(vec![block(1)]),
            NetworkMessage::GetData(vec![Inventory::CompactBlock(BlockHash::dummy(1))]),
            NetworkMessage::GetData(vec![block(1), Inventory::Transaction(Txid::all_zeros())]),
        ]
    }

    /// `send_to`, `send_on` and `broadcast` refuse every tracked kind, writing nothing, on the
    /// network and on the mock; masternode requests stay legal on all three.
    #[tokio::test(start_paused = true)]
    async fn untracked_paths_refuse_tracked_kinds() {
        let net = broker().await;
        let a = conn(1, 0);
        let (handle, _far) = reading_peer(&net, a).await;
        let peer = PeerRef::legacy(a, &net.state.bans);
        let mock = crate::test_utils::MockNetworkManager::new();
        let on_mock = mock.peer(test_socket_address(1));
        for msg in tracked_kinds() {
            assert!(!net.send_to(a.addr(), msg.clone()).await, "send_to {msg:?}");
            assert!(!net.send_on(&peer, msg.clone()).await, "send_on {msg:?}");
            assert!(net.broadcast(msg.clone()).await.is_err(), "broadcast {msg:?}");
            assert!(!mock.send_to(on_mock.addr(), msg.clone()).await, "mock send_to {msg:?}");
            assert!(!mock.send_on(&on_mock, msg.clone()).await, "mock send_on {msg:?}");
            assert!(mock.broadcast(msg.clone()).await.is_err(), "mock broadcast {msg:?}");
        }
        assert_eq!(handle.in_flight_bytes(), 0, "a refused kind was written");
        assert!(
            mock.sent_to_messages().await.is_empty() && mock.broadcast_messages().await.is_empty()
        );
        let qrinfo = NetworkMessage::GetQRInfo(GetQRInfo {
            base_block_hashes: vec![],
            block_request_hash: BlockHash::dummy(2),
            extra_share: false,
        });
        for msg in [get_mnlistd(1), qrinfo] {
            assert!(net.send_to(a.addr(), msg.clone()).await);
            assert!(net.send_on(&peer, msg.clone()).await);
            net.broadcast(msg.clone()).await.unwrap();
            assert!(mock.send_to(on_mock.addr(), msg.clone()).await);
            assert!(mock.send_on(&on_mock, msg.clone()).await);
            mock.broadcast(msg).await.unwrap();
        }
    }

    fn conn(addr: u8, n: u64) -> PeerId {
        PeerId::for_test(test_socket_address(addr), n)
    }

    /// `start()` is never called, so nothing touches the network.
    async fn broker() -> PeerNetworkManager {
        let config = ClientConfig::regtest().with_restrict_to_configured_peers(true);
        PeerNetworkManager::new(&config).await
    }

    #[tokio::test]
    async fn inbound_messages_carry_their_connection() {
        let net = broker().await;
        let mut sub = net.subscribe(&[MessageType::Inv]).await;
        let id = conn(1, 1);
        net.state.inbound.inject(PeerEvent::Message(id, inv(1).into()));
        let (_, received) = sub.recv().await.unwrap();
        assert_eq!(received.sender().map(PeerRef::id), Some(id));
        assert!(net.dispatch_local(inv(2)));
        let (_, local) = sub.recv().await.unwrap();
        assert!(local.sender().is_none());
    }

    #[tokio::test]
    async fn connected_peer_refs_list_only_admitted_connections() {
        let net = broker().await;
        let (_reader, _far) = ConnectedPeer::for_test_reading(conn(1, 1), net.state.clone()).await;
        let id = conn(1, 2);
        let (_live, _far_live) = reading_peer(&net, id).await;
        assert_eq!(net.connected_peer_refs().await, [PeerRef::legacy(id, &net.state.bans)]);
    }

    #[tokio::test]
    async fn send_on_reaches_only_its_connection() {
        let net = broker().await;
        // The old connection's reader still runs, so it is open, but it is no longer admitted:
        // the live one holds its address.
        let (_old_reader, _old_far) =
            ConnectedPeer::for_test_reading(conn(1, 1), net.state.clone()).await;
        let (live_handle, _far) = reading_peer(&net, conn(1, 2)).await;
        let old = PeerRef::legacy(conn(1, 1), &net.state.bans);
        let live = PeerRef::legacy(conn(1, 2), &net.state.bans);
        assert!(net.connection_open(&old));
        let ask = || get_mnlistd(1);
        // What a connection is sent is charged on its own ledger before the write.
        assert!(!net.send_on(&old, ask()).await);
        assert_eq!(
            live_handle.in_flight_bytes(),
            0,
            "the old connection's send reached the live one"
        );
        assert!(net.send_on(&live, ask()).await);
        assert!(live_handle.in_flight_bytes() > 0, "the live connection was not sent its message");
    }

    #[tokio::test(start_paused = true)]
    async fn masternode_sends_and_replies_leave_a_live_request_alone() {
        let net = broker().await;
        let conn = conn(1, 1);
        let (handle, _far) = reading_peer(&net, conn).await;
        let peer = PeerRef::legacy(conn, &net.state.bans);
        let kinds = [MessageType::MnListDiff, MessageType::QrInfo];
        let mut messages = net.subscribe(&kinds).await;
        let mut mn = net.subscribe_capped(&kinds, SubCap::for_kind(kinds[0])).await;
        let mut headers = capped(&net, 1).await;
        let id = headers.request_on(&peer, 1, get_cfheaders(1), Priority::CfHeaders).unwrap();
        until(Duration::ZERO, || handle.in_flight_bytes() > 0).await;

        let diff = MnListDiff::dummy_between(0, 1);
        let info = QRInfo::dummy(1);
        for (ask, reply) in [
            (
                NetworkMessage::GetMnListD(GetMnListDiff {
                    base_block_hash: diff.base_block_hash,
                    block_hash: diff.block_hash,
                }),
                NetworkMessage::MnListDiff(Box::new(diff)),
            ),
            (
                NetworkMessage::GetQRInfo(GetQRInfo {
                    base_block_hashes: vec![],
                    block_request_hash: info.mn_list_diff_tip.block_hash,
                    extra_share: false,
                }),
                NetworkMessage::QRInfo(Box::new(info)),
            ),
        ] {
            let admission = mn.request(1, ask.clone(), Priority::Other);
            assert!(net.send_on(&peer, ask).await);
            assert_eq!(admission, Err(RequestError::Keyless));
            inject(&net, conn, reply.clone());
            let (_, received) = messages.recv().await.unwrap();
            assert_eq!(received.sender(), Some(&peer));
            assert_eq!(**received, reply);
            assert!(matches!(
                mn.recv().await,
                Some(CappedInbound::Message { peer: from, msg, request: None })
                    if from == peer && **msg == reply
            ));
            assert_eq!(net.state.ledger.len(), 1);
            assert_eq!(
                headers.request(2, get_cfheaders(2), Priority::CfHeaders),
                Err(RequestError::NoCredit)
            );
        }
        inject(&net, conn, cfheaders(1));
        assert_eq!(answered(headers.recv().await).id, id);
        net.request_answered(id);
        assert!(headers.request(2, get_cfheaders(2), Priority::CfHeaders).is_ok());
    }

    #[tokio::test]
    async fn a_connection_is_open_from_connect_until_its_reader_ends() {
        let net = broker().await;
        let id = conn(1, 3);
        let peer = PeerRef::legacy(id, &net.state.bans);
        let (_probe, far) = ConnectedPeer::for_test_reading(id, net.state.clone()).await;
        assert!(net.connection_open(&peer));
        assert_eq!(net.connected_count().await, 0);
        drop(far);
        time::timeout(Duration::from_secs(10), async {
            while net.connection_open(&peer) {
                task::yield_now().await;
            }
        })
        .await
        .expect("pump processed reader departure");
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
                NetworkEvent::SubscriberStalled {
                    ..
                } => panic!("a stall in a departure: {received:?}"),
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

    /// S4b-1a r2 nit 3: a peer that keeps back a capped range's stop filter owes no moved
    /// range, so it is never left out of new work with no blame. Its send times out instead,
    /// which kicks it.
    #[tokio::test(start_paused = true)]
    async fn a_peer_keeping_back_a_capped_stop_filter_is_never_excluded() {
        let net = broker().await;
        let a = conn(1, 0);
        let handles = joined_for_test(&net, &[a]).await;
        let cap = SubCap::for_kind(MessageType::CFilter);
        let sub = net.subscribe_capped(&[MessageType::CFilter], cap).await;
        let NetworkMessage::GetCFilters(range) = filter_range(0, 2) else {
            unreachable!()
        };
        sub.request_filters(range, 2).expect("free");
        until(Duration::ZERO, || handles[0].in_flight_bytes() > 0).await;
        inject(&net, a, cfilter(1));
        net.state.broker.requeue_peer(a).await;
        time::advance(TIMEOUT_CHECK).await;
        settle().await;
        assert!(net.state.broker.owing_moved_filters().is_empty(), "A owes a moved range");
        assert!(!net.state.wait_overdue.lock().contains(&a), "A is left out with no blame");
        until(TIMEOUT_CHECK, || handles[0].is_closed()).await;
        assert!(net.state.bans.banned().await.contains(&a.addr()), "A was not kicked");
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
        let in_flight = || handles.iter().map(|h| h.in_flight_bytes()).sum::<u64>();
        let before = in_flight();

        for _ in 0..=REQUEST_TIMEOUT.as_secs() + 1 {
            time::advance(TIMEOUT_CHECK).await;
            settle().await;
        }
        assert!(in_flight() > before, "R3 expired and its free retry went out");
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

    #[tokio::test]
    async fn bad_coinbase_proof_uses_the_reported_connections_exemption() {
        let manual = routable(2);
        for (addr, configured, exempt) in [
            (manual, vec![manual], true),
            (test_socket_address(1), vec![], true),
            (routable(1), vec![], false),
        ] {
            let (net, handles) = connections_at(&configured, addr, 2).await;
            let peer = PeerRef::legacy(PeerId::for_test(addr, 0), &net.state.bans);
            let reject = MnReject::CbTxProof(CbTxProofError::RootMismatch);
            report_mn_misbehaviour(
                &net,
                &peer,
                MnMisbehaviour::Payload(Misbehaviour::InvalidMnListDiff, &reject),
            )
            .await;
            time::timeout(Duration::from_secs(5), async {
                while !handles[0].is_closed() {
                    task::yield_now().await;
                }
            })
            .await
            .unwrap();
            assert_eq!(handles[1].is_closed(), !exempt);
            assert_eq!(net.state.bans.banned().await.contains(&addr), !exempt);
        }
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

    /// A report runs on the network's runtime after its caller returns, even from a thread
    /// outside any runtime, and none runs once the network has shut down.
    #[tokio::test]
    async fn misbehaviour_reports_run_on_the_networks_runtime_until_shutdown() {
        let addr = routable(8);
        let (net, handles) = connections_at(&[], addr, 1).await;
        let report = PeerRef::legacy(PeerId::for_test(addr, 0), &net.state.bans);
        let caller = std::thread::scope(|s| {
            s.spawn(|| net.misbehaving(&report, Misbehaviour::InvalidBlock)).join()
        });
        assert!(caller.is_ok(), "a report outside the runtime panicked");
        time::timeout(Duration::from_secs(5), async {
            while !handles[0].is_closed() {
                task::yield_now().await;
            }
        })
        .await
        .expect("the report never ran");

        let (net, handles) = connections_at(&[], addr, 1).await;
        net.shutdown.cancel();
        net.misbehaving(&report, Misbehaviour::InvalidBlock);
        for _ in 0..10 {
            task::yield_now().await;
        }
        assert!(!handles[0].is_closed(), "a report ran after the shutdown");
        assert!(net.state.bans.banned().await.is_empty());
    }

    /// DEC-2601: a filter report kicks only its connection, for ten minutes, and leaves a manual
    /// or local peer connected and unbanned.
    #[tokio::test(start_paused = true)]
    async fn filter_reports_kick_only_their_connection() {
        let manual = routable(6);
        for why in [Misbehaviour::InvalidCfilter, Misbehaviour::InvalidCfHeaders] {
            for (addr, configured, exempt) in [
                (routable(7), vec![], false),
                (manual, vec![manual], true),
                (test_socket_address(6), vec![], true),
            ] {
                let (net, handles) = connections_at(&configured, addr, 2).await;
                let peer = PeerRef::legacy(PeerId::for_test(addr, 0), &net.state.bans);
                net.state.misbehaving(&peer, why).await;
                assert_eq!(handles[0].is_closed(), !exempt, "{why:?} at {addr}");
                assert!(!handles[1].is_closed(), "{why:?} closed another connection");
                assert_eq!(net.state.bans.banned().await.contains(&addr), !exempt);
                time::advance(Duration::from_secs(10 * 60 + 1)).await;
                assert!(net.state.bans.banned().await.is_empty(), "{why:?} banned past a kick");
            }
        }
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
                assert!(
                    peer.addr().ip().is_unspecified() && peer.addr().port() == 0,
                    "local sentinel address"
                );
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

    fn get_cfheaders(n: u32) -> NetworkMessage {
        NetworkMessage::GetCFHeaders(GetCFHeaders {
            filter_type: 0,
            start_height: n,
            stop_hash: BlockHash::dummy(n),
        })
    }

    fn cfheaders(n: u32) -> NetworkMessage {
        NetworkMessage::CFHeaders(CFHeaders {
            filter_type: 0,
            stop_hash: BlockHash::dummy(n),
            previous_filter_header: FilterHeader::all_zeros(),
            filter_hashes: Vec::new(),
        })
    }

    /// Runs the spawned tasks, advancing the paused clock by `step` between rounds, until
    /// `done` holds.
    async fn until(step: Duration, mut done: impl FnMut() -> bool) {
        for _ in 0..64 {
            settle().await;
            if done() {
                return;
            }
            time::advance(step).await;
        }
        panic!("the condition never held");
    }

    /// Injects another `Disconnected` for `peer` and returns once the pump has taken it.
    async fn disconnect_again(net: &PeerNetworkManager, peer: PeerId) {
        net.state.inbound.inject(PeerEvent::Disconnected(peer));
        assert!(net.state.inbound.has_queue(peer));
        until(Duration::ZERO, || !net.state.inbound.has_queue(peer)).await;
        settle().await;
    }

    async fn capped(net: &PeerNetworkManager, requests: usize) -> Subscription {
        let cap = SubCap {
            requests: NonZeroUsize::new(requests).expect("nonzero"),
            ..SubCap::for_kind(MessageType::CfHeaders)
        };
        net.subscribe_capped(&[MessageType::CfHeaders], cap).await
    }

    async fn close(net: &PeerNetworkManager, id: PeerId) {
        net.state.connected.read().await.iter().find(|p| p.id() == id).expect("joined").close();
    }

    fn answered(item: Option<CappedInbound>) -> Tag {
        match item {
            Some(CappedInbound::Message {
                request: Some(tag),
                ..
            }) => tag,
            other => panic!("expected a tagged reply, got {other:?}"),
        }
    }

    /// A capped request is routed and charged, its reply settles the charge and reaches the
    /// subscription tagged, and `request_answered` retires it.
    #[tokio::test(start_paused = true)]
    async fn capped_request_routes_settles_and_answers() {
        let net = broker().await;
        let a = conn(1, 0);
        let handles = joined_for_test(&net, &[a]).await;
        let mut sub = capped(&net, 4).await;
        let id = sub.request(1, get_cfheaders(1), Priority::CfHeaders).expect("a credit is free");
        until(Duration::ZERO, || handles[0].in_flight_bytes() > 0).await;

        net.state.inbound.inject(PeerEvent::Message(a, cfheaders(1).into()));
        let tag = answered(sub.recv().await);
        assert_eq!((tag.id, tag.last), (id, true));
        assert_eq!(handles[0].in_flight_bytes(), 0, "the reply settles its charge");
        assert_eq!(net.state.ledger.len(), 1, "kept until it is answered");
        net.request_answered(id);
        assert!(net.state.ledger.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn disconnected_peer_releases_capped_charge_once() {
        let net = broker().await;
        let a = conn(1, 0);
        let handles = joined_for_test(&net, &[a]).await;
        let mut sub = capped(&net, 1).await;
        let peer = PeerRef::legacy(a, &net.state.bans);
        let id = sub.request_on(&peer, 1, get_cfheaders(1), Priority::CfHeaders).unwrap();
        until(Duration::ZERO, || handles[0].in_flight_bytes() > 0).await;
        net.state.inbound.inject(PeerEvent::Disconnected(a));
        assert!(matches!(sub.recv().await, Some(CappedInbound::RequestFailed(f, _))
            if f.id == id && f.last == FailReason::Disconnected));
        assert_eq!(handles[0].in_flight_bytes(), 0, "departed peer kept its charge");
        assert_eq!(handles[0].settled_replies(), 1);
        disconnect_again(&net, a).await;
        assert_eq!(handles[0].settled_replies(), 1, "charge released twice");
    }

    /// Review r2's minor 1. A, the sole connection, closes from the remote side with an
    /// unpinned capped request on the wire. The router runs while the pump is between the
    /// departure's removal and its ledger step: the request is never sent to A again, A's
    /// address is neither banned nor backed off, and its charge is released once.
    #[tokio::test(start_paused = true)]
    async fn departed_connection_work_is_not_routed_back_to_it() {
        let net = broker().await;
        let a = conn(1, 0);
        let handles = joined_for_test(&net, &[a]).await;
        let sub = capped(&net, 1).await;
        sub.request(1, get_cfheaders(1), Priority::CfHeaders).expect("free");
        until(Duration::ZERO, || handles[0].in_flight_bytes() > 0).await;
        let window = net.state.departing.lock().await;
        net.state.inbound.inject(PeerEvent::Disconnected(a));
        for _ in 0..4 {
            net.state.broker.wake();
            settle().await;
        }
        drop(window);
        until(Duration::ZERO, || handles[0].settled_replies() == 1).await;
        for _ in 0..3 {
            net.state.broker.wake();
            time::advance(REQUEST_TIMEOUT).await;
            settle().await;
        }
        assert_eq!(handles[0].in_flight_bytes(), 0, "the request was routed back to A");
        assert_eq!(handles[0].settled_replies(), 1, "the charge was not released once");
        assert!(net.state.bans.banned().await.is_empty(), "A was backed off");
        assert_eq!(net.state.ledger.len(), 1, "the request waits for another peer");
    }

    /// Review r1's nit 4. The router snapshots the peers with A, then the pump removes A
    /// and resolves its slots before `route_ledger` runs on that snapshot: A, closed only
    /// from the remote side, is not routed the requeued request.
    #[tokio::test(start_paused = true)]
    async fn stale_router_snapshot_routes_nothing_to_a_departed_connection() {
        let net = broker().await;
        let a = conn(1, 0);
        let handles = joined_for_test(&net, &[a]).await;
        let sub = capped(&net, 1).await;
        sub.request(1, get_cfheaders(1), Priority::CfHeaders).expect("free");
        until(Duration::ZERO, || handles[0].in_flight_bytes() > 0).await;
        let (reached_tx, reached) = tokio::sync::oneshot::channel();
        let (resume, resume_rx) = tokio::sync::oneshot::channel();
        *net.state.before_route_ledger.lock() = Some((reached_tx, resume_rx));
        net.state.broker.wake();
        reached.await.expect("the router took its snapshot");
        net.state.inbound.inject(PeerEvent::Disconnected(a));
        until(Duration::ZERO, || handles[0].settled_replies() == 1).await;
        assert_eq!(net.connected_count().await, 0);
        assert!(!handles[0].is_closed(), "A left from the remote side");
        resume.send(()).expect("the router waits");
        for _ in 0..3 {
            net.state.broker.wake();
            settle().await;
        }
        assert_eq!(handles[0].in_flight_bytes(), 0, "the stale snapshot routed A the request");
        assert_eq!(handles[0].settled_replies(), 1);
        assert_eq!(net.state.ledger.len(), 1, "the request waits for another peer");
    }

    #[tokio::test(start_paused = true)]
    async fn kicked_peer_releases_capped_charge_once() {
        let net = broker().await;
        let a = conn(1, 0);
        let handles = joined_for_test(&net, &[a]).await;
        let mut sub = capped(&net, 1).await;
        net.state.broker.mark_on_wire(&get_cfilters(0), a).await;
        time::advance(REQUEST_TIMEOUT / 2).await;
        let id = sub.request(1, get_cfheaders(1), Priority::CfHeaders).unwrap();
        until(Duration::ZERO, || handles[0].in_flight_bytes() > 0).await;
        until(TIMEOUT_CHECK, || handles[0].is_closed()).await;
        assert_eq!(net.connected_count().await, 0);
        assert!(handles[0].in_flight_bytes() > 0, "fresh request is still on wire");
        net.state.inbound.inject(PeerEvent::Message(a, cfheaders(1).into()));
        assert_eq!(answered(sub.recv().await).id, id);
        assert_eq!(handles[0].in_flight_bytes(), 0, "late reply lost its charge owner");
        disconnect_again(&net, a).await;
        assert_eq!(handles[0].settled_replies(), 1, "charge released twice");
    }

    #[tokio::test(start_paused = true)]
    async fn stop_releases_capped_requests_and_charges() {
        let net = broker().await;
        let a = conn(1, 0);
        let handles = joined_for_test(&net, &[a]).await;
        let mut sub = capped(&net, 2).await;
        let mut invs = capped_one_inv(&net).await;
        sub.request(1, get_cfheaders(1), Priority::CfHeaders).expect("free");
        until(Duration::ZERO, || handles[0].in_flight_bytes() > 0).await;
        let one = handles[0].in_flight_bytes();
        for n in [1, 2] {
            inject(&net, a, inv(n));
        }
        settle().await;
        assert_eq!(net.state.ledger.deadline_horizon(a), Horizon::Blocked, "A not parked");
        sub.request(2, get_cfheaders(2), Priority::CfHeaders).expect("second request queued");
        assert_eq!(
            sub.request(3, get_cfheaders(3), Priority::CfHeaders),
            Err(RequestError::NoCredit)
        );
        net.state.broker.wake();
        settle().await;
        assert_eq!(handles[0].in_flight_bytes(), one, "request 2 left the queue before stop");
        assert_eq!((handles[0].settled_replies(), net.state.ledger.len()), (0, 2));
        net.stop().await;
        assert!(net.state.ledger.is_empty());
        assert_eq!(handles[0].in_flight_bytes(), 0);
        assert!(matches!(sub.recv().now_or_never(), Some(Some(CappedInbound::CreditAvailable))));
        assert_eq!(message(invs.recv().now_or_never()), inv(1));
        assert!(net.state.hub.resumed().is_empty(), "the hub resumes a stopped connection");
        assert_eq!(message(invs.recv().now_or_never()), inv(2), "the parked delivery is lost");
        net.start().await;
        let fresh = joined_for_test(&net, &[conn(2, 0)]).await;
        settle().await;
        assert_eq!(fresh[0].in_flight_bytes(), 0, "stale requests reached a new peer");
        for n in [3, 4] {
            sub.request(n, get_cfheaders(n), Priority::CfHeaders).expect("both credits returned");
        }
    }

    /// M22 end to end: a request past the credits is refused, `CreditAvailable` follows the
    /// answered one, and the retry is admitted and sent.
    #[tokio::test(start_paused = true)]
    async fn credit_exhaustion_defers_until_credit_available() {
        let net = broker().await;
        let a = conn(1, 0);
        let handles = joined_for_test(&net, &[a]).await;
        let mut sub = capped(&net, 1).await;
        let first = sub.request(1, get_cfheaders(1), Priority::CfHeaders).expect("free");
        let refused = sub.request(2, get_cfheaders(2), Priority::CfHeaders);
        assert_eq!(refused, Err(RequestError::NoCredit));
        until(Duration::ZERO, || handles[0].in_flight_bytes() > 0).await;

        net.state.inbound.inject(PeerEvent::Message(a, cfheaders(1).into()));
        assert_eq!(answered(sub.recv().await).id, first);
        net.request_answered(first);
        assert!(matches!(sub.recv().await, Some(CappedInbound::CreditAvailable)));
        sub.request(2, get_cfheaders(2), Priority::CfHeaders).expect("the retry is admitted");
        until(Duration::ZERO, || handles[0].in_flight_bytes() > 0).await;
        assert_eq!(net.state.ledger.len(), 1);
    }

    /// O8: a request on a closed connection fails there once and never goes to the idler peer.
    #[tokio::test(start_paused = true)]
    async fn request_on_never_moves() {
        let net = broker().await;
        let (a, b) = (conn(1, 0), conn(2, 0));
        let handles = joined_for_test(&net, &[a, b]).await;
        handles[0].send(&NetworkMessage::GetData(vec![block(9)])).await.expect("sent");
        let cap = SubCap::for_kind(MessageType::Headers);
        let mut headers = net.subscribe_capped(&[MessageType::Headers], cap).await;
        let later = BlockHash::dummy(2);
        let ask = dashcore::network::message_blockdata::GetHeadersMessage::new(
            vec![BlockHash::dummy(1), later],
            BlockHash::all_zeros(),
        );
        let on_a = PeerRef::legacy(a, &net.state.bans);
        let id = headers
            .request_on(&on_a, 1, NetworkMessage::GetHeaders(ask), Priority::Headers)
            .unwrap();
        until(Duration::ZERO, || {
            net.state.ledger.deadline_horizon(a) != crate::network::ledger::Horizon::None
        })
        .await;
        let reply = NetworkMessage::Headers(dashcore::block::Header::dummy_chain(1, later));
        for (peer, expected) in [(b, None), (a, Some(id))] {
            inject(&net, peer, reply.clone());
            let item = headers.recv().await;
            assert!(
                matches!(item, Some(CappedInbound::Message { request, .. }) if request.as_ref().map(|tag| tag.id) == expected)
            );
        }
        net.request_answered(id);
        close(&net, a).await;
        let mut sub = capped(&net, 4).await;
        let on_a = PeerRef::legacy(a, &net.state.bans);
        let id = sub.request_on(&on_a, 1, get_cfheaders(1), Priority::CfHeaders).expect("free");
        for _ in 0..3 {
            settle().await;
            time::advance(STALL_CHECK).await;
        }
        assert_eq!(handles[1].in_flight_bytes(), 0, "the pinned request moved to B");

        let failure = match sub.recv().now_or_never() {
            Some(Some(CappedInbound::RequestFailed(failure, _))) => failure,
            other => panic!("expected the request's failure, got {other:?}"),
        };
        assert_eq!((failure.id, failure.sends, failure.last), (id, 1, FailReason::Disconnected));
        assert!(net.state.ledger.is_empty());
    }

    /// O13: a reservation on a connection that closed before its write is withdrawn at once,
    /// so the request goes to the next peer instead of waiting on a send that never happens.
    #[tokio::test(start_paused = true)]
    async fn every_reservation_is_attached_or_unreserved() {
        let net = broker().await;
        let (a, b) = (conn(1, 0), conn(2, 0));
        let handles = joined_for_test(&net, &[a, b]).await;
        handles[1].send(&NetworkMessage::GetData(vec![block(9)])).await.expect("sent");
        let b_before = handles[1].in_flight_bytes();
        close(&net, a).await;
        let sub = capped(&net, 4).await;
        sub.request(1, get_cfheaders(1), Priority::CfHeaders).expect("free");

        let mut rounds = 0;
        until(STALL_CHECK, || {
            rounds += 1;
            handles[1].in_flight_bytes() > b_before || rounds > 4
        })
        .await;
        assert!(handles[1].in_flight_bytes() > b_before, "the closed peer's reservation stuck");
        assert_eq!(handles[0].in_flight_bytes(), 0, "a closed peer was charged");
    }

    /// The M25 legacy twin: a write that fails releases exactly its own charges, leaving the
    /// other request on the connection charged until its reply settles it.
    #[tokio::test(start_paused = true)]
    async fn charges_exact_with_other_request_charged() {
        let net = broker().await;
        let a = conn(1, 0);
        let handles = joined_for_test(&net, &[a]).await;
        let mut sub = capped(&net, 4).await;
        let other = sub.request(2, get_cfheaders(2), Priority::CfHeaders).expect("free");
        until(Duration::ZERO, || handles[0].in_flight_bytes() > 0).await;
        let before = handles[0].in_flight_bytes();

        let held = handles[0].hold_writes().await;
        let on_a = PeerRef::legacy(a, &net.state.bans);
        let id = sub.request_on(&on_a, 1, get_cfheaders(1), Priority::CfHeaders).expect("free");
        until(Duration::ZERO, || handles[0].in_flight_bytes() > before).await;
        let mut stalled = 0;
        until(TIMEOUT_CHECK, || {
            stalled += 1;
            stalled > 6
        })
        .await;
        assert_eq!(handles[0].in_flight_bytes(), before, "the failed write kept its charges");
        drop(held);

        let failure = match sub.recv().now_or_never() {
            Some(Some(CappedInbound::RequestFailed(failure, _))) => failure,
            other => panic!("expected the request's failure, got {other:?}"),
        };
        assert_eq!((failure.id, failure.last), (id, FailReason::WriteFailed));
        net.state.inbound.inject(PeerEvent::Message(a, cfheaders(2).into()));
        assert_eq!(answered(sub.recv().await).id, other);
        assert_eq!(handles[0].in_flight_bytes(), 0);
    }

    /// Neither path puts a key the other holds in flight: the old sends refuse a capped
    /// request's key, and the ledger withdraws a send of a key the broker carries until the
    /// broker releases it.
    #[tokio::test(start_paused = true)]
    async fn request_paths_never_share_a_key_in_flight() {
        let net = broker().await;
        let a = conn(1, 0);
        let handles = joined_for_test(&net, &[a]).await;
        let sub = capped(&net, 4).await;
        sub.request(1, get_cfheaders(1), Priority::CfHeaders).expect("free");
        until(Duration::ZERO, || handles[0].in_flight_bytes() > 0).await;
        let capped_only = handles[0].in_flight_bytes();
        assert!(!net.send_to(a.addr(), get_cfheaders(1)).await, "send_to took a capped key");
        assert!(net.broadcast(get_cfheaders(1)).await.is_err(), "broadcast took a capped key");
        net.enqueue(1, get_cfheaders(1)).await;
        let held = RequestKey::CfHeaders(BlockHash::dummy(1));
        assert_eq!(net.state.broker.state_of(&held).await, None, "the broker took a capped key");
        settle().await;
        assert_eq!(handles[0].in_flight_bytes(), capped_only);

        let carried = RequestKey::CfHeaders(BlockHash::dummy(2));
        net.enqueue(2, get_cfheaders(2)).await;
        until(Duration::ZERO, || handles[0].in_flight_bytes() > capped_only).await;
        assert_eq!(net.state.broker.carrier_of(&carried).await, Some(a));
        let both = handles[0].in_flight_bytes();
        sub.request(2, get_cfheaders(2), Priority::CfHeaders).expect("admitted");
        for _ in 0..3 {
            net.state.broker.wake();
            settle().await;
        }
        assert_eq!(handles[0].in_flight_bytes(), both, "the ledger sent a key the broker carries");
        net.release_request(carried).await;
        until(Duration::ZERO, || handles[0].in_flight_bytes() > both).await;
    }

    fn inv(n: u32) -> NetworkMessage {
        NetworkMessage::Inv(vec![block(n)])
    }

    fn inject(net: &PeerNetworkManager, from: PeerId, msg: NetworkMessage) {
        net.state.inbound.inject(PeerEvent::Message(from, msg.into()));
    }

    /// The monitor reports a subscriber that stopped taking its kinds once per stall, and
    /// again only after it drained and stalled anew.
    #[tokio::test(start_paused = true)]
    async fn subscriber_stalled_is_emitted_once_per_stall() {
        let net = broker().await;
        let a = conn(1, 0);
        let _handles = joined_for_test(&net, &[a]).await;
        let cap = SubCap {
            msgs: NonZeroUsize::MIN,
            ..SubCap::for_kind(MessageType::Inv)
        };
        let mut sub = net.subscribe_capped(&[MessageType::Inv], cap).await;
        let mut events = net.events();
        let mut stalls = || {
            let mut kinds = Vec::new();
            while let Ok(event) = events.try_recv() {
                if let NetworkEvent::SubscriberStalled {
                    kinds: stalled,
                } = event
                {
                    kinds.push(stalled);
                }
            }
            kinds
        };
        for round in 0..2 {
            inject(&net, a, inv(2 * round));
            inject(&net, a, inv(2 * round + 1));
            settle().await;
            time::advance(Duration::from_secs(9)).await;
            settle().await;
            assert!(stalls().is_empty(), "reported before the stall lasted");
            time::advance(Duration::from_secs(2)).await;
            settle().await;
            assert_eq!(stalls(), [vec![MessageType::Inv]], "round {round}");
            time::advance(Duration::from_secs(30)).await;
            settle().await;
            assert!(stalls().is_empty(), "one stall reported twice");
            for _ in 0..2 {
                time::timeout(Duration::from_secs(5), sub.recv()).await.unwrap().unwrap();
            }
        }
    }

    /// Delivers a message of `HUB_BYTES` to `subscriber`'s queue, which uses up the budget.
    async fn fill_hub(net: &PeerNetworkManager, from: PeerId) -> Subscription {
        let cap = SubCap::for_kind(MessageType::Inv);
        let subscriber = net.subscribe_capped(&[MessageType::Inv], cap).await;
        let mut inventory = Vec::with_capacity(HUB_BYTES.div_ceil(size_of::<Inventory>()));
        inventory.push(block(100));
        let full = InboundMessage::from(NetworkMessage::Inv(inventory));
        net.state.inbound.inject(PeerEvent::Message(from, full));
        settle().await;
        assert!(!net.state.hub.may_poll());
        subscriber
    }

    /// A subscriber holding one message, whose queue the next one parks behind.
    async fn capped_one_inv(net: &PeerNetworkManager) -> Subscription {
        let one = SubCap {
            msgs: NonZeroUsize::MIN,
            ..SubCap::for_kind(MessageType::Inv)
        };
        net.subscribe_capped(&[MessageType::Inv], one).await
    }

    fn message(item: Option<Option<CappedInbound>>) -> NetworkMessage {
        match item {
            Some(Some(CappedInbound::Message {
                msg,
                ..
            })) => (*msg).clone().into_inner(),
            other => panic!("expected a message, got {other:?}"),
        }
    }

    /// One full subscriber parks only the connection its message came from: the inbox takes
    /// nothing more from it and the ledger blocks it, while another connection's messages
    /// still reach their subscribers. Reading resumes it.
    #[tokio::test(start_paused = true)]
    async fn one_full_subscriber_parks_only_its_connection() {
        let net = broker().await;
        let (a, b) = (conn(1, 1), conn(2, 2));
        joined_for_test(&net, &[a, b]).await;
        let mut invs = capped_one_inv(&net).await;
        let mut headers = capped(&net, 1).await;
        let mut old = net.subscribe(&[MessageType::Inv, MessageType::CfHeaders]).await;
        for n in 1..=3 {
            inject(&net, a, inv(n));
        }
        settle().await;
        inject(&net, b, cfheaders(7));
        settle().await;

        assert_eq!(message(headers.recv().now_or_never()), cfheaders(7), "B's message held back");
        let mut seen = Vec::new();
        while let Ok((_, msg)) = old.try_recv() {
            seen.push((*msg).clone().into_inner());
        }
        assert_eq!(seen, [inv(1), inv(2), cfheaders(7)], "A's third message was taken");
        assert_eq!(net.state.ledger.deadline_horizon(a), Horizon::Blocked);
        assert_ne!(net.state.ledger.deadline_horizon(b), Horizon::Blocked);

        for n in 1..=3 {
            assert_eq!(message(invs.recv().now_or_never()), inv(n));
            settle().await;
        }
        assert_eq!((*old.recv().await.expect("subscribed").1).clone().into_inner(), inv(3));
        assert_ne!(net.state.ledger.deadline_horizon(a), Horizon::Blocked, "A stayed parked");
    }

    /// Review r2's minor 2. The pump waits on a used-up hub budget across `stop` and `start`:
    /// the new peer B is sent no capped request while every connection is blocked, so it is
    /// not timed out, kicked or backed off; once the subscriber reads, B gets and answers it.
    #[tokio::test(start_paused = true)]
    async fn stop_keeps_the_budget_block_while_the_pump_waits() {
        let net = broker().await;
        let a = conn(1, 0);
        joined_for_test(&net, &[a]).await;
        let mut invs = fill_hub(&net, a).await;
        inject(&net, a, inv(2));
        settle().await;
        net.stop().await;
        net.start().await;
        let b = conn(2, 2);
        let fresh = joined_for_test(&net, &[b]).await;
        let mut headers = capped(&net, 1).await;
        let id = headers.request(1, get_cfheaders(1), Priority::CfHeaders).expect("free");
        for _ in 0..3 {
            time::advance(REQUEST_TIMEOUT).await;
            settle().await;
        }
        assert_eq!(net.connected_count().await, 1, "B was kicked while the pump waited");
        assert!(net.state.bans.banned().await.is_empty(), "B was backed off");
        assert_eq!(fresh[0].in_flight_bytes(), 0, "B was sent work while every connection waited");

        assert_eq!(message(invs.recv().now_or_never()), inv(100));
        until(Duration::ZERO, || fresh[0].in_flight_bytes() > 0).await;
        inject(&net, b, cfheaders(1));
        settle().await;
        assert_eq!(answered(headers.recv().now_or_never().flatten()).id, id);
        assert_eq!(message(invs.recv().now_or_never()), inv(2));
    }

    /// The M24 legacy twin: while the hub's budget is used up the pump takes nothing from any
    /// connection and offers nothing more, nothing expires and nobody is blamed, however long
    /// it lasts. Once space returns, the sent request's deadline has moved past the wait.
    #[tokio::test(start_paused = true)]
    async fn budget_blocked_not_scanned() {
        let net = broker().await;
        let (a, b) = (conn(1, 1), conn(2, 2));
        let handles = joined_for_test(&net, &[a, b]).await;
        let headers = capped(&net, 1).await;
        headers.request(1, get_cfheaders(1), Priority::CfHeaders).expect("free");
        until(Duration::ZERO, || handles.iter().any(|h| h.in_flight_bytes() > 0)).await;
        let carrier = handles.iter().find(|h| h.in_flight_bytes() > 0).expect("sent").id();
        let mut invs = fill_hub(&net, a).await;
        let mut old = net.subscribe(&[MessageType::Inv]).await;
        while old.try_recv().is_ok() {}
        inject(&net, a, inv(2));
        inject(&net, b, inv(3));
        settle().await;
        let offers = net.state.hub_offers.load(Ordering::Relaxed);
        for _ in 0..60 {
            time::advance(Duration::from_secs(60)).await;
            settle().await;
        }
        assert_eq!(net.connected_count().await, 2, "a peer was kicked while the pump waited");
        assert!(net.state.bans.banned().await.is_empty());
        assert_eq!(net.state.hub_offers.load(Ordering::Relaxed), offers, "the pump kept offering");
        assert!(old.try_recv().is_err(), "a message was taken past the used-up budget");
        assert_eq!(net.state.ledger.deadline_horizon(carrier), Horizon::Blocked);

        assert_eq!(message(invs.recv().now_or_never()), inv(100));
        settle().await;
        let Horizon::At(deadline) = net.state.ledger.deadline_horizon(carrier) else {
            panic!("the carrier is still blocked or its request ended");
        };
        assert!(deadline > TokioClock.steady(), "the deadline did not move past the wait");
    }

    /// The M24 legacy twin: a cancelled request's orphan on a connection parked for an hour
    /// neither expires nor gets its peer kicked, and absorbs the late reply after the park.
    #[tokio::test(start_paused = true)]
    async fn cancel_orphan_across_long_park() {
        let net = broker().await;
        let a = conn(1, 0);
        let handles = joined_for_test(&net, &[a]).await;
        let mut headers = capped(&net, 1).await;
        let id = headers.request(1, get_cfheaders(1), Priority::CfHeaders).expect("free");
        until(Duration::ZERO, || handles[0].in_flight_bytes() > 0).await;
        net.cancel(id);
        assert!(net.state.ledger.is_empty());
        let mut invs = capped_one_inv(&net).await;
        inject(&net, a, inv(1));
        inject(&net, a, inv(2));
        settle().await;
        for _ in 0..60 {
            time::advance(Duration::from_secs(60)).await;
            settle().await;
        }
        assert_eq!(net.connected_count().await, 1, "kicked while parked");
        assert!(!handles[0].is_closed());
        assert!(net.state.bans.banned().await.is_empty());

        for n in 1..=2 {
            assert_eq!(message(invs.recv().now_or_never()), inv(n));
            settle().await;
        }
        inject(&net, a, cfheaders(1));
        settle().await;
        assert!(matches!(
            headers.recv().now_or_never(),
            Some(Some(CappedInbound::Message {
                request: None,
                ..
            }))
        ));
        assert_eq!(handles[0].in_flight_bytes(), 0, "the orphan did not absorb its reply");
        for _ in 0..3 {
            time::advance(REQUEST_TIMEOUT).await;
            settle().await;
        }
        assert_eq!(net.connected_count().await, 1);
        assert!(net.state.bans.banned().await.is_empty());
    }

    /// Queues more than a full queue's worth from `peer` behind the held pump and spawns its
    /// reader's next push, returning once that reader waits.
    async fn reader_waiting(net: &PeerNetworkManager, peer: PeerId) -> JoinHandle<bool> {
        let (state, open) = (net.state.clone(), CancellationToken::new());
        let ping = |n| InboundMessage::from(NetworkMessage::Ping(n));
        assert!(!state.inbound.push(peer, ping(0), RECV_FLOOD_SIZE + 1, &open).await);
        let waiter = {
            let state = state.clone();
            tokio::spawn(async move { state.inbound.push(peer, ping(1), 1, &open).await })
        };
        state.inbound.until(|inbox| inbox.waiting(peer)).await;
        waiter
    }

    /// DEC-2230's minor-2 input: a peer that answers nothing while its reader waits briefly
    /// once a second is still timed out and blamed. Each wait moves its send's deadline only
    /// by the wait's own length, long before the ceiling.
    #[tokio::test(start_paused = true)]
    async fn silent_peer_with_waiting_reader_still_times_out_past_the_ceiling() {
        let net = broker().await;
        let a = conn(1, 1);
        let handles = joined_for_test(&net, &[a]).await;
        let headers = capped(&net, 1).await;
        headers.request(1, get_cfheaders(1), Priority::CfHeaders).expect("free");
        until(Duration::ZERO, || handles[0].in_flight_bytes() > 0).await;
        for _ in 0..wait_ceiling(1).as_secs() {
            if handles[0].is_closed() {
                break;
            }
            let held = net.state.inbound.hold().await;
            let waiter = reader_waiting(&net, a).await;
            time::advance(Duration::from_millis(100)).await;
            drop(held);
            assert!(waiter.await.expect("reader task"), "the reader did not wait");
            settle().await;
            time::advance(Duration::from_millis(900)).await;
            settle().await;
        }
        assert!(handles[0].is_closed(), "the silent peer escaped its answer timeout");
        assert_eq!(net.state.bans.banned().await, HashSet::from([a.addr()]));
    }

    /// Capped requests R0 and R are on A, whose reader then waits behind the held pump for
    /// `ticks` monitor ticks beside idle B. The ledger settles R0's reply before tick
    /// `settle_at`. Returns, after each tick, whether work moved to B. A stays connected,
    /// open and unbanned throughout (Q1).
    async fn ledger_moves_while_waiting(ticks: u64, settle_at: Option<u64>) -> Vec<bool> {
        let net = broker().await;
        let (a, b) = (conn(1, 1), conn(2, 2));
        let handles = joined_for_test(&net, &[a]).await;
        let sub = capped(&net, 2).await;
        for n in [0, 1] {
            sub.request(n, get_cfheaders(n), Priority::CfHeaders).expect("free");
        }
        let both = 2 * net.state.costs.cost(&get_cfheaders(0));
        until(Duration::ZERO, || handles[0].in_flight_bytes() == both).await;
        let others = joined_for_test(&net, &[b]).await;
        let held = net.state.inbound.hold().await;
        let waiter = reader_waiting(&net, a).await;
        let mut moved = Vec::new();
        for tick in 1..=ticks {
            if settle_at == Some(tick) {
                assert!(net.state.ledger.response(a, &cfheaders(0)).is_some());
            }
            time::advance(TIMEOUT_CHECK).await;
            settle().await;
            moved.push(others[0].in_flight_bytes() > 0);
        }
        assert!(net.state.inbound.waiting(a));
        assert_eq!(net.connected_count().await, 2, "a peer was kicked");
        assert!(!handles[0].is_closed());
        assert!(net.state.bans.banned().await.is_empty());
        drop(held);
        waiter.await.expect("reader task");
        moved
    }

    /// BL-1070's ledger form: up to the ceiling a waiting reader keeps its connection's
    /// requests; past it they end `Timeout` with no culprit and go to B, and A stays.
    #[tokio::test(start_paused = true)]
    async fn ledger_inbox_block_ceiling_moves_the_request() {
        let ceiling = wait_ceiling(1).as_secs();
        let moved = ledger_moves_while_waiting(ceiling + 1 + STALL_CHECK.as_secs(), None).await;
        assert!(!moved[..ceiling as usize].iter().any(|m| *m), "moved before the ceiling");
        assert_eq!(moved.last(), Some(&true), "kept past the ceiling");
    }

    /// A reply the ledger settles restarts the ceiling: the request stays until a full
    /// ceiling has passed since it.
    #[tokio::test(start_paused = true)]
    async fn ledger_inbox_block_ceiling_settled_reply_keeps_the_request() {
        let ceiling = wait_ceiling(1).as_secs();
        let settle_at = ceiling - 20;
        let ticks = settle_at + ceiling + STALL_CHECK.as_secs();
        let moved = ledger_moves_while_waiting(ticks, Some(settle_at)).await;
        let kept = (settle_at + ceiling - 1) as usize;
        assert!(!moved[..kept].iter().any(|m| *m), "the reply did not restart the ceiling");
        assert_eq!(moved.last(), Some(&true));
    }

    /// The single ledger entry point for `notfound`: one naming the capped request's block
    /// settles its record once through the `LedgerThen` arm, and one naming a transaction
    /// settles one of its two untracked records.
    #[tokio::test(start_paused = true)]
    async fn one_notfound_settles_once_through_the_ledger_arm() {
        let net = broker().await;
        let a = conn(1, 1);
        let handles = joined_for_test(&net, &[a]).await;
        let cap = SubCap::for_kind(MessageType::Block);
        let sub = net.subscribe_capped(&[MessageType::Block], cap).await;
        let get_block = NetworkMessage::GetData(vec![block(1)]);
        sub.request(1, get_block, Priority::Blocks).expect("free");
        until(Duration::ZERO, || handles[0].in_flight_bytes() > 0).await;
        let tracked = handles[0].in_flight_bytes();
        let tx = Inventory::Transaction(Txid::from_byte_array([1; 32]));
        for _ in 0..2 {
            handles[0].ledger.charge_untracked(&NetworkMessage::GetData(vec![tx]));
        }
        let tx_cost = (handles[0].in_flight_bytes() - tracked) / 2;
        assert!(tx_cost > 0);

        inject(&net, a, NetworkMessage::NotFound(vec![block(1)]));
        settle().await;
        assert_eq!(handles[0].in_flight_bytes(), 2 * tx_cost, "the block record was not settled");
        inject(&net, a, NetworkMessage::NotFound(vec![tx]));
        settle().await;
        assert_eq!(handles[0].in_flight_bytes(), tx_cost, "not exactly one record settled");
    }

    /// The dormancy twin: with no capped subscriber, a waiting reader keeps its Broker request
    /// on the per-tick credit, a disconnect moves it, `stop`/`start` forget it, and the old
    /// fan-out still delivers. The hub is offered nothing and the ledger holds no request.
    #[tokio::test(start_paused = true)]
    async fn dormant_path_survives_waits_disconnects_and_restarts() {
        let net = broker().await;
        let (a, b, c) = (conn(1, 1), conn(2, 2), conn(3, 3));
        let handles = joined_for_test(&net, &[a]).await;
        let mut blocks = net.subscribe(&[MessageType::Block]).await;
        let block_reply = dashcore::Block::dummy(1, vec![]);
        let key = RequestKey::Block(block_reply.block_hash());
        let get_data = NetworkMessage::GetData(vec![Inventory::Block(block_reply.block_hash())]);
        net.enqueue(1, get_data.clone()).await;
        until(Duration::ZERO, || handles[0].in_flight_bytes() > 0).await;
        let others = joined_for_test(&net, &[b]).await;
        let held = net.state.inbound.hold().await;
        let waiter = reader_waiting(&net, a).await;
        for _ in 0..REQUEST_TIMEOUT.as_secs() * 2 {
            time::advance(TIMEOUT_CHECK).await;
            settle().await;
        }
        assert_eq!(net.state.broker.carrier_of(&key).await, Some(a), "moved off a waiting reader");
        assert!(!handles[0].is_closed(), "a waiting reader was kicked");
        drop(held);
        assert!(waiter.await.expect("reader task"), "the reader did not wait");

        net.state.inbound.inject(PeerEvent::Disconnected(a));
        until(Duration::ZERO, || others[0].in_flight_bytes() > 0).await;
        assert_eq!(net.state.broker.carrier_of(&key).await, Some(b), "not moved on disconnect");
        net.stop().await;
        assert_eq!(net.state.broker.state_of(&key).await, None, "kept across stop");
        net.start().await;
        let fresh = joined_for_test(&net, &[c]).await;
        net.enqueue(1, get_data).await;
        until(Duration::ZERO, || fresh[0].in_flight_bytes() > 0).await;
        let reply = NetworkMessage::Block(block_reply);
        inject(&net, c, reply.clone());
        assert_eq!(**blocks.recv().await.expect("subscribed").1, reply);
        assert_eq!(net.state.hub_offers.load(Ordering::Relaxed), 0, "the hub was offered one");
        assert!(net.state.ledger.is_empty());
    }

    /// With no capped subscriber the old subscribers get every message in order, the hub is
    /// offered nothing and the ledger stays empty.
    #[tokio::test(start_paused = true)]
    async fn dormant_path_leaves_old_subscribers_unchanged() {
        let net = broker().await;
        let a = conn(1, 0);
        let handles = joined_for_test(&net, &[a]).await;
        let block_reply = dashcore::Block::dummy(1, vec![]);
        let hash = block_reply.block_hash();
        let key = RequestKey::Block(hash);
        let mut blocks = net.subscribe(&[MessageType::Block]).await;
        net.enqueue(1, NetworkMessage::GetData(vec![Inventory::Block(hash)])).await;
        until(Duration::ZERO, || handles[0].in_flight_bytes() > 0).await;
        assert_eq!(net.state.broker.carrier_of(&key).await, Some(a));
        let reply = NetworkMessage::Block(block_reply);
        net.state.inbound.inject(PeerEvent::Message(a, reply.clone().into()));
        assert_eq!(**blocks.recv().await.unwrap().1, reply);
        assert_eq!(net.state.broker.state_of(&key).await, Some("arrived"));
        net.release_request(key.clone()).await;
        assert_eq!(net.state.broker.state_of(&key).await, None);
        let b = conn(2, 1);
        let others = joined_for_test(&net, &[b]).await;
        let before = handles[0].in_flight_bytes();
        assert!(net.send_to(a.addr(), get_mnlistd(8)).await);
        let directed = handles[0].in_flight_bytes();
        assert!(directed > before);
        assert_eq!(others[0].in_flight_bytes(), 0);
        net.broadcast(get_mnlistd(9)).await.unwrap();
        assert!(handles[0].in_flight_bytes() > directed && others[0].in_flight_bytes() > 0);
        let mut subs = Vec::new();
        for kinds in [&[MessageType::CfHeaders, MessageType::Inv][..], &[MessageType::NotFound]] {
            subs.push((net.subscribe(kinds).await, net.subscribe(kinds).await));
        }
        let sent = [
            cfheaders(1),
            NetworkMessage::Inv(vec![block(1)]),
            NetworkMessage::NotFound(vec![block(2)]),
            cfheaders(2),
            NetworkMessage::Ping(7),
        ];
        for msg in &sent {
            net.state.inbound.inject(PeerEvent::Message(a, msg.clone().into()));
        }
        settle().await;

        for (kinds, (first, second)) in [vec![0, 1, 3], vec![2]].into_iter().zip(&mut subs) {
            for rx in [first, second] {
                for index in &kinds {
                    let (from, msg) = rx.recv().await.expect("subscribed");
                    assert_eq!((from.addr(), &**msg), (a.addr(), &sent[*index]));
                }
                assert!(rx.try_recv().is_err(), "an extra message");
            }
        }
        assert_eq!(net.state.hub_offers.load(Ordering::Relaxed), 0, "the hub was offered one");
        assert!(net.state.ledger.is_empty());
    }
}
