use std::sync::Mutex;
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use dash_evo::types::ProTxHash;
use dash_llmq::dkg::wire::QuorumDataRequest;
use dash_llmq::qdata::PeerId;
use dash_llmq::qdata::source::{QuorumData, ValidMnsAt};
use dash_params::{ChainParamsBuilder, Network, Release};

use dashd_chainstate::chain::signals;

use super::*;
use crate::net_quorum::tests::{ME, TestOperator, TestQuorum};
use crate::net_quorum::{NetQuorumParts, QuorumPeers, RecoveryEnv, RecoveryPool};
use crate::source::NoEncryptedContributions;
use crate::store::MemKeyStore;

type Log = Arc<Mutex<Vec<String>>>;

fn llmqs() -> Vec<(LlmqType, LlmqParams)> {
    let setup = ChainParamsBuilder::new(Network::Regtest, Release::V24_0).build().unwrap();
    setup.consensus.llmq_params().map(|(t, p)| (t, *p)).collect()
}

fn tip(height: i32) -> Tip {
    Tip {
        id: BlockId(height as u32),
        at: TipRef {
            height,
            hash: BlockHash::from([height as u8; 32]),
        },
    }
}

struct RecordingCheck(Log);

impl QuorumConnectionsCheck for RecordingCheck {
    fn check(&self, llmq_type: LlmqType, _: &LlmqParams, tip: &TipRef, _: &Role, _: QuorumScan) {
        self.0.lock().unwrap().push(format!("check {llmq_type:?} at {}", tip.height));
    }
}

/// An answer with no quorums for each type.
fn no_quorums<Q>(types: &[(LlmqType, usize)]) -> Vec<TypeScan<Q>> {
    let none = || Scanned {
        connections: QuorumScan::default(),
        quorums: Vec::new(),
    };
    types.iter().map(|_| Ok(none())).collect()
}

struct RecordingSteps(Log);

impl TipSteps for RecordingSteps {
    type Q = ();

    fn scan(&self, _: &Tip, types: &[(LlmqType, usize)]) -> Vec<TypeScan<()>> {
        no_quorums(types)
    }

    fn cleanup_expired_data_requests(&self) {
        self.0.lock().unwrap().push("cleanup requests".into());
    }

    fn trigger_recovery(
        &self,
        role: Role,
        tip: &Tip,
        _: Vec<RecoveryScan<()>>,
    ) -> Result<(), TipFault> {
        self.0.lock().unwrap().push(format!("recovery {role:?} at {}", tip.at.height));
        Ok(())
    }

    fn start_cleanup_old_quorum_data(&self, tip: &Tip) {
        self.0.lock().unwrap().push(format!("old data at {}", tip.at.height));
    }
}

fn recording(role: Role, synced: bool) -> (NetQuorumTip<RecordingSteps>, Log) {
    let log = Log::default();
    let handler = NetQuorumTip::new(
        Arc::new(move || role),
        Arc::new(move || synced),
        llmqs(),
        RecordingSteps(Arc::clone(&log)),
    )
    .with_connections_check(Arc::new(RecordingCheck(Arc::clone(&log))));
    (handler, log)
}

fn checks(height: i32) -> Vec<String> {
    llmqs().iter().map(|(t, _)| format!("check {t:?} at {height}")).collect()
}

const MN: Role = Role::Masternode {
    pro_tx: None,
    watching: false,
};

#[test]
fn the_no_op_check_is_object_safe() {
    let (t, params) = llmqs()[0];
    let check: Arc<dyn QuorumConnectionsCheck> = Arc::new(NoQuorumConnectionsCheck);
    check.check(t, &params, &tip(1).at, &Role::Observer, QuorumScan::default());
}

/// Each `UpdatedBlockTip` guard on its own returns before any step: no role, a null tip, IBD,
/// a tip equal to its fork, and an unsynced blockchain.
// Core: v24.0.0 src/llmq/net_quorum.cpp:392-395
#[test]
fn each_tip_guard_returns_before_any_step() {
    let t = tip(7);
    let cases = [
        ("no role", Role::None, true, Some(&t), None::<BlockId>, false),
        ("null tip", MN, true, None, None, false),
        ("IBD", MN, true, Some(&t), None, true),
        ("new == fork", MN, true, Some(&t), Some(t.id), false),
        ("unsynced", Role::Observer, false, Some(&t), None, false),
    ];
    for (name, role, synced, new, fork, ibd) in cases {
        let (handler, log) = recording(role, synced);
        handler.updated_block_tip(new, fork, ibd, QuorumTurn::default()).unwrap();
        assert!(log.lock().unwrap().is_empty(), "{name}: {:?}", log.lock().unwrap());
    }
    let (handler, log) = recording(MN, true);
    handler.updated_block_tip(Some(&t), Some(BlockId(6)), false, QuorumTurn::default()).unwrap();
    assert!(!log.lock().unwrap().is_empty(), "a fork below the tip passes");
}

/// The five steps in Core's order: the P7 check per type in `Params().llmqs` order, the data
/// request cleanup, the recovery trigger, then the old data cleanup.
// Core: v24.0.0 src/llmq/net_quorum.cpp:397-403
#[test]
fn the_tip_steps_run_in_cores_order() {
    for role in [MN, Role::Observer] {
        let (handler, log) = recording(role, true);
        handler.updated_block_tip(Some(&tip(9)), None, false, QuorumTurn::default()).unwrap();
        let mut want = checks(9);
        want.extend([
            "cleanup requests".to_owned(),
            format!("recovery {role:?} at 9"),
            "old data at 9".to_owned(),
        ]);
        assert_eq!(*log.lock().unwrap(), want);
    }
}

