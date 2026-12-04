//! Locks through the verifier seam (SB15 §2.8, A5, A7, A10, owner patch Q2): the CL and IS
//! managers on the owner's path over the capture's real engine, the retry set on each lock's own
//! generation, the penalties by outcome, and the `NoEngine` and `Dropping` verifiers.

use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::time::Duration;

use dash_evo::locks::LockReject;
use dash_mnlist::{CaptureRig, LockOutcome, MnRequest};
use dashcore::ephemerealdata::chain_lock::ChainLock;
use dashcore::ephemerealdata::instant_lock::InstantLock;
use dashcore::hash_types::CycleHash;
use dashcore::network::message::NetworkMessage;
use dashcore::{OutPoint, Txid};
use tokio::sync::RwLock;

use super::mn_open::testnet_host_at;
use super::mn_owner::{apply as apply_input, at_gen, read};
use super::pump::StepClock;
use super::*;
use crate::bridge::headers::block_hash_from_base;
use crate::bridge::messages::{clsig_from_base, clsig_to_base, isdlock_to_base};
use crate::client::anchor::Phase;
use crate::client::chain::driver::MnProbe;
use crate::client::chain::mn_owner::{spawn_owner, MnInput, MnOwner, MnPayload};
use crate::client::chain::pump::log::MnRequestLog;
use crate::client::chain::pump::{MnNet, PumpEvent, CL_SIGNATURE_WEIGHT};
use crate::client::mn_status::{MnCommand, MnHandle};
use crate::client::rig_owner::{self, Host, RigHost};
use crate::network::{InboundMessage, NetworkManager};
use crate::sml_engine::test_support::TestEngine;
use crate::sml_engine::MasternodeListEngine;
use crate::storage::{
    DiskStorageManager, PersistentBlockHeaderStorage, PersistentMetadataStorage, StorageManager,
};
use crate::sync::{
    ChainLockManager, ClOwner, InstantSendManager, SyncEvent, SyncManager, SyncManagerProgress,
};
use crate::test_utils::{test_socket_address, MockHeaderStorage, MockNetworkManager};

/// The capture's block the rig's lists start at.
const LISTS: u32 = 1_574_496;
/// The rig's header tip.
const HEAD: u32 = 1_574_520;
/// A captured ChainLock whose set is the list at [`SET`].
const CL: u32 = 1_574_516;
const SET: u32 = 1_574_508;
/// Lists synced here leave an IS lock waiting on its set at [`LAST_DIFF`]; on the way there, step 5
/// opens the `qrinfo` for [`CYCLE`].
const LOW: u32 = 1_574_248;
const LAST_DIFF: u32 = 1_574_258;
const CYCLE: u32 = 1_574_208;
/// Every wait's bound. The clock is paused, so it fires only once nothing else can run.
const BOUND: Duration = Duration::from_secs(60);

type ClManager = ChainLockManager<PersistentBlockHeaderStorage, PersistentMetadataStorage>;

fn peer(n: u8) -> SocketAddr {
    test_socket_address(n)
}

/// The rig's lists from `lists` to `synced`, its header tip at `head`, and every request no
/// capture answers failed.
fn rig(lists: u32, synced: u32, head: u32) -> CaptureRig {
    let mut rig = CaptureRig::testnet(lists);
    if synced > lists {
        rig.advance(synced);
    }
    rig.chain.set_tip(head);
    let CaptureRig {
        engine,
        chain,
        config,
    } = &mut rig;
    engine.tip_changed(chain, config).expect("the rig's chain reads");
    for r in rig.engine.requests() {
        rig.fail(r.key());
    }
    rig
}

/// [`rig`] with the BLS seam at `head + 2`: a check reads `BlsUnsupported` until the header tip
/// reaches it.
fn seamed(lists: u32, synced: u32, head: u32) -> CaptureRig {
    let mut rig = rig(lists, synced, head);
    rig.config = rig.config.clone().with_bls_unsupported_below(head + 2);
    rig
}

/// Core's ChainLock at `height`.
fn cl_at(rig: &CaptureRig, height: u32) -> ChainLock {
    clsig_from_base(&rig.chainlock(height).expect("captured")).expect("bridges")
}

/// Core's ChainLock at [`CL`] with the signature of its ChainLock one block below: a valid
/// encoding its quorum's key rejects.
fn forged_cl(rig: &CaptureRig) -> ChainLock {
    ChainLock {
        signature: cl_at(rig, CL - 1).signature,
        ..cl_at(rig, CL)
    }
}

/// An IS lock on the rotation cycle based at `cycle`, signed with no quorum's key.
fn islock(rig: &CaptureRig, cycle: u32, txid: u8) -> InstantLock {
    let cycle = block_hash_from_base(&rig.chain.hash(cycle));
    InstantLock {
        version: 1,
        inputs: vec![OutPoint::new(Txid::from_byte_array([2; 32]), u32::from(txid))],
        txid: Txid::from_byte_array([txid; 32]),
        cyclehash: CycleHash::from_byte_array(cycle.to_byte_array()),
        signature: cl_at(rig, CL).signature,
    }
}

