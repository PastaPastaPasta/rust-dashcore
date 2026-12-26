//! Opening a wallet so that Core cannot open it meanwhile.
//!
//! Of a descriptor wallet, Core has SQLite's lock on the file while it has the wallet open.
//!
//! Of Berkeley DB wallets, Core has a lock on the `.walletlock` in their directory from before it
//! opens the first wallet there until it has closed the last one. A shared lock on it fails while
//! Core has it, and keeps Core from starting. A directory without the file has none open. A lock file
//! that has another name too is only asked for Core's lock.
//!
//! Core may have opened a link to the wallet, or what the link leads to, so each directory on the
//! way is locked. A hard link does not show; nor does Core see one.
// Core: wallet/bdb.cpp:139 BerkeleyEnvironment::Open, util/fs_helpers.cpp LockDirectory

use std::fs::File;
use std::path::Path;
use std::sync::{Mutex, MutexGuard, PoisonError};

use super::{WalletError, io_error};
use crate::netstate::open_regular_file;

const LOCK: &str = ".walletlock";

/// An open wallet, and the locks that hold as long as it lives.
pub(super) struct Locked {
    pub file: File,
    _locks: Vec<File>,
    /// A process loses its locks on a file when it closes any descriptor of it, so one wallet is
    /// read at a time.
    _alone: MutexGuard<'static, ()>,
}

impl Locked {
    pub fn open(wallet: &Path) -> Result<Self, WalletError> {
        let alone = alone();
        let mut locks = Vec::new();
        Ok(Self {
            file: open(wallet, &mut locks)?,
            _locks: locks,
            _alone: alone,
        })
    }
}

fn alone() -> MutexGuard<'static, ()> {
    static READING: Mutex<()> = Mutex::new(());
    READING.lock().unwrap_or_else(PoisonError::into_inner)
}

/// An open SQLite file with a shared lock on all of it, the bytes that SQLite locks included. Like
/// SQLite's own, the lock ends with the file.
pub(super) struct Shared {
    pub file: File,
    _alone: MutexGuard<'static, ()>,
}

impl Shared {
    pub fn open(path: &Path) -> Result<Self, WalletError> {
        let alone = alone();
        let file = open_regular_file(path)?;
        if !lock_shared(&file).map_err(|source| io_error(path, source))? {
            return Err(WalletError::InUse);
        }
        Ok(Self {
            file,
            _alone: alone,
        })
    }
}

/// Core's kind of lock, which the one of `File` does not see. False if another process has one that
/// excludes it.
#[cfg(unix)]
fn lock_shared(file: &File) -> std::io::Result<bool> {
    use rustix::fs::{FlockOperation, fcntl_lock};
    use rustix::io::Errno;
    match fcntl_lock(file, FlockOperation::NonBlockingLockShared) {
        Err(Errno::AGAIN | Errno::ACCESS) => Ok(false),
        locked => Ok(locked.map(|()| true)?),
    }
}

#[cfg(windows)]
fn lock_shared(file: &File) -> std::io::Result<bool> {
    match file.try_lock_shared() {
        Err(std::fs::TryLockError::WouldBlock) => Ok(false),
        Err(std::fs::TryLockError::Error(error)) => Err(error),
        Ok(()) => Ok(true),
    }
}

/// `path`'s directory, and its last part.
fn split(path: &Path) -> Option<(&Path, &std::ffi::OsStr)> {
    let dir = path.parent().filter(|dir| !dir.as_os_str().is_empty());
    Some((dir.unwrap_or(Path::new(".")), path.file_name()?))
}