/// Role None returns before both init paths: no P7 check and no job.
// Core: v24.0.0 src/llmq/net_quorum.cpp:379
#[test]
fn init_with_no_role_does_nothing() {
    for synced in [false, true] {
        let (handler, log) = recording(Role::None, synced);
        handler.initialize_current_block_tip(Some(&tip(3)), false, QuorumTurn::default()).unwrap();
        assert!(log.lock().unwrap().is_empty());
    }
}

/// At startup the blockchain is unsynced: only the unguarded per-type check runs, and no
/// recovery starts.
// Core: v24.0.0 src/llmq/net_quorum.cpp:380-385, src/masternode/sync.h:56,79
#[test]
fn init_unsynced_runs_only_the_unguarded_check() {
    for ibd in [false, true] {
        let (handler, log) = recording(MN, false);
        handler.initialize_current_block_tip(Some(&tip(4)), ibd, QuorumTurn::default()).unwrap();
        assert_eq!(*log.lock().unwrap(), checks(4));
    }
    let (handler, log) = recording(Role::Observer, false);
    handler.initialize_current_block_tip(None, false, QuorumTurn::default()).unwrap();
    assert!(log.lock().unwrap().is_empty(), "a null tip has no check");
}

/// Synced at init: the guarded path runs with a null fork, then the per-type check again.
#[test]
fn init_synced_runs_the_guarded_path_then_the_check() {
    let (handler, log) = recording(MN, true);
    handler.initialize_current_block_tip(Some(&tip(5)), false, QuorumTurn::default()).unwrap();
    let mut want = checks(5);
    want.extend([
        "cleanup requests".to_owned(),
        format!("recovery {MN:?} at 5"),
        "old data at 5".to_owned(),
    ]);
    want.extend(checks(5));
    assert_eq!(*log.lock().unwrap(), want);
}

#[derive(Debug)]
struct NeverFails;

impl std::fmt::Display for NeverFails {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("never")
    }
}

impl CaughtException for NeverFails {
    fn type_name(&self) -> &'static str {
        "never"
    }
}

struct NoQuorums;

impl QuorumDataSource for NoQuorums {
    type Q = TestQuorum;
    type Error = NeverFails;
    fn llmq_registered(&self, _: LlmqType) -> bool {
        true
    }
    fn active_block(&self, _: &BlockHash) -> bool {
        false
    }
    fn quorum(&self, _: LlmqType, _: &BlockHash) -> Result<Option<TestQuorum>, NeverFails> {
        Ok(None)
    }
    fn cached_quorum(&self, _: LlmqType, _: &BlockHash) -> Option<TestQuorum> {
        None
    }
}

struct NoWarm;

impl WarmExecutor for NoWarm {
    fn spawn_warm(&self, _: Box<dyn FnOnce() + Send>) {}
}

struct NoPeers;

impl QuorumPeers for NoPeers {
    fn verified_peers(&self) -> Vec<(PeerId, [u8; 32])> {
        Vec::new()
    }
    fn push_qgetdata(&self, _: PeerId, _: &QuorumDataRequest) -> bool {
        false
    }
    fn disconnect(&self, _: PeerId) {}
    fn add_pending_masternode(&self, _: ProTxHash) {}
}

struct Env;

impl RecoveryEnv for Env {
    fn now(&self) -> i64 {
        0
    }
    fn blockchain_synced(&self) -> bool {
        true
    }
}

struct NoMns;

impl ValidMnsAt for NoMns {
    fn valid_pro_tx_hashes(&self, _: &BlockHash) -> Option<Vec<ProTxHash>> {
        None
    }
}

/// Keeps the jobs queued on it and never runs them: a dropped job releases its claim.
#[derive(Default)]
struct CountingPool(Mutex<Vec<Box<dyn FnOnce() + Send>>>);

impl CountingPool {
    fn queued(&self) -> usize {
        self.0.lock().unwrap().len()
    }
}

impl RecoveryPool for CountingPool {
    fn start(&self) {}
    fn push(&self, job: Box<dyn FnOnce() + Send>) {
        self.0.lock().unwrap().push(job);
    }
    fn clear_queue(&self) {}
    fn stop(&self) {}
}

/// One question's answer: `quorums` for `LlmqTest` at hashes `[1; 32]`, `[2; 32]`, …, none for the
/// other types, and `fail`'s error for its type.
struct Scans {
    quorums: Vec<TestQuorum>,
    fail: Option<(LlmqType, ScanError)>,
    log: Log,
    /// A reorg takes the tip off the active chain after the question.
    leaves: bool,
}

impl TipScans for Scans {
    type Q = TestQuorum;
    fn scan(&self, tip: BlockId, types: &[(LlmqType, usize)]) -> Vec<TypeScan<TestQuorum>> {
        self.log.lock().unwrap().push(format!("scan {} {types:?}", tip.0));
        let scanned = types.iter().map(|&(t, _)| {
            if let Some((_, e)) = self.fail.as_ref().filter(|(f, _)| *f == t) {
                return Err(e.clone());
            }
            let of_type = self.quorums.iter().filter(|_| t == LlmqType::LlmqTest);
            let hashed = of_type.enumerate().map(|(i, q)| (BlockHash::from([i as u8 + 1; 32]), q));
            let quorums: Vec<_> = hashed.map(|(hash, q)| (hash, q.clone())).collect();
            let connections = quorums.iter().map(|(hash, _)| ScannedQuorum {
                quorum_hash: *hash,
                base_hash: *hash,
                base_height: 0,
                members: Vec::new(),
            });
            Ok(Scanned {
                connections: QuorumScan {
                    quorums: connections.collect(),
                    rotation_enabled: false,
                },
                quorums,
            })
        });
        scanned.collect()
    }

