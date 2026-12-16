use std::borrow::Cow;
use std::ffi::CStr;
use std::io;
use std::num::NonZeroUsize;
use std::os::unix::fs::MetadataExt;
use std::os::unix::io::{AsRawFd, OwnedFd};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use anyhow::{Context, Result};
use rsdirstat_core::scan::{
    DirJob, DirSink, ScanEvent, ScanOptions, Started, UnixDir, cpu_count, node_id, open_root, run_scan,
};

use crate::volumes::{c_chars, mount_table};

/// The most worker threads a scan uses by default. More only queue up in the kernel, which serializes much of
/// `openat` and `getattrlistbulk` on a volume: on a 10-core Mac with warm caches, /System/Library
/// scans in 1.7 s with 3–4 threads and in 5.6 s with 10, which also burn 47 s of kernel CPU.
const MAX_THREADS: usize = 4;

const VREG: u32 = 1;
const VDIR: u32 = 2;

// st_flags bit (from <sys/stat.h>, not exposed by libc) marking a "dataless" object: a cloud
// placeholder (Dropbox/Drive/iCloud) whose data isn't materialized locally. Its logical length is
// the full "online" size while 0 bytes are allocated on disk, so we count it as 0. Read-only flag,
// surfaced via ATTR_CMN_FLAGS; reading attributes never triggers a download.
const SF_DATALESS: u32 = 0x4000_0000;

/// st_flags bit (from <sys/stat.h>, not exposed by libc) marking a firmlink: a directory of the
/// read-only system volume that leads to one of the data volume, `/Users` to
/// `/System/Volumes/Data/Users`. Only its attributes carry it; `stat` goes through to the target.
const SF_FIRMLINK: u32 = 0x0080_0000;

/// `ATTR_DIR_MOUNTSTATUS` bit (from <sys/attr.h>, not exposed by libc) marking a directory that
/// mounts something when looked into: an autofs trigger.
const DIR_MNTSTATUS_TRIGGER: u32 = 0x2;

/// `ATTR_CMN_ERROR` (from <sys/attr.h>, not exposed by libc): the errno of an entry whose attributes
/// couldn't be read. It is how getattrlistbulk(2) reports a failure of one entry rather than of the
/// listing, and only if asked for. The man page places it right after the returned-attributes
/// bitmap, ahead of the name, rather than in bit order with the other common attributes.
const ATTR_CMN_ERROR: u32 = 0x2000_0000;

// <sys/resource.h>; libc binds neither these nor setiopolicy_np (libSystem, macOS 10.15+ for this
// policy).
const IOPOL_TYPE_VFS_MATERIALIZE_DATALESS_FILES: libc::c_int = 3;
const IOPOL_SCOPE_PROCESS: libc::c_int = 0;
const IOPOL_MATERIALIZE_DATALESS_FILES_OFF: libc::c_int = 1;
// SAFETY: the declaration is <sys/resource.h>'s `int setiopolicy_np(int, int, int)`. The call
// takes its arguments by value and touches no memory of the caller's, so it is sound with any
// arguments: one it doesn't know fails with EINVAL. Hence `safe`.
unsafe extern "C" {
    safe fn setiopolicy_np(iotype: libc::c_int, scope: libc::c_int, policy: libc::c_int) -> libc::c_int;
}

static SCAN_ATTRS: libc::attrlist = libc::attrlist {
    bitmapcount: libc::ATTR_BIT_MAP_COUNT,
    reserved: 0,
    commonattr: libc::ATTR_CMN_RETURNED_ATTRS
        | ATTR_CMN_ERROR
        | libc::ATTR_CMN_NAME
        | libc::ATTR_CMN_DEVID
        | libc::ATTR_CMN_OBJTYPE
        | libc::ATTR_CMN_MODTIME
        | libc::ATTR_CMN_FLAGS
        | libc::ATTR_CMN_FILEID,
    volattr: 0,
    // MOUNTSTATUS: a mount point's DEVID is the device of the directory it covers, so this is how
    // another filesystem mounted inside the scan shows.
    dirattr: libc::ATTR_DIR_MOUNTSTATUS,
    // DATALENGTH (logical data-fork length), not TOTALSIZE: the latter adds resource-fork bytes,
    // which Linux (stx_size) and Windows (EndOfFile) don't count, so the same tree would total
    // differently per platform. DATALENGTH matches their apparent-size semantics. LINKCOUNT lets us
    // skip hardlinks already counted under another name.
    fileattr: libc::ATTR_FILE_LINKCOUNT | libc::ATTR_FILE_DATALENGTH,
    forkattr: 0,
};

