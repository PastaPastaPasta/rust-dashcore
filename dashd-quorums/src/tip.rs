//! `NetQuorum`'s tip handling (v24.0.0 `llmq/net_quorum.cpp:377-404`): [`NetQuorumTip`], the only
//! subscriber for NetQuorum's tip events (PLAN-QM1b §3a); [`RecoverySteps`], what it runs after
//! its guards; and [`TipWorker`], its listener on V's signals.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;

use dash_consensus::BlockId;
use dash_llmq::qdata::SyncMode;
use dash_llmq::qdata::recovery::{Claim, plan_tip, process_block_log};
use dash_llmq::qdata::source::{EncryptedContributions, QuorumDataSource};
pub use dash_llmq::qdata::{Role, TipRef};
use dash_params::{LlmqParams, LlmqType};
use dash_primitives::BlockHash;
use dashd_chainstate::chain::backlog::{PostedTips, TipBacklog};
use dashd_chainstate::chain::{ServiceWait, ValidationInterface, WaitError, no_wait_marked};
use tracing::debug;

use crate::manager::QuorumManager;
use crate::net_quorum::{CaughtException, NetQuorum, StoredQuorum};
use crate::traits::{QuorumKeyStore, WarmExecutor};

/// What the connection check reads of one scanned quorum.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScannedQuorum {
    pub quorum_hash: BlockHash,
    pub base_hash: BlockHash,
    /// -1 for a base that isn't in the index.
    pub base_height: i32,
    /// The members' proTxHashes, in Core's order.
    pub members: Vec<[u8; 32]>,
}

/// One `ScanQuorums(type, tip, keepOldConnections)` with `IsQuorumRotationEnabled(params, tip)`
/// from the same chain state.
// Core: v24.0.2 src/llmq/net_quorum.cpp:413, :444; src/llmq/options.cpp:50-62
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct QuorumScan {
    pub quorums: Vec<ScannedQuorum>,
    pub rotation_enabled: bool,
}

/// CheckQuorumConnections (llmq/net_quorum.cpp v24.0.0 :438-497) for one type at `tip`, over
/// `scan`; applies its RegistryOps in order before returning. Never called on V's thread; holds no
/// NetCore or leaf lock across a read of V.
pub trait QuorumConnectionsCheck: Send + Sync {
    fn check(
        &self,
        llmq_type: LlmqType,
        params: &LlmqParams,
        tip: &TipRef,
        role: &Role,
        scan: QuorumScan,
    );
}

/// The check before P7-W3 installs its own: it does nothing.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoQuorumConnectionsCheck;

impl QuorumConnectionsCheck for NoQuorumConnectionsCheck {
    fn check(&self, _: LlmqType, _: &LlmqParams, _: &TipRef, _: &Role, _: QuorumScan) {}
}

/// A chain tip as the handler reads it: V's entry and its height and hash.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Tip {
    pub id: BlockId,
    pub at: TipRef,
}

/// What [`NetQuorumTip::updated_block_tip`] runs around the per-type connection checks.
pub trait TipSteps: Send + Sync {
    type Q;

    /// The tip's one question to V: each of `types` scanned for its count, the answers in the same
    /// order. Core scans each type twice per tip, for its connection check and for the recovery.
    /// Here every question costs the worker a wait for V and the DKG waits behind it, so both take
    /// their quorums from this answer (BL-1533).
    fn scan(&self, tip: &Tip, types: &[(LlmqType, usize)]) -> Vec<TypeScan<Self::Q>>;
    /// `m_qman.CleanupExpiredDataRequests()`.
    fn cleanup_expired_data_requests(&self);
    /// `TriggerQuorumDataRecoveryThreads(tip)` over each type's scan; `role` is never `None`. An
    /// error is Core's `ScanQuorums` throw, which leaves the tip handler.
    fn trigger_recovery(
        &self,
        role: Role,
        tip: &Tip,
        scans: Vec<RecoveryScan<Self::Q>>,
    ) -> Result<(), TipFault>;
    /// `StartCleanupOldQuorumDataThread(tip)`.
    fn start_cleanup_old_quorum_data(&self, tip: &Tip);
}

