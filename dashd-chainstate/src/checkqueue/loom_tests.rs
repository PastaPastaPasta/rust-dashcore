//! The check queue's loom model (CS6): [`Shared`] with loom's lock and atomics, two helpers
//! started as `add` asks, and the master adding then draining as `CheckQueue::control` does. In
//! every interleaving the verdict is the AND of the checks, no check runs twice, every check
//! runs when all pass, and no helper is left counted as active.
//!
//! And [`Desk`]: in every interleaving of two workers with a scope that starts them, no worker runs
//! the job after the scope has returned, each start runs it at most once, and a stop ends both.

use loom::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use loom::sync::{Arc, Condvar, Mutex};
use loom::thread;

use super::workers::Desk;
use super::{Check, Shared};

struct Flag {
    ok: bool,
    bit: usize,
    ran: Arc<AtomicUsize>,
}

impl Check for Flag {
    fn check(self) -> bool {
        let before = self.ran.fetch_or(1 << self.bit, Ordering::Relaxed);
        assert_eq!(before & (1 << self.bit), 0, "check {} ran twice", self.bit);
        self.ok
    }
}

fn model(oks: &'static [&'static [bool]]) {
    let mut builder = loom::model::Builder::new();
    builder.preemption_bound = Some(3);
    builder.check(move || {
        let ran = Arc::new(AtomicUsize::new(0));
        let shared = Arc::new(Shared::new(2));
        let mut helpers = Vec::new();
        let mut bit = 0;
        for batch in oks {
            let checks: Vec<Flag> = batch
                .iter()
                .map(|&ok| {
                    bit += 1;
                    Flag {
                        ok,
                        bit: bit - 1,
                        ran: Arc::clone(&ran),
                    }
                })
                .collect();
            for _ in 0..shared.add(checks) {
                let shared = Arc::clone(&shared);
                helpers.push(thread::spawn(move || shared.drain(true)));
            }
        }
        shared.drain(false);
        for helper in helpers {
            helper.join().unwrap();
        }
        let all = oks.iter().flat_map(|b| b.iter()).all(|&ok| ok);
        assert_eq!(shared.all_ok(), all);
        if all {
            assert_eq!(ran.load(Ordering::Relaxed), (1 << bit) - 1);
        }
        assert_eq!(shared.lock().active, 0);
    });
}

/// Two adds, the second while helpers may be draining the first; one check fails.
#[test]
fn verdict_is_the_and_in_every_interleaving() {
    model(&[&[true, false], &[true]]);
    model(&[&[true, true], &[true]]);
}

/// The first scope waits for nothing, so it can end before, while and after a worker takes its
/// start. The second returns only when both its starts have run, so a lost one is a deadlock,
/// which loom reports, and one left from the first scope is a run too many.
#[test]
fn no_worker_runs_the_job_after_its_scope() {
    let mut builder = loom::model::Builder::new();
    builder.preemption_bound = Some(3);
    builder.check(|| {
        let desk = Arc::new(Desk::new());
        let workers: Vec<_> = (0..2)
            .map(|_| {
                let desk = Arc::clone(&desk);
                thread::spawn(move || desk.work())
            })
            .collect();
        // Not an assertion in the job: `work` catches its panics.
        let late = Arc::new(AtomicBool::new(false));
        for (starts, waits) in [(1, false), (2, true)] {
            let open = Arc::new(AtomicBool::new(true));
            let ran = Arc::new((Mutex::new(0), Condvar::new()));
            let job = {
                let (open, ran, late) = (Arc::clone(&open), Arc::clone(&ran), Arc::clone(&late));
                move || {
                    if !open.load(Ordering::Relaxed) {
                        late.store(true, Ordering::Relaxed);
                    }
                    *ran.0.lock().unwrap() += 1;
                    ran.1.notify_one();
                }
            };
            desk.scope(&job, |scope| {
                scope.start(starts);
                let mut n = ran.0.lock().unwrap();
                while waits && *n < starts {
                    n = ran.1.wait(n).unwrap();
                }
            });
            open.store(false, Ordering::Relaxed);
            assert!(*ran.0.lock().unwrap() <= starts);
        }
        desk.stop();
        for worker in workers {
            worker.join().unwrap();
        }
        assert!(!late.load(Ordering::Relaxed), "a worker ran the job after its scope");
    });
}
