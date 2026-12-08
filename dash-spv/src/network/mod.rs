pub(crate) mod backoff;
mod bans;
mod costs;
mod discovery;
#[expect(dead_code, reason = "wired in by the S4 facade")]
pub(crate) mod hub;
mod inbound;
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
use std::sync::Arc;
use tokio::sync::broadcast;
use tokio::sync::mpsc::UnboundedReceiver;

pub(crate) use costs::{CFHEADERS_RESP_BYTES, CFILTERS_RESP_BYTES};
pub use hub::{ConnId, SubCap};
use ledger::{classify, RequestLedger, TerminalFailure};
pub use ledger::{
    AttemptId, FailReason, LedgerKey, PeerId, Priority, RequestError, RequestFailed, RequestId,
    RequestKey, Tag,
};
pub use manager::NetworkEvent;
#[cfg(any(test, feature = "test-utils"))]
pub(crate) use manager::TokioClock;
pub use manager::{Inbound, InboundMessage, MessageType, PeerNetworkManager};
pub(crate) use peer::{INITIAL_CAP_BYTES, MAX_USER_AGENT_LEN};
pub use transport::TransportPreference;
// Used by the mock network manager to enforce the same de-duplication contract.
#[cfg(any(test, feature = "test-utils"))]
pub(crate) use inbox::LOCAL_QUEUE_LEN;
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

impl Misbehaviour {
    /// An incomplete or unusable filter reply, which an honest peer on another fork or mid-reorg
    /// can send: its connection is kicked, never banned for a day (DEC-2601).
    pub(crate) fn kicks(self) -> bool {
        matches!(self, Self::InvalidCfHeaders | Self::InvalidCfilter)
    }
}

/// One connection, captured when it connected. A report about it is judged by what was
/// captured, never by whichever connection holds its address now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeerRef {
    addr: SocketAddr,
    conn: ConnId,
    handle: PeerRefInner,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum PeerRefInner {
    /// `manual`: its address is a configured peer. `local`: Core's `CNetAddr::IsLocal`.
    Legacy {
        id: peer::PeerId,
        manual: bool,
        local: bool,
    },
}

/// The hub keys a parked delivery by the connection it came from.
impl hub::Conn for PeerRef {
    fn key(&self) -> ConnId {
        self.conn
    }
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

/// The hub behind capped subscriptions, keyed by the connections their messages came from.
pub(crate) type CappedHub = hub::AsyncHub<Tag, (), TerminalFailure, PeerRef>;

/// What a capped subscription receives (PLAN-r3 §2.1 `Inbound`). Transitional name until
/// the uncapped [`Inbound`] goes.
#[derive(Debug)]
pub enum CappedInbound {
    Message {
        peer: PeerRef,
        msg: Arc<InboundMessage>,
        /// Set when the message answers one of this subscription's live requests.
        request: Option<Tag>,
    },
    /// The terminal failure and the connection whose reply ended the request, if any.
    /// Its credit returns when the owner receives it.
    RequestFailed(RequestFailed, Option<PeerId>),
    /// A credit is free again after a request got `NoCredit`.
    CreditAvailable,
}

/// Bounded delivery of the subscribed kinds, and the requests the request ledger tracks for
/// it. The last subscription or requester cancels the owner’s requests.
pub struct Subscription {
    requests: Requester,
}

/// Issues requests for a subscription. While traffic is live, every clone must have
/// a receiving subscription to drain its queue.
#[derive(Clone)]
pub struct Requester(Arc<RequestOwner>);

struct RequestOwner {
    id: hub::SubId,
    inbound: tokio::sync::Mutex<hub::Subscription<Tag, (), TerminalFailure, PeerRef>>,
    ledger: Arc<RequestLedger>,
    /// Tells the network a request may be ready to send.
    wake: Arc<dyn Fn() + Send + Sync>,
}

impl Subscription {
    pub(crate) fn new(
        hub: &CappedHub,
        kinds: &[MessageType],
        cap: SubCap,
        ledger: Arc<RequestLedger>,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        let inbound = hub.subscribe(kinds, cap);
        Self {
            requests: Requester(Arc::new(RequestOwner {
                id: inbound.id(),
                inbound: inbound.into(),
                ledger,
                wake,
            })),
        }
    }

    /// Returns a handle that must not outlive this subscription under live traffic.
    /// Its owner stays registered until the last handle drops.
    pub fn requester(&self) -> Requester {
        self.requests.clone()
    }

    /// Returns the next item, or `None` once the network is gone.
    pub async fn recv(&mut self) -> Option<CappedInbound> {
        Some(match self.requests.0.inbound.lock().await.recv().await? {
            hub::Inbound::Message {
                peer,
                msg,
                request,
            } => CappedInbound::Message {
                peer,
                msg,
                request: request.map(|(tag, ())| tag),
            },
            hub::Inbound::RequestFailed((failure, peer)) => {
                CappedInbound::RequestFailed(failure, peer)
            }
            hub::Inbound::CreditAvailable => CappedInbound::CreditAvailable,
        })
    }

    pub fn request(
        &self,
        height: u32,
        msg: NetworkMessage,
        class: Priority,
    ) -> Result<RequestId, RequestError> {
        self.requests.request(height, msg, class)
    }

