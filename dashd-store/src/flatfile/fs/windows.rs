//! The calls of Windows, where Core's own differ from a Unix's.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::{FileExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};

use windows_sys::Win32::Foundation::{
    ERROR_DISK_FULL, ERROR_DISK_QUOTA_EXCEEDED, ERROR_HANDLE_DISK_FULL, ERROR_INVALID_FUNCTION,
    ERROR_INVALID_PARAMETER, ERROR_NOT_SUPPORTED,
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_ID_INFO, FileIdInfo, GetDiskFreeSpaceExW,
    GetFileInformationByHandle, GetFileInformationByHandleEx,
};

/// The path `path` leads to, as Core writes it: Windows puts `\\?\` before it, which Core's does
/// not have. It stays on a path that would lead elsewhere without it.
pub fn canonicalize(path: &Path) -> io::Result<PathBuf> {
    let real = fs::canonicalize(path)?;
    let plain = real.to_str().and_then(|text| {
        let on_a_server = text.strip_prefix(r"\\?\UNC\").map(|rest| format!(r"\\{rest}"));
        on_a_server.or_else(|| text.strip_prefix(r"\\?\").map(str::to_owned))
    });
    Ok(match plain {
        Some(plain) if fs::canonicalize(&plain).is_ok_and(|again| again == real) => plain.into(),
        _ => real,
    })
}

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

fn information(file: &File) -> io::Result<BY_HANDLE_FILE_INFORMATION> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `file` is an open handle for the call, and `info` a valid out-pointer.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(info)
}

pub fn link_count(file: &File) -> io::Result<u64> {
    Ok(information(file)?.nNumberOfLinks.into())
}

/// What `file` is on its system: the volume and the number there. A file system without numbers
/// is refused, as two files would seem to be one.
pub fn file_id(file: &File) -> io::Result<(u64, u128)> {
    let mut id = FILE_ID_INFO::default();
    // SAFETY: `file` is an open handle for the call, and `id` a valid out-pointer of that size.
    let done = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileIdInfo,
            (&raw mut id).cast(),
            size_of::<FILE_ID_INFO>() as u32,
        )
    };
    let (volume, number) = if done != 0 {
        (id.VolumeSerialNumber, u128::from_le_bytes(id.FileId.Identifier))
    } else {
        let error = io::Error::last_os_error();
        let unknown = [ERROR_INVALID_PARAMETER, ERROR_INVALID_FUNCTION, ERROR_NOT_SUPPORTED];
        if !error.raw_os_error().is_some_and(|code| unknown.contains(&(code as u32))) {
            return Err(error);
        }
        // FAT has only this one.
        let info = information(file)?;
        let number = u128::from(info.nFileIndexHigh) << 32 | u128::from(info.nFileIndexLow);
        (info.dwVolumeSerialNumber.into(), number)
    };
    if number == 0 {
        let text = "the file system does not number its files";
        return Err(io::Error::new(io::ErrorKind::Unsupported, text));
    }
    Ok((volume, number))
}

/// Opened without any access, which a file that others write or have locked allows too.
pub(crate) fn path_link_count(path: &Path) -> io::Result<u64> {
    link_count(&OpenOptions::new().access_mode(0).open(path)?)
}

/// Whether `code` says that the disk or the user's share of it is full.
pub(crate) fn is_no_space(code: i32) -> bool {
    matches!(code as u32, ERROR_DISK_FULL | ERROR_HANDLE_DISK_FULL | ERROR_DISK_QUOTA_EXCEEDED)
}

/// Error codes for tests.
#[cfg(test)]
pub(crate) const EIO: i32 = windows_sys::Win32::Foundation::ERROR_WRITE_FAULT as i32;
#[cfg(test)]
pub(crate) const ENOENT: i32 = windows_sys::Win32::Foundation::ERROR_FILE_NOT_FOUND as i32;
#[cfg(test)]
pub(crate) const ENOSPC: i32 = ERROR_DISK_FULL as i32;

/// `FlushFileBuffers` refuses a handle that may not write.
pub(crate) const SYNC_WRITES: bool = true;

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
