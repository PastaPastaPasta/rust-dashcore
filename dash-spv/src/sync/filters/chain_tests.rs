//! The filters manager as a chain subscriber (PLAN-r0 §2.5, PLAN-r1 §2.5, §2.6 and §4.3, Q4):
//! the wallets' rewind once per reorg, from the frontier it committed, and a refusal's
//! fail-stop, against a chain host on its store.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use dash_chain::FailStop;
use dash_consensus::Header;
use dashcore::bip158::BlockFilter;
use dashcore::blockdata::transaction::{OutPoint, Transaction};
use dashcore::ephemerealdata::chain_lock::ChainLock;
use dashcore::ephemerealdata::instant_lock::InstantLock;
use dashcore::hash_types::FilterHeader;
use dashcore::network::message::NetworkMessage;
use dashcore::network::message_filter::CFilter;
use dashcore::prelude::CoreBlockHeight;
use dashcore::{Address, Block, BlockHash, Network, ScriptBuf};
use key_wallet_manager::{
    BlockProcessingResult, MempoolTransactionResult, WalletError, WalletEvent, WalletId,
    WalletInterface,
};
use parking_lot::Mutex;
use tokio::sync::{broadcast, mpsc, watch, RwLock};
use tokio_util::sync::CancellationToken;

use super::FiltersManager;
use crate::bridge::headers::header_from_base;
use crate::client::chain::tests::host::{core_hash, moved, resync, Host};
use crate::client::chain::{ChainSub, ResyncWhy, SubError, SubItem, SubKind};
use crate::error::{StorageError, StorageResult, SyncError, SyncResult};
use crate::network::{NetworkEvent, NetworkManager};
use crate::storage::{
    BlockHeaderStorage, FilterHeaderStorage, FilterStorage, PersistentBlockHeaderStorage,
    PersistentFilterHeaderStorage, PersistentFilterStorage, StorageManager,
};
use crate::sync::sync_manager::on_chain_item;
use crate::sync::{SyncEvent, SyncManager, SyncManagerProgress, SyncManagerTaskContext};
use crate::test_utils::MockNetworkManager;

/// A wallet that records each `truncate_above`, and refuses every one when `refuse`.
struct ReorgWallet {
    synced: u32,
    truncates: Arc<Mutex<Vec<u32>>>,
    refuse: bool,
    lock_height: u32,
    locator: Option<Vec<BlockHash>>,
    /// A script the wallet [`PAYEE`] watches; with none, no wallet is ever behind.
    paid: Option<ScriptBuf>,
    /// Each checkpoint advance: its height, and its locator unless by height alone.
    checkpoints: Vec<(u32, Option<Vec<BlockHash>>)>,
    /// The last `update_wallet_last_processed_height`, if any.
    last_processed: Option<u32>,
    /// The wallets' earliest birth.
    birth: u32,
}

const PAYEE: WalletId = [7; 32];

#[async_trait]
impl WalletInterface for ReorgWallet {
    async fn process_block_for_wallets(
        &mut self,
        _block: &Block,
        _block_hash: BlockHash,
        _height: CoreBlockHeight,
        _wallets: &BTreeSet<WalletId>,
    ) -> BlockProcessingResult {
        BlockProcessingResult::default()
    }
    async fn process_mempool_transaction(
        &mut self,
        _tx: &Transaction,
        _instant_lock: Option<InstantLock>,
    ) -> MempoolTransactionResult {
        MempoolTransactionResult::default()
    }
    fn monitored_addresses(&self) -> Vec<Address> {
        Vec::new()
    }
    fn monitored_script_pubkeys_for(&self, _wallet_id: &WalletId) -> Vec<ScriptBuf> {
        self.paid.iter().cloned().collect()
    }
    fn watched_outpoints(&self) -> Vec<OutPoint> {
        Vec::new()
    }
    async fn earliest_required_height(&self) -> CoreBlockHeight {
        self.birth
    }
    fn last_processed_height(&self) -> CoreBlockHeight {
        self.synced
    }
    fn synced_height(&self) -> CoreBlockHeight {
        self.synced
    }
    fn wallets_behind(&self, height: CoreBlockHeight) -> BTreeSet<WalletId> {
        match self.paid {
            Some(_) if self.synced < height => BTreeSet::from([PAYEE]),
            _ => BTreeSet::new(),
        }
    }
    fn wallet_synced_height(&self, _wallet_id: &WalletId) -> CoreBlockHeight {
        self.synced
    }
    fn wallet_synced_locator(&self, _wallet_id: &WalletId) -> Option<Vec<BlockHash>> {
        self.locator.clone()
    }
    fn update_wallet_synced_height(&mut self, _wallet_id: &WalletId, height: CoreBlockHeight) {
        self.synced = height;
        self.locator = None;
        self.checkpoints.push((height, None));
    }
    fn update_wallet_synced_checkpoint(
        &mut self,
        _wallet_id: &WalletId,
        height: CoreBlockHeight,
        locator: Vec<BlockHash>,
    ) {
        self.synced = height;
        self.locator = Some(locator.clone());
        self.checkpoints.push((height, Some(locator)));
    }
    fn truncate_above(&mut self, height: CoreBlockHeight) -> Result<(), WalletError> {
        self.truncates.lock().push(height);
        if self.refuse || height < self.lock_height {
            return Err(WalletError::TruncateBelowChainLock {
                wallet_id: [7; 32],
                height,
                chain_locked: self.lock_height.max(height + 1),
            });
        }
        self.synced = self.synced.min(height);
        Ok(())
    }
    fn update_wallet_last_processed_height(
        &mut self,
        _wallet_id: &WalletId,
        height: CoreBlockHeight,
    ) {
        self.last_processed = Some(height);
    }
    fn subscribe_events(&self) -> broadcast::Receiver<WalletEvent> {
        broadcast::channel(1).1
    }
    fn apply_chain_lock(&mut self, _chain_lock: ChainLock) {}
}

/// The store's filters, whose `truncate_above` fails while `fail` is set, and whose
/// `store_filters` fails for a start at or above `fail_store_at`.
struct Faulty {
    inner: PersistentFilterStorage,
    fail: AtomicBool,
    fail_tip: AtomicBool,
    fail_store_at: AtomicU32,
}

#[async_trait]
impl FilterStorage for Faulty {
    async fn store_filter(&mut self, height: u32, filter: &[u8]) -> StorageResult<()> {
        self.inner.store_filter(height, filter).await
    }
    async fn store_filters(&mut self, start: u32, filters: Vec<Vec<u8>>) -> StorageResult<()> {
        if start >= self.fail_store_at.load(Ordering::Relaxed) {
            return Err(StorageError::WriteFailed("injected store error".to_string()));
        }
        self.inner.store_filters(start, filters).await
    }
    async fn load_filters(&self, range: Range<u32>) -> StorageResult<Vec<Vec<u8>>> {
        self.inner.load_filters(range).await
    }
    async fn filter_tip_height(&self) -> StorageResult<u32> {
        if self.fail_tip.swap(false, Ordering::Relaxed) {
            return Err(StorageError::ReadFailed("injected restart error".to_owned()));
        }
        self.inner.filter_tip_height().await
    }
    async fn filter_start_height(&self) -> Option<u32> {
        self.inner.filter_start_height().await
    }
    async fn clear_filters(&mut self) -> StorageResult<()> {
        self.inner.clear_filters().await
    }
    async fn truncate_above(&mut self, target_height: u32) -> StorageResult<()> {
        if self.fail.load(Ordering::Relaxed) {
            return Err(StorageError::WriteFailed("injected".to_string()));
        }
        self.inner.truncate_above(target_height).await
    }
    async fn locator(&self) -> StorageResult<Option<(BlockHash, u32)>> {
        self.inner.locator().await
    }
}

type Manager = FiltersManager<
    PersistentBlockHeaderStorage,
    PersistentFilterHeaderStorage,
    Faulty,
    ReorgWallet,
>;

/// A filters manager on a host's store, following a subscriber of its chain.
struct Run {
    host: Host,
    manager: Manager,
    sub: ChainSub,
    mock: Arc<MockNetworkManager>,
    capped: crate::network::Subscription,
    wallet: Arc<RwLock<ReorgWallet>>,
    truncates: Arc<Mutex<Vec<u32>>>,
}

impl Run {
    /// The manager has taken its first `Resync`.
    async fn new(refuse: bool) -> Run {
        Self::on(Host::new().await, refuse, 0).await
    }

    async fn on(host: Host, refuse: bool, synced: u32) -> Run {
        let (wallet, truncates) = wallet(refuse);
        wallet.write().await.synced = synced;
        let mut manager = manager(&host, &wallet).await;
        let sub = manager.take_chain_sub().expect("the manager holds its subscriber");
        let mock = Arc::new(MockNetworkManager::new());
        mock.set_connected(2);
        let network: Arc<dyn NetworkManager> = mock.clone();
        let capped = manager.subscription(&network).await.unwrap();
        let mut run = Run {
            host,
            manager,
            sub,
            mock,
            capped,
            wallet,
            truncates,
        };
        let start = resync(&mut run.sub, ResyncWhy::Start).await;
        run.handle(start).await;
        run
    }

    async fn handle(&mut self, item: SubItem) {
        let network: Arc<dyn NetworkManager> = self.mock.clone();
        self.manager.handle_chain_item(item, &network).await.unwrap();
    }

    /// Ten headers on the anchor, their filters stored and committed to the wallets: the
    /// frontier a commit at the tenth leaves.
    async fn on_a(&mut self) -> Vec<Header> {
        let a = self.host.chain(10, 1).await;
        let advanced = moved(&mut self.sub, &a[9], None).await;
        self.handle(advanced).await;
        store_filters(&self.host).await;
        self.committed(&a[9], 10).await;
        a
    }

    /// The wallets and the frontier as committing the filter of `at`, `n` above the anchor,
    /// leaves them.
    async fn committed(&mut self, at: &Header, n: u32) {
        self.wallet.write().await.synced = Host::anchor_height() + n;
        self.manager.frontier = Some(core_hash(at));
    }

    /// Ten headers on the anchor with their filter headers, no filter stored, the wallets
    /// synced to the second, and the manager `Syncing`: it has asked for the filters above.
    async fn syncing(refuse: bool) -> (Run, Vec<Header>) {
        let anchor = Host::anchor_height();
        let host = Host::new().await;
        let a = host.chain(10, 1).await;
        store_filter_headers(&host, anchor + 1, anchor + 10).await;
        let mut run = Self::on(host, refuse, anchor + 2).await;
        let network: Arc<dyn NetworkManager> = run.mock.clone();
        run.manager.start_download(&network).await.unwrap();
        assert_eq!(run.requests().await, [(anchor + 3, anchor + 10)]);
        (run, a)
    }

    /// Starts the download, and tells the manager of the filter headers stored up to `tip`.
    async fn download(&mut self, tip: u32) {
        let network: Arc<dyn NetworkManager> = self.mock.clone();
        self.manager.start_download(&network).await.unwrap();
        self.event(SyncEvent::FilterHeadersStored {
            start_height: tip,
            end_height: tip,
            tip_height: tip,
        })
        .await;
    }

    /// One peer's answers: the filter of each of `headers`, then a tick.
    async fn serve(&mut self, headers: &[Header], filters: &[Vec<u8>]) -> Vec<SyncEvent> {
        let mut events = self.receive_filters(headers, filters).await;
        let network: Arc<dyn NetworkManager> = self.mock.clone();
        events.extend(self.manager.tick(&network).await.unwrap());
        events
    }

    async fn receive_filters(&mut self, headers: &[Header], filters: &[Vec<u8>]) -> Vec<SyncEvent> {
        let network: Arc<dyn NetworkManager> = self.mock.clone();
        let peer = crate::test_utils::test_socket_address(1);
        let mut events = Vec::new();
        for (header, filter) in headers.iter().zip(filters) {
            let msg = NetworkMessage::CFilter(CFilter {
                filter_type: 0,
                block_hash: core_hash(header),
                filter: filter.clone(),
            });
            events.extend(
                self.manager
                    .handle_message(crate::network::PeerRef::mock(peer, 1), msg.into(), &network)
                    .await
                    .unwrap(),
            );
        }
        events
    }

    async fn event(&mut self, event: SyncEvent) {
        let network: Arc<dyn NetworkManager> = self.mock.clone();
        self.manager.handle_sync_event(&event, &network).await.unwrap();
    }

    /// The `GetCFilters` sent since the last call, as `(start, stop height)`.
    async fn requests(&self) -> Vec<(u32, u32)> {
        let headers = self.host.storage.block_headers();
        let mut out = Vec::new();
        for msg in self.mock.sent_messages().await {
            if let NetworkMessage::GetCFilters(get) = msg {
                let stop = headers.read().await.get_header_height_by_hash(&get.stop_hash).await;
                out.push((get.start_height, stop.unwrap().expect("a stop on the chain")));
            }
        }
        self.mock.clear_sent().await;
        out
    }

    /// The stored filters: the lowest and highest height, and every row.
    async fn filters(&self) -> (Option<u32>, u32, Vec<Vec<u8>>) {
        let stored = self.host.storage.filters();
        let stored = stored.read().await;
        let (lo, hi) = (stored.filter_start_height().await, stored.filter_tip_height().await);
        let hi = hi.unwrap();
        let rows = match lo {
            Some(lo) => stored.load_filters(lo..hi + 1).await.unwrap(),
            None => Vec::new(),
        };
        (lo, hi, rows)
    }

    fn truncates(&self) -> Vec<u32> {
        self.truncates.lock().clone()
    }

    async fn apply_block(&self, header: &Header, height: u32) -> SyncEvent {
        crate::sync::blocks::chain_tests::apply_for_filters(
            &self.host,
            self.wallet.clone(),
            self.manager.applied.clone(),
            header,
            height,
            PAYEE,
        )
        .await
    }

    /// No item is waiting on the subscriber.
    async fn quiet(&mut self) {
        let next = tokio::time::timeout(Duration::from_millis(200), self.sub.next()).await;
        assert!(next.is_err(), "{next:?}");
    }
}

fn wallet(refuse: bool) -> (Arc<RwLock<ReorgWallet>>, Arc<Mutex<Vec<u32>>>) {
    let truncates = Arc::default();
    let wallet = ReorgWallet {
        synced: 0,
        truncates: Arc::clone(&truncates),
        refuse,
        lock_height: 0,
        locator: None,
        paid: None,
        checkpoints: Vec::new(),
        last_processed: None,
        birth: 0,
    };
    (Arc::new(RwLock::new(wallet)), truncates)
}

/// A filters manager on `host`'s store, scanning from its lowest header.
async fn manager(host: &Host, wallet: &Arc<RwLock<ReorgWallet>>) -> Manager {
    unchained(host, wallet).await.with_chain(Some((
        host.subscribe(SubKind::Filters),
        host.fail(),
        host.reanchor(),
    )))
}

/// [`manager`] without a chain subscriber, as in production until the chain is wired.
async fn unchained<W: WalletInterface>(
    host: &Host,
    wallet: &Arc<RwLock<W>>,
) -> FiltersManager<PersistentBlockHeaderStorage, PersistentFilterHeaderStorage, Faulty, W> {
    let filters = Faulty {
        inner: PersistentFilterStorage::new(host.storage.store().clone()),
        fail: AtomicBool::new(false),
        fail_tip: AtomicBool::new(false),
        fail_store_at: AtomicU32::new(u32::MAX),
    };
    FiltersManager::new(
        Arc::clone(wallet),
        host.storage.block_headers(),
        host.storage.filter_headers(),
        Arc::new(RwLock::new(filters)),
    )
    .await
}

/// A filter for each of the ten headers above the anchor.
async fn store_filters(host: &Host) {
    let rows = (1..=10u8).map(|i| vec![i; 8]).collect();
    let filters = host.storage.filters();
    filters.write().await.store_filters(Host::anchor_height() + 1, rows).await.unwrap();
}

/// What every filter the syncing runs serve holds: an empty filter.
const FILTER: [u8; 1] = [0];

/// Filter headers for `from..=to` over [`FILTER`], chaining from the stored one below `from`,
/// or from zeros stored there.
async fn store_filter_headers(host: &Host, from: u32, to: u32) {
    let filters = vec![FILTER.to_vec(); (to + 1 - from) as usize];
    store_filter_headers_of(host, from, &filters).await;
}

/// Filter headers over `filters`, the first at `from`, as [`store_filter_headers`] chains them.
async fn store_filter_headers_of(host: &Host, from: u32, filters: &[Vec<u8>]) {
    let storage = host.storage.filter_headers();
    let mut storage = storage.write().await;
    let mut prev = match storage.get_filter_header(from - 1).await.unwrap() {
        Some(prev) => prev,
        None => {
            let zeros = FilterHeader::all_zeros();
            storage.store_filter_headers_at_height(&[zeros], from - 1).await.unwrap();
            zeros
        }
    };
    let rows: Vec<_> = filters
        .iter()
        .map(|filter| {
            prev = BlockFilter::new(filter).filter_header(&prev);
            prev
        })
        .collect();
    storage.store_filter_headers_at_height(&rows, from).await.unwrap();
}

/// `h`'s filter, with one transaction paying `to`.
fn paying(h: &Header, to: &Address) -> Vec<u8> {
    let block = Block {
        header: header_from_base(h.raw()),
        txdata: vec![Transaction::dummy(to, 0..0, &[1])],
    };
    BlockFilter::dummy(&block).content
}

/// The heights of the blocks `events` need.
fn needed(events: &[SyncEvent]) -> Vec<u32> {
    let mut heights = Vec::new();
    for event in events {
        if let SyncEvent::BlocksNeeded {
            blocks,
        } = event
        {
            heights.extend(blocks.keys().map(|k| k.height()));
        }
    }
    heights.sort();
    heights
}