/// One type's scan at a tip: what the connection check reads of it, and the same quorums for the
/// recovery.
#[derive(Clone, Debug)]
pub struct Scanned<Q> {
    pub connections: QuorumScan,
    /// Each quorum with its hash, newest first.
    pub quorums: Vec<(BlockHash, Q)>,
}

/// [`Scanned`], or why there is none.
pub type TypeScan<Q> = Result<Scanned<Q>, ScanError>;

/// A type with the quorums its scan found, or why it found none.
pub type RecoveryScan<Q> = (LlmqType, Result<Vec<(BlockHash, Q)>, ScanError>);

/// What a tip step threw: the tip handler stops at it, as Core's throw leaves `UpdatedBlockTip`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TipFault(pub String);

/// Why a scan returned no quorums. The connection check skips its type then, whatever the reason.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ScanError {
    /// V is gone (stopped, or not yet bound): the scan is skipped quietly.
    VGone,
    /// A reorg took the tip off the active chain: the scan is skipped quietly.
    StaleTip,
    /// A store read failed: Core's `ScanQuorums` throws.
    Read(String),
}

/// The node's role as each tip event reads it: on a masternode its proTxHash is known only after
/// the active masternode's `Init`.
pub type RoleSource = Arc<dyn Fn() -> Role + Send + Sync>;

/// `NetQuorum`'s `CValidationInterface` half.
pub struct NetQuorumTip<T> {
    role: RoleSource,
    synced: Arc<dyn Fn() -> bool + Send + Sync>,
    llmqs: Vec<(LlmqType, LlmqParams)>,
    /// Each type with its `keepOldConnections`.
    counts: Vec<(LlmqType, usize)>,
    check: Arc<dyn QuorumConnectionsCheck>,
    steps: T,
}

impl<T: TipSteps> NetQuorumTip<T> {
    /// The handler over `llmqs` in `Params().GetConsensus().llmqs` order, with `synced` as
    /// `m_mn_sync.IsBlockchainSynced()` and the no-op connection check.
    pub fn new(
        role: RoleSource,
        synced: Arc<dyn Fn() -> bool + Send + Sync>,
        llmqs: Vec<(LlmqType, LlmqParams)>,
        steps: T,
    ) -> Self {
        Self {
            role,
            synced,
            counts: llmqs.iter().map(|(t, p)| (*t, usize::from(p.keep_old_connections))).collect(),
            llmqs,
            check: Arc::new(NoQuorumConnectionsCheck),
            steps,
        }
    }

    /// Installs P7-W3's `CheckQuorumConnections` in place of the no-op.
    pub fn with_connections_check(mut self, check: Arc<dyn QuorumConnectionsCheck>) -> Self {
        self.check = check;
        self
    }

    /// Every type's check with the role at `tip`, which it returns with the quorums it read. On a
    /// masternode V is asked before the wait for the identity, so that the two run side by side.
    fn check_connections(
        &self,
        tip: &Tip,
        identity: Option<&Receiver<()>>,
    ) -> (Role, Vec<RecoveryScan<T::Q>>) {
        let scans = self.steps.scan(tip, &self.counts);
        debug_assert_eq!(scans.len(), self.llmqs.len());
        if let Some(identity) = identity {
            let _ = identity.recv();
        }
        let role = (self.role)();
        let quorums = self.llmqs.iter().zip(scans).map(|((llmq_type, params), scan)| {
            let quorums = scan.map(|scanned| {
                self.check.check(*llmq_type, params, &tip.at, &role, scanned.connections);
                scanned.quorums
            });
            (*llmq_type, quorums)
        });
        let quorums = quorums.collect();
        (role, quorums)
    }

    /// The tip handler; a fault ends it before the old data cleanup. The turn's `done` drops after
    /// the checks: the DKG waits for the connections, not for the recovery.
    // Core: v24.0.0 src/llmq/net_quorum.cpp:390-404 NetQuorum::UpdatedBlockTip
    pub fn updated_block_tip(
        &self,
        new: Option<&Tip>,
        fork: Option<BlockId>,
        ibd: bool,
        turn: QuorumTurn,
    ) -> Result<(), TipFault> {
        let QuorumTurn {
            identity,
            done,
        } = turn;
        self.tip_steps(new, fork, ibd, identity.as_ref(), || drop(done))
    }

