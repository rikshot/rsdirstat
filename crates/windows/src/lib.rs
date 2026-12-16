//! The Windows scanner. On any other OS this crate is empty, so the workspace builds everywhere and
//! each OS's build of `rsdirstat` picks its own scanner.
#![cfg(windows)]

use std::ffi::OsStr;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, HandleOrInvalid, OwnedHandle};

use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::Storage::FileSystem::{
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_DESCRIPTOR, FILE_ID_DESCRIPTOR_0,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FileIdType, OpenFileById,
};
use windows_sys::Win32::System::Diagnostics::Debug::{GetErrorMode, SEM_FAILCRITICALERRORS, SetErrorMode};

mod entry;
mod mft;
mod ntfs;
pub mod reveal;
pub mod scan;
pub mod volumes;

/// Have Windows fail the calls that would open its "There is no disk in the drive" box (an empty
/// card-reader slot, a drive pulled mid-scan) back to their callers instead, for the whole process:
/// the box holds the call until someone answers it. Microsoft advises every application to, at
/// startup: before the command line's path, the volume list or a scan touches a drive.
pub fn fail_critical_errors() {
    // SAFETY: both calls take and return plain flags, and change nothing but this process's error
    // mode.
    unsafe { SetErrorMode(GetErrorMode() | SEM_FAILCRITICALERRORS) };
}

/// `s` as a NUL-terminated UTF-16 string, for the Windows API.
fn wide(s: impl AsRef<OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain(std::iter::once(0)).collect()
}

/// A fixed-size, NUL-terminated UTF-16 buffer up to its first NUL.
fn from_wide(buf: &[u16]) -> String {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len])
}

/// What `CreateFileW` or `OpenFileById` returned, as the handle that is now ours to close, or as the
/// error the call failed with, which it leaves for `GetLastError`. Both fail with
/// `INVALID_HANDLE_VALUE`, not the null handle other calls fail with, which `HandleOrInvalid` is
/// for.
///
/// # Safety
///
/// `handle` must be what one of those two calls has just returned on this thread: either a new
/// handle that nothing else owns or will close, or `INVALID_HANDLE_VALUE`.
unsafe fn owned_handle(handle: HANDLE) -> io::Result<OwnedHandle> {
    // SAFETY: the caller promises `handle` is a new handle that only we own, or INVALID_HANDLE_VALUE,
    // which is all `HandleOrInvalid` asks.
    let handle = unsafe { HandleOrInvalid::from_raw_handle(handle) };
    // Telling the two apart calls nothing that could overwrite the thread's last error first.
    OwnedHandle::try_from(handle).map_err(|_| io::Error::last_os_error())
}

/// Open the file whose 64-bit id on `volume`'s volume is `file_id`, for `access`: by that id, which
/// any open handle on a volume can open a file of it by, rather than by its path. So it opens files
/// whose names Windows can't parse (Linux's NTFS drivers allow `:` in a name, which a path takes for
/// a stream), and at any depth, past the 32,767 characters a path stops at. As itself even if it is
/// a reparse point: a link isn't followed elsewhere, and a cloud file is opened as what this disk
/// holds of it. Ids identify files only on volumes whose ids are unique (NTFS).
fn open_by_id(volume: &OwnedHandle, file_id: i64, access: u32) -> io::Result<OwnedHandle> {
    let id = FILE_ID_DESCRIPTOR {
        dwSize: size_of::<FILE_ID_DESCRIPTOR>() as u32,
        Type: FileIdType,
        Anonymous: FILE_ID_DESCRIPTOR_0 { FileId: file_id },
    };
    // SAFETY: `volume` is an open handle, borrowed for the call; `id` is a FILE_ID_DESCRIPTOR whose
    // dwSize is its own size and whose type says which member of its union is set; null security
    // attributes are allowed. `owned_handle` gets what OpenFileById returned, straight away.
    unsafe {
        owned_handle(OpenFileById(
            volume.as_raw_handle(),
            &id,
            access,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS,
        ))
    }
}
