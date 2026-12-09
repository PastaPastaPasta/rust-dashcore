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

use super::costs::{Ledger as CostLedger, ResponseCosts};
use super::hub::Conn as _;
use super::ledger::RequestLedger;
use super::peer::{normalize_user_agent, PeerId};
use super::{CappedHub, Misbehaviour, NetworkEvent, PeerRef, PeerRefInner, TransportPreference};
use crate::client::{chain_setup, ClientConfig};
use crate::error::SpvError;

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
}

/// The router's state that dash-p2p's events reach.
struct Shared {
    identity: LocalIdentity,
    /// `enable_mempool_tracking`: our `version`'s relay flag.
    relay: bool,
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
    /// Kicked addresses and when each may be dialled again, for S6's dial policy.
    backoff: Mutex<HashMap<SocketAddr, Instant>>,
    #[cfg(test)]
    sent: Mutex<Vec<(NetworkEvent, u64)>>,
}

/// One dash-p2p connection as the ledger and the hub know it.
struct Conn {
    id: PeerId,
    book: Arc<CostLedger>,
    /// Announced to consumers: its loss is announced too.
    admitted: bool,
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
            backoff: Mutex::default(),
            #[cfg(test)]
            sent: Mutex::default(),
        });
        let core = NetCore::new(
            cfg,
            deps.rt,
            Arc::new(NoStore),
            deps.resolver,
            deps.clock,
            shared.clone(),
        )
        .map_err(|e| SpvError::Config(e.to_string()))?;
        Ok(Self {
            core,
            shared,
        })
    }

    /// The connection `peer` as consumers see it, while the router tracks it.
    pub(crate) fn peer_ref(&self, peer: &PeerHandle) -> Option<PeerRef> {
        let id = self.shared.conns.lock().get(&peer.id())?.id;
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

    fn host(&self) -> RouterHost {
        RouterHost {
            relay: self.shared.relay,
        }
    }
}

impl Shared {
    fn send(&self, event: NetworkEvent) {
        #[cfg(test)]
        self.sent.lock().push((event.clone(), self.disconnects.load(Ordering::Acquire)));
        let _ = self.events.send(event);
    }
}

impl NetEvents for Shared {
    fn wake(&self) {
        self.wake.notify_one();
    }

    fn initialize(&self, core: &NetCore, peer: &PeerHandle, our_services: ServiceFlags) {
        let addr = peer.addr().service.to_socket_addr().unwrap_or(([0, 0, 0, 0], 0).into());
        let conn = Conn {
            id: PeerId::next(addr),
            book: Arc::new(CostLedger::new(self.costs.clone())),
            admitted: false,
        };
        self.conns.lock().insert(peer.id(), conn);
        if !peer.is_inbound() {
            let inputs = VersionInputs {
                our_services,
                best_height: self.local_tip.load(Ordering::Relaxed) as i32,
                relay: self.relay,
                now: core.clock().node_now().0,
            };
            core.push(peer, version_for(core, peer, &self.identity, &inputs));
        }
    }

    /// Resolves the connection's requests and charges, then counts its loss before announcing
    /// it (D17).
    fn finalize(&self, _core: &NetCore, peer: &PeerHandle) {
        let Some(gone) = self.conns.lock().remove(&peer.id()) else {
            return;
        };
        self.ledger.disconnected(gone.id);
        let released = self.ledger.take_released();
        self.hub.disconnect(gone.id.key());
        let conns = self.conns.lock();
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
        if !gone.admitted {
            return;
        }
        let remaining: Vec<_> =
            conns.values().filter(|c| c.admitted).map(|c| c.id.addr()).collect();
        if remaining.is_empty() {
            self.disconnects.fetch_add(1, Ordering::Release);
        }
        if !remaining.contains(&gone.id.addr()) {
            self.send(NetworkEvent::PeerDisconnected(gone.id.addr()));
        }
        self.send(NetworkEvent::PeersUpdated {
            addresses: remaining,
            best_height: self.peer_tip.load(Ordering::Relaxed),
        });
    }
}

/// What the handshake asks of the router.
struct RouterHost {
    relay: bool,
}

impl HandshakeHost for RouterHost {
    /// Only a wrong devnet name scores here, and `on_version` disconnects that peer itself. The
    /// legacy network does nothing more for it, so neither does the router (DEC-2645 (3)).
    fn misbehaving(&mut self, score: i32, msg: &'static str) {
        tracing::debug!(target: "dash_spv::network", "handshake misbehaviour {score}: {msg}");
    }

    /// Decides only `senddsq`: the router's gates never reject transactions (B1/R5).
    fn reject_incoming_txs(&self, _peer: &PeerHandle) -> bool {
        !self.relay
    }
}
