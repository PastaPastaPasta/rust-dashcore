//! The SQLite container of Core's descriptor wallets: one table of keys and values.

use std::path::Path;

use rusqlite::config::DbConfig;
use rusqlite::limits::Limit;
use rusqlite::types::ValueRef;
use rusqlite::{Connection, ErrorCode, OpenFlags};

use super::{HEADER, MAX_FILE, MAX_RECORDS, RawWallet, TOO_MANY_RECORDS, WalletError, io_error};

/// The first bytes of every SQLite file.
pub(super) const MAGIC: &[u8; 16] = b"SQLite format 3\0";

/// No record comes near this; SQLite's own limit is 1 GB.
const MAX_BLOB: i32 = 64 << 20;

/// Core's `PRAGMA user_version`.
// Core: wallet/sqlite.cpp WALLET_SCHEMA_VERSION
const SCHEMA_VERSION: i32 = 0;

/// All that Core creates: type, name, table, SQL.
// Core: wallet/sqlite.cpp SQLiteDatabase::Open; the index is the primary key's.
const SCHEMA: [[&str; 4]; 2] = [
    [
        "table",
        "main",
        "main",
        "CREATE TABLE main(key BLOB PRIMARY KEY NOT NULL, value BLOB NOT NULL)",
    ],
    ["index", "sqlite_autoindex_main_1", "main", ""],
];

const OTHER_TABLES: &str =
    "a wallet has the one table Dash Core makes, and no other tables, indexes or views";

/// Reads every record, in the table's order. The file is opened read-only: one that another
/// program has open, or that needs its journal rolled back, is refused, not repaired.
///
/// `header` is the file's first bytes.
// Core: wallet/sqlite.cpp SQLiteDatabase::Verify, and SQLiteBatch's cursor
pub(super) fn read(path: &Path, header: &[u8; HEADER]) -> Result<RawWallet, WalletError> {
    // Core writes a rollback journal; a write-ahead log would make a reader create files.
    if header[18..20] != [1, 1] {
        return Err(WalletError::Container("the database is in write-ahead mode".to_owned()));
    }
    // SQLite reads the whole schema before it answers anything, so a schema of other than two rows
    // is refused here: the first page is a leaf (13) with that many cells.
    if header[100] != 13 || header[103..] != [0, 2] {
        return Err(WalletError::Container(OTHER_TABLES.to_owned()));
    }
    // Without a link or a `file:` at its start, SQLite takes the path as it is and looks beside it.
    // On Windows it follows no link.
    #[cfg(unix)]
    let full = std::fs::canonicalize(path);
    #[cfg(not(unix))]
    let full = std::path::absolute(path);
    let path = &full.map_err(|source| io_error(path, source))?;
    own_files(path)?;
    let magic: [u8; 4] = *header[68..].first_chunk().expect("it is longer");
    let records = read_records(path, magic).map_err(|error| match error {
        ReadError::Sqlite(error) => sqlite_error(&error),
        ReadError::Other(why) => WalletError::Container(why),
    })?;
    Ok(RawWallet {
        network_magic: Some(magic),
        records,
    })
}

/// Refuses a file beside the wallet that SQLite must not open. This doesn't stop a program that puts
/// one there afterwards.
fn own_files(path: &Path) -> Result<(), WalletError> {
    let beside = |end| {
        let mut name = path.as_os_str().to_owned();
        name.push(end);
        match std::fs::symlink_metadata(&name) {
            Ok(file) => Ok(Some(file)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(source) => Err(io_error(name.as_ref(), source)),
        }
    };
    // Whatever the wallet's header says, SQLite reads a log that is there, and for that makes and
    // writes a `-shm` file.
    if beside("-wal")?.is_some() {
        return Err(WalletError::Container("a write-ahead log is beside it".to_owned()));
    }
    // SQLite opens and closes the journal. If that is another file under its name, this process loses
    // its locks on that one.
    if let Some(journal) = beside("-journal")? {
        #[cfg(unix)]
        let alone = std::os::unix::fs::MetadataExt::nlink(&journal) == 1;
        #[cfg(not(unix))]
        let alone = true;
        if !journal.is_file() || !alone {
            let why = "its -journal file is a link or no file";
            return Err(WalletError::Container(why.to_owned()));
        }
    }
    Ok(())
}

enum ReadError {
    Sqlite(rusqlite::Error),
    Other(String),
}

impl From<rusqlite::Error> for ReadError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sqlite(error)
    }
}

