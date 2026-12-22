//! A running client whose fail-stop latch trips stops itself and tells its handlers once, through
//! `on_fail_stop` and never `on_error`, whichever path tripped it (SB17 T5).

use super::client_rig::ClientRig;
use super::*;
use crate::client::chain_mode::ChainMode;
use crate::client::{FailStopCause, FailStopSource};
use crate::error::{SpvError, SyncError};

/// A client synced to a chain of 3.
async fn synced() -> (ClientRig, Vec<dashcore::BlockHash>) {
    let mut r = ClientRig::new().await;
    let a = r.peer.mine(r.genesis, 3, 1, &r.script, &[]);
    r.peer.serve(a[2]);
    r.run(3).await;
    r.synced_to(3, a[2]).await;
    (r, a)
}

/// A trip off the client's loop, on a thread with no runtime.
#[tokio::test]
async fn fail_stop_out_of_loop_reported_once() {
    let (r, _) = synced().await;
    let latch = Arc::clone(&r.client.fail_stop);
    std::thread::spawn(move || {
        assert!(latch.trip_cause(FailStopCause::new(FailStopSource::Storage, "wal sync")));
        latch.trip("a later trip");
    })
    .join()
    .unwrap();
    r.stopped_itself_once(FailStopSource::Storage, "wal sync").await;
}

/// A header step the store refuses.
#[tokio::test]
async fn fail_stop_storage_reported_once() {
    let (r, a) = synced().await;
    let store = r.client.storage.lock().await.spv_store();
    store
        .run(|s| {
            s.refuse_writes();
            Ok(())
        })
        .await
        .unwrap();
    let b = r.peer.mine(a[2], 1, 1, &r.script, &[]);
    r.peer.serve(b[0]);
    r.peer.announce(3).await;
    r.stopped_itself_once(FailStopSource::Storage, "a test's write failure").await;
}

/// dash-chain's own report of a failed read.
#[tokio::test]
async fn fail_stop_read_failed_first_is_storage() {
    let (r, _) = synced().await;
    FailStop::read_failed(&*r.client.fail_stop, "a header read");
    r.stopped_itself_once(FailStopSource::Storage, "a header read").await;
}

#[tokio::test]
async fn fail_stop_chain_reported_once() {
    let (r, _) = synced().await;
    let e = SpvError::from(SyncError::InvalidState("no activation".into()));
    r.client.fail_stop.trip_error("a header step", &e, FailStopSource::Chain);
    r.stopped_itself_once(FailStopSource::Chain, "a header step: ").await;
}

/// The anchor lowered under masternode sync ends the run and trips nothing: it goes to
/// `on_error`, and the client runs again.
#[tokio::test]
async fn a_lowered_anchor_goes_to_on_error_and_the_client_runs_again() {
    let (r, _) = synced().await;
    match &r.client.sync_loop.lock().await.as_ref().expect("running").chain {
        ChainMode::Chain(run) => run.reanchor.ended.send_replace(Some((20, 10))),
        ChainMode::Headers(_) => panic!("a running client follows the chain"),
    };
    tokio::time::timeout(std::time::Duration::from_secs(60), async {
        while r.client.sync_loop.lock().await.is_some() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the client stops itself");
    let lowered = SpvError::from(SyncError::AnchorLowered {
        from_height: 20,
        to_height: 10,
    });
    assert_eq!(*r.errors.0.lock(), [lowered.to_string()]);
    assert!(r.errors.1.lock().is_empty() && !r.client.fail_stop.is_tripped());
    r.client.run().await.unwrap();
    assert!(r.client.is_running());
    r.client.try_stop().await.unwrap();
}
