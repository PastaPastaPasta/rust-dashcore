//! SPV's processor on dash-p2p's [`NetCore`] (PLAN-r3 §2.5, SB16 S5). Internal: no client
//! constructor reaches it before S7.

use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use dash_p2p::handshake::{version_for, HandshakeHost, LocalIdentity, VersionInputs};
use dash_p2p::store::NoStore;
use dash_p2p::{
    Clock, ConnectionType, NetConfig, NetCore, NetEvents, PeerHandle, ProtocolVersion, Resolver,
    ServiceFlags, Why,
};
use dash_p2p_core::UserAgent;
use dashcore::network::message::NetworkMessage;
use parking_lot::Mutex;
use tokio::runtime::Handle;
use tokio::sync::{broadcast, Notify};
use tokio::task::AbortHandle;

use super::costs::{Ledger as CostLedger, ResponseCosts};
use super::hub::Conn as _;
use super::inbox::LOCAL_QUEUE_LEN;
use super::ledger::{untracked_refuses, RequestLedger};
use super::manager::Keyless;
use super::peer::{normalize_user_agent, PeerId};
use super::{
    CappedHub, InboundMessage, MessageType, Misbehaviour, NetworkEvent, PeerRef, PeerRefInner,
    RequestId, SubCap, Subscription, TransportPreference,
};
use crate::client::{chain_setup, ClientConfig};
use crate::error::{NetworkError, NetworkResult, SpvError};

mod drain;
mod send;
#[cfg(test)]
mod tests;

/// `fPauseSend` is set above this many queued bytes per connection.
const SEND_BUFFER_MAX: usize = 256 * 1024;
/// `fPauseRecv` is set above this many received bytes waiting per connection.
const RECV_FLOOD_SIZE: usize = 1024 * 1024;
/// A kicked address is not dialled again for this long (DEC-2601).
const KICK_BACKOFF: Duration = Duration::from_secs(10 * 60);

/// What the router takes from its host.
pub(crate) struct RouterDeps {
    pub rt: Handle,
    pub resolver: Arc<dyn Resolver>,
    pub clock: Arc<dyn Clock>,
}

pub(crate) struct SpvRouter {
    core: Arc<NetCore>,
    shared: Arc<Shared>,
    drain: AbortHandle,
}

/// The router's state that dash-p2p's events reach.
struct Shared {
    identity: LocalIdentity,
    /// `enable_mempool_tracking`: our `version`'s relay flag.
    relay: bool,
    /// Ends the drain's park: dash-p2p queued a message or unpaused a send.
    wake: Notify,
    ledger: Arc<RequestLedger>,
    hub: Arc<CappedHub>,
    costs: Arc<ResponseCosts>,
    conns: Mutex<HashMap<dash_p2p::PeerId, Conn>>,
    events: broadcast::Sender<NetworkEvent>,
    /// Our chain tip, which the caller supplies: our `version`'s height.
    local_tip: AtomicU32,
    /// The best height the connected peers advertise: `PeersUpdated`'s height.
    peer_tip: AtomicU32,
    disconnects: AtomicU64,
    counts: drain::Counts,
    /// `dispatch_local`'s pseudo-connection: normalized messages the drain takes in turn.
    local: Mutex<VecDeque<InboundMessage>>,
    /// Kicked addresses and when each may be dialled again, for S6's dial policy.
    backoff: Mutex<HashMap<SocketAddr, Instant>>,
    /// `enqueue`'s untracked messages, oldest first, for the least loaded connection.
    keyless: Mutex<Keyless>,
    #[cfg(test)]
    sent: Mutex<Vec<(NetworkEvent, u64)>>,
    #[cfg(test)]
    popped: Mutex<Vec<dash_p2p::PeerId>>,
    #[cfg(test)]
    finalize_pause: Mutex<Option<Arc<std::sync::Barrier>>>,
    #[cfg(test)]
    hooks: tests::Hooks,
}

/// One dash-p2p connection as the ledger and the hub know it.
struct Conn {
    id: PeerId,
    our_services: ServiceFlags,
    book: Arc<CostLedger>,
    gate: Arc<send::SendGate>,
    /// `finalize` is cleaning it up: out of the drain and routing, still announced.
    closing: bool,
    /// The height its `version` advertised, once its handshake completed and it was announced.
    admitted: Option<u32>,
}

/// A dash-p2p connection in a [`PeerRef`], compared by its connection id.
#[derive(Clone, Debug)]
pub(crate) struct RouterHandle(PeerHandle);

impl PartialEq for RouterHandle {
    fn eq(&self, other: &Self) -> bool {
        self.0.id() == other.0.id()
    }
}

impl Eq for RouterHandle {}

