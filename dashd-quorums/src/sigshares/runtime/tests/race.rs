//! A model of `dispatch_loop` against threads that queue work and stop it, in every order with up
//! to three switches of a running thread (loom). The waits here have no end of their own, so a lost
//! wake-up is a deadlock. The steps are copies: a change to the order in `dispatch_loop`,
//! `dispatcher_idles`, `locked`, `recover_task` or `SigningInterrupt` has to be made here too.

use loom::sync::atomic::{AtomicBool, Ordering};
use loom::sync::{Arc, Condvar, Mutex};
use loom::thread;

/// The locks and flags of `SigSharesRuntime`, `Wakeup` and `SigningInterrupt`.
struct Model {
    /// S, with the shares left and `dispatcher_idle`, which is only used under it.
    shares: Mutex<(usize, bool)>,
    stop: Mutex<bool>,
    cond: Condvar,
    pending: AtomicBool,
}

#[derive(Clone, Copy, PartialEq)]
enum Clear {
    BeforeTheLook,
    AfterTheLook,
}

impl Model {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            shares: Mutex::new((0, false)),
            stop: Mutex::new(false),
            cond: Condvar::new(),
            pending: AtomicBool::new(false),
        })
    }

    /// `locked` and `recover_task`: `ends_idle_wait` under S, then `Wakeup::notify`.
    fn queue(&self) {
        let wake = {
            let mut shares = self.shares.lock().unwrap();
            shares.0 += 1;
            shares.1
        };
        if wake {
            let _stop = self.stop.lock().unwrap();
            self.pending.store(true, Ordering::Release);
            self.cond.notify_all();
        }
    }

    fn trigger(&self) {
        *self.stop.lock().unwrap() = true;
        self.cond.notify_all();
    }

    fn wait(&self) {
        let mut stop = self.stop.lock().unwrap();
        while !*stop && !self.pending.load(Ordering::Acquire) {
            stop = self.cond.wait(stop).unwrap();
        }
    }

    /// `sigsh-maint`, which waits on the same condition for a wake-up of its own.
    fn wait_for_the_stop(&self) {
        let mut stop = self.stop.lock().unwrap();
        while !*stop {
            stop = self.cond.wait(stop).unwrap();
        }
    }

    fn woken(&self) -> bool {
        let _stop = self.stop.lock().unwrap();
        self.pending.load(Ordering::Acquire)
    }

    /// The shares that one pass collected, and whether the dispatcher found no more work.
    fn pass(&self, collect: bool, clear: Clear) -> (usize, bool) {
        let clear_if = |now| {
            if clear == now {
                self.pending.swap(false, Ordering::AcqRel);
            }
        };
        clear_if(Clear::BeforeTheLook);
        let collected = if collect {
            std::mem::take(&mut self.shares.lock().unwrap().0)
        } else {
            0
        };
        let idle = {
            let mut shares = self.shares.lock().unwrap();
            shares.1 = shares.0 == 0;
            shares.1
        };
        clear_if(Clear::AfterTheLook);
        (collected, idle)
    }

    /// `dispatch_loop` until it is stopped or has collected `last` shares. A wait of 10 ms, which
    /// always ends, is left out. The pass after an idle wait collects if the last collection was
    /// at least 10 ms ago: `long_ago` says so for the first idle wait and for the later ones.
    fn dispatch(&self, last: usize, long_ago: [bool; 2]) -> usize {
        let (mut collected, mut idle, mut waits) = (0, false, 0);
        while collected < last && !*self.stop.lock().unwrap() {
            let pass = self.pass(!idle || long_ago[usize::from(waits > 1)], Clear::BeforeTheLook);
            collected += pass.0;
            idle = pass.1;
            if idle && collected < last {
                waits += 1;
                self.wait();
            }
        }
        collected
    }
}

fn check(run: impl Fn() + Send + Sync + 'static) {
    let mut orders = loom::model::Builder::new();
    orders.preemption_bound = Some(3);
    orders.check(run);
}

/// `run` with each `long_ago` of [`Model::dispatch`].
fn check_each(run: fn([bool; 2])) {
    for long_ago in [[false, false], [false, true], [true, false], [true, true]] {
        check(move || run(long_ago));
    }
}

fn producers(model: &Arc<Model>) -> [thread::JoinHandle<()>; 2] {
    [0, 1].map(|_| {
        let model = model.clone();
        thread::spawn(move || model.queue())
    })
}

#[test]
fn no_order_of_two_producers_loses_a_wake_up() {
    check_each(|long_ago| {
        let model = Model::new();
        let threads = producers(&model);
        assert_eq!(model.dispatch(2, long_ago), 2);
        for thread in threads {
            thread.join().unwrap();
        }
    });
}

#[test]
fn a_second_waiting_thread_does_not_take_the_wake_up() {
    check_each(|long_ago| {
        let model = Model::new();
        let [producer, maint] = [Model::queue, Model::wait_for_the_stop].map(|act: fn(&Model)| {
            let model = model.clone();
            thread::spawn(move || act(&model))
        });
        assert_eq!(model.dispatch(1, long_ago), 1);
        model.trigger();
        producer.join().unwrap();
        maint.join().unwrap();
    });
}

/// The dispatcher up to its first wait that no wake-up ends at once, and then the producers.
fn sleeps_with_work_left(clear: Clear) -> bool {
    let found = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let sleeps = found.clone();
    check(move || {
        let model = Model::new();
        let threads = producers(&model);
        while !(model.pass(true, clear).1 && !model.woken()) {}
        for thread in threads {
            thread.join().unwrap();
        }
        if model.shares.lock().unwrap().0 > 0 && !model.woken() {
            sleeps.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    });
    found.load(std::sync::atomic::Ordering::Relaxed)
}

#[test]
fn the_model_finds_a_wake_up_cleared_after_the_look() {
    assert!(!sleeps_with_work_left(Clear::BeforeTheLook));
    assert!(sleeps_with_work_left(Clear::AfterTheLook));
}

#[test]
fn a_stop_ends_the_loop_in_every_order() {
    check_each(|long_ago| {
        let model = Model::new();
        let [producer, stop] = [Model::queue, Model::trigger].map(|act: fn(&Model)| {
            let model = model.clone();
            thread::spawn(move || act(&model))
        });
        model.dispatch(usize::MAX, long_ago);
        producer.join().unwrap();
        stop.join().unwrap();
    });
}

#[test]
fn a_stop_ends_the_waits_of_both_threads() {
    check_each(|long_ago| {
        let model = Model::new();
        let threads = [Model::trigger, Model::wait_for_the_stop].map(|act: fn(&Model)| {
            let model = model.clone();
            thread::spawn(move || act(&model))
        });
        model.dispatch(usize::MAX, long_ago);
        for thread in threads {
            thread.join().unwrap();
        }
    });
}
