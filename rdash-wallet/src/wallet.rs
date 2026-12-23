//! The commands of `dash-wallet` that only read: `info` and `dump`, over the wallet files of Dash
//! Core, with its texts and exit status (US-WAL-11).
//!
//! The file is opened read-only; Core's own tool leaves a `db.log` beside a Berkeley DB wallet.
//! What else differs from Core:
//! - A wallet that Core did not close, one with keys that cannot be used (one that is damaged, a
//!   descriptor's among them, one of a descriptor that is not there, plain ones beside a master
//!   key) and one of an extreme size are refused, with a text of this program's. Core shows some
//!   of these, says of others that another process uses them, or crashes. A wallet with more than
//!   one fault can be refused for another of them than Core names.
//! - `info` shows a wallet whose cache of a descriptor's keys is damaged, with a warning; Core
//!   takes it for one in use. It does not check governance objects, and a record of
//!   a key pool or of a key's birth that has no public key is damaged; Core takes it as it is.
//! - `dump` does not write through a dangling link. It checks that everything was written, and
//!   removes the file when it was not.

use std::collections::BTreeSet;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use dash_args::ArgsManager;
use dash_args::paths::absolute;
use dash_coreimport::wallet::{CoreWallet, RawWallet, WalletError, read_file};
use dash_params::ChainSetup;
use dash_signing::key_io::decode_destination;
use dashd_node::rpc::key_io_params;

use crate::Failure;

pub(crate) const INFO: &str = "info";
pub(crate) const DUMP: &str = "dump";

const DUMP_WARNING: &str = "The dumpfile may contain private keys. To ensure the safety of your \
                            Bitcoin, do not share the dumpfile.";

// Core: wallet/wallettool.cpp ExecuteWalletToolFunc
pub(crate) fn run(
    command: &str,
    args: &ArgsManager,
    params: &ChainSetup,
    out: &mut dyn Write,
) -> Result<(), Failure> {
    let name = args.get_arg("-wallet", "")?;
    let wallets = wallet_dir(args)?;
    // `join` would end the path with a slash.
    let path = if name.is_empty() {
        wallets
    } else {
        wallets.join(&name)
    };
    let raw = open(&path, params.message_start).map_err(line)?;
    if command == DUMP {
        dump(&raw, args, out)
    } else {
        info(&raw, &name, params, out)
    }
}

fn line(text: String) -> Failure {
    Failure::Text(text + "\n")
}

// Core: wallet/walletutil.cpp GetWalletDir; the tool has no -walletdir.
fn wallet_dir(args: &ArgsManager) -> Result<PathBuf, Failure> {
    let net = args.get_data_dir_net()?;
    let wallets = net.join("wallets");
    Ok(if wallets.is_dir() {
        wallets
    } else {
        net
    })
}

// Core: wallet/walletdb.cpp MakeDatabase
fn open(path: &Path, message_start: [u8; 4]) -> Result<RawWallet, String> {
    let failed = |why: &str| format!("Failed to load database path '{}'. {why}", path.display());
    const UNRECOGNIZED: &str = "Data is not in recognized format.";
    if let Err(e) = path.symlink_metadata() {
        return Err(match e.kind() {
            ErrorKind::NotFound | ErrorKind::NotADirectory => failed("Path does not exist."),
            _ => format!("Failed to access database path '{}': {e}", path.display()),
        });
    }
    if path.is_dir() && !path.join("wallet.dat").exists() {
        return Err(failed(UNRECOGNIZED));
    }
    let raw = read_file(path).map_err(|e| match e {
        // Core only knows a file for a wallet's once it has read its start.
        WalletError::NotAWallet | WalletError::File(_) => failed(UNRECOGNIZED),
        // Core: wallet/bdb.cpp BerkeleyEnvironment::Open
        WalletError::DirectoryInUse(dir)
        | WalletError::DirectoryLock {
            dir,
            ..
        } => {
            // Core: util/fs.h quoted
            let dir = dir.display().to_string().replace('&', "&&").replace('"', "&\"");
            format!("Error initializing wallet database environment \"{dir}\"!")
        }
        // Core: wallet/sqlite.cpp SQLiteDatabase::Open
        WalletError::InUse => "SQLiteDatabase: Unable to obtain an exclusive lock on the \
                               database, is it being used by another instance of Dash Core?\n"
            .to_owned(),
        e => failed(&format!("{e}.")),
    })?;
    match raw.network_magic {
        // Core knows a wallet of descriptors by its directory, and one of another network not at all.
        Some(magic) if magic != message_start || !path.is_dir() => Err(failed(UNRECOGNIZED)),
        _ => Ok(raw),
    }
}