/// The owner over a rig, and the lock managers on its seam.
struct Locks {
    handle: MnHandle,
    host: RigHost,
    probe: Arc<MnProbe>,
    net: Arc<MockNetworkManager>,
    cl: ClManager,
    is: InstantSendManager<MockHeaderStorage>,
    _chain: (SpvChainHost, tempfile::TempDir),
}

/// Managers on `seam`, with a step-7 host on the capture's chain to `step7_tip` and a choke point
/// on the mock network.
async fn managers(
    handle: &MnHandle,
    probe: &Arc<MnProbe>,
    net: &Arc<MockNetworkManager>,
    step7_tip: u32,
    seam: impl Fn() -> LockSeam<()>,
) -> (ClManager, InstantSendManager<MockHeaderStorage>, (SpvChainHost, tempfile::TempDir)) {
    let dir = tempfile::tempdir().unwrap();
    let (chain, _) = testnet_host_at(&mem(&dir), step7_tip, false).await;
    let network: Arc<dyn NetworkManager> = net.clone();
    let owner = ClOwner::new(OwnerSeam::new(handle, Arc::clone(probe)), chain.handle(), network);
    let cl_seam = match seam() {
        LockSeam::Engine => LockSeam::Engine,
        LockSeam::NoEngine(p) => LockSeam::NoEngine(p),
        LockSeam::Dropping(p) => LockSeam::Dropping(p),
        LockSeam::Owner(()) => LockSeam::Owner(Box::new(owner)),
    };
    let is_seam = match seam() {
        LockSeam::Engine => LockSeam::Engine,
        LockSeam::NoEngine(p) => LockSeam::NoEngine(p),
        LockSeam::Dropping(p) => LockSeam::Dropping(p),
        LockSeam::Owner(()) => LockSeam::Owner(OwnerSeam::new(handle, Arc::clone(probe))),
    };
    let cl = cl_manager(cl_seam).await;
    let is = InstantSendManager::new(Arc::new(RwLock::new(TestEngine::empty(Network::Testnet))))
        .with_seam(is_seam);
    (cl, is, (chain, dir))
}

pub(super) async fn cl_manager(cl_seam: LockSeam<Box<ClOwner>>) -> ClManager {
    let storage = DiskStorageManager::with_temp_dir().await.unwrap();
    let engine =
        Arc::new(RwLock::new(MasternodeListEngine::new(Network::Testnet, storage.block_headers())));
    ChainLockManager::new(storage.block_headers(), storage.metadata(), engine)
        .await
        .with_seam(cl_seam)
}

async fn locks_with(rig: CaptureRig, seam: impl Fn(&Arc<MnProbe>) -> LockSeam<()>) -> Locks {
    locks_on(rig, HEAD, seam).await
}

async fn locks_on(
    rig: CaptureRig,
    step7_tip: u32,
    seam: impl Fn(&Arc<MnProbe>) -> LockSeam<()>,
) -> Locks {
    let (handle, host) = rig_owner::spawn(rig);
    let probe = Arc::new(MnProbe::default());
    let net = Arc::new(MockNetworkManager::new());
    let (cl, is, chain) = managers(&handle, &probe, &net, step7_tip, || seam(&probe)).await;
    Locks {
        handle,
        host,
        probe,
        net,
        cl,
        is,
        _chain: chain,
    }
}

async fn locks(rig: CaptureRig) -> Locks {
    locks_with(rig, |_| LockSeam::Owner(())).await
}

impl Locks {
    fn network(&self) -> Arc<dyn NetworkManager> {
        self.net.clone()
    }

    async fn clsig(&mut self, cl: &ChainLock, from: SocketAddr) -> Vec<SyncEvent> {
        let msg = InboundMessage::from(NetworkMessage::CLSig(cl.clone()));
        self.cl.handle_message(from, msg, &self.network()).await.expect("handled")
    }

    async fn isdlock(&mut self, is: &InstantLock, from: SocketAddr) -> Vec<SyncEvent> {
        let msg = InboundMessage::from(NetworkMessage::ISLock(is.clone()));
        self.is.handle_message(from, msg, &self.network()).await.expect("handled")
    }

    fn gen(&self) -> u64 {
        self.handle.status.borrow().gen
    }

    fn checks(&self) -> [usize; 2] {
        self.probe.lock_checks.each_ref().map(|c| c.load(Ordering::SeqCst))
    }

    fn step7(&self) -> Vec<(u32, Option<SocketAddr>)> {
        self.probe.step7.lock().clone()
    }

