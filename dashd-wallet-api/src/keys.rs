//! Lock state, secret keys, imports, descriptors and the HD chain.

use std::fmt;
use std::marker::PhantomData;

use bitcoin_hashes::hash160;
use dashd_lockedpool::Secure;
use secp256k1::{PublicKey, SecretKey};
use zeroize::{Zeroize as _, Zeroizing};

use crate::error::WalletError;
use crate::{KeyId, Script};

pub trait KeyOps {
    fn lock_state(&self) -> LockState;

    /// `EnsureWalletIsUnlocked` and its kin: whether the lock state allows `use_`.
    // Core: wallet/rpc/util.cpp:96
    fn require(&self, use_: KeyUse) -> Result<(), WalletError>;

    /// `nRelockTime`: 0 while locked.
    // Core: wallet/wallet.h:742
    fn unlocked_until(&self) -> i64;

    /// `GetSolvingProvider`: what is public about `script`, whether or not the wallet is locked
    /// or can spend it.
    // Core: wallet/wallet.cpp:4341
    fn solving_data(&self, script: &[u8]) -> Option<SolvingData>;

    /// `GetSigningProvider(script, include_private = true)` for the length of a call: `f` gets
    /// what is public about `scripts` and every secret key the wallet has for them, wiped when
    /// `f` returns or unwinds. Checks [`require`](Self::require) first when a script has a
    /// secret key in an encrypted wallet.
    // Core: wallet/scriptpubkeyman.cpp:2632
    fn with_signing_data(
        &self,
        scripts: &[&[u8]],
        use_: KeyUse,
        f: &mut dyn FnMut(&SigningData),
    ) -> Result<(), WalletError>;

    /// One secret key for the length of a call; Ok(false) when the wallet does not have it.
    fn with_key(
        &self,
        id: &KeyId,
        use_: KeyUse,
        f: &mut dyn FnMut(&WalletKey),
    ) -> Result<bool, WalletError>;

    /// `getPubKey`, with the key's origin.
    // Core: wallet/interfaces.cpp:236
    fn pubkey(&self, id: &KeyId) -> Option<PubKeyInfo>;

    /// `AddKeyPubKey` and the key's birth time, on a legacy wallet.
    // Core: wallet/scriptpubkeyman.cpp:866
    fn import_key(&mut self, key: &WalletKey, birth: Birth) -> Result<ImportOutcome, WalletError>;

    /// [`import_key`](Self::import_key) for many keys, all or nothing.
    fn import_keys(
        &mut self,
        keys: &mut dyn Iterator<Item = (WalletKey, Birth)>,
    ) -> Result<Vec<ImportOutcome>, WalletError>;

    /// `importpubkey`, on a legacy wallet.
    // Core: wallet/rpc/backup.cpp:417
    fn import_pubkey(&mut self, pubkey: &[u8], birth: Birth) -> Result<ImportOutcome, WalletError>;

    /// `importaddress`, on a legacy wallet; `p2sh` adds the script's P2SH form.
    // Core: wallet/rpc/backup.cpp:225
    fn import_script(
        &mut self,
        script: &[u8],
        p2sh: bool,
        birth: Birth,
    ) -> Result<Vec<ImportOutcome>, WalletError>;

    /// `AddCScript`, on a legacy wallet.
    // Core: wallet/scriptpubkeyman.cpp:1702
    fn add_redeem_script(&mut self, script: &[u8]) -> Result<(), WalletError>;

    /// `ImportScripts`.
    // Core: wallet/wallet.cpp:1936
    fn import_scripts(&mut self, scripts: &[&[u8]], timestamp: i64) -> Result<(), WalletError>;

    /// `ImportPubKeys`.
    // Core: wallet/wallet.cpp:1956
    fn import_pubkeys(
        &mut self,
        keys: &[PubKeyInfo],
        add_keypool: bool,
        internal: bool,
        timestamp: i64,
    ) -> Result<(), WalletError>;

    /// `ImportScriptPubKeys`; `label` is `None` where Core's `apply_label` is false.
    // Core: wallet/wallet.cpp:1966
    fn import_script_pubkeys(
        &mut self,
        label: Option<&str>,
        scripts: &[&[u8]],
        have_solving_data: bool,
        timestamp: i64,
    ) -> Result<(), WalletError>;

    /// `AddWalletDescriptor`, on a descriptor wallet.
    // Core: wallet/wallet.cpp:4610
    fn import_descriptor(
        &mut self,
        descriptor: &DescriptorImport,
    ) -> Result<ImportOutcome, WalletError>;