/// Scan `root`, stopping promptly once `cancel` is set (the server sets it when it shuts down
/// mid-scan).
pub fn scan(
    root: &Path,
    options: ScanOptions,
    tx: std::sync::mpsc::Sender<ScanEvent>,
    cancel: Arc<AtomicBool>,
) -> Result<()> {
    // Listing a dataless folder (a cloud folder never fetched, or evicted) would have its File
    // Provider fetch it from the network, then each folder in it in turn: slow, and a change to what
    // the user keeps synced. With that off, the listing fails with EDEADLK instead, and the folder
    // reads as what it holds on this disk: nothing.
    if setiopolicy_np(
        IOPOL_TYPE_VFS_MATERIALIZE_DATALESS_FILES,
        IOPOL_SCOPE_PROCESS,
        IOPOL_MATERIALIZE_DATALESS_FILES_OFF,
    ) != 0
    {
        eprintln!("setiopolicy_np failed: {}", std::io::Error::last_os_error());
    }
    let path = std::fs::canonicalize(root).with_context(|| format!("can't scan {}", root.display()))?;
    let root = std::fs::File::from(open_root(&path).with_context(|| format!("can't open {}", path.display()))?);
    // The root's identity from the directory opened (`fstat`), not from its path: a path replaced
    // between a `stat` and the `open` would give the scan another directory's device, and every
    // entry of the one it reads would then be on "another filesystem".
    let meta = root
        .metadata()
        .with_context(|| format!("can't stat {}", path.display()))?;
    let scope = Scope {
        root_dev: meta.dev() as i32,
        cross_filesystems: options.cross_filesystems,
        remote_mounts: if options.cross_filesystems {
            RemoteMounts::default()
        } else {
            RemoteMounts::mounted()
        },
    };
    let id = mac_node_id(scope.root_dev, meta.ino());
    let root = UnixDir::Root(Arc::new(OwnedFd::from(root)));
    let threads = options
        .threads
        .map_or_else(|| cpu_count().min(MAX_THREADS), NonZeroUsize::get);
    run_scan(
        Started::new(path, tx),
        root,
        id,
        cancel,
        threads,
        move |dir, buffer, sink| read_dir(dir, buffer, sink, &scope),
    )?;
    Ok(())
}

/// What a scan goes by to tell which of the entries it finds to leave out.
struct Scope {
    /// The root's device, as listings give it.
    root_dev: i32,
    /// Whether the scan goes into other filesystems mounted inside the root; if not, it leaves out
    /// what is on another device than the root's.
    cross_filesystems: bool,
    /// The network shares mounted as the scan began, for a scan that doesn't cross filesystems to
    /// tell without asking them that they're other filesystems (see `mount_point_id`).
    remote_mounts: RemoteMounts,
}

/// The filesystems mounted as the scan began that aren't on this machine's disks (no `MNT_LOCAL`: a
/// network share, most FUSE mounts), as the kernel last knew them (`mount_table`), which costs no
/// call into any of them.
#[derive(Default)]
struct RemoteMounts(Vec<RemoteMount>);

struct RemoteMount {
    /// Where it is mounted, as the kernel names it: through firmlinks (`/Users/...`, even if it was
    /// mounted at `/System/Volumes/Data/Users/...`), as `F_GETPATH` names a directory.
    path: Vec<u8>,
    /// Its device, the first word of its `f_fsid`: what `stat` and listings report for its files.
    dev: i32,
}

impl RemoteMounts {
    /// The ones mounted now.
    fn mounted() -> Self {
        let remote = mount_table()
            .iter()
            .filter(|mount| mount.f_flags & libc::MNT_LOCAL as u32 == 0)
            .map(|mount| RemoteMount {
                path: c_chars(&mount.f_mntonname),
                dev: fsid_dev(mount.f_fsid),
            })
            .collect();
        Self(remote)
    }

    /// The device of the share mounted on `entry` of the directory `dir`, if it is one of these.
    /// Should two be mounted there, the later one, which hides the other.
    fn device(&self, dir: &OwnedFd, entry: &ParsedEntry) -> Option<i32> {
        if self.0.is_empty() {
            return None;
        }
        let mut path = dir_path(dir)?;
        if !path.ends_with(b"/") {
            path.push(b'/');
        }
        path.extend_from_slice(entry.c_name.to_bytes());
        self.0
            .iter()
            .rev()
            .find(|mount| mount.path == path)
            .map(|mount| mount.dev)
    }
}

/// The device of a filesystem by its `f_fsid`: its first word, as the kernel fills `st_dev` from it.
fn fsid_dev(fsid: libc::fsid_t) -> i32 {
    // SAFETY: `fsid_t` is <sys/mount.h>'s `struct { int32_t val[2]; }`, which libc mirrors as a
    // `#[repr(C)]` struct of that array (and a zero-sized marker), with its field private: it has
    // the size and layout of `[i32; 2]`, for which every bit pattern is valid. `transmute` checks
    // the sizes when it compiles.
    let [dev, _] = unsafe { std::mem::transmute::<libc::fsid_t, [i32; 2]>(fsid) };
    dev
}

/// The path of the open directory `dir`, as the kernel names it (`F_GETPATH`), for finding what is
/// mounted in it in the mount table, which names mount points the same way. Asked of `dir` itself,
/// on the filesystem being read, not of anything mounted in it.
fn dir_path(dir: &OwnedFd) -> Option<Vec<u8>> {
    let mut path = [0u8; libc::MAXPATHLEN as usize];
    // SAFETY: `dir` is an open descriptor, and F_GETPATH writes at most MAXPATHLEN bytes, its NUL
    // included, to the buffer it's given, which `path` is.
    if unsafe { libc::fcntl(dir.as_raw_fd(), libc::F_GETPATH, path.as_mut_ptr()) } == -1 {
        return None;
    }
    Some(CStr::from_bytes_until_nul(&path).ok()?.to_bytes().to_vec())
}