/// Waits for the manager's progress to name `tip` as the filter headers' tip.
async fn header_tip(progress: &mut watch::Receiver<SyncManagerProgress>, tip: u32) {
    let at = |p: &SyncManagerProgress| matches!(p, SyncManagerProgress::Filters(f) if f.filter_header_tip_height() == tip);
    tokio::time::timeout(Duration::from_secs(20), progress.wait_for(at)).await.unwrap().unwrap();
}

/// Counts the fail-stop's diagnostics: its error events.
struct Diagnostics(Arc<AtomicUsize>);

impl tracing::Subscriber for Diagnostics {
    fn register_callsite(
        &self,
        _: &'static tracing::Metadata<'static>,
    ) -> tracing::subscriber::Interest {
        tracing::subscriber::Interest::sometimes()
    }
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        let meta = event.metadata();
        if *meta.level() == tracing::Level::ERROR
            && meta.module_path() == Some("dash_spv::client::fail_stop")
        {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

/// PLAN-r1 §4.3: a subscriber whose feed is closed across a reorg gets one `Resync` at the
/// latest tip, rewinds the wallets and its filters at its locator's fork, and ends where a
/// straight run ends.
#[tokio::test]
async fn lagging_filters_resyncs_once_and_matches_a_straight_run() {
    let anchor = Host::anchor_height();
    let mut runs = Vec::new();
    for lag in [false, true] {
        let mut run = Run::new(false).await;
        let a = run.on_a().await;
        if lag {
            run.host.lag(SubKind::Filters);
        }
        let b = run.host.branch(&a, 4, 8, 2).await;
        let next = match lag {
            true => resync(&mut run.sub, ResyncWhy::Lag).await,
            false => moved(&mut run.sub, &b[7], Some(anchor + 4)).await,
        };
        run.handle(next).await;
        run.quiet().await;
        let filters = run.filters().await;
        assert_eq!(filters.1, anchor + 4, "lagged: {lag}");
        runs.push((filters, run.truncates(), run.manager.progress.committed_height()));
    }
    assert_eq!(runs[0].1, [anchor + 4]);
    assert_eq!(runs[0], runs[1]);
}

/// PLAN-r1 §2.5, Q4: the wallets are rewound once per reorg, with its fork; not by an
/// advance, nor by a loss of every peer, nor by anything else the manager handles.
#[tokio::test]
async fn wallet_truncated_once_per_reorg() {
    let anchor = Host::anchor_height();
    let mut run = Run::new(false).await;
    let network: Arc<dyn NetworkManager> = run.mock.clone();
    let a = run.on_a().await;
    let longer = run.host.branch(&a, 10, 2, 1).await;
    let advanced = moved(&mut run.sub, &longer[1], None).await;
    run.handle(advanced).await;
    run.manager.stop_sync();
    let lost = NetworkEvent::PeersUpdated {
        addresses: Vec::new(),
        best_height: 0,
    };
    run.manager.handle_network_event(&lost, &network).await.unwrap();
    run.manager.tick(&network).await.unwrap();
    assert!(run.truncates().is_empty(), "{:?}", run.truncates());

    let b = run.host.branch(&a, 4, 10, 2).await;
    let reorg = moved(&mut run.sub, &b[9], Some(anchor + 4)).await;
    run.handle(reorg).await;
    assert_eq!(run.truncates(), [anchor + 4]);

    run.manager.stop_sync();
    run.manager.handle_network_event(&lost, &network).await.unwrap();
    run.manager.tick(&network).await.unwrap();
    let on_b = [&a[..4], &b[..]].concat();
    let c = run.host.branch(&on_b, 6, 10, 3).await;
    let reorg = moved(&mut run.sub, &c[9], Some(anchor + 6)).await;
    run.handle(reorg).await;
    run.quiet().await;
    assert_eq!(run.truncates(), [anchor + 4, anchor + 6], "one rewind per reorg");
}

/// PLAN-r1 §2.5: a live reorg the wallets refuse trips the client's fail-stop once; the
/// manager's task runs on, and the rewind is not tried again. The manager was `Syncing` with a
/// batch in flight: after the trip, neither its answers nor a further reorg send or settle a
/// request.
#[tokio::test]
async fn live_reorg_wallet_refusal_trips_fail_stop_once() {
    let _second = tracing::Dispatch::new(Diagnostics(Arc::default()));
    crate::client::SpvFailStop::default().trip("registers the callsite");
    let diagnostics = Arc::new(AtomicUsize::new(0));
    let _counting = tracing::subscriber::set_default(Diagnostics(Arc::clone(&diagnostics)));
    tracing::callsite::rebuild_interest_cache();
    let anchor = Host::anchor_height();
    let host = Host::new().await;
    let (wallet, truncates) = wallet(true);
    wallet.write().await.synced = anchor + 10;
    let mut manager = manager(&host, &wallet).await;
    let a = host.chain(14, 1).await;
    store_filters(&host).await;
    store_filter_headers(&host, anchor + 1, anchor + 14).await;
    let before = {
        let filters = host.storage.filters();
        let filters = filters.read().await;
        filters.load_filters(anchor + 1..anchor + 11).await.unwrap()
    };

    let (_messages, message_receiver) = mpsc::unbounded_channel();
    let events = broadcast::Sender::<SyncEvent>::new(100);
    let network_events = broadcast::Sender::<NetworkEvent>::new(100);
    let shutdown = CancellationToken::new();
    let (progress_sender, mut progress) = watch::channel(manager.progress());
    let mock = Arc::new(MockNetworkManager::new());
    let network: Arc<dyn NetworkManager> = mock.clone();
    let context = SyncManagerTaskContext {
        capped: manager.subscription(&network).await,
        message_receiver,
        sync_event_sender: events.clone(),
        network_event_receiver: network_events.subscribe(),
        network: mock.clone(),
        shutdown: shutdown.clone(),
        progress_sender,
    };
    let task = tokio::spawn(manager.run(context));
    // The `Start` rewind reads the filter headers' tip. The manager then waits for events, so
    // the peers only set its target.
    header_tip(&mut progress, anchor + 14).await;
    let peer = crate::test_utils::test_socket_address(1);
    network_events
        .send(NetworkEvent::PeersUpdated {
            addresses: vec![peer],
            best_height: anchor + 14,
        })
        .unwrap();
    let stored = SyncEvent::FilterHeadersStored {
        start_height: anchor + 11,
        end_height: anchor + 14,
        tip_height: anchor + 14,
    };
    events.send(stored).unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while mock.filter_entry(anchor + 11).is_none() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let entry = mock.filter_entry(anchor + 11);
    assert_eq!(entry.map(|(_, count, _)| count), Some(4));
    tokio::time::sleep(Duration::from_millis(300)).await;
    let asks = mock
        .sent_messages()
        .await
        .into_iter()
        .filter(|m| matches!(m, NetworkMessage::GetCFilters(g) if g.start_height == anchor + 11))
        .count();
    assert_eq!(asks, 1, "the batch is requested once");
    assert_eq!(mock.capped_requests_in_play(), 1, "one request in play");

    mock.clear_sent().await;

    let b = host.branch(&a, 4, 12, 2).await;
    let fail = host.fail();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while !fail.is_tripped() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(fail.is_tripped(), "the refusal trips the fail-stop");
    let reason = fail.reason().unwrap();
    assert!(reason.contains("refused the reorg"), "{reason}");
    for header in &a[10..] {
        let msg = NetworkMessage::CFilter(CFilter {
            filter_type: 0,
            block_hash: core_hash(header),
            filter: FILTER.to_vec(),
        });
        mock.inject(peer, msg).await;
    }
    let on_b = [&a[..4], &b[..]].concat();
    host.branch(&on_b, 6, 12, 3).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(*truncates.lock(), [anchor + 4], "tried once, never again");
    assert_eq!(fail.reason().unwrap(), reason);
    assert_eq!(diagnostics.load(Ordering::Relaxed), 1, "one diagnostic");
    assert!(mock.sent_messages().await.is_empty(), "no message after the trip");
    assert_eq!(mock.capped_requests_in_play(), 0, "the stop returned the credit");
    // The store's lowering removed the rows above the fork before the notice (SB14 §3.7).
    let after = {
        let filters = host.storage.filters();
        let filters = filters.read().await;
        assert_eq!(filters.filter_tip_height().await.unwrap(), anchor + 4);
        filters.load_filters(anchor + 1..anchor + 5).await.unwrap()
    };
    assert_eq!(after, before[..4]);
    assert!(!task.is_finished());
    shutdown.cancel();
    task.await.unwrap().unwrap();
}

/// F1 case A: a reorg above the last notice the manager handled arrives folded into
/// `Advanced`. The frontier of the filters the manager stored past that notice, on the old
/// branch, still rewinds the wallets once, at the fork, and leaves no filter above it.
#[tokio::test]
async fn a_reorg_folded_into_advanced_rewinds_the_wallets_once() {
    let anchor = Host::anchor_height();
    let host = Host::new().await;
    let a = host.chain(4, 1).await;
    let mut run = Run::on(host, false, anchor).await;
    let more = run.host.branch(&a, 4, 4, 1).await;
    let x = [&a[..], &more[..]].concat();
    store_filter_headers(&run.host, anchor + 1, anchor + 8).await;
    run.download(anchor + 8).await;
    run.serve(&x, &vec![FILTER.to_vec(); 8]).await;
    assert_eq!(run.manager.progress.committed_height(), anchor + 8);
    let b = run.host.branch(&x, 6, 8, 2).await;
    let folded = moved(&mut run.sub, &b[7], None).await;
    run.handle(folded).await;
    run.quiet().await;
    assert_eq!(run.truncates(), [anchor + 6]);
    assert_eq!(run.filters().await.1, anchor + 6);
    assert!(run.manager.progress.committed_height() <= anchor + 6);
}

/// F1 case B: during a lag the chain reorgs away from the frontier and back past it. The
/// frontier the manager committed on the branch between still rewinds the wallets once, at
/// the first fork.
#[tokio::test]
async fn a_reorg_away_and_back_during_a_lag_rewinds_the_wallets_at_the_first_fork() {
    let anchor = Host::anchor_height();
    let host = Host::new().await;
    let a = host.chain(4, 1).await;
    let mut run = Run::on(host, false, anchor).await;
    run.host.lag(SubKind::Filters);
    let y = run.host.branch(&a, 4, 4, 2).await;
    store_filter_headers(&run.host, anchor + 1, anchor + 8).await;
    run.download(anchor + 8).await;
    run.serve(&[&a[..], &y[..]].concat(), &vec![FILTER.to_vec(); 8]).await;
    assert_eq!(run.manager.progress.committed_height(), anchor + 8);
    run.host.branch(&a, 4, 6, 1).await;
    let next = resync(&mut run.sub, ResyncWhy::Lag).await;
    run.handle(next).await;
    run.quiet().await;
    assert_eq!(run.truncates(), [anchor + 4]);
}

/// G1: a reorg folded into `Advanced` after a matched block of the old branch reached the
/// wallets, its batch not committed: the frontier of the stored batch rewinds the wallets once,
/// at the fork, and clears the batch, and the filters go on along the new branch.
#[tokio::test]
async fn a_folded_reorg_after_a_matched_block_was_applied_rewinds_the_wallets_once() {
    let anchor = Host::anchor_height();
    let host = Host::new().await;
    let a = host.chain(4, 1).await;
    store_filter_headers(&host, anchor + 1, anchor + 4).await;
    let mut run = Run::on(host, false, anchor + 4).await;
    let paid = Address::dummy(Network::Regtest, 0);
    run.wallet.write().await.paid = Some(paid.script_pubkey());
    let x = run.host.branch(&a, 4, 3, 1).await;
    let filters = [paying(&x[0], &paid), paying(&x[1], &paid), FILTER.to_vec()];
    store_filter_headers_of(&run.host, anchor + 5, &filters).await;
    run.download(anchor + 7).await;
    assert_eq!(run.requests().await, [(anchor + 5, anchor + 7)]);
    let events = run.serve(&x, &filters).await;
    assert_eq!(needed(&events), [anchor + 5, anchor + 6]);
    run.event(SyncEvent::BlockProcessed {
        block_hash: core_hash(&x[0]),
        height: anchor + 5,
        wallets: BTreeSet::from([PAYEE]),
        new_scripts: BTreeMap::new(),
        confirmed_txids: Vec::new(),
    })
    .await;
    assert_eq!(run.manager.progress.committed_height(), anchor + 4, "x[1] is in flight");

    let y = run.host.branch(&a, 4, 6, 2).await;
    let folded = moved(&mut run.sub, &y[5], None).await;
    run.handle(folded).await;
    assert_eq!(run.truncates(), [anchor + 4]);
    assert!(run.manager.active_batches.is_empty());
    store_filter_headers(&run.host, anchor + 5, anchor + 10).await;
    run.event(SyncEvent::FilterHeadersStored {
        start_height: anchor + 5,
        end_height: anchor + 10,
        tip_height: anchor + 10,
    })
    .await;
    assert_eq!(run.requests().await, [(anchor + 5, anchor + 10)]);
    let events = run.serve(&y, &vec![FILTER.to_vec(); 6]).await;
    assert!(needed(&events).is_empty());
    assert_eq!(run.manager.progress.committed_height(), anchor + 10, "no wedge");
    assert_eq!(run.truncates(), [anchor + 4]);
}

/// G3: once the latch has tripped with a batch in flight, a reconnect after the loss of every
/// peer, whose requests the broker forgot, asks for no filter.
#[tokio::test]
async fn after_the_trip_a_reconnect_asks_for_no_filter() {
    let anchor = Host::anchor_height();
    let (mut run, a) = Run::syncing(true).await;
    let b = run.host.branch(&a, 6, 6, 2).await;
    let reorg = moved(&mut run.sub, &b[5], Some(anchor + 6)).await;
    run.handle(reorg).await;
    assert!(run.host.fail().is_tripped());
    let network: Arc<dyn NetworkManager> = run.mock.clone();
    let lost = NetworkEvent::PeersUpdated {
        addresses: Vec::new(),
        best_height: 0,
    };
    run.manager.handle_network_event(&lost, &network).await.unwrap();

    let asked = run.mock.sent_messages().await.len();
    let peers = NetworkEvent::PeersUpdated {
        addresses: vec![crate::test_utils::test_socket_address(1)],
        best_height: anchor + 12,
    };
    run.manager.handle_network_event(&peers, &network).await.unwrap();
    assert_eq!(run.mock.sent_messages().await.len(), asked, "no GetCFilters");
}

/// A `Resync` with no frontier, or one whose block the store does not hold, starts again from
/// the filters' locator, with no wallet call: the batch in flight is released, and the download
/// resumes above the stored filters.
#[tokio::test]
async fn a_resync_with_no_frontier_restarts_from_the_locator() {
    let anchor = Host::anchor_height();
    for frontier in [None, Some(BlockHash::from_byte_array([9; 32]))] {
        let (mut run, a) = Run::syncing(false).await;
        let rows = vec![FILTER.to_vec(); 3];
        run.host.storage.filters().write().await.store_filters(anchor + 3, rows).await.unwrap();
        run.manager.frontier = frontier;
        run.host.lag(SubKind::Filters);
        run.host.branch(&a, 10, 2, 1).await;
        let next = resync(&mut run.sub, ResyncWhy::Lag).await;
        run.handle(next).await;
        assert!(run.truncates().is_empty(), "{frontier:?}: {:?}", run.truncates());
        assert!(run.mock.filter_entry(anchor + 3).is_none());
        assert_eq!(run.requests().await, [(anchor + 6, anchor + 10)]);
    }
}

/// F3: a `Generation` resync never rewinds the wallets: the frontier names a block of the
/// replaced store, and the wallets wait for the open rule. Nothing trips.
#[tokio::test]
async fn a_generation_resync_never_rewinds_the_wallets() {
    let mut run = Run::on(Host::replaceable().await, false, 0).await;
    let a = run.on_a().await;
    assert_eq!(run.manager.frontier, Some(core_hash(&a[9])));
    run.host.replace().await;
    let next = resync(&mut run.sub, ResyncWhy::Generation).await;
    run.handle(next).await;
    assert!(run.truncates().is_empty(), "{:?}", run.truncates());
    assert!(!run.host.fail().is_tripped());
}

/// G5: a replacement that holds the frontier's block again, off its chain. The `Generation`
/// resync still leaves the wallets alone.
#[tokio::test]
async fn a_generation_resync_over_the_frontier_block_never_rewinds_the_wallets() {
    let mut run = Run::on(Host::replaceable().await, false, 0).await;
    let a = run.on_a().await;
    run.host.replace_at(Host::anchor_height()).await;
    assert_eq!(core_hash(&run.host.chain(10, 1).await[9]), core_hash(&a[9]));
    run.host.branch(&a, 4, 8, 2).await;
    let next = resync(&mut run.sub, ResyncWhy::Generation).await;
    run.handle(next).await;
    assert!(run.truncates().is_empty(), "{:?}", run.truncates());
    assert!(!run.host.fail().is_tripped());
}

/// H1: filters of the new branch stored above those of the old one before the manager takes
/// the reorg, folded into `Advanced` or met by a `Resync{Lag}`. The frontier stays on the old
/// branch: the wallets are rewound once, at the fork, the new branch is scanned from the fork
/// up, and the stored filters keep no gap.
async fn new_branch_filters_stored_before_the_notice(lag: bool) {
    let anchor = Host::anchor_height();
    let fork = anchor + 4;
    let host = Host::new().await;
    let a = host.chain(4, 1).await;
    store_filter_headers(&host, anchor + 1, fork).await;
    let rows = vec![FILTER.to_vec(); 4];
    host.storage.filters().write().await.store_filters(anchor + 1, rows).await.unwrap();
    let mut run = Run::on(host, false, fork).await;
    let paid = Address::dummy(Network::Regtest, 0);
    run.wallet.write().await.paid = Some(paid.script_pubkey());
    let x = run.host.branch(&a, 4, 2, 1).await;
    let on_x = [paying(&x[0], &paid), FILTER.to_vec()];
    store_filter_headers_of(&run.host, fork + 1, &on_x).await;
    run.download(fork + 2).await;
    assert_eq!(run.requests().await, [(fork + 1, fork + 2)]);
    assert_eq!(needed(&run.serve(&x, &on_x).await), [fork + 1]);

    if lag {
        run.host.lag(SubKind::Filters);
    }
    let y = run.host.branch(&a, 4, 5, 2).await;
    let mut on_y = vec![FILTER.to_vec(); 5];
    on_y[0] = paying(&y[0], &paid);
    store_filter_headers_of(&run.host, fork + 1, &on_y).await;
    run.event(SyncEvent::FilterHeadersStored {
        start_height: fork + 1,
        end_height: fork + 5,
        tip_height: fork + 5,
    })
    .await;
    assert_eq!(run.requests().await, [(fork + 3, fork + 5)]);
    run.serve(&y[2..], &on_y[2..]).await;
    let next = match lag {
        true => resync(&mut run.sub, ResyncWhy::Lag).await,
        false => moved(&mut run.sub, &y[4], None).await,
    };
    run.handle(next).await;
    assert_eq!(run.truncates(), [fork], "lagged: {lag}");
    assert_eq!(run.requests().await, [(fork + 1, fork + 5)]);
    assert_eq!(needed(&run.serve(&y, &on_y).await), [fork + 1]);
    let (lo, hi, rows) = run.filters().await;
    assert_eq!((lo, hi, rows.len()), (Some(anchor + 1), fork + 5, 9));
}

#[tokio::test]
async fn new_branch_filters_stored_before_a_folded_reorg_rewind_the_wallets_once() {
    new_branch_filters_stored_before_the_notice(false).await;
}

#[tokio::test]
async fn new_branch_filters_stored_before_a_lag_resync_rewind_the_wallets_once() {
    new_branch_filters_stored_before_the_notice(true).await;
}

/// H2: after a restart, the frontier is the stored filters' tip, above the wallets'. A reorg
/// inside the filters kept above them, met by a `Resync{Lag}`, rewinds the wallets once, at its
/// fork.
#[tokio::test]
async fn a_lagged_reorg_inside_filters_above_the_wallets_rewinds_them_once() {
    let anchor = Host::anchor_height();
    let host = Host::new().await;
    let a = host.chain(10, 1).await;
    store_filter_headers(&host, anchor + 1, anchor + 10).await;
    store_filters(&host).await;
    let mut run = Run::on(host, false, anchor + 2).await;
    run.host.lag(SubKind::Filters);
    run.host.branch(&a, 6, 6, 2).await;
    let next = resync(&mut run.sub, ResyncWhy::Lag).await;
    run.handle(next).await;
    assert_eq!(run.truncates(), [anchor + 6]);
}

/// H4: a store error in a rewind comes before the wallet call. Nothing is rewound, and the
/// next notice rewinds the wallets and the manager, once.
#[tokio::test]
async fn a_store_error_in_a_rewind_leaves_it_to_the_next_notice() {
    let anchor = Host::anchor_height();
    let host = Host::new().await;
    let a = host.chain(4, 1).await;
    let mut run = Run::on(host, false, anchor).await;
    let more = run.host.branch(&a, 4, 4, 1).await;
    let x = [&a[..], &more[..]].concat();
    store_filter_headers(&run.host, anchor + 1, anchor + 8).await;
    run.download(anchor + 8).await;
    run.serve(&x, &vec![FILTER.to_vec(); 8]).await;
    assert_eq!(run.manager.progress.stored_height(), anchor + 8);
    let b = run.host.branch(&x, 6, 8, 2).await;
    let folded = moved(&mut run.sub, &b[7], None).await;
    run.manager.filter_storage.read().await.fail.store(true, Ordering::Relaxed);
    let network: Arc<dyn NetworkManager> = run.mock.clone();
    assert!(run.manager.handle_chain_item(folded, &network).await.is_err());
    assert!(run.truncates().is_empty(), "{:?}", run.truncates());

    run.manager.filter_storage.read().await.fail.store(false, Ordering::Relaxed);
    let on_b = [&x[..6], &b[..]].concat();
    let c = run.host.branch(&on_b, 14, 1, 2).await;
    let advanced = moved(&mut run.sub, &c[0], None).await;
    run.handle(advanced).await;
    assert_eq!(run.truncates(), [anchor + 6]);
    assert_eq!(run.manager.progress.stored_height(), anchor + 6);
}

/// D6: a reorg while `Syncing` releases the filter batches in flight above the fork, and the
/// download starts again above the wallets, up to the filter headers the store kept.
#[tokio::test]
async fn a_reorg_while_syncing_releases_batches_above_the_fork_and_restarts() {
    let anchor = Host::anchor_height();
    let (mut run, a) = Run::syncing(false).await;
    let original = run.mock.filter_entry(anchor + 3).unwrap().0;
    let b = run.host.branch(&a, 6, 8, 2).await;
    let reorg = moved(&mut run.sub, &b[7], Some(anchor + 6)).await;
    run.handle(reorg).await;
    assert_eq!(run.truncates(), [anchor + 6]);
    assert_ne!(run.mock.filter_entry(anchor + 3).unwrap().0, original);
    assert_eq!(run.mock.capped_requests_in_play(), 1);
    assert_eq!(run.requests().await, [(anchor + 3, anchor + 6)]);
}

/// F4: filter headers stored on the new branch before the filters manager takes the reorg
/// bound its restarted download, with no new block.
#[tokio::test]
async fn after_a_rewind_filters_continue_to_the_stored_filter_header_tip() {
    let anchor = Host::anchor_height();
    let (mut run, a) = Run::syncing(false).await;
    let b = run.host.branch(&a, 6, 8, 2).await;
    store_filter_headers(&run.host, anchor + 7, anchor + 14).await;
    let reorg = moved(&mut run.sub, &b[7], Some(anchor + 6)).await;
    run.handle(reorg).await;
    assert_eq!(run.requests().await, [(anchor + 3, anchor + 14)]);
}

/// F6: once a refused rewind has tripped the latch, the filters manager stores no filter and
/// needs no block, whatever arrives.
#[tokio::test]
async fn after_the_trip_no_filter_is_stored_and_no_block_is_needed() {
    let anchor = Host::anchor_height();
    let (mut run, a) = Run::syncing(true).await;
    let more = run.host.branch(&a, 10, 2, 1).await;
    let advanced = moved(&mut run.sub, &more[1], None).await;
    run.handle(advanced).await;
    let x = [&a[..], &more[..]].concat();
    let b = run.host.branch(&x, 10, 4, 2).await;
    let reorg = moved(&mut run.sub, &b[3], Some(anchor + 10)).await;
    run.handle(reorg).await;
    assert!(run.host.fail().is_tripped());
    run.mock.clear_sent().await;

    let network: Arc<dyn NetworkManager> = run.mock.clone();
    let peer = crate::test_utils::test_socket_address(1);
    let mut events = Vec::new();
    for header in &a[2..] {
        let msg = NetworkMessage::CFilter(CFilter {
            filter_type: 0,
            block_hash: core_hash(header),
            filter: FILTER.to_vec(),
        });
        events.extend(
            run.manager
                .handle_message(crate::network::PeerRef::mock(peer, 1), msg.into(), &network)
                .await
                .unwrap(),
        );
    }
    let stored = SyncEvent::FilterHeadersStored {
        start_height: anchor + 1,
        end_height: anchor + 10,
        tip_height: anchor + 10,
    };
    events.extend(run.manager.handle_sync_event(&stored, &network).await.unwrap());
    events.extend(run.manager.tick(&network).await.unwrap());
    let filters = run.host.storage.filters();
    assert_eq!(filters.read().await.filter_start_height().await, None, "no filter stored");
    assert!(!events.iter().any(|e| matches!(e, SyncEvent::BlocksNeeded { .. })), "{events:?}");
    assert!(run.mock.sent_messages().await.is_empty());
}

/// The hashes a locator of the block at `tip` holds, from the store's headers: the heights of
/// Core's `LocatorEntries`, ten dense below the tip, then doubling steps, down to the anchor.
async fn expected_locator(host: &Host, tip: u32) -> Vec<BlockHash> {
    let anchor = Host::anchor_height();
    let mut heights: Vec<u32> = (tip - 10..=tip).rev().collect();
    let mut step = 1;
    let mut h = tip - 10;
    while h > anchor + step {
        h -= step;
        heights.push(h);
        step *= 2;
    }
    heights.push(anchor);
    let headers = host.storage.block_headers();
    let headers = headers.read().await;
    let mut hashes = Vec::new();
    for height in heights {
        hashes.push(*headers.get_header(height).await.unwrap().expect("a header").hash());
    }
    hashes
}

/// A commit on the chain stores each scanned wallet's height and locator together: the
/// committed block's hash first, then Core's spacing down to the anchor.
#[tokio::test]
async fn a_commit_advances_the_checkpoint_with_its_locator() {
    let anchor = Host::anchor_height();
    let host = Host::new().await;
    let a = host.chain(30, 1).await;
    store_filter_headers(&host, anchor + 1, anchor + 30).await;
    let mut run = Run::on(host, false, anchor).await;
    run.wallet.write().await.paid = Some(Address::dummy(Network::Regtest, 0).script_pubkey());
    run.download(anchor + 30).await;
    run.serve(&a, &vec![FILTER.to_vec(); 30]).await;
    assert_eq!(run.manager.progress.committed_height(), anchor + 30);

    let locator = expected_locator(&run.host, anchor + 30).await;
    assert_eq!(locator.len(), 16);
    assert_eq!(locator[0], core_hash(&a[29]));
    assert_eq!(locator[11..15], [18, 16, 12, 4].map(|i| core_hash(&a[i])));
    assert_eq!(run.wallet.read().await.checkpoints, [(anchor + 30, Some(locator))]);
}

/// A run whose filter batch matched `a[..6]` and `b[..4]`, `b` forking from `a` at 6, while
/// its pin, from the `Start` before `b`, holds `a`: the `Reorg` to `b` waits on the subscriber.
async fn held() -> (Run, Vec<Header>, Vec<SyncEvent>) {
    let anchor = Host::anchor_height();
    let host = Host::new().await;
    let a = host.chain(10, 1).await;
    let mut run = Run::on(host, false, anchor).await;
    run.wallet.write().await.paid = Some(Address::dummy(Network::Regtest, 0).script_pubkey());
    let b = run.host.branch(&a, 6, 6, 2).await;
    store_filter_headers(&run.host, anchor + 1, anchor + 10).await;
    run.download(anchor + 10).await;
    assert_eq!(run.requests().await, [(anchor + 1, anchor + 10)]);
    let events = run.serve(&[&a[..6], &b[..4]].concat(), &vec![FILTER.to_vec(); 10]).await;
    (run, b, events)
}

/// A batch matched on headers the chain has since left, the notice not yet handled: its
/// commit leaves the wallets where they are, their maturity clock too, and keeps the batch.
#[tokio::test]
async fn a_commit_off_the_pinned_chain_holds_the_checkpoint() {
    let anchor = Host::anchor_height();
    let (run, _, events) = held().await;

    assert!(!events.iter().any(|e| matches!(e, SyncEvent::FiltersSyncComplete { .. })));
    assert_eq!(run.filters().await.1, anchor + 10);
    assert_eq!(run.manager.active_batches.keys().copied().collect::<Vec<_>>(), [anchor + 1]);
    assert_eq!(run.manager.progress.committed_height(), anchor);
    let wallet = run.wallet.read().await;
    assert!(wallet.checkpoints.is_empty(), "{:?}", wallet.checkpoints);
    assert_eq!(wallet.synced, anchor);
    assert_eq!(wallet.last_processed, Some(anchor), "the maturity clock stays");
}

/// A held batch asks for nothing again on a tick. The `Reorg` then rewinds the wallets and
/// drops it, and the wallets advance with the new chain's locator.
#[tokio::test]
async fn a_held_commit_waits_for_the_reorg_and_then_follows_it() {
    let anchor = Host::anchor_height();
    let (mut run, b, _) = held().await;
    let network: Arc<dyn NetworkManager> = run.mock.clone();

    for _ in 0..2 {
        let events = run.manager.tick(&network).await.unwrap();
        assert!(needed(&events).is_empty(), "{events:?}");
        assert_eq!(run.requests().await, []);
        assert_eq!(run.manager.progress.committed_height(), anchor);
        assert_eq!(run.manager.active_batches.keys().copied().collect::<Vec<_>>(), [anchor + 1]);
    }

    let reorg = moved(&mut run.sub, &b[5], Some(anchor + 6)).await;
    run.handle(reorg).await;
    assert_eq!(run.truncates(), [anchor + 6]);
    assert!(run.wallet.read().await.checkpoints.is_empty());
    assert_eq!(run.requests().await, [(anchor + 7, anchor + 10)]);
    let events = run.serve(&b[..4], &vec![FILTER.to_vec(); 4]).await;

    assert!(events.iter().any(|e| matches!(e, SyncEvent::FiltersSyncComplete { .. })));
    let mut locator = expected_locator(&run.host, anchor + 10).await;
    locator.dedup();
    assert_eq!(locator[0], core_hash(&b[3]));
    let wallet = run.wallet.read().await;
    assert_eq!(wallet.checkpoints, [(anchor + 10, Some(locator))]);
    assert_eq!(wallet.last_processed, Some(anchor + 10));
}

/// A manager on a chain whose first notice it hasn't handled has no pin: its commit holds.
#[tokio::test]
async fn a_commit_before_the_first_notice_holds() {
    let anchor = Host::anchor_height();
    let host = Host::new().await;
    let a = host.chain(10, 1).await;
    store_filter_headers(&host, anchor + 1, anchor + 10).await;
    let (wallet, _) = wallet(false);
    {
        let mut wallet = wallet.write().await;
        wallet.synced = anchor;
        wallet.paid = Some(Address::dummy(Network::Regtest, 0).script_pubkey());
    }
    let mut manager = manager(&host, &wallet).await;
    let _sub = manager.take_chain_sub().expect("the manager holds its subscriber");
    let network: Arc<dyn NetworkManager> = Arc::new(MockNetworkManager::new());
    let _sub_filters = manager.subscription(&network).await.unwrap();
    manager.start_download(&network).await.unwrap();
    let stored = SyncEvent::FilterHeadersStored {
        start_height: anchor + 10,
        end_height: anchor + 10,
        tip_height: anchor + 10,
    };
    manager.handle_sync_event(&stored, &network).await.unwrap();
    let peer = crate::test_utils::test_socket_address(1);
    for header in &a {
        let msg = NetworkMessage::CFilter(CFilter {
            filter_type: 0,
            block_hash: core_hash(header),
            filter: FILTER.to_vec(),
        });
        manager
            .handle_message(crate::network::PeerRef::mock(peer, 1), msg.into(), &network)
            .await
            .unwrap();
    }
    assert_eq!(manager.progress.committed_height(), anchor, "the commit holds");
    assert_eq!(manager.active_batches.keys().copied().collect::<Vec<_>>(), [anchor + 1]);
    manager.tick(&network).await.unwrap();

    assert_eq!(manager.progress.committed_height(), anchor);
    let wallet = wallet.read().await;
    assert!(wallet.checkpoints.is_empty(), "{:?}", wallet.checkpoints);
    assert_eq!(wallet.last_processed, Some(anchor));
}

/// A chain input that ends with an error, not a stop, trips the latch with one diagnostic:
/// the pin no longer moves, so a held commit would otherwise wait unseen. A stop trips
/// nothing.
#[tokio::test]
async fn a_failed_chain_input_trips_the_latch_once() {
    failed_chain_input_trips_the_latch_once(|| SubError::WaitOnNoWaitTask).await;
}

/// A refused feed is a failed input too, not a stop.
#[tokio::test]
async fn a_refused_chain_feed_trips_the_latch_once() {
    failed_chain_input_trips_the_latch_once(|| {
        SubError::FeedRefused(dash_chain::Refused::WouldDeadlock)
    })
    .await;
}

async fn failed_chain_input_trips_the_latch_once(error: fn() -> SubError) {
    let _second = tracing::Dispatch::new(Diagnostics(Arc::default()));
    crate::client::SpvFailStop::default().trip("registers the callsite");
    let diagnostics = Arc::new(AtomicUsize::new(0));
    let _counting = tracing::subscriber::set_default(Diagnostics(Arc::clone(&diagnostics)));
    tracing::callsite::rebuild_interest_cache();
    let mut run = Run::new(false).await;
    let (_messages, message_receiver) = mpsc::unbounded_channel();
    let network_events = broadcast::Sender::<NetworkEvent>::new(100);
    let (progress_sender, _progress) = watch::channel(run.manager.progress());
    let context = SyncManagerTaskContext {
        capped: None,
        message_receiver,
        sync_event_sender: broadcast::Sender::<SyncEvent>::new(100),
        network_event_receiver: network_events.subscribe(),
        network: run.mock.clone(),
        shutdown: CancellationToken::new(),
        progress_sender,
    };
    let fail = run.host.fail();

    let mut chain = Some(run.host.subscribe(SubKind::Filters));
    on_chain_item(&mut run.manager, Ok(SubItem::Stop), &mut chain, &context).await;
    assert!(chain.is_none());
    assert!(!fail.is_tripped(), "a stop trips nothing");

    for _ in 0..2 {
        let mut chain = Some(run.host.subscribe(SubKind::Filters));
        let failed = Err(error());
        on_chain_item(&mut run.manager, failed, &mut chain, &context).await;
        assert!(chain.is_none());
    }

    assert!(fail.is_tripped());
    let reason = fail.reason().unwrap();
    assert!(reason.contains("chain input failed"), "{reason}");
    assert_eq!(diagnostics.load(Ordering::Relaxed), 1, "one diagnostic");
}

/// Without a chain the commit advances the wallets by height alone, as before.
#[tokio::test]
async fn a_commit_without_a_chain_advances_the_height_only() {
    let anchor = Host::anchor_height();
    let host = Host::new().await;
    let a = host.chain(10, 1).await;
    store_filter_headers(&host, anchor + 1, anchor + 10).await;
    let (wallet, _) = wallet(false);
    {
        let mut wallet = wallet.write().await;
        wallet.synced = anchor;
        wallet.paid = Some(Address::dummy(Network::Regtest, 0).script_pubkey());
    }
    let mut manager = unchained(&host, &wallet).await;
    let network: Arc<dyn NetworkManager> = Arc::new(MockNetworkManager::new());
    let _sub_filters = manager.subscription(&network).await.unwrap();
    manager.start_download(&network).await.unwrap();
    let stored = SyncEvent::FilterHeadersStored {
        start_height: anchor + 10,
        end_height: anchor + 10,
        tip_height: anchor + 10,
    };
    manager.handle_sync_event(&stored, &network).await.unwrap();
    let peer = crate::test_utils::test_socket_address(1);
    for header in &a {
        let msg = NetworkMessage::CFilter(CFilter {
            filter_type: 0,
            block_hash: core_hash(header),
            filter: FILTER.to_vec(),
        });
        manager
            .handle_message(crate::network::PeerRef::mock(peer, 1), msg.into(), &network)
            .await
            .unwrap();
    }
    manager.tick(&network).await.unwrap();

    assert_eq!(manager.progress.committed_height(), anchor + 10);
    assert_eq!(wallet.read().await.checkpoints, [(anchor + 10, None)]);
}

type Wallets = key_wallet_manager::WalletManager<key_wallet::wallet::ManagedWalletInfo>;

const MNEMONICS: [&str; 3] = [
    "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about",
    "legal winner thank year wave sausage worth useful legal winner thank yellow",
    "letter advice cage absurd amount doctor acoustic avoid letter advice cage above",
];

/// What a rewind may change in one wallet.
#[derive(Debug, PartialEq)]
struct WalletState {
    chain_lock: Option<u32>,
    txids: BTreeSet<dashcore::Txid>,
    utxos: BTreeSet<OutPoint>,
    synced_height: u32,
    last_processed_height: u32,
    finality_floor: u32,
    balance: u64,
}

fn wallet_state(wallets: &Wallets, wallet_id: &WalletId) -> WalletState {
    use key_wallet::wallet::managed_wallet_info::wallet_info_interface::WalletInfoInterface;
    let info = wallets.get_wallet_info(wallet_id).expect("wallet info");
    WalletState {
        chain_lock: info.last_applied_chain_lock().map(|chain_lock| chain_lock.block_height),
        txids: info.transaction_history().iter().map(|record| record.txid).collect(),
        utxos: info.utxos().iter().map(|utxo| utxo.outpoint).collect(),
        synced_height: info.synced_height(),
        last_processed_height: info.last_processed_height(),
        finality_floor: info.finality_floor(),
        balance: info.balance().total(),
    }
}

/// Real wallets, one per mnemonic and sorted by id, each paid in the block of `a` at
/// `paid_at` above the anchor and synced to `synced` above it.
async fn real_wallets(a: &[Header], paid_at: &[u32], synced: &[u32]) -> (Wallets, Vec<WalletId>) {
    use key_wallet::wallet::managed_wallet_info::wallet_info_interface::WalletInfoInterface;
    let anchor = Host::anchor_height();
    let mut wallets = Wallets::new(Network::Testnet);
    let mut ids: Vec<WalletId> = MNEMONICS[..paid_at.len()]
        .iter()
        .map(|mnemonic| {
            wallets
                .create_wallet_from_mnemonic(
                    mnemonic,
                    0,
                    key_wallet::wallet::initialization::WalletAccountCreationOptions::Default,
                )
                .expect("wallet")
        })
        .collect();
    ids.sort();
    for ((id, &paid), &synced) in ids.iter().zip(paid_at).zip(synced) {
        let addr = wallets.get_wallet_info(id).unwrap().monitored_addresses()[0].clone();
        let header = &a[paid as usize - 1];
        let block = Block {
            header: header_from_base(header.raw()),
            txdata: vec![Transaction::dummy(&addr, 0..0, &[100_000 + u64::from(paid)])],
        };
        let wallet_ids = BTreeSet::from([*id]);
        let result = wallets
            .process_block_for_wallets(&block, core_hash(header), anchor + paid, &wallet_ids)
            .await;
        assert!(result.relevant_txids().next().is_some(), "the block pays {id:?}");
        wallets.update_wallet_last_processed_height(id, anchor + synced);
        wallets.update_wallet_synced_height(id, anchor + synced);
    }
    (wallets, ids)
}

/// A filters manager following `host`'s chain for `wallets`, its first `Resync` handled.
async fn real_run(
    host: &Host,
    wallets: Wallets,
) -> (
    FiltersManager<PersistentBlockHeaderStorage, PersistentFilterHeaderStorage, Faulty, Wallets>,
    ChainSub,
    Arc<RwLock<Wallets>>,
) {
    let wallets = Arc::new(RwLock::new(wallets));
    let mut manager = unchained(host, &wallets).await.with_chain(Some((
        host.subscribe(SubKind::Filters),
        host.fail(),
        host.reanchor(),
    )));
    let mut sub = manager.take_chain_sub().expect("the manager holds its subscriber");
    let network: Arc<dyn NetworkManager> = Arc::new(MockNetworkManager::new());
    let start = resync(&mut sub, ResyncWhy::Start).await;
    manager.handle_chain_item(start, &network).await.unwrap();
    (manager, sub, wallets)
}

/// PLAN-r1 §2.5, rules 2-4: three wallets above a reorg's fork, of which only the last checked
/// has a finality floor above it, raised by a noted ChainLock over its applied one below the
/// fork. The one rewind is refused: one diagnostic, the latch tripped, and no wallet changed,
/// the locked one keeping its ChainLock. A further reorg tries nothing.
#[tokio::test]
async fn a_refused_reorg_changes_no_wallet_and_trips_once() {
    use key_wallet::wallet::managed_wallet_info::wallet_info_interface::WalletInfoInterface;
    let _second = tracing::Dispatch::new(Diagnostics(Arc::default()));
    crate::client::SpvFailStop::default().trip("registers the callsite");
    let diagnostics = Arc::new(AtomicUsize::new(0));
    let _counting = tracing::subscriber::set_default(Diagnostics(Arc::clone(&diagnostics)));
    tracing::callsite::rebuild_interest_cache();
    let anchor = Host::anchor_height();
    let host = Host::new().await;
    let a = host.chain(10, 1).await;
    let (mut wallets, ids) = real_wallets(&a, &[7, 8, 9], &[10, 10, 10]).await;
    let locked = ids[2];
    let info = wallets.get_wallet_info_mut(&locked).unwrap();
    info.apply_chain_lock(ChainLock::dummy(anchor + 5));
    info.note_chain_lock_height(anchor + 10);
    info.update_synced_height(anchor + 10);
    let before: Vec<_> = ids.iter().map(|id| wallet_state(&wallets, id)).collect();
    assert_eq!((before[2].chain_lock, before[2].finality_floor), (Some(anchor + 5), anchor + 10));
    assert!(before[..2].iter().all(|state| state.finality_floor < anchor + 6));
    let (mut manager, mut sub, wallets) = real_run(&host, wallets).await;
    let mut events = wallets.read().await.subscribe_events();
    let network: Arc<dyn NetworkManager> = Arc::new(MockNetworkManager::new());

    let b = host.branch(&a, 6, 6, 2).await;
    let reorg = moved(&mut sub, &b[5], Some(anchor + 6)).await;
    manager.handle_chain_item(reorg, &network).await.unwrap();

    let fail = host.fail();
    assert!(fail.is_tripped(), "the refusal trips the fail-stop");
    let reason = fail.reason().unwrap();
    assert!(reason.contains("refused the reorg"), "{reason}");
    let on_b = [&a[..6], &b[..]].concat();
    let c = host.branch(&on_b, 4, 10, 3).await;
    let reorg = moved(&mut sub, &c[9], Some(anchor + 4)).await;
    manager.handle_chain_item(reorg, &network).await.unwrap();
    let after: Vec<_> = {
        let wallets = wallets.read().await;
        ids.iter().map(|id| wallet_state(&wallets, id)).collect()
    };
    assert_eq!(after, before, "no wallet changed");
    assert_eq!(after[2].chain_lock, Some(anchor + 5), "the ChainLock marker is kept");
    assert!(events.try_recv().is_err(), "no wallet event");
    assert_eq!(fail.reason().unwrap(), reason);
    assert_eq!(diagnostics.load(Ordering::Relaxed), 1, "one diagnostic");
}

/// PLAN-r1 §2.5, Q4: a reorg that disconnects four blocks rewinds the wallets once: one
/// `ChainTruncated` for the wallet above the fork, which keeps its ChainLock at or below the
/// fork, and none for the wallets at and below it.
#[tokio::test]
async fn a_reorg_truncates_each_wallet_above_the_fork_once() {
    use key_wallet::wallet::managed_wallet_info::wallet_info_interface::WalletInfoInterface;
    let anchor = Host::anchor_height();
    let host = Host::new().await;
    let a = host.chain(10, 1).await;
    let (mut wallets, ids) = real_wallets(&a, &[8, 5, 2], &[10, 6, 3]).await;
    let above = ids[0];
    wallets.get_wallet_info_mut(&above).unwrap().apply_chain_lock(ChainLock::dummy(anchor + 4));
    let before: Vec<_> = ids.iter().map(|id| wallet_state(&wallets, id)).collect();
    let (mut manager, mut sub, wallets) = real_run(&host, wallets).await;
    let mut events = wallets.read().await.subscribe_events();
    let network: Arc<dyn NetworkManager> = Arc::new(MockNetworkManager::new());

    let b = host.branch(&a, 6, 6, 2).await;
    let reorg = moved(&mut sub, &b[5], Some(anchor + 6)).await;
    manager.handle_chain_item(reorg, &network).await.unwrap();

    assert!(!host.fail().is_tripped());
    let mut truncated = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let WalletEvent::ChainTruncated {
            wallet_id,
            height,
            txids,
            reset,
            ..
        } = event
        {
            truncated.push((wallet_id, height, txids.len(), reset));
        }
    }
    assert_eq!(truncated, [(above, anchor + 6, 1, false)], "one event, for the wallet above");
    let wallets = wallets.read().await;
    let after = wallet_state(&wallets, &above);
    assert_eq!(after.chain_lock, Some(anchor + 4), "a reorg rewind keeps the ChainLock");
    assert_eq!((after.last_processed_height, after.synced_height), (anchor + 6, anchor + 6));
    assert!(after.txids.is_empty() && after.balance == 0, "{after:?}");
    for (id, state) in ids.iter().zip(&before).skip(1) {
        assert_eq!(&wallet_state(&wallets, id), state);
    }
}

/// N1: a batch asked for and validated on one branch, and stored once the chain is back on the
/// frontier's, leaves the frontier where it is: the batch doesn't descend from it on the stored
/// chain.
#[tokio::test]
async fn a_batch_off_the_stored_chain_never_raises_the_frontier() {
    let (mut run, y, z) = branches_with_filters_in_flight(false).await;
    let frontier = run.manager.frontier;
    run.receive_filters(&y, &vec![FILTER.to_vec(); y.len()]).await;
    assert_eq!(run.manager.frontier, frontier);
    let next = moved(&mut run.sub, &z[2], None).await;
    run.handle(next).await;
    assert_restarted_on_winner(&run, true).await;
}

async fn branches_with_filters_in_flight(first_batch: bool) -> (Run, Vec<Header>, Vec<Header>) {
    let anchor = Host::anchor_height();
    let fork = anchor + 4;
    let host = Host::new().await;
    let (mut run, a) = if first_batch {
        // The wallet starts above the first pin, with no filter locator or frontier.
        let run = Run::on(host, false, fork).await;
        assert_eq!(run.manager.frontier, None);
        let a = run.host.chain(4, 1).await;
        (run, a)
    } else {
        let a = host.chain(4, 1).await;
        let rows = vec![FILTER.to_vec(); 4];
        host.storage.filters().write().await.store_filters(anchor + 1, rows).await.unwrap();
        let run = Run::on(host, false, fork).await;
        assert_eq!(run.manager.frontier, Some(core_hash(&a[3])));
        (run, a)
    };
    store_filter_headers(&run.host, anchor + 1, fork).await;
    let y = run.host.branch(&a, 4, 2, 2).await;
    store_filter_headers(&run.host, fork + 1, fork + 2).await;
    run.download(fork + 2).await;
    assert_eq!(run.requests().await, [(fork + 1, fork + 2)]);
    let z = run.host.branch(&a, 4, 3, 3).await;
    store_filter_headers(&run.host, fork + 1, fork + 2).await;
    (run, y, z)
}

async fn assert_restarted_on_winner(run: &Run, had_filters: bool) {
    let anchor = Host::anchor_height();
    let fork = anchor + 4;
    assert_eq!(run.manager.progress.stored_height(), fork);
    let (lo, hi, rows) = run.filters().await;
    if had_filters {
        assert_eq!((lo, hi, rows.len()), (Some(anchor + 1), fork, 4));
    } else {
        assert_eq!((lo, rows.len()), (None, 0));
    }
    assert_eq!(run.requests().await, [(fork + 1, fork + 2)]);
}

async fn receive_losing_filters_after_notice(first_batch: bool) -> Run {
    let (mut run, y, z) = branches_with_filters_in_flight(first_batch).await;
    let next = moved(&mut run.sub, &z[2], None).await;
    run.handle(next).await;
    let frontier = run.manager.frontier;
    run.receive_filters(&y, &vec![FILTER.to_vec(); y.len()]).await;
    assert_eq!(run.manager.progress.stored_height(), Host::anchor_height() + 6);
    assert_eq!(run.manager.frontier, frontier);
    run
}

#[tokio::test]
async fn a_tick_rewinds_filters_received_after_the_last_notice() {
    let mut run = receive_losing_filters_after_notice(false).await;
    let network: Arc<dyn NetworkManager> = run.mock.clone();
    run.manager.tick(&network).await.unwrap();
    assert_restarted_on_winner(&run, true).await;
}

#[tokio::test]
async fn a_failed_pending_cut_is_retried() {
    let mut run = receive_losing_filters_after_notice(false).await;
    let network: Arc<dyn NetworkManager> = run.mock.clone();
    run.manager.filter_storage.read().await.fail.store(true, Ordering::Relaxed);
    assert!(run.manager.tick(&network).await.is_err());
    assert_eq!(run.filters().await.1, Host::anchor_height() + 6);
    assert!(run.truncates().is_empty());

    run.manager.filter_storage.read().await.fail.store(false, Ordering::Relaxed);
    run.manager.tick(&network).await.unwrap();
    assert_restarted_on_winner(&run, true).await;
}

#[tokio::test]
async fn a_failed_notice_leaves_its_pending_cut_for_the_tick() {
    let (mut run, y, z) = branches_with_filters_in_flight(false).await;
    run.receive_filters(&y, &vec![FILTER.to_vec(); y.len()]).await;
    let next = moved(&mut run.sub, &z[2], None).await;
    let network: Arc<dyn NetworkManager> = run.mock.clone();
    run.manager.filter_storage.read().await.fail.store(true, Ordering::Relaxed);
    assert!(run.manager.handle_chain_item(next, &network).await.is_err());
    assert_eq!(run.filters().await.1, Host::anchor_height() + 6);
    assert!(run.truncates().is_empty());

    run.manager.filter_storage.read().await.fail.store(false, Ordering::Relaxed);
    run.manager.tick(&network).await.unwrap();
    assert_restarted_on_winner(&run, true).await;
}

#[tokio::test]
async fn a_first_off_chain_batch_leaves_no_frontier_or_stale_rows() {
    let mut run = receive_losing_filters_after_notice(true).await;
    let network: Arc<dyn NetworkManager> = run.mock.clone();
    run.manager.tick(&network).await.unwrap();
    assert_restarted_on_winner(&run, false).await;
    assert_eq!(run.manager.frontier, None);
}

/// N4: a `Resync` whose filters' locator is above its pin's tip, the store having moved on,
/// keeps the locator's block as the frontier, not none.
#[tokio::test]
async fn a_locator_above_the_pins_tip_is_the_frontier() {
    let anchor = Host::anchor_height();
    let host = Host::new().await;
    let a = host.chain(4, 1).await;
    let filters = host.storage.filters();
    filters.write().await.store_filters(anchor + 1, vec![FILTER.to_vec(); 4]).await.unwrap();
    let (wallet, _) = wallet(false);
    wallet.write().await.synced = anchor + 6;
    let mut manager = manager(&host, &wallet).await;
    let mut sub = manager.take_chain_sub().expect("the manager holds its subscriber");
    let start = resync(&mut sub, ResyncWhy::Start).await;
    let more = host.branch(&a, 4, 2, 1).await;
    filters.write().await.store_filters(anchor + 5, vec![FILTER.to_vec(); 2]).await.unwrap();
    let network: Arc<dyn NetworkManager> = Arc::new(MockNetworkManager::new());
    manager.handle_chain_item(start, &network).await.unwrap();
    assert_eq!(manager.frontier, Some(core_hash(&more[1])));
}

#[tokio::test]
async fn a_pending_keep_cut_never_calls_the_wallets() {
    use key_wallet::wallet::managed_wallet_info::wallet_info_interface::WalletInfoInterface;
    let anchor = Host::anchor_height();
    let host = Host::new().await;
    let common = host.chain(4, 1).await;
    let fork = anchor + 4;
    let (mut wallets, ids) = real_wallets(&common, &[3, 1], &[4, 0]).await;
    wallets.get_wallet_info_mut(&ids[0]).unwrap().apply_chain_lock(ChainLock::dummy(fork - 1));
    let before = wallet_state(&wallets, &ids[0]);
    let (mut manager, mut sub, wallets) = real_run(&host, wallets).await;
    let mut events = wallets.read().await.subscribe_events();
    let mock = Arc::new(MockNetworkManager::new());
    let network: Arc<dyn NetworkManager> = mock.clone();
    let mut capped = manager.subscription(&network).await.unwrap();
    let y = host.branch(&common, 4, 2, 2).await;
    let losing = [common.clone(), y].concat();
    store_filter_headers(&host, anchor + 1, fork + 2).await;
    manager.start_download(&network).await.unwrap();
    manager
        .handle_sync_event(
            &SyncEvent::FilterHeadersStored {
                start_height: anchor + 1,
                end_height: fork + 2,
                tip_height: fork + 2,
            },
            &network,
        )
        .await
        .unwrap();
    let z = host.branch(&common, 4, 3, 3).await;
    store_filter_headers(&host, fork + 1, fork + 2).await;
    manager.handle_chain_item(moved(&mut sub, &z[2], None).await, &network).await.unwrap();
    for header in &losing {
        let msg = NetworkMessage::CFilter(CFilter {
            filter_type: 0,
            block_hash: core_hash(header),
            filter: FILTER.to_vec(),
        });
        let reply = mock.capped_reply(&mut capped, msg).await;
        manager.handle_capped(reply, &network).await.unwrap();
    }
    assert_eq!(manager.progress.stored_height(), fork + 2);
    mock.clear_sent().await;
    manager.tick(&network).await.unwrap();
    assert!(!host.fail().is_tripped());
    assert_eq!(wallet_state(&*wallets.read().await, &ids[0]), before);
    while let Ok(event) = events.try_recv() {
        assert!(!matches!(event, WalletEvent::ChainTruncated { .. }));
    }
    assert_eq!(host.storage.filters().read().await.filter_start_height().await, None);
    assert!(mock
        .sent_messages()
        .await
        .iter()
        .any(|m| matches!(m, NetworkMessage::GetCFilters(req)
        if req.start_height == anchor + 1 && req.stop_hash == core_hash(&z[1]))));
}

// The filters end two blocks below the common fork. The wallet's floor is on that common chain.
async fn scan_above_kept_rows(notice_first: bool) -> (Run, Vec<Header>) {
    let anchor = Host::anchor_height();
    let host = Host::new().await;
    let a = host.chain(4, 1).await;
    host.storage
        .filters()
        .write()
        .await
        .store_filters(anchor + 1, vec![FILTER.to_vec(); 2])
        .await
        .unwrap();
    let mut run = Run::on(host, false, anchor + 2).await;
    run.wallet.write().await.lock_height = anchor + 4;
    let y = run.host.branch(&a, 4, 2, 2).await;
    if !notice_first {
        let notice = moved(&mut run.sub, &y[1], None).await;
        run.handle(notice).await;
    }
    store_filter_headers(&run.host, anchor + 1, anchor + 6).await;
    run.download(anchor + 6).await;
    assert_eq!(run.requests().await, [(anchor + 3, anchor + 6)]);
    let z = run.host.branch(&a, 4, 3, 3).await;
    store_filter_headers(&run.host, anchor + 5, anchor + 6).await;
    if notice_first {
        let notice = moved(&mut run.sub, &z[2], None).await;
        run.handle(notice).await;
    }
    let losing = [&a[2..], &y].concat();
    run.receive_filters(&losing, &vec![FILTER.to_vec(); 4]).await;
    assert_eq!(run.filters().await.1, anchor + 6);
    (run, z)
}

#[tokio::test]
async fn a_pending_cut_folded_into_a_reorg_truncates_wallets_at_the_notice_fork() {
    let anchor = Host::anchor_height();
    let (mut run, z) = scan_above_kept_rows(false).await;
    let notice = moved(&mut run.sub, &z[2], Some(anchor + 4)).await;
    run.handle(notice).await;
    assert_eq!(run.truncates(), [anchor + 4]);
    assert!(!run.host.fail().is_tripped());
    assert_eq!(run.filters().await.1, anchor + 2);
}

#[tokio::test]
async fn a_pending_cut_between_a_chainlock_and_the_fork_never_refuses() {
    let (mut run, _) = scan_above_kept_rows(true).await;
    let network: Arc<dyn NetworkManager> = run.mock.clone();
    run.manager.tick(&network).await.unwrap();
    assert!(!run.host.fail().is_tripped());
    assert!(run.truncates().is_empty());
    assert_eq!(run.filters().await.1, Host::anchor_height() + 2);
}

#[tokio::test]
async fn a_pending_cut_holds_commits() {
    let anchor = Host::anchor_height();
    let (mut run, a) = Run::syncing(false).await;
    run.wallet.write().await.paid = Some(Address::dummy(Network::Regtest, 0).script_pubkey());
    run.host.branch(&a, 6, 6, 2).await;
    store_filter_headers(&run.host, anchor + 7, anchor + 10).await;
    run.receive_filters(&a[2..], &vec![FILTER.to_vec(); 8]).await;
    assert!(run.wallet.read().await.checkpoints.is_empty());
    assert_eq!(run.manager.progress.committed_height(), anchor + 2);
    assert_eq!(run.filters().await.1, anchor + 10);
    let network: Arc<dyn NetworkManager> = run.mock.clone();
    run.manager.tick(&network).await.unwrap();
    assert_eq!(run.filters().await.0, None);
    assert_eq!(run.requests().await, [(anchor + 3, anchor + 10)]);
}

#[tokio::test]
async fn an_unplaced_resync_keeps_a_pending_reorg_wallet_fork() {
    let anchor = Host::anchor_height();
    let (mut run, a) = Run::syncing(false).await;
    let z = run.host.branch(&a, 1, 11, 2).await;
    store_filter_headers(&run.host, anchor + 2, anchor + 10).await;
    run.receive_filters(&a[2..], &vec![FILTER.to_vec(); 8]).await;
    assert_eq!(run.manager.frontier, None);
    let network: Arc<dyn NetworkManager> = run.mock.clone();
    let notice = moved(&mut run.sub, &z[10], Some(anchor + 1)).await;
    run.manager.filter_storage.read().await.fail.store(true, Ordering::Relaxed);
    assert!(run.manager.handle_chain_item(notice, &network).await.is_err());
    assert!(run.truncates().is_empty());
    run.manager.filter_storage.read().await.fail.store(false, Ordering::Relaxed);
    run.host.lag(SubKind::Filters);
    let next = resync(&mut run.sub, ResyncWhy::Lag).await;
    run.handle(next).await;
    assert_eq!(run.truncates(), [anchor + 1]);
    assert!(run.manager.rewind_pending_cut(&network).await.unwrap().is_none());
}

#[tokio::test]
async fn a_retried_cut_pays_the_wallet_fork_once() {
    let anchor = Host::anchor_height();
    let (mut run, z) = scan_above_kept_rows(false).await;
    let notice = moved(&mut run.sub, &z[2], Some(anchor + 4)).await;
    let network: Arc<dyn NetworkManager> = run.mock.clone();
    run.manager.filter_storage.read().await.fail_tip.store(true, Ordering::Relaxed);
    assert!(run.manager.handle_chain_item(notice, &network).await.is_err());
    assert_eq!(run.truncates(), [anchor + 4]);
    assert!(run.manager.rewind_pending_cut(&network).await.unwrap().is_some());
    assert_eq!(run.truncates(), [anchor + 4]);
}

#[tokio::test]
async fn a_retried_keep_cut_restores_its_frontier() {
    let anchor = Host::anchor_height();
    let host = Host::new().await;
    let mut run = Run::on(host, false, anchor).await;
    let a = run.host.chain(4, 1).await;
    store_filter_headers(&run.host, anchor + 1, anchor + 4).await;
    run.download(anchor + 4).await;
    run.serve(&a, &vec![FILTER.to_vec(); 4]).await;
    let kept = Some(core_hash(&a[3]));
    assert_eq!(run.manager.frontier, kept);
    let y = run.host.branch(&a, 4, 2, 2).await;
    store_filter_headers(&run.host, anchor + 5, anchor + 6).await;
    run.event(SyncEvent::FilterHeadersStored {
        start_height: anchor + 5,
        end_height: anchor + 6,
        tip_height: anchor + 6,
    })
    .await;
    run.host.branch(&a, 4, 3, 3).await;
    store_filter_headers(&run.host, anchor + 5, anchor + 6).await;
    run.receive_filters(&y, &vec![FILTER.to_vec(); 2]).await;
    let network: Arc<dyn NetworkManager> = run.mock.clone();
    run.manager.filter_storage.read().await.fail_tip.store(true, Ordering::Relaxed);
    assert!(run.manager.tick(&network).await.is_err());
    assert_eq!(run.manager.frontier, kept);
    run.manager.tick(&network).await.unwrap();
    assert_eq!(run.manager.frontier, kept);
    assert_eq!(run.filters().await.1, anchor + 4);
}

#[tokio::test]
async fn a_tick_rewind_on_an_empty_store_leaves_no_frontier() {
    let mut run = receive_losing_filters_after_notice(true).await;
    let network: Arc<dyn NetworkManager> = run.mock.clone();
    run.manager.tick(&network).await.unwrap();
    assert_eq!(run.filters().await.0, None);
    assert_eq!(run.manager.frontier, None);
}

#[tokio::test]
async fn a_first_batch_under_a_deep_reorg_rewinds_wallets_to_the_true_fork() {
    let anchor = Host::anchor_height();
    let host = Host::new().await;
    let common = host.chain(2, 1).await;
    let mut run = Run::on(host, false, anchor + 5).await;
    let y = run.host.branch(&common, 2, 5, 2).await;
    {
        let mut wallet = run.wallet.write().await;
        wallet.paid = Some(Address::dummy(Network::Regtest, 0).script_pubkey());
        wallet.locator = Some(vec![core_hash(&y[2]), core_hash(&common[1])]);
    }
    store_filter_headers(&run.host, anchor + 1, anchor + 7).await;
    run.download(anchor + 7).await;
    assert_eq!(run.requests().await, [(anchor + 6, anchor + 7)]);
    let z = run.host.branch(&common, 2, 6, 3).await;
    store_filter_headers(&run.host, anchor + 3, anchor + 7).await;
    run.receive_filters(&y[3..], &vec![FILTER.to_vec(); 2]).await;
    let folded = moved(&mut run.sub, &z[5], None).await;
    run.handle(folded).await;
    assert_eq!(run.truncates(), [anchor + 2]);
    assert_eq!(run.filters().await.0, None);
    assert_eq!(run.wallet.read().await.synced, anchor + 2);
    assert_eq!(run.requests().await, [(anchor + 3, anchor + 7)]);
}

#[tokio::test]
async fn an_applied_block_left_by_a_folded_flip_is_truncated() {
    let anchor = Host::anchor_height();
    let host = Host::new().await;
    let common = host.chain(4, 1).await;
    host.storage
        .filters()
        .write()
        .await
        .store_filters(anchor + 1, vec![FILTER.to_vec(); 4])
        .await
        .unwrap();
    store_filter_headers(&host, anchor + 1, anchor + 4).await;
    let mut run = Run::on(host, false, anchor + 4).await;
    let paid = Address::dummy(Network::Regtest, 0);
    run.wallet.write().await.paid = Some(paid.script_pubkey());
    let y = run.host.branch(&common, 4, 2, 2).await;
    let filters = [paying(&y[0], &paid), FILTER.to_vec()];
    store_filter_headers_of(&run.host, anchor + 5, &filters).await;
    run.download(anchor + 6).await;
    let z = run.host.branch(&common, 4, 3, 3).await;
    store_filter_headers_of(&run.host, anchor + 5, &filters).await;
    let events = run.receive_filters(&y, &filters).await;
    assert_eq!(needed(&events), [anchor + 5]);
    assert_eq!(run.manager.frontier, Some(core_hash(&common[3])));

    let on_y = [&common[..], &y[..]].concat();
    run.host.branch(&on_y, 6, 2, 2).await;
    let processed = run.apply_block(&y[0], anchor + 5).await;
    run.event(processed).await;
    assert!(run.manager.applied.lock().await.contains(&(anchor + 5, core_hash(&y[0]))));
    let on_z = [&common[..], &z[..]].concat();
    let win = run.host.branch(&on_z, 7, 2, 3).await;
    let folded = moved(&mut run.sub, &win[1], None).await;
    run.handle(folded).await;
    assert_eq!(run.truncates(), [anchor + 4]);
    assert_eq!(run.filters().await.1, anchor + 4);
    let extension = run.host.branch(&[&on_z[..], &win[..]].concat(), 9, 1, 3).await;
    let next = moved(&mut run.sub, &extension[0], None).await;
    run.handle(next).await;
    assert_eq!(run.truncates(), [anchor + 4]);
}

#[tokio::test]
async fn a_delayed_processed_event_preserves_the_paid_wallet_fork() {
    let anchor = Host::anchor_height();
    let (mut run, a) = Run::syncing(false).await;
    run.wallet.write().await.paid = Some(Address::dummy(Network::Regtest, 0).script_pubkey());
    let processed = run.apply_block(&a[9], anchor + 10).await;
    let z = run.host.branch(&a, 9, 2, 2).await;
    store_filter_headers(&run.host, anchor + 10, anchor + 11).await;
    let notice = moved(&mut run.sub, &z[1], Some(anchor + 9)).await;
    run.handle(notice).await;
    assert_eq!(run.truncates(), [anchor + 9]);
    run.event(processed).await;
    assert!(run.manager.applied.lock().await.is_empty(), "the truncate covered this application");

    let winner = [&a[..9], &z].concat();
    run.serve(&winner[2..], &vec![FILTER.to_vec(); 9]).await;
    assert_eq!(run.wallet.read().await.synced, anchor + 11);
    run.wallet.write().await.lock_height = anchor + 11;
    let next = run.host.branch(&winner, 11, 1, 3).await;
    let notice = moved(&mut run.sub, &next[0], None).await;
    run.handle(notice).await;
    assert_eq!(run.truncates(), [anchor + 9]);
    assert!(!run.host.fail().is_tripped());
}

#[tokio::test]
async fn a_seed_before_start_resync_preserves_the_stored_locator_check() {
    let anchor = Host::anchor_height();
    // Preserve the old rows and their real locator as they were at shutdown.
    let old = Host::new().await;
    let a = old.chain(7, 1).await;
    let filters = old.storage.filters();
    filters.write().await.store_filters(anchor + 3, vec![FILTER.to_vec(); 5]).await.unwrap();
    assert_eq!(filters.read().await.locator().await.unwrap(), Some((core_hash(&a[6]), anchor + 7)));

    let host = Host::new().await;
    host.send(&a).await;
    host.branch(&a, 4, 4, 2).await;
    store_filter_headers(&host, anchor + 1, anchor + 8).await;
    let (wallet, calls) = wallet(false);
    {
        let mut wallet = wallet.write().await;
        wallet.paid = Some(Address::dummy(Network::Regtest, 0).script_pubkey());
        wallet.synced = anchor + 2;
        wallet.locator = Some(vec![core_hash(&a[1])]);
    }
    let mut manager = manager(&host, &wallet).await;
    manager.filter_storage.write().await.inner =
        PersistentFilterStorage::new(old.storage.store().clone());
    let mut sub = manager.take_chain_sub().unwrap();
    let start = resync(&mut sub, ResyncWhy::Start).await;
    let network: Arc<dyn NetworkManager> = Arc::new(MockNetworkManager::new());
    let _sub_filters = manager.subscription(&network).await.unwrap();
    manager.start_download(&network).await.unwrap();
    assert_eq!(manager.frontier, None);
    assert_eq!(filters.read().await.filter_tip_height().await.unwrap(), anchor + 7);
    manager.handle_chain_item(start, &network).await.unwrap();
    assert_eq!(filters.read().await.filter_tip_height().await.unwrap(), anchor + 4);
    assert_eq!(manager.frontier, Some(core_hash(&a[3])));
    assert!(calls.lock().is_empty());
}

async fn pay_seed_after_folded_notice(during_rewind: bool) -> (Run, Vec<Header>) {
    let anchor = Host::anchor_height();
    let host = Host::new().await;
    let common = host.chain(2, 1).await;
    let mut run = Run::on(host, false, anchor + 5).await;
    let y = run.host.branch(&common, 2, 5, 2).await;
    let z = run.host.branch(&common, 2, 6, 3).await;
    let folded = moved(&mut run.sub, &z[5], None).await;
    run.handle(folded).await;
    {
        let mut wallet = run.wallet.write().await;
        wallet.paid = Some(Address::dummy(Network::Regtest, 0).script_pubkey());
        wallet.locator = Some(vec![core_hash(&y[2])]);
    }
    store_filter_headers(&run.host, anchor + 1, anchor + 8).await;
    if during_rewind {
        run.manager.set_state(crate::sync::SyncState::Syncing);
        run.host.lag(SubKind::Filters);
        let lag = resync(&mut run.sub, ResyncWhy::Lag).await;
        run.handle(lag).await;
    } else {
        run.download(anchor + 8).await;
    }
    let network: Arc<dyn NetworkManager> = run.mock.clone();
    // Probe the pending rewind before permitting a commit or a wallet truncate.
    run.manager.filter_storage.read().await.fail.store(true, Ordering::Relaxed);
    assert!(run.manager.rewind_pending_cut(&network).await.is_err(), "the seed owes a rewind");
    run.manager.filter_storage.read().await.fail.store(false, Ordering::Relaxed);
    run.receive_filters(&z[3..], &vec![FILTER.to_vec(); 3]).await;
    assert!(run.wallet.read().await.checkpoints.is_empty());
    assert_eq!(run.manager.progress.committed_height(), anchor + 5);
    run.manager.tick(&network).await.unwrap();
    assert_eq!(run.truncates(), [anchor + 2]);
    assert_eq!(run.wallet.read().await.locator, Some(vec![core_hash(&y[2])]));
    (run, z)
}

async fn check_seed_after_folded_notice(during_rewind: bool) {
    let anchor = Host::anchor_height();
    let (mut run, z) = pay_seed_after_folded_notice(during_rewind).await;
    run.serve(&z, &vec![FILTER.to_vec(); 6]).await;
    assert_eq!(run.wallet.read().await.synced, anchor + 8);
}

#[tokio::test]
async fn a_seed_after_a_folded_notice_holds_the_first_batch() {
    check_seed_after_folded_notice(false).await;
}

#[tokio::test]
async fn a_seed_found_during_a_rewind_keeps_its_wallet_fork() {
    check_seed_after_folded_notice(true).await;
}

#[tokio::test]
async fn a_paid_seed_fork_is_not_owed_again() {
    let anchor = Host::anchor_height();
    let (mut run, z) = pay_seed_after_folded_notice(false).await;
    let network: Arc<dyn NetworkManager> = run.mock.clone();
    // Probe the pending cut without permitting a second wallet call.
    run.manager.filter_storage.read().await.fail.store(true, Ordering::Relaxed);
    assert!(
        matches!(run.manager.rewind_pending_cut(&network).await, Ok(None)),
        "the paid cut must be clear"
    );
    run.manager.filter_storage.read().await.fail.store(false, Ordering::Relaxed);
    run.manager.tick(&network).await.unwrap();
    assert_eq!(run.truncates(), [anchor + 2]);
    run.serve(&z, &vec![FILTER.to_vec(); z.len()]).await;
    let wallet = run.wallet.read().await;
    assert_eq!(wallet.synced, anchor + 8);
    assert_eq!(wallet.locator.as_ref().and_then(|loc| loc.first()), Some(&core_hash(&z[5])));
    assert_eq!(wallet.checkpoints, [(anchor + 8, wallet.locator.clone())]);
    assert_eq!(run.truncates(), [anchor + 2]);
}

/// A truncate can leave a wallet's locator above its synced height (DEC-2454): the scan seeds
/// from the locator block's ancestor at that height, and a deeper fork below it truncates the
/// wallets there, once.
#[tokio::test]
async fn start_reseeds_a_locator_above_its_height_from_its_ancestor_on_a_deeper_fork() {
    let anchor = Host::anchor_height();
    let host = Host::new().await;
    let a = host.chain(7, 1).await;
    host.branch(&a, 2, 6, 2).await;
    store_filter_headers(&host, anchor + 1, anchor + 8).await;
    let (wallet, calls) = wallet(false);
    {
        let mut wallet = wallet.write().await;
        wallet.synced = anchor + 5;
        wallet.locator = Some(vec![core_hash(&a[6])]);
        wallet.paid = Some(Address::dummy(Network::Regtest, 0).script_pubkey());
    }
    let mut manager = manager(&host, &wallet).await;
    let mut sub = manager.take_chain_sub().unwrap();
    let network: Arc<dyn NetworkManager> = Arc::new(MockNetworkManager::new());
    let _sub_filters = manager.subscription(&network).await.unwrap();
    manager.start_download(&network).await.unwrap();
    let start = resync(&mut sub, ResyncWhy::Start).await;
    manager.handle_chain_item(start, &network).await.unwrap();
    assert_eq!(*calls.lock(), [anchor + 2], "the seed's ancestor at +5 left the chain at +2");
    assert_eq!(wallet.read().await.synced, anchor + 2);
    assert!(matches!(manager.rewind_pending_cut(&network).await, Ok(None)), "the fork is paid");
    assert_eq!(*calls.lock(), [anchor + 2]);
}

#[tokio::test]
async fn a_pending_cut_holds_a_batch_without_scanning_wallets() {
    let anchor = Host::anchor_height();
    let (mut run, a) = Run::syncing(false).await;
    assert!(run.wallet.read().await.wallets_behind(anchor + 10).is_empty());
    run.host.branch(&a, 6, 6, 2).await;
    store_filter_headers(&run.host, anchor + 7, anchor + 10).await;
    run.receive_filters(&a[2..], &vec![FILTER.to_vec(); 8]).await;
    assert_eq!(run.manager.progress.committed_height(), anchor + 2);
    assert!(run.manager.active_batches.contains_key(&(anchor + 3)));
}

#[tokio::test]
async fn a_tick_with_an_older_pin_keeps_an_active_applied_block() {
    let anchor = Host::anchor_height();
    let (mut run, y, z) = branches_with_filters_in_flight(false).await;
    let notice = moved(&mut run.sub, &z[2], None).await;
    run.handle(notice).await;
    run.receive_filters(&y, &vec![FILTER.to_vec(); 2]).await;
    let common = Host::mined(4, 1);
    let on_y = [&common[..], &y[..]].concat();
    run.host.branch(&on_y, 6, 2, 2).await;
    let processed = run.apply_block(&y[0], anchor + 5).await;
    run.event(processed).await;
    assert!(run.manager.applied.lock().await.contains(&(anchor + 5, core_hash(&y[0]))));
    let network: Arc<dyn NetworkManager> = run.mock.clone();
    assert!(run.manager.rewind_pending_cut(&network).await.unwrap().is_some());
    assert!(run.truncates().is_empty());
    assert!(!run.host.fail().is_tripped());
}

/// The payee of [`ReorgWallet::paid`] in the BL-1116 runs.
fn payee() -> Address {
    Address::dummy(Network::Regtest, 0)
}

/// [`FILTER`] at each of `headers`, but a payment to [`payee`] at `paid`.
fn filters_paying_at(headers: &[Header], paid: Option<usize>) -> Vec<Vec<u8>> {
    let to = payee();
    let pays = |i| paid == Some(i);
    headers
        .iter()
        .enumerate()
        .map(|(i, h)| {
            if pays(i) {
                paying(h, &to)
            } else {
                FILTER.to_vec()
            }
        })
        .collect()
}

/// Ten headers `a` above the anchor with filter headers over `a_filters`, the paying wallet
/// synced to the second, and the manager `Syncing`: it has asked for the filters above.
async fn syncing_paid(a_paid: Option<usize>) -> (Run, Vec<Header>, Vec<Vec<u8>>) {
    let anchor = Host::anchor_height();
    let host = Host::new().await;
    let a = host.chain(10, 1).await;
    let a_filters = filters_paying_at(&a, a_paid);
    store_filter_headers_of(&host, anchor + 1, &a_filters).await;
    let mut run = Run::on(host, false, anchor + 2).await;
    run.wallet.write().await.paid = Some(payee().script_pubkey());
    let network: Arc<dyn NetworkManager> = run.mock.clone();
    run.manager.start_download(&network).await.unwrap();
    assert_eq!(run.requests().await, [(anchor + 3, anchor + 10)]);
    (run, a, a_filters)
}

impl Run {
    /// The filter of each of `headers` arrives; a message's error is left to the assertions.
    async fn deliver(&mut self, headers: &[Header], filters: &[Vec<u8>]) -> Vec<SyncEvent> {
        let network: Arc<dyn NetworkManager> = self.mock.clone();
        let peer = crate::test_utils::test_socket_address(1);
        let mut events = Vec::new();
        for (header, filter) in headers.iter().zip(filters) {
            let msg = NetworkMessage::CFilter(CFilter {
                filter_type: 0,
                block_hash: core_hash(header),
                filter: filter.clone(),
            });
            let handled = self
                .manager
                .handle_message(crate::network::PeerRef::mock(peer, 1), msg.into(), &network)
                .await;
            events.extend(handled.unwrap_or_default());
        }
        events
    }