impl SpvRouter {
    pub(crate) fn build(config: &ClientConfig, deps: RouterDeps) -> Result<Self, SpvError> {
        let mut services = ServiceFlags::NODE_HEADERS_COMPRESSED;
        if config.transport_preference != TransportPreference::V1Only {
            services |= ServiceFlags::NODE_P2P_V2;
        }
        let mut cfg = NetConfig::new(chain_setup(config)?, services);
        cfg.priority_queues = false;
        cfg.v1_retry = false;
        cfg.send_buffer_max = SEND_BUFFER_MAX;
        cfg.recv_flood_size = RECV_FLOOD_SIZE;
        debug_assert!(cfg.capture.is_none(), "dash-spv records no messages (O7)");
        let user_agent = UserAgent::new(normalize_user_agent(&config.user_agent).into_bytes())
            .map_err(|_| SpvError::Config("user agent too long".into()))?;
        let hub = Arc::new(CappedHub::new());
        let shared = Arc::new(Shared {
            identity: LocalIdentity {
                protocol_version: ProtocolVersion::V24_0,
                advertised_version: ProtocolVersion::V24_0.get(),
                user_agent,
                masternode: false,
            },
            relay: config.enable_mempool_tracking,
            wake: Notify::new(),
            ledger: Arc::new(RequestLedger::new(deps.clock.clone(), hub.clone())),
            hub,
            costs: Arc::new(ResponseCosts::new()),
            conns: Mutex::default(),
            events: broadcast::channel(4096).0,
            local_tip: AtomicU32::new(0),
            peer_tip: AtomicU32::new(0),
            disconnects: AtomicU64::new(0),
            counts: drain::Counts::default(),
            local: Mutex::default(),
            backoff: Mutex::default(),
            keyless: Mutex::default(),
            #[cfg(test)]
            sent: Mutex::default(),
            #[cfg(test)]
            popped: Mutex::default(),
            #[cfg(test)]
            finalize_pause: Mutex::default(),
            #[cfg(test)]
            hooks: tests::Hooks::default(),
        });
        let rt = deps.rt.clone();
        let core = NetCore::new(
            cfg,
            deps.rt,
            Arc::new(NoStore),
            deps.resolver,
            deps.clock,
            Arc::new(Events(Arc::downgrade(&shared))),
        )
        .map_err(|e| SpvError::Config(e.to_string()))?;
        let drain = rt.spawn(drain::Drain::new(core.clone(), shared.clone()).run()).abort_handle();
        Ok(Self {
            core,
            shared,
            drain,
        })
    }

    /// The connection `peer` as consumers see it, while the router tracks it.
    pub(crate) fn peer_ref(&self, peer: &PeerHandle) -> Option<PeerRef> {
        let id = self.shared.conns.lock().get(&peer.id()).filter(|c| !c.closing)?.id;
        Some(router_ref(id, peer))
    }

    /// Queues `msg` on the local pseudo-connection as if a peer sent it, once it survives the
    /// consensus round trip (DEC-2539). It refuses a message the round trip rejects, and one that
    /// finds [`LOCAL_QUEUE_LEN`] messages queued, logging each refusal on its own line.
    pub(crate) fn dispatch_local(&self, msg: NetworkMessage) -> bool {
        let Some(msg) = InboundMessage::normalize(msg) else {
            tracing::warn!("Local message refused during the consensus round trip");
            return false;
        };
        let mut local = self.shared.local.lock();
        if local.len() >= LOCAL_QUEUE_LEN {
            tracing::debug!("Local message refused because the queue is full");
            return false;
        }
        local.push_back(msg);
        drop(local);
        self.shared.wake.notify_waiters();
        true
    }

    /// A capped subscription whose requests, and their cancels, wake the drain to route them.
    pub(crate) fn subscribe(&self, kinds: &[MessageType], cap: SubCap) -> Subscription {
        let shared = Arc::downgrade(&self.shared);
        let wake = Arc::new(move || {
            if let Some(shared) = shared.upgrade() {
                shared.wake.notify_waiters();
            }
        });
        Subscription::new(&self.shared.hub, kinds, cap, self.shared.ledger.clone(), wake)
    }

    pub(crate) fn request_answered(&self, id: RequestId) {
        self.shared.ledger.request_answered(id);
        self.shared.wake.notify_waiters();
    }

    pub(crate) fn cancel(&self, id: RequestId) {
        self.shared.ledger.cancel(id);
        self.shared.wake.notify_waiters();
    }

    /// Queues an untracked message for the least loaded connection, in order, unless the
    /// untracked paths refuse its kind or the queue is full (256 messages or 1 MiB).
    pub(crate) fn enqueue(&self, msg: NetworkMessage) -> bool {
        if untracked_refuses(&msg) || !self.shared.keyless.lock().push(msg) {
            return false;
        }
        self.shared.wake.notify_waiters();
        true
    }

