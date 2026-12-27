//! Core's `CThreadInterrupt` for the signing threads.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// A shared interrupt flag; clones share one state.
#[derive(Clone, Debug, Default)]
pub struct SigningInterrupt(Arc<(Mutex<bool>, Condvar)>);

impl SigningInterrupt {
    pub fn new() -> Self {
        Self::default()
    }

    // Core: v24.0.2 src/util/threadinterrupt.cpp:21-28 CThreadInterrupt::operator()
    pub fn trigger(&self) {
        let (flag, cond) = &*self.0;
        *flag.lock().unwrap_or_else(PoisonError::into_inner) = true;
        cond.notify_all();
    }

    // Core: v24.0.2 src/util/threadinterrupt.cpp:11-14 CThreadInterrupt::operator bool
    pub fn is_set(&self) -> bool {
        *self.0.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Sleeps for `d` unless triggered first; false when interrupted.
    // Core: v24.0.2 src/util/threadinterrupt.cpp:30-34 CThreadInterrupt::sleep_for
    pub fn sleep_for(&self, d: Duration) -> bool {
        let (flag, cond) = &*self.0;
        let set = flag.lock().unwrap_or_else(PoisonError::into_inner);
        let (set, _) =
            cond.wait_timeout_while(set, d, |set| !*set).unwrap_or_else(PoisonError::into_inner);
        !*set
    }

    /// Sleeps until `deadline`, unless triggered or `woken` first; false when interrupted.
    // Core: v24.1.0-rc.3 src/util/threadinterrupt.h WorkWakeup::WaitUntil
    pub(crate) fn wait_until(&self, deadline: Instant, woken: &AtomicBool) -> bool {
        let (flag, cond) = &*self.0;
        let set = flag.lock().unwrap_or_else(PoisonError::into_inner);
        let left = deadline.saturating_duration_since(Instant::now());
        let (set, _) = cond
            .wait_timeout_while(set, left, |set| !*set && !woken.load(Ordering::Acquire))
            .unwrap_or_else(PoisonError::into_inner);
        !*set
    }

    /// Sets `woken` and wakes the thread that waits for it in [`Self::wait_until`].
    pub(crate) fn wake(&self, woken: &AtomicBool) {
        let (flag, cond) = &*self.0;
        let _set = flag.lock().unwrap_or_else(PoisonError::into_inner);
        woken.store(true, Ordering::Release);
        cond.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use std::thread;
    use std::time::Instant;

    use super::*;

    #[test]
    fn trigger_wakes_a_sleeper() {
        let interrupt = SigningInterrupt::new();
        assert!(interrupt.sleep_for(Duration::from_millis(1)));
        let sleeper = interrupt.clone();
        let start = Instant::now();
        let handle = thread::spawn(move || sleeper.sleep_for(Duration::from_secs(600)));
        interrupt.trigger();
        assert!(!handle.join().unwrap());
        assert!(start.elapsed() < Duration::from_secs(300));
        assert!(!interrupt.sleep_for(Duration::from_secs(600)));
    }

    #[test]
    fn a_wake_up_ends_the_wait_that_asked_for_it() {
        let long = Duration::from_secs(600);
        let interrupt = SigningInterrupt::new();
        let woken = Arc::new([AtomicBool::new(false), AtomicBool::new(false)]);
        assert!(interrupt.wait_until(Instant::now(), &woken[0]), "the deadline has passed");
        let start = Instant::now();
        let waits = [0, 1].map(|i| {
            let (interrupt, woken) = (interrupt.clone(), woken.clone());
            thread::spawn(move || interrupt.wait_until(Instant::now() + long, &woken[i]))
        });
        interrupt.wake(&woken[0]);
        let [first, second] = waits;
        assert!(first.join().unwrap());
        assert!(!woken[1].load(Ordering::SeqCst) && !second.is_finished());
        interrupt.trigger();
        assert!(!second.join().unwrap());
        assert!(!interrupt.wait_until(Instant::now() + long, &woken[0]), "triggered");
        assert!(start.elapsed() < Duration::from_secs(300));
    }

    #[test]
    fn clones_share_the_state() {
        let a = SigningInterrupt::new();
        let b = a.clone();
        assert!(!a.is_set() && !b.is_set());
        b.trigger();
        assert!(a.is_set());
    }
}