    /// The filter-header manager's rewind: truncates the filter headers at `fork`.
    async fn truncate_filter_headers(&self, fork: u32) {
        let storage = self.host.storage.filter_headers();
        storage.write().await.truncate_above(fork).await.unwrap();
    }

    async fn tick(&mut self) -> Vec<SyncEvent> {
        let network: Arc<dyn NetworkManager> = self.mock.clone();
        self.manager.tick(&network).await.unwrap()
    }

    fn pending_starts(&self) -> Vec<u32> {
        self.manager.pending_batches.iter().map(|b| b.start_height()).collect()
    }

    /// The `GetCFilters` sent since the last call, as `(start, stop hash)`.
    async fn requested_stops(&self) -> Vec<(u32, BlockHash)> {
        let mut out = Vec::new();
        for msg in self.mock.sent_messages().await {
            if let NetworkMessage::GetCFilters(get) = msg {
                out.push((get.start_height, get.stop_hash));
            }
        }
        self.mock.clear_sent().await;
        out
    }
}

/// BL-1116, in the traced order: the filters manager restarts on the reorg to `c` with `c`'s
/// filter headers stored, the filter-header manager then truncates them at the fork, and the
/// batch completes before they are stored again. The batch waits for them, unasked again, and
/// is then stored and matched, and the store moves past it.
#[tokio::test]
async fn a_batch_completed_under_a_filter_header_truncate_waits_and_is_stored() {
    let anchor = Host::anchor_height();
    let (mut run, a, _) = syncing_paid(None).await;
    let c = run.host.branch(&a, 4, 8, 2).await;
    let c_filters = filters_paying_at(&c, Some(3));
    store_filter_headers_of(&run.host, anchor + 5, &c_filters).await;
    let reorg = moved(&mut run.sub, &c[7], Some(anchor + 4)).await;
    run.handle(reorg).await;
    assert_eq!(run.requests().await, [(anchor + 3, anchor + 12)]);

    run.truncate_filter_headers(anchor + 4).await;
    let served = [vec![FILTER.to_vec(); 2], c_filters.clone()].concat();
    run.deliver(&[&a[2..4], &c[..]].concat(), &served).await;
    assert_eq!(run.pending_starts(), [anchor + 3], "the batch waits");
    assert_eq!(run.filters().await.0, None);

    store_filter_headers_of(&run.host, anchor + 5, &c_filters).await;
    run.event(SyncEvent::FilterHeadersStored {
        start_height: anchor + 5,
        end_height: anchor + 12,
        tip_height: anchor + 12,
    })
    .await;
    let events = run.tick().await;
    let (lo, hi, rows) = run.filters().await;
    assert_eq!((lo, hi), (Some(anchor + 3), anchor + 12));
    assert_eq!(rows, served);
    assert_eq!(run.manager.next_batch_to_store, anchor + 13);
    assert_eq!(needed(&events), [anchor + 8]);
    assert_eq!(run.requests().await, []);
}

/// BL-1116 (a): a batch waiting on filter headers the reorg truncated is cleared by the filters
/// manager's rewind, whatever the new branch's length; the download then follows the new
/// branch's filter headers. The chain host only reorgs onto more work at a fixed difficulty, so
/// the new branch here is longer than the batch.
#[tokio::test]
async fn a_waiting_batch_is_cleared_by_the_rewind() {
    let anchor = Host::anchor_height();
    let (mut run, a, a_filters) = syncing_paid(None).await;
    let c = run.host.branch(&a, 4, 8, 2).await;
    run.truncate_filter_headers(anchor + 4).await;
    run.deliver(&a[2..], &a_filters[2..]).await;
    assert_eq!(run.pending_starts(), [anchor + 3], "the batch waits");

    let reorg = moved(&mut run.sub, &c[7], Some(anchor + 4)).await;
    run.handle(reorg).await;
    assert!(run.pending_starts().is_empty());
    assert_eq!(run.requests().await, [(anchor + 3, anchor + 4)]);

    store_filter_headers(&run.host, anchor + 5, anchor + 12).await;
    run.event(SyncEvent::FilterHeadersStored {
        start_height: anchor + 5,
        end_height: anchor + 12,
        tip_height: anchor + 12,
    })
    .await;
    assert_eq!(run.requests().await, [(anchor + 5, anchor + 12)]);
    run.deliver(&a[2..4], &a_filters[2..4]).await;
    run.deliver(&c, &vec![FILTER.to_vec(); 8]).await;
    assert_eq!(run.filters().await.1, anchor + 12);
    assert_eq!(run.manager.next_batch_to_store, anchor + 13);
}

/// BL-1116 (a): a rewind taken while the filter headers still reach above the new branch's
/// tip, as an old branch longer than the new one leaves them, asks only up to that tip.
#[tokio::test]
async fn a_rewind_below_stale_filter_headers_asks_up_to_the_new_tip() {
    let anchor = Host::anchor_height();
    let (mut run, a, _) = syncing_paid(None).await;
    let c = run.host.branch(&a, 4, 8, 2).await;
    store_filter_headers(&run.host, anchor + 5, anchor + 20).await;
    let reorg = moved(&mut run.sub, &c[7], Some(anchor + 4)).await;
    run.handle(reorg).await;
    assert_eq!(run.requests().await, [(anchor + 3, anchor + 12)]);

    run.truncate_filter_headers(anchor + 4).await;
    store_filter_headers(&run.host, anchor + 5, anchor + 12).await;
    run.event(SyncEvent::FilterHeadersStored {
        start_height: anchor + 5,
        end_height: anchor + 12,
        tip_height: anchor + 12,
    })
    .await;
    run.deliver(&[&a[2..4], &c[..]].concat(), &vec![FILTER.to_vec(); 10]).await;
    assert_eq!(run.filters().await.1, anchor + 12);
    assert_eq!(run.manager.next_batch_to_store, anchor + 13);
}

/// BL-1116 (b): a batch of the abandoned branch's filters, completed after the filter-header
/// manager stored the new branch's, fails verification: it is never stored or matched, and
/// its range is asked for again on the new branch, whose filters are then stored and matched.
#[tokio::test(start_paused = true)]
async fn an_abandoned_branch_batch_is_asked_for_again_on_the_new_branch() {
    let anchor = Host::anchor_height();
    let (mut run, a, a_filters) = syncing_paid(Some(5)).await;
    let c = run.host.branch(&a, 4, 8, 2).await;
    let c_filters = filters_paying_at(&c, Some(3));
    run.truncate_filter_headers(anchor + 4).await;
    store_filter_headers_of(&run.host, anchor + 5, &c_filters).await;

    let events = run.deliver(&a[2..], &a_filters[2..]).await;
    assert!(needed(&events).is_empty(), "never matched");
    assert_eq!(run.filters().await.0, None, "never stored");
    assert!(run.pending_starts().is_empty());

    run.mock.expire_after(Duration::from_secs(31)).await;
    run.tick().await;
    assert_eq!(run.requested_stops().await, [(anchor + 3, core_hash(&c[5]))]);
    let served = [a_filters[2..4].to_vec(), c_filters[..6].to_vec()].concat();
    let events = run.deliver(&[&a[2..4], &c[..6]].concat(), &served).await;
    let (lo, hi, rows) = run.filters().await;
    assert_eq!((lo, hi), (Some(anchor + 3), anchor + 10));
    assert_eq!(rows, served);
    assert_eq!(needed(&events), [anchor + 8]);
    assert_eq!(run.manager.next_batch_to_store, anchor + 11);
}

/// BL-1116 (c): a peer's filters that never match the stored filter headers are asked for
/// again three times, then wait for the next filter headers, which allow three more.
#[tokio::test(start_paused = true)]
async fn bad_filters_are_asked_for_again_a_bounded_number_of_times() {
    let anchor = Host::anchor_height();
    let (mut run, a, a_filters) = syncing_paid(None).await;
    let bad = vec![vec![9]; 8];
    for _ in 0..3 {
        run.deliver(&a[2..], &bad).await;
        run.mock.expire_after(Duration::from_secs(31)).await;
        run.tick().await;
        assert_eq!(run.requests().await, [(anchor + 3, anchor + 10)]);
    }
    run.deliver(&a[2..], &bad).await;
    for _ in 0..2 {
        run.mock.expire_after(Duration::from_secs(31)).await;
        run.tick().await;
        assert_eq!(run.requests().await, [], "parked");
    }
    assert_eq!(run.filters().await.0, None);

    let filter_headers = SyncEvent::FilterHeadersStored {
        start_height: anchor + 10,
        end_height: anchor + 10,
        tip_height: anchor + 10,
    };
    run.event(filter_headers.clone()).await;
    assert_eq!(run.requests().await, [(anchor + 3, anchor + 10)]);
    for _ in 0..3 {
        run.deliver(&a[2..], &bad).await;
        run.mock.expire_after(Duration::from_secs(31)).await;
        run.tick().await;
        assert_eq!(run.requests().await, [(anchor + 3, anchor + 10)], "asked again");
    }
    run.deliver(&a[2..], &bad).await;
    run.mock.expire_after(Duration::from_secs(31)).await;
    run.tick().await;
    assert_eq!(run.requests().await, [], "parked again");

    run.event(filter_headers).await;
    assert_eq!(run.requests().await, [(anchor + 3, anchor + 10)]);
    run.deliver(&a[2..], &a_filters[2..]).await;
    assert_eq!(run.filters().await.1, anchor + 10);
    assert_eq!(run.manager.next_batch_to_store, anchor + 11);
}

impl Run {
    /// The manager's answer to the filter of `header`.
    async fn deliver_one(&mut self, header: &Header, filter: &[u8]) -> SyncResult<Vec<SyncEvent>> {
        let network: Arc<dyn NetworkManager> = self.mock.clone();
        let peer = crate::test_utils::test_socket_address(1);
        let msg = NetworkMessage::CFilter(CFilter {
            filter_type: 0,
            block_hash: core_hash(header),
            filter: filter.to_vec(),
        });
        self.manager
            .handle_message(crate::network::PeerRef::mock(peer, 1), msg.into(), &network)
            .await
    }