/// Read one directory with `getattrlistbulk`, which returns entries and their attributes in
/// batches, so files need no further syscalls.
fn read_dir(dir: &DirJob<UnixDir>, buffer: &mut [u8], sink: &mut DirSink<'_, UnixDir>, scope: &Scope) {
    let Some(fd) = dir.open(sink) else { return };
    loop {
        let count = match read_entries(&fd, buffer) {
            Ok(0) => break,
            Ok(count) => count,
            Err(error) => {
                // EDEADLK for a cloud folder not fetched (see `scan`), and EACCES for one that opens
                // but can't be searched (`r--`), as these attributes need.
                sink.list_failed(&error, "getattrlistbulk");
                break;
            }
        };
        for entry in entries(buffer, count) {
            let parsed = match entry {
                Ok(parsed) => parsed,
                Err(unreadable) => {
                    let name = unreadable.name.as_deref().unwrap_or("an entry");
                    sink.entry_failed(&unreadable.error, format_args!("getattrlistbulk {name}"));
                    continue;
                }
            };
            if matches!(parsed.c_name.to_bytes(), b"." | b"..")
                || !(scope.cross_filesystems || parsed.dev_id == scope.root_dev)
            {
                continue;
            }
            let id = || mac_node_id(parsed.dev_id, parsed.file_id);
            match parsed.obj_type {
                VDIR => match dir_id(&fd, &parsed, scope) {
                    Ok(Some(id)) => {
                        let child = UnixDir::Child(Arc::clone(&fd), parsed.c_name.to_owned());
                        sink.dir(id, &parsed.name, child);
                    }
                    Ok(None) => {}
                    Err(error) => sink.entry_failed(&error, format_args!("fstatat {}", parsed.name)),
                },
                VREG => {
                    // Unmaterialized cloud placeholders occupy 0 bytes on disk; count them as such
                    // rather than their "online" logical length.
                    let size = if parsed.dataless { 0 } else { parsed.file_size };
                    sink.file(parsed.name, size, parsed.mtime, (parsed.nlink > 1).then(id));
                }
                _ => {}
            }
        }
        if !sink.checkpoint() {
            break;
        }
    }
}

/// Read the next batch of the entries of the directory `fd` into `buffer`, with `getattrlistbulk`:
/// how many it holds, 0 at the end of the directory.
fn read_entries(fd: &OwnedFd, buffer: &mut [u8]) -> std::io::Result<usize> {
    // SAFETY: `fd` is an open directory. `SCAN_ATTRS` is a valid `attrlist` that lives as long as
    // the program; the C prototype takes it as a mutable pointer, but the kernel only copies it in,
    // so nothing writes through the pointer made from a shared static. `buffer` is writable for
    // `buffer.len()` bytes, the most the kernel writes to it.
    let count = unsafe {
        libc::getattrlistbulk(
            fd.as_raw_fd(),
            &SCAN_ATTRS as *const libc::attrlist as *mut libc::c_void,
            buffer.as_mut_ptr() as *mut libc::c_void,
            buffer.len(),
            libc::FSOPT_NOFOLLOW as u64,
        )
    };
    usize::try_from(count).map_err(|_| std::io::Error::last_os_error())
}

/// The `count` entries `read_entries` put in `buffer`, each prefixed with its length, parsed. The
/// kernel frames them, so a length too short to hold itself, or one that runs past the buffer, can
/// only be a misreading: the batch ends there rather than read on from a guess.
fn entries(buffer: &[u8], count: usize) -> impl Iterator<Item = Result<ParsedEntry<'_>, Unreadable<'_>>> {
    let mut rest = buffer;
    (0..count)
        .map_while(move |_| {
            let length = usize::try_from(u32::from_ne_bytes(*rest.first_chunk()?)).ok()?;
            let entry = rest.get(..length).filter(|_| length >= 4)?;
            rest = &rest[length..];
            Some(entry)
        })
        .map(parse_entry)
}

/// The node id of the subdirectory `entry` in the directory `dir`, `None` if the scan leaves it out,
/// or the error of the `fstatat` that would tell.
fn dir_id(dir: &OwnedFd, entry: &ParsedEntry, scope: &Scope) -> io::Result<Option<u64>> {
    if entry.mount_status != 0 {
        return mount_point_id(dir, entry, scope);
    }
    // A firmlink's FILEID is its own, not that of the directory it leads to, which the scan can also
    // reach under `/System/Volumes/Data`: `fstatat` reports that one, so both names get one id and
    // the directory is read once. One that can't be looked through is left out rather than read
    // under its own id, which would count what it leads to twice.
    let (dev, ino) = if entry.firmlink {
        let stat = stat_at(dir, entry)?;
        (stat.st_dev, stat.st_ino)
    } else {
        (entry.dev_id, entry.file_id)
    };
    Ok(Some(mac_node_id(dev, ino)))
}

/// The node id of the file `ino` on device `dev`, an i32 `dev_t` taken as unsigned, as listings give
/// it: `MetadataExt::dev` sign-extends it, which would give the root another id than its listing's.
fn mac_node_id(dev: i32, ino: u64) -> u64 {
    node_id(dev as u32 as u64, ino)
}

/// The node id of the mount point `entry` in the directory `dir`, `None` if the scan leaves it out,
/// or the error of the `fstatat` that would tell. When not crossing filesystems, it leaves out one
/// of another filesystem than the root's (a volume, `/dev`), and an automount trigger, which looking
/// at would mount. The root's own filesystem can be mounted inside it too: `/System/Volumes/Data`,
/// the data volume `/` reports the device of.
///
/// The entry's own attributes are the covered directory's; only an `fstatat`, which goes into the
/// mounted filesystem, tells which that is. A local disk answers at once, but a network share whose
/// server is gone doesn't, for minutes or for good on a hard mount, and the scan would stall on it.
/// So a scan that doesn't cross filesystems leaves out a share the mount table shows on another
/// device without asking it. A local mount is asked, as is one mounted since the scan began.
fn mount_point_id(dir: &OwnedFd, entry: &ParsedEntry, scope: &Scope) -> io::Result<Option<u64>> {
    if !scope.cross_filesystems {
        if entry.mount_status & DIR_MNTSTATUS_TRIGGER != 0 {
            return Ok(None);
        }
        if scope
            .remote_mounts
            .device(dir, entry)
            .is_some_and(|dev| dev != scope.root_dev)
        {
            return Ok(None);
        }
    }
    let stat = stat_at(dir, entry)?;
    Ok((scope.cross_filesystems || stat.st_dev == scope.root_dev).then(|| mac_node_id(stat.st_dev, stat.st_ino)))
}