    fn reports(&self) -> Vec<(SocketAddr, Reported)> {
        self.probe.reports.lock().clone()
    }

    /// The CL manager's valid count and best validated height.
    fn cl_progress(&self) -> (u32, u32) {
        match self.cl.progress() {
            SyncManagerProgress::ChainLock(p) => (p.valid(), p.best_validated_height()),
            p => panic!("not the CL manager's: {p:?}"),
        }
    }

    /// The CL retry entry: its lock's height, peer and `g_lock`.
    fn cl_retry(&self) -> Option<(u32, SocketAddr, u64)> {
        let owner = self.cl.owner().expect("the owner's seam");
        owner.retry.as_ref().map(|(lock, r)| (lock.block_height, r.peer, r.g_lock))
    }
}

fn validated(events: &[SyncEvent]) -> Vec<bool> {
    events
        .iter()
        .map(|e| match e {
            SyncEvent::ChainLockReceived {
                validated,
                ..
            }
            | SyncEvent::InstantLockReceived {
                validated,
                ..
            } => *validated,
            e => panic!("not a lock event: {e:?}"),
        })
        .collect()
}

// ---- A7 -------------------------------------------------------------------------------------

/// A7: a ChainLock that read `QuorumUnavailable` is re-sent on a state-changing `tip_changed`
/// with empty targets, which moves the owner's `gen` with no new list, and again when its set
/// lands, where it verifies and reaches step 7 once, attributed to its peer. This capture does not
/// cover the branch-changing `tip_changed` half, nor the duplicate-diff half.
#[tokio::test(start_paused = true)]
async fn lock_retries_on_empty_target_progress() {
    let rig = rig(LISTS, LISTS, HEAD);
    let lock = cl_at(&rig, CL);
    let mut f = locks(rig).await;
    assert_eq!(validated(&f.clsig(&lock, peer(1)).await), [false]);
    let g = f.gen();
    assert_eq!(f.cl_retry(), Some((CL, peer(1), g)), "admitted on QuorumUnavailable");

    f.host.run(Host::SetTip(HEAD + 1)).await;
    assert!(f.gen() > g, "the tip change moved gen");
    let requests = f.host.read(|rig| rig.engine.requests().len()).await;
    assert_eq!(requests, 1, "its set is still asked: no list came");
    assert!(f.cl.retry_locks().await.unwrap().is_empty());
    assert_eq!(f.checks(), [2, 0], "re-sent once on that gen");
    assert_eq!(f.cl_retry(), Some((CL, peer(1), f.gen())), "still unavailable, its new g_lock");

    f.host.run(Host::Advance(SET)).await;
    assert_eq!(validated(&f.cl.retry_locks().await.unwrap()), [true]);
    assert_eq!(f.checks(), [3, 0]);
    assert_eq!(f.step7(), [(CL, Some(peer(1)))], "step 7 once, attributed to its peer");
    assert_eq!(f.cl_retry(), None, "a lock that verified leaves the set");
}

/// A7 (r2-M1), on a stationary chain: A's retry is answered at `g`; the payload that decides A
/// lands right after it, so B's retry is answered at `g + 1`. A keeps its own `g`, so it is
/// re-sent on the next wake, at once and with no new header, and gets its verdict.
#[tokio::test(start_paused = true)]
async fn lock_batch_keeps_each_locks_generation() {
    let rig = rig(LOW, LOW, HEAD);
    let (a, b) = (islock(&rig, LISTS, 7), islock(&rig, 1_574_208, 8));
    let mut f = locks(rig).await;
    assert_eq!(validated(&f.isdlock(&a, peer(1)).await), [false]);
    assert_eq!(validated(&f.isdlock(&b, peer(2)).await), [false]);
    assert_eq!(f.is.pending_count(), 2, "both admitted on QuorumUnavailable");
    let tip_seq = f.handle.status.borrow().tip_seq;

    f.host.run(Host::Advance(LAST_DIFF)).await;
    let asked = f.host.read(|rig| rig.engine.requests()).await;
    assert!(
        matches!(
            asked[..],
            [MnRequest::QrInfo {
                request_height: CYCLE,
                ..
            }]
        ),
        "{asked:?}"
    );
    f.host.after_next_command(Host::Pump);
    assert!(f.is.retry_locks().await.unwrap().is_empty());
    assert_eq!(f.checks(), [0, 4], "A, then B, re-sent once each");
    assert_eq!(f.is.pending_count(), 1, "B, answered after the payload, got its verdict");
    let g = f.gen();

    let next = tokio::time::timeout(BOUND, f.is.retry_locks()).await;
    assert!(next.expect("A is re-sent at once").unwrap().is_empty());
    assert_eq!(f.checks(), [0, 5], "A alone");
    assert_eq!(f.is.pending_count(), 0, "A got its verdict and left");
    assert_eq!(f.gen(), g);
    assert_eq!(f.handle.status.borrow().tip_seq, tip_seq, "no new header");
}

