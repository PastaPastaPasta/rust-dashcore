//! Core's `NetSigning` share threads around [`SigSharesRuntime`]: `sigsh-maint`,
//! `sigsh-dispat` and the `sigsh-work` pool.

use std::io;
use std::num::NonZero;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use dash_llmq::sigenv::{QuorumLookup, RecSigReads, ShareRecovery, ShareVerifier, SigSharesNet};
use dash_llmq::signing::api::{RecoveredSigIntake, SigningFault};
use dash_llmq::sigshares::ticks::{CLEANING_SLEEP_MS, DISPATCHER_SLEEP_MS, worker_count};
use dashd_chainstate::chain::reply::no_wait_marked;

use super::facts::{SharesFacts, SharesOut};
use super::pool::{OnPanic, Pool, spawn};
use super::runtime::{SigSharesRuntime, Work};
use crate::signing::SigningInterrupt;
use crate::signing::wakeup::Wakeup;

// Core: v24.0.0 src/llmq/net_signing.cpp:332, :389
const MAINT_SLEEP: Duration = Duration::from_millis(CLEANING_SLEEP_MS.unsigned_abs());
const DISPATCH_SLEEP: Duration = Duration::from_millis(DISPATCHER_SLEEP_MS.unsigned_abs());
/// The dispatcher's wait while there is no work, which a wake-up ends.
const IDLE_WAIT: Duration = Duration::from_secs(1);

/// What the thread loops read of Core's `workInterrupt`.
pub(super) trait Pause {
    fn is_set(&self) -> bool;
    fn now(&self) -> Instant;
    /// Sleeps until `deadline`, a wake-up or the interrupt.
    fn wait_until(&self, deadline: Instant, wakeup: &Wakeup);
}

impl Pause for SigningInterrupt {
    fn is_set(&self) -> bool {
        SigningInterrupt::is_set(self)
    }

    fn now(&self) -> Instant {
        Instant::now()
    }

    fn wait_until(&self, deadline: Instant, wakeup: &Wakeup) {
        SigningInterrupt::wait_until(self, deadline, wakeup.pending());
    }
}

/// The running share threads, stopped by [`SigSharesThreads::join`] once the interrupt is set.
pub struct SigSharesThreads {
    interrupt: SigningInterrupt,
    maint: JoinHandle<()>,
    dispat: JoinHandle<()>,
    pool: Pool,
}

impl SigSharesThreads {
    /// Joins `sigsh-maint`, then `sigsh-dispat`, then drops the pool's queued tasks and joins
    /// its workers.
    pub fn join(self) {
        self.join_with(|_| {});
    }

