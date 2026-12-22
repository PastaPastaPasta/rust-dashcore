//! The client's events. The handlers run inline in the client's monitor tasks, so none blocks.

use std::sync::{Arc, Mutex, OnceLock, PoisonError};

#[cfg(feature = "test-hooks")]
use dash_spv::SyncEvent;
use dash_spv::{EventHandler, SpvFailStop};
use dashd_node::abort::{AbortSink as _, NodeAbort};
use dashd_node::shutdown::ShutdownState;
use dashd_node::spv_mode::SpvStart;

pub struct RdashdEvents {
    abort: Arc<NodeAbort>,
    shutdown: Arc<ShutdownState>,
    /// The latch of the client once it runs: until then its errors are init's, which `start`
    /// returns.
    started: OnceLock<Arc<SpvFailStop>>,
    last_error: Mutex<Option<String>>,
}

impl RdashdEvents {
    pub fn new(ctx: &SpvStart<'_>) -> RdashdEvents {
        RdashdEvents {
            abort: Arc::clone(&ctx.abort),
            shutdown: Arc::clone(&ctx.shutdown),
            started: OnceLock::new(),
            last_error: Mutex::new(None),
        }
    }

    pub fn started(&self, latch: &Arc<SpvFailStop>) {
        let _ = self.started.set(Arc::clone(latch));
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

    /// The client stopped, or never started. A tripped latch holds the first cause, and `error` may
    /// be what followed from it.
    fn on_error(&self, error: &str) {
        *self.last_error.lock().unwrap_or_else(PoisonError::into_inner) = Some(error.to_owned());
        let Some(latch) = self.started.get() else {
            return;
        };
        if !self.shutdown.shutdown_requested() {
            let cause = latch.reason().unwrap_or_else(|| error.to_owned());
            self.abort.abort_node(&format!("SPV client stopped: {cause}"), None);
        }
    }
}

#[cfg(test)]
mod tests {
    use dashd_node::logging::Logger;
    use dashd_node::ui::Ui;
    use dashd_node::warnings::Warnings;

    use super::*;

    fn events() -> RdashdEvents {
        let ui = Arc::new(Ui::with_stderr(Arc::new(Logger::new()), Box::new(|_| {})));
        let shutdown = Arc::new(ShutdownState::new());
        let abort = NodeAbort::new(ui, Arc::new(Warnings::new()), Arc::clone(&shutdown));
        RdashdEvents {
            abort: Arc::new(abort),
            shutdown,
            started: OnceLock::new(),
            last_error: Mutex::new(None),
        }
    }

    fn aborts(events: &RdashdEvents) -> Vec<String> {
        (0..events.abort.reports()).map(|n| events.abort.report(n).unwrap().log).collect()
    }

    /// An error of the running client aborts the node, with the latch's reason if it tripped; one
    /// before that is init's, and one in a shutdown is the shutdown's.
    #[test]
    fn an_error_of_the_running_client_aborts_the_node() {
        let latch = Arc::new(SpvFailStop::default());
        let running = events();
        running.on_error("early");
        assert!(aborts(&running).is_empty() && !running.shutdown.shutdown_requested());
        running.started(&latch);
        running.on_error("monitor closed");
        assert_eq!(aborts(&running), ["SPV client stopped: monitor closed"]);
        assert_eq!(running.shutdown.exit_status(), 1);
        running.on_error("again");
        assert_eq!(aborts(&running).len(), 1);
        assert_eq!(running.last_error().as_deref(), Some("again"));

        latch.trip("disk full");
        let latched = events();
        latched.started(&latch);
        latched.on_error("what followed");
        assert_eq!(aborts(&latched), ["SPV client stopped: disk full"]);
    }
}