fn read_records(path: &Path, magic: [u8; 4]) -> Result<Vec<super::RawRecord>, ReadError> {
    let other = |why: &str| ReadError::Other(why.to_owned());
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    // The schema is the file's, and nothing in it may run before it is checked.
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_TRUSTED_SCHEMA, false)?;
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true)?;
    conn.set_limit(Limit::SQLITE_LIMIT_LENGTH, MAX_BLOB)?;
    // One read transaction, so every statement sees the same file.
    let conn = conn.unchecked_transaction()?;
    // The file was looked at before SQLite opened it by its path, so this one can be another.
    let mode: String = conn.query_row("PRAGMA journal_mode", [], |row| row.get(0))?;
    let pages: i64 = conn.query_row("PRAGMA page_count", [], |row| row.get(0))?;
    let page_size: i64 = conn.query_row("PRAGMA page_size", [], |row| row.get(0))?;
    let id: i32 = conn.query_row("PRAGMA application_id", [], |row| row.get(0))?;
    if mode != "delete"
        || id.to_be_bytes() != magic
        || pages.saturating_mul(page_size) > MAX_FILE as i64
    {
        return Err(other("the file changed while it was read"));
    }
    let version: i32 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if version != SCHEMA_VERSION {
        return Err(ReadError::Other(format!("unknown wallet schema version {version}")));
    }
    // Exactly Core's: the integrity check would evaluate any constraint or indexed expression.
    let schema: Vec<[String; 4]> = conn
        .prepare(
            "SELECT type, name, tbl_name, ifnull(sql, '') FROM sqlite_schema ORDER BY name LIMIT 3",
        )?
        .query_map([], |row| Ok([row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?]))?
        .collect::<Result<_, _>>()?;
    if schema != SCHEMA {
        return Err(other(OTHER_TABLES));
    }
    // Besides damage, this rules out pages that are used twice, so what follows is no larger than
    // the file.
    let check: String = conn.query_row("PRAGMA integrity_check(1)", [], |row| row.get(0))?;
    if check != "ok" {
        return Err(other("the database is damaged"));
    }
    let mut statement = conn.prepare("SELECT key, value FROM main NOT INDEXED")?;
    let mut rows = statement.query([])?;
    let mut records = Vec::new();
    while let Some(row) = rows.next()? {
        let column = |index| match row.get_ref(index)? {
            ValueRef::Blob(bytes) | ValueRef::Text(bytes) => Ok(bytes.into()),
            _ => Err(other("a record is not made of bytes")),
        };
        if records.len() == MAX_RECORDS {
            return Err(other(TOO_MANY_RECORDS));
        }
        records.push((column(0)?, column(1)?));
    }
    Ok(records)
}

fn sqlite_error(error: &rusqlite::Error) -> WalletError {
    let code = error.sqlite_error().map(|e| (e.code, e.extended_code));
    match code {
        Some((ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked, _)) => WalletError::InUse,
        // A read-only connection cannot roll a journal back.
        Some((ErrorCode::ReadOnly | ErrorCode::CannotOpen, _)) => WalletError::UncleanShutdown,
        // The code alone: a message may quote the file.
        Some((_, code)) => WalletError::Container(format!("SQLite error {code}")),
        None => WalletError::Container("the wallet table does not read".to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_put_in_the_place_of_the_one_looked_at_is_refused() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/wallet/desc-watch.dat");
        let file = std::fs::read(path).unwrap();
        let mut header: [u8; HEADER] = *file.first_chunk().unwrap();
        assert!(read(path.as_ref(), &header).is_ok());
        // Of another network.
        header[68] ^= 1;
        let error = read(path.as_ref(), &header).unwrap_err().to_string();
        assert!(error.contains("the file changed"), "{error}");
    }
}