    fn is_active(&self, _: BlockId) -> bool {
        !self.leaves
    }
}

/// The checks that got a quorum, in `log`.
struct ScanCheck(Log);

impl QuorumConnectionsCheck for ScanCheck {
    fn check(&self, t: LlmqType, _: &LlmqParams, tip: &TipRef, _: &Role, scan: QuorumScan) {
        if !scan.quorums.is_empty() {
            let line = format!("check {t:?} at {} over {}", tip.height, scan.quorums.len());
            self.0.lock().unwrap().push(line);
        }
    }
}

/// The one question at `height`: every type with its `keepOldConnections`.
fn asked(height: u32) -> Vec<String> {
    let types: Vec<_> =
        llmqs().iter().map(|(t, p)| (*t, usize::from(p.keep_old_connections))).collect();
    vec![format!("scan {height} {types:?}")]
}

struct Cleanup(Log);

impl OldDataCleanup for Cleanup {
    fn start_cleanup_old_quorum_data(&self, _: BlockId, height: u32) {
        self.0.lock().unwrap().push(format!("old data at {height}"));
    }
}

type Steps =
    RecoverySteps<NoQuorums, NoEncryptedContributions, MemKeyStore, NoWarm, Scans, Cleanup>;

fn net_quorum(
    role: Role,
    pool: Arc<dyn RecoveryPool>,
) -> NetQuorum<NoQuorums, NoEncryptedContributions, MemKeyStore, NoWarm> {
    NetQuorum::new(NetQuorumParts {
        role,
        source: NoQuorums,
        contributions: NoEncryptedContributions,
        operator: Some(Arc::new(TestOperator(Arc::default()))),
        valid_mns: Arc::new(NoMns),
        store: MemKeyStore::new(),
        warm: NoWarm,
        peers: Arc::new(NoPeers),
        env: Arc::new(Env),
        pool,
    })
}

fn recovery(
    role: Role,
    synced: bool,
    quorums: Vec<TestQuorum>,
    enabled: bool,
) -> (NetQuorumTip<Steps>, Arc<CountingPool>, Log) {
    failing_recovery(role, synced, quorums, enabled, None)
}

fn failing_recovery(
    role: Role,
    synced: bool,
    quorums: Vec<TestQuorum>,
    enabled: bool,
    fail: Option<(LlmqType, ScanError)>,
) -> (NetQuorumTip<Steps>, Arc<CountingPool>, Log) {
    let pool = Arc::new(CountingPool::default());
    let net = net_quorum(role, Arc::clone(&pool) as Arc<dyn RecoveryPool>);
    let log = Log::default();
    let all = llmqs();
    let steps = RecoverySteps {
        net,
        scan: Scans {
            quorums,
            fail,
            log: Arc::clone(&log),
            leaves: false,
        },
        cleanup: Cleanup(Arc::clone(&log)),
        enabled,
        sync: Vec::new(),
    };
    let handler = NetQuorumTip::new(Arc::new(move || role), Arc::new(move || synced), all, steps)
        .with_connections_check(Arc::new(ScanCheck(Arc::clone(&log))));
    (handler, pool, log)
}

fn me_mn() -> Role {
    Role::Masternode {
        pro_tx: Some(ProTxHash::from(ME)),
        watching: false,
    }
}

/// `NetQuorum` owns its `workerPool`: with no role `Start` spawns no `q-mngr` thread; with a role
/// it spawns them, and `Stop` clears the queue and joins them.
// Core: v24.0.0 src/llmq/net_quorum.cpp:58-70
#[test]
fn a_role_none_net_quorum_starts_no_pool_threads() {
    for (role, started) in [(Role::None, false), (Role::Observer, true), (me_mn(), true)] {
        let pool = crate::recovery_rt::RecoveryPool::new(2);
        let net = net_quorum(role, Arc::clone(&pool) as Arc<dyn RecoveryPool>);
        net.start();
        assert_eq!(pool.is_started(), started, "{role:?}");
        assert_eq!(pool.is_running(), started, "{role:?}");
        let (tx, rx) = std::sync::mpsc::channel();
        RecoveryPool::push(&*pool, Box::new(move || tx.send(()).unwrap()));
        let wait = Duration::from_millis(if started {
            30_000
        } else {
            100
        });
        assert_eq!(rx.recv_timeout(wait).is_ok(), started, "{role:?}");
        net.interrupt();
        net.stop();
        assert!(!pool.is_running(), "{role:?}: the stop joined the workers");
    }
}

/// Plan §4 [r1]: synced at init, the recovery trigger plans over each type's scan in
/// `Params().llmqs` order and queues a claimed job for each quorum missing data, then the old
/// data cleanup runs. The unguarded check at the end asks V again.
#[test]
fn init_synced_plans_and_queues_recovery() {
    let quorums = vec![TestQuorum::new(), TestQuorum::new()];
    let (handler, pool, log) = recovery(me_mn(), true, quorums.clone(), true);
    handler.initialize_current_block_tip(Some(&tip(30)), false, QuorumTurn::default()).unwrap();
    assert_eq!(pool.queued(), 2);
    assert!(quorums.iter().all(|q| q.recovery_running()), "claimed before the enqueue");
    let at_30 = [asked(30), vec!["check LlmqTest at 30 over 2".into()]].concat();
    let want = [at_30.clone(), vec!["old data at 30".into()], at_30].concat();
    assert_eq!(*log.lock().unwrap(), want);

    handler.updated_block_tip(Some(&tip(31)), None, false, QuorumTurn::default()).unwrap();
    assert_eq!(pool.queued(), 2, "a claimed quorum is already running");
}

