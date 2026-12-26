use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Read as _, Write as _};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt as _;
#[cfg(windows)]
use std::os::windows::fs::OpenOptionsExt as _;
use std::path::Path;

#[cfg(not(windows))]
use super::file::file_id;

/// What the wallet does to its files without SQLite. The crash tests record it in SQLite's log.
pub(crate) trait WalletFs: Send + Sync {
    /// Makes an empty file that only its owner may read. Fails when there is one.
    fn create(&self, path: &Path) -> io::Result<()>;
    /// Gives the file `to` what `from` has.
    fn copy(&self, from: &Path, to: &Path) -> io::Result<()>;
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()>;
    fn remove(&self, path: &Path) -> io::Result<()>;
    fn create_dir(&self, path: &Path) -> io::Result<()>;
    /// Removes an empty directory.
    fn remove_dir(&self, path: &Path) -> io::Result<()>;
    /// Writes zeros over the whole of a file. Fails for what is not a regular one, also a link.
    fn overwrite_zero(&self, path: &Path) -> io::Result<()>;
    fn sync_file(&self, path: &Path) -> io::Result<()>;
    fn sync_dir(&self, path: &Path) -> io::Result<()>;
}

#[cfg(windows)]
const FILE_SHARE_READ: u32 = 1;
#[cfg(windows)]
const FILE_SHARE_WRITE: u32 = 2;
/// The rights to add a file to a directory, and a directory.
#[cfg(windows)]
const FILE_ADD_FILE: u32 = 2;
#[cfg(windows)]
const FILE_ADD_SUBDIRECTORY: u32 = 4;
#[cfg(windows)]
pub(super) const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
/// Opens a link itself.
#[cfg(windows)]
const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;

/// Locks the file `path`, and makes it first when there is none. A lock on a file that was removed
/// meanwhile is not given, so whoever removes a wallet's directory may remove the file first. A link
/// is not followed: it could have a file made anywhere.
pub(super) fn lock_file(path: &Path) -> Result<File, TryLockError> {
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(false);
    #[cfg(unix)]
    options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    // Without FILE_SHARE_DELETE nobody removes or renames the file while it is open.
    #[cfg(windows)]
    options
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    let file = options.open(path).map_err(TryLockError::Error)?;
    file.try_lock()?;
    #[cfg(windows)]
    {
        Ok(file)
    }
    #[cfg(not(windows))]
    {
        match (fs::metadata(path), file.metadata()) {
            (Ok(there), Ok(locked)) if file_id(path, &there) == file_id(path, &locked) => Ok(file),
            _ => Err(TryLockError::WouldBlock),
        }
    }
}

pub(crate) struct OsFs;

impl WalletFs for OsFs {
    fn create(&self, path: &Path) -> io::Result<()> {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        options.open(path).map(drop)
    }

    fn copy(&self, from: &Path, to: &Path) -> io::Result<()> {
        let mut to = OpenOptions::new().write(true).truncate(true).open(to)?;
        io::copy(&mut File::open(from)?, &mut to).map(drop)
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        fs::rename(from, to)
    }

    fn remove(&self, path: &Path) -> io::Result<()> {
        fs::remove_file(path)
    }

    fn create_dir(&self, path: &Path) -> io::Result<()> {
        fs::create_dir(path)
    }

    fn remove_dir(&self, path: &Path) -> io::Result<()> {
        fs::remove_dir(path)
    }

    fn overwrite_zero(&self, path: &Path) -> io::Result<()> {
        let mut file = open_regular(path)?;
        let len = file.metadata()?.len();
        io::copy(&mut io::repeat(0).take(len), &mut file)?;
        file.flush()
    }

    fn sync_file(&self, path: &Path) -> io::Result<()> {
        open_regular(path)?.sync_all()
    }

    fn sync_dir(&self, path: &Path) -> io::Result<()> {
        #[cfg(not(windows))]
        {
            File::open(path)?.sync_all()
        }
        // An old wallet's secret keys are wiped once the names of the new one are on the disk.
        #[cfg(windows)]
        {
            // A directory opens with this flag alone, and is flushed only through a handle that may
            // add to it. A user may have one of the rights: in C:\ it is the second.
            let open = |right| {
                let mut options = OpenOptions::new();
                options.access_mode(right).custom_flags(FILE_FLAG_BACKUP_SEMANTICS).open(path)
            };
            let dir = match open(FILE_ADD_FILE) {
                Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                    open(FILE_ADD_SUBDIRECTORY)
                }
                dir => dir,
            };
            dir?.sync_all()
        }
    }
}

/// Somebody else may have put anything under the name: a link is not followed, and a FIFO does not
/// block.
fn open_regular(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true);
    #[cfg(unix)]
    options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    #[cfg(windows)]
    options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::symlink;

    #[test]
    fn a_directory_flushes() {
        let dir = tempfile::tempdir().expect("a directory under TMPDIR");
        fs::write(dir.path().join("file"), "content").expect("writes");
        OsFs.sync_dir(dir.path()).expect("flushes");
        OsFs.sync_dir(&dir.path().join("none")).expect_err("there is none");
    }

    #[test]
    fn a_lock_makes_no_file_elsewhere() {
        let dir = tempfile::tempdir().expect("a directory under TMPDIR");
        let [file, link] = ["file", "link"].map(|name| dir.path().join(name));
        symlink(&file, &link).expect("links");
        let lock = lock_file(&link);
        // Windows locks the link itself.
        assert_eq!(lock.is_err(), cfg!(unix));
        assert!(!file.exists());
        drop(lock_file(&file).expect("locks"));
        assert!(file.exists());
    }

    #[test]
    fn zeros_go_over_regular_files_only() {
        let dir = tempfile::tempdir().expect("a directory under TMPDIR");
        let [file, link] = ["file", "link"].map(|name| dir.path().join(name));
        fs::write(&file, "content").expect("writes");
        symlink(&file, &link).expect("links");
        let mut others = vec![link];
        #[cfg(unix)]
        let _reader = {
            let fifo = dir.path().join("fifo");
            let made = std::process::Command::new("mkfifo").arg(&fifo).status().expect("runs");
            assert!(made.success());
            // A FIFO that somebody reads opens at once.
            let reader = OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(&fifo);
            others.push(fifo);
            reader
        };
        #[cfg(windows)]
        others.push(dir.path().to_owned());
        for name in &others {
            OsFs.overwrite_zero(name).expect_err("is no regular file");
            OsFs.sync_file(name).expect_err("is no regular file");
        }
        assert_eq!(fs::read(&file).expect("reads"), b"content");
        OsFs.overwrite_zero(&file).expect("writes");
        assert_eq!(fs::read(&file).expect("reads"), [0; 7]);
    }
}
