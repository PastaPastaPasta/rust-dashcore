//! Our own share is signed and sent without waiting for the threads' intervals.

use std::cell::{Cell, RefCell};
use std::panic::{self, AssertUnwindSafe};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;

use super::workers::{Ticks, WokenAfter, flood, id, signed, verifiable};
use super::*;
use crate::signing::SigningInterrupt;
use crate::signing::wakeup::Wakeup;
use crate::sigshares::runtime::Work;
use crate::sigshares::worker::Pause;

const MS: fn(u64) -> Duration = Duration::from_millis;

fn sign(fx: &Fx, id: [u8; 32]) {
    fx.rt.async_sign(fx.q.clone(), id, MSG);
}

fn woken(fx: &Fx) -> bool {
    fx.rt.send_wakeup.pending().load(Ordering::SeqCst)
}

fn queued_signs(fx: &Fx) -> Vec<PendingSign<FakeQuorum>> {
    let mut signs = Vec::new();
    fx.rt.dispatcher_pass(
        false,
        || false,
        |w| match w {
            Work::Sign(w) => signs.push(w),
            _ => panic!("only signs are queued"),
        },
    );
    signs
}

#[test]
fn a_share_for_a_recovery_member_goes_out_before_the_interval() {
    let fx = fixture(3, 0);
    let sent = RefCell::new(Vec::new());
    let ticks = Ticks::with(4, |n| {
        sent.borrow_mut().push(sends(&fx));
        if n == 1 {
            sign(&fx, TO_PEER);
            fx.rt.dispatch_pass(&ReferenceVerifier);
        }
    });
    fx.rt.maint_loop(&ticks);
    assert_eq!(ticks.sleeps(), [MS(100), MS(100), MS(99), MS(100)]);
    let share = vec![Ev::Send(PEER, vec!["qsigshare"])];
    assert_eq!(*sent.borrow(), [vec![], vec![], share, vec![]]);
}

#[test]
fn a_sign_request_starts_at_once_and_incoming_shares_keep_their_interval() {
    let fx = fixture_with(verifiable(3), NEVER, Arc::new(FakeOperatorSigner::default()));
    let work = RefCell::new(Vec::new());
    let ticks = Ticks::with(4, |n| {
        work.borrow_mut().push("sleep");
        if n == 1 {
            fx.rt.on_sig_share(PEER, vec![signed(1, 1, id(1))]);
            sign(&fx, id(2));
        }
    });
    fx.rt.dispatch_loop(&ticks, |w| {
        work.borrow_mut().push(match w {
            Work::Sign(_) => "sign",
            Work::Recover(_) => "recover",
            Work::Verify(..) => "verify",
        });
    });
    assert_eq!(ticks.sleeps(), [MS(1000), MS(1000), MS(9), MS(1000)]);
    assert_eq!(*work.borrow(), ["sleep", "sleep", "sign", "sleep", "verify", "sleep"]);
}

#[test]
fn a_sign_request_starts_at_once_while_shares_wait_for_room() {
    let fx = fixture(3, NEVER);
    flood(&fx, 200);
    let ticks = Ticks::with(3, |n| {
        if n == 1 {
            sign(&fx, TO_PEER);
        }
    });
    let (mut batches, mut signs) = (Vec::new(), Vec::new());
    fx.rt.dispatch_loop(&ticks, |w| match w {
        Work::Sign(_) => signs.push(ticks.sleeps().len()),
        w => batches.push(w),
    });
    assert_eq!(ticks.sleeps(), [MS(10), MS(10), MS(9)]);
    assert_eq!((batches.len(), signs), (4, vec![2]));
}

/// Queues a share when the dispatcher has found no work and asks for the time to wait until. Only
/// `race.rs` shows a wake-up that is cleared before that, right after the look.
struct BeforeTheWait<'a> {
    ticks: Ticks<'a>,
    fx: &'a Fx,
    queued: Cell<bool>,
}

