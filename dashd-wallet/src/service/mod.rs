//! [`WalletService`]: the loaded wallets.

mod paths;
mod registry;
mod settings;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::mpsc::channel;
use std::sync::{Arc, Mutex};

use dash_args::SettingsValue;
use dash_params::ChainSetup;
use dashd_wallet_api::{
    ChainNotifications, CreateOptions, ImportReport, Loaded, LoaderListener, NoChain, Subscription,
    Wallet, WalletChain, WalletError, WalletImport, WalletLoader, flags,
};

use self::registry::{Entry, Loading, Registry};
use crate::db::{Db, FileError, OsFs, Status, Storage, tables};
use crate::notify::{Listeners, may_wait};
use crate::state::WalletState;
use crate::stored::{LoadError, Stored};
use crate::wallet::LoadedWallet;
use crate::{Result, later, lock};

pub struct ServiceConfig {
    pub params: Arc<ChainSetup>,
    /// The network's data directory, as an absolute path.
    pub datadir: PathBuf,
    /// `-walletdir`.
    pub wallet_dir: Option<PathBuf>,
    /// Whether `-wallet` is set at all, in the settings file or negated too.
    pub wallet_arg_set: bool,
    /// `-unsafesqlitesync`.
    pub unsafe_sync: bool,
}

/// Core's `WalletContext`, for wallets of this program's own format.
// Core: wallet/context.h:42
pub struct WalletService {
    config: ServiceConfig,
    storage: Storage,
    chain: Arc<dyn WalletChain>,
    registry: Registry,
    listeners: Listeners<dyn LoaderListener>,
    /// Taken to change the settings file's list of wallets.
    settings: Mutex<()>,
}

impl WalletService {
    pub fn new(config: ServiceConfig, chain: Arc<dyn WalletChain>) -> Arc<WalletService> {
        let storage = Storage::new(&config.params, Arc::new(OsFs), tables::ALL, config.unsafe_sync);
        Self::with_storage(config, storage, chain)
    }

    /// A service without a node, as Core's wallet tool runs.
    pub fn offline(config: ServiceConfig) -> Arc<WalletService> {
        Self::new(config, Arc::new(NoChain))
    }

    pub(crate) fn with_storage(
        config: ServiceConfig,
        storage: Storage,
        chain: Arc<dyn WalletChain>,
    ) -> Arc<WalletService> {
        Arc::new(WalletService {
            config,
            storage,
            chain,
            registry: Registry::default(),
            listeners: Listeners::new(),
            settings: Mutex::new(()),
        })
    }

    /// `VerifyWallets`: checks the wallet directory and the file of each wallet to load at startup.
    /// The chain has been told why when it fails.
    // Core: wallet/load.cpp:28
    pub fn verify_startup_wallets(&self) -> Result<()> {
        self.verify_startup().map_err(|text| self.init_error(text))
    }

    /// `LoadWallets`; the names of the wallets it loaded. It relies on
    /// [`verify_startup_wallets`](Self::verify_startup_wallets), which has warned of a repeated name
    /// and of a file it skips. The chain has been told why when it fails.
    // Core: wallet/load.cpp:108
    pub fn load_startup_wallets(&self) -> Result<Vec<String>> {
        may_wait()?;
        self.load_named(&self.chain.settings_list("wallet")).map_err(|text| self.init_error(text))
    }

    fn init_error(&self, text: String) -> WalletError {
        self.chain.init_error(&text);
        WalletError::Wallet(text)
    }

    fn verify_startup(&self) -> std::result::Result<(), String> {
        let dir = self.base().map_err(|e| e.text)?;
        tracing::info!("Using wallet directory {}", dir.display());
        self.chain.init_message("Verifying wallet(s)…");
        if !self.config.wallet_arg_set {
            match self.storage.open(&dir, false) {
                Ok(_) => {
                    let list = SettingsValue::Arr(vec![SettingsValue::Str(String::new())]);
                    self.chain.update_rw_setting("wallet", Some(list.write()), false);
                }
                Err(e) => tracing::info!("No unnamed wallet is loaded: {e}"),
            }
        }
        self.verify_named(&self.chain.settings_list("wallet"))
    }

    pub(crate) fn verify_named(&self, names: &[String]) -> std::result::Result<(), String> {
        let dir = self.base().map_err(|e| e.text)?;
        let mut seen = BTreeSet::new();
        for name in names {
            if !seen.insert(paths::compared(paths::join(&dir, name).into_os_string())) {
                self.chain.init_warning(&format!("Ignoring duplicate -wallet {name}."));
                continue;
            }
            match self.open_existing(&dir, name, true) {
                Ok(_) => {}
                Err(e) if e.status == Status::NotFound => {
                    let text = format!("Skipping -wallet path that doesn't exist. {e}");
                    self.chain.init_warning(&text);
                }
                Err(e) if e.status == Status::Core => {
                    self.chain.init_warning(&format!("Skipping -wallet {name}. {e}"));
                }
                Err(e) => return Err(e.text),
            }
        }
        Ok(())
    }

