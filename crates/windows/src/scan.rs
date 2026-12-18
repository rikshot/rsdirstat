use std::cell::OnceCell;
use std::hash::Hasher;
use std::io;
use std::mem::offset_of;
use std::num::NonZeroUsize;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use crate::entry::{Entry, EntryKind, filetime_to_unix, may_be_ea_size, reparse_tag_by_id};
use crate::{ScanPriority, file_id_of, from_wide, mft, ntfs, open_by_id, open_relative, owned_handle, wide};
use anyhow::{Context, Result};
use rsdirstat_core::scan::{
    DirJob, DirSink, Mft, ScanEvent, ScanOptions, Started, cpu_count, node_id, plain_path, run_scan,
};
use windows_sys::Win32::Foundation::{ERROR_NO_MORE_FILES, MAX_PATH};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CreateFileW, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_BOTH_DIR_INFO, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE,
    FILE_SHARE_READ, FILE_SHARE_WRITE, FileIdBothDirectoryInfo, GetFileInformationByHandle,
    GetFileInformationByHandleEx, GetVolumeInformationByHandleW, OPEN_EXISTING, SYNCHRONIZE,
};

/// What the walk opens a folder for: listing it, reading its attributes (which volume it is on),
/// and waiting on it, which synchronous I/O needs. `CreateFileW` asks for the last two whatever it
/// is given; `OpenFileById` needn't.
const DIR_ACCESS: u32 = FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES | SYNCHRONIZE;

/// Open the directory at `path`, a NUL-terminated UTF-16 path: if it is a reparse point, as itself
/// when `as_itself` is set (`FILE_FLAG_OPEN_REPARSE_POINT`), and otherwise what it points to.
fn open_dir(path: &[u16], as_itself: bool) -> io::Result<OwnedHandle> {
    assert_eq!(path.last(), Some(&0), "a NUL-terminated path");
    let flags = if as_itself {
        FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT
    } else {
        FILE_FLAG_BACKUP_SEMANTICS
    };
    // SAFETY: `path` is NUL-terminated UTF-16 (asserted), alive for the call; null security
    // attributes and template file are allowed. `owned_handle` gets what CreateFileW returned,
    // straight away.
    unsafe {
        owned_handle(CreateFileW(
            path.as_ptr(),
            DIR_ACCESS,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            flags,
            std::ptr::null_mut(),
        ))
    }
}

/// Whether the 64-bit file ids that directory listings carry identify the files on `handle`'s
/// volume: only on NTFS, where every file has one, unique on its volume. ReFS ids are 128-bit, and
/// FAT and some network shares have no real ids, so there two different files could share one, and
/// deduplicating hardlinks, or telling folders apart, by them would hide one.
fn has_unique_file_ids(handle: &OwnedHandle) -> bool {
    let mut filesystem = [0u16; MAX_PATH as usize + 1];
    // SAFETY: `handle` is open, borrowed for the call; `filesystem` is valid for writes of the
    // length in u16s passed with it, which the call stays within; the outputs not wanted are null,
    // with a length of 0 for the volume name's, which it allows.
    let ok = unsafe {
        GetVolumeInformationByHandleW(
            handle.as_raw_handle(),
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            filesystem.as_mut_ptr(),
            filesystem.len() as u32,
        )
    };
    ok != 0 && from_wide(&filesystem) == "NTFS"
}

/// `id` as a file id, if it is one: 0 means a file system has no 64-bit ids, and all ones that the
/// file has no unique one (MS-FSCC), and some file systems give one of those to every file.
fn usable_file_id(id: u64) -> Option<u64> {
    (id != 0 && id != u64::MAX).then_some(id)
}

/// A folder's id where its volume's file ids don't tell folders apart: from its path (verbatim
/// UTF-16, without the NUL), which no other folder has. Deterministic, like a file id.
fn path_id(path: &[u16]) -> u64 {
    let mut hasher = std::hash::DefaultHasher::new();
    for &unit in path {
        hasher.write_u16(unit);
    }
    hasher.finish()
}

