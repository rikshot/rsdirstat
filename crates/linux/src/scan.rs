use std::collections::HashSet;
use std::ffi::CStr;
use std::num::NonZeroUsize;
use std::os::unix::io::AsRawFd;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use anyhow::{Context, Result};
use libc::{
    AT_STATX_DONT_SYNC, DT_DIR, DT_REG, DT_UNKNOWN, STATX_INO, STATX_MNT_ID, STATX_MODE, STATX_MTIME, STATX_NLINK,
    STATX_SIZE, STATX_TYPE, statx as Statx,
};
use rsdirstat_core::scan::{
    DirJob, DirSink, ScanEvent, ScanOptions, Started, UnixDir, cpu_count, node_id, open_root, run_scan,
};

use crate::mountinfo::Mount;

/// What a file's entry needs: its size, its mtime, and its link count and inode (for hardlink
/// dedup).
const FILE_STATX_MASK: u32 = STATX_SIZE | STATX_MTIME | STATX_NLINK | STATX_INO;
/// What a directory's entry needs: its identity (with the device, always reported) and its mount.
const DIR_STATX_MASK: u32 = STATX_INO | STATX_MNT_ID;

/// The device an entry is on.
fn device(sx: &Statx) -> u64 {
    libc::makedev(sx.stx_dev_major, sx.stx_dev_minor)
}

/// A directory's node id: its inode with its device. From the directory's own `statx` rather than
/// the entry's `d_ino`, which for a mount point is the directory it covers, so a bind mount gets
/// the same id as the directory it shows and is read only once.
fn dir_id(sx: &Statx) -> u64 {
    node_id(device(sx), sx.stx_ino)
}

/// Which mounted filesystem an entry is on, for staying on the root's: its mount id, or, on kernels
/// before 5.8, which don't report one, its device (as `du -x` compares, so there a btrfs subvolume
/// counts as another filesystem).
fn filesystem(sx: &Statx) -> u64 {
    if sx.stx_mask & STATX_MNT_ID != 0 {
        sx.stx_mnt_id
    } else {
        device(sx)
    }
}

/// Whether `sx` is a directory where something is mounted when it's looked into, but isn't yet: an
/// NFS export crossing into another of the server's filesystems, an SMB DFS link, a FUSE submount.
/// It is reported on the filesystem it is on, so it would pass for the root's; opening it would
/// mount the other one.
fn is_automount_point(sx: &Statx) -> bool {
    sx.stx_attributes & libc::STATX_ATTR_AUTOMOUNT as u64 != 0
}