    pub(crate) fn load_named(&self, names: &[String]) -> std::result::Result<Vec<String>, String> {
        let dir = self.base().map_err(|e| e.text)?;
        let (mut seen, mut loaded) = (BTreeSet::new(), Vec::new());
        for name in names {
            if !seen.insert(paths::compared(name.into())) {
                continue;
            }
            let loading = self.registry.start_loading(name, false).map_err(|e| e.to_string())?;
            let db = match self.open_existing(&dir, name, false) {
                Ok(db) => db,
                Err(e) if matches!(e.status, Status::NotFound | Status::Core) => continue,
                Err(e) => return Err(e.text),
            };
            let entry = self.read(name, db)?;
            self.publish(entry, loading);
            loaded.push(name.clone());
        }
        Ok(loaded)
    }

    /// Refuses every new call, waits for the ones under way and closes every wallet's file, also
    /// under a caller that still has its handle, and that of a wallet being unloaded. Err, with
    /// nothing done, on a thread that is telling a listener something.
    // Core: wallet/load.cpp:160 FlushWallets, :172 UnloadWallets
    pub fn shutdown(&self) -> Result<()> {
        may_wait()?;
        let (loaded, leaving) = self.registry.close();
        for entry in loaded.into_iter().rev() {
            self.listeners.each(|listener| listener.unloading(entry.wallet.name()));
            entry.wallet.close();
        }
        for wallet in leaving {
            wallet.close();
        }
        self.registry.wait_for_leaving();
        Ok(())
    }

    fn base(&self) -> std::result::Result<PathBuf, FileError> {
        match &self.config.wallet_dir {
            Some(dir) => paths::check_wallet_dir(dir),
            None => Ok(paths::default_wallet_dir(&self.config.datadir)),
        }
    }

    fn open_existing(
        &self,
        dir: &Path,
        name: &str,
        verify: bool,
    ) -> std::result::Result<Db, FileError> {
        self.storage.open(&paths::existing(dir, name)?, verify)
    }

    // Core: wallet/wallet.cpp:3236 CWallet::Create
    fn read(&self, name: &str, mut db: Db) -> std::result::Result<Entry, String> {
        self.chain.init_message("Loading wallet…");
        let file = db.file().to_owned();
        let state = self
            .storage
            .migrate(&mut db)
            .map_err(LoadError::from)
            .and_then(|()| WalletState::load(db, &*self.chain))
            .map_err(|e| e.text(&file))?;
        let (open, closed) = channel();
        Ok(Entry {
            wallet: LoadedWallet::new(name, state, self.chain.clone(), open),
            closed,
        })
    }

    /// Tells the listeners of the wallet, then lists it.
    // Core: wallet/wallet.cpp:496-497
    fn publish(&self, entry: Entry, loading: Loading<'_>) -> Arc<dyn Wallet> {
        let wallet: Arc<dyn Wallet> = entry.wallet.clone();
        self.listeners.each(|listener| listener.loaded(&wallet));
        self.registry.add(entry);
        drop(loading);
        wallet
    }

    fn update_setting(&self, name: &str, load_on_startup: Option<bool>) -> Vec<String> {
        let _changing = lock(&self.settings);
        settings::update(&*self.chain, name, load_on_startup).into_iter().collect()
    }
}

/// The flags of a wallet made with `options`, unless Core or this program refuses to make it.
// Core: wallet/wallet.cpp:389-417, wallet/rpc/wallet.cpp:614
fn creation_flags(options: &CreateOptions) -> Result<u64> {
    let refused = |text: &str| Err(WalletError::Wallet(text.into()));
    let has_passphrase = options.passphrase.as_ref().is_some_and(|p| !p.as_bytes().is_empty());
    if options.external_signer && !options.disable_private_keys {
        return refused("Private keys must be disabled when using an external signer");
    }
    if has_passphrase && options.disable_private_keys {
        return refused(
            "Passphrase provided but private keys are disabled. A passphrase is only used to \
             encrypt private keys, so cannot be used for wallets with private keys disabled.",
        );
    }
    if options.external_signer && !options.descriptors {
        return refused("Descriptor support must be enabled when using an external signer");
    }
    if options.external_signer {
        return Err(WalletError::Misc(
            "The wallet does not have external signers yet (WL7).".into(),
        ));
    }
    if has_passphrase {
        return later("encryption", "9");
    }
    if !options.blank && !options.disable_private_keys {
        return match options.descriptors {
            true => later("new descriptor wallets with keys", "3"),
            false => later("new legacy wallets with keys", "8"),
        };
    }
    let chosen = [
        (options.disable_private_keys, flags::DISABLE_PRIVATE_KEYS),
        (options.blank, flags::BLANK_WALLET),
        (options.avoid_reuse, flags::AVOID_REUSE),
        (options.descriptors, flags::DESCRIPTORS),
    ];
    Ok(chosen.iter().filter(|(on, _)| *on).fold(0, |all, (_, flag)| all | flag))
}