/// Unsynced at init, only the unguarded check scans and nothing is queued; with
/// `-llmq-data-recovery=0` the check's scan plans nothing, and the old data cleanup still runs.
#[test]
fn no_recovery_unsynced_or_disabled() {
    let (handler, pool, log) = recovery(me_mn(), false, vec![TestQuorum::new()], true);
    handler.initialize_current_block_tip(Some(&tip(30)), false, QuorumTurn::default()).unwrap();
    assert_eq!(pool.queued(), 0);
    let checked = [asked(30), vec!["check LlmqTest at 30 over 1".into()]].concat();
    assert_eq!(*log.lock().unwrap(), checked);

    let (handler, pool, log) = recovery(me_mn(), true, vec![TestQuorum::new()], false);
    handler.updated_block_tip(Some(&tip(30)), None, false, QuorumTurn::default()).unwrap();
    assert_eq!(pool.queued(), 0);
    assert_eq!(*log.lock().unwrap(), [checked, vec!["old data at 30".into()]].concat());
}

/// A quorum that has its vvec needs only the share; an observer without `-llmq-qvvec-sync`
/// queues nothing.
#[test]
fn only_quorums_missing_data_get_jobs() {
    let (handler, pool, _) = recovery(Role::Observer, true, vec![TestQuorum::new()], true);
    handler.updated_block_tip(Some(&tip(30)), None, false, QuorumTurn::default()).unwrap();
    assert_eq!(pool.queued(), 0);

    let (handler, pool, _) = recovery(me_mn(), true, vec![TestQuorum::new().with_vvec()], true);
    handler.updated_block_tip(Some(&tip(30)), None, false, QuorumTurn::default()).unwrap();
    assert_eq!(pool.queued(), 1, "the share is still missing");
}

/// Steps that block until released, recording the order they ran in.
struct Blocking {
    gate: Mutex<Receiver<()>>,
    log: Log,
}

impl TipSteps for Blocking {
    type Q = ();
    fn scan(&self, _: &Tip, types: &[(LlmqType, usize)]) -> Vec<TypeScan<()>> {
        no_quorums(types)
    }
    fn cleanup_expired_data_requests(&self) {}
    fn trigger_recovery(
        &self,
        _: Role,
        tip: &Tip,
        _: Vec<RecoveryScan<()>>,
    ) -> Result<(), TipFault> {
        let _ = self.gate.lock().unwrap().recv();
        self.log.lock().unwrap().push(format!("tip {}", tip.at.height));
        Ok(())
    }
    fn start_cleanup_old_quorum_data(&self, _: &Tip) {}
}

fn blocking_worker() -> (Arc<TipWorker>, JoinHandle<()>, Sender<()>, Log) {
    let (release, gate) = channel();
    let log = Log::default();
    let tip_handler = NetQuorumTip::new(
        Arc::new(|| MN),
        Arc::new(|| true),
        Vec::new(),
        Blocking {
            gate: Mutex::new(gate),
            log: Arc::clone(&log),
        },
    );
    let (worker, handle) = TipWorker::spawn(
        tip_handler,
        Box::new(|id: BlockId| Some(tip(id.0 as i32))),
        Box::new(|_| {}),
    )
    .unwrap();
    (worker, handle, release, log)
}

/// Addendum 2: the listener only posts. While the handler is parked (as a V read would park it)
/// every signal returns at once, and the worker then runs the events in order on `d-q-tip`.
#[test]
fn the_listener_never_waits_on_the_handler() {
    let (worker, handle, release, log) = blocking_worker();
    let at = Instant::now();
    worker.initialize_current_block_tip(Some(BlockId(1)), false);
    for h in 2..6 {
        worker.updated_block_tip(BlockId(h), None, false);
    }
    assert!(at.elapsed() < Duration::from_secs(1), "the signals returned at once");
    assert!(log.lock().unwrap().is_empty(), "the handler is parked");
    for _ in 1..6 {
        release.send(()).unwrap();
    }
    worker.close();
    handle.join().unwrap();
    assert_eq!(*log.lock().unwrap(), ["tip 1", "tip 2", "tip 3", "tip 4", "tip 5"]);
}

/// Steps that record whether the thread they run on carries LO-9's no-wait marker.
struct MarkProbe(Arc<Mutex<Vec<bool>>>);

impl TipSteps for MarkProbe {
    type Q = ();
    fn scan(&self, _: &Tip, types: &[(LlmqType, usize)]) -> Vec<TypeScan<()>> {
        no_quorums(types)
    }
    fn cleanup_expired_data_requests(&self) {}
    fn trigger_recovery(&self, _: Role, _: &Tip, _: Vec<RecoveryScan<()>>) -> Result<(), TipFault> {
        self.0.lock().unwrap().push(dashd_chainstate::chain::no_wait_marked());
        Ok(())
    }
    fn start_cleanup_old_quorum_data(&self, _: &Tip) {}
}