/// The node id of a folder at `path` on `volume`, with file id `file_id` there: by that id where it
/// identifies the folder, and by its path otherwise (see `has_unique_file_ids`, `usable_file_id`).
/// Without that, every folder of a volume whose file ids are all 0 (sshfs-win, some redirectors)
/// would share one id, and all but the first would be left out as already read.
fn folder_id(volume: u32, file_id: u64, unique_file_ids: bool, path: &[u16]) -> u64 {
    let id = usable_file_id(file_id).filter(|_| unique_file_ids);
    node_id(volume as u64, id.unwrap_or_else(|| path_id(path)))
}

/// The serial number of the volume `handle` is on, and its file id there.
fn get_volume_and_id(handle: &OwnedHandle) -> io::Result<(u32, u64)> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `handle` is open, borrowed for the call, and `info` is valid for writes.
    if unsafe { GetFileInformationByHandle(handle.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let file_id = ((info.nFileIndexHigh as u64) << 32) | (info.nFileIndexLow as u64);
    Ok((info.dwVolumeSerialNumber, file_id))
}

/// The scan root: its canonical path, open, and its volume's serial number and file id.
fn open_root(root: &Path) -> Result<(PathBuf, OwnedHandle, u32, u64)> {
    let path = std::fs::canonicalize(root).with_context(|| format!("can't scan {}", root.display()))?;
    // What the root points to, if it is a link: the user chose it.
    let handle =
        open_dir(&wide(&path), false).with_context(|| format!("can't open {}", plain_path(&path).display()))?;
    let (volume_serial, file_id) =
        get_volume_and_id(&handle).with_context(|| format!("can't identify {}", plain_path(&path).display()))?;
    Ok((path, handle, volume_serial, file_id))
}

/// Scan `root`, stopping promptly once `cancel` is set (the server sets it when it shuts down
/// mid-scan).
pub fn scan(
    root: &Path,
    options: ScanOptions,
    tx: std::sync::mpsc::Sender<ScanEvent>,
    cancel: Arc<AtomicBool>,
) -> Result<()> {
    let _priority = ScanPriority::enter();
    let (path, handle, volume_serial, file_id) = open_root(root)?;
    let unique_file_ids = has_unique_file_ids(&handle);
    let wide_path: Vec<u16> = path.as_os_str().encode_wide().collect();
    let id = folder_id(volume_serial, file_id, unique_file_ids, &wide_path);
    let threads = options.threads.map_or_else(cpu_count, NonZeroUsize::get);
    if options.mft == Mft::Require {
        // Opened before the scan starts: a volume that can't be read fails the scan before anything
        // is sent, as an unopenable root does.
        let volume = mft::Volume::open(&handle)?;
        let scan = Started::new(path, tx);
        return volume.scan(&scan, &handle, file_id, volume_serial, threads, &cancel);
    }
    let scan = Started::new(path, tx);
    if options.mft == Mft::Auto
        && unique_file_ids
        && ntfs::is_volume_root(file_id)
        && let Ok(volume) = mft::Volume::open(&handle)
    {
        match volume.scan(&scan, &handle, file_id, volume_serial, threads, &cancel) {
            Ok(()) => return Ok(()),
            Err(e) => eprintln!(
                "Can't read the MFT for {}, walking it instead: {e:#}",
                plain_path(scan.root()).display()
            ),
        }
    }
    let root = WinDir {
        handle: DirHandle::Open(Arc::new(handle)),
        path: wide_path,
        volume: volume_serial,
        unique_file_ids,
    };
    run_scan(scan, root, id, cancel, threads, move |dir, buffer, sink| {
        WORKER_PRIORITY.with(|priority| {
            priority.get_or_init(ScanPriority::enter);
        });
        read_dir(dir, buffer, sink, volume_serial, options.cross_filesystems)
    })?;
    Ok(())
}

thread_local! {
    /// A walk's worker thread's priority, lowered with the first folder it reads: the workers are
    /// the core's, and end with the walk.
    static WORKER_PRIORITY: OnceCell<ScanPriority> = const { OnceCell::new() };
}

/// A folder of the walk, with what its files are told apart by.
struct WinDir {
    handle: DirHandle,
    /// Its path as Windows has it (verbatim, no NUL): for telling folders apart where file ids
    /// don't, for opening its subfolders where they aren't opened through it, and its last part for
    /// opening it through its parent. Joined from the names listings give, which needn't be valid
    /// UTF-16 (NTFS allows an unpaired surrogate), not from the lossy names the tree shows.
    path: Vec<u16>,
    /// The serial number of its volume. File ids are unique only within a volume.
    volume: u32,
    /// See `has_unique_file_ids`.
    unique_file_ids: bool,
}

/// A folder of the walk, open, or to be opened once a worker takes it.
enum DirHandle {
    /// Open: the scan root, and the folders on a volume whose file ids don't identify its files
    /// (FAT, exFAT, network shares), which are opened by their paths as they are listed, to ask
    /// which volume each is on.
    Open(Arc<OwnedHandle>),
    /// A folder on a volume whose file ids identify its files, listed with `file_id` in the folder
    /// `parent` is open on, to be opened through `parent` once a worker takes it (see
    /// `open_queued`); its name is `path[name_at..]`. Its subfolders share its handle the same way,
    /// so a folder stays open while subfolders of it are queued, as on Unix: one handle for its
    /// 100,000 subfolders, where opening them as they were listed would hold 100,000.
    Queued {
        parent: Arc<OwnedHandle>,
        file_id: i64,
        name_at: usize,
    },
}

/// Open the folder `DirHandle::Queued` queued as `name` with `file_id`, through `parent`, as itself
/// if it has become a reparse point since it was listed: by its name, relative to `parent`, and
/// otherwise by its id. By id where the name can't be passed as one (a `:`, which Linux's NTFS
/// drivers allow in a name, is taken for a stream's), where the folder opened by the name isn't the
/// one listed (renamed, or replaced, since), and where opening by the name fails other than as it
/// would by id: so it is the folder listed, as if opened by id, at the cost of an open by name (see
/// `open_relative`) and a look at its id. A folder deleted since it was listed fails by its name
/// with the ERROR_FILE_NOT_FOUND the scan expects, where by id it fails with whatever NTFS makes of
/// an id no file has.
fn open_queued(parent: &OwnedHandle, file_id: i64, name: &[u16]) -> io::Result<OwnedHandle> {
    if !name.contains(&u16::from(b':')) {
        match open_relative(parent, name, DIR_ACCESS) {
            Ok(handle) if file_id_of(&handle).is_ok_and(|id| id == file_id) => return Ok(handle),
            Ok(_) => {}
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied | io::ErrorKind::NotADirectory
                ) =>
            {
                return Err(error);
            }
            Err(_) => {}
        }
    }
    open_by_id(parent, file_id, DIR_ACCESS)
}

