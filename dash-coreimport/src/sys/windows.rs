//! The calls of Windows.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use windows_sys::Win32::Foundation::{
    ERROR_INVALID_FUNCTION, ERROR_NOT_SAME_DEVICE, ERROR_NOT_SUPPORTED,
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    GetFileInformationByHandle,
};

use crate::datadir_import::FileMetadata;

/// What a file system without reflinks says.
pub(crate) const NO_REFLINK: i32 = ERROR_NOT_SUPPORTED as i32;

/// The reflink errors that fall back to a hardlink or copy (§2.2); any other
/// error stops P1.
pub(crate) const REFLINK_FALLBACK: [i32; 3] =
    [NO_REFLINK, ERROR_NOT_SAME_DEVICE as i32, ERROR_INVALID_FUNCTION as i32];

/// UTF-8, but for a path that is not Unicode, which [`path_from_bytes`] does not take back.
pub(crate) fn path_bytes(path: &Path) -> &[u8] {
    path.as_os_str().as_encoded_bytes()
}

/// The path that [`path_bytes`] gave `bytes` of.
pub(crate) fn path_from_bytes(bytes: &[u8]) -> Option<PathBuf> {
    std::str::from_utf8(bytes).ok().map(PathBuf::from)
}

/// `options` for a file that may be a symlink, which is opened itself, not followed. The caller
/// checks what it opened.
pub(crate) fn no_follow_or_wait(options: &mut OpenOptions) -> &mut OpenOptions {
    options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
}

/// Opens `path`, but not a symlink.
pub(crate) fn open_no_follow(options: &mut OpenOptions, path: &Path) -> io::Result<File> {
    let file = no_follow_or_wait(options).open(path)?;
    if file.metadata()?.file_type().is_symlink() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "a symbolic link"));
    }
    Ok(file)
}

/// `FlushFileBuffers` asks for a handle that may write.
pub(crate) fn sync_file(path: &Path, _: fn(&Path) -> io::Result<File>) -> io::Result<()> {
    open_no_follow(OpenOptions::new().write(true), path)?.sync_data()
}

/// Windows has no way to flush a directory.
pub(crate) fn sync_dir(_: &Path) -> io::Result<()> {
    Ok(())
}

/// Of a symlink itself, not of what it leads to.
pub(crate) fn metadata(path: &Path) -> io::Result<FileMetadata> {
    let file = OpenOptions::new()
        .access_mode(0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `file` is an open handle for the call, and `info` a valid out-pointer.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let m = file.metadata()?;
    let modified = m.modified()?.duration_since(UNIX_EPOCH).map_or(0, |time| time.as_nanos());
    Ok(FileMetadata {
        len: m.len(),
        modified,
        dev: info.dwVolumeSerialNumber.into(),
        ino: u64::from(info.nFileIndexHigh) << 32 | u64::from(info.nFileIndexLow),
        nlink: info.nNumberOfLinks.into(),
        is_dir: m.is_dir(),
        is_symlink: m.file_type().is_symlink(),
    })
}
