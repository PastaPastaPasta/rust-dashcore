//! The wallet file: the versioned envelope v1. The legacy bincode layout, which older builds
//! wrote when it could hold the wallet, is only read.
//!
//! Envelope v1, all integers little-endian:
//!
//! ```text
//! 0xFF ‖ "KWW" ‖ version u8 = 1 ‖ flags u8
//!      ‖ len u32 ‖ core: the wallet's fields, legacy layout with the places of all accounts,
//!                       envelope wallet-type tags
//!      ‖ len u32 ‖ imported public entries
//!      ‖ len u32 ‖ imported secrets
//!      ‖ count u32 ‖ count × (len u32 ‖ sealed record)
//!      ‖ end of input
//! ```
//!
//! The leading `0xFF` is not a valid start of the legacy layout (its first field is
//! the `Network` enum, whose varint tag is small), so a legacy reader fails on an
//! envelope instead of misreading it.
//!
//! - Core: older builds without the feature `eddsa`, or without it and `bls`, left out the places
//!   of those accounts. These files are read too: in the layout with the fewest places that takes
//!   the whole core with each account in its own place.
//! - Flag bit 0: the wallet keeps a given ID instead of deriving it from its root key.
//! - Imported public entries: one after another (`PublicEntry` in `wallet/codec.rs`), in
//!   ascending order of the script each is stored under.
//! - Imported secrets: the 32 bytes of each secret key, in the order of their entries.
//! - Sealed records: in an encrypted wallet, that of each imported secret key takes the place
//!   of the secret, in the same order. The wallet's own sealed secret is in the core.
//!
//! A reader that meets an unknown version, flag or record, or trailing bytes refuses the
//! whole file; nothing is skipped.
//!
//! The legacy layout is the `bincode` encoding of a [`Wallet`]. It has no version, and the places
//! for the accounts with BLS and Ed25519 keys only if the build that wrote it had `bls` and
//! `eddsa`. It is read as the core is, in the layout with the fewest places that fits.
//!
//! [`WalletParts`] is the same file cut up, for a database.

use bincode::config::{self, Configuration, LittleEndian, Varint};
use bincode::enc::write::SizeWriter;
use bincode::error::{DecodeError, EncodeError};
use bincode::Decode;

use dashcore::ScriptBuf;
use zeroize::Zeroizing;

use super::account_check::are_in_place;
use super::codec::{EnvelopeCore, LegacyWallet, OtherKeys, PublicEntry, NOT_IN_THIS_BUILD};
use super::encrypted::SecretKind;
use super::imported::{ImportedEntry, ImportedSecret};
use super::{Wallet, WalletType};
use crate::crypto::{CryptoError, RecordKind, SealedRecord};
use crate::Error;

const MAGIC: [u8; 4] = [0xFF, b'K', b'W', b'W'];
const VERSION: u8 = 1;
/// Magic, version and flags.
const HEADER_LEN: usize = MAGIC.len() + 2;

const SECRET_LEN: usize = 32;

/// The most bytes one decode may claim. Secret buffers are allocated at their
/// declared length before they are read, so a crafted length must fail here rather
/// than allocate. Far above any real wallet (a few KiB plus ~200 B per account).
const DECODE_LIMIT: usize = 64 * 1024 * 1024;

type LimitedConfig = Configuration<LittleEndian, Varint, config::Limit<DECODE_LIMIT>>;

pub(crate) fn limited() -> LimitedConfig {
    config::standard().with_limit::<DECODE_LIMIT>()
}

/// The number of bytes `value` encodes to (a size pass that writes nothing).
pub(crate) fn encoded_size(value: &impl bincode::Encode) -> Result<usize, EncodeError> {
    let mut size = SizeWriter::default();
    bincode::encode_into_writer(value, &mut size, config::standard())?;
    Ok(size.bytes_written)
}

fn corrupt(what: &str) -> Error {
    Error::Serialization(format!("corrupt wallet file: {what}"))
}

fn unsupported(what: &str) -> Error {
    Error::Serialization(format!("{} ({what})", CryptoError::UnsupportedFormat))
}

fn encode_error(error: EncodeError) -> Error {
    Error::Serialization(format!("Failed to encode wallet: {error}"))
}

/// Why no layout without a version can be read, if one of them has an account that this build cannot
/// have. Damage can look like such an account.
const NOT_READABLE_HERE: &str =
    "this build does not have the keys of an account, or the wallet is damaged";

fn decode_error(error: DecodeError) -> Error {
    Error::Serialization(format!("Failed to restore wallet: {error}"))
}

/// The flag of a wallet that keeps a given ID instead of deriving it.
const FLAG_STORED_ID: u8 = 1;

/// A wallet in the pieces a database stores, so that an import rewrites one entry instead of
/// the whole wallet.
///
/// The pieces hold the bytes of [`Wallet::to_bytes`]. An import or removal
/// changes only its own entry, and in an encrypted wallet also the core when it adds or
/// removes a secret key. Stored apart from each other, the two do not unlock.
pub struct WalletParts {
    /// Everything but the imported entries ([`Wallet::core_part`]).
    pub core: Vec<u8>,
    /// The imported entries.
    pub entries: Vec<EntryPart>,
}

/// One imported entry of [`WalletParts`].
pub struct EntryPart {
    /// The script the entry is stored under, which names it in its wallet.
    pub script: ScriptBuf,
    /// Everything public about the entry.
    pub public: Vec<u8>,
    /// Its secret key.
    pub secret: EntrySecret,
}