    // Core: v24.0.0 src/llmq/net_signing.cpp:171-195 NetSigning::Stop
    pub(super) fn join_with(self, mut joined: impl FnMut(&'static str)) {
        assert!(self.interrupt.is_set(), "the share threads join after the interrupt");
        for (name, thread) in [("sigsh-maint", self.maint), ("sigsh-dispat", self.dispat)] {
            let _ = thread.join();
            joined(name);
        }
        self.pool.stop();
        joined("sigsh-work");
    }
}

impl<L, I, N, X, F, S> SigSharesRuntime<L, I, N, X, F, S>
where
    L: QuorumLookup,
    L::Quorum: Send + Sync,
    I: RecoveredSigIntake + RecSigReads<Error = SigningFault>,
    N: SigSharesNet,
    X: SharesOut,
    F: SharesFacts,
    S: ShareRecovery,
    Self: Send + Sync + 'static,
{
    /// Starts the `sigsh-work` pool, then `sigsh-maint`, then `sigsh-dispat`. Each verify task
    /// builds its own verifier with `verifier`, which must draw fresh weights from a strong RNG
    /// on every call. A panic on any share thread takes the abort path. On an `Err` no share
    /// thread is left running; a failed `sigsh-dispat` leaves the interrupt set.
    ///
    /// A runtime starts once: its wake-ups keep the first interrupt.
    // Core: v24.0.0 src/llmq/net_signing.cpp:159-169 NetSigning::Start
    pub fn start<V: ShareVerifier>(
        self: &Arc<Self>,
        interrupt: SigningInterrupt,
        verifier: impl Fn() -> V + Send + Sync + 'static,
    ) -> io::Result<SigSharesThreads> {
        self.dispatch_wakeup.attach(&interrupt);
        self.send_wakeup.attach(&interrupt);
        let rt = Arc::clone(self);
        let on_panic: OnPanic = Arc::new(move |name: &str| rt.panicked(name));
        let hw = thread::available_parallelism().map_or(0, NonZero::get);
        let pool = Pool::start(worker_count(hw), &on_panic)?;
        let (rt, pause) = (Arc::clone(self), interrupt.clone());
        let maint =
            match spawn("sigsh-maint".into(), on_panic.clone(), move || rt.maint_loop(&pause)) {
                Ok(maint) => maint,
                Err(e) => {
                    pool.stop();
                    return Err(e);
                }
            };
        let (rt, pause, queue) = (Arc::clone(self), interrupt.clone(), pool.queue());
        let verifier = Arc::new(verifier);
        let dispat = spawn("sigsh-dispat".into(), on_panic, move || {
            rt.dispatch_loop(&pause, |work| {
                let (rt, verifier) = (Arc::clone(&rt), Arc::clone(&verifier));
                queue.push(Box::new(move || match work {
                    Work::Sign(w) => rt.sign_task(w),
                    Work::Recover(w) => rt.recover_task(w),
                    Work::Verify(batch, _in_flight) => rt.verify_task(&batch, &verifier()),
                }));
            });
        });
        match dispat {
            Ok(dispat) => Ok(SigSharesThreads {
                interrupt,
                maint,
                dispat,
                pool,
            }),
            Err(e) => {
                interrupt.trigger();
                let _ = maint.join();
                pool.stop();
                Err(e)
            }
        }
    }

    /// A wake-up sends our own shares at once. Everything else keeps its 100 ms.
    // Core: v24.1.0-rc.3 src/llmq/net_signing.cpp:333-355 NetSigning::WorkThreadCleaning
    pub(super) fn maint_loop(&self, interrupt: &impl Pause) {
        debug_assert!(!no_wait_marked(), "sigsh-maint runs unmarked");
        let mut next_pass = interrupt.now();
        while !interrupt.is_set() {
            self.send_wakeup.clear();
            if interrupt.now() < next_pass {
                self.own_shares_pass();
            } else {
                self.maint_pass();
                next_pass = interrupt.now() + MAINT_SLEEP;
            }
            interrupt.wait_until(next_pass, &self.send_wakeup);
        }
    }

    /// A wake-up starts the queued signs at once. Incoming shares are collected in steps of 10 ms,
    /// which go on through a wait without work.
    // Core: v24.1.0-rc.3 src/llmq/net_signing.cpp:357-430 NetSigning::WorkThreadDispatcher
    pub(super) fn dispatch_loop(
        &self,
        interrupt: &impl Pause,
        mut spawn: impl FnMut(Work<L::Quorum>),
    ) {
        debug_assert!(!no_wait_marked(), "sigsh-dispat runs unmarked");
        let mut next_collect = interrupt.now();
        while !interrupt.is_set() {
            self.dispatch_wakeup.clear();
            let collect = interrupt.now() >= next_collect;
            self.dispatcher_pass(collect, || interrupt.is_set(), &mut spawn);
            if collect {
                next_collect = interrupt.now() + DISPATCH_SLEEP;
            }
            if self.dispatcher_idles() {
                interrupt.wait_until(interrupt.now() + IDLE_WAIT, &self.dispatch_wakeup);
                next_collect = next_step(next_collect, interrupt.now());
            } else {
                interrupt.wait_until(next_collect, &self.dispatch_wakeup);
            }
        }
    }
}

/// The first of the times `step`, `step` + 10 ms, … that is not before `now`.
fn next_step(step: Instant, now: Instant) -> Instant {
    let late = now.saturating_duration_since(step).as_nanos();
    let steps = late.div_ceil(DISPATCH_SLEEP.as_nanos());
    step + DISPATCH_SLEEP * u32::try_from(steps).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steps_stay_10_ms_apart() {
        let start = Instant::now();
        let us = Duration::from_micros;
        for (now, next) in
            [(0, 0), (1, 10_000), (9_999, 10_000), (10_000, 10_000), (1_000_001, 1_010_000)]
        {
            assert_eq!(next_step(start, start + us(now)), start + us(next), "{now} us");
        }
        assert_eq!(next_step(start + us(5), start), start + us(5));
    }
}
