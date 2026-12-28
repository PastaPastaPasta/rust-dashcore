//! A probe, never for node/integration: V lends its state while it is idle, so that a caller runs
//! its own admission and neither thread is woken for it (BL-1475).

use std::any::Any;
use std::cell::Cell;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError, TryLockError};

use crossbeam_channel::Sender;

use super::actor::V;
use super::mempool_turn::MempoolCommand;
use super::reply::ParkDrops;
use super::seams::Fatal;

thread_local! {
    static MAY_LEND: Cell<bool> = const { Cell::new(false) };
}

/// The switch: off unless `M7_LEND=1`.
pub(super) fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("M7_LEND").is_ok_and(|v| v == "1"))
}

pub(super) fn may_lend() -> bool {
    MAY_LEND.get()
}

/// Runs `f`, whose caller waits for the answer of each admission it submits as soon as it has
/// submitted it: V may lend such an admission its state.
pub fn lending<T>(f: impl FnOnce() -> T) -> T {
    let before = MAY_LEND.replace(true);
    let done = f();
    MAY_LEND.set(before);
    done
}

/// What became of an admission that was submitted with the switch on.
#[derive(Clone, Copy, Debug)]
pub(super) enum Tally {
    Lent,
    FinishedByV,
    NotAsked,
    Busy,
    Queued,
    State,
    Hooks,
    View,
}

/// A lent admission's failure, for V to stop on.
pub(super) enum Fault {
    Fatal(Fatal),
    Panic(Box<dyn Any + Send>),
}

/// V's state between its thread and the handles. V holds the lock but in its idle waits; a caller
/// only tries it.
pub(super) struct Lend {
    state: Mutex<Option<V>>,
    nudge: Sender<()>,
    #[expect(clippy::disallowed_types, reason = "V's own wake")]
    nudged: crossbeam_channel::Receiver<()>,
    stopped: Mutex<bool>,
    ended: Condvar,
    tally: [AtomicU64; 8],
    sent: AtomicU64,
}

impl Lend {
    pub(super) fn count(&self, what: Tally) {
        self.tally[what as usize].fetch_add(1, Ordering::Relaxed);
    }

    /// Appends the tally to the file that `M7_LEND_STATS` names.
    pub(super) fn report(&self) {
        let Some(path) = std::env::var_os("M7_LEND_STATS") else {
            return;
        };
        let n = self.tally.each_ref().map(|n| n.load(Ordering::Relaxed));
        let line = format!(
            "lent {} finished-by-v {} not-asked {} busy {} queued {} state {} hooks {} view {}\n",
            n[0], n[1], n[2], n[3], n[4], n[5], n[6], n[7]
        );
        let _ = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .and_then(|mut f| std::io::Write::write_all(&mut f, line.as_bytes()));
    }

    pub(super) fn new() -> Arc<Lend> {
        let (nudge, nudged) = crossbeam_channel::bounded(1);
        Arc::new(Lend {
            state: Mutex::new(None),
            nudge,
            nudged,
            stopped: Mutex::new(false),
            ended: Condvar::new(),
            tally: Default::default(),
            sent: AtomicU64::new(0),
        })
    }

    /// Counts a command before its send, so that no lender misses one sent before its admission.
    pub(super) fn sending(&self) {
        self.sent.fetch_add(1, Ordering::SeqCst);
    }

    /// The command counted last by this thread came back.
    pub(super) fn not_sent(&self) {
        self.sent.fetch_sub(1, Ordering::SeqCst);
    }

    pub(super) fn sent(&self) -> u64 {
        self.sent.load(Ordering::SeqCst)
    }

    pub(super) fn state(&self) -> MutexGuard<'_, Option<V>> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn try_state(&self) -> Option<MutexGuard<'_, Option<V>>> {
        match self.state.try_lock() {
            Ok(state) => Some(state),
            Err(TryLockError::Poisoned(p)) => Some(p.into_inner()),
            Err(TryLockError::WouldBlock) => None,
        }
    }

    #[expect(clippy::disallowed_types, reason = "V's own wake")]
    pub(super) fn nudged(&self) -> &crossbeam_channel::Receiver<()> {
        &self.nudged
    }

    pub(super) fn take_nudge(&self) {
        let _ = self.nudged.try_recv();
    }

    /// V has stopped serving and the node's flag is set.
    pub(super) fn set_stopped(&self) {
        *self.stopped.lock().unwrap_or_else(PoisonError::into_inner) = true;
        self.ended.notify_all();
    }

    fn wait_stopped(&self) {
        let stopped = self.stopped.lock().unwrap_or_else(PoisonError::into_inner);
        drop(self.ended.wait_while(stopped, |s| !*s).unwrap_or_else(PoisonError::into_inner));
    }
}

/// V's state in the hands of a caller, for one admission.
pub struct Lent<'a> {
    state: MutexGuard<'a, Option<V>>,
    lend: &'a Lend,
}

impl<'a> Lent<'a> {
    pub(super) fn new(state: MutexGuard<'a, Option<V>>, lend: &'a Lend) -> Lent<'a> {
        Lent {
            state,
            lend,
        }
    }

    /// Runs `turn` here. What V has to finish, V is woken for. After a failure this waits until V
    /// has stopped, so that the answer disconnects after the node's flag is set (D55).
    pub fn run(self, turn: MempoolCommand) {
        let Lent {
            mut state,
            lend,
        } = self;
        let parked = ParkDrops::start();
        let v = state.as_mut().expect("a lent V");
        let fault = match catch_unwind(AssertUnwindSafe(|| v.lent_turn(turn))) {
            Ok(Ok(false)) => {
                lend.count(Tally::Lent);
                return;
            }
            Ok(Ok(true)) => {
                lend.count(Tally::FinishedByV);
                None
            }
            Ok(Err(f)) => Some(Fault::Fatal(f)),
            Err(p) => Some(Fault::Panic(p)),
        };
        let failed = fault.is_some();
        if let Some(fault) = fault {
            v.set_lent_fault(fault);
        }
        drop(state);
        let _ = lend.nudge.try_send(());
        if failed {
            lend.wait_stopped();
        }
        drop(parked);
    }
}