/// The real owner and its pump on one peer, on the capture's testnet chain at [`HEAD`]: its lists
/// one block below [`LAST_DIFF`], step 5's `qrinfo` for [`CYCLE`] open, every other request failed.
struct Pumped {
    owner: MnOwner,
    network: Arc<MockNetworkManager>,
    clock: Arc<StepClock>,
    _host: SpvChainHost,
    _dir: tempfile::TempDir,
}

impl Pumped {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let h = mem(&dir);
        let (host, setup) = testnet_host_at(&h, HEAD, false).await;
        let mut rig = CaptureRig::testnet(LOW);
        rig.advance(LAST_DIFF - 1);
        rig.chain.set_tip(HEAD);
        let CaptureRig {
            engine,
            chain,
            config,
        } = &mut rig;
        engine.tip_changed(chain, config).expect("the rig's chain reads");
        h.commit_mn(rig.engine.take_dirty(), dash_kv::Commit::Buffered).unwrap();
        let network = Arc::new(MockNetworkManager::new());
        let clock = Arc::new(StepClock::default());
        let net = MnNet {
            network: Arc::clone(&network) as Arc<dyn NetworkManager>,
            clock: Arc::clone(&clock) as Arc<dyn dash_clock::Clock>,
            log: MnRequestLog::default(),
            tie: Some(0),
        };
        let owner = spawn_owner(
            h.clone(),
            host.source(),
            host.subscribe(SubKind::Masternodes),
            Arc::clone(&setup.llmq),
            Arc::clone(&setup.fail),
            Phase::Established,
            None,
            Some(net),
        );
        host.start_subscribers().await.unwrap();
        at_gen(&owner, 1).await;
        for r in read(&owner, |e| e.requests()).await {
            if !matches!(
                r,
                MnRequest::QrInfo {
                    request_height: CYCLE,
                    ..
                }
            ) {
                apply_input(&owner, MnPayload::Failed(r.key())).await.0.expect("a failure applies");
            }
        }
        owner.inputs.send(MnInput::Pump(PumpEvent::Peers(vec![peer(1)]))).await.unwrap();
        Self {
            owner,
            network,
            clock,
            _host: host,
            _dir: dir,
        }
    }

    async fn requests(&self) -> Vec<MnRequest> {
        read(&self.owner, |e| e.requests()).await
    }

    /// Core's reply to `request` from the pump's peer, once the owner took it.
    async fn reply(&self, oracle: &CaptureRig, request: &MnRequest) {
        let payload = super::mn_owner::payload(oracle, request).expect("captured");
        self.owner
            .inputs
            .send(MnInput::Reply {
                peer: peer(1),
                payload,
            })
            .await
            .unwrap();
        read(&self.owner, |_| ()).await;
    }

    async fn sent(&self, cmd: &str) -> usize {
        self.network.sent_to_messages().await.iter().filter(|(_, m)| m.cmd() == cmd).count()
    }
}

/// A7, over the real owner and its pump: an IS lock on [`CYCLE`] reads `QuorumUnavailable` and
/// asks its last diff; once that lands it waits on step 5's `qrinfo`, which the pump asks again
/// after its first send times out. Each stage moves `gen` with no new header, and the lock is
/// re-sent on each, getting its verdict after the `qrinfo`.
#[tokio::test(start_paused = true)]
async fn multi_stage_fetch_without_new_headers() {
    let p = Pumped::new().await;
    let mut oracle = CaptureRig::testnet(LOW);
    let top = oracle.chain.captured_tip();
    oracle.chain.set_tip(top);
    let probe = Arc::new(MnProbe::default());
    let mut is =
        InstantSendManager::new(Arc::new(RwLock::new(TestEngine::empty(Network::Testnet))))
            .with_seam(LockSeam::Owner(OwnerSeam::new(&p.owner.handle, Arc::clone(&probe))));
    let tip_seq = p.owner.handle.status.borrow().tip_seq;
    let net: Arc<dyn NetworkManager> = p.network.clone();
    let lock = InboundMessage::from(NetworkMessage::ISLock(islock(&oracle, CYCLE, 8)));
    assert_eq!(validated(&is.handle_message(peer(2), lock, &net).await.unwrap()), [false]);
    assert_eq!(is.pending_count(), 1);
    let asked = p.requests().await;
    let diff = asked
        .iter()
        .find(|r| {
            matches!(
                r,
                MnRequest::MnListDiff {
                    target_height: LAST_DIFF,
                    ..
                }
            )
        })
        .expect("the lock's diff")
        .clone();
    let qrinfo = asked
        .iter()
        .find(|r| {
            matches!(
                r,
                MnRequest::QrInfo {
                    request_height: CYCLE,
                    ..
                }
            )
        })
        .expect("step 5's qrinfo")
        .clone();

    p.reply(&oracle, &diff).await;
    assert!(is.retry_locks().await.unwrap().is_empty());
    assert_eq!(is.pending_count(), 1, "its set waits on the qrinfo");
    assert_eq!(p.requests().await, std::slice::from_ref(&qrinfo), "the lock's diff is its last");

    let first = p.sent("getqrinfo").await;
    for _ in 0..10 {
        if p.sent("getqrinfo").await > first {
            break;
        }
        p.clock.advance(30);
        p.owner.inputs.send(MnInput::Pump(PumpEvent::Timer)).await.unwrap();
        read(&p.owner, |_| ()).await;
    }
    assert_eq!(p.sent("getqrinfo").await, first + 1, "the pump asks it again");
    p.reply(&oracle, &qrinfo).await;
    assert!(is.retry_locks().await.unwrap().is_empty());
    assert_eq!(is.pending_count(), 0, "the lock got its verdict");
    assert_eq!(probe.lock_checks.each_ref().map(|c| c.load(Ordering::SeqCst)), [0, 3]);
    assert_eq!(p.owner.handle.status.borrow().tip_seq, tip_seq, "no new header");
}

