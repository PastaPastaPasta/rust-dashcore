use std::collections::BTreeMap;
use std::fs::{File, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use dash_params::ChainSetup;
use rusqlite::types::ToSqlOutput;
use rusqlite::{Connection, ErrorCode, OpenFlags, Transaction};

use super::file::{self, AppIds, Format, OpenFile, is_missing};
use super::fs::WalletFs;
use super::migrate::{MigrateError, apply, migrate};
use super::tables::TableSet;
use crate::keys::Keystore;

/// Why a wallet's file could not be opened or made, with Core's text where Core has one.
#[derive(Debug, thiserror::Error)]
#[error("{text}")]
pub(crate) struct FileError {
    pub status: Status,
    pub text: String,
}

/// What a caller tells apart of Core's `DatabaseStatus`.
// Core: wallet/db.h:246
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Status {
    NotFound,
    /// A Dash Core wallet.
    Core,
    BadFormat,
    Other,
}

impl FileError {
    pub fn new(status: Status, text: impl Into<String>) -> FileError {
        FileError {
            status,
            text: text.into(),
        }
    }

    pub fn other(text: impl Into<String>) -> FileError {
        FileError::new(Status::Other, text)
    }

    /// The text of the `std::filesystem` exception Core's `call` throws.
    pub fn filesystem(call: &str, error: &io::Error, path: &Path) -> FileError {
        let error = error.to_string();
        let reason = error.split(" (os error").next().unwrap_or_default();
        FileError::other(format!("filesystem error: {call}: {reason} [{}]", path.display()))
    }

    fn io(what: &str, path: &Path, error: &io::Error) -> FileError {
        FileError::other(format!("Failed to {what} '{}': {error}", path.display()))
    }

    // Core: wallet/sqlite.cpp:282
    fn in_use() -> FileError {
        FileError::other(
            "SQLiteDatabase: Unable to obtain an exclusive lock on the database, is it being used \
             by another instance of Dash Core?\n",
        )
    }

    fn sql(what: &str, error: &rusqlite::Error) -> FileError {
        match error.sqlite_error_code() {
            Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked) => FileError::in_use(),
            _ => FileError::other(format!("SQLiteDatabase: Failed to {what}: {error}\n")),
        }
    }
}

/// The wallet file in `dir`.
// Core: wallet/db.cpp:78 SQLiteDataFile
pub(crate) fn data_file(dir: &Path) -> PathBuf {
    dir.join("wallet.dat")
}

/// The file that the wallet path `path` means: `path` itself when it is one.
// Core: wallet/db.cpp:64 BDBDataFile
fn named_file(path: &Path) -> PathBuf {
    if path.is_file() {
        return path.to_owned();
    }
    data_file(path)
}

/// A wallet's file while it is being made. A user would not give a copy this name.
fn unfinished(dir: &Path) -> PathBuf {
    beside(&data_file(dir), ".rdashd-new")
}

/// The file of a wallet that was just encrypted, as it was before. A user would not give a copy
/// this name either.
fn unencrypted(dir: &Path) -> PathBuf {
    beside(&data_file(dir), ".rdashd-old")
}

