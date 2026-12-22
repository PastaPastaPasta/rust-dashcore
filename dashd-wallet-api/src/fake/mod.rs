//! A chain and wallets in memory, for the unit tests of the lanes that use this crate.
//!
//! [`FakeChain`] is a chain a test drives. [`FakeLoader`] keeps its wallets in a map, and
//! [`FakeLoader::fake`] gives the [`FakeWallet`] behind a name, whose [`FakeData`] the test sets.
//! A fake wallet derives nothing from blocks: a transaction's state, a coin and a balance are what
//! the test says. It behaves like a wallet in its names, lock states, `with`, address pools,
//! labels, locked coins, tables, notices and broadcasts. A write it does not model fails with
//! `not modelled by the fake: <name>`.

mod chain;
mod loader;
mod ops;
mod wallet;

use std::cell::Cell;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

pub use chain::FakeChain;
pub use loader::FakeLoader;
pub use wallet::{FakeCoin, FakeData, FakeScript, FakeTx, FakeWallet};

use crate::chain::ChainError;
use crate::events::Subscription;

fn lock<T: ?Sized>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

thread_local! {
    static DELIVERIES: Cell<u32> = const { Cell::new(0) };
}

/// This thread is telling a listener something.
struct Delivering;

impl Delivering {
    fn new() -> Delivering {
        DELIVERIES.set(DELIVERIES.get() + 1);
        Delivering
    }
}

impl Drop for Delivering {
    fn drop(&mut self) {
        DELIVERIES.set(DELIVERIES.get() - 1);
    }
}

/// Fails on a thread that is telling a listener something: it must not wait.
fn may_wait() -> Result<(), ChainError> {
    match DELIVERIES.get() {
        0 => Ok(()),
        _ => Err(ChainError::NoWait),
    }
}

type Entries<T> = Arc<Mutex<Vec<(u64, Arc<T>)>>>;

/// Subscribers in subscription order.
struct Listeners<T: ?Sized>(Entries<T>);

impl<T: ?Sized + Send + Sync + 'static> Listeners<T> {
    fn new() -> Self {
        Listeners(Arc::default())
    }

    fn add(&self, listener: Arc<T>) -> Subscription {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        lock(&self.0).push((id, listener));
        let entries = self.0.clone();
        Subscription::new(move || {
            let mut entries = lock(&entries);
            let gone =
                entries.iter().position(|(other, _)| *other == id).map(|i| entries.remove(i));
            drop(entries);
            drop(gone);
        })
    }

    /// Calls `f` for each subscriber, with no lock taken, on a thread that is marked as
    /// delivering meanwhile.
    fn each(&self, mut f: impl FnMut(&T)) {
        let _delivering = Delivering::new();
        let listeners: Vec<_> = lock(&self.0).iter().map(|(_, one)| one.clone()).collect();
        for listener in listeners {
            f(&listener);
        }
    }
}