// ---- owner patch Q2: the retry set --------------------------------------------------------------

/// Owner patch Q2: a ChainLock and an IS lock that read `BlsUnsupported` enter their retry sets;
/// once the header tip passes the seam they are re-sent. The ChainLock verifies and reaches step 7
/// once; the IS lock gets its verdict and leaves.
#[tokio::test(start_paused = true)]
async fn bls_unsupported_direct_lock_is_retried() {
    let rig = seamed(LISTS, HEAD, HEAD);
    let (lock, is) = (cl_at(&rig, CL), islock(&rig, LISTS, 7));
    let mut f = locks(rig).await;
    assert_eq!(validated(&f.clsig(&lock, peer(1)).await), [false]);
    assert_eq!(validated(&f.isdlock(&is, peer(2)).await), [false]);
    assert_eq!(f.cl_retry(), Some((CL, peer(1), f.gen())));
    assert_eq!(f.is.pending_count(), 1);
    assert!(f.step7().is_empty() && f.reports().is_empty());

    f.host.run(Host::SetTip(HEAD + 2)).await;
    assert_eq!(validated(&f.cl.retry_locks().await.unwrap()), [true]);
    assert_eq!(f.step7(), [(CL, Some(peer(1)))]);
    assert_eq!(f.cl_retry(), None);
    assert!(f.is.retry_locks().await.unwrap().is_empty());
    assert_eq!(f.is.pending_count(), 0, "its real verdict is terminal");
    assert_eq!(f.checks(), [2, 2]);
    assert!(f.reports().is_empty());
}

/// Owner patch Q2: a lock admitted on `QuorumUnavailable` whose retry reads `BlsUnsupported`
/// stays in the set with its new `g_lock`, and verifies once the header tip passes the seam.
#[tokio::test(start_paused = true)]
async fn bls_unsupported_retry_stays_in_set() {
    let rig = seamed(LISTS, LISTS, HEAD);
    let lock = cl_at(&rig, CL);
    let mut f = locks(rig).await;
    f.clsig(&lock, peer(1)).await;
    let g = f.gen();
    assert_eq!(f.cl_retry(), Some((CL, peer(1), g)));

    f.host.run(Host::Advance(SET)).await;
    assert!(f.cl.retry_locks().await.unwrap().is_empty());
    assert!(f.gen() > g);
    assert_eq!(f.cl_retry(), Some((CL, peer(1), f.gen())), "BlsUnsupported keeps it");
    assert!(f.step7().is_empty());

    f.host.run(Host::SetTip(HEAD + 2)).await;
    assert_eq!(validated(&f.cl.retry_locks().await.unwrap()), [true]);
    assert_eq!(f.step7(), [(CL, Some(peer(1)))]);
    assert_eq!(f.checks(), [3, 0]);
}

/// §2.8: a retry entry whose own check reads `Pending` stays, and takes that reply's `gen`, so a
/// second `retry_locks` at the same `gen` sends nothing.
#[tokio::test(start_paused = true)]
async fn a_retry_entry_read_pending_takes_its_reply_gen() {
    let rig = rig(LISTS, LISTS, HEAD);
    let lock = cl_at(&rig, CL);
    let mut f = locks(rig).await;
    f.clsig(&lock, peer(1)).await;
    let g = f.gen();
    assert_eq!(f.cl_retry(), Some((CL, peer(1), g)));

    f.host.run(Host::SetTip(HEAD + 1)).await;
    let held_at = f.gen();
    assert!(held_at > g);
    let event = f.cl.on_chainlock(&lock, Some(peer(1)), Err(LockOutcome::Pending), held_at);
    assert_eq!(validated(&[event.await.unwrap()]), [false]);
    assert_eq!(f.cl_retry(), Some((CL, peer(1), held_at)), "kept, at the reply's gen");

    let again = tokio::time::timeout(BOUND, f.cl.retry_locks()).await;
    assert!(again.is_err(), "nothing is sent at the same gen");
    assert_eq!(f.checks(), [1, 0]);
}

