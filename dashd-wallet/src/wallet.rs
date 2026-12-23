//! [`LoadedWallet`]: one open wallet.

use std::any::Any;
use std::collections::VecDeque;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, OnceLock, Weak};

use dashd_wallet_api::{
    ChainError, MonitorSet, RescanRequest, RescanReservation, RescanResult, ScanProgress,
    SecretBytes, Subscription, Wallet, WalletChain, WalletError, WalletKind, WalletListener,
    WalletOps,
};

use crate::inbox::{Apply, Event, InboxId, Inboxes};
use crate::notify::{InWith, Listeners, may_wait};
use crate::ops::Ops;
use crate::scan::{Reservation, ScanSlot};
use crate::state::{Notice, Transaction, WalletState};
use crate::stored::kind_of;
use crate::{Result, later, lock};

pub(crate) struct LoadedWallet {
    me: Weak<LoadedWallet>,
    name: String,
    kind: WalletKind,
    pub chain: Arc<dyn WalletChain>,
    /// Core's `cs_wallet`.
    slot: Mutex<Slot>,
    pub scan: ScanSlot,
    closing: AtomicBool,
    inbox: OnceLock<(Arc<Inboxes>, InboxId)>,
    listeners: Listeners<dyn WalletListener>,
    outbox: Mutex<Outbox>,
}

/// The notices of the writes, in the order of the writes. One thread at a time delivers them, with
/// no lock taken, also those that others add meanwhile.
#[derive(Default)]
struct Outbox {
    notices: VecDeque<Notice>,
    /// Somebody delivers what comes. For a wallet that loads, that is the end of the load, when
    /// the loader's listeners know it.
    taken: bool,
}

struct Slot {
    /// `None` once the service has shut down. The sender is dropped after the file is closed,
    /// which tells `unload`.
    open: Option<(WalletState, Sender<()>)>,
    /// A panic may have left `state` halfway through a change.
    poisoned: bool,
}

/// When the writes of one lock scope are committed.
#[derive(Clone, Copy, PartialEq)]
enum Commit {
    AtOnce,
    /// With those of later scopes that ask for it too.
    Grouped,
}

impl LoadedWallet {
    pub fn new(
        name: &str,
        state: WalletState,
        chain: Arc<dyn WalletChain>,
        open: Sender<()>,
    ) -> Arc<LoadedWallet> {
        Arc::new_cyclic(|me| LoadedWallet {
            me: me.clone(),
            name: name.to_owned(),
            kind: kind_of(state.flags()),
            chain,
            slot: Mutex::new(Slot {
                open: Some((state, open)),
                poisoned: false,
            }),
            scan: ScanSlot::default(),
            closing: AtomicBool::new(false),
            inbox: OnceLock::new(),
            listeners: Listeners::new(),
            outbox: Mutex::default(),
        })
    }