    /// `listdescriptors`; `with_secrets` gives the forms with secret keys, and the mnemonic and
    /// its passphrase for a descriptor made from them.
    // Core: wallet/rpc/backup.cpp:1978
    fn descriptors(
        &self,
        with_secrets: bool,
        f: &mut dyn FnMut(&DescriptorInfo, Option<Mnemonic<'_>>),
    ) -> Result<(), WalletError>;

    /// `HaveWatchOnly`; false for a descriptor wallet.
    // Core: wallet/scriptpubkeyman.cpp:1058
    fn have_watch_only(&self) -> bool;

    /// `GetHDChain`: `None` when the wallet is not HD.
    // Core: wallet/scriptpubkeyman.cpp:1823
    fn hd_info(&self) -> Option<HdInfo>;

    /// `sethdseed`; a random seed when `None`.
    // Core: wallet/rpc/wallet.cpp:862
    fn set_hd_seed(
        &mut self,
        seed: Option<&SecretBytes>,
        new_keypool: bool,
    ) -> Result<(), WalletError>;

    /// `upgradetohd`; a random mnemonic when `None`.
    // Core: wallet/rpc/wallet.cpp:320
    fn upgrade_to_hd(
        &mut self,
        mnemonic: Option<&SecretBytes>,
        passphrase: Option<&SecretBytes>,
    ) -> Result<(), WalletError>;

    /// The mnemonic and its passphrase for the length of a call; Ok(false) when there is none.
    // Core: wallet/rpc/backup.cpp:883 dumphdinfo
    fn with_mnemonic(
        &self,
        f: &mut dyn FnMut(&SecretBytes, &SecretBytes),
    ) -> Result<bool, WalletError>;
}

/// A mnemonic and its passphrase.
pub type Mnemonic<'a> = (&'a SecretBytes, &'a SecretBytes);

/// `IsCrypted`, `IsLocked` and `fOnlyMixingAllowed` in one.
// Core: wallet/wallet.cpp:4191, :4204, wallet/wallet.h:327
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LockState {
    Unencrypted,
    Locked,
    UnlockedMixingOnly,
    Unlocked,
}

/// What a secret key is wanted for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyUse {
    General,
    /// Mixing mode is enough.
    CoinJoin,
    /// Mixing mode is enough.
    KeyPoolTopUp,
    Export,
    MessageSign,
}

/// The public part of Core's `FlatSigningProvider`. A key whose origin the wallet does not know has
/// none.
// Core: script/signingprovider.h:47
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SolvingData {
    pub redeem_scripts: Vec<Script>,
    pub pubkeys: Vec<PubKeyInfo>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PubKeyInfo {
    /// 33 or 65 bytes.
    pub pubkey: Vec<u8>,
    pub origin: Option<KeyOrigin>,
}

/// Core's `KeyOriginInfo`.
// Core: script/keyorigin.h:12
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyOrigin {
    pub fingerprint: [u8; 4],
    pub path: Vec<u32>,
}

/// What [`KeyOps::with_signing_data`] lends its closure.
#[derive(Debug)]
pub struct SigningData {
    pub public: SolvingData,
    keys: Vec<WalletKey>,
}

impl SigningData {
    pub fn new(public: SolvingData, keys: Vec<WalletKey>) -> SigningData {
        SigningData {
            public,
            keys,
        }
    }

    pub fn key(&self, id: &KeyId) -> Option<&WalletKey> {
        self.keys.iter().find(|key| key.key_id() == *id)
    }
}

/// Core's `CKey`: a valid secret key, in locked memory. It cannot be cloned, printed, serialized
/// or sent to another thread.
// Core: key.h:32
pub struct WalletKey {
    secret: Secure<32>,
    pubkey: Vec<u8>,
    _not_send: PhantomData<*const ()>,
}

impl WalletKey {
    /// `None` when `secret` is not a valid key.
    // Core: key.h:99
    pub fn new(secret: Secure<32>, compressed: bool) -> Option<WalletKey> {
        let mut bytes = *secret;
        let key = SecretKey::from_secret_bytes(bytes);
        bytes.zeroize();
        let mut key = key.ok()?;
        let public = PublicKey::from_secret_key(&key);
        key.non_secure_erase();
        let pubkey = if compressed {
            public.serialize().to_vec()
        } else {
            public.serialize_uncompressed().to_vec()
        };
        Some(WalletKey {
            secret,
            pubkey,
            _not_send: PhantomData,
        })
    }

    pub fn secret(&self) -> &Secure<32> {
        &self.secret
    }

    /// `IsCompressed`: how the public key is serialized.
    pub fn compressed(&self) -> bool {
        self.pubkey.len() == 33
    }

    /// `GetPubKey`, 33 or 65 bytes.
    pub fn pubkey(&self) -> &[u8] {
        &self.pubkey
    }

    /// `GetPubKey().GetID()`.
    pub fn key_id(&self) -> KeyId {
        hash160::Hash::hash(&self.pubkey).to_byte_array()
    }
}

impl fmt::Debug for WalletKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("WalletKey(..)")
    }
}

