//! The client's events. No handler blocks: they run inline in the client's monitor tasks, and
//! `on_error` and `on_fail_stop` in its sync loop's task, before it spawns the client's own stop.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use dash_spv::EventHandler;
#[cfg(feature = "test-hooks")]
use dash_spv::SyncEvent;
use dash_spv::client::FailStopCause;
use dashd_node::shutdown::ShutdownState;
use dashd_node::spv_mode::SpvStart;

use super::panic::Fatal;

pub struct RdashdEvents {
    fatal: Fatal,
    shutdown: Arc<ShutdownState>,
    /// The client runs: until then its errors are init's, which `start` returns.
    started: AtomicBool,
    last_error: Mutex<Option<String>>,
}

impl RdashdEvents {
    pub fn new(ctx: &SpvStart<'_>) -> RdashdEvents {
        RdashdEvents {
            fatal: Fatal::new(&ctx.abort),
            shutdown: Arc::clone(&ctx.shutdown),
            started: AtomicBool::new(false),
            last_error: Mutex::new(None),
        }
    }

    pub fn started(&self) {
        self.started.store(true, Ordering::SeqCst);
    }

    fn stopped(&self, cause: &str) {
        if self.started.load(Ordering::SeqCst) && !self.shutdown.shutdown_requested() {
            self.fatal.stopped(cause);
        }
    }

    /// The text of the client's last fatal error.
    pub fn last_error(&self) -> Option<String> {
        self.last_error.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }
}

impl EventHandler for RdashdEvents {
    #[cfg(feature = "test-hooks")]
    fn on_sync_event(&self, _: &SyncEvent) {
        crate::test_hooks::on_spv_sync_event();
    }

    /// The client is stopping itself, or never started, with its fail-stop latch not tripped.
    fn on_error(&self, error: &str) {
        *self.last_error.lock().unwrap_or_else(PoisonError::into_inner) = Some(error.to_owned());
        self.stopped(error);
    }

    /// The client's loop saw its fail-stop latch trip, and is stopping the client.
    fn on_fail_stop(&self, cause: &FailStopCause) {
        self.stopped(&cause.message);
    }
}

#[cfg(test)]
mod tests {
    use dash_spv::client::FailStopSource;
    use dashd_node::abort::NodeAbort;
    use dashd_node::logging::Logger;
    use dashd_node::ui::Ui;
    use dashd_node::warnings::Warnings;

    use super::*;

    type Lines = Arc<Mutex<Vec<String>>>;

    /// The events of a node whose log has not opened, and what it writes to stderr.
    fn events() -> (RdashdEvents, Lines) {
        let lines = Lines::default();
        let sink = Arc::clone(&lines);
        let stderr = Box::new(move |s: &str| sink.lock().unwrap().push(s.to_owned()));
        let ui = Arc::new(Ui::with_stderr(Arc::new(Logger::new()), stderr));
        let shutdown = Arc::new(ShutdownState::new());
        let abort = NodeAbort::new(ui, Arc::new(Warnings::new()), Arc::clone(&shutdown));
        let events = RdashdEvents {
            fatal: Fatal::alone(Arc::new(abort)),
            shutdown,
            started: AtomicBool::new(false),
            last_error: Mutex::new(None),
        };
        (events, lines)
    }

    fn aborts(lines: &Lines) -> Vec<String> {
        let lines = lines.lock().unwrap();
        lines.iter().filter_map(|l| l.strip_prefix("*** ")).map(|l| l.trim_end().into()).collect()
    }

    /// An error or a fail-stop of the running client aborts the node, once; one before that is
    /// init's, and one in a shutdown is the shutdown's.
    #[test]
    fn an_error_of_the_running_client_aborts_the_node() {
        let cause = FailStopCause::new(FailStopSource::Storage, "disk full");
        let (running, lines) = events();
        running.on_error("early");
        running.on_fail_stop(&cause);
        assert!(aborts(&lines).is_empty() && !running.shutdown.shutdown_requested());
        running.started();
        running.on_error("monitor closed");
        assert_eq!(aborts(&lines), ["SPV client stopped: monitor closed"]);
        assert_eq!(running.shutdown.exit_status(), 1);
        running.on_error("again");
        running.fatal.stopped("the liveness job, which saw no shutdown yet");
        assert_eq!(aborts(&lines).len(), 1);
        assert_eq!(running.last_error().as_deref(), Some("again"));

        let (latched, lines) = events();
        latched.started();
        latched.on_fail_stop(&cause);
        latched.on_error("what followed");
        assert_eq!(aborts(&lines), ["SPV client stopped: disk full"]);
    }
}
