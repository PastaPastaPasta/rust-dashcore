//! The wallets in a wallet directory of Dash Core's.

use std::path::{Path, PathBuf};

use super::{HEADER, file_of, is_berkeley_db, sqlite};
use crate::netstate::open_regular_file;

/// What [`find`] found, sorted.
#[derive(Debug, Default)]
pub struct Found {
    /// The names Core has for the wallets: paths from the wallet directory, and the empty one for
    /// its own `wallet.dat`.
    pub wallets: Vec<PathBuf>,
    /// What did not read, and why. There can be wallets in it.
    pub unread: Vec<(PathBuf, std::io::Error)>,
}

/// The wallets that Core's `listwalletdir` lists for `wallet_dir`. The data directory of another
/// network is passed over, which a wallet directory without a name of its own can have in it.
// Core: wallet/db.cpp:19 ListDatabases
pub fn find(wallet_dir: &Path, message_start: [u8; 4]) -> Found {
    let mut found = Found::default();
    let mut dirs = vec![wallet_dir.to_owned()];
    while let Some(dir) = dirs.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) => {
                found.unread.push((dir, e));
                continue;
            }
        };
        let top = dir == wallet_dir;
        for entry in entries {
            let (path, kind) = match entry.and_then(|entry| Ok((entry.path(), entry.file_type()?)))
            {
                Ok(entry) => entry,
                Err(e) => {
                    found.unread.push((dir.clone(), e));
                    continue;
                }
            };
            let name = path.strip_prefix(wallet_dir).unwrap_or(&path);
            // Core takes a link to a directory too, and does not go into it.
            if path.is_dir() {
                if is_wallet(&path, message_start) {
                    found.wallets.push(name.to_owned());
                }
                if kind.is_dir() && !(top && path.join("blocks").is_dir()) {
                    dirs.push(path);
                }
            } else if top && kind.is_file() {
                if name == Path::new("wallet.dat") {
                    found.wallets.push(PathBuf::new());
                } else if path.extension().is_none_or(|end| end != "bak") && is_bdb(&path) {
                    found.wallets.push(name.to_owned());
                }
            }
        }
    }
    found.wallets.sort();
    found.unread.sort_by(|(a, _), (b, _)| a.cmp(b));
    found
}

fn header(path: &Path) -> Option<([u8; HEADER], u64)> {
    use std::io::Read as _;

    let mut header = [0; HEADER];
    let mut file = open_regular_file(path).ok()?;
    file.read_exact(&mut header).ok()?;
    Some((header, file.metadata().ok()?.len()))
}

// Core: wallet/db.cpp:83 IsBDBFile
fn is_bdb(path: &Path) -> bool {
    header(path).is_some_and(|(header, size)| size >= 4096 && is_berkeley_db(&header))
}

// Core: wallet/db.cpp:108 IsSQLiteFile
fn is_wallet(dir: &Path, message_start: [u8; 4]) -> bool {
    let file = file_of(dir);
    is_bdb(&file)
        || header(&file).is_some_and(|(header, size)| {
            size >= 512 && header.starts_with(sqlite::MAGIC) && header[68..72] == message_start
        })
}