    fn tip_steps(
        &self,
        new: Option<&Tip>,
        fork: Option<BlockId>,
        ibd: bool,
        identity: Option<&Receiver<()>>,
        checked: impl FnOnce(),
    ) -> Result<(), TipFault> {
        if (self.role)() == Role::None {
            return Ok(());
        }
        let Some(new) = new else {
            return Ok(());
        };
        if ibd || Some(new.id) == fork {
            return Ok(());
        }
        if !(self.synced)() {
            return Ok(());
        }
        let (role, scans) = self.check_connections(new, identity);
        checked();
        self.steps.cleanup_expired_data_requests();
        self.steps.trigger_recovery(role, new, scans)?;
        self.steps.start_cleanup_old_quorum_data(new);
        Ok(())
    }

    /// The startup handler; a fault in the guarded path ends it before the per-type check. It
    /// keeps the turn to its end, past the second check.
    // Core: v24.0.0 src/llmq/net_quorum.cpp:377-386 NetQuorum::InitializeCurrentBlockTip
    pub fn initialize_current_block_tip(
        &self,
        tip: Option<&Tip>,
        ibd: bool,
        turn: QuorumTurn,
    ) -> Result<(), TipFault> {
        if (self.role)() == Role::None {
            return Ok(());
        }
        let identity = turn.identity.as_ref();
        self.tip_steps(tip, None, ibd, identity, || ())?;
        if let Some(tip) = tip {
            self.check_connections(tip, identity);
        }
        Ok(())
    }
}

/// [`TipSteps::scan`] as the node reads V.
pub trait TipScans: Send + Sync {
    type Q;
    fn scan(&self, tip: BlockId, types: &[(LlmqType, usize)]) -> Vec<TypeScan<Self::Q>>;
    /// Whether `tip` is still on the active chain, without a question to V.
    fn is_active(&self, tip: BlockId) -> bool;
}

/// QM1a-3's old quorum data cleanup, which `NetQuorumTip` calls last.
pub trait OldDataCleanup: Send + Sync {
    fn start_cleanup_old_quorum_data(&self, tip: BlockId, height: u32);
}

impl<S, C, M, W> OldDataCleanup for QuorumManager<S, C, M, W>
where
    S: QuorumKeyStore + Send + Sync + 'static,
    S::Error: Send + Sync + 'static,
    C: Send + Sync,
    M: Send + Sync,
    W: WarmExecutor + Send + Sync + 'static,
{
    fn start_cleanup_old_quorum_data(&self, tip: BlockId, height: u32) {
        QuorumManager::start_cleanup_old_quorum_data(self, tip, height);
    }
}

impl<T: OldDataCleanup + ?Sized> OldDataCleanup for Arc<T> {
    fn start_cleanup_old_quorum_data(&self, tip: BlockId, height: u32) {
        (**self).start_cleanup_old_quorum_data(tip, height);
    }
}

/// The node's [`TipSteps`]: the handler's data request cleanup and recovery jobs, and the
/// manager's old data cleanup.
pub struct RecoverySteps<S, E, K, W, Sc, Cl> {
    pub net: NetQuorum<S, E, K, W>,
    pub scan: Sc,
    pub cleanup: Cl,
    /// `m_quorums_recovery` (`-llmq-data-recovery`).
    pub enabled: bool,
    /// `m_sync_map` (`-llmq-qvvec-sync`).
    pub sync: Vec<(LlmqType, SyncMode)>,
}