/// The handler may read V, so `d-q-tip` is never no-wait-marked, even when the worker is spawned
/// and signalled from a marked thread (the `ValidationSignals` thread is one).
// Core: none (rdashd's LO-9 marker, dashd-chainstate/src/chain/reply.rs:4-12)
#[test]
fn the_tip_worker_thread_is_never_no_wait_marked() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let probe = MarkProbe(Arc::clone(&seen));
    let joined = std::thread::spawn(move || {
        let _marked = dashd_chainstate::chain::NoWaitGuard::set();
        assert!(dashd_chainstate::chain::no_wait_marked());
        let tip_handler = NetQuorumTip::new(Arc::new(|| MN), Arc::new(|| true), Vec::new(), probe);
        let (worker, handle) = TipWorker::spawn(
            tip_handler,
            Box::new(|id: BlockId| Some(tip(id.0 as i32))),
            Box::new(|what| panic!("the worker panicked: {what}")),
        )
        .unwrap();
        worker.initialize_current_block_tip(Some(BlockId(1)), false);
        worker.updated_block_tip(BlockId(2), None, false);
        worker.close();
        handle
    })
    .join()
    .unwrap();
    joined.join().unwrap();
    assert_eq!(*seen.lock().unwrap(), [false, false]);
}

/// BL-1533: a tip asks V once, for every type, and both passes take their quorums from that answer:
/// the recovery claims the objects the connection check was given.
#[test]
fn a_tip_asks_v_once_and_both_passes_use_the_answer() {
    let quorums = vec![TestQuorum::new(), TestQuorum::new()];
    let (handler, pool, log) = recovery(me_mn(), true, quorums.clone(), true);
    handler.updated_block_tip(Some(&tip(30)), None, false, QuorumTurn::default()).unwrap();
    let steps = vec!["check LlmqTest at 30 over 2".to_owned(), "old data at 30".to_owned()];
    assert_eq!(*log.lock().unwrap(), [asked(30), steps].concat());
    assert_eq!(pool.queued(), 2);
    assert!(quorums.iter().all(|q| q.recovery_running()));
}

/// A reorg takes the tip off the active chain after V's answer: the recovery claims nothing and a
/// read error in the answer is no fault, as when the recovery asked V itself at that point.
#[test]
fn a_tip_that_left_the_chain_after_its_question_recovers_nothing() {
    let all = llmqs();
    for fail in [None, Some((all.last().unwrap().0, ScanError::Read("disk on fire".into())))] {
        let quorums = vec![TestQuorum::new()];
        let (mut handler, pool, log) = failing_recovery(me_mn(), true, quorums.clone(), true, fail);
        handler.steps.scan.leaves = true;
        handler.updated_block_tip(Some(&tip(30)), None, false, QuorumTurn::default()).unwrap();
        let steps = ["check LlmqTest at 30 over 1", "old data at 30"].map(str::to_owned).to_vec();
        assert_eq!(*log.lock().unwrap(), [asked(30), steps].concat());
        assert_eq!(pool.queued(), 0);
        assert!(!quorums[0].recovery_running());
    }
}

/// R-c/DEC-1646: a store read error in a type's scan is Core's `ScanQuorums` throw in the
/// recovery. It ends the tip handler there: the types before it have their jobs, no later type
/// gets one and the old data cleanup does not start. V gone still skips only that type. The
/// connection check skips only the failed type either way.
// Core: v24.0.0 src/llmq/net_quorum.cpp:509, :403
#[test]
fn a_scan_read_error_ends_the_tip_and_v_gone_skips_only_its_type() {
    let all = llmqs();
    let place = all.iter().position(|(t, _)| *t == LlmqType::LlmqTest).unwrap();
    let after = all[place + 1].0;
    let checked = |h: u32| [asked(h), vec![format!("check LlmqTest at {h} over 1")]].concat();
    let read = ScanError::Read("disk on fire".into());
    let (handler, pool, log) =
        failing_recovery(me_mn(), true, vec![TestQuorum::new()], true, Some((after, read.clone())));
    let fault =
        handler.updated_block_tip(Some(&tip(30)), None, false, QuorumTurn::default()).unwrap_err();
    assert_eq!(
        fault,
        TipFault("NetQuorum::TriggerQuorumDataRecoveryThreads -- ScanQuorums: disk on fire".into())
    );
    assert_eq!(*log.lock().unwrap(), checked(30), "no old data cleanup");
    assert_eq!(pool.queued(), 1, "the type before the fault has its job");
    log.lock().unwrap().clear();
    let fault = handler
        .initialize_current_block_tip(Some(&tip(31)), false, QuorumTurn::default())
        .unwrap_err();
    assert!(fault.0.ends_with("disk on fire"));
    assert_eq!(*log.lock().unwrap(), checked(31), "no second check");

    for (failed, e, fault) in [
        (after, ScanError::VGone, false),
        (after, ScanError::StaleTip, false),
        (LlmqType::LlmqTest, ScanError::StaleTip, false),
        (LlmqType::LlmqTest, read, true),
    ] {
        let fail = Some((failed, e.clone()));
        let (handler, pool, log) =
            failing_recovery(me_mn(), true, vec![TestQuorum::new()], true, fail);
        let ended = handler.updated_block_tip(Some(&tip(30)), None, false, QuorumTurn::default());
        assert_eq!(ended.is_err(), fault, "{failed:?} {e:?}");
        let found = failed == after;
        let mut want = if found {
            checked(30)
        } else {
            asked(30)
        };
        want.extend((!fault).then(|| "old data at 30".to_owned()));
        assert_eq!(*log.lock().unwrap(), want, "{failed:?} {e:?}");
        assert_eq!(pool.queued(), usize::from(found), "{failed:?} {e:?}");
    }
}

/// Steps whose recovery trigger faults on every tip.
struct Faulty(Log);