/// The secret of an [`EntryPart`].
pub enum EntrySecret {
    /// The entry is only watched.
    None,
    /// The secret key, in clear.
    Plain(Box<Zeroizing<[u8; 32]>>),
    /// The secret key, encrypted.
    Sealed(SealedRecord),
}

impl EntryPart {
    fn new(entry: &ImportedEntry) -> Result<Self, Error> {
        Ok(Self {
            script: entry.script_pubkey.clone(),
            public: bincode::encode_to_vec(PublicEntry(entry), config::standard())
                .map_err(encode_error)?,
            secret: match entry.secret() {
                Some(ImportedSecret::Plain(secret)) => EntrySecret::Plain(secret.clone()),
                Some(ImportedSecret::Sealed(record)) => EntrySecret::Sealed(record.clone()),
                None => EntrySecret::None,
            },
        })
    }
}

/// Reads all of `bytes` in the first of `layouts` that has each account in its own place. With a
/// place too few that is never so: the bytes don't decode, some are left over, or an account is
/// under another type. An account that a wallet made for that place can't pass for a contact's
/// entry, as it has an ID of 32 bytes and a derived key. With a place too many, a contact's entry
/// can pass for an account, as its IDs are any bytes. So the layouts come with the fewest places
/// first, and nothing else is asked.
fn read_in_place<T: Decode<OtherKeys>, const N: usize>(
    bytes: &[u8],
    layouts: [OtherKeys; N],
    wallet: impl Fn(T) -> Wallet,
) -> Result<Wallet, NoLayout> {
    let (mut misplaced, mut readings, mut unreadable) = (None, 0, false);
    let mut error = None;
    for other_keys in layouts {
        misplaced = None;
        match bincode::decode_from_slice_with_context(bytes, limited(), other_keys) {
            Ok((read, length)) if length == bytes.len() => {
                let wallet = wallet(read);
                if are_in_place(&wallet.accounts) {
                    return Ok(wallet);
                }
                readings += 1;
                misplaced = (readings == 1).then(|| Box::new(wallet));
                error = Some(corrupt("an account is not under its own type"));
            }
            Ok(_) => error = Some(unsupported("trailing bytes after the wallet")),
            Err(read_error) => {
                unreadable |= matches!(read_error, DecodeError::Other(NOT_IN_THIS_BUILD));
                error = Some(decode_error(read_error));
            }
        }
    }
    Err(NoLayout {
        misplaced,
        unreadable,
        error: error.unwrap_or_else(|| corrupt("no layout")),
    })
}

/// Why a file has no layout with each account in its own place.
struct NoLayout {
    /// What the last layout, which has all places, reads, if no other one reads all bytes.
    misplaced: Option<Box<Wallet>>,
    /// A layout has an account that this build cannot have.
    unreadable: bool,
    /// That of the last layout.
    error: Error,
}

/// Reads the core section. In the layout that files are written in now, if no other one fits, a
/// misplaced account is no error: [`Wallet::wrong_keys`] names it. In an older one nothing tells it
/// from damage.
fn decode_core(core: &[u8]) -> Result<Wallet, Error> {
    read_in_place(core, OtherKeys::VERSIONED, |EnvelopeCore(wallet)| wallet)
        .or_else(|no| no.misplaced.map(|wallet| *wallet).ok_or(no.error))
}

/// Reads the legacy layout of a build with any features.
fn decode_legacy(bytes: &[u8]) -> Result<Wallet, Error> {
    read_in_place(bytes, OtherKeys::LEGACY, |LegacyWallet(wallet)| wallet).map_err(|no| {
        match no.unreadable {
            true => unsupported(NOT_READABLE_HERE),
            false => no.error,
        }
    })
}

/// Reads one public entry and the number of bytes it took. A key entry still needs its secret.
fn decode_entry(bytes: &[u8]) -> Result<(ImportedEntry, usize), Error> {
    let (PublicEntry(entry), read) =
        bincode::borrow_decode_from_slice(bytes, limited()).map_err(decode_error)?;
    Ok((entry, read))
}

impl Wallet {
    /// Serialises the wallet as envelope v1 (see `wallet/file.rs`), the same in every build.
    ///
    /// An unencrypted wallet's secrets (mnemonic, passphrase, seed, keys) are in
    /// these bytes in clear, an encrypted wallet's never, unlocked or not.
    pub fn to_bytes(&self) -> Result<Vec<u8>, Error> {
        self.envelope(&self.entry_parts()?)
    }

    /// The wallet in pieces, for [`Wallet::from_parts`]. The secrets of an unencrypted wallet
    /// are in them in clear.
    pub fn to_parts(&self) -> Result<WalletParts, Error> {
        Ok(WalletParts {
            core: self.core_part()?,
            entries: self.entry_parts()?,
        })
    }

    /// The part of the wallet that holds everything but the imported entries. On its own it is
    /// the file of the same wallet without them, which does not unlock when the wallet is
    /// encrypted and holds imported secret keys.
    pub fn core_part(&self) -> Result<Vec<u8>, Error> {
        self.envelope(&[])
    }

    /// The part for the imported entry that owns `script`; `None` when there is none.
    pub fn entry_part(&self, script: &ScriptBuf) -> Result<Option<EntryPart>, Error> {
        self.imported().get(script).map(EntryPart::new).transpose()
    }

    /// The parts for all imported entries, without the core.
    pub fn entry_parts(&self) -> Result<Vec<EntryPart>, Error> {
        self.imported().entries().map(EntryPart::new).collect()
    }