impl<S, E, K, W, Sc, Cl> TipSteps for RecoverySteps<S, E, K, W, Sc, Cl>
where
    S: QuorumDataSource + Send + Sync + 'static,
    S::Q: StoredQuorum,
    S::Error: CaughtException,
    E: EncryptedContributions + Send + Sync + 'static,
    E::Error: CaughtException,
    K: QuorumKeyStore + Send + Sync + 'static,
    W: WarmExecutor + Send + Sync + 'static,
    Sc: TipScans<Q = S::Q>,
    Cl: OldDataCleanup,
{
    type Q = S::Q;

    fn scan(&self, tip: &Tip, types: &[(LlmqType, usize)]) -> Vec<TypeScan<S::Q>> {
        self.scan.scan(tip.id, types)
    }

    fn cleanup_expired_data_requests(&self) {
        self.net.cleanup_expired_data_requests();
    }

    // Core: v24.0.0 src/llmq/net_quorum.cpp:499-535,640-686 NetQuorum::TriggerQuorumDataRecoveryThreads
    fn trigger_recovery(
        &self,
        role: Role,
        tip: &Tip,
        scans: Vec<RecoveryScan<S::Q>>,
    ) -> Result<(), TipFault> {
        if !self.enabled {
            return Ok(());
        }
        if let Some(line) = process_block_log(role, self.enabled, tip.at.hash) {
            debug!(target: "llmq", "{line}");
        }
        // A reorg while the checks ran: as `ScanError::StaleTip` for every type.
        if !self.scan.is_active(tip.id) {
            return Ok(());
        }
        for (llmq_type, scanned) in scans {
            let scanned = match scanned {
                Ok(scanned) => scanned,
                Err(ScanError::VGone | ScanError::StaleTip) => continue,
                // The tip's one read isn't repeated. In Core the connection check's own scan, the
                // first of its two, throws out of the tip handler.
                // Core: v24.0.0 src/llmq/net_quorum.cpp:444, :509 ScanQuorums throws
                Err(ScanError::Read(e)) => {
                    return Err(TipFault(format!(
                        "NetQuorum::TriggerQuorumDataRecoveryThreads -- ScanQuorums: {e}"
                    )));
                }
            };
            let scans = [(llmq_type, scanned)];
            for plan in plan_tip(role, self.enabled, &self.sync, &scans, tip.at) {
                if let Some(line) = plan.no_data_needed_log(tip.at.height) {
                    debug!(target: "llmq", "{line}");
                    continue;
                }
                let hash = match plan {
                    dash_llmq::qdata::recovery::Plan::SkShare {
                        q,
                        ..
                    }
                    | dash_llmq::qdata::recovery::Plan::VvecSync {
                        q,
                    } => q.quorum_hash,
                    dash_llmq::qdata::recovery::Plan::NoDataNeeded {
                        ..
                    } => continue,
                };
                let Some((_, quorum)) = scans[0].1.iter().find(|(h, _)| *h == hash) else {
                    continue;
                };
                match plan.claim(quorum) {
                    Claim::Skip => {}
                    Claim::AlreadyRunning(line) => debug!(target: "llmq", "{line}"),
                    Claim::Claimed(job) => self.net.enqueue_recovery(job, quorum.clone()),
                }
            }
        }
        Ok(())
    }

    fn start_cleanup_old_quorum_data(&self, tip: &Tip) {
        if let Ok(height) = u32::try_from(tip.at.height) {
            self.cleanup.start_cleanup_old_quorum_data(tip.id, height);
        }
    }
}

/// `d-q-tip`'s end of one tip it shares with the masternode's `am1-tip` worker: it waits for the
/// identity at that tip, and drops `done` once the tip's connection checks have run. The default
/// is a tip it shares with nobody.
#[derive(Default)]
pub struct QuorumTurn {
    identity: Option<Receiver<()>>,
    done: Option<Sender<()>>,
}

/// `am1-tip`'s end of one tip.
///
/// Core runs the active masternode's update, `CheckQuorumConnections` and the DKG's update of a
/// tip on one thread. The node runs the first and last on `am1-tip` and the check on `d-q-tip`,
/// so at each tip the two workers wait for one another: the check for the identity at that tip
/// (BL-1538), then the DKG and the masternode's next tip for the check. They don't wait for the
/// tip's recovery trigger (BL-1533): it takes the role and the quorums the check had, and looks at neither
/// the masternode's state nor the DKG's. An observer's DKG waits for the whole tip
/// ([`TipBarrier`]).
///
/// The masternode's listener posts each tip to both workers under one lock, so both hear the same
/// tips in the same order and neither waits for a tip the other hasn't. An end that drops counts
/// as done, so a worker that panicked or has ended never blocks the other.
// Core: v24.0.0 src/init.cpp:2167, :2210; src/active/context.cpp:93-113
pub struct MasternodeTurn {
    identity: Sender<()>,
    done: Receiver<()>,
}

