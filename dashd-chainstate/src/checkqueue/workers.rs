//! The check queue's worker threads. They sleep between checks, and an add wakes only as many as
//! it has work for. (A rayon pool's threads look for work 33 times, with a `sched_yield` each,
//! before they sleep: BL-1503.)
//!
//! A [`Desk`] lends its workers to one [`Desk::scope`] at a time. The scope's job may borrow from
//! the caller: the scope ends only when no worker runs the job and none can start it any more.

use std::any::Any;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
#[cfg(not(loom))]
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};

#[cfg(loom)]
use loom::sync::{Condvar, Mutex, MutexGuard};

use crate::chain::{NodeJoinHandle, spawn_unmarked_thread};

/// What a scope's workers run.
type Job<'a> = dyn Fn() + Sync + 'a;

/// Where the workers wait for a scope's job.
pub(super) struct Desk {
    state: Mutex<State>,
    /// The workers wait here for a start or the stop.
    wanted: Condvar,
    /// A scope's end waits here for the workers that still run its job.
    left: Condvar,
}

#[derive(Default)]
struct State {
    /// The open scope's job. `'static` only here: see [`Desk::scope`].
    job: Option<&'static Job<'static>>,
    /// Starts asked for that no worker has taken yet.
    starts: usize,
    /// Workers that run the job.
    running: usize,
    /// The scope's first panic in a worker.
    panic: Option<Box<dyn Any + Send>>,
    stop: bool,
}

impl Desk {
    pub(super) fn new() -> Self {
        Self {
            state: Mutex::new(State::default()),
            wanted: Condvar::new(),
            left: Condvar::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        let guard = self.state.lock();
        // No panic leaves the state half changed.
        #[cfg(not(loom))]
        let guard = guard.unwrap_or_else(PoisonError::into_inner);
        #[cfg(loom)]
        let guard = guard.unwrap();
        guard
    }

    fn wait<'g>(condvar: &Condvar, guard: MutexGuard<'g, State>) -> MutexGuard<'g, State> {
        let guard = condvar.wait(guard);
        #[cfg(not(loom))]
        let guard = guard.unwrap_or_else(PoisonError::into_inner);
        #[cfg(loom)]
        let guard = guard.unwrap();
        guard
    }

    /// A worker thread's life: runs the open scope's job once per start, until [`Self::stop`].
    pub(super) fn work(&self) {
        let mut state = self.lock();
        while !state.stop {
            let Some(job) = state.job.filter(|_| state.starts > 0) else {
                state = Self::wait(&self.wanted, state);
                continue;
            };
            state.starts -= 1;
            state.running += 1;
            drop(state);
            let result = catch_unwind(AssertUnwindSafe(job));
            state = self.lock();
            state.running -= 1;
            // Without the job, the scope's end waits.
            if state.job.is_none() && state.running == 0 {
                self.left.notify_one();
            }
            if let Err(panic) = result {
                state.panic.get_or_insert(panic);
            }
        }
    }

    /// Ends every worker's [`Self::work`].
    pub(super) fn stop(&self) {
        self.lock().stop = true;
        self.wanted.notify_all();
    }

    /// Runs `f`, which starts `job` on the workers through the [`Scope`]. Returns once no worker
    /// runs it; a start that no worker has taken by the end of `f` is dropped.
    ///
    /// One scope at a time: the caller sees to it.
    ///
    /// # Panics
    ///
    /// When `f` or `job` panics, once every worker has left the job.
    pub(super) fn scope<R>(&self, job: &Job<'_>, f: impl FnOnce(&Scope<'_>) -> R) -> R {
        // SAFETY: only the lifetime changes. The workers reach the job through `state.job` alone,
        // and copy it out under the lock that also counts them in `running`. `End` takes it out of
        // `state.job` under the same lock and waits until `running` is 0. It does so before this
        // function returns or unwinds, and so before anything the job borrows can go away.
        #[expect(unsafe_code)]
        let job = unsafe { std::mem::transmute::<&Job<'_>, &'static Job<'static>>(job) };
        // Left by a scope whose `f` panicked too.
        let old_panic = self.lock().panic.take();
        drop(old_panic);
        {
            let mut state = self.lock();
            assert!(state.job.is_none(), "one scope at a time");
            state.job = Some(job);
        }
        let end = End(self);
        let r = f(&Scope(self));
        drop(end);
        let panic = self.lock().panic.take();
        if let Some(panic) = panic {
            resume_unwind(panic);
        }
        r
    }
}

/// Starts the job of an open [`Desk::scope`].
pub(super) struct Scope<'a>(&'a Desk);

impl Scope<'_> {
    /// Has `n` more workers run the job.
    pub(super) fn start(&self, n: usize) {
        if n == 0 {
            return;
        }
        self.0.lock().starts += n;
        for _ in 0..n {
            self.0.wanted.notify_one();
        }
    }
}

/// The end of a [`Desk::scope`], also when it unwinds.
struct End<'a>(&'a Desk);

impl Drop for End<'_> {
    fn drop(&mut self) {
        let mut state = self.0.lock();
        state.job = None;
        state.starts = 0;
        while state.running > 0 {
            state = Desk::wait(&self.0.left, state);
        }
    }
}

/// The worker threads of a [`super::CheckQueue`], which end when this is dropped.
pub(super) struct Workers {
    desk: std::sync::Arc<Desk>,
    threads: Vec<NodeJoinHandle<()>>,
}

impl Workers {
    /// Starts `n` threads named `d-scriptch.<n>` from 0.
    pub(super) fn start(n: usize) -> std::io::Result<Self> {
        let mut workers = Self {
            desk: std::sync::Arc::new(Desk::new()),
            threads: Vec::with_capacity(n),
        };
        for i in 0..n {
            let desk = std::sync::Arc::clone(&workers.desk);
            let thread = spawn_unmarked_thread(&format!("d-scriptch.{i}"), move || desk.work())?;
            workers.threads.push(thread);
        }
        Ok(workers)
    }

    pub(super) fn len(&self) -> usize {
        self.threads.len()
    }

    pub(super) fn desk(&self) -> &Desk {
        &self.desk
    }
}

impl std::fmt::Debug for Workers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Workers").field(&self.len()).finish()
    }
}

impl Drop for Workers {
    fn drop(&mut self) {
        self.desk.stop();
        for thread in self.threads.drain(..) {
            // A worker returns, as `work` catches the job's panics. A marked task doesn't wait for
            // it (LO-9).
            let _ = thread.join();
        }
    }
}