/// `fstatat` of `entry` in `dir`, which unlike its attributes goes through to what is mounted on it,
/// or what it leads to if it's a firmlink.
fn stat_at(dir: &OwnedFd, entry: &ParsedEntry) -> io::Result<libc::stat> {
    let mut stat = libc::stat::default();
    // SAFETY: `dir` is an open directory, `c_name` a NUL-terminated name in the listing buffer,
    // which outlives the call, and `stat` a `struct stat` of ours for the call to fill.
    let ok = unsafe {
        libc::fstatat(
            dir.as_raw_fd(),
            entry.c_name.as_ptr(),
            &mut stat,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if ok == 0 {
        Ok(stat)
    } else {
        Err(io::Error::last_os_error())
    }
}

struct ParsedEntry<'a> {
    /// The name for display: lossy if it isn't UTF-8, which a network filesystem may pass through.
    name: Cow<'a, str>,
    /// The name as the NUL-terminated string in the buffer, for opening the entry.
    c_name: &'a CStr,
    dev_id: i32,
    obj_type: u32,
    file_id: u64,
    file_size: u64,
    nlink: u32,
    mtime: i64,
    dataless: bool,
    /// A firmlink (`SF_FIRMLINK`), whose FILEID isn't that of the directory it leads to.
    firmlink: bool,
    /// A directory's `ATTR_DIR_MOUNTSTATUS`: 0 unless something is (or would be) mounted on it.
    mount_status: u32,
}

/// An entry the scan can't place, and why: the error the filesystem reported for it
/// (`ATTR_CMN_ERROR`), the attributes it left out that the scan can't do without, or bytes that
/// don't parse.
#[derive(Debug)]
struct Unreadable<'a> {
    /// Its name, if that much could be read.
    name: Option<Cow<'a, str>>,
    error: io::Error,
}

impl Unreadable<'_> {
    /// An entry whose bytes don't parse: an attribute, or the name it points to, lies past its end.
    fn malformed() -> Self {
        Self {
            name: None,
            error: io::Error::new(io::ErrorKind::InvalidData, "malformed attributes"),
        }
    }
}

/// Parse one `getattrlistbulk` entry. The layout is dynamic: a leading `attribute_set_t`
/// (ATTR_CMN_RETURNED_ATTRS) reports which requested attributes were actually returned, and each
/// attribute's bytes are present only if its bit is set, in ascending bit order per group (but for
/// ATTR_CMN_ERROR, which comes first). We must honor that bitmap rather than assume every field is
/// present — a filesystem that omits one would otherwise shift every later field and corrupt the
/// parse.
///
/// An attribute left out reads as 0, which is what most of them mean when absent (no flags, nothing
/// mounted), but the scan can't place an entry without its name, device, type and file id. A device
/// of 0 would leave the entry out as on another filesystem, and a file id of 0, given every
/// subdirectory, would have only the first of them read; so such an entry is reported rather than
/// guessed at.
fn parse_entry(entry: &[u8]) -> Result<ParsedEntry<'_>, Unreadable<'_>> {
    // entry[0..4] is the u32 entry length (used by the caller for framing); skip it.
    let mut fields = Fields { entry, pos: 4 };

    // ATTR_CMN_RETURNED_ATTRS: attribute_set_t = 5 × u32 (common, vol, dir, file, fork bitmaps).
    let mut returned = [0u32; 5];
    for word in &mut returned {
        *word = fields.u32().ok_or_else(Unreadable::malformed)?;
    }
    let [common, _, dir, file, _] = returned;

    let error = fields.read(common & ATTR_CMN_ERROR != 0, Fields::u32)?;
    // ATTR_CMN_NAME: attrreference_t (i32 data offset relative to its own start + u32 length).
    let c_name = fields.read(common & libc::ATTR_CMN_NAME != 0, Fields::string)?;
    if let Some(errno) = error.filter(|&errno| errno != 0) {
        return Err(Unreadable {
            name: c_name.map(CStr::to_string_lossy),
            error: io::Error::from_raw_os_error(errno.cast_signed()),
        });
    }
    let dev_id = fields.read(common & libc::ATTR_CMN_DEVID != 0, Fields::i32)?;
    let obj_type = fields.read(common & libc::ATTR_CMN_OBJTYPE != 0, Fields::u32)?;
    // ATTR_CMN_MODTIME: timespec (16 bytes); we only need tv_sec from the first 8.
    let mtime = fields.read(common & libc::ATTR_CMN_MODTIME != 0, Fields::timespec_secs)?;
    // ATTR_CMN_FLAGS (bit 0x40000) precedes FILEID (bit 0x2000000) in ascending-bit order. Returns
    // st_flags as a u32; we only inspect SF_DATALESS to spot unmaterialized cloud placeholders, and
    // SF_FIRMLINK.
    let flags = fields.read(common & libc::ATTR_CMN_FLAGS != 0, Fields::u32)?;
    let file_id = fields.read(common & libc::ATTR_CMN_FILEID != 0, Fields::u64)?;
    // Directory attributes come before file attributes, and only for directories.
    let mount_status = fields.read(dir & libc::ATTR_DIR_MOUNTSTATUS != 0, Fields::u32)?;
    // File attributes only appear for files, so these bits are naturally clear for directories.
    // LINKCOUNT (bit 0x1) precedes DATALENGTH (bit 0x200) in ascending-bit order.
    let nlink = fields.read(file & libc::ATTR_FILE_LINKCOUNT != 0, Fields::u32)?;
    let file_size = fields.read(file & libc::ATTR_FILE_DATALENGTH != 0, Fields::u64)?;

    let (Some(c_name), Some(dev_id), Some(obj_type), Some(file_id)) = (c_name, dev_id, obj_type, file_id) else {
        return Err(Unreadable {
            name: c_name.map(CStr::to_string_lossy),
            error: io::Error::new(io::ErrorKind::InvalidData, "no name, device, type or file id"),
        });
    };
    let flags = flags.unwrap_or(0);
    Ok(ParsedEntry {
        name: c_name.to_string_lossy(),
        c_name,
        dev_id,
        obj_type,
        file_id,
        file_size: file_size.unwrap_or(0),
        nlink: nlink.unwrap_or(0),
        mtime: mtime.unwrap_or(0),
        dataless: flags & SF_DATALESS != 0,
        firmlink: flags & SF_FIRMLINK != 0,
        mount_status: mount_status.unwrap_or(0),
    })
}

