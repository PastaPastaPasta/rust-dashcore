//! The wallet's secret keys, which key-wallet holds. No other file of this crate names its types or
//! `dashcore`'s: a test searches for them.

use dash_params::{ChainSetup, Network as Chain};
use dash_signing::key_io::{ExtPubKey, Key, hash160};
use dash_signing::secret::{SecretBytes as KeyBytes, SecretMemory};
use dashd_lockedpool::Secure;
use dashd_random::{get_rand_bytes, get_strong_rand_bytes};
use dashd_wallet_api::{KeyId, Pool, SecretBytes, WalletError, flags};
use key_wallet::mnemonic::{
    DashCoreMnemonic, MnemonicError, WalletMnemonic, core_check_passphrase,
};
use key_wallet::wallet::WalletType;
use key_wallet::wallet::file::WalletParts;
use key_wallet::wallet::initialization::WalletAccountCreationOptions;
use key_wallet::{
    AccountCollection, ChildIndex, DerivationPath, ExtendedPubKey, Network, Passphrase, Wallet,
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
    /// `-mnemonic`; when empty, each wallet gets a random one.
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
        core_check_passphrase(self.passphrase.as_bytes(), self.allow_long_passphrase)
            .map_err(|e| WalletError::Wallet(e.to_string()))
    }

    fn mnemonic(&self) -> std::result::Result<DashCoreMnemonic, MnemonicError> {
        let given = self.mnemonic.as_bytes();
        if !given.is_empty() {
            return DashCoreMnemonic::parse(given);
        }
        if !self.mnemonic_bits.is_multiple_of(32) || !(128..=256).contains(&self.mnemonic_bits) {
            return Err(MnemonicError::Bits(self.mnemonic_bits));
        }
        let mut entropy = Secure::<32>::zeroed();
        get_strong_rand_bytes(&mut entropy);
        DashCoreMnemonic::from_entropy(&entropy[..self.mnemonic_bits as usize / 8])
    }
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

    /// The keys of a new wallet with a seed. [`check_passphrase`](HdDefaults::check_passphrase)
    /// comes first.
    // Core: wallet/wallet.cpp:4465-4483
    pub fn new(hd: &HdDefaults, params: &ChainSetup) -> Result<Keystore> {
        // Without the reason, as in Core.
        let invalid =
            || WalletError::Misc("SetupDescriptorScriptPubKeyMans: invalid mnemonic".into());
        let mnemonic = hd.mnemonic().map_err(|_| invalid())?;
        let accounts = WalletAccountCreationOptions::SpecificAccounts(
            [ChildIndex::ZERO].into(),
            [].into(),
            [ChildIndex::ZERO].into(),
            [].into(),
            [].into(),
            None,
        );
        Wallet::from_mnemonic_with_passphrase(
            WalletMnemonic::DashCore(mnemonic),
            Passphrase::from_slice(hd.passphrase.as_bytes()),
            network(params),
            accounts,
        )
        .ok()
        .and_then(Keystore::of)
        .ok_or_else(invalid)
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
        let wallet = conn.query_row("SELECT core FROM keystore WHERE id = 1", (), |row| {
            let core = row.get_ref(0)?.as_blob()?.to_vec();
            // It wipes `core`.
            Ok(Wallet::from_parts(WalletParts {
                core,
                entries: Vec::new(),
            }))
        })?;
        let keys = wallet.ok().and_then(Keystore::of).ok_or(LoadError::Corrupt)?;
        let watch_only = matches!(keys.wallet.wallet_type, WalletType::WatchOnly);
        if watch_only != (wallet_flags & flags::DISABLE_PRIVATE_KEYS != 0) {
            return Err(LoadError::Corrupt);
        }
        Ok(keys)
    }

    /// The master key's public half: `None` for a wallet without a seed.
    pub fn master(&self) -> Option<&ExtPubKey> {
        self.master.as_ref().map(|(_, key)| key)
    }

    /// The account that the keys of one of the wallet's own pools are in.
    pub fn account(&self, pool: Pool) -> Option<ExtPubKey> {
        let account = match pool {
            Pool::External | Pool::Internal => self.wallet.get_bip44_account(ChildIndex::ZERO),
            Pool::CoinJoin => self.wallet.get_coinjoin_account(ChildIndex::ZERO),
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
}
