//! The operator keys that a descriptor wallet gives to masternodes: a counter of those it gave out,
//! and the public keys of the next ones, by which it sees that another wallet with its mnemonic has
//! used one.
//!
//! Both are rows of Core's `platform_data`. The public keys have no chain code beside them: with
//! that, one of the secret keys would give all the others.

use dash_consensus::TxRef;
use dash_signing::key_io::{ExtPubKey, hash160};
use dashd_wallet_api::{KeyUse, Pool, SecretBytes, WalletError, flags};
use rusqlite::{Connection, OptionalExtension as _};

use crate::Result;
use crate::keys::OperatorAccount;
use crate::state::WalletState;
use crate::stored::put_ext;

/// Core's `platform_data`.
pub(crate) const TABLE: &str = "platform_data";

// Core: wallet/wallet.cpp OPERATOR_KEY_NEXT_INDEX, OPERATOR_KEY_PUBKEYS
const NEXT_INDEX: &[u8] = b"operatorkeys/next_index";
/// The index of the first key, and the keys from there on.
const PUBKEYS: &[u8] = b"operatorkeys/pubkeys";

/// How many keys from the counter on are looked for.
// Core: wallet/wallet.cpp OPERATOR_KEY_WINDOW_SIZE
const WINDOW: usize = 1000;

/// In the basic scheme.
type PublicKey = [u8; 48];

fn refused(text: &str) -> WalletError {
    WalletError::Wallet(text.into())
}

fn unreadable() -> WalletError {
    refused("Operator key records could not be read or written")
}

fn underivable() -> WalletError {
    refused("Operator key derivation failed")
}

/// What the two rows say.
#[derive(Default)]
pub(crate) struct OperatorKeys {
    /// `None` for a row that is not a number.
    next: Option<u32>,
    stored: Option<Stored>,
}

/// The public keys of a row, none for one that is not in its form.
#[derive(Default)]
struct Stored {
    first: u32,
    keys: Vec<PublicKey>,
}

impl OperatorKeys {
    // Core: wallet/wallet.cpp RebuildOperatorKeyWindow, OperatorKeysIssued
    pub fn read(conn: &Connection) -> rusqlite::Result<OperatorKeys> {
        let row = |key: &[u8]| {
            conn.prepare_cached("SELECT value FROM ext_kv WHERE owner = ?1 AND key = ?2")?
                .query_row((TABLE, key), |row| row.get::<_, Vec<u8>>(0))
                .optional()
        };
        let next = row(NEXT_INDEX)?;
        Ok(OperatorKeys {
            next: next.map_or(Some(0), |next| Some(u32::from_le_bytes(next.try_into().ok()?))),
            stored: row(PUBKEYS)?.map(|row| Stored::decode(&row).unwrap_or_default()),
        })
    }

    /// The keys from the counter on.
    fn window(&self) -> &[PublicKey] {
        let window = || {
            let stored = self.stored.as_ref()?;
            let passed = self.next?.checked_sub(stored.first)?;
            stored.keys.get(passed as usize..)
        };
        window().unwrap_or_default()
    }

    /// Whether the wallet looks for its keys in what others send.
    pub fn are_followed(&self) -> bool {
        !self.window().is_empty()
    }

    /// Whether they were followed at some time.
    pub fn are_stored(&self) -> bool {
        self.stored.is_some()
    }

    fn next(&self) -> Result<u32> {
        self.next.ok_or_else(unreadable)
    }
}

impl Stored {
    fn decode(row: &[u8]) -> Option<Stored> {
        let (first, keys) = row.split_first_chunk()?;
        let (keys, []) = keys.as_chunks() else {
            return None;
        };
        Some(Stored {
            first: u32::from_le_bytes(*first),
            keys: keys.to_vec(),
        })
    }
}

/// The operator key that a ProRegTx, ProUpRegTx or ProUpSharedRegTx gives a masternode.
// Core: wallet/wallet.cpp ProviderOperatorKey
fn assigned_key(tx: &TxRef) -> Option<PublicKey> {
    tx.payload()?.ok().filter(|payload| payload.is_complete())?.operator_key_basic()
}

impl WalletState {
    /// How far from the counter on the key is that `tx` gives a masternode, if it is one of those
    /// looked for.
    fn operator_key_in(&self, tx: &TxRef) -> Option<usize> {
        let window = self.operator_keys().window();
        if window.is_empty() {
            return None;
        }
        let key = assigned_key(tx)?;
        window.iter().position(|own| *own == key)
    }

    /// Whether `tx` gives a masternode one of the keys looked for.
    pub fn assigns_operator_key(&self, tx: &TxRef) -> bool {
        self.operator_key_in(tx).is_some()
    }