    /// [`Wallet::with`] for a closure that returns a value.
    pub fn scope<T>(&self, f: impl FnOnce(&mut Ops<'_>) -> Result<T>) -> Result<T> {
        self.check_open()?;
        self.locked(f)
    }

    /// [`scope`](Self::scope), also for a wallet that was [`stop`](Self::stop)ped.
    pub fn locked<T>(&self, f: impl FnOnce(&mut Ops<'_>) -> Result<T>) -> Result<T> {
        self.enter(Commit::AtOnce, f)
    }

    /// [`locked`](Self::locked) for a step of a scan: its writes, and the notices of them, may
    /// wait for later steps, until [`end_group`](Self::end_group) at the latest.
    pub fn grouped<T>(&self, f: impl FnOnce(&mut Ops<'_>) -> Result<T>) -> Result<T> {
        self.enter(Commit::Grouped, f)
    }

    /// Commits the steps of a scan that wait for it. A failure is the wallet's, which tells it to
    /// whoever writes next.
    pub fn end_group(&self) {
        let _ = self.locked(|_| Ok(()));
    }

    fn enter<T>(&self, commit: Commit, f: impl FnOnce(&mut Ops<'_>) -> Result<T>) -> Result<T> {
        let in_with = InWith::enter()?;
        let mut slot = lock(&self.slot);
        let Slot {
            open: Some((state, _)),
            poisoned,
        } = &mut *slot
        else {
            return Err(ChainError::Stopped.into());
        };
        if *poisoned {
            return Err(WalletError::Misc(format!(
                "Wallet {} stopped after an internal error. Unload it and load it again.",
                self.name
            )));
        }
        // It stays true when `f` panics.
        *poisoned = true;
        if commit == Commit::AtOnce {
            let notices = state.end_group();
            lock(&self.outbox).notices.extend(notices);
        }
        let done = self.transact(state, commit, f);
        *poisoned = false;
        let done = done.map(|(out, notices)| {
            lock(&self.outbox).notices.extend(notices);
            out
        });
        drop(slot);
        drop(in_with);
        if !std::mem::replace(&mut lock(&self.outbox).taken, true) {
            self.release_notices();
        }
        done
    }

    /// Waits until the wallet has applied the events it has now; false when it gets none.
    pub fn sync_inbox(&self) -> bool {
        self.inbox.get().is_none_or(|(inboxes, id)| inboxes.sync(*id))
    }

    /// `ShowProgress` of a scan.
    pub fn tell_progress(&self, progress: f64) {
        self.listeners.each(|listener| listener.rescan_progress(&self.name, progress));
    }

    /// Gives the notices, and has the next writer give its own.
    pub fn release_notices(&self) {
        /// Also when a listener panics.
        struct Release<'a>(&'a Mutex<Outbox>);
        impl Drop for Release<'_> {
            fn drop(&mut self) {
                lock(self.0).taken = false;
            }
        }
        let release = Release(&self.outbox);
        loop {
            let mut outbox = lock(&self.outbox);
            let Some(notice) = outbox.notices.pop_front() else {
                // In one step: a notice that comes now has its writer deliver it.
                outbox.taken = false;
                std::mem::forget(release);
                return;
            };
            drop(outbox);
            self.listeners.each(|listener| notice(&self.name, listener));
        }
    }

    /// The wallet gets events from here on. Its notices are kept back until
    /// [`release_notices`](Self::release_notices).
    pub fn set_inbox(&self, inboxes: Arc<Inboxes>, id: InboxId) {
        let set = self.inbox.set((inboxes, id));
        debug_assert!(set.is_ok(), "a wallet is attached once");
        lock(&self.outbox).taken = true;
    }

    fn transact<T>(
        &self,
        state: &mut WalletState,
        commit: Commit,
        f: impl FnOnce(&mut Ops<'_>) -> Result<T>,
    ) -> Result<(T, Vec<Notice>)> {
        let mut transaction = Transaction::new(state);
        let out = f(&mut Ops {
            wallet: self,
            state: transaction.state(),
        })?;
        let notices = match commit {
            Commit::AtOnce => transaction.commit(),
            Commit::Grouped => transaction.join_group(),
        };
        Ok((out, notices?))
    }

    fn check_open(&self) -> Result<()> {
        if self.closing.load(Ordering::SeqCst) {
            return Err(ChainError::Stopped.into());
        }
        Ok(())
    }

    /// Refuses every later `with` and reservation, and tells a scan to stop.
    pub fn stop(&self) {
        self.closing.store(true, Ordering::SeqCst);
    }

    pub fn is_stopping(&self) -> bool {
        self.closing.load(Ordering::SeqCst)
    }

    /// Waits for a scan that [`stop`](Self::stop) told to stop.
    pub fn wait_for_scan(&self) {
        self.scan.wait_until_free();
    }

    /// Closes the file of a wallet that was stopped, after what still uses it.
    pub fn close(&self) {
        let open = lock(&self.slot).open.take();
        drop(open);
    }

    fn check_reservation(&self, reservation: &dyn RescanReservation) -> Result<()> {
        let any: &dyn Any = reservation;
        match any.downcast_ref::<Reservation>() {
            Some(Reservation(wallet)) if wallet.ptr_eq(&self.me) => Ok(()),
            _ => Err(WalletError::Misc("the reservation is not this wallet's".into())),
        }
    }
}

impl Apply for LoadedWallet {
    fn apply(&self, event: Event) -> Result<()> {
        self.locked(|ops| ops.apply(event)).inspect_err(|e| {
            if *e != ChainError::Stopped.into() {
                tracing::error!("Wallet {} no longer follows the chain: {e}", self.name);
            }
        })
    }

    fn poison(&self) {
        lock(&self.slot).poisoned = true;
    }
}

// Core: wallet/rpc/encrypt.cpp:48, :145, :208
fn unencrypted(command: &str) -> WalletError {
    WalletError::WrongEncState(format!(
        "Error: running with an unencrypted wallet, but {command} was called."
    ))
}

impl Wallet for LoadedWallet {
    fn name(&self) -> &str {
        &self.name
    }

    fn kind(&self) -> WalletKind {
        self.kind
    }

    fn sync_with_chain(&self) -> Result<()> {
        may_wait()?;
        self.check_open()?;
        self.chain.sync_notifications()?;
        if self.sync_inbox() {
            return Ok(());
        }
        // Why it gets no more events.
        self.scope(|ops| ops.state.check())?;
        Err(WalletError::NotFound("Requested wallet does not exist or is not loaded".into()))
    }

    fn with(&self, f: &mut dyn FnMut(&mut dyn WalletOps) -> Result<()>) -> Result<()> {
        self.scope(|ops| f(ops))
    }

    fn encrypt(&self, _passphrase: &SecretBytes) -> Result<()> {
        may_wait()?;
        later("encryption", "9")
    }

    fn unlock(&self, _: &SecretBytes, _timeout_secs: i64, _mixing_only: bool) -> Result<()> {
        Err(unencrypted("walletpassphrase"))
    }

    fn lock(&self) -> Result<()> {
        Err(unencrypted("walletlock"))
    }

    fn change_passphrase(&self, _old: &SecretBytes, _new: &SecretBytes) -> Result<()> {
        Err(unencrypted("walletpassphrasechange"))
    }

    fn reserve_rescan(&self, with_passphrase: bool) -> Option<Box<dyn RescanReservation>> {
        if self.is_stopping() || !self.scan.reserve(with_passphrase) {
            return None;
        }
        Some(Box::new(Reservation(self.me.clone())))
    }

    fn rescan(
        &self,
        reservation: &dyn RescanReservation,
        request: RescanRequest,
    ) -> Result<RescanResult> {
        may_wait()?;
        self.check_reservation(reservation)?;
        self.rescan_blocks(request)
    }

    fn rescan_from_time(
        &self,
        reservation: &dyn RescanReservation,
        time: i64,
        update: bool,
    ) -> Result<i64> {
        may_wait()?;
        self.check_reservation(reservation)?;
        self.rescan_since(time, update)
    }

    fn abort_rescan(&self) -> bool {
        self.scan.abort()
    }

    fn scanning(&self) -> Option<ScanProgress> {
        self.scan.progress()
    }

    // Core: wallet/wallet.cpp:3749
    fn backup(&self, dest: &Path) -> Result<()> {
        may_wait()?;
        self.scope(|ops| ops.write_best_block())?;
        self.scope(|ops| ops.state.backup(dest))
    }

    fn auto_backup(&self) -> Result<()> {
        Ok(())
    }

    fn subscribe(&self, listener: Arc<dyn WalletListener>) -> Subscription {
        self.listeners.add(listener)
    }

    fn monitor_set(&self) -> MonitorSet {
        let monitor_set = self.scope(|ops| {
            let registry = ops.state.registry();
            Ok(MonitorSet {
                scripts: registry.scripts().cloned().collect(),
                generation: registry.generation(),
                ..MonitorSet::default()
            })
        });
        // Err: the wallet is closed, and watches nothing.
        monitor_set.unwrap_or_default()
    }
}