/// The subfolder `entry` lists in `parent` as `name`, ready to be read, with its node id. Where file
/// ids identify the folders, queued with its id, to be opened through `handle`, the handle `parent`
/// is listed through, once a worker takes it: opened through its parent, as itself, it is on
/// `parent`'s volume, and the id its listing gives is its own. Elsewhere, opened now by its path, to
/// ask which volume it is on: `None` if that is another than `root_volume` while `cross_filesystems`
/// is off, and the error if it can't be opened or asked.
fn open_child(
    parent: &WinDir,
    handle: &Arc<OwnedHandle>,
    entry: &Listed,
    name: &[u16],
    root_volume: u32,
    cross_filesystems: bool,
) -> io::Result<Option<(u64, WinDir)>> {
    let separator = u16::from(b'\\');
    let mut path = Vec::with_capacity(parent.path.len() + 1 + name.len() + 1);
    path.extend_from_slice(&parent.path);
    if path.last() != Some(&separator) {
        path.push(separator);
    }
    let name_at = path.len();
    path.extend_from_slice(name);
    if parent.unique_file_ids
        && let Some(file_id) = usable_file_id(entry.file_id as u64)
    {
        let id = folder_id(parent.volume, file_id, true, &path);
        let child = WinDir {
            handle: DirHandle::Queued {
                parent: Arc::clone(handle),
                file_id: entry.file_id,
                name_at,
            },
            path,
            volume: parent.volume,
            unique_file_ids: true,
        };
        return Ok(Some((id, child)));
    }
    // A folder listed as plain is opened as itself, so one that has become a reparse point since
    // isn't followed. One listed as a reparse point that `Entry::kind` doesn't skip (a DFS link, a
    // cloud folder) is opened as Windows presents it, which can be on another volume. So can a
    // folder whose parent has been replaced on the way since it was listed.
    let plain = entry.attributes & FILE_ATTRIBUTE_REPARSE_POINT == 0;
    path.push(0);
    let handle = open_dir(&path, plain)?;
    path.pop();
    let (volume, file_id) = match get_volume_and_id(&handle) {
        Ok(found) => found,
        // With other volumes scanned too, the volume only tells folders apart: one whose volume
        // can't be had is taken to be on its parent's, and its id comes from its path, which no
        // other folder has. Without, the scan can't tell whether it should be read: the error is
        // reported, unless it is one the scan leaves out quietly.
        Err(_) if cross_filesystems => (parent.volume, entry.file_id as u64),
        Err(error) => return Err(error),
    };
    if !cross_filesystems && volume != root_volume {
        return Ok(None);
    }
    let unique_file_ids = if volume == parent.volume {
        parent.unique_file_ids
    } else {
        has_unique_file_ids(&handle)
    };
    let id = folder_id(volume, file_id, unique_file_ids, &path);
    let child = WinDir {
        handle: DirHandle::Open(Arc::new(handle)),
        path,
        volume,
        unique_file_ids,
    };
    Ok(Some((id, child)))
}

