//! Headers manager for parallel sync.
//!
//! Downloads and validates block headers from peers. Handles both initial sync
//! and post-sync header updates. Emits BlockHeadersStored events for other managers.
//!
//! Uses HeadersPipeline for parallel downloads across checkpoint-defined segments
//! during initial sync. The same pipeline is reused for post-sync updates.

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::Arc;

use super::chain_io::{report_header_misbehaviour, ChainIo};
use super::pipeline::ReadyBatch;
use crate::bridge::headers::{block_hash_from_base, BridgedHeaders};
use crate::chain::{Checkpoint, CheckpointManager};
use crate::client::chain::{Asked, HeaderMisbehaviour, Round};
use crate::error::{SyncError, SyncResult};
use crate::network::{NetworkManager, PeerRef, RequestKey};
use crate::storage::{BlockHeaderStorage, BlockHeaderTip, MetadataStorage};
use crate::sync::block_headers::HeadersPipeline;
use crate::sync::{
    BlockHeadersProgress, SyncEvent, SyncManager, SyncState, BEST_CHAINLOCK_METADATA_STORAGE_KEY,
};
use crate::types::HashedBlockHeader;
use crate::validation::{BlockHeaderValidator, Validator};
use dashcore::block::Header;
use dashcore::ephemerealdata::chain_lock::ChainLock;
use dashcore::network::message_blockdata::Inventory;
use dashcore::pow::DGW_PAST_BLOCKS;
use dashcore::{BlockHash, Network};
use tokio::sync::RwLock;
use tokio::time::Instant;

/// Core's `MAX_HEADERS_RESULTS`: a shorter reply ends a round.
const MAX_HEADERS_RESULTS: usize = 2000;

/// Headers manager for downloading and validating block headers.
///
/// This manager handles:
/// - Initial header sync using parallel pipeline (checkpoint-based segments)
/// - Post-sync header updates via inventory announcements
///
/// Generic over `H: BlockHeaderStorage` to allow different storage implementations.
pub struct BlockHeadersManager<H: BlockHeaderStorage, M: MetadataStorage> {
    /// Current progress of the manager.
    pub(super) progress: BlockHeadersProgress,
    /// Block header storage.
    pub(super) header_storage: Arc<RwLock<H>>,
    /// Metadata storage for persisting the best peer tip height.
    pub(super) metadata_storage: Arc<RwLock<M>>,
    /// Pipeline for parallel header downloads (used for both initial sync and post-sync).
    pub(super) pipeline: HeadersPipeline,
    /// Compiled-in checkpoints, which no fork may branch off below.
    checkpoint_manager: &'static CheckpointManager,
    /// Pending block announcements waiting for headers message (post-sync).
    pub(super) pending_announcements: HashMap<BlockHash, Instant>,
    /// Peers we've sent a GetHeaders to after sync, so Dash Core knows our tip
    /// and can send us header announcements instead of inv.
    pub(super) announced_peers: HashSet<SocketAddr>,
    /// The losses of every peer this task has handled (`SyncManager::losses_handled`). No
    /// completion is emitted while the network has counted more: it was computed on a
    /// connection that is gone, and the re-sync after the loss emits the real one.
    pub(super) losses_handled: u64,
    /// Network whose difficulty rules new headers are checked against.
    network: Network,
    /// Whether stored ChainLocks constrain forks.
    chainlocks_enabled: bool,
    /// Lowest height a wallet needs, which [`Self::extend_down`] syncs down to.
    pub(super) floor: Option<u32>,
    /// The header task's ingress (PLAN-r1 §2.2.3); `None` in production until the chain is
    /// wired.
    pub(super) chain: Option<ChainIo>,
    /// The tip segment's declared locator, with what the published state asked then.
    tip_asked: Option<(BlockHash, Asked)>,
    /// The state the last re-ask after a complete pipeline was made at: `(gen, tip_seq,
    /// observed)`.
    reasked: Option<(u64, u64, u64)>,
}

impl<H: BlockHeaderStorage, M: MetadataStorage> std::fmt::Debug for BlockHeadersManager<H, M> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BlockHeadersManager")
            .field("progress", &self.progress)
            .field("pipeline", &self.pipeline)
            .finish_non_exhaustive()
    }
}

impl<H: BlockHeaderStorage, M: MetadataStorage> BlockHeadersManager<H, M> {
    /// Create a new headers manager with the given storage and checkpoint manager.
    #[cfg(test)]
    pub async fn new(
        header_storage: Arc<RwLock<H>>,
        metadata_storage: Arc<RwLock<M>>,
        checkpoint_manager: &'static CheckpointManager,
        network: Network,
    ) -> SyncResult<Self> {
        Self::new_with_chainlocks_enabled(
            header_storage,
            metadata_storage,
            checkpoint_manager,
            network,
            true,
        )
        .await
    }

    /// Create a new headers manager with the client's effective ChainLock setting.
    pub async fn new_with_chainlocks_enabled(
        header_storage: Arc<RwLock<H>>,
        metadata_storage: Arc<RwLock<M>>,
        checkpoint_manager: &'static CheckpointManager,
        network: Network,
        chainlocks_enabled: bool,
    ) -> SyncResult<Self> {
        let tip = header_storage
            .read()
            .await
            .get_tip()
            .await
            .ok_or_else(|| SyncError::MissingDependency("No tip in storage".to_string()))?;

        // Restore persisted target height, fall back to tip height
        let target_height =
            metadata_storage.read().await.load_last_target_height().await.unwrap_or(tip.height());

        let mut initial_progress = BlockHeadersProgress::default();
        initial_progress.set_state(SyncState::WaitingForConnections);
        initial_progress.update_tip_height(tip.height());
        initial_progress.update_target_height(target_height);

        tracing::info!("BlockHeadersManager initialized at height {}", tip.height());

        Ok(Self {
            progress: initial_progress,
            header_storage,
            metadata_storage,
            pipeline: HeadersPipeline::new(checkpoint_manager),
            checkpoint_manager,
            pending_announcements: HashMap::new(),
            announced_peers: HashSet::new(),
            losses_handled: 0,
            network,
            chainlocks_enabled,
            floor: None,
            chain: None,
            tip_asked: None,
            reasked: None,
        })
    }

    /// The manager handing its batches to the header task through `io`; `None` leaves it
    /// storing them itself.
    #[cfg_attr(not(test), expect(dead_code, reason = "the client wires the chain in at the flip"))]
    pub(crate) fn with_chain(mut self, io: Option<ChainIo>) -> Self {
        self.chain = io;
        self
    }

    /// Declares the pipeline's requests, recording what the published state asks when the tip
    /// segment declares a new one: its reply's [`Round`] carries it (DEC-1955, DEC-1972).
    pub(super) async fn send_pending(
        &mut self,
        network: &Arc<dyn NetworkManager>,
    ) -> SyncResult<usize> {
        let asked = self.chain.as_ref().map(ChainIo::asked);
        let before = self.pipeline.tip_declared();
        let sent = self.pipeline.send_pending(network).await?;
        if let (Some(asked), Some(locator)) = (asked, self.pipeline.tip_declared()) {
            if before != Some(locator) {
                self.tip_asked = Some((locator, asked));
            }
        }
        Ok(sent)
    }

    /// Hands over what waits for the header task and answers its replies; the published tip is
    /// the manager's.
    pub(super) async fn drain_chain(
        &mut self,
        network: &Arc<dyn NetworkManager>,
    ) -> SyncResult<()> {
        let Some(io) = &mut self.chain else {
            return Ok(());
        };
        io.drain(network).await?;
        let s = io.status();
        self.progress.update_tip_height(s.tip.height);
        if io.settled() {
            self.pipeline.follow_tip(s.tip.height, block_hash_from_base(&s.tip.hash));
        }
        Ok(())
    }

    /// The round of a reply to the tip segment's request from `locator`, `n` headers long.
    fn round(
        &mut self,
        matched: Option<usize>,
        locator: Option<BlockHash>,
        n: usize,
    ) -> Option<Round> {
        let tip = matched.is_some_and(|id| self.pipeline.is_tip(id));
        let (declared, asked) = self.tip_asked.take_if(|(l, _)| tip && Some(*l) == locator)?;
        debug_assert_eq!(Some(declared), locator);
        Some(Round {
            asked,
            complete: n < MAX_HEADERS_RESULTS,
            unknown_announced: false,
        })
    }