impl TipSteps for Faulty {
    type Q = ();
    fn scan(&self, _: &Tip, types: &[(LlmqType, usize)]) -> Vec<TypeScan<()>> {
        no_quorums(types)
    }
    fn cleanup_expired_data_requests(&self) {}
    fn trigger_recovery(
        &self,
        _: Role,
        tip: &Tip,
        _: Vec<RecoveryScan<()>>,
    ) -> Result<(), TipFault> {
        self.0.lock().unwrap().push(format!("tip {}", tip.at.height));
        Err(TipFault(format!("read failed at {}", tip.at.height)))
    }
    fn start_cleanup_old_quorum_data(&self, _: &Tip) {
        self.0.lock().unwrap().push("old data".into());
    }
}

/// A fault is reported once on the panic path's sink, and the worker then drops every event, as
/// after a panic: Core's throw escapes the thread that runs the signals.
#[test]
fn a_tip_fault_is_reported_once_and_ends_the_worker() {
    let log = Log::default();
    let reported = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&reported);
    let tip_handler =
        NetQuorumTip::new(Arc::new(|| MN), Arc::new(|| true), Vec::new(), Faulty(Arc::clone(&log)));
    let (worker, handle) = TipWorker::spawn(
        tip_handler,
        Box::new(|id: BlockId| Some(tip(id.0 as i32))),
        Box::new(move |what| sink.lock().unwrap().push(what)),
    )
    .unwrap();
    worker.updated_block_tip(BlockId(1), None, false);
    worker.updated_block_tip(BlockId(2), None, false);
    worker.close();
    handle.join().unwrap();
    assert_eq!(*reported.lock().unwrap(), ["read failed at 1"]);
    assert_eq!(*log.lock().unwrap(), ["tip 1"]);
}

/// BL-945 and BL-1400: the barrier returns once `d-q-tip` has finished the last event posted for
/// the tip, with every one before it, and doesn't wait for later tips. A tip that was never
/// posted, or is finished, has nothing to wait for.
#[test]
fn a_tip_barrier_waits_for_its_own_tip_and_the_events_before_it() {
    let (worker, handle, release, log) = blocking_worker();
    let barrier = worker.barrier();
    barrier.wait_for_tip(BlockId(2));
    for id in [2, 1, 2, 3] {
        worker.updated_block_tip(BlockId(id), None, false);
    }
    barrier.wait_for_tip(BlockId(4));
    let waiting = barrier.clone();
    let (done, passed) = channel();
    let waiter = std::thread::spawn(move || {
        waiting.wait_for_tip(BlockId(2));
        let _ = done.send(());
    });
    for _ in 0..2 {
        release.send(()).unwrap();
    }
    assert!(
        passed.recv_timeout(Duration::from_millis(200)).is_err(),
        "the barrier waits for the tip's second event"
    );
    release.send(()).unwrap();
    let own = passed.recv_timeout(Duration::from_secs(20));
    barrier.wait_for_tip(BlockId(1));
    release.send(()).unwrap();
    waiter.join().unwrap();
    worker.close();
    handle.join().unwrap();
    assert!(own.is_ok(), "the barrier doesn't wait for tip 3");
    assert_eq!(*log.lock().unwrap(), ["tip 2", "tip 1", "tip 2", "tip 3"]);
}

/// BL-1400: V passes a release point while the worker has five tips open and waits for all of
/// them with a sixth. A tip in initial block download is not posted, as the handler skips it.
#[test]
fn v_waits_for_a_worker_that_is_too_far_behind() {
    let (worker, handle, release, log) = blocking_worker();
    for id in 1..=5 {
        worker.updated_block_tip(BlockId(id), None, false);
    }
    for id in 6..=20 {
        worker.updated_block_tip(BlockId(id), None, true);
    }
    let (done, passed) = channel();
    {
        let worker = Arc::clone(&worker);
        std::thread::spawn(move || done.send(worker.release_point(&mut signals::Blocking)));
    }
    assert_eq!(
        passed.recv_timeout(Duration::from_secs(20)),
        Ok(Ok(())),
        "V passes with five tips open"
    );
    assert!(log.lock().unwrap().is_empty());
    worker.updated_block_tip(BlockId(6), None, false);
    let (begun, runs) = channel();
    let v = {
        let worker = Arc::clone(&worker);
        std::thread::spawn(move || {
            begun.send(()).unwrap();
            worker.release_point(&mut signals::Blocking)
        })
    };
    runs.recv_timeout(Duration::from_secs(20)).unwrap();
    std::thread::sleep(Duration::from_millis(200));
    for _ in 0..6 {
        std::thread::sleep(Duration::from_millis(20));
        assert!(!v.is_finished(), "V waits for every open tip");
        release.send(()).unwrap();
    }
    v.join().unwrap().unwrap();
    assert_eq!(log.lock().unwrap().len(), 6);
    worker.close();
    handle.join().unwrap();
}

/// A worker that faulted still counts each event it drops, so its barrier never holds the DKG.
#[test]
fn a_tip_barrier_counts_the_events_a_fault_drops() {
    let log = Log::default();
    let tip_handler =
        NetQuorumTip::new(Arc::new(|| MN), Arc::new(|| true), Vec::new(), Faulty(Arc::clone(&log)));
    let (worker, handle) = TipWorker::spawn(
        tip_handler,
        Box::new(|id: BlockId| Some(tip(id.0 as i32))),
        Box::new(|_| {}),
    )
    .unwrap();
    let barrier = worker.barrier();
    for h in 1..4 {
        worker.updated_block_tip(BlockId(h), None, false);
    }
    let (done, passed) = channel();
    std::thread::spawn(move || {
        barrier.wait_for_tip(BlockId(3));
        let _ = done.send(());
    });
    assert!(passed.recv_timeout(Duration::from_secs(10)).is_ok(), "the barrier passed");
    assert_eq!(*log.lock().unwrap(), ["tip 1"]);
    worker.close();
    handle.join().unwrap();
}