impl Pause for BeforeTheWait<'_> {
    fn is_set(&self) -> bool {
        self.ticks.is_set()
    }

    fn now(&self) -> Instant {
        if self.fx.rt.dispatcher_idle.load(Ordering::SeqCst) && !self.queued.replace(true) {
            self.fx.rt.on_sig_share(PEER, vec![signed(1, 1, ID)]);
        }
        self.ticks.now()
    }

    fn wait_until(&self, deadline: Instant, wakeup: &Wakeup) {
        assert!(self.queued.get());
        self.ticks.wait_until(deadline, wakeup);
    }
}

#[test]
fn a_share_that_arrives_just_before_an_idle_wait_ends_it() {
    let fx = fixture_with(verifiable(3), NEVER, Arc::new(FakeOperatorSigner::default()));
    let pause = BeforeTheWait {
        ticks: Ticks::with(3, |_| {}),
        fx: &fx,
        queued: Cell::new(false),
    };
    let mut verified = Vec::new();
    fx.rt.dispatch_loop(&pause, |w| match w {
        Work::Verify(..) => verified.push(pause.ticks.sleeps().len()),
        _ => panic!("only a share is queued"),
    });
    assert_eq!(pause.ticks.sleeps(), [MS(1000), MS(9), MS(1000)]);
    assert_eq!(verified, [2]);
}

#[test]
fn shares_that_arrive_together_within_10_ms_of_a_collection_share_a_batch() {
    let fx = fixture_with(verifiable(3), NEVER, Arc::new(FakeOperatorSigner::default()));
    let woken = || fx.rt.dispatch_wakeup.pending().load(Ordering::SeqCst);
    let batches = RefCell::new(Vec::new());
    let ticks = Ticks::with(4, |n| {
        if n == 0 || n == 1 {
            assert!(!woken());
            fx.rt.on_sig_share(PEER, vec![signed(1, 1, id(n as u8))]);
            assert_eq!(woken(), n == 0, "only the first one ends the wait");
        }
    });
    fx.rt.dispatch_loop(&ticks, |w| match w {
        Work::Verify(batch, _) => batches.borrow_mut().push(batch.by_source[&PEER].len()),
        _ => panic!("only shares are queued"),
    });
    assert_eq!(ticks.sleeps(), [MS(1000), MS(9), MS(1000), MS(1000)]);
    assert_eq!(*batches.borrow(), [2]);
}

#[test]
fn a_share_is_collected_at_once_unless_the_last_collection_was_less_than_10_ms_ago() {
    let cases: [(WokenAfter, _, _); 3] = [
        (|_| MS(9), [MS(1000), MS(1), MS(1000)], 2),
        (|_| MS(10), [MS(1000); 3], 1),
        (|_| MS(705), [MS(1000); 3], 1),
    ];
    for (woken_after, sleeps, collected) in cases {
        let fx = fixture_with(verifiable(3), NEVER, Arc::new(FakeOperatorSigner::default()));
        let mut ticks = Ticks::with(3, |n| {
            if n == 0 {
                fx.rt.on_sig_share(PEER, vec![signed(1, 1, ID)]);
            }
        });
        ticks.woken_after = woken_after;
        let mut verified = Vec::new();
        fx.rt.dispatch_loop(&ticks, |w| match w {
            Work::Verify(..) => verified.push(ticks.sleeps().len()),
            _ => panic!("only a share is queued"),
        });
        assert_eq!(
            (ticks.sleeps(), verified),
            (sleeps.to_vec(), vec![collected]),
            "{:?}",
            woken_after(0)
        );
    }
}

#[test]
fn a_second_share_right_after_a_quiet_time_is_collected_10_ms_after_the_first() {
    let fx = fixture_with(verifiable(3), NEVER, Arc::new(FakeOperatorSigner::default()));
    let mut ticks = Ticks::with(4, |n| {
        if n < 2 {
            fx.rt.on_sig_share(PEER, vec![signed(1, 1, id(n as u8))]);
        }
    });
    ticks.woken_after = |n| {
        MS(if n == 0 {
            705
        } else {
            1
        })
    };
    let mut verified = Vec::new();
    fx.rt.dispatch_loop(&ticks, |w| match w {
        Work::Verify(batch, _) => {
            verified.push((ticks.sleeps().len(), batch.by_source[&PEER].len()));
        }
        _ => panic!("only shares are queued"),
    });
    assert_eq!(ticks.sleeps(), [MS(1000), MS(1000), MS(9), MS(1000)]);
    assert_eq!(verified, [(1, 1), (3, 1)]);
}