    #[cfg(test)]
    pub(crate) fn chainlocks_enabled(&self) -> bool {
        self.chainlocks_enabled
    }

    pub(super) async fn tip(&self) -> SyncResult<BlockHeaderTip> {
        self.header_storage
            .read()
            .await
            .get_tip()
            .await
            .ok_or_else(|| SyncError::MissingDependency("storage not initialized".to_string()))
    }

    /// Sync the headers below the lowest stored one, down to [`Self::floor`].
    ///
    /// Splits the range at the checkpoints below the lowest stored header, down to the
    /// one that reaches the floor or genesis, and downloads the segments in parallel.
    /// It waits until the pipeline runs.
    pub(super) async fn extend_down(&mut self) -> SyncResult<()> {
        if self.pipeline.is_syncing_below() || !self.pipeline.is_initialized() {
            return Ok(());
        }
        let Some(floor) = self.floor else {
            return Ok(());
        };
        let storage = self.header_storage.read().await;
        let Some(start) = storage.get_start_height().await.filter(|start| floor < *start) else {
            self.floor = None;
            self.progress.update_missing_below(0);
            return Ok(());
        };
        self.progress.update_missing_below(start - floor);
        let mut join = storage
            .get_header(start)
            .await?
            .ok_or_else(|| SyncError::MissingDependency(format!("no header at {start}")))?
            .header()
            .prev_blockhash;
        drop(storage);

        let mut end = start;
        loop {
            let anchor = self.anchor_below(end);
            self.pipeline.sync_below(anchor.height(), *anchor.hash(), end - 1, join);
            if anchor.start_height() <= floor {
                tracing::info!(
                    "Syncing headers {}..{} below the stored ones",
                    anchor.height() + 1,
                    start
                );
                return Ok(());
            }
            end = anchor.start_height();
            join = anchor.headers().first().map(|first| first.header().prev_blockhash).ok_or_else(
                || {
                    SyncError::InvalidState(format!(
                        "checkpoint {} has no headers",
                        anchor.height()
                    ))
                },
            )?;
        }
    }

    /// The checkpoint below `start`, or genesis.
    fn anchor_below(&self, start: u32) -> Checkpoint {
        self.checkpoint_manager
            .last_checkpoint_before_height(start - 1)
            .cloned()
            .unwrap_or_else(|| Checkpoint::genesis(self.network))
    }

    /// Store the anchor below `start` and the `downloaded` headers joining it to `start`.
    async fn store_below(
        &mut self,
        start: u32,
        downloaded: &[HashedBlockHeader],
    ) -> SyncResult<()> {
        let anchor = self.anchor_below(start);
        if !downloaded.is_empty() {
            let ancestors = anchor.headers().iter().map(|header| *header.header()).collect();
            BlockHeaderValidator::new(self.network, ancestors, anchor.height())
                .validate(downloaded)?;
        }
        let mut headers = anchor.headers().to_vec();
        headers.extend_from_slice(downloaded);
        let mut storage = self.header_storage.write().await;
        let joins = storage.get_header(start).await?.map(|header| header.header().prev_blockhash)
            == headers.last().map(|last| *last.hash());
        if !joins {
            return Err(SyncError::Validation(format!("headers below {start} do not join it")));
        }
        storage.store_headers_at_height(&headers, anchor.start_height()).await?;
        if let Some(floor) = self.floor {
            self.progress.update_missing_below(anchor.start_height().saturating_sub(floor));
        }
        tracing::info!("Headers synced down to {}", anchor.start_height());
        Ok(())
    }

    /// The stored headers up to `height` the next one's difficulty is computed from.
    async fn ancestors(&self, height: u32) -> SyncResult<Vec<Header>> {
        let storage = self.header_storage.read().await;

        // A storage started at a checkpoint holds less history than a full window.
        let first = height
            .saturating_sub(DGW_PAST_BLOCKS as u32 - 1)
            .max(storage.get_start_height().await.unwrap_or(0));

        let headers = storage.load_headers(first..height + 1).await?;
        Ok(headers.iter().map(|header| *header.header()).collect())
    }

    /// Height and ancestors of the block `headers` extend, a stored block or a
    /// segment's tip. `None` if it's neither, as then nothing follows from them.
    async fn attach_point(
        &self,
        headers: &[HashedBlockHeader],
    ) -> SyncResult<Option<(u32, Vec<Header>)>> {
        let Some(first) = headers.first() else {
            return Ok(None);
        };
        let parent = first.header().prev_blockhash;
        let height = self.header_storage.read().await.get_header_height_by_hash(&parent).await?;
        match height {
            Some(height) => Ok(Some((height, self.ancestors(height).await?))),
            None => Ok(self.pipeline.segment_ancestors(&parent)),
        }
    }

    /// Store an already validated headers batch.
    async fn store_headers(&mut self, headers: &[HashedBlockHeader]) -> SyncResult<BlockHeaderTip> {
        debug_assert!(!headers.is_empty());

        // Store headers
        self.header_storage.write().await.store_headers(headers).await?;

        let tip = self.tip().await?;

        // Update state
        self.progress.update_tip_height(tip.height());
        self.progress.add_processed(headers.len() as u32);

        Ok(tip)
    }

    /// Handle incoming headers message (used for both initial sync and post-sync).
    pub(super) async fn handle_headers_pipeline(
        &mut self,
        peer: SocketAddr,
        sender: Option<PeerRef>,
        headers: &[HashedBlockHeader],
        network: &Arc<dyn NetworkManager>,
    ) -> SyncResult<Vec<SyncEvent>> {
        if self.chain.is_some() && sender.is_none() {
            tracing::debug!("Dropping headers with no sending connection");
            return Ok(vec![]);
        }
        if !self.pipeline.is_initialized() {
            // Pipeline not initialized (shouldn't happen in normal flow)
            tracing::warn!("Received headers but pipeline not initialized");
            return Ok(vec![]);
        }

        let was_syncing = self.state() == SyncState::Syncing;
        let tip_was_complete = self.pipeline.is_tip_complete();

        // Capture the answered locator before routing advances `current_tip_hash`. An
        // empty response has nothing to key on, so it answers the tip segment's locator.
        let answered_locator = match headers.first() {
            Some(first) => Some(first.header().prev_blockhash),
            None => self.pipeline.active_tip_locator(),
        };

        if self.chain.is_some() {
        } else if let Some((height, ancestors)) = self.attach_point(headers).await? {
            let validator = BlockHeaderValidator::new(self.network, ancestors, height);
            if let Err(e) = validator.validate(headers) {
                network.ban_peer(peer).await;
                return Err(e.into());
            }
        }

        // Route headers to the pipeline, validates checkpoint match.
        let matched = match self.pipeline.receive_headers(headers, sender.as_ref()) {
            Ok(matched) => matched,
            Err(e) => {
                if self.chain.is_none() {
                    network.ban_peer(peer).await;
                } else if let (Some(from), SyncError::Validation(_), Some(parent)) =
                    (&sender, &e, answered_locator)
                {
                    let storage = self.header_storage.read().await;
                    let stored = storage.get_header_height_by_hash(&parent).await.ok().flatten();
                    let segment =
                        self.pipeline.segment_ancestors(&parent).map(|(height, _)| height);
                    if stored.is_some() && stored == segment {
                        report_header_misbehaviour(network, from, checkpoint_verdict(headers, &e));
                    }
                }
                return Err(e);
            }
        };

        let round = self.round(matched, answered_locator, headers.len());
        let round =
            round.zip(sender.clone()).map(|(r, from)| (from, headers.last().map(|h| *h.hash()), r));
        if matched.is_some() {
            if let Some(locator) = answered_locator {
                network.release_request(RequestKey::Headers(locator)).await;
            }
        } else if !headers.is_empty() && self.chain.is_none() {
            if let Some(fork_height) = self.fork_height(headers).await? {
                return Ok(vec![SyncEvent::ForkDetected {
                    fork_height,
                }]);
            }
            tracing::debug!(
                "Headers not matched by pipeline (prev_hash: {}), may be post-sync update",
                headers[0].header().prev_blockhash
            );
        }

        // Process ready-to-store segments
        let mut events = Vec::new();
        let ready_batches = self.pipeline.take_ready_to_store();

        // Draining can expose new segments at the end of the active window, so
        // refill only after next_to_store has advanced. Skip unsolicited headers.
        if was_syncing || !tip_was_complete {
            let sent = self.send_pending(network).await?;
            if sent > 0 {
                tracing::debug!("Pipeline declared {} new request(s)", sent);
            }
        }

        let offered = self.chain.is_some() && !ready_batches.is_empty();
        events.extend(self.store_ready_batches(ready_batches, round).await?);
        // Headers no segment takes, a fork's or a peer's announcement, go to the task as they
        // came: it chooses the chain, and answers an unconnecting batch.
        if let (None, false, Some(io), Some(from)) =
            (matched, headers.is_empty(), &mut self.chain, sender)
        {
            let bridged = BridgedHeaders::from_hashed(headers)
                .map_err(|e| SyncError::Validation(format!("headers from {peer}: {e}")))?;
            io.offer(from, bridged, None)?;
        }
        self.pipeline.send_below(network).await;

        // After storing unsolicited post-sync headers, mark the tip complete so the next header goes through
        // the clean reset path. Don't mark complete during active catch-up.
        if !was_syncing && tip_was_complete && (offered || !events.is_empty()) {
            self.pipeline.mark_tip_complete();
        }

        if was_syncing {
            events.extend(self.finalize_sync_if_complete(network).await?);
        }

        if matched.is_some() {
            self.progress.bump_last_activity();
        }
        Ok(events)
    }