/// A worker whose [`Reports`] go to `seen`, over a role the test sets.
struct Paired {
    worker: Arc<TipWorker>,
    handle: JoinHandle<()>,
    role: Arc<Mutex<Role>>,
    seen: Receiver<String>,
}

const PATIENCE: Duration = Duration::from_secs(60);

fn mn(n: u8) -> Role {
    Role::Masternode {
        pro_tx: Some(ProTxHash::from([n; 32])),
        watching: false,
    }
}

/// What [`paired`]'s worker says: each question to V, each check, and each recovery with the role
/// and the quorum its tip's question had.
#[derive(Clone)]
struct Reports {
    say: Arc<Mutex<Sender<String>>>,
    /// Stops each tip before its recovery until the test sends or drops its end.
    hold: Option<Arc<Mutex<Receiver<()>>>>,
}

impl Reports {
    fn say(&self, what: String) {
        let _ = self.say.lock().unwrap().send(what);
    }
}

fn who(role: &Role) -> Option<u8> {
    let Role::Masternode {
        pro_tx,
        ..
    } = role
    else {
        panic!("a masternode");
    };
    pro_tx.map(|p| p.as_bytes()[0])
}

impl QuorumConnectionsCheck for Reports {
    fn check(&self, _: LlmqType, _: &LlmqParams, tip: &TipRef, role: &Role, _: QuorumScan) {
        self.say(format!("check {} as {:?}", tip.height, who(role)));
    }
}

impl TipSteps for Reports {
    /// The tip whose question found the quorum.
    type Q = i32;

    fn scan(&self, tip: &Tip, types: &[(LlmqType, usize)]) -> Vec<TypeScan<i32>> {
        self.say(format!("read {}", tip.at.height));
        let found = |_| {
            Ok(Scanned {
                connections: QuorumScan::default(),
                quorums: vec![(tip.at.hash, tip.at.height)],
            })
        };
        types.iter().map(found).collect()
    }

    fn cleanup_expired_data_requests(&self) {
        if let Some(hold) = &self.hold {
            let _ = hold.lock().unwrap().recv();
        }
    }

    fn trigger_recovery(
        &self,
        role: Role,
        tip: &Tip,
        scans: Vec<RecoveryScan<i32>>,
    ) -> Result<(), TipFault> {
        if self.hold.is_none() {
            return Ok(());
        }
        let found: Vec<_> = scans.into_iter().flat_map(|(_, q)| q.unwrap()).map(|q| q.1).collect();
        self.say(format!("recovery {} as {:?} over {found:?}", tip.at.height, who(&role)));
        Ok(())
    }

    fn start_cleanup_old_quorum_data(&self, _: &Tip) {}
}

fn paired(synced: bool) -> Paired {
    paired_holding(synced, None)
}

fn paired_holding(synced: bool, hold: Option<Receiver<()>>) -> Paired {
    let (say, seen) = channel();
    let reports = Reports {
        say: Arc::new(Mutex::new(say)),
        hold: hold.map(|hold| Arc::new(Mutex::new(hold))),
    };
    let role = Arc::new(Mutex::new(mn(1)));
    let source = Arc::clone(&role);
    let handler = NetQuorumTip::new(
        Arc::new(move || *source.lock().unwrap()),
        Arc::new(move || synced),
        llmqs()[..1].to_vec(),
        reports.clone(),
    )
    .with_connections_check(Arc::new(reports));
    let (worker, handle) =
        TipWorker::spawn(handler, Box::new(|id: BlockId| Some(tip(id.0 as i32))), Box::new(|_| {}))
            .unwrap();
    Paired {
        worker,
        handle,
        role,
        seen,
    }
}

impl Paired {
    fn next(&self) -> String {
        self.seen.recv_timeout(PATIENCE).expect("d-q-tip goes on")
    }

    /// The worker closed and joined: what it reported and the test hasn't read.
    fn close(self) -> Vec<String> {
        self.worker.close();
        let (done, joined) = channel();
        let handle = self.handle;
        std::thread::spawn(move || done.send(handle.join().is_ok()));
        assert_eq!(joined.recv_timeout(PATIENCE), Ok(true), "d-q-tip ends");
        self.seen.try_iter().collect()
    }
}

/// BL-1538: at a tip where the registration changes, the check has read V but waits for the
/// masternode's own update, then runs with the identity at that tip. The masternode's end waits
/// until the check has run.
// Core: v24.0.0 src/init.cpp:2167, :2210; src/active/context.cpp:93-113
#[test]
fn the_check_takes_the_role_once_the_identity_at_its_tip_is_known() {
    let p = paired(true);
    let turn = p.worker.updated_with_masternode(BlockId(7), None, false).unwrap();
    assert_eq!(p.next(), "read 7");
    assert!(p.seen.recv_timeout(Duration::from_millis(200)).is_err(), "no check yet");
    *p.role.lock().unwrap() = mn(2);
    turn.identity_known().wait();
    assert_eq!(p.close(), ["check 7 as Some(2)"]);
}