    fn envelope(&self, entries: &[EntryPart]) -> Result<Vec<u8>, Error> {
        let core = EnvelopeCore(self);
        let core_size = encoded_size(&core).map_err(encode_error)?;
        let public: Vec<u8> = entries.iter().flat_map(|e| &e.public).copied().collect();
        let secrets = || {
            entries.iter().filter_map(|e| match &e.secret {
                EntrySecret::Plain(secret) => Some(secret),
                EntrySecret::Sealed(_) | EntrySecret::None => None,
            })
        };
        let secrets_size = secrets().count() * SECRET_LEN;
        let records = || {
            entries.iter().filter_map(|e| match &e.secret {
                EntrySecret::Sealed(record) => Some(record.as_bytes()),
                EntrySecret::Plain(_) | EntrySecret::None => None,
            })
        };
        let records_size: usize = records().map(|record| 4 + record.len()).sum();

        // Sized up front, so the buffer holding the secrets never reallocates.
        let total =
            HEADER_LEN + 4 + core_size + 4 + public.len() + 4 + secrets_size + 4 + records_size;
        let mut out = Vec::with_capacity(total);
        let put_len = |out: &mut Vec<u8>, len: usize| {
            let len =
                u32::try_from(len).map_err(|_| Error::Serialization("wallet too large".into()))?;
            out.extend_from_slice(&len.to_le_bytes());
            Ok::<_, Error>(())
        };
        out.extend_from_slice(&MAGIC);
        out.push(VERSION);
        out.push(if self.keeps_id() {
            FLAG_STORED_ID
        } else {
            0
        });
        put_len(&mut out, core_size)?;
        bincode::encode_into_std_write(&core, &mut out, config::standard())
            .map_err(encode_error)?;
        put_len(&mut out, public.len())?;
        out.extend_from_slice(&public);
        put_len(&mut out, secrets_size)?;
        for secret in secrets() {
            out.extend_from_slice(secret.as_slice());
        }
        put_len(&mut out, records().count())?;
        for record in records() {
            put_len(&mut out, record.len())?;
            out.extend_from_slice(record);
        }
        debug_assert_eq!(out.len(), total);
        Ok(out)
    }

    /// Reads [`Wallet::to_bytes`] output, or the legacy layout of an older build with any
    /// features. Fails when bytes are left over, or when the wallet has an account that needs a
    /// feature this build lacks, or in the older layout one that is not under its own type.
    /// [`Wallet::restore`] names what the older layout cannot tell. Every decode is bounded: a
    /// crafted length allocates at most 64 MiB for a moment before it fails.
    ///
    /// The file has no checksum, and a key that does not belong to the wallet loads:
    /// [`Wallet::wrong_keys`] finds it.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, Error> {
        if bytes.first() == Some(&MAGIC[0]) {
            return Self::from_envelope(bytes);
        }
        decode_legacy(bytes)
    }

    /// Reads [`Wallet::to_parts`] output, or the same pieces from [`Wallet::core_part`] and
    /// [`Wallet::entry_part`], in any order. As strict as [`Wallet::from_bytes`], which it does
    /// not read the legacy layout of.
    ///
    /// Nothing in an entry names its wallet: that all parts are of one wallet, and none is
    /// missing, is for the caller to ensure. [`Wallet::wrong_keys`] checks the keys.
    pub fn from_parts(parts: WalletParts) -> Result<Self, Error> {
        let core = Zeroizing::new(parts.core);
        let mut wallet = Self::from_envelope(&core)?;
        if !wallet.imported().is_empty() {
            return Err(unsupported("imported entries in the core part"));
        }
        for part in parts.entries {
            let (entry, read) = decode_entry(&part.public)?;
            if read != part.public.len() {
                return Err(unsupported("trailing bytes in an imported entry"));
            }
            if entry.script_pubkey != part.script {
                return Err(corrupt("an imported entry under another script"));
            }
            wallet.load_imported(entry, part.secret)?;
        }
        Ok(wallet)
    }

    fn from_envelope(bytes: &[u8]) -> Result<Self, Error> {
        let mut reader = Reader(bytes);
        if reader.take(MAGIC.len())? != MAGIC {
            return Err(unsupported("magic"));
        }
        if reader.byte()? != VERSION {
            return Err(unsupported("version"));
        }
        let flags = reader.byte()?;
        if flags & !FLAG_STORED_ID != 0 {
            return Err(unsupported("flags"));
        }
        let mut wallet = decode_core(reader.section()?)?;
        wallet.stored_id = flags & FLAG_STORED_ID != 0;
        let encrypted = match &wallet.wallet_type {
            WalletType::Encrypted(encrypted) => Some(encrypted.kind),
            _ => None,
        };
        let seedless = matches!(wallet.wallet_type, WalletType::Seedless)
            || encrypted == Some(SecretKind::Seedless);
        if seedless && !wallet.stored_id {
            return Err(unsupported("a seedless wallet without its own ID"));
        }

        let mut public = reader.section()?;
        let mut secrets = Reader(reader.section()?);
        let mut records = reader.u32()?;
        let mut last: Option<ScriptBuf> = None;
        while !public.is_empty() {
            let (entry, read) = decode_entry(public)?;
            public = &public[read..];
            if last.is_some_and(|last| last >= entry.script_pubkey) {
                return Err(corrupt("imported entries out of order"));
            }
            last = Some(entry.script_pubkey.clone());
            let secret = if !entry.is_spendable() {
                EntrySecret::None
            } else if encrypted.is_some() {
                records =
                    records.checked_sub(1).ok_or_else(|| corrupt("a sealed record is missing"))?;
                let record = SealedRecord::decode(reader.section()?);
                EntrySecret::Sealed(record.map_err(|_| unsupported("a sealed record"))?)
            } else {
                let mut secret = Box::new(Zeroizing::new([0; SECRET_LEN]));
                secret.copy_from_slice(secrets.take(SECRET_LEN)?);
                EntrySecret::Plain(secret)
            };
            wallet.load_imported(entry, secret)?;
        }
        if !secrets.0.is_empty() {
            return Err(corrupt("more secrets than imported keys"));
        }
        if records != 0 {
            return Err(corrupt("more sealed records than imported keys"));
        }
        if !reader.0.is_empty() {
            return Err(unsupported("trailing bytes"));
        }
        Ok(wallet)
    }

    /// Adds an imported entry read from storage, with the secret stored beside it.
    fn load_imported(
        &mut self,
        mut entry: ImportedEntry,
        secret: EntrySecret,
    ) -> Result<(), Error> {
        let id = entry.record_id();
        match (entry.secret_mut(), secret, &self.wallet_type) {
            (None, EntrySecret::None, _) => {}
            (Some(_), _, WalletType::WatchOnly | WalletType::ExternalSignable) => {
                return Err(corrupt("a secret key in a wallet that cannot hold one"))
            }
            (Some(secret), EntrySecret::Sealed(record), WalletType::Encrypted(_))
                if record.kind() == RecordKind::ImportedKey && *record.id() == id =>
            {
                *secret = ImportedSecret::Sealed(record)
            }
            (Some(_), _, WalletType::Encrypted(_)) => {
                return Err(corrupt("an imported key without its own sealed record"))
            }
            (Some(secret), EntrySecret::Plain(stored), _) => {
                *secret = ImportedSecret::Plain(stored)
            }
            _ => return Err(corrupt("an imported entry without its own secret")),
        }
        if !self.imported.load(entry) {
            return Err(corrupt("an imported entry twice"));
        }
        Ok(())
    }
}

