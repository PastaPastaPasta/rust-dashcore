//! Core's `WorkWakeup`: work for a signing thread that shouldn't wait for its interval.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use super::SigningInterrupt;

/// The thread clears it before it looks for work, and a producer sets it after it has queued
/// work, so no wake-up is lost.
// Core: v24.1.0-rc.3 src/util/threadinterrupt.h WorkWakeup
#[derive(Default)]
pub(crate) struct Wakeup {
    pending: AtomicBool,
    interrupt: OnceLock<SigningInterrupt>,
}

impl Wakeup {
    /// Names the interrupt that the woken thread sleeps on. Until then a wake-up is only kept.
    pub(crate) fn attach(&self, interrupt: &SigningInterrupt) {
        let _ = self.interrupt.set(interrupt.clone());
    }

    pub(crate) fn notify(&self) {
        match self.interrupt.get() {
            Some(interrupt) => interrupt.wake(&self.pending),
            None => self.pending.store(true, Ordering::Release),
        }
    }

    pub(crate) fn clear(&self) {
        self.pending.swap(false, Ordering::AcqRel);
    }

    pub(crate) fn pending(&self) -> &AtomicBool {
        &self.pending
    }

    #[cfg(test)]
    pub(crate) fn is_attached(&self) -> bool {
        self.interrupt.get().is_some()
    }
}
