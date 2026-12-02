//! In-memory [`NetworkManager`] for unit tests: records sends, injects inbound
//! messages and peer events.

use std::collections::HashSet;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use async_trait::async_trait;
use dashcore::network::message::NetworkMessage;
use dashcore::network::message_filter::GetCFilters;
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};
use tokio::sync::{broadcast, Mutex, RwLock};

use crate::network::{
    request_keys, Inbound, InboundMessage, MessageType, Misbehaviour, NetworkEvent, NetworkManager,
    PeerRef, RequestKey,
};

pub fn test_socket_address(id: u8) -> SocketAddr {
    use std::net::{IpAddr, Ipv4Addr};
    SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 40000 + id as u16)
}

struct Subscriber {
    kinds: Vec<MessageType>,
    tx: UnboundedSender<Inbound>,
}

pub struct MockNetworkManager {
    sent: Mutex<Vec<NetworkMessage>>,
    sent_to: Mutex<Vec<(SocketAddr, NetworkMessage)>>,
    broadcasts: Mutex<Vec<NetworkMessage>>,
    released: Mutex<Vec<RequestKey>>,
    filter_batches: Mutex<Vec<(u32, u32)>>,
    banned: Mutex<Vec<SocketAddr>>,
    misbehaved: parking_lot::Mutex<Vec<(SocketAddr, Misbehaviour)>>,
    /// Mirrors the broker's de-duplication, so a manager that re-declares a request
    /// it never correlated fails here instead of hanging against a real broker.
    in_play: Mutex<HashSet<RequestKey>>,
    subscribers: parking_lot::Mutex<Vec<Subscriber>>,
    refuse_local: AtomicBool,
    events_tx: RwLock<broadcast::Sender<NetworkEvent>>,
    tip: AtomicU32,
    connected: AtomicU32,
    disconnects: AtomicU64,
}

impl Default for MockNetworkManager {
    fn default() -> Self {
        Self::new()
    }
}

impl MockNetworkManager {
    pub fn new() -> Self {
        let (events_tx, _) = broadcast::channel(1024);
        Self {
            sent: Mutex::new(Vec::new()),
            sent_to: Mutex::new(Vec::new()),
            broadcasts: Mutex::new(Vec::new()),
            released: Mutex::new(Vec::new()),
            filter_batches: Mutex::new(Vec::new()),
            banned: Mutex::new(Vec::new()),
            misbehaved: parking_lot::Mutex::default(),
            in_play: Mutex::new(HashSet::new()),
            subscribers: parking_lot::Mutex::new(Vec::new()),
            refuse_local: AtomicBool::new(false),
            events_tx: RwLock::new(events_tx),
            tip: AtomicU32::new(0),
            connected: AtomicU32::new(1),
            disconnects: AtomicU64::new(0),
        }
    }

    /// Close the network event bus, which fails the sync loop of a client
    /// running on this network.
    pub async fn close_network_events(&self) {
        *self.events_tx.write().await = broadcast::Sender::new(1);
    }

    pub async fn sent_messages(&self) -> Vec<NetworkMessage> {
        self.sent.lock().await.clone()
    }

    pub async fn sent_to_messages(&self) -> Vec<(SocketAddr, NetworkMessage)> {
        self.sent_to.lock().await.clone()
    }

    pub async fn broadcast_messages(&self) -> Vec<NetworkMessage> {
        self.broadcasts.lock().await.clone()
    }

    /// The start height and declared size of each filter batch enqueued so far.
    pub async fn filter_batches(&self) -> Vec<(u32, u32)> {
        self.filter_batches.lock().await.clone()
    }

    pub async fn released_keys(&self) -> Vec<RequestKey> {
        self.released.lock().await.clone()
    }

    pub async fn banned_peers(&self) -> Vec<SocketAddr> {
        self.banned.lock().await.clone()
    }

    pub fn misbehaved(&self) -> Vec<(SocketAddr, Misbehaviour)> {
        self.misbehaved.lock().clone()
    }

