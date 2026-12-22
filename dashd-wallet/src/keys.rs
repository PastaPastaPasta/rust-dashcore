//! The wallet's secret keys, which key-wallet holds. No other file of this crate names its types or
//! `dashcore`'s: a test searches for them.

use dash_params::{ChainSetup, Network as Chain};
use dash_signing::key_io::{Destination, ExtKey, ExtPubKey, Key, hash160};
use dash_signing::secret::{SecretBytes as KeyBytes, SecretMemory};
use dashd_lockedpool::Secure;
use dashd_random::{get_rand_bytes, get_strong_rand_bytes};
use dashd_wallet_api::{HdSecrets, KeyId, Pool, SecretBytes, WalletError, WalletKey, flags};
use key_wallet::crypto::SecretUse;
use key_wallet::dashcore::ecdsa::EcdsaSecretKey;
use key_wallet::dashcore::{PrivateKey, ScriptBuf};
use key_wallet::mnemonic::{
    DashCoreMnemonic, MnemonicError, WalletMnemonic, core_check_passphrase,
};
use key_wallet::wallet::WalletType;
use key_wallet::wallet::file::{EntryPart, EntrySecret, WalletParts};
use key_wallet::wallet::imported::ImportBirth;
use key_wallet::wallet::initialization::WalletAccountCreationOptions;
use key_wallet::{
    AccountCollection, ChildNumber, DerivationPath, ExtendedPrivKey, ExtendedPubKey, Network,
    Passphrase, Wallet,
};
use rusqlite::Connection;
use zeroize::Zeroizing;

use crate::Result;
use crate::stored::LoadError;

/// The locked pool, for the secret keys that descriptors derive.
pub(crate) static KEY_MEMORY: SecretMemory = SecretMemory {
    key: || Box::new(Secure::<32>::zeroed()),
    hash: || Box::new(Secure::<64>::zeroed()),
};

/// The seed of a new wallet, as the node's options give it.
// Core: wallet/init.cpp:111-116
pub struct HdDefaults {
    /// `-usehd`, when it is set. Without it a new legacy wallet has an HD chain.
    pub use_hd: Option<bool>,
    /// `-hdseed`, when it is set: hex, for a legacy wallet.
    pub seed: Option<SecretBytes>,
    /// `-mnemonic`; when empty, the wallet gets a random one.
    pub mnemonic: SecretBytes,
    /// `-mnemonicpassphrase`.
    pub passphrase: SecretBytes,
    /// `-mnemonicbits`.
    pub mnemonic_bits: u32,
    /// `-allow-deprecated-long-mnemonics`.
    pub allow_long_passphrase: bool,
}

impl Default for HdDefaults {
    fn default() -> Self {
        HdDefaults {
            use_hd: None,
            seed: None,
            mnemonic: SecretBytes::new(Vec::new()),
            passphrase: SecretBytes::new(Vec::new()),
            mnemonic_bits: 128,
            allow_long_passphrase: false,
        }
    }
}

impl HdDefaults {
    // Core: wallet/wallet.cpp:415-423
    pub(crate) fn check_passphrase(&self) -> Result<()> {
        check_passphrase(self.passphrase.as_bytes(), self.allow_long_passphrase)
            .map_err(WalletError::Wallet)
    }
}

/// What Core says about a mnemonic passphrase that is too long for a new seed.
pub(crate) fn check_passphrase(
    passphrase: &[u8],
    allow_long: bool,
) -> std::result::Result<(), String> {
    core_check_passphrase(passphrase, allow_long).map_err(|e| e.to_string())
}

/// `MakeNewKey`: a new random key.
pub(crate) fn random_key() -> WalletKey {
    loop {
        let mut secret = Secure::<32>::zeroed();
        get_strong_rand_bytes(&mut secret);
        // None is for a number that is no key.
        if let Some(key) = WalletKey::new(secret, true) {
            return key;
        }
    }
}

/// The error of Core's function `place`.
pub(crate) fn invalid_mnemonic(place: &str) -> WalletError {
    WalletError::Misc(format!("{place}: invalid mnemonic"))
}

