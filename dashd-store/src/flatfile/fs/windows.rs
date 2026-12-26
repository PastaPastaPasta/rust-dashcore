//! The calls of Windows, where Core's own differ from a Unix's.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::{FileExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};

use windows_sys::Win32::Foundation::{
    ERROR_DISK_FULL, ERROR_DISK_QUOTA_EXCEEDED, ERROR_HANDLE_DISK_FULL, ERROR_INVALID_FUNCTION,
    ERROR_INVALID_PARAMETER, ERROR_NOT_SUPPORTED, ERROR_SUCCESS, LocalFree,
};
use windows_sys::Win32::Security::Authorization::{
    GetSecurityInfo, SE_FILE_OBJECT, SetSecurityInfo,
};
use windows_sys::Win32::Security::{
    ACE_HEADER, ACL, DACL_SECURITY_INFORMATION, GetAce, GetSecurityDescriptorControl,
    INHERITED_ACE, PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, SE_DACL_PROTECTED,
    UNPROTECTED_DACL_SECURITY_INFORMATION,
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_ID_INFO, FileIdInfo, GetDiskFreeSpaceExW,
    GetFileInformationByHandle, GetFileInformationByHandleEx, READ_CONTROL, WRITE_DAC,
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
        if !is_unknown(&error) {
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

/// Whether the drive's file system does not know what it was asked for.
fn is_unknown(error: &io::Error) -> bool {
    let unknown = [ERROR_INVALID_PARAMETER, ERROR_INVALID_FUNCTION, ERROR_NOT_SUPPORTED];
    error.raw_os_error().is_some_and(|code| unknown.contains(&(code as u32)))
}

/// The access list of a file.
struct AccessList {
    /// Within `descriptor`. Null for a file that everybody may use, as on a drive without lists.
    list: *mut ACL,
    descriptor: PSECURITY_DESCRIPTOR,
}

impl Drop for AccessList {
    fn drop(&mut self) {
        // SAFETY: `GetSecurityInfo` allocated it, and nothing else frees it.
        unsafe { LocalFree(self.descriptor) };
    }
}

impl AccessList {
    fn of(file: &File) -> io::Result<AccessList> {
        let (mut list, mut descriptor) = (std::ptr::null_mut(), std::ptr::null_mut());
        // SAFETY: `file` is an open handle for the call, the two out-pointers are valid, and the
        // others may be null.
        let error = unsafe {
            GetSecurityInfo(
                file.as_raw_handle(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut list,
                std::ptr::null_mut(),
                &mut descriptor,
            )
        };
        match error {
            ERROR_SUCCESS => Ok(AccessList {
                list,
                descriptor,
            }),
            _ => Err(io::Error::from_raw_os_error(error as i32)),
        }
    }

    /// Whether it takes nothing from the directory's.
    fn is_protected(&self) -> io::Result<bool> {
        let (mut control, mut revision) = (0, 0);
        // SAFETY: the descriptor is valid until the drop, and so are both out-pointers.
        let done =
            unsafe { GetSecurityDescriptorControl(self.descriptor, &mut control, &mut revision) };
        match done {
            0 => Err(io::Error::last_os_error()),
            _ => Ok(control & SE_DACL_PROTECTED != 0),
        }
    }

    /// Whether it has an entry that is not the directory's.
    fn has_own_entry(&self) -> io::Result<bool> {
        // SAFETY: the list is not null and valid until the drop.
        let count = unsafe { (*self.list).AceCount };
        for n in 0..count.into() {
            let mut entry = std::ptr::null_mut();
            // SAFETY: as above, and `entry` is a valid out-pointer.
            if unsafe { GetAce(self.list, n, &mut entry) } == 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: each entry of a list starts with this header.
            let flags = unsafe { (*entry.cast::<ACE_HEADER>()).AceFlags };
            if u32::from(flags) & INHERITED_ACE == 0 {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

/// Gives the file `to` the access list that somebody has set for the file `from`, which `to` is
/// going to replace. One that `from` has of its directory alone is not taken: `to` has its own.
pub fn keep_access(from: &Path, to: &Path) -> io::Result<()> {
    let open = |path, rights| OpenOptions::new().access_mode(rights).open(path);
    let was = match AccessList::of(&open(from, READ_CONTROL)?) {
        Err(e) if is_unknown(&e) => return Ok(()),
        was => was?,
    };
    if was.list.is_null() {
        return Ok(());
    }
    let protected = was.is_protected()?;
    if !protected && !was.has_own_entry()? {
        return Ok(());
    }
    let inherits = match protected {
        true => PROTECTED_DACL_SECURITY_INFORMATION,
        false => UNPROTECTED_DACL_SECURITY_INFORMATION,
    };
    let to = open(to, READ_CONTROL | WRITE_DAC)?;
    // SAFETY: `to` is an open handle for the call, the list is valid until `was` drops, and the
    // others may be null.
    let error = unsafe {
        SetSecurityInfo(
            to.as_raw_handle(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | inherits,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            was.list,
            std::ptr::null(),
        )
    };
    match error {
        ERROR_SUCCESS => Ok(()),
        _ => Err(io::Error::from_raw_os_error(error as i32)),
    }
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
