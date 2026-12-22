//! The backstop for a client that died without an `on_error`: a job on the node's scheduler, which
//! a stalled or dead SPV runtime cannot silence.

use std::fmt;
use std::sync::atomic::Ordering;
use std::sync::{Arc, PoisonError, Weak};
use std::time::{Duration, Instant};

use dashd_node::abort::{AbortSink as _, NodeAbort};
use dashd_node::shutdown::ShutdownState;
use dashd_node::spv_mode::SpvStart;

use super::events::RdashdEvents;
use super::{Shared, SpvClient};

pub const TICK: Duration = Duration::from_secs(1);
/// How long the runtime's heartbeat may stand still.
const RUNTIME_STALL_LIMIT: Duration = Duration::from_secs(60);

pub struct Liveness {
    client: Weak<SpvClient>,
    events: Arc<RdashdEvents>,
    shared: Arc<Shared>,
    abort: Arc<NodeAbort>,
    shutdown: Arc<ShutdownState>,
}

impl Liveness {
    pub fn new(
        ctx: &SpvStart<'_>,
        client: &Arc<SpvClient>,
        events: Arc<RdashdEvents>,
        shared: Arc<Shared>,
    ) -> Liveness {
        Liveness {
            client: Arc::downgrade(client),
            events,
            shared,
            abort: Arc::clone(&ctx.abort),
            shutdown: Arc::clone(&ctx.shutdown),
        }
    }

    /// Aborts the node once the client is dead. The client's handle lives only under the tick
    /// lock, which shutdown takes before it consumes the client.
    pub fn tick(&self) {
        let mut ticks = self.shared.ticks.lock().unwrap_or_else(PoisonError::into_inner);
        if self.shutdown.shutdown_requested() || self.shared.stopping.load(Ordering::SeqCst) {
            return;
        }
        let Some(client) = self.client.upgrade() else {
            return;
        };
        let seen = Seen {
            latch: client.fail_stop().reason(),
            running: client.is_running(),
            beat: self.shared.beat.load(Ordering::SeqCst),
            now: Instant::now(),
        };
        drop(client);
        let Some(cause) = ticks.judge(seen, || self.events.last_error()) else {
            return;
        };
        if cause == Cause::RuntimeStalled {
            self.shared.runtime_stalled.store(true, Ordering::SeqCst);
        }
        self.abort.abort_node(&format!("SPV client stopped: {cause}"), None);
    }
}

/// What one tick reads.
struct Seen {
    latch: Option<String>,
    running: bool,
    beat: u64,
    now: Instant,
}

/// What earlier ticks saw.
#[derive(Default)]
pub struct Ticks {
    /// The last tick saw the sync loop stopped.
    down: bool,
    /// The last new heartbeat, and when a tick first saw it.
    beat: Option<(u64, Instant)>,
}

#[derive(Debug, PartialEq, Eq)]
enum Cause {
    Latched(String),
    RuntimeStalled,
    LoopStopped(Option<String>),
}

impl fmt::Display for Cause {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Cause::Latched(reason) | Cause::LoopStopped(Some(reason)) => f.write_str(reason),
            Cause::RuntimeStalled => write!(
                f,
                "the SPV runtime made no progress for {} s",
                RUNTIME_STALL_LIMIT.as_secs()
            ),
            Cause::LoopStopped(None) => f.write_str("the sync loop ended"),
        }
    }
}

impl Ticks {
    /// Why the client is dead: its fail-stop latched, its runtime's heartbeat stood still for
    /// [`RUNTIME_STALL_LIMIT`], or its sync loop was stopped on two ticks in a row.
    fn judge(&mut self, seen: Seen, last_error: impl FnOnce() -> Option<String>) -> Option<Cause> {
        let down = std::mem::replace(&mut self.down, !seen.running) && self.down;
        let since = match self.beat {
            Some((beat, since)) if beat == seen.beat => since,
            _ => {
                self.beat = Some((seen.beat, seen.now));
                seen.now
            }
        };
        if let Some(reason) = seen.latch {
            return Some(Cause::Latched(reason));
        }
        if seen.now.duration_since(since) >= RUNTIME_STALL_LIMIT {
            return Some(Cause::RuntimeStalled);
        }
        down.then(|| Cause::LoopStopped(last_error()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seen(running: bool, beat: u64, now: Instant) -> Seen {
        Seen {
            latch: None,
            running,
            beat,
            now,
        }
    }

    #[test]
    fn a_latch_a_stopped_loop_and_a_stalled_runtime_are_fatal() {
        let start = Instant::now();
        let at = |s| start + Duration::from_secs(s);
        let none = || None;

        let mut ticks = Ticks::default();
        assert_eq!(ticks.judge(seen(true, 1, at(1)), none), None);
        let latched = Seen {
            latch: Some("a header step: disk full".to_owned()),
            ..seen(true, 2, at(2))
        };
        let cause = ticks.judge(latched, none).expect("latched");
        assert_eq!(cause.to_string(), "a header step: disk full");

        // One tick with the loop stopped may be a restart; two in a row are not.
        let mut ticks = Ticks::default();
        for (running, beat) in [(false, 1), (true, 2), (false, 3)] {
            assert_eq!(ticks.judge(seen(running, beat, at(beat)), none), None, "{beat}");
        }
        assert_eq!(ticks.judge(seen(false, 4, at(4)), none), Some(Cause::LoopStopped(None)));
        let text = || Some("Manager task panicked".to_owned());
        let cause = ticks.judge(seen(false, 5, at(5)), text).expect("still stopped");
        assert_eq!(cause.to_string(), "Manager task panicked");
        assert_eq!(Cause::LoopStopped(None).to_string(), "the sync loop ended");

        let mut ticks = Ticks::default();
        for s in 1..=60 {
            assert_eq!(ticks.judge(seen(true, 9, at(s)), none), None, "{s}");
        }
        let cause = ticks.judge(seen(true, 9, at(61)), none).expect("stalled");
        assert_eq!(cause.to_string(), "the SPV runtime made no progress for 60 s");
        assert_eq!(ticks.judge(seen(true, 10, at(62)), none), None, "a beat ends the stall");
    }
}