/// `statx` the entry `name` of `dirfd`, from cached attributes where the filesystem keeps them.
/// Through the raw syscall, which unlike glibc's wrapper needs no glibc 2.28.
fn statx(dirfd: i32, name: &CStr, flags: libc::c_int, mask: u32) -> std::io::Result<Statx> {
    // SAFETY: `struct statx` is integers, `statx_timestamp`s of integers, and padding arrays of
    // integers, for all of which all zeroes is a valid value.
    let mut buf: Statx = unsafe { std::mem::zeroed() };
    // SAFETY: statx(2) takes `(int dirfd, const char *pathname, int flags, unsigned int mask, struct
    // statx *statxbuf)`, and each argument passes through `syscall` as that type: `name` is
    // NUL-terminated and outlives the call, and `buf` is a `struct statx` of ours, which the kernel
    // fills and writes no more than the size of.
    let ret = unsafe {
        libc::syscall(
            libc::SYS_statx,
            dirfd,
            name.as_ptr(),
            flags | AT_STATX_DONT_SYNC,
            mask,
            &mut buf as *mut Statx,
        )
    };
    if ret == 0 {
        Ok(buf)
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// `statx` the entry `name` of `dirfd`. A directory that is a mount point reports the mounted
/// filesystem's root, without triggering an automount.
fn statx_path(dirfd: i32, name: &CStr, mask: u32) -> std::io::Result<Statx> {
    statx(dirfd, name, libc::AT_SYMLINK_NOFOLLOW | libc::AT_NO_AUTOMOUNT, mask)
}

/// `statx` the open file `fd`.
fn statx_fd(fd: i32, mask: u32) -> std::io::Result<Statx> {
    statx(fd, c"", libc::AT_EMPTY_PATH, mask)
}

/// The kernel's pseudo filesystems, by type. Their files take no disk space, and the sizes they
/// report are no data on any disk: /proc/kcore's is the kernel's address space (128 TiB on x86-64),
/// every sysfs attribute's a page, and a PCI device's `resource` files' the device's memory windows.
const PSEUDO_FILESYSTEMS: [&str; 15] = [
    "proc",
    "sysfs",
    "debugfs",
    "tracefs",
    "securityfs",
    "cgroup",
    "cgroup2",
    "bpf",
    "pstore",
    "configfs",
    "efivarfs",
    "binfmt_misc",
    "selinuxfs",
    "smackfs",
    "resctrl",
];

/// The mounts of pseudo filesystems, as `filesystem` tells mounts apart: by mount id, and by device
/// for kernels without one.
#[derive(Default)]
struct PseudoMounts {
    ids: HashSet<u64>,
    devices: HashSet<u64>,
}

impl PseudoMounts {
    /// The pseudo filesystems mounted now (see `mountinfo`).
    fn mounted() -> Self {
        let mut mounts = Self::default();
        let Ok(table) = std::fs::read_to_string("/proc/self/mountinfo") else {
            return mounts;
        };
        for mount in table.lines().filter_map(Mount::parse) {
            if PSEUDO_FILESYSTEMS.contains(&mount.fs_type) {
                mounts.ids.insert(mount.id);
                mounts.devices.insert(libc::makedev(mount.device.0, mount.device.1));
            }
        }
        mounts
    }

    /// Whether `sx` is on one of them.
    fn holds(&self, sx: &Statx) -> bool {
        if sx.stx_mask & STATX_MNT_ID != 0 {
            self.ids.contains(&sx.stx_mnt_id)
        } else {
            self.devices.contains(&device(sx))
        }
    }
}

/// Worker threads per CPU by default. A scan of files not yet cached waits on the disk, and more
/// requests in flight hide that: on a Ryzen 9 5900HS with an NVMe drive, the ext4 root scans cold
/// in 0.39 s with 32 threads against 0.58 s with 16, while warm 32 cost 0.02 s (0.14 s, 0.12 s).
const THREADS_PER_CPU: usize = 2;

/// Scan `root`, stopping promptly once `cancel` is set (the server sets it when it shuts down
/// mid-scan).
pub fn scan(
    root: &Path,
    options: ScanOptions,
    tx: std::sync::mpsc::Sender<ScanEvent>,
    cancel: Arc<AtomicBool>,
) -> Result<()> {
    let path = std::fs::canonicalize(root).with_context(|| format!("can't scan {}", root.display()))?;
    let fd = open_root(&path).with_context(|| format!("can't open {}", path.display()))?;
    let sx = statx_fd(fd.as_raw_fd(), DIR_STATX_MASK).with_context(|| format!("can't statx {}", path.display()))?;
    let root_filesystem = filesystem(&sx);
    // Crossing into other filesystems, the pseudo ones it doesn't enter.
    let crossing = options.cross_filesystems.then(PseudoMounts::mounted);
    let root = UnixDir::Root(Arc::new(fd));
    run_scan(
        Started::new(path, tx),
        root,
        dir_id(&sx),
        cancel,
        options
            .threads
            .map_or_else(|| cpu_count() * THREADS_PER_CPU, NonZeroUsize::get),
        move |dir, buffer, sink| read_dir(dir, buffer, sink, root_filesystem, crossing.as_ref()),
    )?;
    Ok(())
}

/// Read one directory with raw `getdents64`, then `statx` each file for its size and mtime, and
/// each subdirectory for its identity and mount. `crossing` is set when the scan descends into other
/// filesystems, with the pseudo ones it leaves out.
fn read_dir(
    dir: &DirJob<UnixDir>,
    buffer: &mut [u8],
    sink: &mut DirSink<'_, UnixDir>,
    root_filesystem: u64,
    crossing: Option<&PseudoMounts>,
) {
    let Some(fd) = dir.open(sink) else { return };
    let dir_fd = fd.as_raw_fd();
    // An entry that can't be looked at: in a directory that can be listed but not searched (`r--`),
    // none can, for lack of permission; another user's FUSE mount refuses even root, and one whose
    // daemon is gone isn't connected.
    let stat_failed = |sink: &DirSink<'_, UnixDir>, name: &CStr, error: std::io::Error| {
        sink.entry_failed(&error, format_args!("statx {}", name.to_string_lossy()));
    };
    // getdents64 takes the size as an unsigned int.
    let size = libc::c_uint::try_from(buffer.len()).unwrap_or(libc::c_uint::MAX);
    loop {
        // SAFETY: getdents64(2) takes `(unsigned int fd, struct linux_dirent64 *dirp, unsigned int
        // count)`, and each argument passes through `syscall` as that type: `dir_fd` is the open
        // directory's (and not negative), and the kernel writes at most `size` bytes to `buffer`,
        // which holds at least that many.
        let nread = unsafe {
            libc::syscall(
                libc::SYS_getdents64,
                dir_fd,
                buffer.as_mut_ptr() as *mut libc::c_void,
                size,
            )
        };
        let nread = match usize::try_from(nread) {
            Ok(0) => break,
            Ok(nread) => nread,
            Err(_) => {
                sink.list_failed(&std::io::Error::last_os_error(), "getdents64");
                break;
            }
        };

        for Dirent { name, d_type } in dirents(buffer, nread) {
            if matches!(name.to_bytes(), b"." | b"..") {
                continue;
            }
            // Linux names are bytes, not necessarily UTF-8 (an old Latin-1 archive, say). Such an
            // entry is still counted, under a lossy name for display; it's opened by its real one.
            let display_name = name.to_string_lossy();

            // Some filesystems leave the type unknown (DT_UNKNOWN). Resolve it with a statx that
            // also asks for everything a file or directory needs, so either costs one statx.
            let (entry_type, stat) = if d_type == DT_UNKNOWN {
                let mask = STATX_TYPE | STATX_MODE | FILE_STATX_MASK | DIR_STATX_MASK;
                let sx = match statx_path(dir_fd, name, mask) {
                    Ok(sx) => sx,
                    Err(error) => {
                        stat_failed(sink, name, error);
                        continue;
                    }
                };
                match sx.stx_mode as u32 & libc::S_IFMT {
                    libc::S_IFDIR => (DT_DIR, Some(sx)),
                    libc::S_IFREG => (DT_REG, Some(sx)),
                    _ => continue,
                }
            } else {
                (d_type, None)
            };

            match entry_type {
                DT_DIR => {
                    // By name, so a mount point outside the root's filesystem is skipped without
                    // being opened. The directory is opened only when a worker gets to it.
                    let sx = match stat.map_or_else(|| statx_path(dir_fd, name, DIR_STATX_MASK), Ok) {
                        Ok(sx) => sx,
                        Err(error) => {
                            stat_failed(sink, name, error);
                            continue;
                        }
                    };
                    let foreign = filesystem(&sx) != root_filesystem;
                    let left_out = match crossing {
                        // Even across filesystems, not into the kernel's pseudo ones (/proc, /sys, ...).
                        Some(pseudo) => foreign && pseudo.holds(&sx),
                        None => foreign || is_automount_point(&sx),
                    };
                    if left_out {
                        continue;
                    }
                    let child = UnixDir::Child(Arc::clone(&fd), name.to_owned());
                    sink.dir(dir_id(&sx), &display_name, child);
                }
                DT_REG => match stat.map_or_else(|| statx_path(dir_fd, name, FILE_STATX_MASK), Ok) {
                    Ok(sx) => {
                        // Hardlink identity: the file's own inode with its device, as `du` uses. Not
                        // the entry's `d_ino`, which a FUSE filesystem may leave the same unknown
                        // value for every entry, collapsing every hardlinked file into one.
                        let hardlink = (sx.stx_nlink > 1).then(|| node_id(device(&sx), sx.stx_ino));
                        sink.file(display_name, sx.stx_size, sx.stx_mtime.tv_sec, hardlink);
                    }
                    Err(error) => stat_failed(sink, name, error),
                },
                _ => {}
            }
        }

        if !sink.checkpoint() {
            break;
        }
    }
}

/// The size of a `linux_dirent64` before its name: `d_ino` (8 bytes), `d_off` (8), `d_reclen` (2)
/// and `d_type` (1).
const DIRENT_HEADER: usize = 19;

/// One entry of a `getdents64` listing.
struct Dirent<'a> {
    name: &'a CStr,
    /// Its type, `DT_UNKNOWN` if the filesystem doesn't say.
    d_type: u8,
}

