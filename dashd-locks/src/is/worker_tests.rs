//! The worker's tick and sleep rule against Core v24.0.0
//! `instantsend/net_instantsend.cpp:37, :425-445`.

use std::panic::{AssertUnwindSafe, catch_unwind};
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
/// the second takes the last, and the loop sleeps 100 ms, where it is interrupted.
// Core: v24.1.0-rc.3 instantsend/net_instantsend.cpp:44, :526-547;
// instantsend/instantsend.cpp:78-107
#[test]
fn the_worker_sleeps_100ms_only_after_a_tick_without_more_work() {
    let rig = Rig::new(false);
    enqueue(&rig, 65);
    let passes = Passes::one(FakeView::with_quorums(1));
    let sleeps = Sleeps {
        slept: Mutex::default(),
        stop_at: 1,
    };
    rig.net.work_thread_main(&passes, &sleeps, &mut TestRng(3)).expect("ran");
    assert_eq!(rig.processed().len(), 65);
    assert_eq!(passes.taken(), 2, "one pass per tick, no second pass");
    assert_eq!(*sleeps.slept.lock().unwrap(), [WORK_THREAD_SLEEP_INTERVAL]);
    assert_eq!(WORK_THREAD_SLEEP_INTERVAL, Duration::from_millis(100));
}

/// An idle tick sleeps each time, and takes no pass.
#[test]
fn an_idle_worker_sleeps_every_tick() {
    let rig = Rig::new(false);
    let passes = Passes::one(FakeView::with_quorums(1));
    let sleeps = Sleeps {
        slept: Mutex::default(),
        stop_at: 3,
    };
    rig.net.work_thread_main(&passes, &sleeps, &mut TestRng(3)).expect("ran");
    assert_eq!(sleeps.slept.lock().unwrap().len(), 3);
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

#[derive(Clone, Copy, Eq, PartialEq)]
enum ViewIs {
    Read,
    Failing,
    Panicking,
}

/// Passes that note, before each, how many of `locks` a peer would get by hash.
struct Asked<'a> {
    rig: &'a Rig,
    locks: Vec<[u8; 32]>,
    passes: Passes,
    view: ViewIs,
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
        match self.view {
            ViewIs::Read => self.passes.with_pass(f),
            ViewIs::Failing => Err(IsNetError::View("injected".into())),
            ViewIs::Panicking => panic!("injected"),
        }
    }
}

#[derive(Debug, Eq, PartialEq)]
enum Tick {
    Ended,
    Failed,
    Panicked,
}

/// One tick over two verified locks: how it ended, and how many of the two were served at each
/// pass and after the tick.
fn served(rig: &Rig, locks: [LockedTx; 2], view: ViewIs) -> (Tick, Vec<usize>) {
    let locks = locks.map(|l| {
        let hash = isdlock_hash(&l);
        rig.net.manager().queue_verified(hash, Arc::new(l));
        hash
    });
    let asked = Asked {
        rig,
        locks: locks.to_vec(),
        passes: Passes::one(FakeView::with_quorums(1)),
        view,
        served: Mutex::default(),
    };
    let tick = AssertUnwindSafe(|| rig.net.worker_tick(&asked, &mut TestRng(3)));
    let ended = match catch_unwind(tick) {
        Ok(Ok(_)) => Tick::Ended,
        Ok(Err(_)) => Tick::Failed,
        Err(_) => Tick::Panicked,
    };
    asked.ask();
    (ended, asked.served.into_inner().unwrap())
}

/// A peer gets a verified lock while the worker has it, and no longer once the worker is done
/// with it, whichever way: processed, refused (both are gone before the second pass), the view or
/// the store failed, the view panicked, or the node stops.
#[test]
fn a_lock_in_hand_is_served_until_the_worker_is_done_with_it() {
    let good = || [lock(1, 1), lock(2, 1)];

    let rig = Rig::new(false);
    assert_eq!(served(&rig, good(), ViewIs::Read), (Tick::Ended, vec![2, 0]), "processed");
    assert_eq!(*rig.processor.served.lock().unwrap(), [true, true], "while it is processed");

    let one_refused = [lock(1, 1), lock_signed_by(2, 1, 8)];
    assert_eq!(
        served(&Rig::new(false), one_refused, ViewIs::Read),
        (Tick::Ended, vec![2, 0, 0]),
        "refused"
    );

    assert_eq!(
        served(&Rig::new(false), good(), ViewIs::Failing),
        (Tick::Failed, vec![2, 0]),
        "the view failed"
    );
    assert_eq!(
        served(&Rig::new(false), good(), ViewIs::Panicking),
        (Tick::Panicked, vec![2, 0]),
        "a panic"
    );

    let rig = Rig::new(false);
    rig.processor.fail.store(true, Ordering::SeqCst);
    assert_eq!(served(&rig, good(), ViewIs::Read), (Tick::Failed, vec![2, 0]), "the store failed");
    assert_eq!(rig.processed().len(), 1);

    let rig = Rig::new(false);
    rig.processor.shutdown.store(true, Ordering::SeqCst);
    assert_eq!(served(&rig, good(), ViewIs::Read), (Tick::Ended, vec![2, 0]), "the node stops");
    assert!(rig.processed().is_empty());
}
