//! A subscriber that keeps the events at `INFO` and above, for tests that assert a log line.

use std::fmt::{self, Write as _};
use std::sync::mpsc::{self, Receiver, Sender};

use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::subscriber::{DefaultGuard, Interest};
use tracing::{Event, Level, Metadata, Subscriber};

/// This thread's events at `INFO` and above until it drops, each as `LEVEL target: message`.
pub(crate) struct LogLines {
    #[cfg(feature = "__router")]
    sender: Sender<String>,
    lines: Receiver<String>,
    _guard: DefaultGuard,
    _second: tracing::Dispatch,
}

impl LogLines {
    pub(crate) fn capture() -> Self {
        let second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::new());
        let (sender, lines) = mpsc::channel();
        let guard = tracing::subscriber::set_default(Keep(sender.clone()));
        tracing::callsite::rebuild_interest_cache();
        Self {
            #[cfg(feature = "__router")]
            sender,
            lines,
            _guard: guard,
            _second: second,
        }
    }

    /// Captures the calling thread's events too, until it ends: a runtime's `on_thread_start`, so
    /// its workers' and blocking threads' lines are kept with this thread's.
    #[cfg(feature = "__router")]
    pub(crate) fn on_each_thread(&self) -> impl Fn() + Send + Sync + 'static {
        let sender = self.sender.clone();
        move || std::mem::forget(tracing::subscriber::set_default(Keep(sender.clone())))
    }

    /// The lines logged since the last take.
    pub(crate) fn take(&self) -> Vec<String> {
        self.lines.try_iter().collect()
    }
}

struct Keep(Sender<String>);

struct Message(String);

impl Visit for Message {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        if field.name() == "message" {
            let _ = write!(self.0, "{value:?}");
        }
    }
}

impl Subscriber for Keep {
    fn register_callsite(&self, _: &'static Metadata<'static>) -> Interest {
        Interest::sometimes()
    }
    fn enabled(&self, meta: &Metadata<'_>) -> bool {
        *meta.level() <= Level::INFO
    }
    fn new_span(&self, _: &Attributes<'_>) -> Id {
        Id::from_u64(1)
    }
    fn record(&self, _: &Id, _: &Record<'_>) {}
    fn record_follows_from(&self, _: &Id, _: &Id) {}
    fn event(&self, event: &Event<'_>) {
        let meta = event.metadata();
        let mut message = Message(format!("{} {}: ", meta.level(), meta.target()));
        event.record(&mut message);
        let _ = self.0.send(message.0);
    }
    fn enter(&self, _: &Id) {}
    fn exit(&self, _: &Id) {}
}