// ---- pending_peer -------------------------------------------------------------------------------

/// A held lock replaced by a lower one carries the new lock's peer; a higher one, or the same
/// one from another peer, replaces neither the engine's held lock nor its peer. A lower one with
/// no peer keeps its key, with no peer.
#[tokio::test(start_paused = true)]
async fn a_replaced_pending_lock_carries_the_new_peer() {
    let mut rig = rig(LISTS, LISTS, HEAD);
    let [high, low, mid, lower] =
        [1_574_532, 1_574_530, 1_574_531, 1_574_529].map(|h| rig.chainlock(h).unwrap());
    let mut f = locks(CaptureRig::testnet(LISTS)).await;
    let mut marks = crate::client::chain::mn_owner::PendingCl::default();
    for (lock, from, expected, attributed) in [
        (&high, Some(peer(1)), &high, Some(peer(1))),
        (&low, Some(peer(2)), &low, Some(peer(2))),
        (&mid, Some(peer(3)), &low, Some(peer(2))),
        (&low, Some(peer(4)), &low, Some(peer(2))),
        (&lower, None, &lower, None),
    ] {
        let outcome = marks.verify(&mut rig.engine, &rig.chain, &rig.config, lock, from, false);
        assert!(matches!(outcome, Ok(Err(LockOutcome::Pending))));
        assert_eq!(marks.pending_peer, Some((expected.clone(), attributed)));
        f.cl.on_chainlock(
            &clsig_from_base(lock).unwrap(),
            from,
            outcome.ok().unwrap(),
            rig.engine.progress(),
        )
        .await
        .unwrap();
    }
    rig.chain.set_tip(1_574_533);
    assert_eq!(rig.engine.pending_chainlock_ready(&rig.chain), Ok(Some(lower)));
    assert_eq!(f.cl_retry(), None, "a held lock is not in the retry set");
}

// ---- step 7 -------------------------------------------------------------------------------------

/// A verified ChainLock reads validated, and moves the best validated height, only when step 7
/// moves the floor: the same lock again is `Stale` there and reads unvalidated.
#[tokio::test(start_paused = true)]
async fn only_a_floor_from_step7_reads_validated() {
    let rig = rig(LISTS, HEAD, HEAD);
    let lock = cl_at(&rig, CL);
    let mut f = locks(rig).await;
    assert_eq!(validated(&f.clsig(&lock, peer(1)).await), [true], "Floor");
    assert_eq!(f.cl_progress(), (1, CL));

    assert_eq!(validated(&f.clsig(&lock, peer(2)).await), [false], "Stale");
    assert_eq!(f.step7(), [(CL, Some(peer(1))), (CL, Some(peer(2)))]);
    assert_eq!(f.cl_progress(), (1, CL));
}

/// A verified ChainLock whose header step 7 doesn't hold is `Pending` there: it reads
/// unvalidated and doesn't move the best validated height.
#[tokio::test(start_paused = true)]
async fn a_chainlock_pending_at_step7_reads_unvalidated() {
    let rig = rig(LISTS, HEAD, HEAD);
    let lock = cl_at(&rig, CL);
    let mut f = locks_on(rig, CL - 1, |_| LockSeam::Owner(())).await;
    assert_eq!(validated(&f.clsig(&lock, peer(1)).await), [false]);
    assert_eq!(f.step7(), [(CL, Some(peer(1)))], "it reached step 7");
    assert_eq!(f.cl_progress(), (0, 0));
}

// ---- penalties ----------------------------------------------------------------------------------

/// DEC-2354 Q2: an invalid CLSIG from a peer is one weight-10 report to the choke point, with no
/// ban; it is terminal.
#[tokio::test(start_paused = true)]
async fn an_invalid_clsig_is_reported_at_weight_ten_with_no_ban() {
    let rig = rig(LISTS, HEAD, HEAD);
    let forged = forged_cl(&rig);
    let mut f = locks(rig).await;
    assert_eq!(validated(&f.clsig(&forged, peer(1)).await), [false]);
    let at_the_choke_point = Reported {
        weight: CL_SIGNATURE_WEIGHT,
        banned: false,
    };
    assert_eq!(f.reports(), [(peer(1), at_the_choke_point)]);
    assert_eq!(CL_SIGNATURE_WEIGHT, 10);
    assert!(f.net.banned_peers().await.is_empty() && f.net.misbehaved().is_empty());
    assert!(f.step7().is_empty());
    assert_eq!(f.cl_retry(), None);
}