    /// Pushes `msg` through `peer`'s gate while it is admitted and not closing, charged untracked
    /// as `getmnlistd` and `getqrinfo` are (D5). It refuses what the untracked paths refuse
    /// (O8–O11). Never awaits (D3).
    pub(crate) async fn send_to(&self, peer: &PeerRef, msg: NetworkMessage) -> bool {
        let (shared, core) = (&self.shared, &self.core);
        !untracked_refuses(&msg)
            && shared
                .outs(core)
                .iter()
                .any(|out| out.id == peer.id() && shared.push(core, out, &msg))
    }

    /// Pushes `msg` through every admitted connection's gate, with the legacy errors (D3).
    pub(crate) async fn broadcast(&self, msg: NetworkMessage) -> NetworkResult<()> {
        if untracked_refuses(&msg) {
            return Err(NetworkError::ProtocolError("a tracked request kind".into()));
        }
        let outs = self.shared.outs(&self.core);
        if outs.is_empty() {
            return Err(NetworkError::ConnectionFailed("No connected peers".to_string()));
        }
        if !outs.iter().fold(false, |any, out| self.shared.push(&self.core, out, &msg) | any) {
            return Err(NetworkError::ConnectionFailed("All broadcast sends failed".to_string()));
        }
        Ok(())
    }

    pub(crate) fn disconnects(&self) -> u64 {
        self.shared.disconnects.load(Ordering::Acquire)
    }

    /// The connections announced to consumers: each from its handshake until its `finalize`.
    pub(crate) fn connected_peers(&self) -> Vec<SocketAddr> {
        let conns = self.shared.conns.lock();
        conns.values().filter(|c| c.admitted.is_some()).map(|c| c.id.addr()).collect()
    }

    pub(crate) fn connected_count(&self) -> usize {
        self.connected_peers().len()
    }

    /// Reports `peer` through the handle it captured (PLAN-r3 §2.5.5), never waiting. A filter
    /// kind kicks only that connection and backs its address off for ten minutes, leaving a
    /// manual or local peer alone (DEC-2645 (2)). Any other kind discourages the address unless
    /// Core spares a noban, manual or local peer, and always closes that connection, as the
    /// legacy network does (DEC-2645 (3), R8).
    pub(crate) fn misbehaving(&self, peer: &PeerRef, why: Misbehaviour) {
        self.shared.misbehaving(&self.core, peer, why);
    }
}

impl Drop for SpvRouter {
    fn drop(&mut self) {
        self.drain.abort();
    }
}

/// A router connection as consumers see it.
fn router_ref(id: PeerId, peer: &PeerHandle) -> PeerRef {
    PeerRef {
        addr: id.addr(),
        conn: id.key(),
        handle: PeerRefInner::Router {
            id,
            handle: RouterHandle(peer.clone()),
        },
    }
}

impl Shared {
    fn misbehaving(&self, core: &NetCore, peer: &PeerRef, why: Misbehaviour) {
        let PeerRefInner::Router {
            handle: RouterHandle(handle),
            ..
        } = &peer.handle
        else {
            if !peer.addr.ip().is_unspecified() {
                tracing::debug!(target: "dash_spv::network", "{} report about a legacy connection dropped: {why:?}", peer.addr);
            }
            return;
        };
        tracing::warn!(target: "dash_spv::network", "{} misbehaved: {:?}", peer.addr, why);
        if !why.kicks() {
            core.discourage(handle);
            core.disconnect(handle.id(), Why::Discouraged);
            return;
        }
        if handle.conn_type() == ConnectionType::Manual || handle.addr().service.addr.is_local() {
            return;
        }
        core.disconnect(handle.id(), Why::Processor("kicked"));
        self.backoff.lock().insert(peer.addr, core.clock().steady() + KICK_BACKOFF);
    }

    fn send(&self, event: NetworkEvent) {
        #[cfg(test)]
        self.sent.lock().push((event.clone(), self.disconnects.load(Ordering::Acquire)));
        let _ = self.events.send(event);
    }

    fn inputs(&self, core: &NetCore, our_services: ServiceFlags) -> VersionInputs {
        VersionInputs {
            our_services,
            best_height: self.local_tip.load(Ordering::Relaxed) as i32,
            relay: self.relay,
            now: core.clock().node_now().0,
        }
    }

    /// Announces a connection whose handshake completed, so consumers can route to it.
    fn admit(&self, peer: &PeerHandle, height: i32) {
        let mut conns = self.conns.lock();
        let Some(conn) = conns.get_mut(&peer.id()).filter(|c| !c.closing && c.admitted.is_none())
        else {
            return;
        };
        conn.admitted = Some(height.max(0) as u32);
        self.send(NetworkEvent::PeerConnected(conn.id.addr()));
        self.updated(&conns);
    }