    /// Clears the recorders but not the in-play requests, which stay de-duplicated
    /// until released or [`Self::release_requests_in_play`].
    pub async fn clear_sent(&self) {
        self.sent.lock().await.clear();
        self.sent_to.lock().await.clear();
        self.broadcasts.lock().await.clear();
    }

    /// Simulates the broker re-queueing requests when their peers are lost; call it
    /// where a test's disconnect happens so the keys stop de-duplicating.
    pub async fn release_requests_in_play(&self) {
        self.in_play.lock().await.clear();
    }

    pub async fn requests_in_play(&self) -> usize {
        self.in_play.lock().await.len()
    }

    /// Makes `dispatch_local` refuse, as a full local queue does.
    pub fn refuse_local(&self, refuse: bool) {
        self.refuse_local.store(refuse, Ordering::SeqCst);
    }

    pub fn set_tip(&self, tip: u32) {
        self.tip.store(tip, Ordering::SeqCst);
    }

    /// Sets the number of connected peers, `test_socket_address(1..=n)`. Going from some to
    /// none counts a disconnect.
    pub fn set_connected(&self, n: u32) {
        let old = self.connected.swap(n, Ordering::SeqCst);
        if old != 0 && n == 0 {
            self.disconnects.fetch_add(1, Ordering::Release);
        }
    }

    pub async fn inject(&self, peer: SocketAddr, msg: NetworkMessage) {
        self.inject_inbound(peer, msg.into()).await
    }

    /// Like [`Self::inject`], with the decode-time data (e.g. `headers2` hashes).
    pub async fn inject_inbound(&self, peer: SocketAddr, msg: InboundMessage) {
        self.deliver(peer, msg);
    }

    fn deliver(&self, peer: SocketAddr, msg: InboundMessage) {
        let kind = MessageType::from_cmd(msg.cmd());
        let shared = std::sync::Arc::new(msg);
        let subs = self.subscribers.lock();
        for sub in subs.iter() {
            if kind.map(|k| sub.kinds.contains(&k)).unwrap_or(false) {
                let _ = sub.tx.send((peer, shared.clone()));
            }
        }
    }

    /// Loses every peer as the network does: the disconnect counted, then an empty
    /// `PeersUpdated` sent.
    pub async fn lose_all_peers(&self) {
        self.set_connected(0);
        self.emit_event(NetworkEvent::PeersUpdated {
            addresses: Vec::new(),
            best_height: self.tip(),
        })
        .await;
    }

    pub async fn emit_event(&self, event: NetworkEvent) {
        let _ = self.events_tx.read().await.send(event);
    }
}

#[async_trait]
impl NetworkManager for MockNetworkManager {
    async fn start(&self) {}

    async fn stop(&self) {}

    async fn enqueue(&self, _height: u32, msg: NetworkMessage) {
        // Same as the broker: a keyed request in play is dropped until released, and
        // keyless traffic is never de-duplicated.
        let keys = request_keys(&msg);
        if !keys.is_empty() {
            let mut in_play = self.in_play.lock().await;
            if keys.iter().any(|key| in_play.contains(key)) {
                return;
            }
            in_play.extend(keys);
        }
        self.sent.lock().await.push(msg);
    }

    async fn enqueue_filters(&self, request: GetCFilters, filters: u32) {
        self.filter_batches.lock().await.push((request.start_height, filters));
        self.enqueue(request.start_height, NetworkMessage::GetCFilters(request)).await;
    }

    async fn send_to(&self, addr: SocketAddr, msg: NetworkMessage) -> bool {
        self.sent_to.lock().await.push((addr, msg));
        true
    }

    async fn broadcast(&self, msg: NetworkMessage) -> crate::error::NetworkResult<()> {
        self.broadcasts.lock().await.push(msg);
        if self.connected.load(Ordering::SeqCst) == 0 {
            return Err(crate::NetworkError::ConnectionFailed("No connected peers".to_string()));
        }
        Ok(())
    }