/// List the next of `dir`'s entries into `buffer` with
/// `GetFileInformationByHandleEx(FileIdBothDirectoryInfo)`, which gives them with their sizes, times
/// and attributes, as many as fit; see `listed_entries`. False once there are no more.
fn list(dir: &OwnedHandle, buffer: &mut [u8]) -> io::Result<bool> {
    // Windows lays the entries out 8-byte aligned from the buffer's start, for their 8-byte fields,
    // and wants the buffer aligned for them; `run_scan` hands each worker one that is. Nothing here
    // relies on it to be sound: `listed_entries` reads each field from its bytes.
    debug_assert_eq!(buffer.as_ptr().align_offset(8), 0, "a listing buffer 8-byte aligned");
    // SAFETY: `dir` is open for the call, and `buffer` is valid for writes of the length passed (no
    // more than its own), within which the call writes whole entries.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            dir.as_raw_handle(),
            FileIdBothDirectoryInfo,
            buffer.as_mut_ptr().cast(),
            u32::try_from(buffer.len()).unwrap_or(u32::MAX),
        )
    };
    if ok != 0 {
        return Ok(true);
    }
    // ERROR_NO_MORE_FILES is the normal end of the directory, and ERROR_FILE_NOT_FOUND (gone, to
    // `list_failed`) that of an empty one without `.` and `..` (a FAT root).
    let error = io::Error::last_os_error();
    match error.raw_os_error() {
        Some(code) if code == ERROR_NO_MORE_FILES as i32 => Ok(false),
        _ => Err(error),
    }
}

/// Where an entry's name starts in its `FILE_ID_BOTH_DIR_INFO`, after the fields every entry has.
const NAME_OFFSET: usize = offset_of!(FILE_ID_BOTH_DIR_INFO, FileName);

/// One entry of a folder listing: what the scan reads of its `FILE_ID_BOTH_DIR_INFO`.
#[derive(Debug, PartialEq)]
struct Listed<'a> {
    attributes: u32,
    /// The reparse tag the listing overlays here on a reparse point, or the size of its extended
    /// attributes (see `may_be_ea_size`).
    ea_size: u32,
    end_of_file: i64,
    allocation_size: i64,
    last_write_time: i64,
    file_id: i64,
    /// Its name's UTF-16 code units, in native byte order, as bytes: a `&[u16]` would need them
    /// 2-aligned.
    name: &'a [u8],
}

