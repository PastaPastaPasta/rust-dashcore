//! The filters manager as a chain subscriber (PLAN-r0 §2.5, PLAN-r1 §2.5, §2.6 and §4.3, Q4):
//! the wallets' rewind once per reorg, from the frontier it committed, and a refusal's
//! fail-stop, against a chain host on its store.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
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
use crate::client::chain::{ChainSub, ResyncWhy, SubItem, SubKind};
use crate::error::{StorageError, StorageResult};
use crate::network::{NetworkEvent, NetworkManager, RequestKey};
use crate::storage::{
    BlockHeaderStorage, FilterHeaderStorage, FilterStorage, PersistentBlockHeaderStorage,
    PersistentFilterHeaderStorage, PersistentFilterStorage, StorageManager,
};
use crate::sync::{SyncEvent, SyncManager, SyncManagerProgress, SyncManagerTaskContext};
use crate::test_utils::MockNetworkManager;

/// A wallet that records each `truncate_above`, and refuses every one when `refuse`.
struct ReorgWallet {
    synced: u32,
    truncates: Arc<Mutex<Vec<u32>>>,
    refuse: bool,
    /// A script the wallet [`PAYEE`] watches; with none, no wallet is ever behind.
    paid: Option<ScriptBuf>,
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
    fn update_wallet_synced_height(&mut self, _wallet_id: &WalletId, height: CoreBlockHeight) {
        self.synced = height;
    }
    fn truncate_above(&mut self, height: CoreBlockHeight) -> Result<(), WalletError> {
        self.truncates.lock().push(height);
        if self.refuse {
            return Err(WalletError::TruncateBelowChainLock {
                wallet_id: [7; 32],
                height,
                chain_locked: height + 1,
            });
        }
        self.synced = self.synced.min(height);
        Ok(())
    }
    fn update_wallet_last_processed_height(
        &mut self,
        _wallet_id: &WalletId,
        _height: CoreBlockHeight,
    ) {
    }
    fn subscribe_events(&self) -> broadcast::Receiver<WalletEvent> {
        broadcast::channel(1).1
    }
    fn apply_chain_lock(&mut self, _chain_lock: ChainLock) {}
}

/// The store's filters, whose `truncate_above` fails while `fail` is set.
struct Faulty {
    inner: PersistentFilterStorage,
    fail: AtomicBool,
}

