//! What a wallet does with its legacy keys.

use dashd_wallet_api::{SecretBytes, WalletError, WalletKey, flags};

use super::*;
use crate::Result;
use crate::keys::Keystore;
use crate::scripts::UsedScript;
use crate::state::{Place, WalletState};

impl WalletState {
    /// The secret key of a key in the wallet.
    pub fn legacy_secret(&self, id: &KeyId) -> Result<Option<WalletKey>> {
        let Some((legacy, key)) = self.legacy().and_then(|all| Some((all, all.key(id)?))) else {
            return Ok(None);
        };
        let secret = match legacy.hd_path(key) {
            Some(path) => self.keys().derived_key(&path),
            None => self.keys().loose_key(id)?,
        };
        match secret {
            Some(secret) if secret.pubkey() == key.pubkey => Ok(Some(secret)),
            _ => Err(WalletError::Wallet("Wallet corrupted".into())),
        }
    }

    /// One write, which counts as an import when it adds scripts.
    fn import<T>(&mut self, f: impl FnOnce(&mut WalletState) -> Result<T>) -> Result<T> {
        self.write(|state| {
            let before = state.legacy().map(LegacyKeys::generation);
            let out = f(state)?;
            if state.legacy().map(LegacyKeys::generation) != before {
                state.note_import();
            }
            Ok(out)
        })
    }

    /// `ImportPrivKeys`: takes the secret keys, each with its birth time.
    pub fn import_secrets(&mut self, keys: Vec<(WalletKey, i64)>) -> Result<Vec<ImportOutcome>> {
        let public: Vec<_> =
            keys.iter().map(|(key, time)| (key.pubkey().to_vec(), *time)).collect();
        let secrets = keys.into_iter().map(|(key, _)| key).collect();
        self.import(|state| state.change_legacy(secrets, |legacy, _| legacy.import_keys(public)))
    }

    /// Runs `f`, one of the imports without secret keys.
    pub fn import_public(&mut self, f: impl FnOnce(&mut LegacyKeys) -> Change) -> Result<()> {
        self.import(|state| state.change_legacy(Vec::new(), |legacy, _| ((), f(legacy))))
    }

    /// `ImportScripts` and `AddCScript`.
    pub fn import_redeem_scripts(&mut self, scripts: &[&[u8]], created: i64) -> Result<()> {
        self.import(|state| {
            state.change_legacy(Vec::new(), |legacy, _| {
                match legacy.import_scripts(scripts, created) {
                    Ok(change) => (Ok(()), change),
                    Err(e) => (Err(WalletError::Wallet(e.to_string())), Change::default()),
                }
            })?
        })
    }

    pub fn legacy_top_up(&mut self, size: u32) -> Result<bool> {
        let now = self.now();
        self.write(|state| {
            state.change_legacy(Vec::new(), |legacy, new| match legacy.top_up(size, now, new) {
                Ok(change) => (true, change),
                Err(_) => (false, Change::default()),
            })
        })
    }

    pub fn legacy_hand_out(&mut self, internal: bool) -> Result<(Place, Script)> {
        let (size, now) = (self.params.keypool, self.now());
        self.write(|state| {
            state.change_legacy(Vec::new(), |legacy, new| {
                match legacy.reserve(internal, size, now, new) {
                    Ok((index, key, change)) => {
                        (Ok((Place::Legacy(index), p2pkh(&key.id))), change)
                    }
                    Err(e) => (Err(WalletError::KeypoolRanOut(e.to_string())), Change::default()),
                }
            })?
        })
    }

    /// [`use_script`](Self::use_script) of a legacy wallet.
    pub fn use_legacy_script(
        &mut self,
        script: &[u8],
        time: Option<i64>,
    ) -> Result<Vec<UsedScript>> {
        let (size, now) = (self.params.keypool, self.now());
        let (passed, topped_up) = self.change_legacy(Vec::new(), |legacy, new| {
            let used = legacy.mark_used(script, time, size, now, new);
            ((used.addresses, used.top_up), used.change)
        })?;
        if let Err(e) = topped_up {
            tracing::info!("The key pool could not be topped up: {e}");
        }
        let used = passed.into_iter().map(|(script, internal)| UsedScript {
            script,
            internal: Some(internal),
        });
        Ok(used.collect())
    }

    /// `NewKeyPool`.
    // Core: wallet/scriptpubkeyman.cpp:1425
    pub fn new_keypool(&mut self) -> Result<()> {
        if self.flags() & flags::DISABLE_PRIVATE_KEYS != 0 {
            return Ok(());
        }
        let (size, now) = (self.params.keypool, self.now());
        self.write(|state| {
            // A failed top-up leaves the pool empty; Core's callers ignore that.
            let _ = state.change_legacy(Vec::new(), |legacy, new| {
                let (change, top_up) = legacy.new_key_pool(size, now, new);
                (top_up, change)
            })?;
            state.notify(|wallet, l| l.keypool_replaced(wallet));
            Ok(())
        })
    }

    /// `AddHDChainSingle`, for a wallet without a chain: that of `keys`' seed. A `seed` that did
    /// not come from a mnemonic is stored. Then it makes the key pool anew, `new_pools` times.
    // Core: wallet/scriptpubkeyman.cpp:464
    pub fn add_hd_chain(
        &mut self,
        keys: Keystore,
        seed: Option<&SecretBytes>,
        new_pools: u32,
    ) -> Result<()> {
        self.import(|state| {
            let chain = HdChain::of(&keys, seed, state.params.coin_type)
                .ok_or_else(|| WalletError::Misc("AddHDChainSingle failed".into()))?;
            state.replace_keys(keys)?;
            if let Some(seed) = seed {
                state.change(|conn| rows::put_seed(conn, seed))?;
            }
            state.change_legacy(Vec::new(), |legacy, _| ((), legacy.set_chain(chain)))?;
            for _ in 0..new_pools {
                state.new_keypool()?;
            }
            Ok(())
        })
    }
}