    async fn fail_store_at(&self, start: u32) {
        self.manager.filter_storage.read().await.fail_store_at.store(start, Ordering::Relaxed);
    }
}

fn is_store_error(result: &SyncResult<Vec<SyncEvent>>) -> bool {
    matches!(result, Err(SyncError::Storage(StorageError::WriteFailed(_))))
}

/// BL-1116 r1: a filter write that fails is returned as the error, not taken for bad filters,
/// and the range is asked for again. A write that keeps failing is asked for three times, then
/// parked: no tick returns an error. The next filter headers ask again, and the filters are
/// stored once the write works.
#[tokio::test(start_paused = true)]
async fn a_failed_filter_write_is_returned_and_its_range_asked_for_again() {
    let anchor = Host::anchor_height();
    let (mut run, a, a_filters) = syncing_paid(None).await;
    run.fail_store_at(0).await;
    for ask in 0..4 {
        run.deliver(&a[2..9], &a_filters[2..9]).await;
        let last = run.deliver_one(&a[9], &a_filters[9]).await;
        assert!(is_store_error(&last), "{last:?}");
        assert!(run.pending_starts().is_empty());
        run.mock.expire_after(Duration::from_secs(31)).await;
        run.tick().await;
        let asked = if ask < 3 {
            vec![(anchor + 3, anchor + 10)]
        } else {
            vec![]
        };
        assert_eq!(run.requests().await, asked);
    }
    run.mock.expire_after(Duration::from_secs(31)).await;
    run.tick().await;
    assert_eq!(run.requests().await, [], "parked");
    assert_eq!(run.filters().await.0, None);

    run.fail_store_at(u32::MAX).await;
    run.event(SyncEvent::FilterHeadersStored {
        start_height: anchor + 10,
        end_height: anchor + 10,
        tip_height: anchor + 10,
    })
    .await;
    assert_eq!(run.requests().await, [(anchor + 3, anchor + 10)]);
    run.deliver(&a[2..], &a_filters[2..]).await;
    assert_eq!(run.filters().await.1, anchor + 10);
    assert_eq!(run.manager.next_batch_to_store, anchor + 11);
}

/// BL-1116 r1: when a batch is stored and the next one's write fails in the same call, the
/// stored batch's `FiltersStored` is returned, and the failed batch stays pending; the next
/// call returns its error and asks for its range again.
#[tokio::test(start_paused = true)]
async fn a_failed_write_after_a_stored_batch_keeps_its_events_and_the_next_call_reports_it() {
    let anchor = Host::anchor_height();
    let host = Host::new().await;
    let a = host.chain(1010, 1).await;
    store_filter_headers(&host, anchor + 1, anchor + 1010).await;
    let mut run = Run::on(host, false, anchor + 2).await;
    let network: Arc<dyn NetworkManager> = run.mock.clone();
    run.manager.start_download(&network).await.unwrap();
    assert_eq!(run.requests().await, [(anchor + 3, anchor + 1002), (anchor + 1003, anchor + 1010)]);
    run.fail_store_at(anchor + 1003).await;
    run.deliver(&a[1002..], &vec![FILTER.to_vec(); 8]).await;
    assert_eq!(run.pending_starts(), [anchor + 1003]);

    run.deliver(&a[2..1001], &vec![FILTER.to_vec(); 999]).await;
    let last = run.deliver_one(&a[1001], &FILTER).await;
    let stored = |e: &SyncEvent| {
        matches!(e, SyncEvent::FiltersStored { start_height, end_height }
            if (*start_height, *end_height) == (anchor + 3, anchor + 1002))
    };
    assert!(last.as_ref().is_ok_and(|events| events.iter().any(stored)), "{last:?}");
    assert_eq!(run.pending_starts(), [anchor + 1003], "kept for the next call");
    assert_eq!(run.manager.next_batch_to_store, anchor + 1003);
    assert_eq!(run.filters().await.1, anchor + 1002);

    let ticked = run.manager.tick(&network).await;
    assert!(is_store_error(&ticked), "{ticked:?}");
    assert!(run.pending_starts().is_empty());
    run.fail_store_at(u32::MAX).await;
    run.mock.expire_after(Duration::from_secs(31)).await;
    run.tick().await;
    assert_eq!(run.requests().await, [(anchor + 1003, anchor + 1010)]);
    run.deliver(&a[1002..], &vec![FILTER.to_vec(); 8]).await;
    assert_eq!(run.filters().await.1, anchor + 1010);
    assert_eq!(run.manager.next_batch_to_store, anchor + 1011);
}

/// BL-1116 r1: a batch completed by a filter found by height leaves the old ask's hash of that
/// height behind. When the batch fails and is asked for again, that old-branch filter arriving
/// late is not taken into the new ask, whose filters are then stored.
#[tokio::test(start_paused = true)]
async fn a_late_old_branch_filter_is_not_taken_into_the_batch_asked_for_again() {
    let anchor = Host::anchor_height();
    let host = Host::new().await;
    let a = host.chain(10, 1).await;
    let mut a_filters = filters_paying_at(&a, Some(5));
    a_filters[9] = vec![9];
    store_filter_headers_of(&host, anchor + 1, &a_filters).await;
    let mut run = Run::on(host, false, anchor + 2).await;
    let network: Arc<dyn NetworkManager> = run.mock.clone();
    run.manager.start_download(&network).await.unwrap();
    assert_eq!(run.requests().await, [(anchor + 3, anchor + 10)]);
    let c = run.host.branch(&a, 4, 8, 2).await;
    run.truncate_filter_headers(anchor + 4).await;
    store_filter_headers(&run.host, anchor + 5, anchor + 12).await;

    run.deliver(&a[2..9], &a_filters[2..9]).await;
    run.deliver(&c[5..6], &[FILTER.to_vec()]).await;
    assert_eq!(run.filters().await.0, None, "the mixed batch fails");
    run.mock.expire_after(Duration::from_secs(31)).await;
    run.tick().await;
    assert_eq!(run.requested_stops().await, [(anchor + 3, core_hash(&c[5]))]);

    let late = run.deliver_one(&a[9], &a_filters[9]).await;
    assert!(matches!(late, Err(SyncError::Validation(_))), "{late:?}");
    let served = vec![FILTER.to_vec(); 8];
    run.deliver(&[&a[2..4], &c[..6]].concat(), &served).await;
    let (lo, hi, rows) = run.filters().await;
    assert_eq!((lo, hi), (Some(anchor + 3), anchor + 10));
    assert_eq!(rows, served);
    assert_eq!(run.manager.next_batch_to_store, anchor + 11);
}

/// The pack a Reanchor for a wallet born at [`BIRTH`] lowers the 20000 anchor to.
const LOW: u32 = 10000;

/// A birth above [`LOW`], below the anchor.
const BIRTH: u32 = LOW + 5;

impl Run {
    /// `on`, the wallets born at [`BIRTH`].
    async fn born(host: Host, synced: u32) -> Run {
        let run = Self::on(host, false, synced).await;
        run.wallet.write().await.birth = BIRTH;
        run
    }