#[async_trait]
impl FilterStorage for Faulty {
    async fn store_filter(&mut self, height: u32, filter: &[u8]) -> StorageResult<()> {
        self.inner.store_filter(height, filter).await
    }
    async fn store_filters(&mut self, start: u32, filters: Vec<Vec<u8>>) -> StorageResult<()> {
        self.inner.store_filters(start, filters).await
    }
    async fn load_filters(&self, range: Range<u32>) -> StorageResult<Vec<Vec<u8>>> {
        self.inner.load_filters(range).await
    }
    async fn filter_tip_height(&self) -> StorageResult<u32> {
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
        let mut run = Run {
            host,
            manager,
            sub,
            mock: Arc::new(MockNetworkManager::new()),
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
        let network: Arc<dyn NetworkManager> = self.mock.clone();
        let peer = crate::test_utils::test_socket_address(1);
        let mut events = Vec::new();
        for (header, filter) in headers.iter().zip(filters) {
            let msg = NetworkMessage::CFilter(CFilter {
                filter_type: 0,
                block_hash: core_hash(header),
                filter: filter.clone(),
            });
            events.extend(self.manager.handle_message(peer, msg.into(), &network).await.unwrap());
        }
        events.extend(self.manager.tick(&network).await.unwrap());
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
        paid: None,
    };
    (Arc::new(RwLock::new(wallet)), truncates)
}

/// A filters manager on `host`'s store, scanning from its lowest header.
async fn manager(host: &Host, wallet: &Arc<RwLock<ReorgWallet>>) -> Manager {
    let floor = host.storage.block_headers().read().await.get_start_height().await.unwrap();
    let filters = Faulty {
        inner: PersistentFilterStorage::new(host.storage.store().clone()),
        fail: AtomicBool::new(false),
    };
    FiltersManager::new(
        Arc::clone(wallet),
        host.storage.block_headers(),
        host.storage.filter_headers(),
        Arc::new(RwLock::new(filters)),
        floor,
    )
    .await
    .with_chain(Some((host.subscribe(SubKind::Filters), host.fail())))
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
    let manager = manager(&host, &wallet).await;
    let a = host.chain(14, 1).await;
    store_filters(&host).await;
    store_filter_headers(&host, anchor + 1, anchor + 14).await;
    let before = {
        let filters = host.storage.filters();
        let filters = filters.read().await;
        filters.load_filters(anchor + 1..anchor + 11).await.unwrap()
    };

    let (messages, message_receiver) = mpsc::unbounded_channel();
    let events = broadcast::Sender::<SyncEvent>::new(100);
    let network_events = broadcast::Sender::<NetworkEvent>::new(100);
    let shutdown = CancellationToken::new();
    let (progress_sender, mut progress) = watch::channel(manager.progress());
    let mock = Arc::new(MockNetworkManager::new());
    let context = SyncManagerTaskContext {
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
    while mock.filter_batches().await.is_empty() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // `send_pending` declares every wanted batch on each call, the tick's included, and the
    // network de-duplicates a request in play: so count the requests sent, not declarations.
    let batches = mock.filter_batches().await;
    assert!(batches.iter().all(|b| *b == (anchor + 11, 4)), "a batch in flight: {batches:?}");
    tokio::time::sleep(Duration::from_millis(300)).await;
    let asks = mock
        .sent_messages()
        .await
        .into_iter()
        .filter(|m| matches!(m, NetworkMessage::GetCFilters(g) if g.start_height == anchor + 11))
        .count();
    assert_eq!(asks, 1, "the batch is requested once");
    assert_eq!(mock.requests_in_play().await, 1, "one request in play");
    let released = mock.released_keys().await;
    mock.clear_sent().await;

    let b = host.branch(&a, 4, 12, 2).await;
    let fail = host.fail();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while !fail.is_tripped() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(fail.is_tripped(), "the refusal trips the fail-stop");
    let asked = mock.filter_batches().await.len();
    let reason = fail.reason().unwrap();
    assert!(reason.contains("refused the reorg"), "{reason}");
    for header in &a[10..] {
        let msg = NetworkMessage::CFilter(CFilter {
            filter_type: 0,
            block_hash: core_hash(header),
            filter: FILTER.to_vec(),
        });
        messages.send((peer, Arc::new(msg.into()))).unwrap();
    }
    let on_b = [&a[..4], &b[..]].concat();
    host.branch(&on_b, 6, 12, 3).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(*truncates.lock(), [anchor + 4], "tried once, never again");
    assert_eq!(fail.reason().unwrap(), reason);
    assert_eq!(diagnostics.load(Ordering::Relaxed), 1, "one diagnostic");
    assert!(mock.sent_messages().await.is_empty(), "no message after the trip");
    assert_eq!(mock.filter_batches().await.len(), asked, "no request after the trip");
    assert_eq!(mock.released_keys().await, released, "no request settled after the trip");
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
    run.mock.release_requests_in_play().await;
    let asked = run.mock.filter_batches().await.len();
    let peers = NetworkEvent::PeersUpdated {
        addresses: vec![crate::test_utils::test_socket_address(1)],
        best_height: anchor + 12,
    };
    run.manager.handle_network_event(&peers, &network).await.unwrap();
    assert_eq!(run.mock.filter_batches().await.len(), asked, "no GetCFilters");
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
        assert_eq!(run.mock.released_keys().await, [RequestKey::CFilters(anchor + 3)]);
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
    let b = run.host.branch(&a, 6, 8, 2).await;
    let reorg = moved(&mut run.sub, &b[7], Some(anchor + 6)).await;
    run.handle(reorg).await;
    assert_eq!(run.truncates(), [anchor + 6]);
    assert_eq!(run.mock.released_keys().await, [RequestKey::CFilters(anchor + 3)]);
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
        events.extend(run.manager.handle_message(peer, msg.into(), &network).await.unwrap());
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
