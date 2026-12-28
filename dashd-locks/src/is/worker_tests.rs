//! The worker's tick and sleep rule against Core v24.0.0
//! `instantsend/net_instantsend.cpp:37, :425-445`.

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::Ordering;

use dash_consensus::Tx;
use dash_consensus::primitives::{OutPoint, Transaction, TxHash, TxIn, TxType};
use dash_evo::locks::isdlock_hash;

use super::*;

use crate::is::LockedTx;
use crate::is::batch::PassBody;
use crate::is::s3_fixtures::{Event, FakeView, Passes, Rig, TestRng, lock, lock_signed_by};

/// An interrupt that records each sleep and interrupts at the `stop_at`-th.
struct Sleeps {
    slept: Mutex<Vec<Duration>>,
    stop_at: usize,
}

impl WorkInterrupt for Sleeps {
    fn interrupted(&self) -> bool {
        false
    }

    fn sleep_for(&self, d: Duration) -> bool {
        let mut slept = self.slept.lock().unwrap();
        slept.push(d);
        slept.len() < self.stop_at
    }
}

fn enqueue(rig: &Rig, n: u32) {
    for t in 0..n {
        let l = lock(t, 1);
        rig.net.manager().enqueue_instant_send_lock(1, isdlock_hash(&l), Arc::new(l), false);
    }
}

/// 65 queued locks: the first tick takes 64 and reports more work, so the loop does not sleep;
/// the second takes the last, and the loop sleeps 100 ms in two parts, where it is interrupted.
// Core: v24.1.0-rc.3 instantsend/net_instantsend.cpp:44, :526-547;
// instantsend/instantsend.cpp:78-107
#[test]
fn the_worker_sleeps_100ms_only_after_a_tick_without_more_work() {
    let rig = Rig::new(false);
    enqueue(&rig, 65);
    let passes = Passes::one(FakeView::with_quorums(1));
    let sleeps = Sleeps {
        slept: Mutex::default(),
        stop_at: 2,
    };
    rig.net.work_thread_main(&passes, &sleeps, &mut TestRng(3)).expect("ran");
    assert_eq!(rig.processed().len(), 65);
    assert_eq!(passes.taken(), 2, "one pass per tick, no second pass");
    assert_eq!(*sleeps.slept.lock().unwrap(), [BATCH_GAP, WORK_THREAD_SLEEP_INTERVAL - BATCH_GAP]);
    assert_eq!(WORK_THREAD_SLEEP_INTERVAL, Duration::from_millis(100));
}

/// An idle tick sleeps each time, and takes no pass.
#[test]
fn an_idle_worker_sleeps_every_tick() {
    let rig = Rig::new(false);
    let passes = Passes::one(FakeView::with_quorums(1));
    let sleeps = Sleeps {
        slept: Mutex::default(),
        stop_at: 6,
    };
    rig.net.work_thread_main(&passes, &sleeps, &mut TestRng(3)).expect("ran");
    assert_eq!(sleeps.slept.lock().unwrap().len(), 6);
    assert_eq!(passes.taken(), 0);
}

/// With InstantSend off the tick does nothing and reports no work, leaving the queue.
// Core: net_instantsend.cpp:429
#[test]
fn a_disabled_tick_leaves_the_queue() {
    let rig = Rig::new(false);
    enqueue(&rig, 2);
    rig.spork2.store(false, Ordering::SeqCst);
    let passes = Passes::one(FakeView::with_quorums(1));
    assert!(!rig.net.worker_tick(&passes, &mut TestRng(3)).unwrap());
    assert_eq!(passes.taken(), 0);
    rig.spork2.store(true, Ordering::SeqCst);
    assert!(!rig.net.worker_tick(&passes, &mut TestRng(3)).unwrap());
    assert_eq!(rig.processed().len(), 2);
}