/// A cursor that checks every length against the remaining input.
struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], Error> {
        if n > self.0.len() {
            return Err(Error::Serialization("truncated wallet file".into()));
        }
        let (head, rest) = self.0.split_at(n);
        self.0 = rest;
        Ok(head)
    }

    fn byte(&mut self) -> Result<u8, Error> {
        Ok(self.take(1)?[0])
    }

    fn u32(&mut self) -> Result<u32, Error> {
        let bytes = self.take(4)?;
        Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    /// A `len u32 ‖ bytes` section.
    fn section(&mut self) -> Result<&'a [u8], Error> {
        let len = self.u32()? as usize;
        self.take(len)
    }
}

#[cfg(test)]
mod tests {
    use dashcore_hashes::sha256;

    use super::*;
    use crate::account::AccountType;
    use crate::bip32::ChildIndex;
    use crate::mnemonic::MnemonicCompat;
    use crate::secret::Passphrase;
    use crate::wallet::initialization::WalletAccountCreationOptions;
    use crate::wallet::WalletType;
    use crate::Network;

    const PHRASE: &str =
        "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";

    fn passphrase_wallet(compat: MnemonicCompat) -> Wallet {
        wallet_with(b"TREZOR", compat)
    }

    fn wallet_with(passphrase: &[u8], compat: MnemonicCompat) -> Wallet {
        Wallet::from_phrase(
            PHRASE,
            Passphrase::from_slice(passphrase),
            compat,
            Network::Testnet,
            WalletAccountCreationOptions::Default,
        )
        .unwrap()
    }

    fn envelope_of(core: &[u8], tail: &[u8]) -> Vec<u8> {
        let mut out = MAGIC.to_vec();
        out.extend_from_slice(&[VERSION, 0]);
        out.extend_from_slice(&(core.len() as u32).to_le_bytes());
        out.extend_from_slice(core);
        out.extend_from_slice(tail);
        out
    }

    fn core_bytes(wallet: &Wallet) -> Vec<u8> {
        bincode::encode_to_vec(EnvelopeCore(wallet), config::standard()).unwrap()
    }

    const EMPTY_TAIL: [u8; 12] = [0; 12];

    /// The bytes that older builds wrote for a wallet without a passphrase and without imports.
    fn legacy_bytes(wallet: &Wallet) -> Vec<u8> {
        bincode::encode_to_vec(wallet, config::standard()).unwrap()
    }

    #[test]
    fn a_legacy_wallet_is_read_and_written_with_a_version() {
        let wallet = Wallet::from_phrase(
            PHRASE,
            Passphrase::new(Vec::new()),
            MnemonicCompat::Bip39,
            Network::Testnet,
            WalletAccountCreationOptions::Default,
        )
        .unwrap();
        assert!(matches!(wallet.wallet_type, WalletType::Mnemonic { .. }));
        let bytes = wallet.to_bytes().unwrap();
        assert_eq!(bytes, envelope_of(&core_bytes(&wallet), &EMPTY_TAIL));
        assert_eq!(bytes, wallet.backup().unwrap());
        assert_eq!(bytes.capacity(), bytes.len(), "the buffer grew");

        let legacy = legacy_bytes(&wallet);
        assert_eq!(Wallet::from_bytes(&legacy).unwrap().to_bytes().unwrap(), bytes);
        for refused in [&[&legacy[..], &[0]].concat(), &legacy[..legacy.len() - 1]] {
            assert!(Wallet::from_bytes(refused).is_err());
        }
    }

