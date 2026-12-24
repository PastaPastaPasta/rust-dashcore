//! BL-1400: V waits for a listener's own worker as Core's chain waits for its queue.

use std::sync::Arc;
use std::sync::mpsc::{Sender, channel};
use std::time::Duration;

use dash_consensus::BlockId;

use crate::chain::backlog::TipBacklog;
use crate::chain::signals::{Barrier, Blocking, ServiceWait};
use crate::chain::{WaitError, reply};

const SOON: Duration = Duration::from_secs(20);

/// A V that is stopping, or that must not be asked to wait.
struct Refuses;

impl ServiceWait for Refuses {
    fn wait(&mut self, _: &Barrier) -> Result<(), WaitError> {
        Err(WaitError::Disconnected)
    }

    #[expect(clippy::disallowed_types, reason = "the trait's own")]
    fn wait_until(
        &mut self,
        _: &crossbeam_channel::Receiver<()>,
        _: &mut dyn FnMut() -> bool,
    ) -> Result<(), WaitError> {
        Err(WaitError::Disconnected)
    }
}

/// V, saying when it starts to wait.
struct Waits(Sender<()>);

impl ServiceWait for Waits {
    fn wait(&mut self, barrier: &Barrier) -> Result<(), WaitError> {
        Blocking.wait(barrier)
    }

    #[expect(clippy::disallowed_types, reason = "the trait's own")]
    fn wait_until(
        &mut self,
        wake: &crossbeam_channel::Receiver<()>,
        done: &mut dyn FnMut() -> bool,
    ) -> Result<(), WaitError> {
        self.0.send(()).expect("the test listens");
        Blocking.wait_until(wake, done)
    }
}

fn posted(tips: u32) -> Arc<TipBacklog> {
    let backlog = Arc::new(TipBacklog::default());
    for tip in 1..=tips {
        backlog.post(Some(BlockId(tip)));
    }
    backlog
}

/// Five open tips are ten of Core's callbacks: V goes on. With a sixth it waits until the worker
/// has finished all of them, not only the sixth, and a V that stops ends its wait.
#[test]
fn v_waits_for_the_whole_backlog_once_it_is_too_long() {
    let backlog = posted(5);
    let run = backlog.run();
    assert_eq!(backlog.limit(&mut Refuses), Ok(()));
    backlog.post(None);
    assert_eq!(backlog.limit(&mut Refuses), Err(WaitError::Disconnected));

    let (done, passed) = channel();
    let (waits, waiting) = channel();
    let v = {
        let backlog = Arc::clone(&backlog);
        std::thread::spawn(move || done.send(backlog.limit(&mut Waits(waits))))
    };
    waiting.recv_timeout(SOON).expect("V waits");
    for _ in 0..5 {
        drop(run.take());
    }
    assert!(passed.recv_timeout(Duration::from_millis(200)).is_err(), "one tip is still open");
    drop(run.take());
    assert_eq!(passed.recv_timeout(SOON), Ok(Ok(())));
    v.join().expect("joined").expect("sent");
    assert_eq!(backlog.limit(&mut Refuses), Ok(()));
}

/// A worker that has ended keeps neither V nor another worker waiting.
#[test]
fn nothing_waits_for_a_worker_that_has_ended() {
    assert!(!reply::no_wait_marked());
    let backlog = posted(6);
    let run = backlog.run();
    let (done, passed) = channel();
    let waiters = [
        std::thread::spawn({
            let (backlog, done) = (Arc::clone(&backlog), done.clone());
            move || done.send(backlog.limit(&mut Blocking))
        }),
        std::thread::spawn({
            let backlog = Arc::clone(&backlog);
            move || {
                backlog.wait_for_tip(BlockId(6));
                done.send(Ok(()))
            }
        }),
    ];
    assert!(passed.recv_timeout(Duration::from_millis(200)).is_err(), "both wait");
    drop(run);
    for waiter in waiters {
        assert_eq!(passed.recv_timeout(SOON), Ok(Ok(())));
        waiter.join().expect("joined").expect("sent");
    }
    assert_eq!(backlog.limit(&mut Refuses), Ok(()));
}
