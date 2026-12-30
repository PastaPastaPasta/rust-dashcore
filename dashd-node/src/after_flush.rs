//! A task that runs a while after each flush of the chain state.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use dash_consensus::BlockId;
use dash_primitives::BlockHash;
use dashd_chainstate::chain::ValidationInterface;

use crate::scheduler::Scheduler;

/// Time for the indexes to write what they kept for the flushed blocks, each in one batch.
pub(crate) const DELAY: Duration = Duration::from_secs(10);

/// Posts `task` for [`DELAY`] after each flush outside initial block download.
pub(crate) struct AfterFlush {
    scheduler: Scheduler,
    task: fn(),
    ibd: AtomicBool,
}

impl AfterFlush {
    pub(crate) fn new(scheduler: Scheduler, task: fn()) -> Self {
        AfterFlush {
            scheduler,
            task,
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
            self.scheduler.schedule_from_now(self.task, DELAY);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;
    use std::time::Instant;

    use super::*;

    #[test]
    fn a_task_follows_each_flush_outside_ibd() {
        static RUNS: AtomicUsize = AtomicUsize::new(0);
        let scheduler = Scheduler::new();
        let listener =
            AfterFlush::new(scheduler.clone(), || _ = RUNS.fetch_add(1, Ordering::SeqCst));
        let before = Instant::now();
        listener.chain_state_flushed(&[]);
        let (posted, due) = scheduler.queue_info();
        assert_eq!(posted, 1, "before the first new tip");
        assert!(due.unwrap().0 >= before + DELAY);

        listener.updated_block_tip(BlockId(1), None, true);
        listener.chain_state_flushed(&[]);
        assert_eq!(scheduler.queue_info().0, 1, "nothing in IBD");
        listener.updated_block_tip(BlockId(2), None, false);
        listener.chain_state_flushed(&[]);
        assert_eq!(scheduler.queue_info().0, 2);

        scheduler.start().unwrap();
        while !scheduler.are_threads_servicing_queue() {
            std::thread::yield_now();
        }
        scheduler.mock_forward(DELAY);
        scheduler.sync();
        assert_eq!(RUNS.load(Ordering::SeqCst), 2);
        scheduler.stop();
    }
}