/// `given`, or a random mnemonic when that is empty.
fn mnemonic(given: &[u8], bits: u32) -> std::result::Result<DashCoreMnemonic, MnemonicError> {
    if !given.is_empty() {
        return DashCoreMnemonic::parse(given);
    }
    if !bits.is_multiple_of(32) || !(128..=256).contains(&bits) {
        return Err(MnemonicError::Bits(bits));
    }
    let mut entropy = Secure::<32>::zeroed();
    get_strong_rand_bytes(&mut entropy);
    DashCoreMnemonic::from_entropy(&entropy[..bits as usize / 8])
}

fn network(params: &ChainSetup) -> Network {
    match params.network {
        Chain::Main => Network::Mainnet,
        Chain::Testnet3 => Network::Testnet,
        Chain::Devnet => Network::Devnet,
        Chain::Regtest => Network::Regtest,
    }
}

fn xpub(key: &ExtendedPubKey) -> Option<ExtPubKey> {
    let bytes = key.encode_32();
    ExtPubKey::decode(bytes[4..].try_into().expect("74 bytes after the version"))
}

pub(crate) struct Keystore {
    wallet: Wallet,
    /// The master key, for a wallet with a seed.
    master: Option<(KeyId, ExtPubKey)>,
}

impl Keystore {
    fn of(wallet: Wallet) -> Option<Keystore> {
        let master = match wallet.root_extended_pub_key() {
            Ok(root) => {
                let key = xpub(&root.to_extended_pub_key(wallet.network))?;
                Some((hash160(&key.pubkey.serialize()), key))
            }
            Err(_) => None,
        };
        Some(Keystore {
            wallet,
            master,
        })
    }

    /// The keystore of a new wallet that has no seed, and never a secret key if `watch_only`.
    pub fn empty(watch_only: bool, params: &ChainSetup) -> Keystore {
        let mut id = [0; 32];
        get_rand_bytes(&mut id);
        let network = network(params);
        Keystore {
            wallet: if watch_only {
                Wallet::new_watch_only(network, id, AccountCollection::new())
            } else {
                Wallet::new_seedless_with_id(network, id)
            },
            master: None,
        }
    }

    /// The keys of this wallet, which has no seed, with that of a mnemonic, or of a random one
    /// when it is empty. `None` when Core refuses the mnemonic.
    /// [`check_passphrase`](HdDefaults::check_passphrase) comes first.
    // Core: wallet/wallet.cpp:4465-4483, wallet/hdchain.cpp:62
    pub fn with_mnemonic(&self, given: &[u8], passphrase: &[u8], bits: u32) -> Option<Keystore> {
        self.with_loose_keys(Wallet::from_mnemonic_with_passphrase(
            WalletMnemonic::DashCore(mnemonic(given, bits).ok()?),
            Passphrase::from_slice(passphrase),
            self.wallet.network,
            accounts(),
        ))
    }

    /// The same with a seed of any length. Only its master key is kept: the caller stores the seed
    /// itself.
    // Core: wallet/hdchain.cpp:127
    pub fn with_seed(&self, seed: &[u8]) -> Option<Keystore> {
        let master = ExtKey::from_seed(seed, &KEY_MEMORY)?;
        let chain_code: [u8; 32] =
            master.neuter().encode()[9..41].try_into().expect("a chain code has 32 bytes");
        let master = ExtendedPrivKey {
            network: self.wallet.network,
            depth: 0,
            parent_fingerprint: Default::default(),
            child_number: ChildNumber::from(0),
            private_key: EcdsaSecretKey::from_bytes(master.secret.bytes()).ok()?,
            chain_code: chain_code.into(),
        };
        self.with_loose_keys(Wallet::from_extended_key(master, accounts()))
    }

    /// `new` with the loose keys of this wallet.
    fn with_loose_keys(&self, new: key_wallet::Result<Wallet>) -> Option<Keystore> {
        // The new wallet's part has its mnemonic: nothing may fail once it is there.
        let entries = self.wallet.to_parts().ok()?.entries;
        let parts = WalletParts {
            core: new.ok()?.core_part().ok()?,
            entries,
        };
        Wallet::from_parts(parts).ok().and_then(Keystore::of)
    }

    #[cfg(test)]
    pub fn swap_accounts(&mut self, other: &mut Keystore) {
        std::mem::swap(&mut self.wallet.accounts, &mut other.wallet.accounts);
    }