    /// The download started: the Reanchor's events.
    async fn post(&mut self) -> Vec<SyncEvent> {
        let network: Arc<dyn NetworkManager> = self.mock.clone();
        self.manager.start_download(&network).await.unwrap()
    }

    /// The `Generation` resync of the lowered chain, handled.
    async fn lowered(&mut self) -> SyncResult<Vec<SyncEvent>> {
        let next = resync(&mut self.sub, ResyncWhy::Generation).await;
        let network: Arc<dyn NetworkManager> = self.mock.clone();
        self.manager.handle_chain_item(next, &network).await
    }

    /// Ten headers on [`LOW`] with their filter headers, and the event that names them.
    async fn on_low(&mut self) -> Vec<Header> {
        let low = self.host.chain_at(LOW, 10, 3).await;
        store_filter_headers(&self.host, LOW + 1, LOW + 10).await;
        self.event(SyncEvent::FilterHeadersStored {
            start_height: LOW + 1,
            end_height: LOW + 10,
            tip_height: LOW + 10,
        })
        .await;
        low
    }
}

fn reanchored(events: &[SyncEvent]) -> bool {
    matches!(
        events,
        [SyncEvent::Reanchored {
            from_height: 20000,
            to_height: LOW,
        }]
    )
}

/// DEC-2513 (2), §3.3: a wallet born below the anchor posts one Reanchor; the lowered
/// chain's resync and filter headers restart the scan at the birth, with no second post.
#[tokio::test]
async fn reanchor_emits_one_reanchored_event() {
    let mut run = Run::born(Host::new().await, 0).await;
    let events = run.post().await;
    assert!(reanchored(&events), "{events:?}");
    assert_eq!(run.requests().await, []);
    assert_eq!(run.manager.state(), crate::sync::SyncState::WaitForEvents);
    assert!(run.lowered().await.unwrap().is_empty());
    run.on_low().await;
    assert_eq!(run.requests().await, [(BIRTH, LOW + 10)]);
    assert!(run.truncates().is_empty());
    assert!(!run.host.fail().is_tripped());
}

/// DEC-2394, R-5: the Reanchor cuts no wallet and no filter, as the reset deleted the filters
/// locator. With the locator kept, the resync would cut the filters at the new floor, which the
/// failing filter store shows; the wallet asserts guard against a wallet call in the Reanchor or
/// its rewind. The wallet is synced below the old anchor, so the Reanchor is posted (DEC-2520).
#[tokio::test]
async fn reanchor_truncates_no_wallet() {
    let mut run = Run::born(Host::new().await, 0).await;
    run.on_a().await;
    assert!(run.manager.filter_storage.read().await.locator().await.unwrap().is_some());
    run.wallet.write().await.synced = BIRTH;
    assert!(reanchored(&run.post().await));
    run.manager.filter_storage.read().await.fail.store(true, Ordering::Relaxed);
    let resynced = run.lowered().await;
    assert!(resynced.is_ok(), "a filter cut: {resynced:?}");
    assert!(run.truncates().is_empty(), "{:?}", run.truncates());
    assert_eq!(run.wallet.read().await.synced, BIRTH);
    assert!(!run.host.fail().is_tripped());
}

/// Each tracing message with `needle`, logged on this thread while the guard lives.
fn capture_logs(
    needle: &'static str,
) -> (Arc<Mutex<Vec<String>>>, tracing::subscriber::DefaultGuard) {
    use std::fmt::Write as _;
    use tracing::field::{Field, Visit};
    use tracing::span::{Attributes, Id, Record};
    use tracing::{Event, Metadata, Subscriber};

    struct Capture(Arc<Mutex<Vec<String>>>, &'static str);
    struct Msg(String);
    impl Visit for Msg {
        fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
            if field.name() == "message" {
                let _ = write!(self.0, "{value:?}");
            }
        }
    }
    impl Subscriber for Capture {
        fn enabled(&self, _: &Metadata<'_>) -> bool {
            true
        }
        fn new_span(&self, _: &Attributes<'_>) -> Id {
            Id::from_u64(1)
        }
        fn record(&self, _: &Id, _: &Record<'_>) {}
        fn record_follows_from(&self, _: &Id, _: &Id) {}
        fn event(&self, event: &Event<'_>) {
            let mut msg = Msg(String::new());
            event.record(&mut msg);
            if msg.0.contains(self.1) {
                self.0.lock().push(msg.0);
            }
        }
        fn enter(&self, _: &Id) {}
        fn exit(&self, _: &Id) {}
    }

    let lines = Arc::new(Mutex::new(Vec::new()));
    // As dash-p2p's capture (BL-479): no callsite stays cached as never interested.
    static KEEP: std::sync::OnceLock<tracing::Dispatch> = std::sync::OnceLock::new();
    KEEP.get_or_init(|| tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default()));
    let guard = tracing::subscriber::set_default(Capture(Arc::clone(&lines), needle));
    tracing::callsite::rebuild_interest_cache();
    (lines, guard)
}

/// DEC-2520 (2), review M-1: a wallet whose scan won't reach below the anchor (synced at or past
/// it, or one below it) posts no Reanchor, which would leave its gap unscanned, and keeps the
/// "never scanned" warning, once for its birth and anchor (BL-1123).
#[tokio::test]
async fn a_wallet_synced_past_the_anchor_posts_no_reanchor_and_is_warned() {
    let anchor = Host::anchor_height();
    for synced in [anchor - 1, anchor + 10] {
        let mut run = Run::born(Host::new().await, synced).await;
        let (logs, _guard) = capture_logs("will never be scanned");
        let lowered = |events: Vec<SyncEvent>| {
            events.iter().any(|e| matches!(e, SyncEvent::Reanchored { .. }))
        };
        assert!(!lowered(run.post().await), "synced {synced}");
        assert!(!lowered(run.post().await), "synced {synced}, again");
        let start = run.manager.header_storage.read().await.get_start_height().await;
        assert_eq!(start, Some(anchor), "synced {synced}");
        let expected = format!("heights {BIRTH}..{} will never be scanned", anchor - 1);
        let logs = logs.lock().clone();
        assert!(matches!(&logs[..], [line] if line.contains(&expected)), "{synced}: {logs:?}");
        assert!(!run.host.fail().is_tripped());
    }
}

/// DEC-2520 (2): a wallet born below the anchor whose scan reaches below it, new or synced below
/// it, still posts the Reanchor, with no warning.
#[tokio::test]
async fn a_new_wallet_born_below_the_anchor_still_posts_the_reanchor() {
    let anchor = Host::anchor_height();
    for synced in [0, anchor - 2] {
        let mut run = Run::born(Host::new().await, synced).await;
        let (logs, _guard) = capture_logs("will never be scanned");
        let events = run.post().await;
        assert!(reanchored(&events), "synced {synced}: {events:?}");
        assert!(logs.lock().is_empty(), "synced {synced}: {:?}", logs.lock());
    }
}

/// BL-1116's state goes at the rewind that posts the Reanchor, a `Lag` rewind here: the post
/// comes only from an idle `start_download`, so no Reanchor code clears it (review M-5). A
/// parked range, or a pending batch, of the old chain is gone; its filters, arriving late, are
/// stored nowhere; a wallet born below the anchor, new, is scanned from its birth.
#[tokio::test(start_paused = true)]
async fn a_reanchor_posted_from_a_rewind_leaves_no_parked_or_pending_batch_of_the_old_chain() {
    let anchor = Host::anchor_height();
    for parked in [true, false] {
        let (mut run, a, a_filters) = syncing_paid(None).await;
        if parked {
            for _ in 0..4 {
                run.deliver(&a[2..], &vec![vec![9]; 8]).await;
                run.mock.expire_after(Duration::from_secs(31)).await;
                run.tick().await;
            }
            assert_eq!(run.requests().await.len(), 3, "parked after three asks");
        } else {
            run.truncate_filter_headers(anchor + 4).await;
            run.deliver(&a[2..], &a_filters[2..]).await;
            assert_eq!(run.pending_starts(), [anchor + 3], "the batch waits");
        }
        assert!(!run.manager.is_idle(), "parked: {parked}");

        {
            let mut wallet = run.wallet.write().await;
            (wallet.birth, wallet.synced) = (BIRTH, 0);
        }
        run.host.lag(SubKind::Filters);
        let lag = resync(&mut run.sub, ResyncWhy::Lag).await;
        let network: Arc<dyn NetworkManager> = run.mock.clone();
        let events = run.manager.handle_chain_item(lag, &network).await.unwrap();
        assert!(reanchored(&events), "{events:?}");
        assert!(run.lowered().await.unwrap().is_empty());
        assert!(run.manager.is_idle(), "parked: {parked}");
        run.deliver(&a[2..], &a_filters[2..]).await;
        run.mock.expire_after(Duration::from_secs(31)).await;
        run.tick().await;
        assert_eq!(run.filters().await.0, None, "parked: {parked}");
        run.requests().await;
        run.on_low().await;
        assert_eq!(run.requests().await, [(BIRTH, LOW + 10)], "parked: {parked}");
    }
}

/// §3.5: a wallet cut owed before the Reanchor is paid at the rewind of its resync; the reset
/// touches no wallet. A wallet with nothing committed posts the Reanchor (DEC-2520).
#[tokio::test]
async fn a_wallet_cut_owed_before_a_reanchor_is_still_paid() {
    let anchor = Host::anchor_height();
    let mut run = Run::born(Host::new().await, 0).await;
    let a = run.on_a().await;
    let b = run.host.branch(&a, 4, 8, 2).await;
    let reorg = moved(&mut run.sub, &b[7], Some(anchor + 4)).await;
    let network: Arc<dyn NetworkManager> = run.mock.clone();
    run.manager.filter_storage.read().await.fail.store(true, Ordering::Relaxed);
    assert!(run.manager.handle_chain_item(reorg, &network).await.is_err());
    run.manager.filter_storage.read().await.fail.store(false, Ordering::Relaxed);
    assert!(run.truncates().is_empty(), "owed");
    run.wallet.write().await.synced = 0;
    assert!(reanchored(&run.post().await));
    assert!(run.truncates().is_empty(), "the Reanchor cuts no wallet");
    run.lowered().await.unwrap();
    assert_eq!(run.truncates(), [anchor + 4]);
    assert!(!run.host.fail().is_tripped());
}

impl Run {
    /// A late `FilterHeadersStored` of the old branch, to `tip`; then `n` headers on `base`'s
    /// first `keep`, with no filter header, and a tick: the requests the two leave.
    async fn late_event_then_grow(
        &mut self,
        tip: u32,
        base: &[Header],
        keep: u32,
        n: u32,
    ) -> Vec<(u32, u32)> {
        self.event(SyncEvent::FilterHeadersStored {
            start_height: tip,
            end_height: tip,
            tip_height: tip,
        })
        .await;
        self.host.branch(base, keep, n, 3).await;
        self.tick().await;
        self.requests().await
    }
}

/// BL-1117: a late filter-header event of an old branch whose filter headers reached above the
/// new, shorter tip asks for nothing above the filter headers stored since, even once the new
/// branch's headers grow past them.
#[tokio::test]
async fn a_late_filter_header_event_of_the_old_branch_asks_nothing_above_the_new_tip() {
    let anchor = Host::anchor_height();
    let (mut run, a, _) = syncing_paid(None).await;
    let c = run.host.branch(&a, 4, 8, 2).await;
    store_filter_headers(&run.host, anchor + 5, anchor + 20).await;
    let reorg = moved(&mut run.sub, &c[7], Some(anchor + 4)).await;
    run.handle(reorg).await;
    run.truncate_filter_headers(anchor + 4).await;
    store_filter_headers(&run.host, anchor + 5, anchor + 12).await;
    run.event(SyncEvent::FilterHeadersStored {
        start_height: anchor + 5,
        end_height: anchor + 12,
        tip_height: anchor + 12,
    })
    .await;
    run.requests().await;
    let on_c = [&a[..4], &c[..]].concat();
    let asked = run.late_event_then_grow(anchor + 20, &on_c, 12, 8).await;
    assert!(asked.iter().all(|(_, stop)| *stop <= anchor + 12), "{asked:?}");
    assert_eq!(run.manager.progress.filter_header_tip_height(), anchor + 12);
}

/// BL-1117 after a Reanchor: a late filter-header event of the old chain asks for nothing above
/// the lowered chain's filter headers.
#[tokio::test]
async fn a_late_filter_header_event_after_a_reanchor_asks_nothing_above_the_new_tip() {
    let anchor = Host::anchor_height();
    let mut run = Run::born(Host::new().await, 0).await;
    run.host.chain(10, 1).await;
    store_filter_headers(&run.host, anchor + 1, anchor + 10).await;
    assert!(reanchored(&run.post().await));
    run.lowered().await.unwrap();
    let low = run.on_low().await;
    assert_eq!(run.requests().await, [(BIRTH, LOW + 10)]);
    let asked = run.late_event_then_grow(anchor + 10, &low, 10, 8).await;
    assert!(asked.iter().all(|(_, stop)| *stop <= LOW + 10), "{asked:?}");
    assert_eq!(run.manager.progress.filter_header_tip_height(), LOW + 10);
}

fn filter_message(header: &Header, data: &[u8]) -> NetworkMessage {
    NetworkMessage::CFilter(CFilter {
        filter_type: 0,
        block_hash: core_hash(header),
        filter: data.to_vec(),
    })
}

fn one_credit() -> crate::network::SubCap {
    crate::network::SubCap {
        requests: std::num::NonZeroUsize::MIN,
        ..crate::network::SubCap::for_kind(crate::network::MessageType::CFilter)
    }
}

impl Run {
    async fn flush_capped(&mut self) {
        use futures::FutureExt;
        let network: Arc<dyn NetworkManager> = self.mock.clone();
        while let Some(Some(item)) = self.capped.recv().now_or_never() {
            self.manager.handle_capped(item, &network).await.unwrap();
        }
    }

