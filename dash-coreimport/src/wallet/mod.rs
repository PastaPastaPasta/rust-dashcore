//! Core's wallets: `wallet.dat` files and `dumpwallet` text (WL3; US-IMP-03 to 06 and 13).
//!
//! - [`read_file`] reads the records out of a wallet file: SQLite for descriptor wallets, Berkeley
//!   DB for legacy ones.
//! - [`record`] decodes one record of either container.
//! - [`CoreWallet::load`] assembles them as Core does when it loads a wallet, and
//!   [`CoreWallet::unlock`] decrypts what is encrypted. Its [`Report`] lists every record that has
//!   no place in the result.
//! - [`dump`] reads `dumpwallet`'s text.
//!
//! Nothing here writes, derives an address or parses a descriptor: that is the import's part.
//!
//! # Secrets
//!
//! Every type that holds a secret, encrypted or not, clears it on drop and redacts it in `Debug`, no
//! error quotes a file's bytes, and nothing is logged. What SQLite and the file cache keep of a
//! file is theirs.

use std::io::{Read, Seek};
use std::path::{Path, PathBuf};

use zeroize::Zeroizing;

mod bdb;
mod crypter;
pub mod dump;
mod load;
pub mod record;
mod sqlite;

pub use crypter::{KeyBytes, MasterKeyRecord, SecretBytes};
pub use load::{
    AddressEntry, CoinJoinState, CoreWallet, Descriptor, DescriptorKey, LegacyKeys, Reason, Report,
    StoredKey, UnlockError, Unmapped, flags,
};

use crate::netstate::{LoadError, open_regular_file};

/// The start of a file that tells what it is: SQLite's file header, and the first bytes of its
/// first page. Every file of either kind is longer.
const HEADER: usize = 105;
/// The largest wallet file read; decoding one takes about three times its size in memory.
const MAX_FILE: u64 = 1 << 30;
/// Bounds what small records cost in memory beyond their bytes.
const MAX_RECORDS: usize = 4_000_000;
const TOO_MANY_RECORDS: &str = "it has too many records";

/// A database key and its value. Either may hold a secret.
pub type RawRecord = (SecretBytes, SecretBytes);

/// The records of a wallet file, in the database's order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RawWallet {
    /// The network's message start, which only SQLite wallets record.
    pub network_magic: Option<[u8; 4]>,
    pub records: Vec<RawRecord>,
}

#[derive(Debug, thiserror::Error)]
pub enum WalletError {
    #[error(transparent)]
    File(#[from] LoadError),
    #[error("not a Dash Core wallet file")]
    NotAWallet,
    #[error("the wallet file is larger than {0} bytes")]
    TooLarge(u64),
    #[error("the wallet is open in another program; close it there first")]
    InUse,
    #[error("the wallet was not closed cleanly; open and close it in Dash Core once")]
    UncleanShutdown,
    #[error("the wallet file does not read: {0}")]
    Container(String),
    #[error("record {position} ({kind}) is damaged: {reason}")]
    Corrupt {
        kind: String,
        position: usize,
        reason: String,
    },
    #[error("record {0} has the key of an earlier one")]
    DuplicateRecord(usize),
    #[error("the wallet needs version {0} of the wallet format")]
    TooNew(i32),
    #[error("the wallet uses features this version does not know (flags {0:#x})")]
    UnknownFlags(u64),
    #[error(
        "a descriptor wallet with a legacy record ({0}); Dash Core refuses it as tampered with"
    )]
    LegacyRecord(String),
    #[error("the wallet has a descriptor that does not read")]
    UnknownDescriptor,
    #[error("the wallet has a key of a descriptor that is not there")]
    KeyWithoutDescriptor,
    #[error("the wallet's active descriptor is not there")]
    MissingActiveDescriptor,
    /// A plain secret beside a master key, or an encrypted one without. Dash Core loads some of
    /// these wallets, and can never unlock them.
    #[error("some of the wallet's secrets are encrypted and some are not")]
    MixedEncryption,
}

/// Reads the records of a wallet: a file, or the directory that has it as `wallet.dat`.
pub fn read_file(path: &Path) -> Result<RawWallet, WalletError> {
    let path = if path.is_dir() {
        path.join("wallet.dat")
    } else {
        path.to_path_buf()
    };
    let mut header = [0u8; HEADER];
    let mut file = open_regular_file(&path)?;
    match file.read_exact(&mut header) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
            return Err(WalletError::NotAWallet);
        }
        Err(source) => return Err(io_error(&path, source)),
    }
    let sqlite = header.starts_with(sqlite::MAGIC);
    if !sqlite && !is_berkeley_db(&header) {
        return Err(WalletError::NotAWallet);
    }
    let size = file.metadata().map_err(|source| io_error(&path, source))?.len();
    if size > MAX_FILE {
        return Err(WalletError::TooLarge(MAX_FILE));
    }
    if sqlite {
        drop(file);
        return sqlite::read(&path, &header);
    }
    // Filled in place, so growing leaves no copy behind. A file that changes size meanwhile is
    // refused: too short here, or by its own page count.
    let mut bytes = Zeroizing::new(vec![0; size as usize]);
    file.rewind()
        .and_then(|()| file.read_exact(&mut bytes))
        .map_err(|source| io_error(&path, source))?;
    bdb::read(&bytes)
}

/// Reads the records of a legacy wallet from the bytes of its Berkeley DB file.
pub fn read_berkeley_db(file: &[u8]) -> Result<RawWallet, WalletError> {
    bdb::read(file)
}

fn io_error(path: &Path, source: std::io::Error) -> WalletError {
    WalletError::File(LoadError::Io {
        path: PathBuf::from(path),
        source,
    })
}

/// A Berkeley DB btree, of either byte order.
// Core: wallet/db.cpp IsBDBFile
fn is_berkeley_db(header: &[u8; HEADER]) -> bool {
    let magic: [u8; 4] = *header[12..].first_chunk().expect("it is longer");
    u32::from_le_bytes(magic) == bdb::BTREE_MAGIC || u32::from_be_bytes(magic) == bdb::BTREE_MAGIC
}
