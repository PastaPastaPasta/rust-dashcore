//! The header task's explicit stop, through [`ChainMode::stop`].

use std::time::Duration;

use super::step::{bridged, mine, PEER};
use super::sub::{anchor, bound};
use super::*;
use crate::client::chain::task::is_stop;
use crate::client::chain_mode::{ChainMode, ChainRun};
use crate::error::SyncError;
use crate::storage::SpvStore;

struct Open {
    host: SpvChainHost,
    setup: ChainHostSetup,
    _dir: tempfile::TempDir,
}

async fn open(mn: bool) -> Open {
    let dir = tempfile::tempdir().unwrap();
    let store = SpvStore::open(dir.path()).unwrap();
    let setup = setup(mn, None);
    let host = SpvChainHost::open(store, setup.clone()).await.unwrap();
    Open {
        host,
        setup,
        _dir: dir,
    }
}

fn stopped(source: &tokio::sync::watch::Receiver<ChainSource>) -> bool {
    matches!(source.borrow().state, SourceState::Stopped)
}

/// The stop ends the header task while a [`HeaderHandle`] clone is alive, which then reads
/// the task stopped.
#[tokio::test(start_paused = true)]
async fn the_stop_ends_the_task_while_a_handle_clone_is_alive() {
    let o = open(false).await;
    let handle = o.host.handle();
    let source = o.host.source();
    let mode =
        ChainMode::Chain(ChainRun::new(o.host, None, Arc::clone(&o.setup.fail), Arc::default()));
    bound(mode.stop()).await.unwrap();
    assert!(stopped(&source));
    let out = handle.headers(PEER, bridged(&mine(anchor().hash, 1_000_000, 1, 1))).await;
    assert!(matches!(&out, Err(e) if is_stop(e)), "{out:?}");
    assert!(!o.setup.fail.is_tripped());
}

/// A task paused inside a batch does not stop within the bound: the stop fails with the typed
/// error and trips the fail-stop while the task still runs, and the task's batch still writes.
#[tokio::test(start_paused = true)]
async fn a_task_past_the_bound_fails_the_stop_and_trips_the_fail_stop() {
    let o = open(false).await;
    let handle = o.host.handle();
    let source = o.host.source();
    let hold = o.host.subs.task.hold_step();
    let batch = tokio::spawn({
        let handle = handle.clone();
        async move { handle.headers(PEER, bridged(&mine(anchor().hash, 1_000_000, 1, 1))).await }
    });
    bound(hold.reached.notified()).await;
    let mut run = ChainRun::new(o.host, None, Arc::clone(&o.setup.fail), Arc::default());
    run.stop_bound = Duration::from_millis(100);
    let out = bound(ChainMode::Chain(run).stop()).await;
    let limit = Duration::from_millis(100);
    assert!(
        matches!(&out, Err(SpvError::Sync(SyncError::HeaderTaskStopTimedOut { limit: l })) if *l == limit),
        "{out:?}"
    );
    assert!(o.setup.fail.is_tripped());
    assert!(!stopped(&source), "the task can still write");
    hold.release.notify_one();
    let reply = bound(batch).await.unwrap().unwrap();
    assert!(reply.inserted, "the paused batch completed after the stop failed");
    let mut source = source;
    bound(source.wait_for(|s| matches!(s.state, SourceState::Stopped))).await.unwrap();
}

/// A `Replace` queued behind a paused batch when the stop arrives is not run: it reads the task
/// stopped (`FailedDurably` with the stopped error), nothing trips, and the anchor stays.
#[tokio::test(start_paused = true)]
async fn a_replace_queued_at_the_stop_reads_the_task_stopped() {
    let o = open(true).await;
    let handle = o.host.handle();
    let mut source = o.host.source();
    let gen = source.borrow().gen;
    let hold = o.host.subs.task.hold_step();
    let batch = tokio::spawn({
        let handle = handle.clone();
        async move { handle.headers(PEER, bridged(&mine(anchor().hash, 1_000_000, 1, 1))).await }
    });
    bound(hold.reached.notified()).await;
    let sent = handle.sent();
    let replace = tokio::spawn({
        let handle = handle.clone();
        async move { handle.replace(pack_anchor(&pack(10000, 1_000_000))).await }
    });
    bound(async {
        while handle.sent() == sent {
            tokio::task::yield_now().await;
        }
    })
    .await;
    o.host.stop_task();
    hold.release.notify_one();
    bound(batch).await.unwrap().unwrap();
    let out = bound(replace).await.unwrap();
    assert!(matches!(&out, ReplaceOutcome::FailedDurably(e) if is_stop(e)), "{out:?}");
    bound(source.wait_for(|s| matches!(s.state, SourceState::Stopped))).await.unwrap();
    assert_eq!(source.borrow().gen, gen, "no replacement ran");
    assert!(!o.setup.fail.is_tripped());
}

fn retired(pin: &PinnedChain) -> bool {
    matches!(pin.active_tip(), Err(dash_chain::AncestryError::Retired))
}

/// The task's `Drop` retires its generation before it publishes `Stopped`, whether the stop
/// token ended it or every [`HeaderHandle`] went: a pin kept across the stop answers `Retired`.
#[tokio::test(start_paused = true)]
async fn a_stopped_task_retires_its_generation() {
    for by_token in [true, false] {
        let o = open(false).await;
        let mut source = o.host.source();
        let pin = o.host.pinned().expect("live");
        assert!(!retired(&pin));
        if by_token {
            o.host.stop_task();
        } else {
            drop(o.host);
        }
        bound(source.wait_for(|s| matches!(s.state, SourceState::Stopped))).await.unwrap();
        assert!(retired(&pin), "a pin kept across the stop (by token: {by_token}) is retired");
        assert!(!o.setup.fail.is_tripped());
    }
}