// Core: wallet/dump.cpp DumpWallet
fn dump(raw: &RawWallet, args: &ArgsManager, out: &mut dyn Write) -> Result<(), Failure> {
    let file = args.get_arg("-dumpfile", "")?;
    if file.is_empty() {
        return Err(line(
            "No dump file provided. To use dump, -dumpfile=<filename> must be provided.".into(),
        ));
    }
    let path = absolute(Path::new(&file))?;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    // Core sets the process's umask to this.
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut dump = options.open(&path).map_err(|e| {
        line(if e.kind() == ErrorKind::AlreadyExists {
            format!(
                "File {} already exists. If you are sure this is what you want, move it out of \
                 the way first.",
                path.display()
            )
        } else {
            format!("Unable to open {} for writing", path.display())
        })
    })?;
    if let Err(e) = raw.write_dump(&mut dump).and_then(|()| dump.sync_all()) {
        drop(dump);
        let removed = std::fs::remove_file(&path);
        let left = removed.err().map(|_| "; remove what is there of it").unwrap_or_default();
        return Err(line(format!("Unable to write {}: {e}{left}", path.display())));
    }
    Ok(writeln!(out, "{DUMP_WARNING}")?)
}

/// Core's text if it refuses the wallet too, and else the reader's.
fn load_error(name: &str, error: &WalletError) -> Failure {
    let why = match error {
        WalletError::Corrupt {
            kind,
            ..
        } if !matches!(&kind[..], "walletdescriptorkey" | "walletdescriptorckey" | "flags") => {
            ": Wallet corrupted"
        }
        WalletError::UnknownFlags(_) | WalletError::HdChainEncryption => ": Wallet corrupted",
        WalletError::TooNew(_) => ": Wallet requires newer version of Dash Core",
        WalletError::LegacyRecord(_) | WalletError::UnknownDescriptor => "",
        e => return line(format!("Error loading {name}: {e}")),
    };
    Failure::Text(format!("Error loading {name}{why}"))
}

// Core: wallet/wallettool.cpp MakeWallet and WalletShowInfo
fn info(
    raw: &RawWallet,
    name: &str,
    params: &ChainSetup,
    out: &mut dyn Write,
) -> Result<(), Failure> {
    let wallet = CoreWallet::load(raw).map_err(|e| load_error(name, &e))?;
    let mut damaged = wallet.report.unmapped.iter().filter(|record| record.core_warns()).peekable();
    let some_damaged = damaged.peek().is_some();
    // Core: wallet/walletdb.cpp WalletBatch::LoadWallet
    if damaged.any(|record| record.kind == "tx") {
        eprint!(
            "Error reading {name}! Some transaction data might be missing or incorrect. Wallet \
             requires a rescan."
        );
    } else if some_damaged {
        eprint!(
            "Error reading {name}! All keys read correctly, but transaction data or address book \
             entries might be missing or incorrect."
        );
    }
    let yes = |yes| {
        if yes {
            "yes"
        } else {
            "no"
        }
    };
    let (hd, pool) = keys(&wallet);
    // Core has a place for each before it looks at the transaction.
    let tx =
        |key: &'_ [u8]| -> Option<[u8; 32]> { key.strip_prefix(b"\x02tx")?.first_chunk().copied() };
    let txs: BTreeSet<_> = raw.records.iter().filter_map(|(key, _)| tx(key.expose())).collect();
    write!(
        out,
        "Wallet info\n===========\nName: {name}\nFormat: {}\nDescriptors: {}\nEncrypted: {}\n\
         HD (hd seed available): {}\nKeypool Size: {pool}\nTransactions: {}\nAddress Book: {}\n",
        raw.format(),
        yes(wallet.is_descriptor_wallet()),
        yes(wallet.is_encrypted()),
        yes(hd),
        txs.len(),
        addresses(&wallet, params),
    )?;
    Ok(())
}

/// The size of Core's address book. Each record of an address that does not read, or is another
/// network's, has a place of its own there.
// Core: script/standard.h CNoDestination, all of which are less than each other
fn addresses(wallet: &CoreWallet, params: &ChainSetup) -> usize {
    let key_io = key_io_params(params);
    let mut known = BTreeSet::new();
    let mut others = 0;
    for (address, entry) in &wallet.address_book {
        let address = std::str::from_utf8(address).ok();
        if let Some(destination) = address.and_then(|text| decode_destination(text, &key_io)) {
            known.insert(destination.script());
        } else {
            let one_each = [entry.label.is_some(), entry.purpose.is_some(), entry.used];
            others +=
                one_each.into_iter().filter(|has| *has).count() + entry.receive_requests.len();
        }
    }
    known.len() + others
}

/// Whether all of the wallet's new addresses come from a seed, and how many are made ahead.
// Core: wallet/wallet.cpp IsHDEnabled and GetKeyPoolSize
fn keys(wallet: &CoreWallet) -> (bool, u32) {
    if !wallet.is_descriptor_wallet() {
        return (wallet.legacy.hd_chain.is_some(), wallet.legacy.pool.len() as u32);
    }
    let active: BTreeSet<_> =
        wallet.active_external.iter().chain(&wallet.active_internal).collect();
    let mut keys = (!active.is_empty(), 0u32);
    for id in active {
        // A wallet whose active descriptor is missing does not load.
        let descriptor = &wallet.descriptors[id].record;
        // Only a range has the star.
        keys.0 &= descriptor.text.contains('*');
        keys.1 = keys.1.wrapping_add(descriptor.range.1.wrapping_sub(descriptor.next_index) as u32);
    }
    keys
}