/// The real interrupt, but a wait without work has no end of its own.
struct Endless(SigningInterrupt);

impl Pause for Endless {
    fn is_set(&self) -> bool {
        self.0.is_set()
    }

    fn now(&self) -> Instant {
        self.0.now()
    }

    fn wait_until(&self, deadline: Instant, wakeup: &Wakeup) {
        let idle = deadline.saturating_duration_since(Instant::now()) > MS(100);
        let deadline = deadline
            + MS(if idle {
                3_600_000
            } else {
                0
            });
        Pause::wait_until(&self.0, deadline, wakeup);
    }
}

#[test]
fn a_share_and_the_stop_each_end_an_idle_wait() {
    let q = verifiable(3);
    let fx = fixture_with(q, NEVER, Arc::new(FakeOperatorSigner::default()));
    let interrupt = SigningInterrupt::new();
    fx.rt.dispatch_wakeup.attach(&interrupt);
    let (work, done) = mpsc::channel();
    let (rt, pause) = (fx.rt.clone(), Endless(interrupt.clone()));
    let dispat = thread::spawn(move || {
        rt.dispatch_loop(&pause, |w| {
            let Work::Verify(batch, _) = w else {
                panic!("only shares are queued");
            };
            work.send(batch.by_source[&PEER].len()).unwrap();
        });
    });
    let idle = || {
        let start = Instant::now();
        while !fx.rt.dispatcher_idle.load(Ordering::SeqCst) {
            assert!(start.elapsed() < Duration::from_secs(60), "the dispatcher is not idle");
            thread::sleep(MS(1));
        }
    };
    for i in 0..3 {
        idle();
        fx.rt.on_sig_share(PEER, vec![signed(1, 1, id(i))]);
        assert_eq!(done.recv_timeout(Duration::from_secs(60)), Ok(1));
    }
    idle();
    interrupt.trigger();
    assert_eq!(done.recv_timeout(Duration::from_secs(60)), Err(RecvTimeoutError::Disconnected));
    dispat.join().unwrap();
}

#[test]
fn a_deferred_share_is_verified_when_it_is_due() {
    let fx = fixture_with(verifiable(3), 0, Arc::new(FakeOperatorSigner::default()));
    let verified = RefCell::new(Vec::new());
    let ticks = Ticks::with(13, |n| {
        if n == 0 {
            fx.rt.on_sig_share(PEER, vec![signed(1, 1, ID)]);
            assert_eq!(pending(&fx), 0, "deferred");
        } else {
            fx.rt.h.facts.now_ms.fetch_add(100, Ordering::Relaxed);
        }
    });
    fx.rt.dispatch_loop(&ticks, |w| match w {
        Work::Verify(..) => verified.borrow_mut().push(ticks.sleeps().len()),
        _ => panic!("only a share is queued"),
    });
    let mut sleeps = vec![MS(10); 13];
    (sleeps[0], sleeps[1]) = (MS(1000), MS(9));
    sleeps[11..].fill(MS(1000));
    assert_eq!(ticks.sleeps(), sleeps);
    assert_eq!(*verified.borrow(), [11], "after a second");
}

#[test]
fn the_shares_of_a_new_session_end_an_idle_wait() {
    let fx = fixture(2, 0);
    let ticks = Ticks::with(4, |n| {
        if n == 0 {
            fx.rt.on_ses_ann(PEER, vec![ann(5)]);
            fx.rt.maint_pass();
            assert!(!fx.rt.dispatch_wakeup.pending().load(Ordering::SeqCst));
        } else if n == 1 {
            let item = BatchedSigShare::new(1, signed_share(1).sig_share());
            fx.rt.on_batched(PEER, vec![BatchedSigShares::new(5, vec![item])]);
        }
    });
    let mut verified = Vec::new();
    fx.rt.dispatch_loop(&ticks, |w| match w {
        Work::Verify(..) => verified.push(ticks.sleeps().len()),
        _ => panic!("only a share is queued"),
    });
    assert_eq!(ticks.sleeps(), [MS(1000), MS(1000), MS(9), MS(1000)], "the first has no share");
    assert_eq!(verified, [3]);
}

