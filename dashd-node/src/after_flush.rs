//! A task that runs a while after a flush of the chain state.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use dash_consensus::BlockId;
use dash_primitives::BlockHash;
use dashd_chainstate::chain::ValidationInterface;

use crate::scheduler::Scheduler;

/// Time for the indexes to write what they kept for the flushed blocks, each in one batch.
pub(crate) const PERIOD: Duration = Duration::from_secs(10);

/// Runs a task one to two [`PERIOD`]s after each flush outside initial block download, once for
/// the flushes of the same period.
pub(crate) struct AfterFlush {
    flushed: Arc<AtomicBool>,
    /// As the last new tip said, and false before the first.
    ibd: AtomicBool,
}

impl AfterFlush {
    pub(crate) fn new(scheduler: &Scheduler, task: fn()) -> Self {
        let flushed = Arc::new(AtomicBool::new(false));
        let (new, due) = (Arc::clone(&flushed), AtomicBool::new(false));
        scheduler.schedule_every(
            move || {
                if due.swap(new.swap(false, Ordering::Relaxed), Ordering::Relaxed) {
                    task();
                }
            },
            PERIOD,
        );
        AfterFlush {
            flushed,
            ibd: AtomicBool::new(false),
        }
    }
}

impl ValidationInterface for AfterFlush {
    fn updated_block_tip(&self, _: BlockId, _: Option<BlockId>, ibd: bool) {
        self.ibd.store(ibd, Ordering::Relaxed);
    }

    fn chain_state_flushed(&self, _: &[BlockHash]) {
        if !self.ibd.load(Ordering::Relaxed) {
            self.flushed.store(true, Ordering::Relaxed);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use super::*;

    #[test]
    fn a_task_follows_the_flushes_of_a_period_outside_ibd() {
        static RUNS: AtomicUsize = AtomicUsize::new(0);
        let scheduler = Scheduler::new();
        let listener = AfterFlush::new(&scheduler, || _ = RUNS.fetch_add(1, Ordering::SeqCst));
        scheduler.start().unwrap();
        while !scheduler.are_threads_servicing_queue() {
            std::thread::yield_now();
        }
        let runs_after_a_period = || {
            scheduler.mock_forward(PERIOD);
            scheduler.sync();
            RUNS.load(Ordering::SeqCst)
        };

        listener.chain_state_flushed(&[]);
        listener.chain_state_flushed(&[]);
        assert_eq!(runs_after_a_period(), 0, "less than a period after the flush");
        listener.chain_state_flushed(&[]);
        assert_eq!(runs_after_a_period(), 1, "once for two flushes");
        assert_eq!(runs_after_a_period(), 2, "for the third");
        assert_eq!(runs_after_a_period(), 2);

        listener.updated_block_tip(BlockId(1), None, true);
        listener.chain_state_flushed(&[]);
        assert_eq!((runs_after_a_period(), runs_after_a_period()), (2, 2), "in IBD");
        listener.updated_block_tip(BlockId(2), None, false);
        listener.chain_state_flushed(&[]);
        assert_eq!((runs_after_a_period(), runs_after_a_period()), (2, 3));
        scheduler.stop();
    }
}