/// BL-1533: the masternode goes on to the DKG once a tip's check has run, while the tip's recovery
/// still waits, and a second block comes with another identity. Its check waits for the first
/// tip's recovery, which has the role and the quorums of its own tip. Fails with the turn kept
/// until the end of the tip.
#[test]
fn the_masternode_goes_on_while_a_tip_s_recovery_runs() {
    let (release, hold) = channel();
    let p = paired_holding(true, Some(hold));
    let post = |h| p.worker.updated_with_masternode(BlockId(h), None, false).unwrap();
    let (first, second) = (post(7), post(8));
    let (role, (done, passed)) = (Arc::clone(&p.role), channel());
    let masternode = std::thread::spawn(move || {
        first.identity_known().wait();
        *role.lock().unwrap() = mn(2);
        let second = second.identity_known();
        done.send(()).unwrap();
        second.wait();
        done.send(()).unwrap();
    });
    let went_on = passed.recv_timeout(Duration::from_secs(20));
    assert!(passed.recv_timeout(Duration::from_millis(200)).is_err(), "not before the next check");
    let so_far: Vec<_> = p.seen.try_iter().collect();
    release.send(()).unwrap();
    passed.recv_timeout(PATIENCE).expect("the masternode's worker goes on");
    drop(release);
    masternode.join().unwrap();
    assert!(went_on.is_ok(), "the DKG doesn't wait for the recovery");
    assert_eq!(so_far, ["read 7", "check 7 as Some(1)"]);
    let want = ["recovery 7 as Some(1) over [7]", "read 8", "check 8 as Some(2)"];
    let rest = p.close();
    assert_eq!(rest[..3], want);
    assert_eq!(rest[3..], ["recovery 8 as Some(2) over [8]"]);
}

/// A tip that ends in a fault before its checks gives the masternode's end up before the node
/// aborts: `AbortNode` may take its time, and the two workers mustn't wait for it.
#[test]
fn a_fault_gives_the_turn_up_before_the_node_aborts() {
    struct Panics;

    impl QuorumConnectionsCheck for Panics {
        fn check(&self, _: LlmqType, _: &LlmqParams, _: &TipRef, _: &Role, _: QuorumScan) {
            panic!("planted");
        }
    }

    let (gave_up, heard) = channel();
    let (say, aborts) = channel();
    let handler = NetQuorumTip::new(
        Arc::new(|| MN),
        Arc::new(|| true),
        llmqs()[..1].to_vec(),
        RecordingSteps(Log::default()),
    )
    .with_connections_check(Arc::new(Panics));
    let (worker, handle) = TipWorker::spawn(
        handler,
        Box::new(|id: BlockId| Some(tip(id.0 as i32))),
        Box::new(move |what| {
            let _ = say.send((what, heard.recv_timeout(Duration::from_secs(20)).is_ok()));
        }),
    )
    .unwrap();
    let turn = worker.updated_with_masternode(BlockId(7), None, false).unwrap();
    std::thread::spawn(move || {
        turn.identity_known().wait();
        let _ = gave_up.send(());
    });
    assert_eq!(aborts.recv_timeout(PATIENCE), Ok(("planted".to_owned(), true)));
    worker.close();
    handle.join().unwrap();
}

/// The startup broadcast checks twice, and both checks come before the masternode's next step,
/// which may already bring another identity. Before the blockchain is synced only the second runs.
// Core: v24.0.0 src/llmq/net_quorum.cpp:377-386
#[test]
fn both_startup_checks_come_before_the_masternode_goes_on() {
    for synced in [true, false] {
        let p = paired(synced);
        p.worker.init_with_masternode(Some(BlockId(7)), false).identity_known().wait();
        *p.role.lock().unwrap() = mn(2);
        let once = ["read 7", "check 7 as Some(1)"];
        let want = if synced {
            once.repeat(2)
        } else {
            once.to_vec()
        };
        assert_eq!(p.close(), want);
    }
}

/// One tip posted twice, as by the startup broadcast and an update, and a reorg there and back:
/// each event has its own pair, so the two workers never wait for one another's later event.
#[test]
fn a_tip_posted_twice_does_not_lock_the_workers() {
    let p = paired(true);
    let tips = [5, 5, 6, 5];
    let turns: Vec<_> = tips
        .iter()
        .map(|&t| p.worker.updated_with_masternode(BlockId(t), None, false).unwrap())
        .collect();
    let (done, passed) = channel();
    std::thread::spawn(move || {
        for turn in turns {
            turn.identity_known().wait();
            let _ = done.send(());
        }
    });
    for _ in tips {
        passed.recv_timeout(PATIENCE).expect("the masternode's worker goes on");
    }
    let want: Vec<_> =
        tips.iter().flat_map(|t| [format!("read {t}"), format!("check {t} as Some(1)")]).collect();
    assert_eq!(p.close(), want);
}

/// A masternode's end that drops lets `d-q-tip` go on, and a tip posted to a closed `d-q-tip`
/// lets the masternode go on. There is no end for a tip `d-q-tip` doesn't get.
#[test]
fn an_end_that_drops_lets_the_other_go_on() {
    let p = paired(true);
    assert!(p.worker.updated_with_masternode(BlockId(1), None, true).is_none(), "IBD");
    drop(p.worker.updated_with_masternode(BlockId(2), None, false));
    assert_eq!([p.next(), p.next()], ["read 2", "check 2 as Some(1)"]);
    let worker = Arc::clone(&p.worker);
    assert!(p.close().is_empty());
    worker.updated_with_masternode(BlockId(3), None, false).unwrap().identity_known().wait();
}

/// A handler that stopped after a fault still gives the masternode its end of every later tip.
#[test]
fn a_stopped_quorum_handler_lets_the_masternode_go_on() {
    let p = paired(true);
    *p.role.lock().unwrap() = Role::Observer;
    let (done, passed) = channel();
    for t in [1, 2] {
        let turn = p.worker.updated_with_masternode(BlockId(t), None, false).unwrap();
        let done = done.clone();
        std::thread::spawn(move || {
            turn.identity_known().wait();
            done.send(())
        });
        passed.recv_timeout(PATIENCE).expect("the masternode's worker goes on");
    }
    assert_eq!(p.close(), ["read 1"]);
}