/// With a signer, the tick hands it the manager's retry transactions; an empty list is not
/// handed on, where Core's call does nothing. No list is made while the last one waits.
// Core: net_instantsend.cpp:435-437; instantsend/signing.cpp:150-187
#[test]
fn a_signer_gets_the_retry_transactions() {
    let rig = Rig::new(true);
    let passes = Passes::one(FakeView::with_quorums(1));
    rig.net.worker_tick(&passes, &mut TestRng(3)).unwrap();
    assert!(rig.events().is_empty());

    let parent = TxHash::from([0x51; 32]);
    let child = Arc::new(Tx::new(Transaction::new(
        1,
        TxType::new(0),
        vec![TxIn::new(OutPoint::new(parent, 0), Default::default(), u32::MAX)],
        vec![],
        0,
        vec![],
    )));
    let manager = rig.net.manager();
    manager.add_non_locked_tx(&child, None);
    manager.remove_non_locked_tx(&parent, true, false);
    rig.net.worker_tick(&passes, &mut TestRng(3)).unwrap();
    assert_eq!(rig.events(), [Event::Retry(1)]);

    // An asset unlock leaves the manager's list once handed out, so a skipped tick must not take it.
    let payload = vec![0; dash_consensus::primitives::canonical::ASSET_UNLOCK_PAYLOAD_SIZE];
    let unlock = Transaction::new(3, TxType::new(9), vec![], vec![], 0, payload);
    manager.add_non_locked_tx(&Arc::new(Tx::new(unlock)), None);
    manager.retry_unmined_asset_unlocks();
    rig.takes_retry.store(false, Ordering::SeqCst);
    rig.net.worker_tick(&passes, &mut TestRng(3)).unwrap();
    assert_eq!(rig.events(), [Event::Retry(1)], "the first list still waits for the signer");
    rig.takes_retry.store(true, Ordering::SeqCst);
    for _ in 0..2 {
        rig.net.worker_tick(&passes, &mut TestRng(3)).unwrap();
    }
    assert_eq!(rig.events(), [Event::Retry(1), Event::Retry(2), Event::Retry(1)]);
}

/// `CThreadInterrupt`: a sleep returns true after its time, false once interrupted.
#[test]
fn thread_interrupt_sleeps_until_interrupted() {
    let interrupt = Arc::new(ThreadInterrupt::new());
    assert!(interrupt.sleep_for(Duration::from_millis(1)));
    let other = Arc::clone(&interrupt);
    let sleeper = std::thread::spawn(move || other.sleep_for(Duration::from_secs(600)));
    interrupt.interrupt();
    assert!(!sleeper.join().unwrap());
    assert!(interrupt.interrupted() && !interrupt.sleep_for(Duration::from_secs(600)));
    interrupt.reset();
    assert!(!interrupt.interrupted());
}

/// Each way to queue a lock ends the worker's next sleep for work, once; no other sleep.
#[test]
fn a_queued_lock_ends_the_workers_sleep() {
    const LONG: Duration = Duration::from_secs(600);
    let rig = Rig::new(false);
    let interrupt = Arc::new(ThreadInterrupt::new());
    rig.net.manager().set_worker(Arc::clone(&interrupt));
    let start = std::time::Instant::now();
    enqueue(&rig, 1);
    assert!(interrupt.sleep_for(Duration::from_millis(1)));
    assert!(interrupt.sleep_until_work(LONG));
    let other = lock(7, 1);
    let hash = isdlock_hash(&other);
    rig.net.manager().try_emplace_pending_lock(hash, 1, Arc::new(other), false).unwrap();
    assert!(interrupt.sleep_until_work(LONG));
    assert!(interrupt.sleep_until_work(Duration::from_millis(1)), "no lock since");
    let sleeper = {
        let interrupt = Arc::clone(&interrupt);
        std::thread::spawn(move || interrupt.sleep_until_work(LONG))
    };
    interrupt.interrupt();
    assert!(!sleeper.join().unwrap());
    assert!(!interrupt.sleep_until_work(LONG));
    assert!(start.elapsed() < LONG / 2);
}