    #[test]
    fn envelope_round_trips_and_a_legacy_reader_refuses_it() {
        for compat in [MnemonicCompat::Bip39, MnemonicCompat::DashCore] {
            let wallet = passphrase_wallet(compat);
            let bytes = wallet.to_bytes().unwrap();
            assert_eq!(bytes, envelope_of(&core_bytes(&wallet), &EMPTY_TAIL));
            let decoded = Wallet::from_bytes(&bytes).unwrap();
            assert_eq!(decoded.to_bytes().unwrap(), bytes);
            assert_eq!(decoded.wallet_id, wallet.wallet_id);
            let WalletType::MnemonicWithPassphrase {
                mnemonic,
                passphrase,
                ..
            } = &decoded.wallet_type
            else {
                panic!("variant");
            };
            assert_eq!(mnemonic.compat(), compat);
            assert_eq!(passphrase.expose(), b"TREZOR");

            // The legacy layout cannot hold it, and a legacy reader fails on the envelope.
            assert!(matches!(
                bincode::encode_to_vec(&wallet, config::standard()),
                Err(bincode::error::EncodeError::Other(_))
            ));
            assert!(bincode::decode_from_slice::<Wallet, _>(&bytes, config::standard()).is_err());
        }
    }

    /// A wallet with contacts, whose accounts come after the two places, and none in those.
    fn without_other_keys(mut wallet: Wallet) -> Wallet {
        #[cfg(feature = "bls")]
        {
            wallet.accounts.provider_operator_keys = None;
        }
        #[cfg(feature = "eddsa")]
        {
            wallet.accounts.provider_platform_keys = None;
        }
        for (place, passphrase) in contacts().into_iter().zip([b"a", b"b"]) {
            let contact = wallet_with(passphrase, MnemonicCompat::Bip39);
            let key = contact.accounts.standard_bip44_accounts[&ChildIndex::ZERO].account_xpub;
            wallet.add_account(place, Some(key)).unwrap();
        }
        wallet
    }

    fn contacts() -> [AccountType; 2] {
        let (index, user_identity_id, friend_identity_id) = (ChildIndex::ZERO, [1; 32], [2; 32]);
        [
            AccountType::DashpayReceivingFunds {
                index,
                user_identity_id,
                friend_identity_id,
            },
            AccountType::DashpayExternalAccount {
                index,
                user_identity_id,
                friend_identity_id,
            },
        ]
    }

    /// The core as an older build wrote it: without the last `left_out` of the two places.
    fn older_core(wallet: &Wallet, left_out: usize) -> Vec<u8> {
        let with = core_bytes(wallet);
        let mut bare = wallet.clone();
        bare.accounts.dashpay_receival_accounts.clear();
        bare.accounts.dashpay_external_accounts.clear();
        bare.accounts.platform_payment_accounts.clear();
        // Its last five bytes are the two places and three maps.
        let end = core_bytes(&bare).len() - 3;
        assert_eq!(with[end - left_out..end], [0; 2][..left_out]);
        [&with[..end - left_out], &with[end..]].concat()
    }

    #[test]
    fn files_of_every_older_build_are_read() {
        let mut other_network = without_other_keys(passphrase_wallet(MnemonicCompat::DashCore));
        other_network.network = Network::Regtest;
        for wallet in [
            other_network,
            without_other_keys(passphrase_wallet(MnemonicCompat::DashCore)),
            without_other_keys(Wallet::new_seedless(Network::Testnet).unwrap()),
        ] {
            let bytes = wallet.to_bytes().unwrap();
            for left_out in 0..=2 {
                let mut older = envelope_of(&older_core(&wallet, left_out), &EMPTY_TAIL);
                older[5] = bytes[5];
                let read = Wallet::from_bytes(&older).unwrap();
                assert_eq!(read.accounts.count(), wallet.accounts.count());
                assert_eq!(read.to_bytes().unwrap(), bytes, "{left_out}");
            }
        }
    }

    /// The files that `dashd-wallet` reads with a build that cannot have the keys of all accounts.
    #[test]
    fn files_with_accounts_are_the_stored_ones() {
        let mut wallet = without_other_keys(passphrase_wallet(MnemonicCompat::DashCore));
        let every = wallet_with(b"", MnemonicCompat::Bip39).accounts.clone();
        let mut contact = wallet.clone();
        contact.accounts.dashpay_external_accounts.clear();
        wallet.accounts.provider_operator_keys = every.provider_operator_keys;
        let operator = older_core(&wallet, 1);
        wallet.accounts.provider_platform_keys = every.provider_platform_keys;
        for (name, core) in [
            ("contact.bin", older_core(&contact, 2)),
            ("operator.bin", operator),
            ("both.bin", core_bytes(&wallet)),
        ] {
            let file =
                concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/layouts/").to_owned() + name;
            if std::env::var_os("WRITE_LAYOUTS").is_some() {
                std::fs::write(&file, envelope_of(&core, &EMPTY_TAIL)).unwrap();
            }
            assert!(std::fs::read(file).unwrap() == envelope_of(&core, &EMPTY_TAIL), "{name}");
        }
    }

    /// A file that release 0.47.0 wrote, without `bls` and `eddsa`. The account of its contact can
    /// be read as an Ed25519 account as well.
    #[test]
    fn a_file_of_a_release_is_read_with_its_contact() {
        let (mut user_identity_id, mut friend_identity_id) = ([0; 32], [0; 32]);
        user_identity_id[..2].copy_from_slice(&[0xc0, 0xfb]);
        friend_identity_id[22..25].copy_from_slice(&[11, 1, 1]);
        let contact = AccountType::DashpayReceivingFunds {
            index: ChildIndex::new(1).unwrap(),
            user_identity_id,
            friend_identity_id,
        };
        let mut wallet = wallet_with(b"", MnemonicCompat::Bip39);
        wallet.accounts.provider_operator_keys = None;
        wallet.accounts.provider_platform_keys = None;
        wallet.add_account(contact, None).unwrap();
        let file = include_bytes!("../../tests/data/layouts/release-0.47.0.bin");
        assert!(reads_as_ed25519(file));
        let read = Wallet::from_bytes(file).unwrap();
        assert!(read.to_bytes().unwrap() == wallet.to_bytes().unwrap());
    }