/// `file` with `suffix` after its whole name.
fn beside(file: &Path, suffix: &str) -> PathBuf {
    let mut name = file.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

/// A wallet directory that no other process and no other [`Db`] of this one uses. SQLite's own
/// lock comes too late: recovery moves files before SQLite opens one.
struct DirLock(#[expect(dead_code, reason = "closing it releases the lock")] Option<File>);

impl DirLock {
    fn take(dir: &Path) -> Result<DirLock, FileError> {
        // `dir` may name a data file, which must not be opened here: see `file::OPEN`.
        if !dir.is_dir() {
            return Ok(DirLock(None));
        }
        let locked = File::open(dir).map_err(TryLockError::Error).and_then(|dir| {
            dir.try_lock()?;
            Ok(dir)
        });
        match locked {
            Ok(dir) => Ok(DirLock(Some(dir))),
            Err(TryLockError::WouldBlock) => Err(FileError::in_use()),
            Err(TryLockError::Error(e)) => {
                tracing::info!("Cannot lock the directory {}: {e}", dir.display());
                Ok(DirLock(None))
            }
        }
    }
}

/// An open wallet file, with SQLite's exclusive lock.
pub(crate) struct Db {
    pub conn: Connection,
    file: PathBuf,
    // Fields drop in this order: the connection closes first.
    open: Option<OpenFile>,
    _dir: DirLock,
}

/// Why a wallet's file was not replaced by [`Storage::rebuild`].
pub(crate) enum RebuildError {
    /// The wallet goes on with the file it had.
    Kept(FileError),
    /// The wallet has no open file any more. Loading it again finishes the change or drops it.
    Lost(FileError),
}

impl Db {
    pub fn file(&self) -> &Path {
        &self.file
    }
}

/// How this service opens and makes wallet files.
pub(crate) struct Storage {
    pub fs: Arc<dyn WalletFs>,
    /// SQLite's VFS; its default when `None`.
    pub vfs: Option<&'static str>,
    pub tables: &'static [TableSet],
    pub unsafe_sync: bool,
    ids: AppIds,
}

impl Storage {
    pub fn new(
        params: &ChainSetup,
        fs: Arc<dyn WalletFs>,
        tables: &'static [TableSet],
        unsafe_sync: bool,
    ) -> Storage {
        Storage {
            fs,
            vfs: None,
            tables,
            unsafe_sync,
            ids: AppIds::new(params),
        }
    }

    pub fn format(&self, path: &Path) -> io::Result<Format> {
        file::format(path, self.ids)
    }

    /// Opens the wallet at `path`, after it has finished what a crash left undone.
    // Core: wallet/walletdb.cpp:1299 MakeDatabase
    pub fn open(&self, path: &Path, verify: bool) -> Result<Db, FileError> {
        let lock = DirLock::take(path)?;
        self.recover(path)?;
        self.open_locked(path, lock, verify)
    }

    // Core: wallet/sqlite.cpp:244 Open, :187 Verify
    fn open_locked(&self, path: &Path, lock: DirLock, verify: bool) -> Result<Db, FileError> {
        let named = named_file(path);
        let format = self.format(&named).map_err(|e| FileError::io("read", &named, &e))?;
        let refused = |why| format!("Failed to load database path '{}'. {why}", path.display());
        if format == Format::Core {
            return Err(FileError::new(
                Status::Core,
                refused("It is a Dash Core wallet; import it with rdash-wallet import-core."),
            ));
        }
        if format != Format::Ours || named == path {
            return Err(FileError::new(
                Status::BadFormat,
                refused("Data is not in recognized format."),
            ));
        }
        let file = named;
        let (conn, open) = self.open_file(&file)?;
        if verify {
            check_integrity(&conn)?;
        }
        Ok(Db {
            conn,
            file,
            open: Some(open),
            _dir: lock,
        })
    }

    /// The caller drops the connection first.
    fn open_file(&self, file: &Path) -> Result<(Connection, OpenFile), FileError> {
        let open = OpenFile::new(file).map_err(|e| FileError::io("read", file, &e))?;
        let conn = self.connect(file)?;
        self.lock_and_configure(&conn).map_err(|e| FileError::sql("open database", &e))?;
        if conn.is_readonly("main").unwrap_or(true) {
            return Err(FileError::other(
                "SQLiteDatabase: Database opened in readonly mode but read-write permissions are \
                 needed",
            ));
        }
        Ok((conn, open))
    }

    fn connect(&self, file: &Path) -> Result<Connection, FileError> {
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = match self.vfs {
            Some(vfs) => Connection::open_with_flags_and_vfs(file, flags, vfs),
            None => Connection::open_with_flags(file, flags),
        };
        let conn = conn.map_err(|e| FileError::sql("open database", &e))?;
        conn.busy_timeout(Duration::ZERO).map_err(|e| FileError::sql("open database", &e))?;
        Ok(conn)
    }

    // Core: wallet/sqlite.cpp:276-296
    fn lock_and_configure(&self, conn: &Connection) -> rusqlite::Result<()> {
        conn.execute_batch(
            "PRAGMA locking_mode = EXCLUSIVE;
             PRAGMA temp_store = MEMORY;
             PRAGMA foreign_keys = OFF;
             PRAGMA fullfsync = TRUE;
             BEGIN EXCLUSIVE;
             COMMIT;
             PRAGMA journal_mode = DELETE;",
        )?;
        let synchronous = if self.unsafe_sync {
            tracing::info!(
                "WARNING SQLite is configured to not wait for data to be flushed to disk. Data \
                 loss and corruption may occur."
            );
            "OFF"
        } else {
            "FULL"
        };
        conn.pragma_update(None, "synchronous", synchronous)
    }

    /// Makes the wallet in `dir` with what `fill` writes, whole or not at all, and opens it.
    pub fn create(
        &self,
        dir: &Path,
        fill: impl FnOnce(&Transaction<'_>) -> rusqlite::Result<()>,
    ) -> Result<Db, FileError> {
        self.check_free(dir)?;
        self.create_dirs(dir)?;
        let lock = DirLock::take(dir)?;
        self.recover(dir)?;
        self.check_free(dir)?;
        let file = data_file(dir);
        let new = unfinished(dir);
        self.fs.create(&new).map_err(|e| FileError::io("create", &new, &e))?;
        let built = self.build(&new, fill).and_then(|()| match self.unsafe_sync {
            true => Ok(()),
            false => self.sync_file(&new),
        });
        if let Err(e) = built.and_then(|()| self.publish(dir, &new, &file)) {
            let _ = self.fs.remove(&new);
            return Err(e);
        }
        self.open_locked(dir, lock, false)
    }

    // Core: wallet/walletdb.cpp:1336
    fn check_free(&self, dir: &Path) -> Result<(), FileError> {
        let file = named_file(dir);
        match self.format(&file) {
            Ok(Format::Missing) => Ok(()),
            // `create_dirs` refuses it.
            Ok(format) if file == dir && format != Format::Core => Ok(()),
            Ok(_) => Err(FileError::other(format!(
                "Failed to create database path '{}'. Database already exists.",
                dir.display()
            ))),
            Err(e) => Err(FileError::io("read", &file, &e)),
        }
    }

    // Core: util/fs_helpers.cpp:312 TryCreateDirectories
    fn create_dirs(&self, dir: &Path) -> Result<(), FileError> {
        let error = |e: io::Error| {
            let e = match e.kind() {
                io::ErrorKind::AlreadyExists => io::Error::other("Not a directory"),
                _ => e,
            };
            FileError::filesystem("cannot create directories", &e, dir)
        };
        let mut missing: Vec<&Path> = dir.ancestors().take_while(|dir| !dir.is_dir()).collect();
        while let Some(dir) = missing.pop() {
            match self.fs.create_dir(dir) {
                Err(_) if dir.is_dir() => {}
                made => made.map_err(error)?,
            }
            if let Some(parent) = dir.parent() {
                self.sync_dir(parent).map_err(|e| {
                    // Another try would take it for one that has a durable name.
                    let _ = self.fs.remove_dir(dir);
                    error(e)
                })?;
            }
        }
        Ok(())
    }

    /// Fills the empty file `new`. Nobody reads it before it is synced, so it needs no journal on
    /// disk.
    fn build(
        &self,
        new: &Path,
        fill: impl FnOnce(&Transaction<'_>) -> rusqlite::Result<()>,
    ) -> Result<(), FileError> {
        let sql = |e: rusqlite::Error| FileError::sql("create new database", &e);
        let mut conn = self.connect(new)?;
        conn.execute_batch(
            "PRAGMA journal_mode = MEMORY;
             PRAGMA synchronous = OFF;
             PRAGMA temp_store = MEMORY;
             PRAGMA foreign_keys = OFF;",
        )
        .map_err(sql)?;
        let tx = conn.transaction().map_err(sql)?;
        tx.pragma_update(None, "application_id", i32::from_be_bytes(self.ids.ours)).map_err(sql)?;
        apply(&tx, self.tables, &BTreeMap::new()).map_err(sql)?;
        fill(&tx).map_err(sql)?;
        tx.commit().map_err(sql)?;
        conn.close().map_err(|(_, e)| sql(e))
    }

    fn sync_file(&self, file: &Path) -> Result<(), FileError> {
        self.fs.sync_file(file).map_err(|e| FileError::io("sync", file, &e))
    }

    /// Gives the finished file its name.
    fn publish(&self, dir: &Path, new: &Path, file: &Path) -> Result<(), FileError> {
        // A journal without its database would be played back into the new one.
        self.wipe_journal(file)?;
        self.rename(new, file)?;
        self.sync_dir(dir).map_err(|e| {
            let _ = self.fs.remove(file);
            FileError::io("sync", dir, &e)
        })
    }

    fn rename(&self, from: &Path, to: &Path) -> Result<(), FileError> {
        self.fs.rename(from, to).map_err(|e| FileError::io("rename", from, &e))
    }

    fn sync_dir(&self, dir: &Path) -> io::Result<()> {
        if self.unsafe_sync {
            return Ok(());
        }
        self.fs.sync_dir(dir)
    }

    /// Overwrites a file and removes it, so that the secret keys in it are not left on the disk.
    // A file system that writes elsewhere, or a flash disk, may keep them all the same.
    fn wipe(&self, file: &Path) -> io::Result<()> {
        self.fs.overwrite_zero(file)?;
        self.fs.sync_file(file)?;
        self.fs.remove(file)
    }

    /// Wipes the rollback journal of `file`, which has old pages of it.
    fn wipe_journal(&self, file: &Path) -> Result<(), FileError> {
        let journal = beside(file, "-journal");
        match self.wipe(&journal) {
            Err(e) if !is_missing(&e) => Err(FileError::io("remove", &journal, &e)),
            _ => Ok(()),
        }
    }

    /// Wipes the file from before the encryption, now that `wallet.dat` is the new one, whose name
    /// has to be durable first, also with `unsafe_sync`.
    fn wipe_unencrypted(&self, dir: &Path) -> Result<(), FileError> {
        let old = unencrypted(dir);
        self.fs
            .sync_dir(dir)
            .and_then(|()| self.wipe(&old))
            .and_then(|()| self.fs.sync_dir(dir))
            .map_err(|e| FileError::io("wipe", &old, &e))
    }

    /// Replaces the file of `db`, which has no transaction under way, by a new one with what `fill`
    /// writes from the old one. The old one is wiped: the inner error says why it was not, and the
    /// next [`open`](Self::open) does it then. A crash leaves the old wallet or the new one.
    pub fn rebuild(
        &self,
        db: &mut Db,
        fill: impl FnOnce(&Connection, &Transaction<'_>) -> rusqlite::Result<()>,
    ) -> Result<Result<(), FileError>, RebuildError> {
        let file = db.file.clone();
        let dir = file.parent().expect("a file in a directory");
        let (new, old) = (unfinished(dir), unencrypted(dir));
        let kept = |e| {
            let _ = self.fs.remove(&new);
            RebuildError::Kept(e)
        };
        self.fs.create(&new).map_err(|e| RebuildError::Kept(FileError::io("create", &new, &e)))?;
        let built = self.build(&new, |tx| fill(&db.conn, tx));
        built.and_then(|()| self.sync_file(&new)).map_err(kept)?;
        let closed = Connection::open_in_memory().map_err(|e| FileError::sql("close", &e));
        let closed = closed.map_err(kept)?;
        // SQLite removes the journal when it closes the file, and leaves its bytes on the disk.
        let wiped = self.wipe_journal(&file);
        // Closing it is what writes nothing more to it, and frees its name.
        drop(std::mem::replace(&mut db.conn, closed));
        db.open = None;

        let moved = wiped.and_then(|()| self.rename(&file, &old)).and_then(|()| {
            self.rename(&new, &file).inspect_err(|_| {
                let _ = self.fs.rename(&old, &file);
            })
        });
        let opened = self.open_file(&file).and_then(|opened| {
            if moved.is_ok() {
                self.check_replacement(&opened.0, &file, &old)?;
            }
            Ok(opened)
        });
        match (moved, opened) {
            (Ok(()), Ok((conn, open))) => {
                (db.conn, db.open) = (conn, Some(open));
                Ok(self.wipe_unencrypted(dir))
            }
            (Err(e), Ok((conn, open))) => {
                (db.conn, db.open) = (conn, Some(open));
                Err(kept(e))
            }
            (_, Err(e)) => Err(RebuildError::Lost(e)),
        }
    }

    /// Whether `file` is one that this program left: the crash may have torn its header.
    fn is_left(&self, file: &Path) -> Result<bool, FileError> {
        let format = self.format(file).map_err(|e| FileError::io("read", file, &e))?;
        Ok(matches!(format, Format::Ours | Format::Blank | Format::Unknown) && file.is_file())
    }

    /// Fails when `file` is not the wallet of `old` after its encryption: `old` can then be the only
    /// copy of the keys.
    fn check_replacement(
        &self,
        conn: &Connection,
        file: &Path,
        old: &Path,
    ) -> Result<(), FileError> {
        check_integrity(conn)?;
        // It cannot be read when a crash came while it was wiped.
        let was = self.connect(old).ok().and_then(|conn| Keystore::identity(&conn));
        let is = Keystore::identity(conn);
        if is.is_some_and(|(id, encrypted)| encrypted && was.is_none_or(|was| was.0 == id)) {
            return Ok(());
        }
        Err(FileError::other(format!(
            "{} is not the encrypted form of the wallet that is still in {}",
            file.display(),
            old.display()
        )))
    }

    /// Finishes an encryption that a crash interrupted, and removes a wallet that it left
    /// unfinished (WL2 design §17.3). A crash meanwhile leaves the same work for the next time.
    fn recover(&self, dir: &Path) -> Result<(), FileError> {
        let (file, new, old) = (data_file(dir), unfinished(dir), unencrypted(dir));
        let is_new = self.is_left(&new)?;
        if self.is_left(&old)? {
            let format = self.format(&file).map_err(|e| FileError::io("read", &file, &e))?;
            if format == Format::Missing && !is_new {
                tracing::info!("Renaming {} back", old.display());
                self.rename(&old, &file)?;
                return self.sync_dir(dir).map_err(|e| FileError::io("sync", dir, &e));
            }
            let is_moved = format != Format::Missing;
            let replacement = match is_moved {
                true => &file,
                false => &new,
            };
            let (conn, open) = self.open_file(replacement)?;
            self.check_replacement(&conn, replacement, &old)?;
            drop((conn, open));
            if !is_moved {
                // The new file was complete before the old one lost its name.
                tracing::info!("Finishing the encryption of {}", file.display());
                self.wipe_journal(&file)?;
                self.rename(&new, &file)?;
            }
            tracing::info!("Wiping {}", old.display());
            self.wipe_unencrypted(dir)?;
        }
        if !self.is_left(&new)? {
            return Ok(());
        }
        tracing::info!("Removing {}", new.display());
        self.fs
            .remove(&new)
            .and_then(|()| self.sync_dir(dir))
            .map_err(|e| FileError::io("remove", &new, &e))
    }

    /// Brings the tables of `db` up to date.
    pub fn migrate(&self, db: &mut Db) -> Result<(), MigrateError> {
        migrate(&mut db.conn, self.tables)
    }
}

/// Copies the rows of every table but those in `except` between two files with the same tables,
/// into empty ones.
pub(crate) fn copy_rows(
    from: &Connection,
    to: &Transaction<'_>,
    except: &[&str],
) -> rusqlite::Result<()> {
    let mut tables = to.prepare(
        "SELECT name FROM sqlite_schema WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
    )?;
    let tables: Vec<String> =
        tables.query_map((), |row| row.get(0))?.collect::<rusqlite::Result<_>>()?;
    for table in tables.iter().filter(|table| !except.contains(&table.as_str())) {
        let mut select = from.prepare(&format!("SELECT * FROM {table}"))?;
        let columns = select.column_count();
        let places = vec!["?"; columns].join(", ");
        let mut insert = to.prepare(&format!("INSERT INTO {table} VALUES ({places})"))?;
        let mut rows = select.query(())?;
        while let Some(row) = rows.next()? {
            for n in 0..columns {
                insert.raw_bind_parameter(n + 1, ToSqlOutput::Borrowed(row.get_ref(n)?))?;
            }
            insert.raw_execute()?;
        }
    }
    Ok(())
}

// Core: wallet/sqlite.cpp:210-240
fn check_integrity(conn: &Connection) -> Result<(), FileError> {
    let failed = |e: rusqlite::Error| {
        FileError::other(format!(
            "SQLiteDatabase: Failed to execute statement to verify database: {e}"
        ))
    };
    let mut statement = conn.prepare("PRAGMA integrity_check").map_err(failed)?;
    let rows = statement.query_map((), |row| row.get::<_, String>(0)).map_err(failed)?;
    let mut error = String::new();
    for row in rows {
        let row = row.map_err(failed)?;
        if row != "ok" {
            error += &row;
            error.push('\n');
        }
    }
    if error.is_empty() {
        return Ok(());
    }
    Err(FileError::other(format!("Failed to verify database\n{error}")))
}