    /// Height where `headers` branch off the stored chain below its tip, if they
    /// do. A branch off below the best ChainLock, or below the newest checkpoint
    /// the stored chain reaches, is not followed: the blocks they fix are final.
    async fn fork_height(&self, headers: &[HashedBlockHeader]) -> SyncResult<Option<u32>> {
        let storage = self.header_storage.read().await;

        // Skip the headers we already store: a peer may resend part of our chain.
        for header in headers {
            if storage.get_header_height_by_hash(header.hash()).await?.is_some() {
                continue;
            }

            let parent = storage.get_header_height_by_hash(&header.header().prev_blockhash).await?;
            let tip = storage.get_tip_height().await;
            let Some(fork_height) = parent.filter(|&parent| tip.is_some_and(|tip| parent < tip))
            else {
                return Ok(None);
            };

            if let Some(checkpoint) = tip
                .and_then(|tip| self.checkpoint_manager.last_checkpoint_before_height(tip))
                .filter(|checkpoint| fork_height < checkpoint.height())
            {
                tracing::warn!(
                    "Ignoring a fork at height {}, below the checkpoint at {}",
                    fork_height,
                    checkpoint.height()
                );
                return Ok(None);
            }

            if self.chainlocks_enabled {
                let chain_lock = self
                    .metadata_storage
                    .read()
                    .await
                    .load_metadata::<ChainLock>(BEST_CHAINLOCK_METADATA_STORAGE_KEY)
                    .await?;
                if let Some(chain_lock) = chain_lock.filter(|cl| fork_height < cl.block_height) {
                    tracing::warn!(
                        "Ignoring a fork at height {}, below the ChainLock at {}",
                        fork_height,
                        chain_lock.block_height
                    );
                    return Ok(None);
                }
            }

            return Ok(Some(fork_height));
        }

        Ok(None)
    }

    /// Write segments that finished downloading into storage.
    ///
    /// Split out of [`Self::handle_headers_pipeline`] so `tick` can promote
    /// headers too. Promotion used to be reachable only from there — i.e. only
    /// when a `Headers` message arrived — which leaves a sync no way to finish
    /// itself: once the last segment completes, no further `Headers` will ever
    /// come, and the already-downloaded, already-validated tail simply stays in
    /// memory. A testnet restore was found frozen exactly there, with 1,046,289
    /// headers buffered and the stored tip stuck at 1,474,000 while peers
    /// stayed connected and chain locks kept arriving.
    ///
    /// Takes the batches rather than draining them itself, so callers keep
    /// `take_ready_to_store` → `send_pending` → store ordering: draining can
    /// expose a new segment at the end of the active window, and the refill
    /// should pick it up in the same pass.
    pub(super) async fn store_ready_batches(
        &mut self,
        ready_batches: Vec<ReadyBatch>,
        round: Option<(PeerRef, Option<BlockHash>, Round)>,
    ) -> SyncResult<Vec<SyncEvent>> {
        if let Some(io) = &mut self.chain {
            let round = round.filter(|(_, last, _)| last.is_some() || self.pipeline.is_complete());
            return offer_ready(io, ready_batches, round).map(|()| Vec::new());
        }
        let mut events = Vec::new();

        for (_start_height, batch_headers, _) in ready_batches {
            if !batch_headers.is_empty() {
                // Validate chain continuity with current tip
                let tip = self.tip().await?;
                if batch_headers[0].header().prev_blockhash != *tip.hash() {
                    return Err(SyncError::Validation(format!(
                        "Segment chain break: expected prev {}, got {}",
                        tip.hash(),
                        batch_headers[0].header().prev_blockhash
                    )));
                }

                // Clear any pending announcements for headers we're storing
                for header in &batch_headers {
                    self.pending_announcements.remove(header.hash());
                }

                let new_tip = self.store_headers(&batch_headers).await?;
                events.push(SyncEvent::BlockHeadersStored {
                    tip_height: new_tip.height(),
                });
            }
        }

        // Last, and without failing, as the batches above already left the pipeline
        // and their events would otherwise be dropped.
        if let Err(e) = self.store_completed_below().await {
            tracing::warn!("Failed to store the headers synced below: {}", e);
        }

        Ok(events)
    }

    /// Store the segments below that finished downloading, from the highest down.
    pub(super) async fn store_completed_below(&mut self) -> SyncResult<()> {
        while let Some(below) = self.pipeline.take_below() {
            let start = self.header_storage.read().await.get_start_height().await;
            let start = start.ok_or_else(|| {
                SyncError::MissingDependency("no headers stored to sync below".to_string())
            })?;
            if let Err(e) = self.store_below(start, &below).await {
                // `extend_down` starts the segments again only once none is left.
                self.pipeline.clear_below();
                return Err(e);
            }
        }
        Ok(())
    }

    /// Close out an initial sync whose pipeline has nothing left to download.
    ///
    /// Extracted alongside [`Self::store_ready_batches`] and for the same
    /// reason: a promotion driven by `tick` has to be able to reach the
    /// completion it just made possible, or the manager stores the last
    /// segment and then sits in `Syncing` forever.
    pub(super) async fn finalize_sync_if_complete(
        &mut self,
        network: &Arc<dyn NetworkManager>,
    ) -> SyncResult<Vec<SyncEvent>> {
        if !self.pipeline.is_complete() {
            return Ok(Vec::new());
        }

        // If blocks were announced during sync, request them before finalizing the sync
        if self.chain.is_none() && !self.pending_announcements.is_empty() {
            tracing::info!(
                "Pipeline complete but {} blocks announced during sync, requesting headers",
                self.pending_announcements.len()
            );
            self.pipeline.reset_tip_segment();
            self.send_pending(network).await?;
            return Ok(Vec::new());
        }

        let tip_height = match &self.chain {
            None => self.tip().await?.height(),
            Some(io) => {
                let s = io.status();
                if !io.settled() {
                    return Ok(Vec::new());
                }
                if !s.caught_up || s.behind {
                    self.reask(network).await?;
                    return Ok(Vec::new());
                }
                s.tip.height
            }
        };

        let disconnects = network.disconnects();
        if disconnects > self.losses_handled {
            tracing::debug!(
                "Headers caught up on a lost connection (disconnects {} > {}), not complete",
                disconnects,
                self.losses_handled
            );
            return Ok(Vec::new());
        }

        // Synced to the tip and no pending announcements, finalize and emit event
        self.progress.update_target_height(tip_height);
        self.progress.set_state(SyncState::Synced);
        tracing::info!("Headers sync complete at height {}", tip_height);
        Ok(vec![SyncEvent::BlockHeaderSyncComplete {
            tip_height,
            connection_epoch: disconnects,
        }])
    }

