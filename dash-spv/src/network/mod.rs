mod bans;
mod costs;
mod discovery;
#[expect(dead_code, reason = "wired in by the S4 facade")]
pub(crate) mod hub;
mod inbox;
pub(crate) mod ledger;
mod manager;
mod peer;
mod peer_set;
#[cfg_attr(not(test), expect(dead_code, reason = "wired in by the S4 facade"))]
pub(crate) mod registry;
mod transport;

#[cfg(test)]
mod tests;

use crate::error::NetworkResult;
use async_trait::async_trait;
use dashcore::network::message::NetworkMessage;
use dashcore::network::message_blockdata::{GetHeadersMessage, Inventory};
use dashcore::network::message_filter::{GetCFHeaders, GetCFilters};
use dashcore::BlockHash;
use std::net::SocketAddr;
use tokio::sync::broadcast;
use tokio::sync::mpsc::UnboundedReceiver;

pub use hub::ConnId;
pub use ledger::RequestKey;
pub use manager::NetworkEvent;
pub use manager::{Inbound, InboundMessage, MessageType, PeerNetworkManager};
pub(crate) use peer::MAX_USER_AGENT_LEN;
pub use transport::TransportPreference;
// Used by the mock network manager to enforce the same de-duplication contract.
#[cfg(any(test, feature = "test-utils"))]
pub(crate) use ledger::request_keys;

/// Why a peer is reported. Every kind is an invalid payload (PLAN-r3 §2.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Misbehaviour {
    InvalidHeader,
    InvalidCfHeaders,
    InvalidCfilter,
    InvalidMerkleProof,
    InvalidBlock,
    InvalidMnListDiff,
    InvalidQrInfo,
    InvalidClSig,
    InvalidIsLock,
    Undecodable,
}

/// One connection, captured when it connected. A report about it is judged by what was
/// captured, never by whichever connection holds its address now.
#[derive(Clone, Debug)]
pub struct PeerRef {
    addr: SocketAddr,
    conn: ConnId,
    handle: PeerRefInner,
}

#[derive(Clone, Debug)]
enum PeerRefInner {
    /// `manual`: its address is a configured peer. `local`: Core's `CNetAddr::IsLocal`.
    Legacy {
        id: peer::PeerId,
        manual: bool,
        local: bool,
    },
}

impl PeerRef {
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn conn(&self) -> ConnId {
        self.conn
    }
}

pub trait Request: Send + 'static {
    fn height(&self) -> u32;
    fn into_message(self) -> NetworkMessage;
}

impl Request for NetworkMessage {
    fn height(&self) -> u32 {
        match self {
            NetworkMessage::GetCFilters(m) => m.start_height,
            NetworkMessage::GetCFHeaders(m) => m.start_height,
            _ => 0,
        }
    }

    fn into_message(self) -> NetworkMessage {
        self
    }
}

impl Request for GetCFilters {
    fn height(&self) -> u32 {
        self.start_height
    }

    fn into_message(self) -> NetworkMessage {
        NetworkMessage::GetCFilters(self)
    }
}

impl Request for GetCFHeaders {
    fn height(&self) -> u32 {
        self.start_height
    }

    fn into_message(self) -> NetworkMessage {
        NetworkMessage::GetCFHeaders(self)
    }
}

/// `getdata` for one block.
pub struct BlockRequest {
    pub height: u32,
    pub hash: BlockHash,
}

impl Request for BlockRequest {
    fn height(&self) -> u32 {
        self.height
    }
    fn into_message(self) -> NetworkMessage {
        NetworkMessage::GetData(vec![Inventory::Block(self.hash)])
    }
}

/// `getheaders` from the header at `height`, whose hash is `locator`.
pub struct HeadersRequest {
    pub height: u32,
    pub locator: BlockHash,
}

impl Request for HeadersRequest {
    fn height(&self) -> u32 {
        self.height
    }
    fn into_message(self) -> NetworkMessage {
        NetworkMessage::GetHeaders(GetHeadersMessage::new(
            vec![self.locator],
            BlockHash::all_zeros(),
        ))
    }
}

/// Peer-to-peer network surface the sync layer depends on, so it can be mocked in tests.
#[async_trait]
pub trait NetworkManager: Send + Sync + 'static {
    /// Call after every consumer has subscribed, so the initial peer events are seen.
    async fn start(&self);

    async fn stop(&self);

    /// Fire-and-forget: keyed requests are de-duplicated, paced, timed out and retried.
    /// Within a message class, the lowest `height` is sent first. Use [`SendRequest::send`].
    async fn enqueue(&self, height: u32, msg: NetworkMessage);

    /// Enqueues a batch's `getcfilters` with the number of filters the batch holds. Its
    /// range counts as answered only once all of them arrive.
    async fn enqueue_filters(&self, request: GetCFilters, _filters: u32) {
        self.enqueue(request.start_height, NetworkMessage::GetCFilters(request)).await;
    }

    /// Returns `false` if the peer is not connected or the write failed.
    async fn send_to(&self, addr: SocketAddr, msg: NetworkMessage) -> bool;

    async fn broadcast(&self, msg: NetworkMessage) -> NetworkResult<()>;

    /// Inject a message into the local pump as if received from a peer. Returns `false`,
    /// queuing nothing, while the local queue holds its 64 messages.
    fn dispatch_local(&self, msg: NetworkMessage) -> bool;

    /// Stops tracking `key` once it is answered or no longer wanted. A request not yet
    /// sent is dropped.
    async fn release_request(&self, key: RequestKey);

    async fn subscribe(&self, kinds: &[MessageType]) -> UnboundedReceiver<Inbound>;

    fn events(&self) -> broadcast::Receiver<NetworkEvent>;

    /// Best tip height advertised across connected peers.
    fn tip(&self) -> u32;

    async fn connected_count(&self) -> u32;

    /// How many times every peer has been lost. It is counted before the events announcing a
    /// loss are sent, so a consumer that has seen a loss's `PeersUpdated` reads it counted.
    fn disconnects(&self) -> u64;

    /// The addresses of the connected peers.
    async fn connected_peers(&self) -> Vec<SocketAddr>;

    /// Closes the peer and refuses to dial it again for a day.
    async fn ban_peer(&self, addr: SocketAddr);

    /// Reports `peer` (PLAN-r3 §2.5.5). A manual or local peer loses only that connection;
    /// any other peer's address is banned and every connection at it closed. Never waits.
    fn misbehaving(&self, peer: &PeerRef, why: Misbehaviour);
}

/// `send` on any [`NetworkManager`], including `dyn NetworkManager`.
#[async_trait]
pub trait SendRequest {
    async fn send<R: Request>(&self, request: R);
}

#[async_trait]
impl<T: NetworkManager + ?Sized> SendRequest for T {
    async fn send<R: Request>(&self, request: R) {
        self.enqueue(request.height(), request.into_message()).await
    }
}