/// The `N` bytes at `at` in `bytes`, which must hold them.
fn bytes_at<const N: usize>(bytes: &[u8], at: usize) -> [u8; N] {
    let mut field = [0; N];
    field.copy_from_slice(&bytes[at..at + N]);
    field
}

/// The entries that `list` wrote to `buffer`: each `FILE_ID_BOTH_DIR_INFO` is `NextEntryOffset`
/// bytes after the one before, and the last one's is 0. Each field is read from its bytes, which
/// needn't be aligned. Windows writes only whole entries, but a malformed one must not be read past
/// the buffer's end: the entries end at one whose fields don't fit in it, and a name is cut off at
/// its end.
fn listed_entries(buffer: &[u8]) -> impl Iterator<Item = Listed<'_>> {
    let mut next = Some(0usize);
    std::iter::from_fn(move || {
        let at = next.take()?;
        let entry = buffer.get(at..).filter(|entry| entry.len() >= NAME_OFFSET)?;
        let u32_field = |offset| u32::from_ne_bytes(bytes_at(entry, offset));
        let i64_field = |offset| i64::from_ne_bytes(bytes_at(entry, offset));
        let next_offset = u32_field(offset_of!(FILE_ID_BOTH_DIR_INFO, NextEntryOffset));
        if next_offset != 0 {
            next = at.checked_add(next_offset as usize);
        }
        let name_length = u32_field(offset_of!(FILE_ID_BOTH_DIR_INFO, FileNameLength)) as usize;
        Some(Listed {
            attributes: u32_field(offset_of!(FILE_ID_BOTH_DIR_INFO, FileAttributes)),
            ea_size: u32_field(offset_of!(FILE_ID_BOTH_DIR_INFO, EaSize)),
            end_of_file: i64_field(offset_of!(FILE_ID_BOTH_DIR_INFO, EndOfFile)),
            allocation_size: i64_field(offset_of!(FILE_ID_BOTH_DIR_INFO, AllocationSize)),
            last_write_time: i64_field(offset_of!(FILE_ID_BOTH_DIR_INFO, LastWriteTime)),
            file_id: i64_field(offset_of!(FILE_ID_BOTH_DIR_INFO, FileId)),
            name: &entry[NAME_OFFSET..NAME_OFFSET.saturating_add(name_length).min(entry.len())],
        })
    })
}