/// Keeps `lock`, or tells why it is not there.
fn keep(
    lock: std::io::Result<Option<File>>,
    dir: &Path,
    locks: &mut Vec<File>,
) -> Result<(), WalletError> {
    match lock {
        Ok(Some(lock)) => locks.push(lock),
        Ok(None) => return Err(WalletError::DirectoryInUse(dir.to_path_buf())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(source) => {
            return Err(WalletError::DirectoryLock {
                dir: dir.to_path_buf(),
                source,
            });
        }
    }
    Ok(())
}

/// Opens the file at the end of `path`'s links. The lock and what is beside it, link or file, are
/// found by the same descriptor of their directory, so they belong together whatever happens to
/// the paths.
#[cfg(unix)]
fn open(path: &Path, locks: &mut Vec<File>) -> Result<File, WalletError> {
    use std::io::{Error, ErrorKind};
    use std::mem::ManuallyDrop;
    use std::os::fd::{AsFd, BorrowedFd};
    use std::os::unix::ffi::OsStringExt as _;

    use rustix::fs::{AtFlags, Mode, OFlags, openat, readlinkat, statat};
    use rustix::io::Errno;
    use rustix::process::{Flock, FlockType, fcntl_getlk};

    /// As many as Linux follows.
    const MAX_LINKS: usize = 40;
    // To open a file in a directory takes no right to list it.
    #[cfg(target_os = "linux")]
    const DIRECTORY: OFlags = OFlags::PATH.union(OFlags::DIRECTORY);
    #[cfg(not(target_os = "linux"))]
    const DIRECTORY: OFlags = OFlags::DIRECTORY;

    // A FIFO or a device in the file's place neither blocks nor is read.
    let open = |dir: BorrowedFd, name: &std::ffi::OsStr, more| -> std::io::Result<File> {
        let flags = OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC | more;
        let file = File::from(openat(dir, name, flags, Mode::empty())?);
        if !file.metadata()?.is_file() {
            return Err(Error::new(ErrorKind::InvalidInput, "not a regular file"));
        }
        Ok(file)
    };
    let mut path = path.to_path_buf();
    for _ in 0..=MAX_LINKS {
        let failed = |source| io_error(&path, source);
        let (dir, name) = split(&path).ok_or_else(|| failed(ErrorKind::InvalidInput.into()))?;
        let folder = rustix::fs::open(dir, DIRECTORY | OFlags::CLOEXEC, Mode::empty())
            .map_err(|e| failed(e.into()))?;
        let find = || {
            let names = statat(&folder, LOCK, AtFlags::SYMLINK_NOFOLLOW)?.st_nlink;
            Ok((names > 1, open(folder.as_fd(), LOCK.as_ref(), OFlags::NOFOLLOW)?))
        };
        let lock = match find() {
            // It can be a file that this process has locked, under another name. A lock here would
            // take the place of that one, and closing the file would end it. So this only asks if
            // another process has a lock, and the file stays open.
            Ok((true, lock)) => {
                let lock = ManuallyDrop::new(lock);
                let taken = fcntl_getlk(&*lock, &Flock::from(FlockType::ReadLock));
                taken.map(|taken| taken.map(|_| None)).map_err(Error::from).transpose()
            }
            lock => Some(lock.and_then(|(_, lock)| Ok(lock_shared(&lock)?.then_some(lock)))),
        };
        if let Some(lock) = lock {
            keep(lock, dir, locks)?;
        }
        match open(folder.as_fd(), name, OFlags::NOFOLLOW) {
            Err(error) if error.raw_os_error() == Some(Errno::LOOP.raw_os_error()) => {}
            file => return file.map_err(failed),
        }
        let next = readlinkat(&folder, name, Vec::new()).map_err(|e| failed(e.into()))?;
        let next = std::ffi::OsString::from_vec(next.into_bytes());
        path = dir.join(next);
    }
    Err(io_error(&path, Errno::LOOP.into()))
}

/// Opens the file at the end of `path`'s links, one link at a time. A directory is found by its
/// path each time, so in the end the file has to be the one that `path` leads to.
#[cfg(windows)]
fn open(path: &Path, locks: &mut Vec<File>) -> Result<File, WalletError> {
    use std::io::{Error, ErrorKind};

    use crate::sys;

    /// As many as Windows follows.
    const MAX_LINKS: usize = 63;

    let whole = path;
    let mut path = path.to_path_buf();
    for _ in 0..=MAX_LINKS {
        let failed = |source| io_error(&path, source);
        let (dir, _) = split(&path).ok_or_else(|| failed(ErrorKind::InvalidInput.into()))?;
        let lock = File::open(dir.join(LOCK));
        let lock = lock.and_then(|lock| Ok(lock_shared(&lock)?.then_some(lock)));
        keep(lock, dir, locks)?;
        let file = sys::no_follow_or_wait(File::options().read(true)).open(&path);
        let file = file.map_err(failed)?;
        let kind = file.metadata().map_err(failed)?.file_type();
        if kind.is_symlink() {
            let next = std::fs::read_link(&path).map_err(failed)?;
            path = dir.join(next);
            continue;
        }
        if !kind.is_file() {
            return Err(failed(Error::new(ErrorKind::InvalidInput, "not a regular file")));
        }
        let end = File::open(whole).and_then(|end| sys::same_file(&file, &end));
        return match end.map_err(|e| io_error(whole, e))? {
            true => Ok(file),
            false => Err(io_error(whole, Error::other("the link changed while it was read"))),
        };
    }
    Err(io_error(&path, Error::new(ErrorKind::InvalidInput, "too many symbolic links")))
}