    /// Whether a legacy file can be read in the layout with a place for an Ed25519 account.
    fn reads_as_ed25519(file: &[u8]) -> bool {
        bincode::decode_from_slice_with_context::<_, LegacyWallet, _>(
            file,
            limited(),
            OtherKeys::Eddsa,
        )
        .is_ok_and(|(read, length)| length == file.len() && are_in_place(&read.0.accounts))
    }

    /// The legacy file of a build with neither feature.
    fn older_legacy(wallet: &Wallet) -> Vec<u8> {
        let places = core_bytes(wallet).len() - older_core(wallet, 2).len();
        let tail = older_core(wallet, 2).len() - first_contact(wallet);
        let mut bytes = legacy_bytes(wallet);
        let at = bytes.len() - tail - places;
        assert_eq!(bytes.drain(at..at + places).collect::<Vec<_>>(), [0; 2]);
        bytes
    }

    /// The offset of the contacts' maps in the core of a build with neither feature.
    fn first_contact(wallet: &Wallet) -> usize {
        let mut bare = wallet.clone();
        bare.accounts.dashpay_receival_accounts.clear();
        bare.accounts.dashpay_external_accounts.clear();
        bare.accounts.platform_payment_accounts.clear();
        older_core(&bare, 2).len() - 3
    }

    /// The IDs of these contacts are such that their accounts can be read as an Ed25519 account as
    /// well, if the key in it is a valid one: they hold the length of a wallet ID, a type, two
    /// networks and a child number. A wallet without its root key cannot tell either, and is read
    /// too. With a misplaced account the file is damaged, and is not read in an older layout.
    #[test]
    fn an_older_file_is_not_read_in_a_wrong_layout() {
        let mut wallet = wallet_with(b"", MnemonicCompat::Bip39);
        wallet.accounts.provider_operator_keys = None;
        wallet.accounts.provider_platform_keys = None;
        let platform =
            bincode::encode_to_vec(AccountType::ProviderPlatformKeys, config::standard());
        let platform = platform.unwrap()[0];
        let mut read = 0;
        for nonce in 0..=u16::MAX {
            let mut user_identity_id = [0; 32];
            user_identity_id[0] = 192;
            user_identity_id[1..3].copy_from_slice(&nonce.to_le_bytes());
            let mut friend_identity_id = [0; 32];
            friend_identity_id[22..25].copy_from_slice(&[platform, 1, 1]);
            let contact = AccountType::DashpayReceivingFunds {
                index: ChildIndex::new(1).unwrap(),
                user_identity_id,
                friend_identity_id,
            };
            let key = wallet
                .derive_extended_public_key(&contact.derivation_path(Network::Testnet))
                .unwrap();
            if key.chain_code[31] > 1 {
                continue;
            }
            let mut with_contact = wallet.clone();
            with_contact.add_account(contact, None).unwrap();
            let mut keyless = with_contact.clone();
            keyless.wallet_type = WalletType::WatchOnly;
            let wallets = [keyless, with_contact.to_watch_only(), with_contact];
            let second_readings = wallets.map(|mut wallet| {
                let older = older_legacy(&wallet);
                let second_reading = reads_as_ed25519(&older);
                let expected = wallet.to_bytes().unwrap();
                assert_eq!(Wallet::from_bytes(&older).unwrap().to_bytes().unwrap(), expected);
                for left_out in 0..=2 {
                    let older = envelope_of(&older_core(&wallet, left_out), &EMPTY_TAIL);
                    let read = Wallet::from_bytes(&older).unwrap();
                    assert_eq!(read.to_bytes().unwrap(), expected, "{left_out}");
                }
                let account = wallet.accounts.coinjoin_accounts.get_mut(&ChildIndex::ZERO).unwrap();
                account.account_type = contact;
                for left_out in 1..=2 {
                    let damaged = envelope_of(&older_core(&wallet, left_out), &EMPTY_TAIL);
                    assert!(Wallet::from_bytes(&damaged).is_err(), "{left_out}");
                }
                second_reading
            });
            assert_eq!(second_readings[0], second_readings[2]);
            read += u32::from(second_readings[0]);
            if read >= 4 {
                return;
            }
        }
        panic!("{read} files with a second reading");
    }

    /// An account under another type: the layout of today is read, and `wrong_keys` names the
    /// account. In an older one nothing tells it from damage.
    #[test]
    fn a_misplaced_account_is_read_in_the_layout_of_today_only() {
        let mut wallet = without_other_keys(passphrase_wallet(MnemonicCompat::DashCore));
        let account = wallet.accounts.coinjoin_accounts.get_mut(&ChildIndex::ZERO).unwrap();
        account.account_type = contacts()[0];
        let file = |left_out| envelope_of(&older_core(&wallet, left_out), &EMPTY_TAIL);
        assert_eq!(Wallet::from_bytes(&file(0)).unwrap().to_bytes().unwrap(), file(0));
        for left_out in 1..=2 {
            assert!(Wallet::from_bytes(&file(left_out)).is_err(), "{left_out}");
        }

        let mut wallet = without_other_keys(wallet_with(b"", MnemonicCompat::Bip39));
        assert!(Wallet::from_bytes(&legacy_bytes(&wallet)).is_ok());
        let account = wallet.accounts.coinjoin_accounts.get_mut(&ChildIndex::ZERO).unwrap();
        account.account_type = contacts()[0];
        for file in [legacy_bytes(&wallet), older_legacy(&wallet)] {
            let refused = Wallet::from_bytes(&file).unwrap_err().to_string();
            assert!(refused.contains("corrupt") || refused.contains("Failed to"), "{refused}");
        }
    }

