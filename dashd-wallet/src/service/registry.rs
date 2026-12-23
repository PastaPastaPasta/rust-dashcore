use std::collections::BTreeMap;
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak};

use dashd_wallet_api::{BlockKey, ChainError, Wallet, WalletError};

use super::events::Attached;
use crate::inbox::InboxId;
use crate::wallet::LoadedWallet;
use crate::{Result, lock};

/// The loaded wallets, and the names being loaded or created. Nothing else is locked, read or
/// written while its lock is taken.
// Core: wallet/context.h:47, wallet/wallet.cpp:230 g_loading_wallet_set
#[derive(Default)]
pub(super) struct Registry {
    wallets: Mutex<Wallets>,
    /// Signalled when a name leaves the loading set, and when a wallet has left.
    changed: Condvar,
}

#[derive(Default)]
struct Wallets {
    /// In load order.
    loaded: Vec<Entry>,
    /// Those being unloaded, until their file is closed. The last handle closes it, so none is
    /// kept here.
    // Core: wallet/wallet.cpp:231 g_unloading_wallet_set
    leaving: Vec<Weak<LoadedWallet>>,
    /// With the wallet, once its file is read.
    loading: BTreeMap<String, Weak<LoadedWallet>>,
    closing: bool,
}

impl Wallets {
    fn open(&self) -> Vec<Arc<LoadedWallet>> {
        let loaded = self.loaded.iter().map(|entry| entry.wallet.clone());
        let others = self.leaving.iter().chain(self.loading.values());
        loaded.chain(others.filter_map(Weak::upgrade)).collect()
    }
}

pub(super) struct Entry {
    pub wallet: Arc<LoadedWallet>,
    pub attached: Attached,
    /// The events of the blocks up to this one were told before the wallet's were kept.
    pub known: Option<BlockKey>,
    /// Disconnected once the file is closed.
    pub closed: Receiver<()>,
    /// Core's, of its options.
    pub warnings: Vec<String>,
}

impl Entry {
    /// Waits until every other handle is gone and the file is closed.
    pub fn close(self) {
        let Entry {
            wallet,
            attached,
            closed,
            ..
        } = self;
        drop(attached);
        drop(wallet);
        // Nothing is ever sent: it returns when the wallet drops its end.
        let _ = closed.recv();
    }
}

/// A name in the loading set, for as long as this lives.
pub(super) struct Loading<'a> {
    registry: &'a Registry,
    name: String,
}

impl Loading<'_> {
    /// Lets a shutdown stop the wallet's scan.
    pub fn started(&self, wallet: &Arc<LoadedWallet>) {
        let mut wallets = lock(&self.registry.wallets);
        if wallets.closing {
            wallet.stop();
        }
        wallets.loading.insert(self.name.clone(), Arc::downgrade(wallet));
    }
}

impl Drop for Loading<'_> {
    fn drop(&mut self) {
        lock(&self.registry.wallets).loading.remove(&self.name);
        self.registry.changed.notify_all();
    }
}

/// A wallet in the leaving list, for as long as this lives.
pub(super) struct Leaving<'a> {
    registry: &'a Registry,
    wallet: Weak<LoadedWallet>,
}

impl Drop for Leaving<'_> {
    fn drop(&mut self) {
        lock(&self.registry.wallets).leaving.retain(|wallet| !wallet.ptr_eq(&self.wallet));
        self.registry.changed.notify_all();
    }
}