/// An invalid CLSIG attributed to no peer reports nobody.
#[tokio::test(start_paused = true)]
async fn an_invalid_clsig_with_no_peer_reports_nobody() {
    let rig = rig(LISTS, HEAD, HEAD);
    let forged = forged_cl(&rig);
    let mut f = locks(rig).await;
    let seam = OwnerSeam::new(&f.handle, Arc::clone(&f.probe));
    let (r, gen) = seam.chainlock(clsig_to_base(&forged).unwrap(), peer(1)).await.unwrap();
    assert!(r.is_err());
    let event = f.cl.on_chainlock(&forged, None, r, gen).await.unwrap();
    assert_eq!(validated(&[event]), [false]);
    assert!(f.reports().is_empty());
    assert!(f.net.banned_peers().await.is_empty() && f.net.misbehaved().is_empty());
}

/// DEC-2354 Q3: an invalid ISLOCK is not penalised before the switch; it is terminal.
#[tokio::test(start_paused = true)]
async fn an_invalid_islock_is_not_penalised() {
    let rig = rig(LISTS, HEAD, HEAD);
    let is = islock(&rig, LISTS, 7);
    let mut f = locks(rig).await;
    assert_eq!(validated(&f.isdlock(&is, peer(1)).await), [false]);
    assert_eq!(f.checks(), [0, 1]);
    assert!(f.reports().is_empty());
    assert!(f.net.banned_peers().await.is_empty() && f.net.misbehaved().is_empty());
    assert_eq!(f.is.pending_count(), 0);
}

/// A stopped owner is the fail-stop: the lock is not taken as unverified.
#[tokio::test(start_paused = true)]
async fn a_stopped_owner_is_a_fail_stop() {
    let rig = rig(LISTS, HEAD, HEAD);
    let lock = cl_at(&rig, CL);
    let mut f = locks(rig).await;
    let (ack, acked) = tokio::sync::oneshot::channel();
    f.handle.cmd.send(MnCommand::Stop(ack)).await.unwrap();
    acked.await.unwrap();
    let msg = InboundMessage::from(NetworkMessage::CLSig(lock));
    assert!(f.cl.handle_message(peer(1), msg, &f.network()).await.is_err());
    assert!(f.step7().is_empty());
}

// ---- the IS retry set ---------------------------------------------------------------------------

/// An IS lock whose cycle block's header isn't accepted reads `UnknownCycle`: it is admitted to
/// the retry set with no penalty, a re-delivery adds no second entry, and once the header lands
/// it is re-sent.
#[tokio::test(start_paused = true)]
async fn an_unknown_cycle_islock_is_retried() {
    let rig = rig(LISTS, HEAD, HEAD);
    let is = islock(&rig, HEAD + 2, 7);
    let mut f = locks(rig).await;
    let unseen = OwnerSeam::new(&f.handle, Arc::new(MnProbe::default()));
    let (r, _) = unseen.islock(isdlock_to_base(&is).unwrap(), peer(1)).await.unwrap();
    assert_eq!(r, Err(LockOutcome::Rejected(LockReject::UnknownCycle)));

    assert_eq!(validated(&f.isdlock(&is, peer(1)).await), [false]);
    assert_eq!(f.is.pending_count(), 1, "admitted");
    assert!(f.reports().is_empty());
    assert!(f.net.banned_peers().await.is_empty() && f.net.misbehaved().is_empty());
    assert!(f.isdlock(&is, peer(2)).await.is_empty());
    assert_eq!((f.is.pending_count(), f.checks()), (1, [0, 1]), "no second entry");

    f.host.run(Host::SetTip(HEAD + 2)).await;
    assert!(f.is.retry_locks().await.unwrap().is_empty());
    assert_eq!(f.checks(), [0, 2], "re-sent once its cycle is known");
    assert!(f.reports().is_empty());
}

/// A malformed IS lock is terminal and leaves nothing cached: the next lock for its txid is
/// checked, and kept.
#[tokio::test(start_paused = true)]
async fn a_terminal_islock_does_not_shadow_its_txid() {
    let rig = rig(LOW, LOW, HEAD);
    let genuine = islock(&rig, LISTS, 7);
    let malformed = InstantLock {
        inputs: vec![genuine.inputs[0]; 2],
        ..genuine.clone()
    };
    let mut f = locks(rig).await;
    assert_eq!(validated(&f.isdlock(&malformed, peer(1)).await), [false]);
    assert_eq!((f.is.pending_count(), f.checks()), (0, [0, 1]), "terminal");

    assert_eq!(validated(&f.isdlock(&genuine, peer(2)).await), [false]);
    assert_eq!(f.checks(), [0, 2], "the genuine lock is checked");
    assert_eq!(f.is.pending_count(), 1, "and kept in the retry set");
}