/// A cursor over the attributes of one entry, which reads each only if it was returned, and nothing
/// past the entry's end.
struct Fields<'a> {
    entry: &'a [u8],
    /// Where the next attribute starts.
    pos: usize,
}

impl<'a> Fields<'a> {
    /// The next attribute, by `read`, if `returned`; `None` if not, without moving on.
    fn read<T>(
        &mut self,
        returned: bool,
        read: impl FnOnce(&mut Self) -> Option<T>,
    ) -> Result<Option<T>, Unreadable<'a>> {
        if !returned {
            return Ok(None);
        }
        read(self).map(Some).ok_or_else(Unreadable::malformed)
    }

    /// The next `N` bytes, or `None` if the entry ends first.
    fn bytes<const N: usize>(&mut self) -> Option<[u8; N]> {
        let bytes = *self.entry.get(self.pos..)?.first_chunk()?;
        self.pos += N;
        Some(bytes)
    }

    fn u32(&mut self) -> Option<u32> {
        self.bytes().map(u32::from_ne_bytes)
    }

    fn i32(&mut self) -> Option<i32> {
        self.bytes().map(i32::from_ne_bytes)
    }

    fn u64(&mut self) -> Option<u64> {
        self.bytes().map(u64::from_ne_bytes)
    }

    /// A `timespec`'s seconds, its nanoseconds skipped.
    fn timespec_secs(&mut self) -> Option<i64> {
        let secs = self.bytes().map(i64::from_ne_bytes)?;
        self.bytes::<8>()?;
        Some(secs)
    }

    /// The NUL-terminated string an `attrreference_t` points to: an i32 offset from the start of the
    /// reference, and a u32 length that counts the NUL. Both come from the filesystem, so a
    /// negative offset, or a string that runs past the entry or has no NUL within its length, is
    /// malformed rather than read wherever it points.
    fn string(&mut self) -> Option<&'a CStr> {
        let start = self.pos;
        let offset = usize::try_from(i32::from_ne_bytes(self.bytes()?)).ok()?;
        let length = usize::try_from(u32::from_ne_bytes(self.bytes()?)).ok()?;
        let data = start.checked_add(offset)?;
        CStr::from_bytes_until_nul(self.entry.get(data..data.checked_add(length)?)?).ok()
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::ffi::{OsStrExt, OsStringExt};

    use super::*;

    /// Every common attribute `SCAN_ATTRS` asks for but ATTR_CMN_ERROR, which a filesystem returns
    /// only for an entry it failed.
    const COMMON: u32 = libc::ATTR_CMN_RETURNED_ATTRS
        | libc::ATTR_CMN_NAME
        | libc::ATTR_CMN_DEVID
        | libc::ATTR_CMN_OBJTYPE
        | libc::ATTR_CMN_MODTIME
        | libc::ATTR_CMN_FLAGS
        | libc::ATTR_CMN_FILEID;

    /// A synthetic `getattrlistbulk` entry: which attributes it returns, by group, and their values.
    struct Attrs {
        common: u32,
        dir: u32,
        file: u32,
        error: u32,
        name: &'static str,
        obj_type: u32,
        flags: u32,
        mount_status: u32,
        size: u64,
    }

    impl Attrs {
        fn file(name: &'static str, flags: u32, size: u64) -> Self {
            Self {
                common: COMMON,
                dir: 0,
                file: libc::ATTR_FILE_LINKCOUNT | libc::ATTR_FILE_DATALENGTH,
                error: 0,
                name,
                obj_type: VREG,
                flags,
                mount_status: 0,
                size,
            }
        }

        fn dir(name: &'static str, flags: u32, mount_status: u32) -> Self {
            Self {
                common: COMMON,
                dir: libc::ATTR_DIR_MOUNTSTATUS,
                file: 0,
                error: 0,
                name,
                obj_type: VDIR,
                flags,
                mount_status,
                size: 0,
            }
        }

        /// The entry as the kernel packs it: a leading u32 length, the 5-word returned-attrs bitmap,
        /// ATTR_CMN_ERROR if returned, then each returned attribute in ascending-bit order and group
        /// order (common, directory, file), with the name's bytes after the fixed fields.
        fn build(&self) -> Vec<u8> {
            let mut e = Vec::new();
            e.extend_from_slice(&0u32.to_ne_bytes()); // entry length, backfilled below
            for word in [self.common, 0, self.dir, self.file, 0] {
                e.extend_from_slice(&word.to_ne_bytes());
            }
            let returned = |group: u32, bit: u32| group & bit != 0;
            if returned(self.common, ATTR_CMN_ERROR) {
                e.extend_from_slice(&self.error.to_ne_bytes());
            }
            // ATTR_CMN_NAME attrreference_t: i32 offset (relative to its own start) + u32 length,
            // backfilled once the name's place is known.
            let name_ref = returned(self.common, libc::ATTR_CMN_NAME).then(|| {
                e.extend_from_slice(&[0; 8]);
                e.len() - 8
            });
            if returned(self.common, libc::ATTR_CMN_DEVID) {
                e.extend_from_slice(&7i32.to_ne_bytes());
            }
            if returned(self.common, libc::ATTR_CMN_OBJTYPE) {
                e.extend_from_slice(&self.obj_type.to_ne_bytes());
            }
            if returned(self.common, libc::ATTR_CMN_MODTIME) {
                e.extend_from_slice(&111i64.to_ne_bytes()); // tv_sec
                e.extend_from_slice(&0i64.to_ne_bytes()); // tv_nsec
            }
            if returned(self.common, libc::ATTR_CMN_FLAGS) {
                e.extend_from_slice(&self.flags.to_ne_bytes());
            }
            if returned(self.common, libc::ATTR_CMN_FILEID) {
                e.extend_from_slice(&42u64.to_ne_bytes());
            }
            if returned(self.dir, libc::ATTR_DIR_MOUNTSTATUS) {
                e.extend_from_slice(&self.mount_status.to_ne_bytes());
            }
            if returned(self.file, libc::ATTR_FILE_LINKCOUNT) {
                e.extend_from_slice(&1u32.to_ne_bytes());
            }
            if returned(self.file, libc::ATTR_FILE_DATALENGTH) {
                e.extend_from_slice(&self.size.to_ne_bytes());
            }
            if let Some(name_ref) = name_ref {
                let offset = (e.len() - name_ref) as i32;
                e.extend_from_slice(self.name.as_bytes());
                e.push(0);
                e[name_ref..name_ref + 4].copy_from_slice(&offset.to_ne_bytes());
                let length = self.name.len() as u32 + 1;
                e[name_ref + 4..name_ref + 8].copy_from_slice(&length.to_ne_bytes());
            }
            let len = e.len() as u32;
            e[0..4].copy_from_slice(&len.to_ne_bytes());
            e
        }
    }

    /// The error `parse_entry` reports for `entry`, which must be unreadable.
    fn unreadable(entry: &[u8]) -> Unreadable<'_> {
        match parse_entry(entry) {
            Ok(parsed) => panic!("{} should be unreadable", parsed.name),
            Err(unreadable) => unreadable,
        }
    }

    #[test]
    fn mount_status_is_read_for_directories() {
        for mount_status in [0, libc::DIR_MNTSTATUS_MNTPOINT, DIR_MNTSTATUS_TRIGGER] {
            let entry = Attrs::dir("Volumes", 0, mount_status).build();
            let parsed = parse_entry(&entry).expect("entry should parse");
            assert_eq!((parsed.obj_type, &*parsed.name), (VDIR, "Volumes"));
            assert_eq!(parsed.mount_status, mount_status);
        }
    }

    #[test]
    fn firmlink_is_flagged() {
        // What `/` lists for `Users`: SF_NOUNLINK | SF_FIRMLINK.
        let entry = Attrs::dir("Users", 0x0090_0000, 0).build();
        assert!(parse_entry(&entry).expect("entry should parse").firmlink);
        let entry = Attrs::dir("Users", 0x0010_0000, 0).build();
        assert!(!parse_entry(&entry).expect("entry should parse").firmlink);
    }

    /// An attribute a filesystem doesn't return takes no bytes, and those after it are still read
    /// from their own place: the reason the parse follows the returned bitmap.
    #[test]
    fn attributes_left_out_shift_none_of_the_rest() {
        let mut attrs = Attrs::file("main.rs", SF_DATALESS, 12);
        attrs.common &= !(libc::ATTR_CMN_MODTIME | libc::ATTR_CMN_FLAGS);
        attrs.file &= !libc::ATTR_FILE_LINKCOUNT;
        let entry = attrs.build();
        let parsed = parse_entry(&entry).expect("entry should parse");
        assert_eq!((&*parsed.name, parsed.dev_id, parsed.obj_type), ("main.rs", 7, VREG));
        assert_eq!((parsed.file_id, parsed.file_size), (42, 12));
        assert_eq!((parsed.mtime, parsed.nlink, parsed.dataless), (0, 0, false));

        let mut attrs = Attrs::dir("src", SF_FIRMLINK, 0);
        attrs.dir = 0;
        let entry = attrs.build();
        let parsed = parse_entry(&entry).expect("entry should parse");
        assert_eq!((parsed.file_id, parsed.mount_status, parsed.firmlink), (42, 0, true));
    }

    /// Without its device, type or file id, the scan can't place an entry: reported by name, not
    /// read as 0.
    #[test]
    fn an_entry_without_its_identity_is_unreadable() {
        for left_out in [libc::ATTR_CMN_DEVID, libc::ATTR_CMN_OBJTYPE, libc::ATTR_CMN_FILEID] {
            let mut attrs = Attrs::dir("src", 0, 0);
            attrs.common &= !left_out;
            let entry = attrs.build();
            let unreadable = unreadable(&entry);
            assert_eq!(unreadable.name.as_deref(), Some("src"));
            assert_eq!(unreadable.error.kind(), io::ErrorKind::InvalidData);
        }
    }

    /// ATTR_CMN_ERROR comes right after the bitmap, before the name: an entry the filesystem
    /// failed carries its errno and name, and one that carries 0 is no failure.
    #[test]
    fn an_entry_error_is_read_ahead_of_the_name() {
        let mut attrs = Attrs::file("broken", 0, 0);
        attrs.common = libc::ATTR_CMN_RETURNED_ATTRS | ATTR_CMN_ERROR | libc::ATTR_CMN_NAME;
        attrs.file = 0;
        attrs.error = libc::EIO as u32;
        let entry = attrs.build();
        let unreadable = unreadable(&entry);
        assert_eq!(unreadable.name.as_deref(), Some("broken"));
        assert_eq!(unreadable.error.raw_os_error(), Some(libc::EIO));

        let mut attrs = Attrs::file("fine", 0, 5);
        attrs.common |= ATTR_CMN_ERROR;
        let entry = attrs.build();
        let parsed = parse_entry(&entry).expect("entry should parse");
        assert_eq!((&*parsed.name, parsed.file_id, parsed.file_size), ("fine", 42, 5));
    }

    /// A name reference that points before the reference, past the entry, or at bytes with no NUL
    /// within its length is malformed, not read wherever it points.
    #[test]
    fn a_name_out_of_bounds_is_malformed() {
        let entry = Attrs::file("main.rs", 0, 12).build();
        // The reference follows the length and the bitmap.
        let name_ref = 4 + 20;
        let offset = i32::from_ne_bytes(entry[name_ref..name_ref + 4].try_into().unwrap());
        let bad = |offset: i32, length: u32| {
            let mut entry = entry.clone();
            entry[name_ref..name_ref + 4].copy_from_slice(&offset.to_ne_bytes());
            entry[name_ref + 4..name_ref + 8].copy_from_slice(&length.to_ne_bytes());
            entry
        };
        for entry in [
            bad(-4, 8),
            bad(i32::MIN, 8),
            bad(i32::MAX, 8),
            bad(entry.len() as i32, 1),
            bad(offset, u32::MAX),
            // "main.rs" without its NUL.
            bad(offset, 7),
        ] {
            let unreadable = unreadable(&entry);
            assert!(unreadable.name.is_none());
            assert_eq!(unreadable.error.kind(), io::ErrorKind::InvalidData);
        }
        assert_eq!(
            parse_entry(&bad(offset, 8)).expect("entry should parse").name,
            "main.rs"
        );
    }

    /// An entry cut short inside its bitmap or an attribute is malformed.
    #[test]
    fn a_truncated_entry_is_malformed() {
        let entry = Attrs::file("main.rs", 0, 12).build();
        for len in [0, 4, 10, 24, 30, 60] {
            assert_eq!(unreadable(&entry[..len]).error.kind(), io::ErrorKind::InvalidData);
        }
    }

    #[test]
    fn entries_are_framed_by_their_lengths() {
        let first = Attrs::file("a", 0, 1).build();
        let second = Attrs::dir("b", 0, 0).build();
        let names = |buffer: &[u8], count| -> Vec<String> {
            entries(buffer, count)
                .map(|entry| entry.expect("entry should parse").name.into_owned())
                .collect()
        };
        let batch = [first.as_slice(), &second].concat();
        assert_eq!(names(&batch, 2), ["a", "b"]);
        // A count beyond what the buffer holds ends with the buffer.
        assert_eq!(names(&batch, 5), ["a", "b"]);
        assert_eq!(names(&batch[..first.len() + 2], 2), ["a"]);

        // A length that can't hold itself, or runs past the buffer, ends the batch.
        for length in [0u32, 1, 3, 2 * second.len() as u32 + 1, u32::MAX] {
            let mut bad = second.clone();
            bad[0..4].copy_from_slice(&length.to_ne_bytes());
            let batch = [first.as_slice(), &bad, &second].concat();
            assert_eq!(names(&batch, 3), ["a"], "length {length}");
        }
    }

    /// The firmlink flag and the id `read_dir` gives each subdirectory of `path`, by name.
    fn subdir_ids(path: &str) -> std::collections::HashMap<String, (bool, Option<u64>)> {
        let fd = open_root(Path::new(path)).expect("open");
        let scope = Scope {
            root_dev: std::fs::metadata(path).expect("stat").dev() as i32,
            cross_filesystems: false,
            remote_mounts: RemoteMounts::mounted(),
        };
        let mut buffer = vec![0u8; 64 * 1024];
        let mut ids = std::collections::HashMap::new();
        loop {
            let count = read_entries(&fd, &mut buffer).unwrap_or_else(|e| panic!("getattrlistbulk {path}: {e}"));
            if count == 0 {
                return ids;
            }
            for entry in entries(&buffer, count) {
                // A real listing, ATTR_CMN_ERROR asked for: every entry parses.
                let parsed = entry.unwrap_or_else(|unreadable| panic!("{path}: {unreadable:?}"));
                if parsed.obj_type == VDIR {
                    let id = dir_id(&fd, &parsed, &scope).ok().flatten();
                    ids.insert(parsed.name.to_string(), (parsed.firmlink, id));
                }
            }
        }
    }

    /// The mount table names a mount point as `F_GETPATH` names the directory it's in, which is how
    /// `RemoteMounts` finds a share without asking it. Checked on the local mounts, which name theirs
    /// the same way and won't hang: the data volume's own, `/dev`, and any under a firmlink.
    #[test]
    fn mount_points_are_named_as_their_directories_are() {
        let mut checked = 0;
        for mount in mount_table()
            .iter()
            .filter(|mount| mount.f_flags & libc::MNT_LOCAL as u32 != 0)
        {
            let path = std::ffi::OsString::from_vec(c_chars(&mount.f_mntonname));
            let path = Path::new(&path);
            let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
                continue;
            };
            let Ok(parent) = std::fs::File::open(parent) else {
                continue;
            };
            let mut named = dir_path(&OwnedFd::from(parent)).expect("F_GETPATH");
            if !named.ends_with(b"/") {
                named.push(b'/');
            }
            named.extend_from_slice(name.as_bytes());
            assert_eq!(Path::new(std::ffi::OsStr::from_bytes(&named)), path);
            checked += 1;
        }
        assert!(checked > 0, "no local mount point to check");
    }

    /// A scan that stays on its root's filesystem leaves out a mount point the table shows a share
    /// of another device on, whatever an `fstatat` of it would have said.
    #[test]
    fn a_share_on_another_device_is_left_out_by_the_table() {
        let fd = OwnedFd::from(std::fs::File::open("/System/Volumes").expect("open"));
        let entry = Attrs::dir("Data", 0, libc::DIR_MNTSTATUS_MNTPOINT).build();
        let entry = parse_entry(&entry).expect("entry should parse");
        // A root on the data volume, which keeps its mount point in, as a scan of `/` does.
        let root_dev = std::fs::metadata("/System/Volumes/Data").expect("stat").dev() as i32;
        let scope = |remote_mounts| Scope {
            root_dev,
            cross_filesystems: false,
            remote_mounts,
        };
        assert!(
            mount_point_id(&fd, &entry, &scope(RemoteMounts::default()))
                .unwrap()
                .is_some()
        );
        let share = RemoteMounts(vec![RemoteMount {
            path: b"/System/Volumes/Data".to_vec(),
            dev: root_dev.wrapping_add(1),
        }]);
        assert_eq!(share.device(&fd, &entry), Some(root_dev.wrapping_add(1)));
        assert_eq!(mount_point_id(&fd, &entry, &scope(share)).unwrap(), None);
    }

    #[test]
    fn a_firmlink_and_the_directory_it_leads_to_get_one_id() {
        // Every macOS since 10.15 firmlinks /System/Library/Caches to the data volume's, which a
        // scan of / or /System also reaches under /System/Volumes/Data.
        let (firmlink, id) = subdir_ids("/System/Library")["Caches"];
        assert!(firmlink, "/System/Library/Caches should be a firmlink");
        let (_, data_id) = subdir_ids("/System/Volumes/Data/System/Library")["Caches"];
        assert!(id.is_some());
        assert_eq!(id, data_id);
    }

    /// A folder of its own for a test, under the system's temporary folder, removed when dropped.
    struct TempDir(std::path::PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!("rsdirstat-macos-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir(&path).expect("create a temporary folder");
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// The folders below the root and the files a scan of `root` finds, each sorted, once it has
    /// read everything.
    fn scan_tree(root: &Path) -> (Vec<String>, Vec<(String, u64)>) {
        let (tx, rx) = std::sync::mpsc::channel();
        scan(root, ScanOptions::default(), tx, Arc::default()).expect("scan");
        let (mut dirs, mut files, mut outcome) = (Vec::new(), Vec::new(), None);
        for event in rx {
            match event {
                ScanEvent::Dir {
                    parent,
                    name,
                    files: found,
                    ..
                } => {
                    // The root's parent is 0.
                    if parent != 0 {
                        dirs.push(name);
                    }
                    files.extend(found.into_iter().map(|file| (file.name, file.size)));
                }
                ScanEvent::ScanDone { outcome: done } => outcome = Some(done),
                ScanEvent::ScanStart { .. } => {}
            }
        }
        assert_eq!(outcome, Some(rsdirstat_core::scan::ScanOutcome::Complete));
        dirs.sort();
        files.sort();
        (dirs, files)
    }

    /// Symlinks aren't followed or counted, as the README says: one to a file is no file of the
    /// scan's, and one to a folder, outside the tree or above it, isn't read.
    #[test]
    fn symlinks_are_neither_followed_nor_counted() {
        let outside = TempDir::new("symlinks-outside");
        std::fs::write(outside.0.join("big.bin"), [0u8; 5000]).unwrap();
        let root = TempDir::new("symlinks");
        std::fs::write(root.0.join("file.bin"), [0u8; 100]).unwrap();
        std::fs::create_dir(root.0.join("dir")).unwrap();
        std::fs::write(root.0.join("dir/inner.bin"), [0u8; 10]).unwrap();
        std::os::unix::fs::symlink("file.bin", root.0.join("to-file")).unwrap();
        std::os::unix::fs::symlink(&outside.0, root.0.join("to-outside")).unwrap();
        std::os::unix::fs::symlink("..", root.0.join("dir/to-parent")).unwrap();

        let (dirs, files) = scan_tree(&root.0);
        assert_eq!(dirs, ["dir"]);
        assert_eq!(files, [("file.bin".into(), 100), ("inner.bin".into(), 10)]);
    }

    #[test]
    fn dataless_cloud_placeholder_is_flagged() {
        // A Dropbox/Drive/iCloud file that isn't materialized: full logical size, 0 bytes on disk.
        let entry = Attrs::file("Demo.gdoc", SF_DATALESS, 173).build();
        let parsed = parse_entry(&entry).expect("entry should parse");
        assert_eq!(parsed.name, "Demo.gdoc");
        assert_eq!(parsed.file_size, 173, "logical size still parsed");
        assert!(parsed.dataless, "SF_DATALESS must mark the entry dataless");
    }

    #[test]
    fn materialized_file_is_not_dataless() {
        let entry = Attrs::file("main.rs", 0, 12).build();
        let parsed = parse_entry(&entry).expect("entry should parse");
        assert_eq!(parsed.file_size, 12);
        assert!(!parsed.dataless);
    }
}