impl MasternodeTurn {
    fn pair() -> (QuorumTurn, MasternodeTurn) {
        let (identity, known) = channel();
        let (finished, done) = channel();
        let quorum = QuorumTurn {
            identity: Some(known),
            done: Some(finished),
        };
        let masternode = MasternodeTurn {
            identity,
            done,
        };
        (quorum, masternode)
    }

    /// The active masternode's own update for the tip has run: `d-q-tip` may read the identity.
    pub fn identity_known(self) -> QuorumChecked {
        let MasternodeTurn {
            identity,
            done,
        } = self;
        drop(identity);
        QuorumChecked(done)
    }
}

/// `d-q-tip`'s connection checks at one tip.
pub struct QuorumChecked(Receiver<()>);

impl QuorumChecked {
    /// Waits until they have run, or `d-q-tip` has given the tip up.
    pub fn wait(self) {
        let _ = self.0.recv();
    }
}

enum Event {
    Init(Option<BlockId>, bool),
    /// Outside initial block download.
    Updated(BlockId, Option<BlockId>),
}

/// [`NetQuorumTip`] on V's signals. The signals thread never waits, and the recovery trigger
/// reads V, so each event is posted, in order, to the worker `d-q-tip`, which runs the handler.
///
/// On a masternode it is no listener: the masternode's own posts to it
/// ([`updated_with_masternode`](Self::updated_with_masternode)).
pub struct TipWorker {
    tx: Mutex<Option<Sender<(Event, QuorumTurn)>>>,
    backlog: Arc<TipBacklog>,
}

/// Core runs `NetQuorum::UpdatedBlockTip` and the DKG's `CDKGSessionManager::UpdatedBlockTip`
/// (through `ActiveContext` or `ObserverContext`) on one serial validation-interface queue, so
/// the DKG learns of a tip only after `CheckQuorumConnections` has run for every tip before it.
/// The node runs them on separate workers; the DKG's waits on this barrier before it takes a tip,
/// so a stale check can never remove the connections a newer DKG session's
/// `EnsureQuorumConnections` set up.
///
/// The DKG's worker waits at tip h for h's own check, which is posted first: `d-q-tip`'s listener
/// comes before the DKG's, the reverse of Core. Checks of later tips are not waited for: when
/// blocks come faster than `d-q-tip` handles them, the DKG would take each tip only after the
/// whole backlog and could miss a session (BL-1400). Hence the node runs `NetQuorum(h)` before
/// `qdkgsman(h)`, where Core runs `qdkgsman(h)` first. For the connections that is an order
/// Core's queue gives too: Core's DKG thread runs `EnsureQuorumConnections` after its phase wait,
/// so it may land after `NetQuorum(h)` and later passes, and every check in h's DKG cycle keeps
/// h's current DKG block. This is the observer's barrier. On a masternode the DKG waits for the
/// same check through [`MasternodeTurn`], which also orders the active masternode's own update.
// Core: v24.0.0 src/init.cpp:2167, :2171, :2210 (registration order);
// src/llmq/net_quorum.cpp:390-405, :408-436; src/active/context.cpp:93-113;
// src/llmq/observer.cpp:27-33; src/llmq/net_dkg.cpp:850, :880-882
#[derive(Clone)]
pub struct TipBarrier(Arc<TipBacklog>);

impl TipBarrier {
    /// [`TipBacklog::wait_for_tip`] on `d-q-tip`.
    pub fn wait_for_tip(&self, tip: BlockId) {
        self.0.wait_for_tip(tip);
    }

    /// [`TipBacklog::posted`] on `d-q-tip`.
    pub fn posted(&self) -> PostedTips {
        self.0.posted()
    }
}