    /// Asks the tip again from the published tip, once per published state, when the task has
    /// taken every batch to it but no round has caught it up: a round whose request named an
    /// older tip is dropped (PLAN-S6 R3).
    async fn reask(&mut self, network: &Arc<dyn NetworkManager>) -> SyncResult<()> {
        let Some(s) = self.chain.as_ref().map(ChainIo::status) else {
            return Ok(());
        };
        let at = (s.gen.0, s.tip_seq, s.observed);
        let tip = self.tip().await?;
        if self.reasked == Some(at) || *tip.hash() != block_hash_from_base(&s.tip.hash) {
            return Ok(());
        }
        self.reasked = Some(at);
        self.pipeline.reset_tip_segment();
        self.send_pending(network).await?;
        Ok(())
    }

    /// Handle inventory announcements for new blocks.
    ///
    /// During initial sync, Dash Core sends inv (not header announcements) because
    /// it doesn't think we have the parent block. We track these announcements so
    /// we can request headers after sync completes.
    ///
    /// When synced, we expect unsolicited header announcements. The tick handler
    /// uses a timeout to send fallback GetHeaders if headers don't arrive.
    pub(super) async fn handle_inventory(
        &mut self,
        inv: &[Inventory],
        _network: &Arc<dyn NetworkManager>,
    ) -> SyncResult<()> {
        for inv_item in inv {
            if let Inventory::Block(block_hash) = inv_item {
                // Check if already pending
                if self.pending_announcements.contains_key(block_hash) {
                    continue;
                }

                // Check if we already have this block
                if let Ok(Some(_)) =
                    self.header_storage.read().await.get_header_height_by_hash(block_hash).await
                {
                    continue;
                }

                tracing::info!("New block announced via inv: {}", block_hash);
                if let Some(io) = &self.chain {
                    io.unknown_hash();
                }
                self.pending_announcements.insert(*block_hash, Instant::now());
            }
        }

        Ok(())
    }
}

/// The verdict on a reply whose header at a checkpoint's height is not the checkpoint: a reply
/// whose headers don't chain is charged 20 first, as Core charges it
/// (`net_processing.cpp:3357-3358`), and draws no ban.
pub(super) fn checkpoint_verdict(
    headers: &[HashedBlockHeader],
    e: &SyncError,
) -> HeaderMisbehaviour {
    if headers.windows(2).all(|w| w[1].header().prev_blockhash == *w[0].hash()) {
        return HeaderMisbehaviour {
            result: Some(dash_consensus::BlockValidationResult::Checkpoint),
            reason: e.to_string(),
            weight: 100,
        };
    }
    HeaderMisbehaviour {
        result: None,
        reason: "non-continuous headers sequence".into(),
        weight: 20,
    }
}

