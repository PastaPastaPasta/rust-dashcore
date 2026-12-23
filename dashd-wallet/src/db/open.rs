use std::collections::BTreeMap;
use std::fs::{self, File, TryLockError};
use std::io;
use std::path::{self, Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use dash_params::ChainSetup;
use rusqlite::backup::{Backup, StepResult};
use rusqlite::ffi::{self, SQLITE_BUSY};
use rusqlite::{Connection, ErrorCode, OpenFlags, Transaction};

use super::file::{self, AppIds, FileId, Format, OpenFile, is_missing, unless_open};
use super::fs::WalletFs;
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
    /// `FAILED_ALREADY_EXISTS`.
    Exists,
    /// `FAILED_INVALID_BACKUP_FILE`.
    NoBackup,
    /// Core has caught an exception.
    Unexpected,
    Other,
}

/// The message of `strerror`.
fn reason(error: &io::Error) -> String {
    let error = error.to_string();
    error.split(" (os error").next().unwrap_or_default().to_owned()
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
        FileError::other(format!(
            "filesystem error: {call}: {} [{}]",
            reason(error),
            path.display()
        ))
    }

    /// [`filesystem`](Self::filesystem) for `copy_file`.
    fn copy(error: &io::Error, from: &Path, to: &Path) -> FileError {
        FileError::other(format!(
            "filesystem error: cannot copy file: {} [{}] [{}]",
            reason(error),
            from.display(),
            to.display()
        ))
    }

    fn unexpected(self) -> FileError {
        FileError {
            status: Status::Unexpected,
            ..self
        }
    }

    fn recognized(path: &Path, format: Format) -> Result<(), FileError> {
        let (status, why) = match format {
            Format::Ours => return Ok(()),
            Format::Core => {
                (Status::Core, "It is a Dash Core wallet; import it with rdash-wallet import-core.")
            }
            _ => (Status::BadFormat, "Data is not in recognized format."),
        };
        let path = path.display();
        Err(FileError::new(status, format!("Failed to load database path '{path}'. {why}")))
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

/// `file` while it is being made. A user would not give a copy this name.
fn unfinished(file: &Path) -> PathBuf {
    beside(file, ".rdashd-new")
}

/// Whether `file` has a name of those this service removes or reads on its own.
fn is_reserved(file: &Path) -> bool {
    let extension = file.extension().unwrap_or_default();
    extension.as_encoded_bytes().starts_with(b"rdashd-")
}

/// `file` with `suffix` after its whole name.
fn beside(file: &Path, suffix: &str) -> PathBuf {
    let mut name = file.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

/// A wallet directory that no other process and no other [`Db`] of this one uses. SQLite's own
/// lock comes too late: recovery moves files before SQLite opens one.
pub(crate) struct DirLock(Option<File>);

impl Drop for DirLock {
    fn drop(&mut self) {
        // Closing it is not enough: a command that is being started has the descriptor too until it
        // runs, and with it the lock.
        if let Some(dir) = &self.0 {
            let _ = dir.unlock();
        }
    }
}

impl DirLock {
    pub fn take(dir: &Path) -> Result<DirLock, FileError> {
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
    storage: Storage,
    // Fields drop in this order: the connection closes first.
    _open: OpenFile,
    _dir: DirLock,
}

impl Db {
    pub fn file(&self) -> &Path {
        &self.file
    }

    /// Copies the wallet to `dest`, whole or not at all. A database that was there is replaced,
    /// unless somebody uses it. Needs a connection without a transaction.
    // Core: wallet/sqlite.cpp:343
    pub fn backup(&self, dest: &Path) -> Result<(), FileError> {
        static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
        let _alone = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
        let failed = |e| FileError::io("back up to", dest, &e);
        let mut dest = path::absolute(dest).map_err(failed)?;
        let dir = |dest: &Path| dest.parent().map(Path::to_owned).unwrap_or_default();
        let mut replaced = None;
        match fs::canonicalize(&dest) {
            Ok(file) if file.is_file() => {
                let open = OpenFile::new(&file).map_err(failed)?;
                let conn = self.storage.connect(&file)?;
                conn.execute_batch("BEGIN EXCLUSIVE").map_err(|e| FileError::sql("lock", &e))?;
                replaced = Some((conn, open));
                dest = file;
            }
            Ok(_) => return Err(failed(io::Error::other("Not a file"))),
            // A link that names no file yet is followed, as by SQLite.
            Err(e) if is_missing(&e) => {
                while let Ok(target) = fs::read_link(&dest) {
                    dest = dir(&dest).join(target);
                }
            }
            Err(e) => return Err(failed(e)),
        }
        if is_reserved(&dest) {
            return Err(failed(io::Error::other("The name is reserved")));
        }
        // Where a wallet may be, its directory's lock keeps a create, a load and a restore away.
        let _wallet = match dest == data_file(&dir(&dest)) {
            true => {
                // One that is made after this would not be locked.
                fs::metadata(dir(&dest)).map_err(failed)?;
                Some(DirLock::take(&dir(&dest))?)
            }
            false => None,
        };
        let new = beside(&dest, ".rdashd-backup");
        // Of a crash, since this is the only backup.
        self.storage.remove_any(&new)?;
        self.storage.make(&new, &dest, |new| {
            self.storage.fill(new, |conn| match Backup::new(&self.conn, conn)?.step(-1)? {
                StepResult::Done => Ok(()),
                _ => Err(rusqlite::Error::SqliteFailure(ffi::Error::new(SQLITE_BUSY), None)),
            })
        })?;
        drop(replaced);
        // The new file stays when this fails: the old one is gone.
        self.storage.sync_dir(&dir(&dest)).map_err(failed)
    }
}

/// What [`Storage::restore`] has made besides the wallet's file.
pub(crate) struct Restored {
    pub lock: DirLock,
    pub file: Option<FileId>,
    pub made_dir: bool,
}

/// How this service opens and makes wallet files.
#[derive(Clone)]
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
    pub fn open_locked(&self, path: &Path, lock: DirLock, verify: bool) -> Result<Db, FileError> {
        let named = named_file(path);
        let format = match self.format(&named).map_err(|e| FileError::io("read", &named, &e))? {
            Format::Ours if named == path => Format::Unknown,
            format => format,
        };
        FileError::recognized(path, format)?;
        let file = named;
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
            storage: self.clone(),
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
        self.make_wallet(dir, |new| self.build(new, fill))?;
        self.open_locked(dir, lock, false)
    }

    // Core: wallet/walletdb.cpp:1336
    pub fn check_free(&self, dir: &Path) -> Result<(), FileError> {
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

    /// Whether it has made `dir`.
    // Core: util/fs_helpers.cpp:312 TryCreateDirectories
    fn create_dirs(&self, dir: &Path) -> Result<bool, FileError> {
        let error = |e: io::Error| {
            let e = match e.kind() {
                io::ErrorKind::AlreadyExists => io::Error::other("Not a directory"),
                _ => e,
            };
            FileError::filesystem("cannot create directories", &e, dir)
        };
        let mut missing: Vec<&Path> = dir.ancestors().take_while(|dir| !dir.is_dir()).collect();
        let mut made_last = false;
        while let Some(dir) = missing.pop() {
            made_last = match self.fs.create_dir(dir) {
                Err(_) if dir.is_dir() => false,
                made => made.map(|()| true).map_err(error)?,
            };
            if let Some(parent) = dir.parent() {
                self.sync_dir(parent).map_err(|e| {
                    // Another try would take it for one that has a durable name.
                    let _ = self.fs.remove_dir(dir);
                    error(e)
                })?;
            }
        }
        Ok(made_last)
    }

    /// Makes the wallet's file in `dir`; its name is durable.
    fn make_wallet(
        &self,
        dir: &Path,
        write: impl FnOnce(&Path) -> Result<(), FileError>,
    ) -> Result<(), FileError> {
        let file = data_file(dir);
        self.make(&unfinished(&file), &file, write)?;
        self.sync_dir(dir).map_err(|e| {
            let _ = self.fs.remove(&file);
            FileError::io("sync", dir, &e)
        })
    }

    /// Makes `file` whole or not at all: `write` fills an empty one that is called `new`.
    fn make(
        &self,
        new: &Path,
        file: &Path,
        write: impl FnOnce(&Path) -> Result<(), FileError>,
    ) -> Result<(), FileError> {
        self.fs.create(new).map_err(|e| FileError::io("create", new, &e))?;
        write(new).and_then(|()| self.publish(new, file)).inspect_err(|_| {
            let _ = self.fs.remove(new);
        })
    }

    fn build(
        &self,
        new: &Path,
        fill: impl FnOnce(&Transaction<'_>) -> rusqlite::Result<()>,
    ) -> Result<(), FileError> {
        self.fill(new, |conn| {
            let tx = conn.transaction()?;
            tx.pragma_update(None, "application_id", i32::from_be_bytes(self.ids.ours))?;
            apply(&tx, self.tables, &BTreeMap::new())?;
            fill(&tx)?;
            tx.commit()
        })
    }

    /// Fills the empty file `new`. Nobody reads it before it is synced, so it needs no journal on
    /// disk.
    fn fill(
        &self,
        new: &Path,
        fill: impl FnOnce(&mut Connection) -> rusqlite::Result<()>,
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
        fill(&mut conn).map_err(sql)?;
        conn.close().map_err(|(_, e)| sql(e))
    }

    /// Syncs the finished file and gives it its name.
    fn publish(&self, new: &Path, file: &Path) -> Result<(), FileError> {
        if !self.unsafe_sync {
            self.fs.sync_file(new).map_err(|e| FileError::io("sync", new, &e))?;
        }
        // A journal without its database would be played back into the new one.
        self.remove_any(&beside(file, "-journal"))?;
        self.fs.rename(new, file).map_err(|e| FileError::io("rename", new, &e))
    }

    fn remove_any(&self, path: &Path) -> Result<(), FileError> {
        match self.fs.remove(path) {
            Err(e) if !is_missing(&e) => Err(FileError::io("remove", path, &e)),
            _ => Ok(()),
        }
    }

    fn sync_dir(&self, dir: &Path) -> io::Result<()> {
        if self.unsafe_sync {
            return Ok(());
        }
        self.fs.sync_dir(dir)
    }

    /// Removes a wallet that a crash left unfinished (WL2 design §17.3).
    fn recover(&self, dir: &Path) -> Result<(), FileError> {
        let new = unfinished(&data_file(dir));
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

    /// Whether the wallet in `dir` can be made from the file `backup`.
    // Core: wallet/wallet.cpp:520-541
    pub fn check_restore(&self, backup: &Path, dir: &Path) -> Result<(), FileError> {
        let exists = |path: &Path| match fs::metadata(path) {
            Ok(_) => Ok(true),
            Err(e) if is_missing(&e) => Ok(false),
            Err(e) => Err(FileError::filesystem("status", &e, path).unexpected()),
        };
        if !exists(backup)? {
            return Err(FileError::new(Status::NoBackup, "Backup file does not exist"));
        }
        let source = fs::canonicalize(backup);
        if is_reserved(&source.map_err(|e| FileError::io("read", backup, &e))?) {
            let text = "The name of the backup file is reserved. Copy it to another one first.";
            return Err(FileError::new(Status::NoBackup, text));
        }
        let taken = |path: &Path, how| {
            let path = path.display();
            let text = format!("Failed to restore wallet. Database file exists {how}'{path}'.");
            Err(FileError::new(Status::Exists, text))
        };
        if exists(dir)? && !dir.is_dir() {
            return taken(dir, "");
        }
        if exists(&data_file(dir))? {
            return taken(&data_file(dir), "in ");
        }
        Ok(())
    }

    /// Makes the wallet in `dir` of the file `backup`. Core copies what is no wallet too, and
    /// removes the copy when it does not load.
    // Core: wallet/wallet.cpp:541-553
    pub fn restore(&self, backup: &Path, dir: &Path) -> Result<Restored, FileError> {
        let file = data_file(dir);
        let copied = |done: io::Result<()>| {
            done.map_err(|e| FileError::copy(&e, backup, &file).unexpected())
        };
        copied(unless_open(backup, || match backup.is_file() {
            true => File::open(backup).map(drop),
            false => Err(io::Error::other("Operation not supported")),
        }))?;
        let format = self.format(backup).map_err(|e| FileError::io("read", backup, &e))?;
        FileError::recognized(dir, format)?;
        let made_dir = self.create_dirs(dir).map_err(FileError::unexpected)?;
        // When somebody else has it, the directory is theirs now.
        let lock = DirLock::take(dir)?;
        let write = |new: &Path| copied(unless_open(backup, || self.fs.copy(backup, new)));
        self.recover(dir)
            .and_then(|()| self.check_restore(backup, dir))
            .and_then(|()| self.make_wallet(dir, write).map_err(FileError::unexpected))
            .inspect_err(|_| self.remove_made(dir, made_dir))?;
        Ok(Restored {
            lock,
            file: file_id(&file),
            made_dir,
        })
    }

    /// Removes the wallet that [`restore`](Self::restore) made and that did not load.
    pub fn discard(&self, dir: &Path, made: Option<FileId>, made_dir: bool) {
        // Another process that has it by now has found a wallet.
        let Ok(_lock) = DirLock::take(dir) else {
            return;
        };
        let file = data_file(dir);
        // A backup may have replaced it.
        if file_id(&file) == made {
            let _ = self.fs.remove(&file).and_then(|()| self.sync_dir(dir));
            self.remove_made(dir, made_dir);
        }
    }

    /// The directory stays when something is in it.
    fn remove_made(&self, dir: &Path, made_dir: bool) {
        if made_dir {
            let _ = self.fs.remove_dir(dir);
        }
    }

    /// Brings the tables of `db` up to date.
    pub fn migrate(&self, db: &mut Db) -> Result<(), MigrateError> {
        migrate(&mut db.conn, self.tables)
    }
}

fn file_id(file: &Path) -> Option<FileId> {
    fs::metadata(file).ok().and_then(|meta| file::file_id(&meta))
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
