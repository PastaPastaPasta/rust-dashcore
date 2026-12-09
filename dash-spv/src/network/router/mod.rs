//! SPV's processor on dash-p2p's [`NetCore`] (PLAN-r3 §2.5, SB16 S5). Internal: no client
//! constructor reaches it before S7.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use dash_p2p::handshake::{version_for, HandshakeHost, LocalIdentity, VersionInputs};
use dash_p2p::store::NoStore;
use dash_p2p::{
    Clock, ConnectionType, NetConfig, NetCore, NetEvents, PeerHandle, ProtocolVersion, Resolver,
    ServiceFlags, Why,
};
use dash_p2p_core::UserAgent;
use parking_lot::Mutex;
use tokio::runtime::Handle;
use tokio::sync::{broadcast, Notify};
use tokio::task::AbortHandle;

use super::costs::{Ledger as CostLedger, ResponseCosts};
use super::hub::Conn as _;
use super::ledger::RequestLedger;
use super::peer::{normalize_user_agent, PeerId};
use super::{CappedHub, Misbehaviour, NetworkEvent, PeerRef, PeerRefInner, TransportPreference};
use crate::client::{chain_setup, ClientConfig};
use crate::error::SpvError;

mod drain;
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
    /// Kicked addresses and when each may be dialled again, for S6's dial policy.
    backoff: Mutex<HashMap<SocketAddr, Instant>>,
    #[cfg(test)]
    sent: Mutex<Vec<(NetworkEvent, u64)>>,
    #[cfg(test)]
    popped: Mutex<Vec<dash_p2p::PeerId>>,
    #[cfg(test)]
    finalize_pause: Mutex<Option<Arc<std::sync::Barrier>>>,
}

/// One dash-p2p connection as the ledger and the hub know it.
struct Conn {
    id: PeerId,
    our_services: ServiceFlags,
    book: Arc<CostLedger>,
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
            backoff: Mutex::default(),
            #[cfg(test)]
            sent: Mutex::default(),
            #[cfg(test)]
            popped: Mutex::default(),
            #[cfg(test)]
            finalize_pause: Mutex::default(),
        });
        let rt = deps.rt.clone();
        let core = NetCore::new(
            cfg,
            deps.rt,
            Arc::new(NoStore),
            deps.resolver,
            deps.clock,
            shared.clone(),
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
        Some(PeerRef {
            addr: id.addr(),
            conn: id.key(),
            handle: PeerRefInner::Router {
                id,
                handle: RouterHandle(peer.clone()),
            },
        })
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
        let PeerRefInner::Router {
            handle: RouterHandle(handle),
            ..
        } = &peer.handle
        else {
            return;
        };
        tracing::warn!(target: "dash_spv::network", "{} misbehaved: {:?}", peer.addr, why);
        if !why.kicks() {
            self.core.discourage(handle);
            self.core.disconnect(handle.id(), Why::Discouraged);
            return;
        }
        if handle.conn_type() == ConnectionType::Manual || handle.addr().service.addr.is_local() {
            return;
        }
        self.core.disconnect(handle.id(), Why::Processor("kicked"));
        self.shared.backoff.lock().insert(peer.addr, self.core.clock().steady() + KICK_BACKOFF);
    }
}

impl Drop for SpvRouter {
    fn drop(&mut self) {
        self.drain.abort();
    }
}

impl Shared {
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
    /// admission is announced either wholly before or wholly after the loss (D17).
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
