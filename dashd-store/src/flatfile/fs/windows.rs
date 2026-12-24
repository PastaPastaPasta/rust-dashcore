//! The calls of Windows, where Core's own differ from a Unix's.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::{FileExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::Path;

use windows_sys::Win32::Foundation::{
    ERROR_DISK_FULL, ERROR_DISK_QUOTA_EXCEEDED, ERROR_HANDLE_DISK_FULL,
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, GetDiskFreeSpaceExW, GetFileInformationByHandle,
};

/// Moves the handle's file pointer, unlike on Unix.
pub fn read_exact_at(file: &File, mut buf: &mut [u8], mut offset: u64) -> io::Result<()> {
    while !buf.is_empty() {
        match file.seek_read(buf, offset) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => {
                buf = &mut buf[n..];
                offset += n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Moves the handle's file pointer, unlike on Unix.
pub(crate) fn write_all_at(file: &File, mut data: &[u8], mut offset: u64) -> io::Result<()> {
    while !data.is_empty() {
        match file.seek_write(data, offset) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => {
                data = &data[n..];
                offset += n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

pub(crate) fn link_count(file: &File) -> io::Result<u64> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `file` is an open handle for the call, and `info` a valid out-pointer.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(info.nNumberOfLinks.into())
}

/// Opened without any access, which a file that others write or have locked allows too.
pub(crate) fn path_link_count(path: &Path) -> io::Result<u64> {
    link_count(&OpenOptions::new().access_mode(0).open(path)?)
}

/// Whether `code` says that the disk or the user's share of it is full.
pub(crate) fn is_no_space(code: i32) -> bool {
    matches!(code as u32, ERROR_DISK_FULL | ERROR_HANDLE_DISK_FULL | ERROR_DISK_QUOTA_EXCEEDED)
}

/// Nothing, as Core: Windows has no way to flush a directory.
// Core: util/fs_helpers.cpp:153-162 DirectoryCommit
pub(crate) fn sync_dir(_: &Path) -> io::Result<()> {
    Ok(())
}

/// What the user may still write, as `std::filesystem::space(dir).available`.
pub fn available_space(dir: &Path) -> io::Result<u64> {
    let mut dir: Vec<u16> = dir.as_os_str().encode_wide().collect();
    if dir.contains(&0) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "a path with a NUL"));
    }
    dir.push(0);
    let mut available = 0;
    // SAFETY: `dir` ends in a NUL, `available` is a valid out-pointer, and the other two may be
    // null.
    let done = unsafe {
        GetDiskFreeSpaceExW(
            dir.as_ptr(),
            &mut available,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if done == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(available)
}

/// Core sets the file's end to `offset + len`. Failures are ignored, as Core ignores them.
// Core: util/fs_helpers.cpp:240-248
pub(crate) fn allocate_file_range(file: &File, offset: u64, len: u64) {
    let _ = file.set_len(offset.saturating_add(len));
}

/// `FlushFileBuffers` fails on any error.
// Core: util/fs_helpers.cpp:128-133 FileCommit
pub(crate) fn einval_is_ok(r: io::Result<()>) -> io::Result<()> {
    r
}
