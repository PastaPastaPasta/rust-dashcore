//! [`LoadedWallet`]: one open wallet.

use std::any::Any;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Condvar, Mutex, PoisonError, Weak};

use dashd_wallet_api::{
    ChainError, MonitorSet, RescanRequest, RescanReservation, RescanResult, ScanProgress,
    SecretBytes, Subscription, Wallet, WalletChain, WalletError, WalletKind, WalletListener,
    WalletOps,
};

use crate::notify::{InWith, Listeners, may_wait};
use crate::ops::Ops;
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
    scan: Mutex<Option<Scan>>,
    scan_ended: Condvar,
    closing: AtomicBool,
    listeners: Listeners<dyn WalletListener>,
}

struct Slot {
    /// `None` once the service has shut down. The sender is dropped after the file is closed,
    /// which tells `unload`.
    open: Option<(WalletState, Sender<()>)>,
    /// A panic may have left `state` halfway through a change.
    poisoned: bool,
}

#[derive(Clone, Copy)]
struct Scan {
    with_passphrase: bool,
    aborting: bool,
}

struct Reservation(Weak<LoadedWallet>);

impl RescanReservation for Reservation {}

impl Drop for Reservation {
    fn drop(&mut self) {
        if let Some(wallet) = self.0.upgrade() {
            *lock(&wallet.scan) = None;
            wallet.scan_ended.notify_all();
        }
    }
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
            scan: Mutex::default(),
            scan_ended: Condvar::new(),
            closing: AtomicBool::new(false),
            listeners: Listeners::new(),
        })
    }

    /// [`Wallet::with`] for a closure that returns a value.
    pub fn scope<T>(&self, f: impl FnOnce(&mut Ops<'_>) -> Result<T>) -> Result<T> {
        let in_with = InWith::enter()?;
        self.check_open()?;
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
        let done = self.transact(state, f);
        *poisoned = false;
        drop(slot);
        drop(in_with);
        let (out, notices) = done?;
        for notice in notices {
            self.listeners.each(|listener| notice(&self.name, listener));
        }
        Ok(out)
    }

    fn transact<T>(
        &self,
        state: &mut WalletState,
        f: impl FnOnce(&mut Ops<'_>) -> Result<T>,
    ) -> Result<(T, Vec<Notice>)> {
        let mut transaction = Transaction::new(state);
        let out = f(&mut Ops {
            wallet: self,
            state: transaction.state(),
        })?;
        Ok((out, transaction.commit()?))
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
        self.abort_rescan();
    }

    /// Closes the file of a wallet that was stopped, after what still uses it.
    pub fn close(&self) {
        let mut scan = lock(&self.scan);
        while scan.is_some() {
            scan = self.scan_ended.wait(scan).unwrap_or_else(PoisonError::into_inner);
        }
        drop(scan);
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
        Ok(self.chain.sync_notifications()?)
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
        let mut scan = lock(&self.scan);
        if scan.is_some() || self.check_open().is_err() {
            return None;
        }
        *scan = Some(Scan {
            with_passphrase,
            aborting: false,
        });
        Some(Box::new(Reservation(self.me.clone())))
    }

    fn rescan(
        &self,
        reservation: &dyn RescanReservation,
        _request: RescanRequest,
    ) -> Result<RescanResult> {
        may_wait()?;
        self.check_reservation(reservation)?;
        later("a rescan", "6")
    }

    fn rescan_from_time(
        &self,
        reservation: &dyn RescanReservation,
        _time: i64,
        _update: bool,
    ) -> Result<i64> {
        may_wait()?;
        self.check_reservation(reservation)?;
        later("a rescan", "6")
    }

    fn abort_rescan(&self) -> bool {
        match &mut *lock(&self.scan) {
            Some(scan) => !std::mem::replace(&mut scan.aborting, true),
            None => false,
        }
    }

    fn scanning(&self) -> Option<ScanProgress> {
        lock(&self.scan).map(|scan| ScanProgress {
            duration_secs: 0,
            progress: 0.0,
            aborting: scan.aborting,
            with_passphrase: scan.with_passphrase,
        })
    }

    fn backup(&self, _dest: &Path) -> Result<()> {
        may_wait()?;
        later("a backup", "10")
    }

    fn auto_backup(&self) -> Result<()> {
        Ok(())
    }

    fn subscribe(&self, listener: Arc<dyn WalletListener>) -> Subscription {
        self.listeners.add(listener)
    }

    fn monitor_set(&self) -> MonitorSet {
        MonitorSet::default()
    }
}
