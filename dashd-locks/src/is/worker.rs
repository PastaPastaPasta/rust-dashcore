//! `NetInstantSend`'s worker (`isman`, PLAN-LK1b §6 S3): each tick verifies at most 64 received
//! locks, resolves the block conflicts that waited for a notification, and hands the signer the
//! transactions to retry unless an earlier list still waits, and the loop sleeps at most 100 ms
//! after a tick that left no work.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use parking_lot::{Condvar, Mutex};
use rand_core::CryptoRng;

use super::batch::IsPassView;
use super::manager::{IsManager, PendingState};
use super::net::{IsNetError, NetInstantSend};

/// The worker's idle sleep. Core: `instantsend/net_instantsend.cpp:37`.
pub const WORK_THREAD_SLEEP_INTERVAL: Duration = Duration::from_millis(100);

/// The least time between two ticks, so that locks which arrive together share a batch. Core has
/// no such tick: a lock waits there for the next 100 ms.
const BATCH_GAP: Duration = Duration::from_millis(10);

/// Core's `CThreadInterrupt` as the worker reads it.
pub trait WorkInterrupt: Send + Sync {
    /// `!workInterrupt`'s negation: the worker was asked to stop.
    fn interrupted(&self) -> bool;

    /// `sleep_for(d)`: waits `d` or until interrupted; false when interrupted.
    fn sleep_for(&self, d: Duration) -> bool;

    /// As [`Self::sleep_for`], but ends early when a lock was queued since the last call.
    fn sleep_until_work(&self, d: Duration) -> bool {
        self.sleep_for(d)
    }
}

/// Core's `CThreadInterrupt` (`util/threadinterrupt.cpp`): a flag and a condition variable.
#[derive(Debug, Default)]
pub struct ThreadInterrupt {
    flag: Mutex<bool>,
    /// A lock was queued. Set and read with `flag` locked.
    work: AtomicBool,
    cond: Condvar,
}

impl ThreadInterrupt {
    pub fn new() -> Self {
        Self::default()
    }

    /// `operator()()`: interrupt every sleeper and every later sleep.
    pub fn interrupt(&self) {
        *self.flag.lock() = true;
        self.cond.notify_all();
    }

    /// Ends the worker's [`WorkInterrupt::sleep_until_work`], or its next one.
    pub fn work_queued(&self) {
        let _flag = self.flag.lock();
        self.work.store(true, Ordering::Relaxed);
        self.cond.notify_all();
    }

    /// `reset()`.
    pub fn reset(&self) {
        *self.flag.lock() = false;
    }
}

impl WorkInterrupt for ThreadInterrupt {
    fn interrupted(&self) -> bool {
        *self.flag.lock()
    }

    fn sleep_for(&self, d: Duration) -> bool {
        let mut flag = self.flag.lock();
        if !*flag {
            let _ = self.cond.wait_while_for(&mut flag, |interrupted| !*interrupted, d);
        }
        !*flag
    }

    fn sleep_until_work(&self, d: Duration) -> bool {
        let mut flag = self.flag.lock();
        let idle = |interrupted: &mut bool| !*interrupted && !self.work.load(Ordering::Relaxed);
        let _ = self.cond.wait_while_for(&mut flag, idle, d);
        self.work.store(false, Ordering::Relaxed);
        !*flag
    }
}

/// Ends the time in which the fetched locks are found by hash, on every way out of the pass.
struct InHand<'a>(&'a IsManager);

impl Drop for InHand<'_> {
    fn drop(&mut self) {
        self.0.done_with_all();
    }
}

impl NetInstantSend {
    /// One pass of `WorkThreadMain`'s loop body: nothing while InstantSend is disabled; else
    /// fetch at most 64 received locks and verify them ([`Self::process_pending_is_locks`]),
    /// resolve the block conflicts that waited for a notification, then, with a signer, hand it
    /// the transactions to retry. Returns whether locks were left queued.
    ///
    /// Core calls `ProcessPendingRetryLockTxs` with an empty list too, where it does nothing
    /// (`instantsend/signing.cpp:150-187`); the empty list is not handed on. While an earlier
    /// list still waits for the signer, the transactions stay with the manager for a later tick.
    ///
    /// # Errors
    ///
    /// As [`Self::process_pending_is_locks`]; the fetched locks are dropped.
    // Core: instantsend/net_instantsend.cpp:428-439
    pub fn worker_tick<Q: IsPassView>(
        &self,
        views: &Q,
        rng: &mut impl CryptoRng,
    ) -> Result<bool, IsNetError<Q::Error>> {
        if !self.manager.is_instant_send_enabled() {
            return Ok(false);
        }
        let in_hand = InHand(&self.manager);
        let PendingState {
            pending_work,
            pending_is,
        } = self.manager.fetch_pending_locks();
        if !pending_is.is_empty() {
            self.process_pending_is_locks(views, pending_is, rng)?;
        }
        drop(in_hand);
        self.processor.resolve_deferred_block_conflicts().map_err(IsNetError::Store)?;
        if let Some(signer) = self.signer.as_ref().filter(|signer| signer.takes_retry()) {
            let txs = self.manager.prepare_tx_to_retry();
            if !txs.is_empty() {
                signer.retry(txs);
            }
        }
        Ok(pending_work)
    }

    /// `WorkThreadMain`: ticks until `interrupt`, sleeping 10 ms and then until a lock is
    /// queued, [`WORK_THREAD_SLEEP_INTERVAL`] at most in all, after a tick that left no work, and
    /// not after one that did.
    ///
    /// # Errors
    ///
    /// A tick's error, which ends the loop; the caller stops the node.
    // Core: instantsend/net_instantsend.cpp:425-445
    pub fn work_thread_main<Q: IsPassView>(
        &self,
        views: &Q,
        interrupt: &dyn WorkInterrupt,
        rng: &mut impl CryptoRng,
    ) -> Result<(), IsNetError<Q::Error>> {
        while !interrupt.interrupted() {
            let more_work = self.worker_tick(views, &mut *rng)?;
            let slept = more_work
                || interrupt.sleep_for(BATCH_GAP)
                    && interrupt.sleep_until_work(WORK_THREAD_SLEEP_INTERVAL - BATCH_GAP);
            if !slept {
                return Ok(());
            }
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "worker_tests.rs"]
mod tests;