impl TipWorker {
    /// Spawns the worker over `tip`. `resolve` reads an entry's height and hash; `on_panic` gets
    /// the message of the first panic or [`TipFault`], after which the worker drops every event:
    /// Core's throw escapes the thread that runs the signals.
    pub fn spawn<T: TipSteps + 'static>(
        tip: NetQuorumTip<T>,
        resolve: Box<dyn Fn(BlockId) -> Option<Tip> + Send>,
        on_panic: Box<dyn Fn(String) + Send>,
    ) -> std::io::Result<(Arc<TipWorker>, JoinHandle<()>)> {
        let (tx, rx) = channel::<(Event, QuorumTurn)>();
        let backlog = Arc::new(TipBacklog::default());
        let run = backlog.run();
        let handle = std::thread::Builder::new().name("d-q-tip".into()).spawn(move || {
            debug_assert!(!no_wait_marked(), "d-q-tip carries no no-wait marker");
            let mut panicked = false;
            for (event, turn) in rx {
                let _open = run.take();
                if panicked {
                    continue;
                }
                // The handler takes the turn, so a fault drops it before `on_panic` runs.
                let run = catch_unwind(AssertUnwindSafe(|| match event {
                    Event::Init(id, ibd) => {
                        let at = id.and_then(&resolve);
                        tip.initialize_current_block_tip(at.as_ref(), ibd, turn)
                    }
                    Event::Updated(new, fork) => {
                        let at = resolve(new);
                        tip.updated_block_tip(at.as_ref(), fork, false, turn)
                    }
                }));
                let what = match run {
                    Ok(Ok(())) => continue,
                    Ok(Err(TipFault(what))) => what,
                    Err(p) => p
                        .downcast_ref::<&str>()
                        .map(|s| s.to_string())
                        .or_else(|| p.downcast_ref::<String>().cloned())
                        .unwrap_or_default(),
                };
                panicked = true;
                on_panic(what);
            }
        })?;
        let worker = Arc::new(TipWorker {
            tx: Mutex::new(Some(tx)),
            backlog,
        });
        Ok((worker, handle))
    }

    /// The barrier an observer's DKG worker waits on, and the validation queue's sync.
    pub fn barrier(&self) -> TipBarrier {
        TipBarrier(Arc::clone(&self.backlog))
    }

    fn post(&self, event: Event, turn: QuorumTurn) {
        if let Some(tx) = &*self.tx.lock().unwrap_or_else(PoisonError::into_inner) {
            let tip = match &event {
                Event::Init(tip, _) => *tip,
                Event::Updated(new, ..) => Some(*new),
            };
            self.backlog.post(tip);
            let _ = tx.send((event, turn));
        }
    }

    fn post_paired(&self, event: Event) -> MasternodeTurn {
        let (quorum, masternode) = MasternodeTurn::pair();
        self.post(event, quorum);
        masternode
    }

    /// The listener's `updated_block_tip` on a masternode, whose own listener calls it and gives
    /// the end it returns to `am1-tip`. `None` if the tip is not for this worker.
    pub fn updated_with_masternode(
        &self,
        new: BlockId,
        fork: Option<BlockId>,
        ibd: bool,
    ) -> Option<MasternodeTurn> {
        (!ibd).then(|| self.post_paired(Event::Updated(new, fork)))
    }

    /// The same for `initialize_current_block_tip`.
    pub fn init_with_masternode(&self, tip: Option<BlockId>, ibd: bool) -> MasternodeTurn {
        self.post_paired(Event::Init(tip, ibd))
    }

    /// Drops the sender: the worker ends after the events already posted.
    pub fn close(&self) {
        self.tx.lock().unwrap_or_else(PoisonError::into_inner).take();
    }
}

impl ValidationInterface for TipWorker {
    /// Posted outside initial block download only, as the handler does nothing in it.
    fn updated_block_tip(&self, new: BlockId, fork: Option<BlockId>, ibd: bool) {
        if !ibd {
            self.post(Event::Updated(new, fork), QuorumTurn::default());
        }
    }

    fn initialize_current_block_tip(&self, tip: Option<BlockId>, ibd: bool) {
        self.post(Event::Init(tip, ibd), QuorumTurn::default());
    }

    /// V waits for `d-q-tip` as Core's chain waits for its queue (BL-1400).
    fn release_point(&self, wait: &mut dyn ServiceWait) -> Result<(), WaitError> {
        self.backlog.limit(wait)
    }
}

#[cfg(test)]
mod tests;