    /// Without its last byte, the count of an empty map, a file with one receiving account of a
    /// contact fits the older layouts, with the account in the next map.
    #[test]
    fn a_shortened_file_is_not_one_of_an_older_build() {
        let mut wallet = without_other_keys(passphrase_wallet(MnemonicCompat::DashCore));
        wallet.accounts.dashpay_external_accounts.clear();
        wallet.accounts.platform_payment_accounts.clear();
        let core = core_bytes(&wallet);
        assert!(core.ends_with(&[0, 0]));
        for cut in 1..=2 {
            let file = envelope_of(&core[..core.len() - cut], &EMPTY_TAIL);
            assert!(Wallet::from_bytes(&file).is_err(), "{cut}");
        }
    }

    /// The bytes do not depend on the features of the build. These tests always have them all; the
    /// builds without are tested in `dashd-wallet` (`tests/layouts.rs`).
    #[test]
    fn the_core_is_the_same_in_every_build() {
        let core = core_bytes(&without_other_keys(passphrase_wallet(MnemonicCompat::DashCore)));
        assert_eq!(sha256::Hash::hash(&core).to_string()[..16], *"940c7fc8c92475f4");
    }

    #[test]
    fn envelope_is_strict() {
        let wallet = passphrase_wallet(MnemonicCompat::DashCore);
        let core = core_bytes(&wallet);
        let good = envelope_of(&core, &EMPTY_TAIL);
        assert!(Wallet::from_bytes(&good).is_ok());

        let refused = |bytes: &[u8]| {
            let err = Wallet::from_bytes(bytes).unwrap_err();
            assert!(matches!(err, Error::Serialization(_)), "{err:?}");
            err.to_string()
        };
        // Every truncation fails.
        for cut in 1..good.len() {
            refused(&good[..cut]);
        }
        // Trailing bytes, flags and version.
        let mut trailing = good.clone();
        trailing.push(0);
        assert!(refused(&trailing).contains("unsupported"));
        for (offset, value) in [(4, 2u8), (4, 0), (5, 2), (5, 0x80), (1, b'X')] {
            let mut bad = good.clone();
            bad[offset] = value;
            assert!(refused(&bad).contains("unsupported"), "offset {offset}");
        }
        // A sealed record without an imported key.
        let tail = [&[0; 8][..], &1u32.to_le_bytes()].concat();
        assert!(refused(&envelope_of(&core, &tail)).contains("more sealed records"));
        // A secret without a key entry.
        let tail = [&[0; 4][..], &32u32.to_le_bytes(), &[1; 32], &[0; 4]].concat();
        assert!(refused(&envelope_of(&core, &tail)).contains("corrupt"));
        // A core section longer than its wallet.
        let mut long_core = core.clone();
        long_core.push(0);
        assert!(refused(&envelope_of(&long_core, &EMPTY_TAIL)).contains("unsupported"));
        // A section length past the end of the input.
        let mut huge = good.clone();
        huge[6..10].copy_from_slice(&u32::MAX.to_le_bytes());
        refused(&huge);
    }

    #[test]
    fn envelope_rejects_later_wallet_types() {
        let wallet = passphrase_wallet(MnemonicCompat::Bip39);
        let mut core = core_bytes(&wallet);
        // network (1 byte) + wallet id (32 bytes) precede the wallet-type tag.
        assert_eq!(core[33], 5);
        for tag in [8u8, 9] {
            core[33] = tag;
            let err = Wallet::from_bytes(&envelope_of(&core, &EMPTY_TAIL)).unwrap_err();
            assert!(err.to_string().contains(&format!("found: {tag} ")), "{err}");
        }
    }

    #[test]
    fn bip39_passphrase_must_be_utf8_on_decode() {
        let wallet = passphrase_wallet(MnemonicCompat::Bip39);
        let core = core_bytes(&wallet);
        // Replace "TREZOR" (6 bytes after its length byte) with invalid UTF-8.
        let at = core.windows(7).position(|w| w == b"\x06TREZOR").unwrap();
        let mut bad = core.clone();
        bad[at + 1] = 0xFF;
        let err = Wallet::from_bytes(&envelope_of(&bad, &EMPTY_TAIL)).unwrap_err();
        assert!(err.to_string().contains("UTF-8"), "{err}");
        // Dash Core mode keeps raw bytes.
        let core = core_bytes(&passphrase_wallet(MnemonicCompat::DashCore));
        let at = core.windows(7).position(|w| w == b"\x06TREZOR").unwrap();
        let mut raw = core.clone();
        raw[at + 1] = 0xFF;
        assert!(Wallet::from_bytes(&envelope_of(&raw, &EMPTY_TAIL)).is_ok());
    }

    /// Replaces the passphrase of a variant-5 wallet in memory.
    fn with_passphrase(mut wallet: Wallet, bytes: &[u8]) -> Wallet {
        let WalletType::MnemonicWithPassphrase {
            passphrase,
            ..
        } = &mut wallet.wallet_type
        else {
            panic!("variant");
        };
        *passphrase = Passphrase::from_slice(bytes);
        wallet
    }