    /// Moves the counter past the key that `tx` gives a masternode, if it is one of those looked
    /// for.
    // Core: wallet/wallet.cpp AdvanceOperatorKeyCounter
    pub fn pass_operator_key(&mut self, tx: &TxRef) -> Result<()> {
        let Some(offset) = self.operator_key_in(tx) else {
            return Ok(());
        };
        let next = self.pass(offset)?;
        tracing::info!(
            "{} Operator key {} is used by {}; next operator key index is {next}",
            self.tag(),
            next - 1,
            tx.txid()
        );
        // Without the secret keys the next unlock does it.
        let _ = self.write(WalletState::follow_operator_keys);
        Ok(())
    }

    /// Moves the counter past the key at `offset` from it; where it is then.
    fn pass(&mut self, offset: usize) -> Result<u32> {
        let passed = u32::try_from(offset).ok().and_then(|offset| offset.checked_add(1));
        let next = self.operator_keys().next()?;
        let next = passed.and_then(|passed| next.checked_add(passed)).ok_or_else(underivable)?;
        self.put_row(NEXT_INDEX, &next.to_le_bytes())?;
        Ok(next)
    }

    fn put_row(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        self.change_ext(TABLE, |conn| put_ext(conn, TABLE, key, value))
    }

    /// Stores the public keys that the window lacks.
    // Core: wallet/wallet.cpp TopUpOperatorKeys
    pub fn follow_operator_keys(&mut self) -> Result<()> {
        let next = self.operator_keys().next()?;
        let window = self.operator_keys().window();
        let missing = WINDOW.saturating_sub(window.len());
        if missing == 0 {
            return Ok(());
        }
        let first = next.checked_add(window.len() as u32).ok_or_else(underivable)?;
        let new = self.operator_account()?.public_keys(first, missing);
        let mut row = next.to_le_bytes().to_vec();
        row.extend_from_slice(window.as_flattened());
        row.extend_from_slice(new.ok_or_else(underivable)?.as_flattened());
        self.put_row(PUBKEYS, &row)
    }

    /// The next key that no masternode has, with its index. `in_use` tells of a public key whether
    /// one has it.
    // Core: wallet/wallet.cpp IssueOperatorKey
    pub fn issue_operator_key(
        &mut self,
        in_use: &mut dyn FnMut(&PublicKey) -> bool,
    ) -> Result<(u32, SecretBytes)> {
        self.write(|state| {
            let index = loop {
                state.follow_operator_keys()?;
                match state.operator_keys().window().iter().rposition(&mut *in_use) {
                    Some(offset) => state.pass(offset)?,
                    None => break state.operator_keys().next()?,
                };
            };
            let secret = state.operator_account()?.secret_key(index).ok_or_else(underivable)?;
            state.pass(0)?;
            Ok((index, secret))
        })
    }

    // Core: wallet/wallet.cpp GetOperatorKey
    pub fn operator_key(&self, index: u32) -> Result<SecretBytes> {
        if index >= self.operator_keys().next()? {
            return Err(WalletError::InvalidParameter(format!(
                "operator key {index} has not been issued by this wallet"
            )));
        }
        self.operator_account()?.secret_key(index).ok_or_else(underivable)
    }

    /// The master key that both the receiving and the change addresses come from.
    // Core: wallet/wallet.cpp GetPlatformKeySource, wallet/scriptpubkeyman.cpp GetPlatformKeySource
    fn active_root(&self) -> Result<Option<ExtPubKey>> {
        let mut root = None;
        for pool in [Pool::External, Pool::Internal] {
            let Some(source) = self.registry().pool(pool) else {
                continue;
            };
            let found = source.descriptor.root().filter(|key| {
                key.is_root() && self.keys().has_key(source, &hash160(&key.pubkey.serialize()))
            });
            if found.is_some() && root.is_some() && found != root {
                return Err(refused(
                    "Active descriptors of this wallet come from different root keys",
                ));
            }
            root = root.or(found);
        }
        Ok(root)
    }

    // Core: wallet/scriptpubkeyman.cpp OperatorKeySeed
    fn operator_account(&self) -> Result<OperatorAccount> {
        let unsupported =
            || refused("Operator keys need a descriptor wallet with private keys and a mnemonic");
        let without = flags::DISABLE_PRIVATE_KEYS | flags::EXTERNAL_SIGNER;
        if self.flags() & (flags::DESCRIPTORS | without) != flags::DESCRIPTORS {
            return Err(unsupported());
        }
        let root = self.active_root()?.ok_or_else(unsupported)?;
        self.keys().require(KeyUse::General)?;
        // Another key than the wallet's own came with a descriptor, and so without a mnemonic.
        if self.keys().master() != Some(&root) {
            return Err(unsupported());
        }
        let secrets = self.sql(|conn| self.keys().hd_secrets(conn, KeyUse::General))?;
        let secrets = secrets.filter(|secrets| !secrets.mnemonic.as_bytes().is_empty());
        self.keys()
            .operator_account(&secrets.ok_or_else(unsupported)?, self.params.coin_type)
            .ok_or_else(|| refused("Wallet mnemonic does not match the descriptor root key"))
    }
}