    pub fn write(&self, conn: &Connection) -> rusqlite::Result<()> {
        // key-wallet's own error stays here: nothing says that it has no key data.
        let core = self.wallet.core_part().map(Zeroizing::new).map_err(|_| {
            rusqlite::Error::ToSqlConversionFailure("the keystore cannot be encoded".into())
        })?;
        conn.execute("INSERT OR REPLACE INTO keystore (id, core) VALUES (1, ?1)", (&core[..],))
            .map(drop)
    }

    pub fn read(conn: &Connection, wallet_flags: u64) -> std::result::Result<Keystore, LoadError> {
        let mut statement = conn.prepare("SELECT script, public, secret FROM imported")?;
        let count: u32 = conn.query_row("SELECT count(*) FROM imported", (), |row| row.get(0))?;
        // A vector that grows leaves copies of the secret keys behind.
        let mut entries = Vec::with_capacity(count as usize);
        let mut rows = statement.query(())?;
        while let Some(row) = rows.next()? {
            let secret = row.get_ref(2)?.as_blob().map_err(rusqlite::Error::from)?.try_into();
            entries.push(EntryPart {
                script: ScriptBuf::from_bytes(row.get(0)?),
                public: row.get(1)?,
                // A wrong length is refused with the entry.
                secret: secret.map(Zeroizing::new).map_or(EntrySecret::None, EntrySecret::Plain),
            });
        }
        let wallet = conn.query_row("SELECT core FROM keystore WHERE id = 1", (), |row| {
            let core = row.get_ref(0)?.as_blob()?.to_vec();
            // It wipes `core`.
            Ok(Wallet::from_parts(WalletParts {
                core,
                entries,
            }))
        })?;
        let keys = wallet.ok().and_then(Keystore::of).ok_or(LoadError::Corrupt)?;
        if keys.is_watch_only() != (wallet_flags & flags::DISABLE_PRIVATE_KEYS != 0) {
            return Err(LoadError::Corrupt);
        }
        Ok(keys)
    }

    /// The master key's public half: `None` for a wallet without a seed.
    pub fn master(&self) -> Option<&ExtPubKey> {
        self.master.as_ref().map(|(_, key)| key)
    }

    /// Whether it never has secret keys.
    pub fn is_watch_only(&self) -> bool {
        matches!(self.wallet.wallet_type, WalletType::WatchOnly)
    }

    /// Whether the master key is that of `seed`.
    pub fn is_from_seed(&self, seed: &[u8]) -> bool {
        let master = ExtKey::from_seed(seed, &KEY_MEMORY).map(|key| key.neuter().encode());
        master.is_some() && master == self.master().map(ExtPubKey::encode)
    }

    /// The account that the keys of one of the wallet's own pools are in.
    pub fn account(&self, pool: Pool) -> Option<ExtPubKey> {
        let account = match pool {
            Pool::External | Pool::Internal => self.wallet.get_bip44_account(0),
            Pool::CoinJoin => self.wallet.get_coinjoin_account(0),
        }?;
        xpub(&account.account_xpub)
    }

    /// The secret key with this id, for [`FindKey`](crate::spk::descriptor::FindKey). A wallet has
    /// one of its own, the master key: the descriptors derive the others from it.
    pub fn key(&self, id: &KeyId) -> Option<Key> {
        self.master.as_ref().filter(|(master, _)| master == id)?;
        let master = self.wallet.derive_extended_private_key(&DerivationPath::master()).ok()?;
        Some(Key {
            secret: KeyBytes::new(&master.private_key.to_bytes(), &KEY_MEMORY)?,
            compressed: true,
        })
    }

    /// The public key at a path from the master key.
    pub fn derived_xpub(&self, path: &[u32]) -> Option<ExtPubKey> {
        let path: Vec<_> = path.iter().map(|step| ChildNumber::from(*step)).collect();
        xpub(&self.wallet.derive_extended_public_key(&DerivationPath::from(path)).ok()?)
    }

    /// The secret key at a path from the master key.
    pub fn derived_key(&self, path: &[u32]) -> Option<WalletKey> {
        let path: Vec<_> = path.iter().map(|step| ChildNumber::from(*step)).collect();
        let key = self.wallet.derive_extended_private_key(&DerivationPath::from(path)).ok()?;
        WalletKey::new(Secure::from_slice(&key.private_key.to_bytes()[..]), true)
    }

