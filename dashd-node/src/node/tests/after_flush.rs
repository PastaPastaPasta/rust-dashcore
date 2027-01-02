//! The task a caller of [`Node`] runs after each flush.

use dashd_chainstate::chain::Blocking;
use dashd_chainstate::flush::FlushStateMode;

use super::txindex::started;
use super::*;
use crate::after_flush::PERIOD;

/// The last task given runs after a flush, and its listener goes with the node.
#[test]
fn a_task_follows_a_flush_until_shutdown() {
    static RUNS: AtomicUsize = AtomicUsize::new(0);
    let dir = tempfile::tempdir().unwrap();
    let mut node = started(dir.path(), &[]);
    let signals = node.steps.chain().expect("step 7").signals().clone();
    // The genesis block's tip came in initial block download, after which nothing runs.
    signals.sync(&mut Blocking).expect("the start's signals ran");
    let listeners = signals.listener_count();
    node.after_each_flush(|| panic!("replaced"));
    node.after_each_flush(|| _ = RUNS.fetch_add(1, Ordering::SeqCst));
    assert_eq!(signals.listener_count(), listeners + 1);

    let handle = node.steps.chain().expect("step 7").handle().clone();
    handle.flush(FlushStateMode::Always).recv().expect("V runs");
    let scheduler = node.scheduler.clone().expect("step 4");
    let deadline = Instant::now() + Duration::from_secs(60);
    while RUNS.load(Ordering::SeqCst) == 0 {
        assert!(Instant::now() < deadline, "no task ran");
        scheduler.mock_forward(PERIOD);
        std::thread::sleep(Duration::from_millis(20));
    }

    node.shutdown();
    assert_eq!(signals.listener_count(), 0);
}