/// Core's `HandleWalletError` for a file that did not open.
// Core: wallet/rpc/util.cpp:154
fn verification_failed(error: &FileError) -> WalletError {
    let text = format!("Wallet file verification failed. {error}");
    match error.status {
        // Core reports a directory without a data file as not found.
        Status::NotFound | Status::Core | Status::BadFormat => WalletError::NotFound(text),
        Status::Other => WalletError::Wallet(text),
    }
}

impl WalletLoader for WalletService {
    fn wallet_dir(&self) -> PathBuf {
        self.base().unwrap_or_default()
    }

    fn list_wallet_dir(&self) -> Result<Vec<String>> {
        let dir = self.base().map_err(|e| WalletError::Wallet(e.text))?;
        Ok(paths::list(&self.storage, &dir))
    }

    fn wallets(&self) -> Vec<Arc<dyn Wallet>> {
        self.registry.list().into_iter().map(|wallet| wallet as Arc<dyn Wallet>).collect()
    }

    fn get(&self, name: &str) -> Option<Arc<dyn Wallet>> {
        let wallet = self.registry.list().into_iter().find(|wallet| wallet.name() == name)?;
        Some(wallet)
    }

    fn create(&self, name: &str, opts: CreateOptions) -> Result<Loaded> {
        may_wait()?;
        let wallet_flags = creation_flags(&opts)?;
        let loading = self.registry.start_loading(name, true)?;
        let db = self
            .base()
            .and_then(|dir| {
                paths::check_path(&dir, name)?;
                let locator = self.chain.tip_locator();
                self.storage.create(&paths::join(&dir, name), |tx| {
                    Stored::create(tx, wallet_flags, &locator)
                })
            })
            .map_err(|e| WalletError::Wallet(format!("Wallet file verification failed. {e}")))?;
        let entry = self
            .read(name, db)
            .map_err(|text| WalletError::Wallet(format!("Wallet creation failed. {text}")))?;
        Ok(Loaded {
            wallet: self.publish(entry, loading),
            warnings: self.update_setting(name, opts.load_on_startup),
        })
    }

    fn load(&self, name: &str, load_on_startup: Option<bool>) -> Result<Loaded> {
        may_wait()?;
        let loading = self.registry.start_loading(name, false)?;
        let db = self
            .base()
            .and_then(|dir| self.open_existing(&dir, name, true))
            .map_err(|e| verification_failed(&e))?;
        let entry = self
            .read(name, db)
            .map_err(|text| WalletError::Wallet(format!("Wallet loading failed. {text}")))?;
        Ok(Loaded {
            wallet: self.publish(entry, loading),
            warnings: self.update_setting(name, load_on_startup),
        })
    }

    fn unload(
        &self,
        wallet: Arc<dyn Wallet>,
        load_on_startup: Option<bool>,
    ) -> Result<Vec<String>> {
        may_wait()?;
        // Core: wallet/rpc/wallet.cpp:777
        let Some((entry, _leaving)) = self.registry.remove(&wallet) else {
            return Err(WalletError::Misc("Requested wallet already unloaded".into()));
        };
        let warnings = self.update_setting(wallet.name(), load_on_startup);
        self.listeners.each(|listener| listener.unloading(wallet.name()));
        drop(wallet);
        let Entry {
            wallet,
            closed,
        } = entry;
        drop(wallet);
        // Nothing is ever sent: it returns when the wallet drops its end.
        let _ = closed.recv();
        Ok(warnings)
    }

    fn restore(
        &self,
        _backup: &Path,
        _name: &str,
        _load_on_startup: Option<bool>,
    ) -> Result<Loaded> {
        may_wait()?;
        later("a restore", "10")
    }

    fn import(&self, _name: &str, _plan: WalletImport) -> Result<ImportReport> {
        may_wait()?;
        later("the import of a plan", "10")
    }

    fn subscribe(&self, listener: Arc<dyn LoaderListener>) -> Subscription {
        self.listeners.add(listener)
    }

    fn notifications_for(&self, _name: &str) -> Option<Arc<dyn ChainNotifications>> {
        None
    }

    fn drain(&self) -> Result<()> {
        // No wallet gets events yet.
        Ok(may_wait()?)
    }
}