    fn dispatch_local(&self, msg: NetworkMessage) -> bool {
        if self.refuse_local.load(Ordering::SeqCst) {
            return false;
        }
        self.deliver(test_socket_address(0), msg.into());
        true
    }

    async fn release_request(&self, key: RequestKey) {
        self.in_play.lock().await.remove(&key);
        self.released.lock().await.push(key);
    }

    async fn subscribe(&self, kinds: &[MessageType]) -> UnboundedReceiver<Inbound> {
        let (tx, rx) = unbounded_channel();
        self.subscribers.lock().push(Subscriber {
            kinds: kinds.to_vec(),
            tx,
        });
        rx
    }

    fn events(&self) -> broadcast::Receiver<NetworkEvent> {
        // Only `close_network_events` writes, and never while a client subscribes.
        self.events_tx.try_read().expect("event bus is being replaced").subscribe()
    }

    fn tip(&self) -> u32 {
        self.tip.load(Ordering::SeqCst)
    }

    async fn connected_count(&self) -> u32 {
        self.connected.load(Ordering::SeqCst)
    }

    fn disconnects(&self) -> u64 {
        self.disconnects.load(Ordering::Acquire)
    }

    async fn connected_peers(&self) -> Vec<SocketAddr> {
        let connected = self.connected.load(Ordering::SeqCst);
        (1..=connected).map(|n| test_socket_address(n as u8)).collect()
    }

    async fn ban_peer(&self, addr: SocketAddr) {
        self.banned.lock().await.push(addr);
    }

    fn misbehaving(&self, peer: &PeerRef, why: Misbehaviour) {
        self.misbehaved.lock().push((peer.addr(), why));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::network::SendRequest;
    use dashcore::network::message_filter::GetCFilters;
    use dashcore::BlockHash;

    fn get_cfilters(start: u32) -> NetworkMessage {
        NetworkMessage::GetCFilters(GetCFilters {
            filter_type: 0,
            start_height: start,
            stop_hash: BlockHash::dummy(9),
        })
    }

    #[tokio::test]
    async fn a_request_already_in_play_is_dropped() {
        let mock = MockNetworkManager::new();

        mock.send(get_cfilters(0)).await;
        mock.send(get_cfilters(0)).await;
        assert_eq!(
            mock.sent_messages().await.len(),
            1,
            "the re-declaration must not reach the wire"
        );

        mock.send(get_cfilters(1000)).await;
        assert_eq!(mock.sent_messages().await.len(), 2, "a different key is a different request");
    }

    #[tokio::test]
    async fn the_key_is_released_by_the_response() {
        let mock = MockNetworkManager::new();

        mock.send(get_cfilters(0)).await;
        mock.send(get_cfilters(0)).await;
        assert_eq!(mock.sent_messages().await.len(), 1);

        mock.release_request(RequestKey::CFilters(0)).await;
        assert_eq!(mock.requests_in_play().await, 0);

        mock.send(get_cfilters(0)).await;
        assert_eq!(
            mock.sent_messages().await.len(),
            2,
            "an answered request may be declared again"
        );
    }

    #[tokio::test]
    async fn keyless_traffic_is_never_de_duplicated() {
        let mock = MockNetworkManager::new();

        mock.send(NetworkMessage::MemPool).await;
        mock.send(NetworkMessage::MemPool).await;

        assert_eq!(mock.sent_messages().await.len(), 2);
        assert_eq!(mock.requests_in_play().await, 0);
    }

    #[tokio::test]
    async fn clearing_the_recorders_does_not_release_the_requests() {
        let mock = MockNetworkManager::new();

        mock.send(get_cfilters(0)).await;
        mock.clear_sent().await;
        mock.send(get_cfilters(0)).await;
        assert!(mock.sent_messages().await.is_empty(), "still in play, so still de-duplicated");

        mock.release_requests_in_play().await;
        mock.send(get_cfilters(0)).await;
        assert_eq!(mock.sent_messages().await.len(), 1);
    }
}