    /// The writer keeps the reader's invariants: no BIP39 variant 5 with a passphrase that
    /// is not UTF-8, and none with an empty passphrase (that wallet is variant 0). The
    /// errors name no secret.
    #[test]
    fn writer_refuses_what_the_reader_refuses() {
        for bad in [&[0xFF, b'x'][..], b""] {
            let wallet = with_passphrase(passphrase_wallet(MnemonicCompat::Bip39), bad);
            let err = wallet.to_bytes().unwrap_err();
            assert!(matches!(err, Error::Serialization(_)), "{err:?}");
            let text = format!("{err} {err:?}");
            assert!(text.contains("BIP39"), "{text}");
            assert!(!text.contains("abandon"), "{text}");
            assert!(bincode::encode_to_vec(EnvelopeCore(&wallet), config::standard()).is_err());
        }
        // Dash Core mode keeps any bytes, the empty passphrase included.
        for raw in [&[0xFF, b'x'][..], b""] {
            let wallet = with_passphrase(passphrase_wallet(MnemonicCompat::DashCore), raw);
            let bytes = wallet.to_bytes().unwrap();
            let back = Wallet::from_bytes(&bytes).unwrap();
            assert_eq!(back.to_bytes().unwrap(), bytes);
        }
    }

    /// A BIP39 variant 5 with an empty passphrase is not the canonical form (that wallet is
    /// variant 0), so the reader refuses it.
    #[test]
    fn reader_refuses_bip39_with_an_empty_passphrase() {
        let core = core_bytes(&passphrase_wallet(MnemonicCompat::Bip39));
        let at = core.windows(7).position(|w| w == b"\x06TREZOR").unwrap();
        let mut empty = core[..at].to_vec();
        empty.push(0);
        empty.extend_from_slice(&core[at + 7..]);
        let err = Wallet::from_bytes(&envelope_of(&empty, &EMPTY_TAIL)).unwrap_err();
        assert!(err.to_string().contains("empty passphrase"), "{err}");
        // The same bytes in Dash Core mode are a valid wallet (the reader does not
        // re-derive the root key, D108).
        let core = core_bytes(&passphrase_wallet(MnemonicCompat::DashCore));
        let at = core.windows(7).position(|w| w == b"\x06TREZOR").unwrap();
        let mut empty = core[..at].to_vec();
        empty.push(0);
        empty.extend_from_slice(&core[at + 7..]);
        assert!(Wallet::from_bytes(&envelope_of(&empty, &EMPTY_TAIL)).is_ok());
    }

    #[test]
    fn crafted_lengths_fail_without_allocating() {
        let wallet = passphrase_wallet(MnemonicCompat::DashCore);
        let core = core_bytes(&wallet);
        // Tag 5 at offset 33, the `WalletMnemonic` tag at 34, then the phrase length
        // varint: claim 2^62 bytes.
        assert_eq!(core[33..35], [5, 1]);
        let mut bad = core[..35].to_vec();
        bad.extend_from_slice(&[0xFD]);
        bad.extend_from_slice(&(1u64 << 62).to_le_bytes());
        bad.extend_from_slice(&core[36..]);
        assert!(Wallet::from_bytes(&envelope_of(&bad, &EMPTY_TAIL)).is_err());
        // The same through the legacy branch: a mnemonic wallet whose phrase length is huge.
        let wallet = Wallet::from_phrase(
            PHRASE,
            Passphrase::new(Vec::new()),
            MnemonicCompat::Bip39,
            Network::Testnet,
            WalletAccountCreationOptions::None,
        )
        .unwrap();
        let legacy = legacy_bytes(&wallet);
        assert_eq!(legacy[33], 0);
        let mut bad = legacy[..34].to_vec();
        bad.extend_from_slice(&[0xFD]);
        bad.extend_from_slice(&(1u64 << 62).to_le_bytes());
        bad.extend_from_slice(&legacy[35..]);
        assert!(Wallet::from_bytes(&bad).is_err());
    }

    /// An imported entry whose script or label claims more bytes than there are. This checks
    /// only the refusal: nothing is allocated because the entry is decoded by borrowing.
    #[test]
    fn crafted_entry_lengths_fail() {
        let wallet = Wallet::new_seedless_with_id(Network::Testnet, [1; 32]);
        let core = wallet.core_part().unwrap();
        for len in [1, DECODE_LIMIT as u64 - 16, 1 << 62] {
            let mut claimed = vec![0xFD];
            claimed.extend_from_slice(&len.to_le_bytes());
            let script = [&[2][..], &claimed].concat();
            let label = [&[2, 0, 1][..], &claimed].concat();
            for public in [script, label] {
                let parts = WalletParts {
                    core: core.clone(),
                    entries: vec![EntryPart {
                        script: ScriptBuf::new(),
                        public: public.clone(),
                        secret: EntrySecret::None,
                    }],
                };
                assert!(Wallet::from_parts(parts).is_err());
                let mut file = core[..core.len() - 12].to_vec();
                file.extend_from_slice(&(public.len() as u32).to_le_bytes());
                file.extend_from_slice(&public);
                file.extend_from_slice(&[0; 8]);
                assert!(Wallet::from_bytes(&file).is_err());
            }
        }
    }

    #[test]
    fn a_seedless_wallet_names_its_id() {
        let mut bytes = Wallet::new_seedless_with_id(Network::Testnet, [1; 32]).to_bytes().unwrap();
        assert!(Wallet::from_bytes(&bytes).is_ok());
        assert_eq!(bytes[5], FLAG_STORED_ID);
        bytes[5] = 0;
        assert!(Wallet::from_bytes(&bytes).is_err());
    }
}
