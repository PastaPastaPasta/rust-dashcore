//! Core's `NetGovernance::Schedule`: the periodic governance jobs, registered on the node
//! scheduler only while governance is valid. They are paced by the scheduler's steady time,
//! which `mockscheduler` advances and `setmocktime` does not; inside a job, governance reads
//! its own mockable clock.

use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use dash_governance::GovParams;
use dash_governance::manager::Effects;

use crate::exec::GovExec;
use crate::net::{NetGovernance, Shared};

/// The maintenance job's period.
// Core: governance/net_governance.cpp v24.0.2:67
pub const MAINTENANCE_INTERVAL: Duration = Duration::from_secs(5 * 60);

/// Core's `CScheduler::scheduleEvery`, which dashd-node's scheduler implements (S5).
pub trait GovScheduler {
    /// Runs `job` every `every` of steady time, the first time after one `every`.
    fn schedule_every(&self, job: Box<dyn Fn() + Send + Sync>, every: Duration);

    /// Core's `CScheduler::schedule` at the present time: the job runs after every one that was
    /// due before. The answer does not keep the scheduler alive.
    fn poster(&self) -> Poster;
}

/// [`GovScheduler::poster`]'s answer.
pub type Poster = Box<dyn Fn(Box<dyn FnOnce() + Send>) + Send + Sync>;

/// `nCachedBlockHeight` as Core's scheduler thread sees it. That one thread runs the queued
/// `UpdatedBlockTip` and the timers in the order they fell due, so a timer that is late still
/// sees the height from before a block that came after its time. Here V does the tip's work and
/// posts its height to the scheduler, which keeps the same order.
// Core: scheduler.cpp v24.0.7:30-75; validationinterface.cpp v24.0.7:193-205;
// governance/governance.cpp v24.0.7:1241
pub(crate) struct TimerHeight {
    height: Arc<AtomicI32>,
    poster: OnceLock<Poster>,
}

impl TimerHeight {
    pub(crate) fn new(height: i32) -> Self {
        Self {
            height: Arc::new(AtomicI32::new(height)),
            poster: OnceLock::new(),
        }
    }

    pub(crate) fn get(&self) -> i32 {
        self.height.load(Ordering::SeqCst)
    }

    /// The tip's work at `height` begins; the caller holds the governance lock until its end.
    pub(crate) fn moved(&self, height: i32) {
        match self.poster.get() {
            Some(post) => {
                let seen = Arc::clone(&self.height);
                post(Box::new(move || seen.store(height, Ordering::SeqCst)));
            }
            None => self.height.store(height, Ordering::SeqCst),
        }
    }
}

/// The relay flush's period: 1 s on a chain with mockable time, 5 s elsewhere.
// Core: governance/net_governance.cpp v24.0.2:76-77
pub fn relay_interval(params: &GovParams) -> Duration {
    Duration::from_secs(if params.chain().policy.is_mockable_chain {
        1
    } else {
        5
    })
}

/// The two jobs' bodies.
pub(crate) struct Jobs<E> {
    shared: Arc<Shared<E>>,
}

impl<E: GovExec + 'static> Jobs<E> {
    /// Posts the clean.
    // Core: governance/net_governance.cpp v24.1.0-rc.3:44-52
    pub(crate) fn maintenance(&self) {
        let s = &*self.shared;
        if !s.sync.is_synced() {
            return;
        }
        let (height, leftover) = {
            let mut m = s.handle.lock();
            let relay = m.take_relay_queue();
            let leftover = Effects {
                relay_objects: relay.objects,
                relay_votes: relay.votes,
                meta: m.take_meta(),
                ..Effects::default()
            };
            (s.handle.timer_height().get(), leftover)
        };
        s.apply(leftover);
        // Posted, not waited for: its effects go to the effects worker.
        drop(s.handle.clean(height));
    }

    /// Announces what `RelayObject` and `RelayVote` queued.
    // Core: governance/net_governance.cpp v24.0.2:69-75
    pub(crate) fn flush_relay(&self) {
        for inv in self.shared.relay.take() {
            self.shared.peers.relay_inv(&inv);
        }
    }
}

impl<E: GovExec + 'static> NetGovernance<E> {
    /// Registers the jobs on `scheduler`, unless governance is invalid.
    // Core: governance/net_governance.cpp v24.0.2:39-78
    pub fn schedule(&self, scheduler: &dyn GovScheduler) {
        if let Some(jobs) = self.jobs() {
            let jobs = Arc::new(jobs);
            let handle = &jobs.shared.handle;
            let first = handle.timer_height().poster.set(scheduler.poster()).is_ok();
            debug_assert!(first, "the jobs are scheduled once");
            let relay = relay_interval(handle.params());
            let maintenance = Arc::clone(&jobs);
            scheduler
                .schedule_every(Box::new(move || maintenance.maintenance()), MAINTENANCE_INTERVAL);
            scheduler.schedule_every(Box::new(move || jobs.flush_relay()), relay);
        }
    }

    pub(crate) fn jobs(&self) -> Option<Jobs<E>> {
        self.shared().sync.is_valid().then(|| Jobs {
            shared: Arc::clone(self.shared()),
        })
    }
}

#[cfg(test)]
mod tests;