/// Read one folder of the walk: open it if it is queued (see `open_queued`), then list it (see
/// `list`).
fn read_dir(
    dir: &DirJob<WinDir>,
    buffer: &mut [u8],
    sink: &mut DirSink<'_, WinDir>,
    root_volume_serial: u32,
    cross_filesystems: bool,
) {
    let dir = &dir.handle;
    let opened;
    // The handle to list it through, shared with the subfolders it queues to be opened through it,
    // which keep it open until they are read.
    let handle = match &dir.handle {
        DirHandle::Open(handle) => handle,
        DirHandle::Queued {
            parent,
            file_id,
            name_at,
        } => match open_queued(parent, *file_id, &dir.path[*name_at..]) {
            Ok(handle) => {
                opened = Arc::new(handle);
                &opened
            }
            // Left out as it would have been had it been opened when it was listed: quietly if the
            // walk may not open it or it has gone since, reported if the error isn't one the scan
            // expects.
            Err(error) => {
                sink.open_failed(&error, "can't open it");
                return;
            }
        },
    };
    // Each entry's name as listed, reused from one entry to the next.
    let mut name_units: Vec<u16> = Vec::new();
    loop {
        match list(handle, buffer) {
            Ok(true) => {}
            Ok(false) => break,
            Err(error) => {
                sink.list_failed(&error, "listing it");
                break;
            }
        }
        for entry in listed_entries(buffer) {
            name_units.clear();
            name_units.extend(
                entry
                    .name
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|&unit| u16::from_ne_bytes(unit)),
            );
            if name_units[..] == [0x2E] || name_units[..] == [0x2E, 0x2E] {
                continue;
            }
            let name = String::from_utf16_lossy(&name_units);
            // When the reparse bit is set, the enumeration overlays the reparse tag onto EaSize,
            // unless it holds the size of the entry's extended attributes: then the file says.
            let mut reparse_tag = entry.ea_size;
            if entry.attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
                && may_be_ea_size(reparse_tag)
                && dir.unique_file_ids
            {
                reparse_tag = reparse_tag_by_id(handle, entry.file_id).unwrap_or(reparse_tag);
            }
            match Entry::listed(entry.attributes, reparse_tag, entry.end_of_file, entry.allocation_size).kind() {
                EntryKind::Directory => {
                    match open_child(dir, handle, &entry, &name_units, root_volume_serial, cross_filesystems) {
                        Ok(Some((id, child))) => sink.dir(id, &name, child),
                        Ok(None) => {}
                        Err(error) => sink.entry_failed(&error, format_args!("can't open {name}")),
                    }
                }
                EntryKind::File { size } => {
                    // The listing carries no link count, and getting one would mean opening
                    // every file, so every file goes through the hardlink check. Hardlinks are
                    // common on a system drive: most of WinSxS is linked into System32.
                    let hardlink = usable_file_id(entry.file_id as u64)
                        .filter(|_| dir.unique_file_ids)
                        .map(|file_id| node_id(dir.volume as u64, file_id));
                    sink.file(name, size, filetime_to_unix(entry.last_write_time), hardlink);
                }
                EntryKind::Skip => {}
            }
        }

        if !sink.checkpoint() {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Folders are told apart by their ids where those are real, and by their paths where the volume
    /// has none (or gives the "none" values): never all the same.
    #[test]
    fn folder_ids_without_real_file_ids_come_from_the_path() {
        let path = |text: &str| -> Vec<u16> { text.encode_utf16().collect() };
        let (a, b) = (path(r"\\?\Z:\a"), path(r"\\?\Z:\b"));
        assert_eq!(folder_id(7, 42, true, &a), node_id(7, 42));
        for unusable in [0, u64::MAX] {
            assert_ne!(folder_id(7, unusable, true, &a), folder_id(7, unusable, true, &b));
        }
        assert_ne!(
            folder_id(7, 42, false, &a),
            folder_id(7, 42, false, &b),
            "ids that aren't unique"
        );
        assert_eq!(
            folder_id(7, 0, false, &a),
            folder_id(7, 0, false, &a),
            "the same path, the same id"
        );
    }

    /// An entry of a listing to build: its name, attributes and file id. Its sizes and time are
    /// made from its id.
    type Made = (&'static str, u32, i64);

    /// The bytes of one `FILE_ID_BOTH_DIR_INFO`, `next` bytes before the next one (0: the last).
    fn entry_bytes(&(name, attributes, file_id): &Made, next: u32) -> Vec<u8> {
        let units: Vec<u8> = name.encode_utf16().flat_map(u16::to_ne_bytes).collect();
        let name_length = units.len() as u32;
        let mut bytes = vec![0u8; NAME_OFFSET + units.len()];
        let mut put = |offset: usize, field: &[u8]| bytes[offset..offset + field.len()].copy_from_slice(field);
        put(offset_of!(FILE_ID_BOTH_DIR_INFO, NextEntryOffset), &next.to_ne_bytes());
        put(
            offset_of!(FILE_ID_BOTH_DIR_INFO, FileAttributes),
            &attributes.to_ne_bytes(),
        );
        put(
            offset_of!(FILE_ID_BOTH_DIR_INFO, FileNameLength),
            &name_length.to_ne_bytes(),
        );
        put(offset_of!(FILE_ID_BOTH_DIR_INFO, EaSize), &0xA000_000Cu32.to_ne_bytes());
        put(
            offset_of!(FILE_ID_BOTH_DIR_INFO, EndOfFile),
            &(file_id * 10).to_ne_bytes(),
        );
        put(
            offset_of!(FILE_ID_BOTH_DIR_INFO, AllocationSize),
            &(file_id * 20).to_ne_bytes(),
        );
        put(
            offset_of!(FILE_ID_BOTH_DIR_INFO, LastWriteTime),
            &(file_id * 30).to_ne_bytes(),
        );
        put(offset_of!(FILE_ID_BOTH_DIR_INFO, FileId), &file_id.to_ne_bytes());
        put(NAME_OFFSET, &units);
        bytes
    }

    /// A listing as Windows writes it: each entry 8-byte aligned after the one before.
    fn listing(entries: &[Made]) -> Vec<u8> {
        let mut buffer = Vec::new();
        for (i, entry) in entries.iter().enumerate() {
            let length = NAME_OFFSET + 2 * entry.0.encode_utf16().count();
            let next = if i + 1 == entries.len() {
                0
            } else {
                length.next_multiple_of(8)
            };
            buffer.extend(entry_bytes(entry, next as u32));
            buffer.resize(buffer.len().next_multiple_of(8), 0xEE);
        }
        buffer
    }

    /// What `listed_entries` reads of each entry: its name, attributes and the fields made from its
    /// id.
    fn read(buffer: &[u8]) -> Vec<(String, u32, i64, i64, i64, i64, u32)> {
        listed_entries(buffer)
            .map(|entry| {
                let units: Vec<u16> = entry
                    .name
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|&u| u16::from_ne_bytes(u))
                    .collect();
                (
                    String::from_utf16_lossy(&units),
                    entry.attributes,
                    entry.file_id,
                    entry.end_of_file,
                    entry.allocation_size,
                    entry.last_write_time,
                    entry.ea_size,
                )
            })
            .collect()
    }

    fn expected(entries: &[Made]) -> Vec<(String, u32, i64, i64, i64, i64, u32)> {
        entries
            .iter()
            .map(|&(name, attributes, id)| (name.to_owned(), attributes, id, id * 10, id * 20, id * 30, 0xA000_000C))
            .collect()
    }

    const ENTRIES: [Made; 4] = [
        (".", 0x10, 5),
        ("..", 0x10, 6),
        ("a file.txt", 0x20, 7),
        ("ünïcödé", 0x10, 8),
    ];

    #[test]
    fn a_listing_is_read_entry_by_entry() {
        assert_eq!(read(&listing(&ENTRIES)), expected(&ENTRIES));
        assert_eq!(read(&[]), vec![]);
        // The fields are read from their bytes, wherever they are.
        let mut unaligned = vec![0u8];
        unaligned.extend(listing(&ENTRIES));
        assert_eq!(read(&unaligned[1..]), expected(&ENTRIES));
    }

    #[test]
    fn a_name_longer_than_the_buffer_is_cut_off_at_its_end() {
        // The last entry's name said to be 1000 bytes long, where the buffer ends after its 6.
        let mut buffer = listing(&[ENTRIES[0], ENTRIES[1], ("abc", 0x20, 9)]);
        let last = buffer.len() - (NAME_OFFSET + 6).next_multiple_of(8);
        buffer.truncate(last + NAME_OFFSET + 6);
        let at = last + offset_of!(FILE_ID_BOTH_DIR_INFO, FileNameLength);
        buffer[at..at + 4].copy_from_slice(&1000u32.to_ne_bytes());
        let entries = read(&buffer);
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[2].0, "abc");
        // An odd length leaves the last byte, half a code unit, out.
        let mut odd = listing(&ENTRIES[..1]);
        let at = offset_of!(FILE_ID_BOTH_DIR_INFO, FileNameLength);
        odd[at..at + 4].copy_from_slice(&1u32.to_ne_bytes());
        assert_eq!(read(&odd)[0].0, "");
    }

    #[test]
    fn the_entries_end_where_the_buffer_does() {
        let buffer = listing(&ENTRIES);
        // An entry whose fields are cut off by the buffer's end isn't read.
        let last = buffer.len() - (NAME_OFFSET + 2 * "ünïcödé".encode_utf16().count()).next_multiple_of(8);
        for end in [last + 1, last + NAME_OFFSET - 1] {
            assert_eq!(read(&buffer[..end]), expected(&ENTRIES[..3]), "{end}");
        }
        // Nor one past it.
        let next = offset_of!(FILE_ID_BOTH_DIR_INFO, NextEntryOffset);
        for offset in [buffer.len() as u32, u32::MAX] {
            let mut past = buffer.clone();
            past[next..next + 4].copy_from_slice(&offset.to_ne_bytes());
            assert_eq!(read(&past), expected(&ENTRIES[..1]), "{offset}");
        }
    }

    /// A scratch folder, deleted with what's in it when dropped.
    struct Scratch(PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// The file id of the entry named `name` in the folder `dir`.
    fn listed_id(dir: &OwnedHandle, name: &str, buffer: &mut [u8]) -> i64 {
        let wanted: Vec<u8> = name.encode_utf16().flat_map(u16::to_ne_bytes).collect();
        while list(dir, buffer).unwrap() {
            if let Some(entry) = listed_entries(buffer).find(|entry| entry.name == wanted) {
                return entry.file_id;
            }
        }
        panic!("{name} isn't listed");
    }

    /// The names of the entries in the folder `dir`.
    fn listed_names(dir: &OwnedHandle, buffer: &mut [u8]) -> Vec<String> {
        let mut names = Vec::new();
        while list(dir, buffer).unwrap() {
            for entry in listed_entries(buffer) {
                let units: Vec<u16> = entry
                    .name
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|&u| u16::from_ne_bytes(u))
                    .collect();
                names.push(String::from_utf16_lossy(&units));
            }
        }
        names
    }

    /// The walk opens every folder it finds on NTFS through its parent's handle, and lists it through
    /// what that gives: by its name, and by its id where the name can't be passed as one or names
    /// another folder now. A folder gone since it was listed fails as one that isn't there (or,
    /// while something still has it open, is being deleted): errors that leave it out quietly.
    #[test]
    fn a_queued_folder_is_opened_through_its_parent() {
        let scratch = Scratch(std::env::temp_dir().join(format!("rsdirstat-queued-{}", std::process::id())));
        let _ = std::fs::remove_dir_all(&scratch.0);
        std::fs::create_dir_all(scratch.0.join("child")).unwrap();
        std::fs::create_dir(scratch.0.join("other")).unwrap();
        std::fs::create_dir(scratch.0.join("gone")).unwrap();
        std::fs::write(scratch.0.join("child").join("file.txt"), "hello").unwrap();
        let root = std::fs::canonicalize(&scratch.0).unwrap();
        let parent = open_dir(&wide(&root), false).unwrap();
        if !has_unique_file_ids(&parent) {
            eprintln!("skipped: {} isn't on NTFS", root.display());
            return;
        }
        let mut raw = vec![0u8; 64 * 1024 + 8];
        let start = raw.as_ptr().align_offset(8);
        let buffer = &mut raw[start..start + 64 * 1024];
        let name = |text: &str| -> Vec<u16> { text.encode_utf16().collect() };

        let child_id = listed_id(&parent, "child", buffer);
        // By its name, by its id where its name has a `:`, and by its id where its name is now
        // another folder's: each time the folder listed.
        for listed_as in ["child", "child:stream", "other"] {
            let child = open_queued(&parent, child_id, &name(listed_as)).unwrap();
            assert_eq!(file_id_of(&child).unwrap(), child_id, "{listed_as}");
            assert!(
                listed_names(&child, buffer).contains(&"file.txt".to_owned()),
                "{listed_as}"
            );
            let (volume, _) = get_volume_and_id(&child).unwrap();
            assert_eq!(volume, get_volume_and_id(&parent).unwrap().0, "{listed_as}");
        }
        // Not a folder: a file in its place.
        std::fs::write(scratch.0.join("file"), "").unwrap();
        let error = open_relative(&parent, &name("file"), DIR_ACCESS).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotADirectory, "{error}");

        // Reopen the parent, to list it from the start again.
        let parent = open_dir(&wide(&root), false).unwrap();
        let gone = listed_id(&parent, "gone", buffer);
        std::fs::remove_dir(scratch.0.join("gone")).unwrap();
        let error = open_queued(&parent, gone, &name("gone")).unwrap_err();
        assert!(
            matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied),
            "{error}"
        );
        assert!(open_queued(&parent, gone, &name("gone:stream")).is_err());
    }
}