    /// Announces the admitted connections and the best height among them.
    fn updated(&self, conns: &HashMap<dash_p2p::PeerId, Conn>) {
        let admitted = conns.values().filter_map(|c| Some((c.id.addr(), c.admitted?)));
        let (addresses, heights): (Vec<_>, Vec<_>) = admitted.unzip();
        let best_height = heights.into_iter().max().unwrap_or(0);
        self.peer_tip.store(best_height, Ordering::Relaxed);
        self.send(NetworkEvent::PeersUpdated {
            addresses,
            best_height,
        });
    }
}

impl NetEvents for Shared {
    /// Wakes the drain if it registered; a wake is not kept for later, so the drain registers
    /// before its final scan.
    fn wake(&self) {
        self.wake.notify_waiters();
    }

    fn initialize(&self, core: &NetCore, peer: &PeerHandle, our_services: ServiceFlags) {
        let addr = peer.addr().service.to_socket_addr().unwrap_or(([0, 0, 0, 0], 0).into());
        let conn = Conn {
            id: PeerId::next(addr),
            our_services,
            book: Arc::new(CostLedger::new(self.costs.clone())),
            gate: Arc::default(),
            closing: false,
            admitted: None,
        };
        self.conns.lock().insert(peer.id(), conn);
        if !peer.is_inbound() {
            let inputs = self.inputs(core, our_services);
            core.push(peer, version_for(core, peer, &self.identity, &inputs));
        }
    }

    /// Takes the connection out of the drain and routing, resolves its requests and charges,
    /// then removes it, counts its loss and announces it in one critical section, so an
    /// admission is announced either wholly before or wholly after the loss (D17). It relies on
    /// dash-p2p marking a peer for disconnect before it removes it: a pass whose table still
    /// lists the connection then reserves nothing on it (`Out::blocked`).
    fn finalize(&self, _core: &NetCore, peer: &PeerHandle) {
        let Some(id) = self.conns.lock().get_mut(&peer.id()).map(|c| {
            c.closing = true;
            c.id
        }) else {
            return;
        };
        self.ledger.disconnected(id);
        let released = self.ledger.take_released();
        self.hub.disconnect(id.key());
        #[cfg(test)]
        let pause = self.finalize_pause.lock().clone();
        #[cfg(test)]
        if let Some(pause) = pause {
            pause.wait();
            pause.wait();
        }
        let mut conns = self.conns.lock();
        let Some(gone) = conns.remove(&peer.id()) else {
            return;
        };
        for (owner, charge) in released {
            let book = if owner == gone.id {
                Some(&gone.book)
            } else {
                conns.values().find(|c| c.id == owner).map(|c| &c.book)
            };
            if let Some(book) = book {
                book.release_ids(&[charge]);
            }
        }
        self.wake.notify_waiters();
        if gone.admitted.is_none() {
            return;
        }
        let mut remaining = conns.values().filter(|c| c.admitted.is_some());
        if remaining.clone().next().is_none() {
            self.disconnects.fetch_add(1, Ordering::Release);
        }
        if !remaining.any(|c| c.id.addr() == gone.id.addr()) {
            self.send(NetworkEvent::PeerDisconnected(gone.id.addr()));
        }
        self.updated(&conns);
    }
}

/// dash-p2p's events, which keep the router's state only weakly: a hub delivery keeps a
/// connection's handle, whose disconnect wake keeps these (Opus r2 n-1).
struct Events(Weak<Shared>);

impl NetEvents for Events {
    fn wake(&self) {
        self.0.upgrade().inspect(|shared| shared.wake());
    }

    fn initialize(&self, core: &NetCore, peer: &PeerHandle, our_services: ServiceFlags) {
        self.0.upgrade().inspect(|shared| shared.initialize(core, peer, our_services));
    }

    fn finalize(&self, core: &NetCore, peer: &PeerHandle) {
        self.0.upgrade().inspect(|shared| shared.finalize(core, peer));
    }
}

/// What the handshake asks of the router.
struct RouterHost;

impl HandshakeHost for RouterHost {
    /// Only a wrong devnet name scores here, and `on_version` disconnects that peer itself. The
    /// legacy network does nothing more for it, so neither does the router (DEC-2645 (3)).
    fn misbehaving(&mut self, score: i32, msg: &'static str) {
        tracing::debug!(target: "dash_spv::network", "handshake misbehaviour {score}: {msg}");
    }

    /// Decides only `senddsq` and `qwatch`, which the legacy network never sends and nothing here
    /// consumes. The router's gates never reject transactions (B1/R5).
    fn reject_incoming_txs(&self, _peer: &PeerHandle) -> bool {
        true
    }
}