    fn wake_range(&self, start: u32, stop: &Header, count: u32) -> crate::network::RequestId {
        self.capped
            .request_filters(
                dashcore::network::message_filter::GetCFilters {
                    filter_type: 0,
                    start_height: start,
                    stop_hash: core_hash(stop),
                },
                count,
            )
            .unwrap()
    }

    async fn after_retry_delay(&mut self, start: u32) -> crate::network::PeerId {
        tokio::time::advance(Duration::from_millis(999)).await;
        self.tick().await;
        assert!(self.mock.filter_entry(start).is_none(), "range returned before its back-off");
        tokio::time::advance(Duration::from_millis(1)).await;
        self.tick().await;
        let entry = self.mock.filter_entry(start);
        assert!(entry.is_some_and(|(_, _, peer)| peer.is_some()), "retry did not go out");
        entry.unwrap().2.unwrap()
    }
}

#[tokio::test]
async fn incomplete_filters_retry_the_entry_then_avoid_the_last_sender() {
    let start = Host::anchor_height() + 3;
    let (mut run, a) = Run::syncing(false).await;
    let (id, count, peer) = run.mock.filter_entry(start).unwrap();
    let first = peer.unwrap();
    run.mock.inject(first.addr(), filter_message(&a[9], &FILTER)).await;
    run.flush_capped().await;
    assert_eq!(run.mock.filter_entry(start), Some((id, count, None)), "stop ended one send");
    assert_eq!(run.wake_range(start, &a[9], count), id);
    let next = run.mock.filter_entry(start).unwrap().2.unwrap();
    assert_ne!(first, next);
    for header in &a[2..] {
        run.mock.inject(next.addr(), filter_message(header, &FILTER)).await;
        run.flush_capped().await;
    }
    assert_eq!(run.filters().await.1, start + 7);
    assert_eq!(run.mock.capped_requests_in_play(), 0);

    for peers in [2, 1] {
        let (mut run, a) = Run::syncing(false).await;
        run.mock.set_connected(peers);
        tokio::time::pause();
        let (id, count, _) = run.mock.filter_entry(start).unwrap();
        let mut last = None;
        for n in 0..3 {
            if n != 0 {
                assert_eq!(run.wake_range(start, &a[9], count), id);
            }
            last = run.mock.filter_entry(start).unwrap().2;
            run.mock.inject(last.unwrap().addr(), filter_message(&a[9], &FILTER)).await;
            run.flush_capped().await;
        }
        assert_eq!(run.mock.capped_requests_in_play(), 0, "terminal entry retired");
        let peer = run.after_retry_delay(start).await;
        assert_eq!(Some(peer) == last, peers == 1, "retry route for {peers} peers");
        tokio::time::resume();
    }
}

impl Run {
    async fn send_pending(&mut self) {
        let manager = &mut self.manager;
        let storage = &manager.header_storage;
        manager.filter_pipeline.send_pending(&mut manager.requests, storage).await.unwrap();
    }