    /// The public keys of the loose keys.
    pub fn loose_pubkeys(&self) -> impl Iterator<Item = Vec<u8>> {
        self.wallet.imported().entries().filter_map(|entry| Some(entry.pubkey()?.to_bytes()))
    }

    /// Takes loose keys that are not here yet: all of them or none.
    pub fn import(&mut self, keys: &[WalletKey]) -> Result<()> {
        // A wallet that never has secret keys refuses the call.
        if keys.is_empty() {
            return Ok(());
        }
        // A vector of them would leave copies of the secret keys behind.
        let network = self.wallet.network;
        let items = keys.iter().map(|key| {
            let key = PrivateKey {
                compressed: key.compressed(),
                network,
                inner: EcdsaSecretKey::from_bytes(key.secret()).expect("the key is valid"),
            };
            // The row has the time.
            (key, None, ImportBirth::Genesis)
        });
        let done = self.wallet.import_private_keys(items);
        done.map(drop).map_err(|_| WalletError::Misc("the wallet cannot take a secret key".into()))
    }

    /// Drops a loose key.
    pub fn forget(&mut self, id: &KeyId) {
        // It is Ok in every wallet that took the key.
        let _ = self.wallet.remove_imported(&loose_script(id));
    }

    /// Err when the stored key is not that of its address.
    pub fn loose_key(&self, id: &KeyId) -> Result<Option<WalletKey>> {
        let script = loose_script(id);
        let found = self.wallet.imported_signing_key(&script, SecretUse::Export);
        let secret = found.map_err(|_| WalletError::Wallet("Wallet corrupted".into()))?;
        let pubkey = self.wallet.imported().get(&script).and_then(|entry| entry.pubkey());
        Ok(secret.zip(pubkey).and_then(|(secret, pubkey)| {
            WalletKey::new(Secure::from_slice(&secret[..]), pubkey.compressed)
        }))
    }

    /// Writes a loose key.
    pub fn write_loose(&self, conn: &Connection, id: &KeyId, birth: i64) -> rusqlite::Result<()> {
        let part = self.wallet.entry_part(&loose_script(id)).ok().flatten();
        let Some(EntryPart {
            script,
            public,
            secret: EntrySecret::Plain(secret),
        }) = part
        else {
            return Err(rusqlite::Error::ToSqlConversionFailure("no such key".into()));
        };
        conn.prepare_cached(
            "INSERT OR REPLACE INTO imported (script, public, secret, birth) VALUES (?1, ?2, ?3, ?4)",
        )?
        .execute((script.as_bytes(), public, &secret[..], birth))
        .map(drop)
    }

    /// `GetMnemonicString`: the mnemonic and its passphrase.
    // Core: wallet/scriptpubkeyman.cpp:3025
    pub fn mnemonic(&self) -> Option<(SecretBytes, SecretBytes)> {
        let WalletType::MnemonicWithPassphrase {
            mnemonic: WalletMnemonic::DashCore(mnemonic),
            passphrase,
            ..
        } = &self.wallet.wallet_type
        else {
            return None;
        };
        let copy = |bytes: &[u8]| SecretBytes::new(bytes.to_vec());
        Some((copy(mnemonic.phrase().expose()), copy(passphrase.expose())))
    }

    /// The seed and what it was made from. `None` for a wallet of [`with_seed`](Self::with_seed)
    /// or without a seed.
    pub fn hd_secrets(&self) -> Option<HdSecrets> {
        let (mnemonic, passphrase) = self.mnemonic()?;
        Some(HdSecrets {
            seed: SecretBytes::new(self.wallet.wallet_seed_bytes()?.to_vec()),
            mnemonic,
            passphrase,
        })
    }
}

/// The accounts of a wallet with a seed: the first BIP44 one and the CoinJoin one.
fn accounts() -> WalletAccountCreationOptions {
    WalletAccountCreationOptions::SpecificAccounts(
        [0].into(),
        [].into(),
        [0].into(),
        [].into(),
        [].into(),
        None,
    )
}

/// The script that key-wallet has a key under.
fn loose_script(id: &KeyId) -> ScriptBuf {
    ScriptBuf::from_bytes(Destination::PkHash(*id).script())
}