/// Hands `ready` to the task in order, each reply under its own sender,
/// with `round` on the batch that ends with its reply's last header, or after them for an empty
/// reply. A round whose headers wait behind a lower segment is dropped.
fn offer_ready(
    io: &mut ChainIo,
    ready: Vec<ReadyBatch>,
    mut round: Option<(PeerRef, Option<BlockHash>, Round)>,
) -> SyncResult<()> {
    for (_, batch, runs) in ready {
        let mut remaining = batch.as_slice();
        for (from, len) in runs {
            let (run, rest) = remaining
                .split_at_checked(len)
                .ok_or_else(|| SyncError::InvalidState("header run exceeds batch".into()))?;
            let last = run.last().map(|h| *h.hash());
            let r =
                round.take_if(|(p, l, _)| p.conn() == from.conn() && *l == last).map(|(.., r)| r);
            let headers = BridgedHeaders::from_hashed(run)
                .map_err(|e| SyncError::Validation(format!("headers from {}: {e}", from.addr())))?;
            io.offer(from, headers, r)?;
            remaining = rest;
        }
        if !remaining.is_empty() {
            return Err(SyncError::InvalidState("headers without a sending connection".into()));
        }
    }
    if let Some((peer, None, r)) = round {
        io.offer(peer, BridgedHeaders::default(), Some(r))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::network::{MessageType, NetworkEvent};
    use crate::storage::{
        DiskStorageManager, PersistentBlockHeaderStorage, PersistentMetadataStorage, StorageManager,
    };
    use crate::sync::block_headers::pipeline::ACTIVE_SEGMENT_WINDOW;
    use crate::sync::block_headers::segment_state::SegmentState;
    use crate::sync::{ManagerIdentifier, ProgressPercentage, SyncManager, SyncManagerProgress};
    use crate::test_utils::{test_socket_address, MockNetworkManager};
    use dashcore::network::message::NetworkMessage;
    use test_case::test_case;

    type TestBlockHeadersManager =
        BlockHeadersManager<PersistentBlockHeaderStorage, PersistentMetadataStorage>;

    fn create_test_checkpoint_manager() -> &'static CheckpointManager {
        CheckpointManager::for_network(dashcore::Network::Testnet)
    }

    async fn create_test_manager() -> TestBlockHeadersManager {
        let mut storage = DiskStorageManager::with_temp_dir().await.unwrap();
        // Store a genesis header so the manager can initialize
        let genesis = Header::dummy_batch(0..1);
        storage
            .store_headers(
                &genesis.iter().map(crate::types::HashedBlockHeader::from).collect::<Vec<_>>(),
            )
            .await
            .unwrap();
        let checkpoint_manager = create_test_checkpoint_manager();
        BlockHeadersManager::new(
            storage.block_headers(),
            storage.metadata(),
            checkpoint_manager,
            Network::Regtest,
        )
        .await
        .expect("Failed to create BlockHeadersManager")
    }

    #[test_case(None, 5, Some(5); "no ChainLock")]
    #[test_case(Some(6), 5, None; "below the ChainLock")]
    #[test_case(Some(5), 5, Some(5); "at the ChainLock")]
    #[test_case(Some(3), 5, Some(5); "above the ChainLock")]
    #[tokio::test]
    async fn a_branch_off_below_the_best_chain_lock_is_no_fork(
        chain_locked: Option<u32>,
        branch_off: u32,
        expected: Option<u32>,
    ) {
        let mut storage = DiskStorageManager::with_temp_dir().await.unwrap();
        let stored = Header::dummy_batch(0..10);
        storage
            .store_headers(&stored.iter().map(HashedBlockHeader::from).collect::<Vec<_>>())
            .await
            .unwrap();
        if let Some(height) = chain_locked {
            let bytes = serde_json::to_vec(&ChainLock::dummy(height)).unwrap();
            storage.store_metadata(BEST_CHAINLOCK_METADATA_STORAGE_KEY, &bytes).await.unwrap();
        }
        let manager = BlockHeadersManager::new(
            storage.block_headers(),
            storage.metadata(),
            create_test_checkpoint_manager(),
            Network::Regtest,
        )
        .await
        .unwrap();

        let branch = Header {
            prev_blockhash: stored[branch_off as usize].block_hash(),
            ..Header::dummy(1_000)
        };

        assert_eq!(
            manager.fork_height(&[HashedBlockHeader::from(&branch)]).await.unwrap(),
            expected
        );
    }

    #[tokio::test]
    async fn disabled_chainlocks_do_not_refuse_a_fork_below_a_stored_lock() {
        let mut storage = DiskStorageManager::with_temp_dir().await.unwrap();
        let stored = Header::dummy_batch(0..10);
        storage
            .store_headers(&stored.iter().map(HashedBlockHeader::from).collect::<Vec<_>>())
            .await
            .unwrap();
        let bytes = serde_json::to_vec(&ChainLock::dummy(6)).unwrap();
        storage.store_metadata(BEST_CHAINLOCK_METADATA_STORAGE_KEY, &bytes).await.unwrap();
        let manager = BlockHeadersManager::new_with_chainlocks_enabled(
            storage.block_headers(),
            storage.metadata(),
            create_test_checkpoint_manager(),
            Network::Regtest,
            false,
        )
        .await
        .unwrap();
        let branch = Header {
            prev_blockhash: stored[3].block_hash(),
            ..Header::dummy(1_000)
        };
        assert_eq!(
            manager.fork_height(&[HashedBlockHeader::from(&branch)]).await.unwrap(),
            Some(3)
        );

        let manager = BlockHeadersManager::new_with_chainlocks_enabled(
            storage.block_headers(),
            storage.metadata(),
            create_test_checkpoint_manager(),
            Network::Regtest,
            true,
        )
        .await
        .unwrap();
        assert_eq!(manager.fork_height(&[HashedBlockHeader::from(&branch)]).await.unwrap(), None);
    }

    /// Blocks below the newest checkpoint the stored chain reaches are final, as
    /// below the best ChainLock. A checkpoint above the tip fixes nothing yet,
    /// or no fork could ever be followed before the chain reached it.
    #[test_case(49_999, None; "below the checkpoint")]
    #[test_case(50_000, Some(50_000); "at the checkpoint")]
    #[test_case(50_001, Some(50_001); "above the checkpoint")]
    #[tokio::test]
    async fn a_branch_off_below_the_newest_reached_checkpoint_is_no_fork(
        branch_off: u32,
        expected: Option<u32>,
    ) {
        let mut storage = DiskStorageManager::with_temp_dir().await.unwrap();
        let start = 49_990;
        let stored: Vec<_> =
            Header::dummy_batch(start..50_010).iter().map(HashedBlockHeader::from).collect();
        storage.store_headers_at_height(&stored, start).await.unwrap();
        let manager = BlockHeadersManager::new(
            storage.block_headers(),
            storage.metadata(),
            create_test_checkpoint_manager(),
            Network::Regtest,
        )
        .await
        .unwrap();

        let branch = Header {
            prev_blockhash: *stored[(branch_off - start) as usize].hash(),
            ..Header::dummy(1_000_000)
        };

        assert_eq!(
            manager.fork_height(&[HashedBlockHeader::from(&branch)]).await.unwrap(),
            expected
        );
    }

    /// Headers are validated as they arrive, on the tip or branching off below it:
    /// invalid ones are neither stored nor followed, and their peer is banned.
    #[test_case(4, true; "valid on the tip")]
    #[test_case(4, false; "invalid on the tip")]
    #[test_case(2, true; "valid fork")]
    #[test_case(2, false; "invalid fork")]
    #[tokio::test]
    async fn test_received_headers_are_validated(parent: usize, valid: bool) {
        let mut storage = DiskStorageManager::with_temp_dir().await.unwrap();
        let chain: Vec<HashedBlockHeader> = Header::dummy_chain(5, BlockHash::dummy(0))
            .iter()
            .map(HashedBlockHeader::from)
            .collect();
        storage.store_headers(&chain).await.unwrap();
        let mut manager = BlockHeadersManager::new(
            storage.block_headers(),
            storage.metadata(),
            create_test_checkpoint_manager(),
            Network::Regtest,
        )
        .await
        .unwrap();
        manager.pipeline.init(4, *chain[4].hash(), 4);
        manager.progress.set_state(SyncState::Synced);

        let parent_hash = *chain[parent].hash();
        let header = if valid {
            Header::dummy_chain(1, parent_hash)[0]
        } else {
            Header {
                prev_blockhash: parent_hash,
                ..Header::dummy(5)
            }
        };
        let mock = Arc::new(MockNetworkManager::new());
        let network: Arc<dyn NetworkManager> = mock.clone();
        let peer = test_socket_address(1);

        let result = manager.handle_headers_pipeline(peer, None, &[header.into()], &network).await;

        assert_eq!(result.is_ok(), valid);
        assert_eq!(
            mock.banned_peers().await,
            if valid {
                vec![]
            } else {
                vec![peer]
            }
        );
        let forked = result.is_ok_and(|events| {
            events.iter().any(|event| matches!(event, SyncEvent::ForkDetected { .. }))
        });
        assert_eq!(forked, valid && parent < 4);
        let tip = if valid && parent == 4 {
            5
        } else {
            4
        };
        assert_eq!(manager.tip().await.unwrap().height(), tip);
    }

    /// Create a manager in synced state with an initialized pipeline.
    async fn create_synced_manager() -> TestBlockHeadersManager {
        let mut manager = create_test_manager().await;
        let tip = manager.tip().await.unwrap();
        manager.pipeline.init(tip.height(), *tip.hash(), tip.height());
        manager.progress.set_state(SyncState::Synced);
        manager
    }

    /// Headers that finished downloading must reach storage even if no further
    /// `Headers` message ever arrives.
    ///
    /// Promotion used to hang off `handle_headers_pipeline` alone, so the last
    /// segment of a sync had nothing left to trigger it — the pipeline sat on
    /// fully downloaded, fully validated headers forever. Seen in the field on
    /// a testnet restore: 1,046,289 headers buffered, stored tip frozen at
    /// 1,474,000, peers healthy, chain locks still arriving.
    ///
    /// Asserts the completion too, not just the store: a regression that keeps
    /// the last segment but leaves the manager in `Syncing` is the same stall
    /// wearing a different hat.
    #[tokio::test]
    async fn test_tick_promotes_buffered_headers_with_no_further_messages() {
        let mut manager = create_test_manager().await;
        let tip = manager.tip().await.unwrap();
        let start_height = tip.height();

        manager.pipeline.init(start_height, *tip.hash(), start_height + 2);
        manager.progress.set_state(SyncState::Syncing);

        let mock = Arc::new(MockNetworkManager::new());
        let network: Arc<dyn NetworkManager> = mock.clone();

        // Issue the request the segment expects, so the headers below are a
        // legitimate answer to it rather than unsolicited.
        manager.pipeline.send_pending(&network).await.unwrap();

        // The headers land in the pipeline without the manager's own
        // message-driven promotion running — the state the field stall was in.
        let headers: Vec<HashedBlockHeader> =
            Header::dummy_chain(2, *tip.hash()).iter().map(HashedBlockHeader::from).collect();
        manager.pipeline.receive_headers(&headers, None).unwrap();
        assert!(
            manager.pipeline.total_buffered() > 0,
            "precondition: headers are downloaded but not yet promoted"
        );
        assert_eq!(
            manager.tip().await.unwrap().height(),
            start_height,
            "precondition: storage has not advanced"
        );

        // No further `Headers` will arrive. The periodic tick is the only
        // thing left that can finish the job.
        let events = manager.tick(&network).await.unwrap();

        assert!(
            manager.tip().await.unwrap().height() > start_height,
            "tick must promote buffered headers into storage"
        );
        assert!(
            events.iter().any(|e| matches!(e, SyncEvent::BlockHeadersStored { .. })),
            "the promotion must be reported, not done silently"
        );

        // Completing the pipeline must also be reachable from a tick: an empty
        // response closes the tip segment, and the next tick has to announce
        // the sync rather than leaving the manager in `Syncing` forever.
        manager.pipeline.send_pending(&network).await.unwrap();
        manager.pipeline.receive_headers(&[], None).unwrap();
        assert!(manager.pipeline.is_complete(), "precondition: nothing left to download");

        let events = manager.tick(&network).await.unwrap();

        assert_eq!(
            manager.state(),
            SyncState::Synced,
            "a tick over a complete pipeline must finish the sync"
        );
        assert!(
            events.iter().any(|e| matches!(e, SyncEvent::BlockHeaderSyncComplete { .. })),
            "completion must be announced, or downstream managers never start"
        );
    }

    /// Headers below the stored ones that fail to store must not take the
    /// forward batches stored alongside them down too, nor their events: those
    /// already left the pipeline, so nothing would download them again.
    #[tokio::test]
    async fn test_failed_store_below_keeps_forward_batches() {
        let storage = DiskStorageManager::with_temp_dir().await.unwrap();
        let stored: Vec<HashedBlockHeader> = Header::dummy_chain(3, BlockHash::dummy(1))
            .iter()
            .map(HashedBlockHeader::from)
            .collect();
        storage.block_headers().write().await.store_headers_at_height(&stored, 10).await.unwrap();
        let mut manager = BlockHeadersManager::new(
            storage.block_headers(),
            storage.metadata(),
            create_test_checkpoint_manager(),
            Network::Regtest,
        )
        .await
        .unwrap();
        let tip = manager.tip().await.unwrap();
        manager.pipeline.init(tip.height(), *tip.hash(), tip.height() + 2);

        // Headers below that join neither the anchor nor the stored ones.
        let below: Vec<HashedBlockHeader> = Header::dummy_chain(1, BlockHash::dummy(2))
            .iter()
            .map(HashedBlockHeader::from)
            .collect();
        manager.pipeline.sync_below(0, BlockHash::dummy(2), 1, *below[0].hash());
        manager.pipeline.receive_headers(&below, None).unwrap();

        let forward: Vec<HashedBlockHeader> =
            Header::dummy_chain(2, *tip.hash()).iter().map(HashedBlockHeader::from).collect();
        manager.pipeline.receive_headers(&forward, None).unwrap();
        let ready = manager.pipeline.take_ready_to_store();
        assert!(!ready.is_empty(), "precondition: the forward batch is ready");

        let events = manager.store_ready_batches(ready, None).await.unwrap();

        let stored_tip = tip.height() + 2;
        assert!(matches!(
            events.as_slice(),
            [SyncEvent::BlockHeadersStored { tip_height }] if *tip_height == stored_tip
        ));

        assert!(!manager.pipeline.is_syncing_below());
        assert_eq!(manager.tip().await.unwrap().height(), tip.height() + 2);
    }

    /// Syncs every checkpoint segment down to the floor at once: one adjacent to its
    /// checkpoint needs no download, a distant one does, and it stops at the floor, not genesis.
    #[tokio::test]
    async fn test_extend_down_descends_checkpoints_to_the_floor() {
        let chain: Vec<HashedBlockHeader> = Header::dummy_chain(130, BlockHash::dummy(1))
            .iter()
            .map(HashedBlockHeader::from)
            .collect();

        let storage = DiskStorageManager::with_temp_dir().await.unwrap();
        let headers = storage.block_headers();
        headers.write().await.store_headers_at_height(&chain[100..], 100).await.unwrap();
        let mut manager = BlockHeadersManager::new(
            headers.clone(),
            storage.metadata(),
            Box::leak(Box::new(CheckpointManager::dummy(&chain))),
            Network::Regtest,
        )
        .await
        .unwrap();
        manager.pipeline.init(129, *chain[129].hash(), 129);
        manager.floor = Some(30);

        manager.extend_down().await.unwrap();
        manager.store_completed_below().await.unwrap();
        assert!(manager.pipeline.is_syncing_below());
        assert_eq!(headers.read().await.get_start_height().await, Some(75));

        manager.pipeline.receive_headers(&chain[50..75], None).unwrap();
        manager.store_completed_below().await.unwrap();
        assert!(!manager.pipeline.is_syncing_below());
        assert_eq!(headers.read().await.get_start_height().await, Some(25));

        manager.extend_down().await.unwrap();
        assert_eq!(manager.floor, None);
        assert!(!manager.pipeline.is_syncing_below());
        assert_eq!(headers.read().await.get_start_height().await, Some(25));
        for height in 25..=129u32 {
            let stored = headers.read().await.get_header(height).await.unwrap();
            assert_eq!(stored.map(|header| *header.hash()), Some(*chain[height as usize].hash()));
        }
    }

    #[tokio::test]
    async fn test_block_headers_manager_new() {
        let manager = create_test_manager().await;
        assert_eq!(manager.identifier(), ManagerIdentifier::BlockHeader);
        assert_eq!(manager.state(), SyncState::WaitingForConnections);
        assert_eq!(manager.wanted_message_types(), [MessageType::Headers, MessageType::Inv]);
    }

    #[tokio::test]
    async fn test_headers_manager_progress() {
        let mut manager = create_test_manager().await;
        manager.progress.update_tip_height(100);
        manager.progress.update_target_height(200);
        manager.progress.add_processed(50);

        let progress = manager.progress();
        if let SyncManagerProgress::BlockHeaders(progress) = progress {
            assert_eq!(progress.state(), SyncState::WaitingForConnections);
            assert_eq!(progress.tip_height(), 100);
            assert_eq!(progress.target_height(), 200);
            assert_eq!(progress.processed(), 50);
            assert!(progress.last_activity().elapsed().as_secs() < 1);
        } else {
            panic!("Expected SyncManagerProgress::BlockHeaders");
        }
    }

    /// A target restored from storage or reported by peers can lag the stored tip,
    /// since peers report their height only when they connect.
    #[tokio::test]
    async fn test_target_height_never_below_tip() {
        let mut storage = DiskStorageManager::with_temp_dir().await.unwrap();
        let stored = Header::dummy_batch(0..10);
        storage
            .store_headers(&stored.iter().map(HashedBlockHeader::from).collect::<Vec<_>>())
            .await
            .unwrap();
        storage.store_last_target_height(5).await.unwrap();
        let mut manager = BlockHeadersManager::new(
            storage.block_headers(),
            storage.metadata(),
            create_test_checkpoint_manager(),
            Network::Regtest,
        )
        .await
        .unwrap();
        assert_eq!(manager.progress.target_height(), 9);

        let network: Arc<dyn NetworkManager> = Arc::new(MockNetworkManager::new());
        let lagging = NetworkEvent::PeersUpdated {
            addresses: vec![],
            best_height: 3,
        };
        manager.handle_network_event(&lagging, &network).await.unwrap();
        assert_eq!(manager.progress.target_height(), 9);
        assert_eq!(storage.load_last_target_height().await.unwrap(), 9);
    }

    #[tokio::test]
    async fn test_headers_manager_has_pipeline() {
        let manager = create_test_manager().await;
        assert!(!manager.pipeline.is_initialized());
        assert_eq!(manager.pipeline.segment_count(), 0);
    }

    #[tokio::test]
    async fn test_unsolicited_post_sync_header_batch_does_not_trigger_get_headers() {
        let mut manager = create_test_manager().await;
        let tip = manager.tip().await.unwrap();
        let tip_hash = *tip.hash();

        // Simulate completed sync: pipeline initialized with tip segment marked complete
        manager.pipeline.init(0, tip_hash, 0);
        manager.pipeline.mark_tip_complete();
        manager.progress.set_state(SyncState::Synced);

        let mock = Arc::new(MockNetworkManager::new());
        let network: Arc<dyn NetworkManager> = mock.clone();

        let headers = Header::dummy_chain(2, tip_hash)
            .into_iter()
            .map(HashedBlockHeader::from)
            .collect::<Vec<_>>();

        let events = manager
            .handle_headers_pipeline(test_socket_address(1), None, &headers, &network)
            .await
            .unwrap();

        // Header should have been stored
        assert_eq!(events.len(), 1);
        assert!(matches!(
            events[0],
            SyncEvent::BlockHeadersStored {
                tip_height: 2
            }
        ));

        // No GetHeaders request should have been sent
        assert!(mock.sent_messages().await.is_empty());
        assert!(mock.sent_to_messages().await.is_empty());

        // Tip segment marked complete again for the next unsolicited header
        assert!(manager.pipeline.is_tip_complete());
    }

    #[tokio::test]
    async fn test_response_cycle_refills_window_after_ordered_drain() {
        let mut manager = create_test_manager().await;
        let stored_tip = manager.tip().await.unwrap();
        let chain = Header::dummy_chain(ACTIVE_SEGMENT_WINDOW, *stored_tip.hash());

        let mut segments = Vec::new();
        for (id, header) in chain.iter().enumerate() {
            let start_hash = if id == 0 {
                *stored_tip.hash()
            } else {
                chain[id - 1].block_hash()
            };
            let target_hash = header.block_hash();
            let mut segment = SegmentState::new(
                id,
                id as u32,
                start_hash,
                Some(id as u32 + 1),
                Some(target_hash),
            );
            if id > 0 {
                segment.current_tip_hash = target_hash;
                segment.current_height = id as u32 + 1;
                segment.complete = true;
                segment.buffered_headers.push((*header).into());
            }
            segments.push(segment);
        }
        let next_locator = chain.last().expect("non-empty chain").block_hash();
        segments.push(SegmentState::new(
            ACTIVE_SEGMENT_WINDOW,
            ACTIVE_SEGMENT_WINDOW as u32,
            next_locator,
            None,
            None,
        ));
        manager.pipeline.set_segments_for_test(segments);
        manager.progress.set_state(SyncState::Syncing);

        let mock = Arc::new(MockNetworkManager::new());
        let network: Arc<dyn NetworkManager> = mock.clone();

        let events = manager
            .handle_headers_pipeline(test_socket_address(1), None, &[chain[0].into()], &network)
            .await
            .unwrap();

        assert_eq!(events.len(), ACTIVE_SEGMENT_WINDOW);
        let sent = mock.sent_messages().await;
        assert_eq!(sent.len(), 1, "response cycle did not refill active window");
        match &sent[0] {
            NetworkMessage::GetHeaders(request) => {
                assert_eq!(request.locator_hashes[0], next_locator);
            }
            other => panic!("Expected GetHeaders, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_peer_tip_announcement_lifecycle() {
        let mut manager = create_synced_manager().await;
        manager.pipeline.mark_tip_complete();
        let mock = Arc::new(MockNetworkManager::new());
        let network: Arc<dyn NetworkManager> = mock.clone();

        let addr = test_socket_address(1);
        let connect = NetworkEvent::PeerConnected(addr);

        // Connect sends a peer-targeted GetHeaders
        let events = manager.handle_network_event(&connect, &network).await.unwrap();
        assert!(events.is_empty());
        assert!(manager.announced_peers.contains(&addr));
        let sent_to = mock.sent_to_messages().await;
        assert_eq!(sent_to.len(), 1);
        assert_eq!(sent_to[0].0, addr);
        assert!(matches!(sent_to[0].1, NetworkMessage::GetHeaders(_)));

        // Same peer again sends nothing (already announced)
        manager.handle_network_event(&connect, &network).await.unwrap();
        assert_eq!(mock.sent_to_messages().await.len(), 1);

        // Disconnect removes from announced set
        let disconnect = NetworkEvent::PeerDisconnected(addr);
        manager.handle_network_event(&disconnect, &network).await.unwrap();
        assert!(!manager.announced_peers.contains(&addr));

        // Reconnect sends GetHeaders again
        manager.handle_network_event(&connect, &network).await.unwrap();
        assert!(manager.announced_peers.contains(&addr));
        assert_eq!(mock.sent_to_messages().await.len(), 2);
    }

    #[tokio::test]
    async fn test_peer_tip_announcement_guards() {
        // Not synced: peer connect does nothing
        let mut manager = create_test_manager().await;
        let mock = Arc::new(MockNetworkManager::new());
        let network: Arc<dyn NetworkManager> = mock.clone();
        let addr = test_socket_address(1);
        let connect = NetworkEvent::PeerConnected(addr);

        manager.handle_network_event(&connect, &network).await.unwrap();
        assert!(!manager.announced_peers.contains(&addr));
        assert!(mock.sent_to_messages().await.is_empty());

        // Active catch-up: peer connect skipped while pipeline has pending request
        let mut manager = create_synced_manager().await;
        let mock = Arc::new(MockNetworkManager::new());
        let network: Arc<dyn NetworkManager> = mock.clone();
        manager.pipeline.reset_tip_segment();
        manager.pipeline.send_pending(&network).await.unwrap();
        assert!(!mock.sent_messages().await.is_empty());

        manager.handle_network_event(&connect, &network).await.unwrap();
        assert!(!manager.announced_peers.contains(&addr));
        assert!(mock.sent_to_messages().await.is_empty());
    }

    #[tokio::test]
    async fn test_disconnect_preserves_pipeline_and_resumes_from_advanced_tip() {
        let mut manager = create_test_manager().await;
        let mock = Arc::new(MockNetworkManager::new());
        let network: Arc<dyn NetworkManager> = mock.clone();

        // Use a target below the first testnet checkpoint (50000) so the
        // pipeline produces a single open-ended tip segment.
        let initial_event = NetworkEvent::PeersUpdated {
            addresses: vec![test_socket_address(1)],
            best_height: 40_000,
        };
        manager.handle_network_event(&initial_event, &network).await.unwrap();
        assert_eq!(manager.state(), SyncState::Syncing);
        assert!(manager.pipeline.is_initialized());
        assert_eq!(manager.pipeline.segment_count(), 1);

        let sent = mock.sent_messages().await;
        assert_eq!(sent.len(), 1, "initial GetHeaders not sent");
        let initial_locator = match &sent[0] {
            NetworkMessage::GetHeaders(msg) => msg.locator_hashes[0],
            other => panic!("Expected GetHeaders, got {:?}", other),
        };
        mock.clear_sent().await;

        // Simulate a peer response. The single tip segment drains its buffer
        // through take_ready_to_store, advancing the storage tip and the
        // segment's current_tip_hash to advanced_hash.
        let header = Header::dummy_chain(1, initial_locator).remove(0);
        let advanced_hash = header.block_hash();
        manager
            .handle_headers_pipeline(test_socket_address(1), None, &[header.into()], &network)
            .await
            .unwrap();

        // Drain the follow-up GetHeaders that send_pending issued.
        let sent = mock.sent_messages().await;
        assert_eq!(sent.len(), 1, "follow-up GetHeaders not sent");
        match &sent[0] {
            NetworkMessage::GetHeaders(msg) => {
                assert_eq!(msg.locator_hashes[0], advanced_hash);
            }
            other => panic!("Expected GetHeaders, got {:?}", other),
        }
        mock.clear_sent().await;

        let disconnect_event = NetworkEvent::PeersUpdated {
            addresses: vec![],
            best_height: 40_000,
        };
        manager.handle_network_event(&disconnect_event, &network).await.unwrap();
        // The broker re-queues in-flight requests on disconnect, so the resumed request can go out.
        mock.release_requests_in_play().await;
        assert_eq!(manager.state(), SyncState::WaitingForConnections);
        assert!(
            manager.pipeline.is_initialized(),
            "pipeline must survive disconnect so resume can reuse validated state"
        );
        assert_eq!(manager.pipeline.segment_count(), 1);

        // Reconnect: start_sync must skip pipeline.init and resume by sending
        // GetHeaders from each segment's preserved current_tip_hash.
        manager.handle_network_event(&initial_event, &network).await.unwrap();
        assert_eq!(manager.state(), SyncState::Syncing);

        let sent = mock.sent_messages().await;
        assert_eq!(sent.len(), 1, "resumed GetHeaders not sent");
        let resumed_locator = match &sent[0] {
            NetworkMessage::GetHeaders(msg) => msg.locator_hashes[0],
            other => panic!("Expected GetHeaders, got {:?}", other),
        };
        assert_eq!(
            resumed_locator, advanced_hash,
            "GetHeaders on reconnect must use the preserved current_tip_hash"
        );
        assert_ne!(resumed_locator, initial_locator);
    }

    #[tokio::test]
    async fn test_disconnect_after_sync_resumes_and_catches_up() {
        let mut manager = create_synced_manager().await;
        let tip = manager.tip().await.unwrap();
        let synced_hash = *tip.hash();
        manager.pipeline.mark_tip_complete();
        assert!(manager.pipeline.is_tip_complete());

        let mock = Arc::new(MockNetworkManager::new());
        let network: Arc<dyn NetworkManager> = mock.clone();

        let disconnect_event = NetworkEvent::PeersUpdated {
            addresses: vec![],
            best_height: tip.height(),
        };
        manager.handle_network_event(&disconnect_event, &network).await.unwrap();
        // The broker re-queues in-flight requests on disconnect, so the resumed request can go out.
        mock.release_requests_in_play().await;
        assert_eq!(manager.state(), SyncState::WaitingForConnections);
        assert!(manager.pipeline.is_initialized());

        // Reconnect with a higher peer best_height (a new block was mined).
        let reconnect_event = NetworkEvent::PeersUpdated {
            addresses: vec![test_socket_address(1)],
            best_height: tip.height() + 1,
        };
        manager.handle_network_event(&reconnect_event, &network).await.unwrap();
        assert_eq!(manager.state(), SyncState::Syncing);

        let sent = mock.sent_messages().await;
        assert_eq!(sent.len(), 1, "resumed GetHeaders not sent");
        let resumed_locator = match &sent[0] {
            NetworkMessage::GetHeaders(msg) => msg.locator_hashes[0],
            other => panic!("Expected GetHeaders, got {:?}", other),
        };
        assert_eq!(resumed_locator, synced_hash);
    }

    #[tokio::test]
    async fn test_empty_headers_after_tip_announcement_is_harmless() {
        let mut manager = create_synced_manager().await;
        manager.pipeline.mark_tip_complete();
        let mock = Arc::new(MockNetworkManager::new());
        let network: Arc<dyn NetworkManager> = mock.clone();

        // Announce tip to a new peer
        let addr = test_socket_address(1);
        let connect = NetworkEvent::PeerConnected(addr);
        manager.handle_network_event(&connect, &network).await.unwrap();
        assert_eq!(mock.sent_to_messages().await.len(), 1); // the GetHeaders announcement
        mock.clear_sent().await;

        // Peer responds with empty headers (same height as us)
        let events = manager
            .handle_headers_pipeline(test_socket_address(1), None, &[], &network)
            .await
            .unwrap();

        // No events emitted, no requests sent, tip segment stays complete
        assert!(events.is_empty());
        assert!(mock.sent_messages().await.is_empty());
        assert!(mock.sent_to_messages().await.is_empty());
        assert!(manager.pipeline.is_tip_complete());
    }

    /// `BlockHeaderSyncComplete` carries the network's count of losses of every peer at the
    /// completion, so the managers that wait on it can tell a completion from after a
    /// disconnect from one before it whatever order they handle them in.
    #[tokio::test]
    async fn test_sync_complete_carries_the_connection_epoch() {
        let mut manager = create_test_manager().await;
        let tip = manager.tip().await.unwrap();
        let mock = Arc::new(MockNetworkManager::new());
        let network: Arc<dyn NetworkManager> = mock.clone();

        for epoch in 0..3u64 {
            if epoch > 0 {
                mock.set_connected(0);
                mock.release_requests_in_play().await;
                let manager_ref: &mut dyn SyncManager = &mut manager;
                manager_ref.losses_handled(epoch);
                manager_ref.stop_sync();
                mock.set_connected(1);
            }
            manager.pipeline.init(tip.height(), *tip.hash(), tip.height());
            manager.progress.set_state(SyncState::Syncing);
            manager.pipeline.send_pending(&network).await.unwrap();
            manager.pipeline.receive_headers(&[], None).unwrap();

            let events = manager.finalize_sync_if_complete(&network).await.unwrap();
            assert!(
                matches!(
                    events.as_slice(),
                    [SyncEvent::BlockHeaderSyncComplete { connection_epoch, .. }] if *connection_epoch == epoch
                ),
                "completion after {epoch} disconnects: {events:?}"
            );
        }
    }

    /// DEC-2007 M2: the sync peer's completing reply, handled after the network counted the loss
    /// of every peer but before this task handled it, completes nothing: it was computed on the
    /// lost connection. The loss's re-sync then completes at the new count.
    #[tokio::test]
    async fn test_no_completion_from_a_lost_connection() {
        let mut manager = create_test_manager().await;
        let tip = manager.tip().await.unwrap();
        let mock = Arc::new(MockNetworkManager::new());
        let network: Arc<dyn NetworkManager> = mock.clone();
        let restart = |manager: &mut TestBlockHeadersManager| {
            manager.pipeline.init(tip.height(), *tip.hash(), tip.height());
            manager.progress.set_state(SyncState::Syncing);
        };

        restart(&mut manager);
        manager.pipeline.send_pending(&network).await.unwrap();
        mock.set_connected(0);
        mock.release_requests_in_play().await;
        manager.pipeline.receive_headers(&[], None).unwrap();
        let events = manager.finalize_sync_if_complete(&network).await.unwrap();
        assert!(events.is_empty(), "a completion from the lost connection: {events:?}");
        assert_eq!(manager.state(), SyncState::Syncing);

        let manager_ref: &mut dyn SyncManager = &mut manager;
        manager_ref.losses_handled(1);
        let gone = NetworkEvent::PeersUpdated {
            addresses: vec![],
            best_height: 0,
        };
        manager_ref.handle_network_event(&gone, &network).await.unwrap();
        mock.set_connected(1);
        restart(&mut manager);
        manager.pipeline.send_pending(&network).await.unwrap();
        manager.pipeline.receive_headers(&[], None).unwrap();
        let events = manager.finalize_sync_if_complete(&network).await.unwrap();
        assert!(
            matches!(
                events.as_slice(),
                [SyncEvent::BlockHeaderSyncComplete {
                    connection_epoch: 1,
                    ..
                }]
            ),
            "{events:?}"
        );
    }

    /// DEC-2007 M1, through the task: a synced header manager lagged across a loss of every
    /// peer and a reconnect, with only the reconnect's `PeersUpdated` left after the skip, stops
    /// and starts once more.
    #[tokio::test]
    async fn a_lag_across_a_loss_and_a_reconnect_restarts_the_header_sync_once() {
        use crate::sync::sync_manager::SyncManagerTaskContext;
        use tokio::sync::{broadcast, mpsc, watch};
        use tokio_util::sync::CancellationToken;

        let mut manager = create_test_manager().await;
        manager.progress.set_state(SyncState::Synced);
        let mock = Arc::new(MockNetworkManager::new());
        let (_, message_receiver) = mpsc::unbounded_channel();
        let network_events = broadcast::Sender::<NetworkEvent>::new(1);
        let sync_events = broadcast::Sender::<SyncEvent>::new(100);
        let mut seen = sync_events.subscribe();
        let shutdown = CancellationToken::new();
        let context = SyncManagerTaskContext {
            message_receiver,
            sync_event_sender: sync_events,
            network_event_receiver: network_events.subscribe(),
            network: mock.clone(),
            shutdown: shutdown.clone(),
            progress_sender: watch::channel(manager.progress()).0,
        };
        let handle = tokio::spawn(manager.run(context));
        tokio::task::yield_now().await;

        let peer = test_socket_address(1);
        mock.set_connected(0);
        mock.set_connected(1);
        for event in [
            NetworkEvent::PeerDisconnected(peer),
            NetworkEvent::PeersUpdated {
                addresses: vec![],
                best_height: 0,
            },
            NetworkEvent::PeerConnected(peer),
            NetworkEvent::PeersUpdated {
                addresses: vec![peer],
                best_height: 0,
            },
        ] {
            network_events.send(event).unwrap();
        }
        let mut starts = 0;
        let mut count = |seen: &mut broadcast::Receiver<SyncEvent>| {
            while let Ok(event) = seen.try_recv() {
                assert!(!matches!(event, SyncEvent::ManagerError { .. }), "{event}");
                starts += usize::from(matches!(event, SyncEvent::SyncStart { .. }));
            }
            starts
        };
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while count(&mut seen) == 0 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        shutdown.cancel();
        assert_eq!(handle.await.unwrap().unwrap(), ManagerIdentifier::BlockHeader);
        assert_eq!(count(&mut seen), 1);
    }

    /// Metadata storage whose every call fails, as on a full or broken disk.
    struct FailingMetadataStorage;

    #[async_trait::async_trait]
    impl MetadataStorage for FailingMetadataStorage {
        async fn store_metadata(
            &mut self,
            _key: &str,
            _value: &[u8],
        ) -> crate::error::StorageResult<()> {
            Err(crate::StorageError::WriteFailed("disk full".to_string()))
        }
        async fn load_metadata<T: serde::de::DeserializeOwned + Send>(
            &self,
            _key: &str,
        ) -> crate::error::StorageResult<Option<T>> {
            Err(crate::StorageError::ReadFailed("disk gone".to_string()))
        }
        async fn store_last_target_height(
            &mut self,
            _height: u32,
        ) -> crate::error::StorageResult<()> {
            Err(crate::StorageError::WriteFailed("disk full".to_string()))
        }
        async fn load_last_target_height(&self) -> crate::error::StorageResult<u32> {
            Err(crate::StorageError::ReadFailed("disk gone".to_string()))
        }
    }

    /// A failed write of the target height must not cost the disconnect: the sync
    /// still stops when every peer is gone, and the reconnect still starts it.
    #[tokio::test]
    async fn test_peers_updated_survives_a_failed_target_height_write() {
        let mut storage = DiskStorageManager::with_temp_dir().await.unwrap();
        let genesis = Header::dummy_batch(0..1);
        storage
            .store_headers(
                &genesis.iter().map(crate::types::HashedBlockHeader::from).collect::<Vec<_>>(),
            )
            .await
            .unwrap();
        let mut manager = BlockHeadersManager::new(
            storage.block_headers(),
            Arc::new(RwLock::new(FailingMetadataStorage)),
            create_test_checkpoint_manager(),
            Network::Regtest,
        )
        .await
        .expect("Failed to create BlockHeadersManager");
        manager.progress.set_state(SyncState::Synced);
        let network: Arc<dyn NetworkManager> = Arc::new(MockNetworkManager::new());

        let manager_ref: &mut dyn SyncManager = &mut manager;
        let gone = NetworkEvent::PeersUpdated {
            addresses: vec![],
            best_height: 100,
        };
        let _ = manager_ref.handle_network_event(&gone, &network).await;
        assert_eq!(manager_ref.state(), SyncState::WaitingForConnections);

        let back = NetworkEvent::PeersUpdated {
            addresses: vec![test_socket_address(1)],
            best_height: 100,
        };
        let _ = manager_ref.handle_network_event(&back, &network).await;
        assert_eq!(manager_ref.state(), SyncState::Syncing);
    }
}