    /// Requests a range of `filters` filters, which is answered once all of them arrive.
    pub fn request_filters(
        &self,
        request: GetCFilters,
        filters: u32,
    ) -> Result<RequestId, RequestError> {
        self.requests.request_filters(request, filters)
    }

    /// A request only `peer` may answer: sent once, never hedged or moved. It fails as
    /// `Disconnected` if `peer` is gone or refuses it (PLAN-r3 O8).
    pub fn request_on(
        &self,
        peer: &PeerRef,
        height: u32,
        msg: NetworkMessage,
        class: Priority,
    ) -> Result<RequestId, RequestError> {
        self.requests.request_on(peer, height, msg, class)
    }
}

impl Requester {
    pub(crate) fn request_routed(
        &self,
        route: ledger::RequestRoute,
        height: u32,
        msg: NetworkMessage,
        class: Priority,
    ) -> Result<RequestId, RequestError> {
        self.woken(self.0.ledger.request_routed(self.0.id, route, height, msg, class))
    }

    pub(crate) fn cancel(&self, id: RequestId) {
        self.0.ledger.cancel(id);
        (self.0.wake)();
    }

    pub fn request(
        &self,
        height: u32,
        msg: NetworkMessage,
        class: Priority,
    ) -> Result<RequestId, RequestError> {
        self.woken(self.0.ledger.request(self.0.id, height, msg, class))
    }

    /// Requests a range of `filters` filters, which is answered once all of them arrive.
    pub fn request_filters(
        &self,
        request: GetCFilters,
        filters: u32,
    ) -> Result<RequestId, RequestError> {
        self.request_filters_routed(ledger::RequestRoute::Any, request, filters)
    }

    pub(crate) fn request_filters_routed(
        &self,
        route: ledger::RequestRoute,
        request: GetCFilters,
        filters: u32,
    ) -> Result<RequestId, RequestError> {
        self.woken(self.0.ledger.request_filters(self.0.id, route, request, filters))
    }

    /// A request only `peer` may answer: sent once, never hedged or moved. It fails as
    /// `Disconnected` if `peer` is gone or refuses it (PLAN-r3 O8).
    pub fn request_on(
        &self,
        peer: &PeerRef,
        height: u32,
        msg: NetworkMessage,
        class: Priority,
    ) -> Result<RequestId, RequestError> {
        self.woken(self.0.ledger.request_on(self.0.id, peer.id(), height, msg, class))
    }

    fn woken(&self, admitted: Result<RequestId, RequestError>) -> Result<RequestId, RequestError> {
        if admitted.is_ok() {
            (self.0.wake)();
        }
        admitted
    }
}

impl Drop for RequestOwner {
    fn drop(&mut self) {
        self.ledger.cancel_owner(self.id);
        (self.wake)();
    }
}

/// A typed request on a [`Subscription`], which owns it.
pub trait SubscriptionRequest {
    fn send_request<R: Request>(&self, request: R) -> Result<RequestId, RequestError>;
}

impl SubscriptionRequest for Subscription {
    fn send_request<R: Request>(&self, request: R) -> Result<RequestId, RequestError> {
        let height = request.height();
        let msg = request.into_message();
        let class = classify(&msg);
        self.request(height, msg, class)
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

    /// Writes only to this connection while it is open and admitted.
    async fn send_on(&self, peer: &PeerRef, msg: NetworkMessage) -> bool;

    /// Includes connections with a reader that have yet to be admitted.
    fn connection_open(&self, peer: &PeerRef) -> bool;

    async fn broadcast(&self, msg: NetworkMessage) -> NetworkResult<()>;

    /// Inject a message into the local pump as if received from a peer. Returns `false`,
    /// queuing nothing, if the consensus round trip fails or the local queue is full.
    fn dispatch_local(&self, msg: NetworkMessage) -> bool;

    /// Stops tracking `key` once it is answered or no longer wanted. A request not yet
    /// sent is dropped.
    async fn release_request(&self, key: RequestKey);

    async fn subscribe(&self, kinds: &[MessageType]) -> UnboundedReceiver<Inbound>;

    /// Opens a bounded subscription whose requests the request ledger tracks (PLAN-r3 §2.1).
    /// Transitional name until the uncapped `subscribe` goes.
    async fn subscribe_capped(&self, kinds: &[MessageType], cap: SubCap) -> Subscription;

    /// Releases the arrived members of `id`. It leaves, returning its credit, once none
    /// is pending.
    fn request_answered(&self, id: RequestId);

    /// Drops `id` and returns its credit.
    fn cancel(&self, id: RequestId);

    fn events(&self) -> broadcast::Receiver<NetworkEvent>;

    /// Best tip height advertised across connected peers.
    fn tip(&self) -> u32;

    async fn connected_count(&self) -> u32;

    /// How many times every peer has been lost. It is counted before the events announcing a
    /// loss are sent, so a consumer that has seen a loss's `PeersUpdated` reads it counted.
    fn disconnects(&self) -> u64;

    /// The addresses of the connected peers.
    async fn connected_peers(&self) -> Vec<SocketAddr>;

    /// Returns the admitted connections.
    async fn connected_peer_refs(&self) -> Vec<PeerRef>;

    /// Reports `peer` (PLAN-r3 §2.5.5). A manual or local peer loses only that connection;
    /// any other peer's address is banned and every connection at it closed. A filter kind
    /// leaves a manual or local peer alone, and kicks only any other's connection, for ten
    /// minutes (DEC-2601). Never waits.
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