/// The owner path's retry entries survive a disconnect, and a re-delivery adds no second entry.
#[tokio::test(start_paused = true)]
async fn owner_retry_entries_survive_a_disconnect() {
    let rig = rig(LOW, LOW, HEAD);
    let is = islock(&rig, LISTS, 7);
    let mut f = locks(rig).await;
    f.isdlock(&is, peer(1)).await;
    assert_eq!(f.is.pending_count(), 1);
    f.is.on_disconnect();
    assert_eq!(f.is.pending_count(), 1, "kept");
    assert!(f.isdlock(&is, peer(2)).await.is_empty());
    assert_eq!((f.is.pending_count(), f.checks()), (1, [0, 1]));
}

// ---- DEC-2267's carry ---------------------------------------------------------------------------

/// A10: with no engine, both lock events read `validated = false`, answered by `NoEngine`.
#[tokio::test(start_paused = true)]
async fn with_no_engine_both_locks_read_unvalidated() {
    let rig = rig(LISTS, HEAD, HEAD);
    let (lock, is) = (cl_at(&rig, CL), islock(&rig, LISTS, 7));
    let mut f = locks_with(rig, |p| LockSeam::NoEngine(Arc::clone(p))).await;
    assert_eq!(validated(&f.clsig(&lock, peer(1)).await), [false]);
    assert_eq!(validated(&f.isdlock(&is, peer(1)).await), [false]);
    assert_eq!(f.probe.no_engine.load(Ordering::SeqCst), 2);
    assert_eq!(f.checks(), [0, 0]);
    assert!(f.step7().is_empty());
}

/// A5: before Established no lock reaches the seam or step 7; each one delivered is dropped.
#[tokio::test(start_paused = true)]
async fn before_established_every_lock_is_dropped() {
    let rig = rig(LISTS, HEAD, HEAD);
    let cls = [CL, CL + 1, CL + 2].map(|h| cl_at(&rig, h));
    let iss = [7, 8].map(|n| islock(&rig, LISTS, n));
    let mut f = locks_with(rig, |p| LockSeam::Dropping(Arc::clone(p))).await;
    for (n, cl) in (1..).zip(&cls) {
        assert!(f.clsig(cl, peer(n)).await.is_empty());
    }
    for is in &iss {
        assert!(f.isdlock(is, peer(4)).await.is_empty());
    }
    assert_eq!(f.checks(), [0, 0]);
    assert!(f.step7().is_empty());
    assert_eq!(f.probe.dropped_locks.load(Ordering::SeqCst), cls.len() + iss.len());
}

/// A5, with ChainLocks off by spork: each ChainLock delivered is still counted, dropped by
/// `Dropping` and answered by `NoEngine`.
#[tokio::test]
async fn with_chainlocks_off_every_delivered_lock_is_counted() {
    let rig = rig(LISTS, HEAD, HEAD);
    let cls = [CL, CL + 1, CL + 2].map(|h| cl_at(&rig, h));
    let probe = Arc::new(MnProbe::default());
    let off =
        crate::client::config_sporks(&ClientConfig::testnet().with_chainlocks_enabled(Some(false)));
    let net: Arc<dyn NetworkManager> = Arc::new(MockNetworkManager::new());
    for seam in [LockSeam::Dropping(Arc::clone(&probe)), LockSeam::NoEngine(Arc::clone(&probe))] {
        let storage = DiskStorageManager::with_temp_dir().await.unwrap();
        let engine = MasternodeListEngine::new(Network::Testnet, storage.block_headers());
        let mut cl = ChainLockManager::new_with_sporks(
            storage.block_headers(),
            storage.metadata(),
            Arc::new(RwLock::new(engine)),
            off.clone(),
        )
        .await
        .with_seam(seam);
        for (n, lock) in (1..).zip(&cls) {
            let msg = InboundMessage::from(NetworkMessage::CLSig(lock.clone()));
            assert!(cl.handle_message(peer(n), msg, &net).await.unwrap().is_empty());
        }
    }
    assert_eq!(probe.dropped_locks.load(Ordering::SeqCst), cls.len());
    assert_eq!(probe.no_engine.load(Ordering::SeqCst), cls.len());
}

/// The managers the running client builds verify on the old engine.
#[tokio::test]
async fn the_running_clients_managers_use_the_old_engine() {
    let storage = DiskStorageManager::with_temp_dir().await.unwrap();
    let engine =
        Arc::new(RwLock::new(MasternodeListEngine::new(Network::Testnet, storage.block_headers())));
    let sporks = crate::client::config_sporks(&ClientConfig::testnet());
    let cl = ChainLockManager::new_with_sporks(
        storage.block_headers(),
        storage.metadata(),
        Arc::clone(&engine),
        sporks,
    )
    .await;
    assert!(cl.on_old_engine());
    assert!(InstantSendManager::new(engine).on_old_engine());
}