/// A tick resolves the deferred block conflicts after its received locks, with or without any,
/// and before the signer's retry; not while InstantSend is off.
// Core: v24.1.0-rc.3 instantsend/net_instantsend.cpp WorkThreadMain
#[test]
fn a_tick_resolves_the_deferred_conflicts_after_its_locks() {
    let rig = Rig::new(true);
    rig.processor.has_deferred.store(true, Ordering::SeqCst);
    let passes = Passes::one(FakeView::with_quorums(1));
    rig.spork2.store(false, Ordering::SeqCst);
    rig.net.worker_tick(&passes, &mut TestRng(3)).unwrap();
    assert!(rig.events().is_empty());
    rig.spork2.store(true, Ordering::SeqCst);
    rig.net.worker_tick(&passes, &mut TestRng(3)).unwrap();
    assert_eq!(rig.events(), [Event::ResolveDeferred]);

    enqueue(&rig, 1);
    let unlock = Transaction::new(
        3,
        TxType::new(9),
        vec![],
        vec![],
        0,
        vec![0; dash_consensus::primitives::canonical::ASSET_UNLOCK_PAYLOAD_SIZE],
    );
    rig.net.manager().add_non_locked_tx(&Arc::new(Tx::new(unlock)), None);
    rig.net.manager().retry_unmined_asset_unlocks();
    rig.net.worker_tick(&passes, &mut TestRng(3)).unwrap();
    let events = rig.events();
    let at = |e: fn(&Event) -> bool| events.iter().rposition(e).expect("seen");
    let process = at(|e| matches!(e, Event::Process(..)));
    let deferred = at(|e| *e == Event::ResolveDeferred);
    let retry = at(|e| matches!(e, Event::Retry(_)));
    assert!(process < deferred && deferred < retry, "{events:?}");
}

/// Passes that note, before each, how many of `locks` a peer would get by hash.
struct Asked<'a> {
    rig: &'a Rig,
    locks: Vec<[u8; 32]>,
    passes: Passes,
    fails: bool,
    served: Mutex<Vec<usize>>,
}

impl Asked<'_> {
    fn ask(&self) {
        let served = |hash: &&[u8; 32]| {
            self.rig.net.manager().get_instant_send_lock_by_hash(hash).unwrap().is_some()
        };
        self.served.lock().unwrap().push(self.locks.iter().filter(served).count());
    }
}

impl IsPassView for Asked<'_> {
    type Error = String;

    fn with_pass<T: Send + 'static>(
        &self,
        f: impl PassBody<String, T>,
    ) -> Result<T, IsNetError<String>> {
        self.ask();
        if self.fails {
            return Err(IsNetError::View("injected".into()));
        }
        self.passes.with_pass(f)
    }
}

/// One tick over two verified locks: whether it failed, and how many of the two were served at
/// each pass and after the tick.
fn served(rig: &Rig, locks: [LockedTx; 2], fails: bool) -> (bool, Vec<usize>) {
    let locks = locks.map(|l| {
        let hash = isdlock_hash(&l);
        rig.net.manager().queue_verified(hash, Arc::new(l));
        hash
    });
    let asked = Asked {
        rig,
        locks: locks.to_vec(),
        passes: Passes::one(FakeView::with_quorums(1)),
        fails,
        served: Mutex::default(),
    };
    let failed = rig.net.worker_tick(&asked, &mut TestRng(3)).is_err();
    asked.ask();
    (failed, asked.served.into_inner().unwrap())
}

/// A peer gets a verified lock while the worker has it, and no longer once the worker is done
/// with it, whichever way: processed, refused (one is gone before the second pass, both after
/// it), the view or the store failed, or the node stops.
#[test]
fn a_lock_in_hand_is_served_until_the_worker_is_done_with_it() {
    let good = || [lock(1, 1), lock(2, 1)];

    assert_eq!(served(&Rig::new(false), good(), false), (false, vec![2, 0]), "processed");

    let one_refused = [lock(1, 1), lock_signed_by(2, 1, 8)];
    assert_eq!(served(&Rig::new(false), one_refused, false), (false, vec![2, 0, 0]), "refused");

    assert_eq!(served(&Rig::new(false), good(), true), (true, vec![2, 0]), "the view failed");

    let rig = Rig::new(false);
    rig.processor.fail.store(true, Ordering::SeqCst);
    assert_eq!(served(&rig, good(), false), (true, vec![2, 0]), "the store failed");
    assert_eq!(rig.processed().len(), 1);

    let rig = Rig::new(false);
    rig.processor.shutdown.store(true, Ordering::SeqCst);
    assert_eq!(served(&rig, good(), false), (false, vec![2, 0]), "the node stops");
    assert!(rig.processed().is_empty());
}