/// Core's `SecureString`: a passphrase, a mnemonic or a seed, wiped when dropped. It cannot be
/// cloned, printed or serialized.
// Core: support/allocators/secure.h:59
pub struct SecretBytes(Zeroizing<Vec<u8>>);

impl SecretBytes {
    /// Takes `bytes` without copying them.
    pub fn new(bytes: Vec<u8>) -> SecretBytes {
        SecretBytes(Zeroizing::new(bytes))
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

impl fmt::Debug for SecretBytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretBytes(..)")
    }
}

/// When a key or script was first used: how far back a rescan for it goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Birth {
    Genesis,
    Time(i64),
    Height(i32),
}

/// What an import changed, with the scripts now watched.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ImportOutcome {
    Added(Vec<Script>),
    /// A watch-only entry became spendable.
    Upgraded(Vec<Script>),
    AlreadyPresent,
}

/// One entry of `importdescriptors`. Not `Debug`, since it may contain secret keys.
// Core: wallet/rpc/backup.cpp:1681
#[derive(Clone, PartialEq, Eq)]
pub struct DescriptorImport {
    /// With or without secret keys.
    pub descriptor: String,
    pub active: bool,
    pub internal: bool,
    pub range: Option<(i32, i32)>,
    pub next_index: Option<i32>,
    pub timestamp: Birth,
    pub label: Option<String>,
}

/// One entry of `listdescriptors`. Not `Debug`, since it may contain secret keys.
// Core: wallet/rpc/backup.cpp:1978
#[derive(Clone, PartialEq, Eq)]
pub struct DescriptorInfo {
    pub descriptor: String,
    pub timestamp: i64,
    pub active: bool,
    /// `None` for a descriptor that is not active.
    pub internal: Option<bool>,
    pub range: Option<(i32, i32)>,
    pub next_index: Option<i32>,
    /// It is the wallet's CoinJoin descriptor.
    pub coinjoin: bool,
}

/// Core's `CHDChain`, without its secrets.
// Core: wallet/hdchain.h:23
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HdInfo {
    /// `GetID`, in memory order: `hdchainid` prints it reversed.
    pub chain_id: [u8; 32],
    /// By index; `None` for an account the chain does not have.
    pub accounts: Vec<Option<HdAccount>>,
}

/// Core's `CHDAccount`.
// Core: wallet/hdchain.h:12
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HdAccount {
    pub external_index: u32,
    pub internal_index: u32,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Fails to compile when `$ty` implements any `$bound`: the call is then ambiguous.
    macro_rules! assert_not_impl {
        ($ty:ty: $($bound:path),+) => {$(
            const _: fn() = || {
                trait AmbiguousIfImpl<A> {
                    fn item() {}
                }
                impl<T: ?Sized> AmbiguousIfImpl<()> for T {}
                struct Implemented;
                impl<T: ?Sized + $bound> AmbiguousIfImpl<Implemented> for T {}
                let _ = <$ty as AmbiguousIfImpl<_>>::item;
            };
        )+};
    }

    assert_not_impl!(WalletKey: Clone, Send, Sync, serde::Serialize, serde::de::DeserializeOwned);
    assert_not_impl!(SigningData: Clone, Send, Sync, serde::Serialize, serde::de::DeserializeOwned);
    assert_not_impl!(SecretBytes: Clone, serde::Serialize, serde::de::DeserializeOwned);

    #[test]
    fn secret_types_print_no_bytes() {
        let key = WalletKey::new(Secure::from_slice(&[7; 32]), true).unwrap();
        assert_eq!(format!("{key:?}"), "WalletKey(..)");
        assert_eq!(format!("{:?}", SecretBytes::new(vec![7; 4])), "SecretBytes(..)");
    }

    /// The key 1, whose public key is the curve's generator.
    #[test]
    fn a_wallet_key_has_its_public_key_and_refuses_an_invalid_secret() {
        let mut one = [0; 32];
        one[31] = 1;
        let compressed = WalletKey::new(Secure::from_slice(&one), true).unwrap();
        let full = WalletKey::new(Secure::from_slice(&one), false).unwrap();
        assert!(compressed.compressed() && !full.compressed());
        assert_eq!(compressed.pubkey()[1..], secp256k1::constants::GENERATOR_X);
        assert_eq!(full.pubkey()[1..33], secp256k1::constants::GENERATOR_X);

        let (id, other) = (compressed.key_id(), full.key_id());
        let data = SigningData::new(SolvingData::default(), vec![compressed]);
        assert_eq!(data.key(&id).unwrap().secret()[..], one);
        assert!(data.key(&other).is_none());

        assert!(WalletKey::new(Secure::zeroed(), true).is_none());
        assert!(WalletKey::new(Secure::from_slice(&[0xff; 32]), true).is_none());
    }
}