#[test]
fn an_idle_dispatcher_is_not_woken_without_work() {
    let fx = fixture(3, NEVER);
    assert!(fx.rt.dispatcher_idles());
    fx.rt.maint_pass();
    fx.rt.on_ses_ann(PEER, vec![]);
    assert!(!fx.rt.dispatch_wakeup.pending().load(Ordering::SeqCst));
    sign(&fx, ID);
    assert!(!fx.rt.dispatcher_idles());
}

#[test]
fn the_shares_of_a_burst_go_out_after_its_last_sign_request() {
    let fx = fixture(3, 0);
    sign(&fx, TO_PEER);
    sign(&fx, id(1));
    let mut signs = queued_signs(&fx).into_iter();
    fx.rt.sign_task(signs.next().unwrap());
    assert!(!woken(&fx), "one request is still being signed");

    *fx.rt.h.intake.read_fault.lock().unwrap() = Some(SigningFault::Stopped);
    fx.rt.sign_task(signs.next().unwrap());
    assert!(woken(&fx), "the first share waits, though the last request gave none");

    fx.rt.send_wakeup.clear();
    *fx.rt.h.intake.read_fault.lock().unwrap() = None;
    fx.rt.own_shares_pass();
    assert_eq!(sends(&fx), [Ev::Send(PEER, vec!["qsigshare"])]);
    *fx.rt.h.intake.read_fault.lock().unwrap() = Some(SigningFault::Stopped);
    sign(&fx, id(2));
    fx.rt.sign_task(queued_signs(&fx).remove(0));
    assert!(!woken(&fx), "nothing is left to send");
}

#[test]
fn a_sign_request_whose_task_panics_counts_as_finished() {
    let fx = fixture(3, 0);
    sign(&fx, id(1));
    let lost = queued_signs(&fx).remove(0);
    let task = || fx.rt.sign_task(lost);
    fx.rt.h.intake.read_panics.store(true, Ordering::SeqCst);
    assert!(panic::catch_unwind(AssertUnwindSafe(task)).is_err());
    fx.rt.h.intake.read_panics.store(false, Ordering::SeqCst);
    sign(&fx, TO_PEER);
    fx.rt.sign_task(queued_signs(&fx).remove(0));
    assert!(woken(&fx));
}

#[test]
fn a_quorum_that_relays_shares_by_inventory_wakes_nothing() {
    let fx = fixture(3, NEVER);
    sign(&fx, ID);
    fx.rt.dispatch_pass(&ReferenceVerifier);
    assert!(!woken(&fx));
    fx.rt.own_shares_pass();
    assert!(sends(&fx).is_empty());
    fx.rt.maint_pass();
    assert_eq!(sends(&fx), [Ev::Send(PEER, vec!["qsigsesann", "qbsigs"])]);
}

#[test]
fn the_interval_s_pass_sends_our_share_too() {
    let fx = fixture(3, 0);
    sign(&fx, TO_PEER);
    sign(&fx, id(1));
    let mut signs = queued_signs(&fx).into_iter();
    fx.rt.sign_task(signs.next().unwrap());
    fx.rt.maint_pass();
    assert_eq!(sends(&fx), [Ev::Send(PEER, vec!["qsigshare"])]);
    *fx.rt.h.intake.read_fault.lock().unwrap() = Some(SigningFault::Stopped);
    fx.rt.sign_task(signs.next().unwrap());
    assert!(!woken(&fx), "the pass has sent it");
}

#[test]
fn the_running_threads_sign_and_send_a_share() {
    let fx = fixture(3, 0);
    let interrupt = SigningInterrupt::new();
    let threads = fx.rt.start(interrupt.clone(), || ReferenceVerifier).unwrap();
    assert!(fx.rt.dispatch_wakeup.is_attached() && fx.rt.send_wakeup.is_attached());
    sign(&fx, TO_PEER);
    let start = Instant::now();
    while sends(&fx).is_empty() {
        assert!(start.elapsed() < Duration::from_secs(60), "no share went out");
        thread::sleep(MS(1));
    }
    interrupt.trigger();
    threads.join();
    assert_eq!(aborts(&fx), 0);
}