impl Registry {
    /// Reserves `name`; `new` for a wallet to be created.
    // Core: wallet/rpc/wallet.cpp:526, wallet/wallet.cpp:365
    pub fn start_loading(&self, name: &str, new: bool) -> Result<Loading<'_>> {
        let wallets = lock(&self.wallets);
        if wallets.closing {
            return Err(ChainError::Stopped.into());
        }
        if !new && wallets.loaded.iter().any(|entry| entry.wallet.name() == name) {
            return Err(WalletError::AlreadyLoaded(format!(
                "Wallet \"{name}\" is already loaded."
            )));
        }
        if wallets.loading.contains_key(name) {
            return Err(WalletError::Wallet("Wallet already loading.".into()));
        }
        Ok(self.reserve(wallets, name))
    }

    /// Reserves `name` for a wallet to be imported.
    pub fn start_importing(&self, name: &str) -> Result<Loading<'_>> {
        let wallets = lock(&self.wallets);
        if wallets.closing {
            return Err(ChainError::Stopped.into());
        }
        if wallets.loaded.iter().any(|entry| entry.wallet.name() == name)
            || wallets.loading.contains_key(name)
        {
            return Err(WalletError::AlreadyExists(format!("Wallet \"{name}\" already exists.")));
        }
        Ok(self.reserve(wallets, name))
    }

    fn reserve(&self, mut wallets: MutexGuard<'_, Wallets>, name: &str) -> Loading<'_> {
        wallets.loading.insert(name.to_owned(), Weak::new());
        Loading {
            registry: self,
            name: name.to_owned(),
        }
    }

    pub fn add(&self, entry: Entry) {
        lock(&self.wallets).loaded.push(entry);
    }

    /// Moves the wallet behind `handle` to the leaving list, unless another caller has done so.
    pub fn remove(&self, handle: &Arc<dyn Wallet>) -> Option<(Entry, Leaving<'_>)> {
        let handle = Arc::as_ptr(handle).cast::<()>();
        let mut wallets = lock(&self.wallets);
        let at = wallets
            .loaded
            .iter()
            .position(|entry| Arc::as_ptr(&entry.wallet).cast::<()>() == handle)?;
        let entry = wallets.loaded.remove(at);
        let wallet = Arc::downgrade(&entry.wallet);
        wallets.leaving.push(wallet.clone());
        let leaving = Leaving {
            registry: self,
            wallet,
        };
        Some((entry, leaving))
    }

    pub fn list(&self) -> Vec<Arc<LoadedWallet>> {
        lock(&self.wallets).loaded.iter().map(|entry| entry.wallet.clone()).collect()
    }

    pub fn inbox(&self, name: &str) -> Option<InboxId> {
        let wallets = lock(&self.wallets);
        let entry = wallets.loaded.iter().find(|entry| entry.wallet.name() == name)?;
        Some(entry.attached.id())
    }

    /// Refuses new loads and new work and waits for the loads under way. Takes out the loaded
    /// wallets, and gives a handle to each one that is leaving.
    pub fn close(&self) -> (Vec<Entry>, Vec<Arc<LoadedWallet>>) {
        let open = {
            let mut wallets = lock(&self.wallets);
            wallets.closing = true;
            wallets.open()
        };
        stop(&open);
        drop(open);
        let mut wallets = self.wait_while(|wallets| !wallets.loading.is_empty());
        // Also those whose load has just ended.
        let open = wallets.open();
        let loaded = std::mem::take(&mut wallets.loaded);
        let leaving = wallets.leaving.iter().filter_map(Weak::upgrade).collect();
        drop(wallets);
        stop(&open);
        (loaded, leaving)
    }

    /// Whether every open wallet was told to stop.
    #[cfg(test)]
    pub fn is_stopping(&self) -> bool {
        lock(&self.wallets).open().iter().all(|wallet| wallet.is_stopping())
    }

    /// Waits until every unload under way has ended.
    pub fn wait_for_leaving(&self) {
        drop(self.wait_while(|wallets| !wallets.leaving.is_empty()));
    }

    fn wait_while(&self, mut on: impl FnMut(&Wallets) -> bool) -> MutexGuard<'_, Wallets> {
        self.changed
            .wait_while(lock(&self.wallets), |wallets| on(wallets))
            .unwrap_or_else(PoisonError::into_inner)
    }
}

fn stop(wallets: &[Arc<LoadedWallet>]) {
    for wallet in wallets {
        wallet.stop();
    }
}