    /// Handles the next tagged filter while the store refuses every job.
    async fn handle_with_store_closed(&mut self) -> SyncResult<Vec<SyncEvent>> {
        let network: Arc<dyn NetworkManager> = self.mock.clone();
        let item = loop {
            match self.capped.recv().await.unwrap() {
                crate::network::CappedInbound::CreditAvailable => continue,
                item => break item,
            }
        };
        let closed = self.host.storage.store().close();
        let handled = self.manager.handle_capped(item, &network).await;
        drop(closed);
        handled
    }
}

/// DEC-2597 (1): a frame dropped as a stop without its range's last frame, or as another
/// range's, keeps its requested height, so the reply that completes the range reads no store.
#[tokio::test]
async fn dropped_frames_keep_their_requested_height() {
    let start = Host::anchor_height() + 3;
    let (mut run, a) = Run::syncing(false).await;
    let (id, count, peer) = run.mock.filter_entry(start).unwrap();
    run.mock.inject(peer.unwrap().addr(), filter_message(&a[9], &FILTER)).await;
    run.flush_capped().await;
    assert_eq!(run.wake_range(start, &a[9], count), id);
    let next = run.mock.filter_entry(start).unwrap().2.unwrap();
    for header in &a[2..9] {
        run.mock.inject(next.addr(), filter_message(header, &FILTER)).await;
        run.flush_capped().await;
    }
    run.manager.next_batch_to_store = start - 1;
    run.mock.inject(next.addr(), filter_message(&a[9], &FILTER)).await;
    let handled = run.handle_with_store_closed().await;
    assert!(handled.is_ok(), "the completing stop read the store: {handled:?}");
    assert_eq!(run.pending_starts(), [start]);
    assert_eq!(run.mock.capped_requests_in_play(), 0);

    let anchor = Host::anchor_height();
    let host = Host::new().await;
    let b = host.chain(2, 1).await;
    store_filter_headers(&host, anchor + 1, anchor + 2).await;
    let mut run = Run::on(host, false, anchor).await;
    run.manager.set_state(crate::sync::SyncState::Syncing);
    run.manager.next_batch_to_store = anchor + 1;
    run.manager.filter_pipeline.init(anchor + 1, anchor + 1);
    run.send_pending().await;
    let first = run.mock.filter_entry(anchor + 1).unwrap().2.unwrap();
    run.mock.refuse_send_to(first.addr(), true);
    run.manager.filter_pipeline.extend_target(anchor + 2);
    run.send_pending().await;
    run.mock.refuse_send_to(first.addr(), false);
    run.wake_range(anchor + 2, &b[1], 1);
    let second = run.mock.filter_entry(anchor + 2).unwrap().2.unwrap();
    assert_ne!(first, second);
    run.mock.inject(first.addr(), filter_message(&b[1], &FILTER)).await;
    run.flush_capped().await;
    run.mock.inject(second.addr(), filter_message(&b[1], &FILTER)).await;
    let handled = run.handle_with_store_closed().await;
    assert!(handled.is_ok(), "the other range's reply read the store: {handled:?}");
    assert_eq!(run.pending_starts(), [anchor + 2]);
}

/// DEC-2585 (2), DEC-2601: the sender of the reply that ended a range incomplete is reported
/// once, as an invalid filter; a range that failed with no reply reports nobody.
#[tokio::test]
async fn a_terminal_incomplete_range_reports_its_last_sender() {
    let start = Host::anchor_height() + 3;
    let (mut run, a) = Run::syncing(false).await;
    let (id, count, _) = run.mock.filter_entry(start).unwrap();
    let mut last = None;
    for n in 0..3 {
        if n != 0 {
            assert_eq!(run.wake_range(start, &a[9], count), id);
        }
        last = run.mock.filter_entry(start).unwrap().2;
        run.mock.inject(last.unwrap().addr(), filter_message(&a[9], &FILTER)).await;
        run.flush_capped().await;
    }
    let reported = [(last.unwrap().addr(), crate::network::Misbehaviour::InvalidCfilter)];
    assert_eq!(run.mock.misbehaved(), reported);

    let (mut run, a) = Run::syncing(false).await;
    let (id, count, _) = run.mock.filter_entry(start).unwrap();
    for _ in 0..3 {
        assert_eq!(run.wake_range(start, &a[9], count), id);
        run.mock.fail_write(id);
    }
    run.flush_capped().await;
    assert!(run.mock.misbehaved().is_empty());
}

#[tokio::test]
async fn failed_request_reissued_after_backoff() {
    let start = Host::anchor_height() + 3;
    let (mut run, a) = Run::syncing(false).await;
    let (id, count, _) = run.mock.filter_entry(start).unwrap();
    tokio::time::pause();
    for _ in 0..3 {
        assert_eq!(run.wake_range(start, &a[9], count), id);
        run.mock.fail_write(id);
    }
    run.flush_capped().await;
    run.after_retry_delay(start).await;
    assert_ne!(run.mock.filter_entry(start).unwrap().0, id);
}

#[tokio::test]
async fn filters_rescan_cancels_live_requests() {
    let start = Host::anchor_height() + 3;
    let (mut run, _) =
        crate::test_utils::SUBSCRIPTION_CAP.scope(one_credit(), Run::syncing(false)).await;
    let original = run.mock.filter_entry(start).unwrap().0;
    run.manager.reset_for_rescan();
    assert_eq!(run.mock.capped_requests_in_play(), 0, "rescan returned the credit");
    run.download(start + 7).await;
    assert!(run.mock.filter_entry(start).is_some_and(|(id, _, _)| id != original));
}

#[tokio::test]
async fn filters_disconnect_and_stale_reply_preserve_replacement() {
    let start = Host::anchor_height() + 3;
    let (mut run, a) =
        crate::test_utils::SUBSCRIPTION_CAP.scope(one_credit(), Run::syncing(false)).await;
    let stale = run.mock.capped_reply(&mut run.capped, filter_message(&a[2], &FILTER)).await;
    assert!(matches!(
        stale,
        crate::network::CappedInbound::Message {
            request: Some(_),
            ..
        }
    ));
    run.mock.set_connected(0);
    run.manager.stop_sync();
    run.flush_capped().await;
    assert_eq!(run.mock.capped_requests_in_play(), 0, "disconnect returned the credit");
    run.mock.set_connected(1);
    let network: Arc<dyn NetworkManager> = run.mock.clone();
    run.manager.start_sync(&network).await.unwrap();
    let replacement = run.mock.filter_entry(start);
    assert!(replacement.is_some());
    run.manager.handle_capped(stale, &network).await.unwrap();
    assert_eq!(run.mock.filter_entry(start), replacement);
    assert_eq!(
        run.manager.filter_pipeline.requested_height(&core_hash(&a[2])),
        Some(start),
        "stale data entered the new range"
    );
    let peer = replacement.unwrap().2.unwrap();
    for header in &a[2..] {
        run.mock.inject(peer.addr(), filter_message(header, &FILTER)).await;
        run.flush_capped().await;
    }
    assert_eq!(run.mock.capped_requests_in_play(), 0);
}

#[tokio::test]
async fn pending_cut_returns_credit_for_the_winning_range() {
    let fork = Host::anchor_height() + 4;
    let mut run = crate::test_utils::SUBSCRIPTION_CAP
        .scope(one_credit(), receive_losing_filters_after_notice(false))
        .await;
    let network: Arc<dyn NetworkManager> = run.mock.clone();
    run.manager.filter_pipeline.extend_target(fork + 3);
    run.manager
        .filter_pipeline
        .send_pending(&mut run.manager.requests, &run.manager.header_storage)
        .await
        .unwrap();
    assert!(run.mock.filter_entry(fork + 3).is_some());
    run.manager.tick(&network).await.unwrap();
    assert!(run.mock.filter_entry(fork + 3).is_none(), "cut kept the losing request");
    assert!(run.mock.filter_entry(fork + 1).is_some());
    assert_eq!(run.mock.capped_requests_in_play(), 1);
}

#[tokio::test]
async fn unusable_filter_frames_back_off_and_retry_on_another_peer() {
    let start = Host::anchor_height() + 3;
    for path in ["outside range", "unknown block", "duplicate", "bad filter", "buffered bad filter"]
    {
        let (mut run, a) = Run::syncing(false).await;
        let (_, _, peer) = run.mock.filter_entry(start).unwrap();
        let peer = peer.unwrap();
        tokio::time::pause();
        match path {
            "outside range" => run.mock.inject(peer.addr(), filter_message(&a[0], &FILTER)).await,
            "unknown block" => {
                run.mock
                    .inject(
                        peer.addr(),
                        NetworkMessage::CFilter(CFilter {
                            filter_type: 0,
                            block_hash: BlockHash::from_byte_array([19; 32]),
                            filter: FILTER.to_vec(),
                        }),
                    )
                    .await;
            }
            "duplicate" => {
                for index in [2, 2, 4, 5, 6, 7, 8, 9] {
                    run.mock.inject(peer.addr(), filter_message(&a[index], &FILTER)).await;
                    run.flush_capped().await;
                }
            }
            _ => {
                if path == "buffered bad filter" {
                    run.truncate_filter_headers(start - 1).await;
                }
                // The range finishes from another connection. Attribute its bad row to the first.
                for (index, header) in a.iter().enumerate().take(9).skip(2) {
                    let body: &[u8] = if index == 4 {
                        &[9]
                    } else {
                        &FILTER
                    };
                    run.mock.inject(peer.addr(), filter_message(header, body)).await;
                    run.flush_capped().await;
                }
                run.mock
                    .inject(
                        crate::test_utils::test_socket_address(2),
                        filter_message(&a[9], &FILTER),
                    )
                    .await;
                run.flush_capped().await;
                if path == "buffered bad filter" {
                    assert_eq!(run.pending_starts(), [start]);
                    store_filter_headers(&run.host, start, start + 7).await;
                    run.tick().await;
                }
            }
        }
        run.flush_capped().await;
        // Finish the old wire slot so both connections are eligible for a fresh send.
        run.mock.inject(peer.addr(), filter_message(&a[9], &FILTER)).await;
        run.flush_capped().await;
        let next = run.after_retry_delay(start).await;
        assert_ne!(next, peer, "retry after {path}");
        tokio::time::resume();
    }
}

#[tokio::test]
async fn filter_ranges_wait_for_credit_in_height_order() {
    let anchor = Host::anchor_height();
    let host = Host::new().await;
    let headers = host.chain(67, 1).await;
    store_filter_headers(&host, anchor + 1, anchor + 67).await;
    let mut run = Run::on(host, false, anchor).await;
    run.manager.set_state(crate::sync::SyncState::Syncing);
    run.manager.next_batch_to_store = anchor + 1;
    run.manager.filter_pipeline.init(anchor + 1, anchor + 1);
    for height in anchor + 2..=anchor + 67 {
        run.manager.filter_pipeline.extend_target(height);
    }
    run.manager
        .filter_pipeline
        .send_pending(&mut run.manager.requests, &run.manager.header_storage)
        .await
        .unwrap();
    assert_eq!(run.mock.capped_requests_in_play(), 64);
    assert!(run.mock.filter_entry(anchor + 64).is_some());
    assert!(run.mock.filter_entry(anchor + 65).is_none());
    for (offset, header) in headers.iter().enumerate() {
        let start = anchor + 1 + offset as u32;
        let entry = run.mock.filter_entry(start);
        assert!(entry.is_some(), "credit wake omitted range {start}");
        if entry.unwrap().2.is_none() {
            run.wake_range(start, header, 1);
        }
        let peer = run.mock.filter_entry(start).unwrap().2.unwrap();
        run.mock.inject(peer.addr(), filter_message(header, &FILTER)).await;
        run.flush_capped().await;
        assert!(run.mock.filter_entry(start).is_none(), "range {start} still live");
        if offset == 0 {
            assert!(
                run.mock.filter_entry(anchor + 65).is_some(),
                "returned credit did not run the sender"
            );
        }
    }
    assert_eq!(run.mock.capped_requests_in_play(), 0);
    let asked = run.requests().await;
    assert_eq!(asked, (anchor + 1..=anchor + 67).map(|h| (h, h)).collect::<Vec<_>>());
    assert_eq!(run.filters().await.1, anchor + 67);
}
