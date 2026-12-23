use std::collections::BTreeMap;
use std::fs::{self, DirEntry, File, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use dash_params::ChainSetup;
use rusqlite::{Connection, ErrorCode, OpenFlags, Transaction};

use super::file::{self, AppIds, Format, OpenFile, is_missing};
use super::fs::{WalletFs, lock_file};
use super::migrate::{MigrateError, apply, migrate};
use super::tables::TableSet;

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

/// `file` with `suffix` after its whole name.
fn beside(file: &Path, suffix: &str) -> PathBuf {
    let mut name = file.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

/// Whether a crash may have left files of a wallet in `dir` for [`Storage::recover`].
fn is_unfinished(dir: &Path) -> bool {
    let is_ours = |entry: io::Result<DirEntry>| {
        entry.is_ok_and(|e| e.file_name().as_encoded_bytes().starts_with(b"wallet.dat.rdashd-"))
    };
    fs::read_dir(dir).is_ok_and(|mut entries| entries.any(is_ours))
}

/// A wallet directory that no other process and no other [`Db`] of this one uses. SQLite's own
/// lock comes too late: recovery moves files before SQLite opens one.
///
/// It is the lock of a file, since Windows cannot lock a directory and Linux locks one on NFS for
/// this machine only. The file stays when the lock goes.
struct DirLock(File);

impl Drop for DirLock {
    fn drop(&mut self) {
        // Closing it is not enough: a command that is being started has the descriptor too until it
        // runs, and with it the lock.
        let _ = self.0.unlock();
    }
}

impl DirLock {
    fn take(dir: &Path) -> Result<DirLock, FileError> {
        // Not Core's `.walletlock`, which a running Dash Core can have in the same directory.
        let path = beside(&data_file(dir), ".rdashd-lock");
        lock_file(&path).map(DirLock).map_err(|e| match e {
            TryLockError::WouldBlock => FileError::in_use(),
            TryLockError::Error(e) => FileError::io("lock", &path, &e),
        })
    }
}

/// An open wallet file, with SQLite's exclusive lock.
pub(crate) struct Db {
    pub conn: Connection,
    file: PathBuf,
    // Fields drop in this order: the connection closes first.
    _open: OpenFile,
    _dir: DirLock,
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
        // Where nothing is ours, nothing is left behind, not even a lock's file.
        if let Err(e) = self.our_file(path)
            && !is_unfinished(path)
        {
            return Err(e);
        }
        let lock = DirLock::take(path)?;
        self.recover(path)?;
        self.open_locked(path, lock, verify)
    }

    /// The file of the wallet at `path`, which has to be one of ours.
    fn our_file(&self, path: &Path) -> Result<PathBuf, FileError> {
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
        Ok(named)
    }

    // Core: wallet/sqlite.cpp:244 Open, :187 Verify
    fn open_locked(&self, path: &Path, lock: DirLock, verify: bool) -> Result<Db, FileError> {
        let file = self.our_file(path)?;
        let open = OpenFile::new(&file).map_err(|e| FileError::io("read", &file, &e))?;
        let conn = self.connect(&file)?;
        self.lock_and_configure(&conn).map_err(|e| FileError::sql("open database", &e))?;
        if conn.is_readonly("main").unwrap_or(true) {
            return Err(FileError::other(
                "SQLiteDatabase: Database opened in readonly mode but read-write permissions are \
                 needed",
            ));
        }
        if verify {
            check_integrity(&conn)?;
        }
        Ok(Db {
            conn,
            file,
            _open: open,
            _dir: lock,
        })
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
        if let Err(e) = self.build(&new, fill).and_then(|()| self.publish(dir, &new, &file)) {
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
        conn.close().map_err(|(_, e)| sql(e))?;
        if !self.unsafe_sync {
            self.fs.sync_file(new).map_err(|e| FileError::io("sync", new, &e))?;
        }
        Ok(())
    }

    /// Gives the finished file its name.
    fn publish(&self, dir: &Path, new: &Path, file: &Path) -> Result<(), FileError> {
        // A journal without its database would be played back into the new one.
        let journal = beside(file, "-journal");
        match self.fs.remove(&journal) {
            Err(e) if !is_missing(&e) => return Err(FileError::io("remove", &journal, &e)),
            _ => {}
        }
        self.fs.rename(new, file).map_err(|e| FileError::io("rename", new, &e))?;
        self.sync_dir(dir).map_err(|e| {
            let _ = self.fs.remove(file);
            FileError::io("sync", dir, &e)
        })
    }

    fn sync_dir(&self, dir: &Path) -> io::Result<()> {
        if self.unsafe_sync {
            return Ok(());
        }
        self.fs.sync_dir(dir)
    }

    /// Removes a wallet that a crash left unfinished (WL2 design §17.3).
    fn recover(&self, dir: &Path) -> Result<(), FileError> {
        let new = unfinished(dir);
        match self.format(&new).map_err(|e| FileError::io("read", &new, &e))? {
            // Unknown: the crash tore the header.
            Format::Ours | Format::Blank | Format::Unknown if new.is_file() => {}
            _ => return Ok(()),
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