/// The entries `getdents64` put in the first `len` bytes of `buffer`: `linux_dirent64` records,
/// each `d_reclen` bytes long, a NUL-terminated name after its header. The kernel frames them, so a
/// length too short for a header and a name, or one that runs past `len`, can only be a misreading:
/// the batch ends there rather than read on from a guess. A record whose name has no NUL is skipped.
fn dirents(buffer: &[u8], len: usize) -> impl Iterator<Item = Dirent<'_>> {
    let mut rest = &buffer[..len.min(buffer.len())];
    std::iter::from_fn(move || {
        loop {
            let header = rest.get(..DIRENT_HEADER)?;
            let reclen = usize::from(u16::from_ne_bytes([header[16], header[17]]));
            let d_type = header[18];
            let record = rest.get(..reclen).filter(|_| reclen > DIRENT_HEADER)?;
            rest = &rest[reclen..];
            if let Ok(name) = CStr::from_bytes_until_nul(&record[DIRENT_HEADER..]) {
                return Some(Dirent { name, d_type });
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `linux_dirent64` record for `name`, `extra` NULs of padding after its own.
    fn record(name: &[u8], d_type: u8, extra: usize) -> Vec<u8> {
        let mut record = Vec::new();
        record.extend_from_slice(&42u64.to_ne_bytes()); // d_ino
        record.extend_from_slice(&0i64.to_ne_bytes()); // d_off
        record.extend_from_slice(&0u16.to_ne_bytes()); // d_reclen, backfilled
        record.push(d_type);
        record.extend_from_slice(name);
        record.resize(record.len() + 1 + extra, 0);
        let reclen = record.len() as u16;
        record[16..18].copy_from_slice(&reclen.to_ne_bytes());
        record
    }

    /// The names and types `dirents` finds in the first `len` bytes of `buffer`.
    fn listed(buffer: &[u8], len: usize) -> Vec<(String, u8)> {
        dirents(buffer, len)
            .map(|dirent| (dirent.name.to_string_lossy().into_owned(), dirent.d_type))
            .collect()
    }

    #[test]
    fn dirents_are_framed_by_their_lengths() {
        let batch = [
            record(b".", DT_DIR, 4),
            record(b"src", DT_DIR, 4),
            record(b"main.rs", DT_REG, 0),
            record(b"odd", DT_UNKNOWN, 0),
        ]
        .concat();
        let all = [(".", DT_DIR), ("src", DT_DIR), ("main.rs", DT_REG), ("odd", DT_UNKNOWN)]
            .map(|(name, d_type)| (name.to_string(), d_type));
        assert_eq!(listed(&batch, batch.len()), all);
        // Only the bytes the kernel returned are read, and a record cut short ends them.
        let two = record(b".", DT_DIR, 4).len() + record(b"src", DT_DIR, 4).len();
        assert_eq!(listed(&batch, two), all[..2]);
        assert_eq!(listed(&batch, two + 10), all[..2]);
        assert_eq!(listed(&batch, batch.len() + 100), all);
        assert!(listed(&batch, 0).is_empty());
    }

    /// A length too short for a header and a name, or that runs past the batch, ends it: never a
    /// panic, nor a read of the next record from the middle of this one.
    #[test]
    fn a_record_length_that_cannot_frame_ends_the_batch() {
        let good = record(b"src", DT_DIR, 0);
        for reclen in [0, 1, DIRENT_HEADER as u16, 500, u16::MAX] {
            let mut bad = record(b"main.rs", DT_REG, 0);
            bad[16..18].copy_from_slice(&reclen.to_ne_bytes());
            let batch = [good.as_slice(), &bad, &good].concat();
            assert_eq!(
                listed(&batch, batch.len()),
                [("src".to_string(), DT_DIR)],
                "d_reclen {reclen}"
            );
        }
    }

    /// A name without its NUL is skipped, and the records after it still read.
    #[test]
    fn a_name_without_its_nul_is_skipped() {
        let mut bad = record(b"main.rs", DT_REG, 0);
        bad.pop();
        let reclen = bad.len() as u16;
        bad[16..18].copy_from_slice(&reclen.to_ne_bytes());
        let batch = [bad, record(b"src", DT_DIR, 0)].concat();
        assert_eq!(listed(&batch, batch.len()), [("src".to_string(), DT_DIR)]);
    }

    /// A folder of its own for a test, under the system's temporary folder, removed when dropped.
    struct TempDir(std::path::PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!("rsdirstat-linux-{name}-{}", std::process::id()));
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

    /// /proc is a pseudo filesystem; the root's isn't.
    #[test]
    fn pseudo_filesystems_are_known_by_their_mounts() {
        let pseudo = PseudoMounts::mounted();
        let stat = |path: &CStr| statx(libc::AT_FDCWD, path, 0, DIR_STATX_MASK).unwrap();
        assert!(pseudo.holds(&stat(c"/proc")));
        assert!(!pseudo.holds(&stat(c"/")));
    }
}
