//! What the scans of every platform share: the worker threads, the work queue, each directory's
//! bookkeeping, and which failures to read one are expected. A platform crate supplies only how to
//! open the root and how to read one directory ([`run_scan`]'s `read_dir`), reporting each entry,
//! and each failure, to a [`DirSink`].
//!
//! The two Unix scanners, Linux's and macOS's, also share how they open directories, which is here
//! too, built only on Unix: `open_root`, which first raises the process's descriptor limit, and
//! `UnixDir` with `DirJob::open`, which opens each directory only once a worker takes it.

use std::any::Any;
use std::borrow::Cow;
use std::fmt::{self, Display};
use std::hash::BuildHasherDefault;
use std::io::{self, ErrorKind};
use std::num::NonZeroUsize;
use std::panic::{self, AssertUnwindSafe};
use std::path::{MAIN_SEPARATOR, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread;
use std::time::Duration;

use dashmap::DashSet;

use crate::tree::NodeIdHasher;

/// A set of node ids shared by the workers. Hashed as a `NodeMap`'s keys are, by passing the id
/// through: [`node_id`] has already mixed its bits, and SipHash on every directory and hardlink
/// found would be work for nothing.
type NodeSet = DashSet<u64, BuildHasherDefault<NodeIdHasher>>;

/// What a scan reports, in order: `ScanStart`, then the entries, then `ScanDone`. In-process only;
/// nothing here goes over the wire.
#[derive(Clone, Debug)]
pub enum ScanEvent {
    /// The first event, with the scan root as people see it: canonical, and on Windows without the
    /// `\\?\` prefix (see `plain_path`). The tree joins its directories' names onto it.
    ScanStart { root: PathBuf },
    /// A directory with its files, sent once it has been read: after its parent, before its
    /// subdirectories. Its own size is the total of `files`. `mtime` is the newest of all its
    /// files', including the empty ones, which `files` leaves out.
    Dir {
        id: u64,
        parent: u64,
        name: String,
        mtime: i64,
        files: Vec<ScannedFile>,
    },
    /// The last event: nothing follows it, even from a worker still stuck inside a directory after
    /// a cancelled or stalled scan.
    ScanDone { outcome: ScanOutcome },
}

/// A file of non-zero size in a `ScanEvent::Dir`.
#[derive(Clone, Debug)]
pub struct ScannedFile {
    pub name: String,
    pub size: u64,
    pub mtime: i64,
}

impl ScannedFile {
    /// The total size of `files`: their directory's own size.
    pub fn total(files: &[ScannedFile]) -> u64 {
        files.iter().fold(0u64, |total, file| total.saturating_add(file.size))
    }
}

/// A directory's files as its `Dir` reports them: the non-empty ones, and the newest mtime of all.
#[derive(Clone, Debug, Default)]
pub struct DirFiles {
    pub mtime: i64,
    pub files: Vec<ScannedFile>,
}

impl DirFiles {
    /// A file of `size` bytes, modified at `mtime` (Unix seconds).
    pub fn add(&mut self, name: impl Into<String>, size: u64, mtime: i64) {
        self.date(mtime);
        if size > 0 {
            self.files.push(ScannedFile {
                name: name.into(),
                size,
                mtime,
            });
        }
    }

    /// A file modified at `mtime` whose bytes count elsewhere: a hardlink's name after the first.
    /// It is still a file of this directory, as new as it is.
    pub fn date(&mut self, mtime: i64) {
        self.mtime = self.mtime.max(mtime);
    }
}

/// Combine a `(device, inode)` pair into a stable node id. Inodes are only unique within a single
/// filesystem, so a cross-filesystem scan (`--all`) can see the same inode number on two devices;
/// mixing the device in keeps node identity distinct across mounts (and stops one directory from
/// being wrongly skipped or overwriting another). Never 0, the parent-of-root sentinel.
pub fn node_id(dev: u64, ino: u64) -> u64 {
    // splitmix64 finalizer over the inode combined with a golden-ratio-scaled device.
    let mut x = ino.wrapping_add(dev.wrapping_mul(0x9E37_79B9_7F4A_7C15));
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^= x >> 31;
    x.max(1)
}

#[cfg(unix)]
fn raise_fd_limit() {
    // The scanner keeps a descriptor open for every directory with subdirectories still queued (see
    // `UnixDir`), which can outgrow the default soft limit (256 on macOS) on a deep or wide tree.
    // Raise it to the hard limit.
    let mut rlim = libc::rlimit::default();
    // SAFETY: `rlim` is a live, writable `rlimit`, the one thing getrlimit writes through.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut rlim) } != 0 {
        eprintln!("getrlimit(RLIMIT_NOFILE) failed: {}", io::Error::last_os_error());
        return;
    }
    if rlim.rlim_cur >= rlim.rlim_max && rlim.rlim_max != libc::RLIM_INFINITY {
        return;
    }
    rlim.rlim_cur = rlim.rlim_max;
    // SAFETY: `rlim` is an initialized `rlimit`, which setrlimit only reads.
    if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &rlim) } == 0 {
        return;
    }
    // macOS rejects rlim_cur == RLIM_INFINITY and caps it at the per-process ceiling, so the
    // raise above silently fails there and leaves the 256 default in place. Retry with the
    // kernel's actual limit (kern.maxfilesperproc) instead of giving up.
    #[cfg(target_os = "macos")]
    {
        let mut open_max: libc::c_int = 0;
        let mut size = std::mem::size_of::<libc::c_int>();
        // SAFETY: the name is a NUL-terminated literal; `oldp` points to a `c_int` and `oldlenp` to
        // its size, so the kernel writes no more than that one integer (and its length back); no
        // new value is set (`newp` null, `newlen` 0).
        let read = unsafe {
            libc::sysctlbyname(
                c"kern.maxfilesperproc".as_ptr(),
                (&raw mut open_max).cast::<libc::c_void>(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        if read == 0 && open_max > 0 {
            rlim.rlim_cur = open_max as libc::rlim_t;
            // SAFETY: as above, `rlim` is an initialized `rlimit`, only read.
            if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &rlim) } == 0 {
                return;
            }
        }
    }
    eprintln!("setrlimit(RLIMIT_NOFILE) failed: {}", io::Error::last_os_error());
}

/// Open the root of a Unix scan, first raising the process's descriptor limit for the scan (see
/// `UnixDir`).
#[cfg(unix)]
pub fn open_root(path: &Path) -> std::io::Result<std::os::fd::OwnedFd> {
    use std::os::unix::fs::OpenOptionsExt;
    raise_fd_limit();
    let dir = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY)
        .open(path)?;
    Ok(dir.into())
}

/// A directory in a Unix scan's queue. A subdirectory is opened only once a worker takes it, by
/// name in its parent, which stays open until then. Opening each one as soon as it's found would
/// hold a descriptor for every queued directory, which a wide tree can push past the process's
/// limit; every directory that then failed to open would be left out without a word.
#[cfg(unix)]
#[derive(Debug)]
pub enum UnixDir {
    /// The scan root, opened up front so that a root that can't be opened fails the scan.
    Root(Arc<std::os::fd::OwnedFd>),
    /// A subdirectory: its open parent, and its name there.
    Child(Arc<std::os::fd::OwnedFd>, std::ffi::CString),
}

#[cfg(unix)]
impl DirJob<UnixDir> {
    /// Open the directory, or `None` if it can't be opened, which leaves it out (see
    /// [`DirSink::entry_failed`]).
    pub fn open(&self, sink: &mut DirSink<'_, UnixDir>) -> Option<Arc<std::os::fd::OwnedFd>> {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        let (parent, name) = match &self.handle {
            UnixDir::Root(fd) => return Some(Arc::clone(fd)),
            UnixDir::Child(parent, name) => (parent, name),
        };
        // SAFETY: `parent` is an open descriptor, kept open by the `Arc` held for the call, and
        // `name` a NUL-terminated `CString` that outlives it; openat takes no other pointer.
        let fd = unsafe {
            libc::openat(
                parent.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd >= 0 {
            // SAFETY: openat just returned this descriptor, open and owned by nothing else, so the
            // `OwnedFd` is its only owner and the only one to close it.
            return Some(Arc::new(unsafe { OwnedFd::from_raw_fd(fd) }));
        }
        sink.open_failed(&std::io::Error::last_os_error(), "can't open it");
        None
    }
}

/// Whether failing to open or look at an entry with `error` leaves it out quietly: there's no
/// permission to, it has gone or been replaced since it was listed (by a file, or by a symlink, which
/// isn't followed out of the tree), or nothing of it is on this machine (a macOS cloud folder not
/// fetched, which fails with EDEADLK, or a FUSE filesystem whose daemon is gone).
fn is_left_out_quietly(error: &io::Error) -> bool {
    #[cfg(unix)]
    if error.raw_os_error() == Some(libc::ELOOP) {
        return true;
    }
    matches!(
        error.kind(),
        ErrorKind::PermissionDenied
            | ErrorKind::NotFound
            | ErrorKind::NotADirectory
            | ErrorKind::Deadlock
            | ErrorKind::NotConnected
    )
}

/// `path` as people see it, and as Explorer takes it: without the `\\?\` prefix of the verbatim
/// paths `canonicalize` gives on Windows, which scans keep for opening paths over `MAX_PATH`.
/// `\\?\C:\x` is `C:\x`, and `\\?\UNC\server\share\x` is `\\server\share\x`; a path with no plainer
/// form (`\\?\Volume{GUID}\`) is left as it is.
pub fn plain_path(path: &Path) -> Cow<'_, Path> {
    let Some(rest) = path.to_str().and_then(|path| path.strip_prefix(r"\\?\")) else {
        return path.into();
    };
    if let Some(unc) = rest.strip_prefix(r"UNC\") {
        return PathBuf::from(format!(r"\\{unc}")).into();
    }
    match rest.as_bytes() {
        [drive, b':', ..] if drive.is_ascii_alphabetic() => PathBuf::from(rest).into(),
        _ => path.into(),
    }
}

/// The scan root's name as shown in the breadcrumb: its last component, or the whole path for a
/// filesystem root (`/`, `C:\`).
pub fn root_name(path: &Path) -> String {
    path.file_name().map_or_else(
        || plain_path(path).display().to_string(),
        |name| name.to_string_lossy().into_owned(),
    )
}

/// How many CPUs this machine has, the most worker threads a scan can keep busy.
pub fn cpu_count() -> usize {
    thread::available_parallelism().map_or(4, |n| n.get())
}

/// What the user chose about a scan.
#[derive(Clone, Copy, Debug, Default)]
pub struct ScanOptions {
    /// Descend into other filesystems mounted inside the scanned tree. Not into the Linux kernel's
    /// pseudo filesystems (/proc, /sys, ...), whose files hold nothing on any disk; and on Windows,
    /// where a volume mounted in a folder is a reparse point like a junction, not into those either.
    pub cross_filesystems: bool,
    /// How many worker threads to scan with, instead of the platform's default.
    pub threads: Option<NonZeroUsize>,
    /// On Windows, when to read NTFS's file index (the MFT) instead of walking the folders.
    pub mft: Mft,
}

/// When a Windows scan reads NTFS's file index (the MFT), which needs administrator rights, instead
/// of walking the folders. Elsewhere there is none, and every scan walks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mft {
    /// For a whole NTFS drive, where it can be read; any other scan walks. Reading takes seconds
    /// however little of the drive is scanned, but for all of it is several times faster.
    #[default]
    Auto,
    /// Never: always walk.
    Off,
    /// For any folder, failing where it can't be read instead of walking. For comparing the two ways.
    Require,
}

/// Size of each worker's buffer for directory reads. Measured from 16 KiB to 1 MiB, it makes no
/// difference on Linux (`getdents64`) or macOS (`getattrlistbulk`). On Windows the file system
/// filters pay for a large buffer on every listing call: C:\Windows scans about 10% faster with
/// 64 KiB than with 1 MiB on one thread, 6% on 16.
const READ_BUFFER_SIZE: usize = 64 * 1024;

/// A worker's buffer for directory reads, aligned to 8 bytes, which a `Vec<u8>` doesn't promise.
/// The records the platforms' listing calls write into it hold 4- and 8-byte integers, and
/// Windows' `NtQueryDirectoryFile` (under `GetFileInformationByHandleEx`) asks for a buffer aligned
/// for them; std's own directory reads use 8.
#[repr(C, align(8))]
struct ReadBuffer([u8; READ_BUFFER_SIZE]);

/// How long the scan may go without any progress before it is treated as stuck. Every read from the
/// OS and every few entries count as progress, so only a syscall blocked this long on every busy
/// worker (a dead network mount, typically) trips it, not a merely slow or huge directory. Long
/// enough for storage that is only waking up: a disk spinning up from standby, a NAS waking from
/// hibernation, a network share reconnecting, which take seconds before the first read returns.
pub const STALL_TIMEOUT: Duration = Duration::from_secs(30);

/// How many entries a worker reports between recordings of progress. A huge directory on slow
/// storage takes a syscall per entry (a `statx`, or opening a subdirectory), so a read from the OS
/// can return far more entries than the stall timeout has time for; counting entries keeps it
/// showing progress. Batched so the workers don't contend on the shared counter for every one.
const ENTRIES_PER_PROGRESS: u32 = 64;

/// How often the waiting caller samples progress and the cancel flag.
const POLL_INTERVAL: Duration = Duration::from_millis(200);

/// When `run_scan` gives up on a scan that makes no progress, and how often it looks. Outside the
/// tests always the constants above; a test needs a stall to come well within half a minute, and a
/// poll interval it chooses, long to show that a wakeup and not a poll ended a wait, or short so
/// the caller's flag is seen at once, rather than racing the scan's own fifth of a second.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Timing {
    /// No progress for this long is a stall.
    pub(crate) stall_timeout: Duration,
    /// How often the waiter samples progress and the caller's cancel flag.
    pub(crate) poll_interval: Duration,
}

impl Timing {
    pub(crate) const DEFAULT: Self = Self {
        stall_timeout: STALL_TIMEOUT,
        poll_interval: POLL_INTERVAL,
    };
}

/// A scan that has begun: its `ScanStart` sent, and its root and channel ready for the rest.
#[derive(Debug)]
pub struct Started {
    root: PathBuf,
    tx: Sender<ScanEvent>,
}

impl Started {
    /// Begin the scan of `root` (canonical), sending its `ScanStart` to `tx`.
    pub fn new(root: PathBuf, tx: Sender<ScanEvent>) -> Self {
        let _ = tx.send(ScanEvent::ScanStart {
            root: plain_path(&root).into_owned(),
        });
        Self { root, tx }
    }

    /// The root, as given: on Windows, still verbatim.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Where the scan's events go.
    pub fn tx(&self) -> &Sender<ScanEvent> {
        &self.tx
    }
}

/// One directory waiting to be read.
#[derive(Debug)]
pub struct DirJob<H> {
    /// The directory, open or ready to open (see `UnixDir`); dropped once it has been read.
    pub handle: H,
    pub name: String,
    id: u64,
    parent_id: u64,
    /// The full path of the directory it was found in, shared with its siblings: its own is built
    /// from it only once a worker takes it (see `write_path`), rather than for every subdirectory
    /// found. For the root, its own.
    base: Arc<str>,
}

impl<H> DirJob<H> {
    /// Put the directory's full path in `path`, in place of what it held. For reporting a directory
    /// that is stuck or can't be read; the platforms open directories through their own handles.
    fn write_path(&self, path: &mut String) {
        path.clear();
        if self.parent_id == 0 {
            path.push_str(&self.base);
        } else {
            path.push_str(self.base.trim_end_matches(MAIN_SEPARATOR));
            path.push(MAIN_SEPARATOR);
            path.push_str(&self.name);
        }
    }
}

/// How a scan ended, as `ScanDone` reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScanOutcome {
    /// Every reachable directory was read.
    Complete,
    /// The caller's cancel flag was set; the results are partial.
    Cancelled,
    /// No progress for [`STALL_TIMEOUT`]; the stuck directories were reported and the results are
    /// partial.
    Stalled,
    /// Every reachable directory was visited, but some couldn't be read in full (an I/O error, a
    /// network share dropping mid-listing): the errors were reported, and the results are partial.
    Incomplete,
}

/// Walk the tree under the root of `scan`, already opened as `handle` and identified as `id`, on
/// `threads` worker threads, sending a `Dir` per directory carrying its files, then `ScanDone` with
/// how the scan ended.
///
/// `read_dir` reads one directory: it reports every entry to the [`DirSink`] and calls
/// [`DirSink::checkpoint`] after each read from the OS, stopping when it returns false. It reads
/// into the buffer it is given, the worker's own: 64 KiB, its start aligned to 8 bytes. What it
/// can't open, look at or list it reports there too, which decides what is left out quietly and
/// what makes the scan [`ScanOutcome::Incomplete`].
///
/// Returns once the walk finishes, the `cancel` flag is set (seen within a fifth of a second), or the
/// scan stalls ([`STALL_TIMEOUT`]). `ScanDone` is sent last, and the channel is dropped on return,
/// so the receiver's closes then. Workers are detached rather than joined so that one blocked in a
/// syscall can't hold the scan open; whatever it finds afterwards is dropped.
///
/// The scan goes on with fewer threads if the system won't start them all, and fails only if it
/// won't start one: then the channel closes after `ScanStart` without a `ScanDone`.
pub fn run_scan<H, F>(
    scan: Started,
    handle: H,
    id: u64,
    cancel: Arc<AtomicBool>,
    threads: usize,
    read_dir: F,
) -> io::Result<()>
where
    H: Send + 'static,
    F: Fn(&DirJob<H>, &mut [u8], &mut DirSink<'_, H>) + Send + Sync + 'static,
{
    run_scan_timed(scan, handle, id, cancel, threads, Timing::DEFAULT, read_dir)
}

/// [`run_scan`], stalling and polling as `timing` says.
pub(crate) fn run_scan_timed<H, F>(
    scan: Started,
    handle: H,
    id: u64,
    cancel: Arc<AtomicBool>,
    threads: usize,
    timing: Timing,
    read_dir: F,
) -> io::Result<()>
where
    H: Send + 'static,
    F: Fn(&DirJob<H>, &mut [u8], &mut DirSink<'_, H>) + Send + Sync + 'static,
{
    let Started { root, tx } = scan;
    let root = DirJob {
        handle,
        name: root_name(&root),
        id,
        parent_id: 0,
        base: root.display().to_string().into(),
    };
    let shared = Arc::new(Shared {
        queue: WorkQueue::new(cancel),
        tx: RwLock::new(Some(tx)),
        visited_dirs: NodeSet::from_iter([root.id]),
        visited_files: NodeSet::default(),
        failed: AtomicBool::new(false),
    });
    shared.queue.push(vec![root]);

    let threads = threads.max(1);
    let active: Arc<[Mutex<String>]> = (0..threads).map(|_| Mutex::default()).collect();
    let read_dir = Arc::new(read_dir);
    // Named, so a panic's message, a debugger or a profiler says which thread is a scan's.
    start_workers(threads, |index| {
        let shared = Arc::clone(&shared);
        let read_dir = Arc::clone(&read_dir);
        let active = Arc::clone(&active);
        thread::Builder::new()
            .name(format!("scan-{index}"))
            .spawn(move || run_worker(&shared, &*read_dir, &active[index]))
            .map(drop)
    })?;

    let outcome = match shared.queue.wait(timing, || {
        eprintln!("Stuck directories:");
        for path in active.iter() {
            let path = path.lock().unwrap();
            if !path.is_empty() {
                eprintln!("  {}", plain_path(Path::new(&*path)).display());
            }
        }
    }) {
        // Read from after the last `finish_one`, which a worker calls after reporting a failure.
        ScanOutcome::Complete if shared.failed.load(Ordering::Relaxed) => ScanOutcome::Incomplete,
        outcome => outcome,
    };
    // Taken under the write lock, so no worker is still sending once `ScanDone` goes out, and none
    // can send after it.
    if let Some(tx) = shared.tx.write().unwrap().take() {
        let _ = tx.send(ScanEvent::ScanDone { outcome });
    }
    // A worker still stuck in a syscall after a stall keeps `shared` alive until it returns; let it
    // hold on to no more than it needs.
    shared.visited_dirs.clear();
    shared.visited_files.clear();
    Ok(())
}

/// Start `threads` workers with `spawn`, given each one's index, or as many as the system lets it:
/// out of threads or memory, the scan goes on with those it has, and fails only without one.
/// Returns how many it started.
fn start_workers(threads: usize, mut spawn: impl FnMut(usize) -> io::Result<()>) -> io::Result<usize> {
    for index in 0..threads {
        if let Err(error) = spawn(index) {
            if index == 0 {
                return Err(io::Error::new(
                    error.kind(),
                    format!("can't start a thread to scan with: {error}"),
                ));
            }
            eprintln!("Scanning with {index} threads, not {threads}: can't start more: {error}");
            return Ok(index);
        }
    }
    Ok(threads)
}

struct Shared<H> {
    queue: WorkQueue<DirJob<H>>,
    /// The scan's events go here until `run_scan` takes it to send `ScanDone`.
    tx: RwLock<Option<Sender<ScanEvent>>>,
    /// Directories already queued, so one reachable under two names (a bind mount, a firmlink) is
    /// read once.
    visited_dirs: NodeSet,
    /// Files with several names (hardlinks), counted under the first name seen.
    visited_files: NodeSet,
    /// Whether a directory couldn't be read in full (see `DirSink::list_failed`).
    failed: AtomicBool,
}

fn run_worker<H, F>(shared: &Shared<H>, read_dir: &F, active: &Mutex<String>)
where
    F: Fn(&DirJob<H>, &mut [u8], &mut DirSink<'_, H>),
{
    let mut buffer = Box::new(ReadBuffer([0; READ_BUFFER_SIZE]));
    let buffer = &mut buffer.0;
    // The path of the directory being read, its buffer reused from one to the next.
    let mut path = String::new();
    while let Some(job) = shared.queue.take() {
        job.write_path(&mut path);
        active.lock().unwrap().clone_from(&path);
        let mut sink = DirSink {
            shared,
            dir_id: job.id,
            dir_path: &path,
            children_base: None,
            root: job.parent_id == 0,
            files: DirFiles::default(),
            children: Vec::new(),
            entries: 0,
            left_out: false,
        };
        // A panic in the platform's code (a parser meeting an entry it didn't expect, say) mustn't
        // take the worker with it: unwinding past `finish_one` would leave the directory pending
        // for good, and the scan would end as stalled, naming it as stuck, with one thread fewer
        // in the meantime. What was found before it still counts, its subdirectories included,
        // which no other route to them would read now that they are marked as visited.
        if let Err(panic) = panic::catch_unwind(AssertUnwindSafe(|| read_dir(&job, buffer, &mut sink))) {
            sink.panicked(&*panic);
        }
        let DirSink {
            files: DirFiles { mtime, files },
            children,
            left_out,
            ..
        } = sink;

        let DirJob {
            handle,
            id,
            parent_id,
            name,
            ..
        } = job;
        drop(handle);
        // One event per directory, carrying its files: a channel send and a tree lookup per file
        // would cost more than the files themselves.
        if !left_out && let Some(tx) = &*shared.tx.read().unwrap() {
            let _ = tx.send(ScanEvent::Dir {
                id,
                parent: parent_id,
                name,
                mtime,
                files,
            });
        }
        // Children are queued before this directory is finished, so the queue never looks empty
        // to the other workers while there is still work to discover.
        shared.queue.push(children);
        shared.queue.finish_one();
        active.lock().unwrap().clear();
    }
}

/// Where a platform's `read_dir` reports the entries of the directory being read.
pub struct DirSink<'a, H> {
    shared: &'a Shared<H>,
    dir_id: u64,
    dir_path: &'a str,
    /// `dir_path`, shared as its subdirectories' `DirJob::base`: made when the first is found, so
    /// a directory without any, as most are, allocates nothing for it.
    children_base: Option<Arc<str>>,
    /// Whether this is the scan's root, which is never left out: a scan without it has nothing to
    /// show.
    root: bool,
    files: DirFiles,
    children: Vec<DirJob<H>>,
    /// Entries reported so far, for recording progress every `ENTRIES_PER_PROGRESS`.
    entries: u32,
    /// Whether the directory is left out, as one that couldn't be opened or listed at all: no `Dir`
    /// is sent for it.
    left_out: bool,
}

/// The directory being read, and how far its reading has got; not the scan's shared state.
impl<H> fmt::Debug for DirSink<'_, H> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DirSink")
            .field("dir_id", &self.dir_id)
            .field("dir_path", &self.dir_path)
            .field("root", &self.root)
            .field("files", &self.files.files.len())
            .field("children", &self.children.len())
            .field("entries", &self.entries)
            .field("left_out", &self.left_out)
            .finish_non_exhaustive()
    }
}

impl<H> DirSink<'_, H> {
    /// The full path of the directory being read, as the scan has it: on Windows verbatim (`\\?\`),
    /// which [`plain_path`] turns into the one to show. For saying which directory something is
    /// about; the platforms open directories through their handles, not by path.
    pub fn path(&self) -> &Path {
        Path::new(self.dir_path)
    }

    /// The subdirectory `name` to read, through `handle`; `id` is its [`node_id`]. One already
    /// reached under another name is skipped (and `handle` dropped).
    pub fn dir(&mut self, id: u64, name: &str, handle: H) {
        self.count_entry();
        if self.shared.visited_dirs.insert(id) {
            let base = self.children_base.get_or_insert_with(|| self.dir_path.into());
            self.children.push(DirJob {
                handle,
                id,
                parent_id: self.dir_id,
                name: name.to_owned(),
                base: Arc::clone(base),
            });
        }
    }

    /// A file of `size` bytes, modified at `mtime` (Unix seconds). Pass its identity (a [`node_id`])
    /// as `hardlink` when it has other names (a link count above 1): it is then counted under the
    /// first name seen, as `du` does.
    pub fn file(&mut self, name: impl Into<String>, size: u64, mtime: i64, hardlink: Option<u64>) {
        self.count_entry();
        // A second name counts under whichever of its directories a worker happened to reach first.
        if hardlink.is_some_and(|id| !self.shared.visited_files.insert(id)) {
            self.files.date(mtime);
        } else {
            self.files.add(name, size, mtime);
        }
    }

    /// Report that the entry `what` describes, a subdirectory or a file of this directory, couldn't
    /// be opened or looked at, with `error`: it is left out. Quietly when there's no permission to,
    /// it has gone or been replaced, or nothing of it is on this machine (see
    /// `is_left_out_quietly`); otherwise as [`list_failed`](Self::list_failed) reports an error.
    pub fn entry_failed(&self, error: &io::Error, what: impl Display) {
        if !is_left_out_quietly(error) {
            self.report(error, what);
        }
    }

    /// Report that the directory being read couldn't be opened, with `error`, where its platform
    /// opens it only once a worker takes it rather than when it was found: it is left out of the
    /// tree, as [`entry_failed`](Self::entry_failed) leaves out an entry that couldn't be opened
    /// when it was listed, and reported or not the same way. One deleted since it was listed is
    /// left out quietly instead of shown as an empty folder.
    pub fn open_failed(&mut self, error: &io::Error, what: impl Display) {
        self.entry_failed(error, what);
        self.left_out = true;
    }

    /// Report that listing the directory, by `what`, failed with `error`: the listing ends there.
    /// One that has gone meanwhile, or a macOS cloud folder not fetched (EDEADLK), holds nothing
    /// more on this machine. One that couldn't be listed at all for lack of permission (it opens,
    /// but can't be searched) is left out, like one that can't be opened, unless it is the root,
    /// which the scan shows. Any other error goes to stderr with the directory's path, and the scan
    /// ends [`ScanOutcome::Incomplete`].
    pub fn list_failed(&mut self, error: &io::Error, what: impl Display) {
        match error.kind() {
            ErrorKind::NotFound | ErrorKind::Deadlock => {}
            ErrorKind::PermissionDenied if self.entries == 0 && !self.root => self.left_out = true,
            _ => self.report(error, what),
        }
    }

    /// Report that reading the directory panicked, with `payload`: its message goes to stderr with
    /// the directory's path, and the scan ends [`ScanOutcome::Incomplete`], as when listing it
    /// fails.
    fn panicked(&self, payload: &(dyn Any + Send)) {
        self.report(panic_message(payload), "reading it panicked");
    }

    fn report(&self, error: impl Display, what: impl Display) {
        eprintln!(
            "Can't read {}: {what}: {error}",
            plain_path(Path::new(self.dir_path)).display()
        );
        self.shared.failed.store(true, Ordering::Relaxed);
    }

    /// Call after each read from the OS. Records progress for stall detection, and returns false
    /// once the scan is cancelled, so reading a huge directory stops early.
    pub fn checkpoint(&self) -> bool {
        self.shared.queue.record_progress();
        !self.shared.queue.is_cancelled()
    }

    fn count_entry(&mut self) {
        self.entries += 1;
        if self.entries.is_multiple_of(ENTRIES_PER_PROGRESS) {
            self.shared.queue.record_progress();
        }
    }
}

/// The message a panic was raised with: `panic!("literal")` raises a `&str`, and a formatted one a
/// `String`; anything else (`panic_any`) has none to show.
fn panic_message(payload: &(dyn Any + Send)) -> &str {
    payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("no message")
}

struct QueueState<T> {
    items: Vec<T>,
    /// Items queued or being processed.
    pending: usize,
}

/// A LIFO queue of directories shared by the workers. It finishes when `pending` reaches zero, or
/// is cancelled for good: by the caller's flag, or by the waiter when the scan stalls. Once
/// cancelled, `take` returns `None` and `push` drops its items, so the walk stops instead of
/// carrying on behind a scan already reported as done.
struct WorkQueue<T> {
    state: Mutex<QueueState<T>>,
    /// Wakes workers blocked in `take` when items arrive or the work runs out.
    work: Condvar,
    /// Wakes the waiter when the work runs out or the queue is cancelled. Kept apart from `work` so
    /// a `push`'s `notify_one` can never be absorbed by the waiter instead of an idle worker.
    idle: Condvar,
    /// The caller's cancel flag.
    cancel: Arc<AtomicBool>,
    /// Set (under the lock) once the queue is cancelled.
    cancelled: AtomicBool,
    /// Bumped on every read from the OS, every few entries and every finished item; the waiter
    /// watches it for stalls.
    progress: AtomicU64,
}

impl<T> WorkQueue<T> {
    fn new(cancel: Arc<AtomicBool>) -> Self {
        Self {
            state: Mutex::new(QueueState {
                items: Vec::new(),
                pending: 0,
            }),
            work: Condvar::new(),
            idle: Condvar::new(),
            cancel,
            cancelled: AtomicBool::new(false),
            progress: AtomicU64::new(0),
        }
    }

    fn push(&self, items: Vec<T>) {
        if items.is_empty() {
            return;
        }
        let mut state = self.state.lock().unwrap();
        if self.cancelled.load(Ordering::Relaxed) {
            return;
        }
        let count = items.len();
        state.pending += count;
        state.items.extend(items);
        if count == 1 {
            self.work.notify_one();
        } else {
            self.work.notify_all();
        }
    }

    /// The next item, blocking until one is available. `None` once the work is done or the queue is
    /// cancelled. Every item taken must be followed by `finish_one`, after its children are pushed.
    fn take(&self) -> Option<T> {
        let mut state = self.state.lock().unwrap();
        loop {
            if self.cancel.load(Ordering::Relaxed) {
                self.cancel_locked(&mut state);
            }
            if self.cancelled.load(Ordering::Relaxed) {
                return None;
            }
            if let Some(item) = state.items.pop() {
                return Some(item);
            }
            if state.pending == 0 {
                return None;
            }
            state = self.work.wait(state).unwrap();
        }
    }

    fn finish_one(&self) {
        let mut state = self.state.lock().unwrap();
        // Exact: cancelling removes only the queued items from `pending`, and every taken item
        // reaches here exactly once.
        state.pending -= 1;
        self.record_progress();
        if state.pending == 0 {
            self.work.notify_all();
            self.idle.notify_all();
        }
    }

    fn record_progress(&self) {
        self.progress.fetch_add(1, Ordering::Relaxed);
    }

    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed) || self.cancel.load(Ordering::Relaxed)
    }

    fn cancel(&self) {
        let mut state = self.state.lock().unwrap();
        self.cancel_locked(&mut state);
    }

    fn cancel_locked(&self, state: &mut QueueState<T>) {
        if self.cancelled.swap(true, Ordering::Relaxed) {
            return;
        }
        state.pending -= state.items.len();
        state.items.clear();
        self.work.notify_all();
        self.idle.notify_all();
    }

    /// Block until the work is done, the caller's flag cancels it (seen within a poll interval), or
    /// no progress has been made for the stall timeout; in that last case call `on_stall`, then
    /// cancel the queue.
    fn wait(&self, timing: Timing, on_stall: impl FnOnce()) -> ScanOutcome {
        let mut last_progress = self.progress.load(Ordering::Relaxed);
        let mut quiet = Duration::ZERO;
        let mut state = self.state.lock().unwrap();
        loop {
            state = self
                .idle
                .wait_timeout_while(state, timing.poll_interval, |state| {
                    state.pending != 0 && !self.cancelled.load(Ordering::Relaxed)
                })
                .unwrap()
                .0;
            if self.cancelled.load(Ordering::Relaxed) {
                return ScanOutcome::Cancelled;
            }
            // Before `pending`: a read that saw the flag stopped early, and `pending` can reach zero
            // before any `take` turns the flag into `cancelled`.
            if self.cancel.load(Ordering::Relaxed) {
                self.cancel_locked(&mut state);
                return ScanOutcome::Cancelled;
            }
            if state.pending == 0 {
                return ScanOutcome::Complete;
            }
            let progress = self.progress.load(Ordering::Relaxed);
            if progress != last_progress {
                last_progress = progress;
                quiet = Duration::ZERO;
                continue;
            }
            quiet += timing.poll_interval;
            if quiet >= timing.stall_timeout {
                drop(state);
                eprintln!("Scan stalled, finishing with partial results");
                on_stall();
                self.cancel();
                return ScanOutcome::Stalled;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::sync::mpsc;
    use std::time::Instant;

    fn queue<T>() -> WorkQueue<T> {
        WorkQueue::new(Arc::default())
    }

    /// A stall after `stall_timeout`, looked for every `poll_interval`.
    fn timing(stall_timeout: Duration, poll_interval: Duration) -> Timing {
        Timing {
            stall_timeout,
            poll_interval,
        }
    }

    /// Long enough that only a wakeup, not a poll, can end a wait in a test, however loaded the
    /// machine running it.
    const NEVER: Duration = Duration::from_secs(10);

    /// The most a test allows for what should take a few milliseconds: half of `NEVER`, so it fails
    /// only if the wait ran out instead of being woken, not because the machine is busy.
    const PROMPTLY: Duration = Duration::from_secs(5);

    fn pending<T>(q: &WorkQueue<T>) -> usize {
        q.state.lock().unwrap().pending
    }

    #[test]
    fn push_and_take_lifo() {
        let q = queue();
        q.push(vec![1, 2, 3]);
        for expected in [3, 2, 1] {
            assert_eq!(q.take(), Some(expected));
            q.finish_one();
        }
        assert_eq!(q.take(), None);
    }

    #[test]
    fn pending_counts_queued_and_in_flight_items() {
        let q = queue();
        q.push(vec![10, 20, 30]);
        assert_eq!(pending(&q), 3);
        let _ = q.take().unwrap();
        assert_eq!(pending(&q), 3, "a taken item stays pending until finished");
        q.finish_one();
        assert_eq!(pending(&q), 2);
    }

    #[test]
    fn push_empty_is_a_noop() {
        let q: WorkQueue<i32> = queue();
        q.push(vec![]);
        assert_eq!(pending(&q), 0);
        assert_eq!(q.take(), None);
    }

    #[test]
    fn cancel_is_sticky_and_keeps_in_flight_items_pending() {
        let q = queue();
        q.push(vec![1, 2, 3]);
        let _in_flight = q.take().unwrap();

        q.cancel();
        assert_eq!(pending(&q), 1, "only the in-flight item is still pending");
        assert_eq!(q.take(), None, "nothing more is handed out");
        q.push(vec![4, 5]);
        assert_eq!(pending(&q), 1, "children of an in-flight item are dropped");
        assert_eq!(q.take(), None);

        q.finish_one();
        assert_eq!(pending(&q), 0);
    }

    #[test]
    fn concurrent_processing_takes_every_item_once() {
        let q = Arc::new(queue());
        q.push((0..100).collect());
        let collected = Arc::new(Mutex::new(Vec::new()));
        let workers: Vec<_> = (0..4)
            .map(|_| {
                let q = Arc::clone(&q);
                let collected = Arc::clone(&collected);
                thread::spawn(move || {
                    while let Some(value) = q.take() {
                        collected.lock().unwrap().push(value);
                        q.finish_one();
                    }
                })
            })
            .collect();
        for worker in workers {
            worker.join().unwrap();
        }
        let mut result = collected.lock().unwrap().clone();
        result.sort();
        assert_eq!(result, (0..100).collect::<Vec<_>>());
        assert_eq!(pending(&q), 0);
    }

    #[test]
    fn take_blocks_until_the_last_item_finishes() {
        let q = Arc::new(queue());
        q.push(vec![1]);
        let _ = q.take().unwrap();
        let waiter = {
            let q = Arc::clone(&q);
            thread::spawn(move || q.take().is_none())
        };
        q.finish_one();
        assert!(waiter.join().unwrap());
    }

    /// Workers must stay alive while items spawn child items. If finish_one() ran before the
    /// children were pushed, other workers would see pending == 0 and exit, collapsing the scan
    /// to one thread.
    #[test]
    fn workers_stay_alive_during_child_spawning() {
        let q = Arc::new(queue());
        q.push(vec![0u32]);
        let thread_ids = Arc::new(Mutex::new(HashSet::new()));
        let workers: Vec<_> = (0..4)
            .map(|_| {
                let q = Arc::clone(&q);
                let thread_ids = Arc::clone(&thread_ids);
                thread::spawn(move || {
                    while let Some(depth) = q.take() {
                        thread_ids.lock().unwrap().insert(thread::current().id());
                        thread::sleep(Duration::from_micros(100));
                        if depth < 3 {
                            q.push(vec![depth + 1; 4]);
                        }
                        q.finish_one();
                    }
                })
            })
            .collect();
        for worker in workers {
            worker.join().unwrap();
        }
        let unique = thread_ids.lock().unwrap().len();
        assert!(unique >= 2, "only {unique} thread(s) took part");
    }

    #[test]
    fn wait_returns_as_soon_as_work_finishes() {
        let q = Arc::new(queue());
        q.push(vec![1]);
        let worker = {
            let q = Arc::clone(&q);
            thread::spawn(move || {
                while q.take().is_some() {
                    thread::sleep(Duration::from_millis(10));
                    q.finish_one();
                }
            })
        };
        let started = Instant::now();
        assert_eq!(
            q.wait(timing(STALL_TIMEOUT, NEVER), || panic!("no stall expected")),
            ScanOutcome::Complete
        );
        // Well under the poll interval: completion wakes the waiter directly.
        assert!(started.elapsed() < PROMPTLY, "took {:?}", started.elapsed());
        worker.join().unwrap();
    }

    #[test]
    fn caller_flag_cancels_and_wakes_blocked_workers() {
        let cancel = Arc::new(AtomicBool::new(false));
        let q = Arc::new(WorkQueue::new(Arc::clone(&cancel)));
        q.push(vec![1]);
        let _in_flight = q.take().unwrap(); // keeps the work unfinished
        let blocked = {
            let q = Arc::clone(&q);
            thread::spawn(move || q.take())
        };
        cancel.store(true, Ordering::Relaxed);
        let started = Instant::now();
        // Nothing wakes the waiter for the caller's flag: it sees it at its next poll.
        assert_eq!(
            q.wait(timing(STALL_TIMEOUT, Duration::from_millis(10)), || panic!(
                "no stall expected"
            )),
            ScanOutcome::Cancelled
        );
        assert!(started.elapsed() < PROMPTLY, "took {:?}", started.elapsed());
        assert_eq!(blocked.join().unwrap(), None, "a blocked worker must be released");
    }

    #[test]
    fn a_stuck_worker_is_a_stall() {
        let q = queue();
        q.push(vec![1]);
        let _stuck = q.take().unwrap(); // never finished, no progress recorded
        let reported = AtomicBool::new(false);
        let outcome = q.wait(timing(Duration::from_millis(100), Duration::from_millis(10)), || {
            reported.store(true, Ordering::Relaxed)
        });
        assert_eq!(outcome, ScanOutcome::Stalled);
        assert!(
            reported.load(Ordering::Relaxed),
            "the stuck directories must be reported"
        );
        assert!(q.is_cancelled(), "a stall cancels the queue");
    }

    /// A worker that keeps reading one huge directory makes progress without finishing an item,
    /// and must not be mistaken for a stall.
    #[test]
    fn a_long_directory_that_keeps_reading_is_not_a_stall() {
        let q = Arc::new(queue());
        q.push(vec![1]);
        let worker = {
            let q = Arc::clone(&q);
            thread::spawn(move || {
                let _ = q.take().unwrap();
                // Progress every 10ms for 2s in all, twice the stall timeout below: only a worker
                // kept off the CPU for a whole second could look stuck.
                for _ in 0..200 {
                    thread::sleep(Duration::from_millis(10));
                    q.record_progress();
                }
                q.finish_one();
            })
        };
        let outcome = q.wait(timing(Duration::from_secs(1), Duration::from_millis(10)), || {
            panic!("reading is progress")
        });
        assert_eq!(outcome, ScanOutcome::Complete);
        worker.join().unwrap();
    }

    /// A read cut short by the caller's flag stops before the directory is read in full, so the scan
    /// isn't complete, however soon after the last directory finishes the waiter looks.
    #[test]
    fn a_read_cut_short_by_the_callers_flag_is_not_complete() {
        let cancel = Arc::new(AtomicBool::new(false));
        let q = Arc::new(WorkQueue::new(Arc::clone(&cancel)));
        q.push(vec![1]);
        let _last = q.take().unwrap();
        let waiter = {
            let q = Arc::clone(&q);
            // Never polling, so it's the last `finish_one` that wakes it.
            thread::spawn(move || q.wait(timing(STALL_TIMEOUT, NEVER), || panic!("no stall expected")))
        };
        thread::sleep(Duration::from_millis(20)); // the waiter is blocked on `idle`
        cancel.store(true, Ordering::Relaxed);
        assert!(q.is_cancelled(), "what checkpoint sees: the read stops early");
        q.finish_one(); // the partial directory is done; no worker's take() has run since
        assert_eq!(waiter.join().unwrap(), ScanOutcome::Cancelled);
    }

    /// An in-memory tree for driving `run_scan`: each directory lists its files and subdirectories
    /// by index.
    struct FakeDir {
        id: u64,
        name: &'static str,
        files: Vec<(&'static str, u64, i64, Option<u64>)>,
        dirs: Vec<usize>,
    }

    fn fake_read_dir(
        tree: Arc<Vec<FakeDir>>,
    ) -> impl Fn(&DirJob<usize>, &mut [u8], &mut DirSink<'_, usize>) + Send + Sync + 'static {
        move |job, _buffer, sink| {
            let dir = &tree[job.handle];
            for &(name, size, mtime, hardlink) in &dir.files {
                sink.file(name, size, mtime, hardlink);
            }
            for &child in &dir.dirs {
                let child_dir = &tree[child];
                sink.dir(child_dir.id, child_dir.name, child);
            }
            sink.checkpoint();
        }
    }

    /// The events of a scan of `tree` from its first directory, and how it ended.
    fn scan_fake_tree(tree: &Arc<Vec<FakeDir>>) -> (Vec<ScanEvent>, ScanOutcome) {
        let (tx, rx) = mpsc::channel();
        let root = format!("/{}", tree[0].name);
        run_scan(
            Started::new(root.into(), tx),
            0,
            tree[0].id,
            Arc::default(),
            4,
            fake_read_dir(Arc::clone(tree)),
        )
        .unwrap();
        let events: Vec<_> = rx.iter().collect();
        let Some(&ScanEvent::ScanDone { outcome }) = events.last() else {
            panic!("the last event must be ScanDone: {events:?}");
        };
        (events, outcome)
    }

    #[test]
    fn run_scan_reports_each_directory_and_file_once() {
        let tree = Arc::new(vec![
            FakeDir {
                id: 1,
                name: "root",
                files: vec![("a.txt", 10, 100, None), ("empty", 0, 900, None)],
                dirs: vec![1, 2],
            },
            FakeDir {
                id: 2,
                name: "x",
                files: vec![("link1", 5, 50, Some(77)), ("b", 3, 30, None)],
                // A second route to "y" (a bind mount, say): it is read once.
                dirs: vec![2],
            },
            FakeDir {
                id: 3,
                name: "y",
                files: vec![("link2", 5, 50, Some(77))], // the same file as x/link1
                dirs: vec![],
            },
        ]);
        let (events, outcome) = scan_fake_tree(&tree);
        assert_eq!(outcome, ScanOutcome::Complete);
        assert!(matches!(&events[0], ScanEvent::ScanStart { root } if root == Path::new("/root")));

        let mut dirs: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                ScanEvent::Dir {
                    id,
                    parent,
                    mtime,
                    files,
                    ..
                } => Some((*id, *parent, files.iter().map(|file| file.size).sum::<u64>(), *mtime)),
                _ => None,
            })
            .collect();
        dirs.sort();
        // The hardlink counts in whichever of x and y was read first; together they hold it once.
        let x = dirs[1];
        let y = dirs[2];
        assert_eq!(dirs[0], (1, 0, 10, 900), "the empty file counts towards mtime only");
        // "y" is a child of both the root and "x"; the root is read first, so it claims it.
        assert_eq!((x.0, x.1, y.0, y.1), (2, 1, 3, 1));
        assert_eq!(x.2 + y.2, 3 + 5, "hardlinked bytes counted once");

        let mut files: Vec<_> = events
            .iter()
            .flat_map(|event| match event {
                ScanEvent::Dir { files, .. } => files.as_slice(),
                _ => &[],
            })
            .map(|file| file.name.as_str())
            .collect();
        files.sort();
        assert_eq!(
            files.len(),
            3,
            "no entry for the empty file or the second link: {files:?}"
        );
        assert!(files.contains(&"a.txt") && files.contains(&"b"));
    }

    /// A directory the platform couldn't read in full makes the scan incomplete, though every
    /// directory was visited.
    #[test]
    fn a_read_that_failed_makes_the_scan_incomplete() {
        let (tx, rx) = mpsc::channel();
        run_scan(
            Started::new("/root".into(), tx),
            (),
            1,
            Arc::default(),
            2,
            |_: &DirJob<()>, _: &mut [u8], sink: &mut DirSink<'_, ()>| {
                sink.file("a", 10, 0, None);
                sink.list_failed(&io::Error::other("I/O error"), "listing it");
            },
        )
        .unwrap();
        let events: Vec<_> = rx.iter().collect();
        assert!(matches!(
            events.last(),
            Some(ScanEvent::ScanDone {
                outcome: ScanOutcome::Incomplete
            })
        ));
        assert!(
            events
                .iter()
                .any(|event| matches!(event, ScanEvent::Dir { files, .. } if files.len() == 1)),
            "what was read is still sent"
        );
    }

    /// The buffer a `read_dir` reads into is aligned for the records a listing call writes there.
    #[test]
    fn the_read_buffer_is_8_aligned() {
        let buffers = Arc::new(Mutex::new(Vec::new()));
        let (tx, _rx) = mpsc::channel();
        run_scan(Started::new("/root".into(), tx), 1, 1, Arc::default(), 2, {
            let buffers = Arc::clone(&buffers);
            move |job: &DirJob<u64>, buffer: &mut [u8], sink: &mut DirSink<'_, u64>| {
                buffers
                    .lock()
                    .unwrap()
                    .push((buffer.as_ptr().align_offset(8), buffer.len()));
                if job.handle < 20 {
                    sink.dir(job.handle + 1, "d", job.handle + 1);
                }
            }
        })
        .unwrap();
        let buffers = buffers.lock().unwrap();
        assert_eq!(buffers.len(), 20);
        assert!(
            buffers.iter().all(|&buffer| buffer == (0, READ_BUFFER_SIZE)),
            "{buffers:?}"
        );
    }

    /// A system that won't start every thread asked for scans with those it did start, and one that
    /// won't start any fails the scan.
    #[test]
    fn a_scan_goes_on_with_the_threads_it_could_start() {
        let refused = || io::Error::from(ErrorKind::WouldBlock);
        let mut started = Vec::new();
        let count = start_workers(4, |index| {
            if index == 2 {
                return Err(refused());
            }
            started.push(index);
            Ok(())
        });
        assert_eq!(count.unwrap(), 2);
        assert_eq!(started, [0, 1], "none tried after the first refused");

        let error = start_workers(4, |_| Err(refused())).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::WouldBlock);
        assert!(error.to_string().starts_with("can't start a thread"), "{error}");
    }

    /// A `read_dir` that panics doesn't take its worker with it: the scan goes on, on its one
    /// thread, to read the subdirectory found before the panic, and ends incomplete, not stalled,
    /// with what the directory held until then.
    #[test]
    fn a_read_that_panicked_makes_the_scan_incomplete() {
        let (tx, rx) = mpsc::channel();
        run_scan_timed(
            Started::new("/root".into(), tx),
            1,
            1,
            Arc::default(),
            1,
            timing(NEVER, Duration::from_millis(10)),
            |job: &DirJob<u64>, _: &mut [u8], sink: &mut DirSink<'_, u64>| {
                sink.file("a", 10, 0, None);
                if job.handle == 1 {
                    sink.dir(2, "sub", 2);
                    panic!("an entry it didn't expect");
                }
            },
        )
        .unwrap();
        let events: Vec<_> = rx.iter().collect();
        assert!(
            matches!(
                events.last(),
                Some(ScanEvent::ScanDone {
                    outcome: ScanOutcome::Incomplete
                })
            ),
            "{events:?}"
        );
        for id in [1, 2] {
            assert!(
                events.iter().any(
                    |event| matches!(event, ScanEvent::Dir { id: dir, files, .. } if *dir == id && files.len() == 1)
                ),
                "directory {id} is sent with its file: {events:?}"
            );
        }
    }

    /// A panic's message, whichever way it was raised, is what the report shows.
    #[test]
    fn a_panic_is_reported_with_its_message() {
        let message = |payload: Box<dyn Any + Send>| panic_message(&*payload).to_owned();
        assert_eq!(message(Box::new("literal")), "literal");
        assert_eq!(message(Box::new(format!("formatted {}", 1))), "formatted 1");
        assert_eq!(message(Box::new(42)), "no message");

        let shared = shared();
        sink(&shared, "/a").panicked(&"literal");
        assert!(shared.failed.load(Ordering::Relaxed), "the scan ends incomplete");
    }

    /// A second name of a file already counted adds no bytes, but its directory is as new as it.
    #[test]
    fn a_hardlink_counted_elsewhere_still_dates_its_directory() {
        let shared = shared();
        let mut first = sink(&shared, "/a");
        first.file("link1", 5, 100, Some(7));
        let mut second = sink(&shared, "/b");
        second.file("link2", 5, 900, Some(7));
        assert_eq!((first.files.files.len(), first.files.mtime), (1, 100));
        assert_eq!((second.files.files.len(), second.files.mtime), (0, 900));
    }

    #[test]
    fn run_scan_stops_promptly_when_cancelled() {
        let cancel = Arc::new(AtomicBool::new(false));
        let next_id = AtomicU64::new(2);
        let read_dir = {
            let cancel = Arc::clone(&cancel);
            // An endless tree: every directory has two children. Cancel after a few reads.
            move |_: &DirJob<()>, _: &mut [u8], sink: &mut DirSink<'_, ()>| {
                for _ in 0..2 {
                    let id = next_id.fetch_add(1, Ordering::Relaxed);
                    if id == 100 {
                        cancel.store(true, Ordering::Relaxed);
                    }
                    sink.dir(id, "d", ());
                }
                sink.checkpoint();
            }
        };
        let (tx, rx) = mpsc::channel();
        let started = Instant::now();
        run_scan_timed(
            Started::new("/root".into(), tx),
            (),
            1,
            cancel,
            4,
            timing(STALL_TIMEOUT, Duration::from_millis(10)),
            read_dir,
        )
        .unwrap();
        assert!(started.elapsed() < PROMPTLY, "took {:?}", started.elapsed());
        // The channel closes with `ScanDone`, even though workers may still be inside directories.
        let events: Vec<_> = rx.iter().collect();
        assert!(matches!(
            events.last(),
            Some(ScanEvent::ScanDone {
                outcome: ScanOutcome::Cancelled
            })
        ));
        assert!(events.len() < 1000, "the walk must stop: {} events", events.len());
    }

    /// Sends on its channel when dropped: by `run_scan`'s `read_dir`, once no worker holds it any
    /// more, so every worker has finished its last directory.
    struct DropSignal(mpsc::Sender<()>);

    impl Drop for DropSignal {
        fn drop(&mut self) {
            let _ = self.0.send(());
        }
    }

    /// A worker stuck in a directory past the stall timeout ends the scan `Stalled`, and what it
    /// finds once it gets going again is dropped: `ScanDone` is the last event.
    #[test]
    fn a_stalled_scan_drops_what_the_stuck_worker_finds_later() {
        let (unblock, blocked) = mpsc::channel::<()>();
        let blocked = Mutex::new(blocked);
        let (workers_done, all_gone) = mpsc::channel();
        let signal = DropSignal(workers_done);
        let read_dir = move |job: &DirJob<u64>, _: &mut [u8], sink: &mut DirSink<'_, u64>| {
            let _keep = &signal;
            match job.handle {
                1 => sink.dir(2, "stuck", 2),
                _ => {
                    // A dead network mount: no progress until the test lets it go.
                    blocked.lock().unwrap().recv().unwrap();
                    sink.file("late", 10, 0, None);
                }
            }
        };
        let (tx, rx) = mpsc::channel();
        run_scan_timed(
            Started::new("/root".into(), tx),
            1,
            1,
            Arc::default(),
            2,
            timing(Duration::from_millis(100), Duration::from_millis(10)),
            read_dir,
        )
        .unwrap();

        unblock.send(()).unwrap();
        all_gone
            .recv_timeout(NEVER)
            .expect("the stuck worker finishes once unblocked");
        let events: Vec<_> = rx.iter().collect();
        assert!(
            matches!(
                events.last(),
                Some(ScanEvent::ScanDone {
                    outcome: ScanOutcome::Stalled
                })
            ),
            "{events:?}"
        );
        assert!(
            events
                .iter()
                .all(|event| !matches!(event, ScanEvent::Dir { id: 2, .. })),
            "the stuck directory's late Dir is dropped: {events:?}"
        );
        assert!(events.iter().any(|event| matches!(event, ScanEvent::Dir { id: 1, .. })));
    }

    fn shared() -> Shared<()> {
        Shared {
            queue: queue(),
            tx: RwLock::new(None),
            visited_dirs: NodeSet::default(),
            visited_files: NodeSet::default(),
            failed: AtomicBool::new(false),
        }
    }

    fn sink<'a>(shared: &'a Shared<()>, dir_path: &'a str) -> DirSink<'a, ()> {
        DirSink {
            shared,
            dir_id: 2,
            dir_path,
            children_base: None,
            root: false,
            files: DirFiles::default(),
            children: Vec::new(),
            entries: 0,
            left_out: false,
        }
    }

    /// No permission, or an entry gone or replaced since it was listed, leaves it out without making
    /// the scan incomplete; anything else does.
    #[test]
    fn entries_that_cannot_be_opened_are_left_out_quietly_for_expected_reasons() {
        for kind in [
            ErrorKind::PermissionDenied,
            ErrorKind::NotFound,
            ErrorKind::NotADirectory,
            ErrorKind::Deadlock,
            ErrorKind::NotConnected,
        ] {
            let shared = shared();
            sink(&shared, "/a").entry_failed(&kind.into(), "can't open b");
            assert!(!shared.failed.load(Ordering::Relaxed), "{kind:?}");
        }
        #[cfg(unix)]
        {
            let shared = shared();
            sink(&shared, "/a").entry_failed(&io::Error::from_raw_os_error(libc::ELOOP), "can't open b");
            assert!(!shared.failed.load(Ordering::Relaxed), "a symlink now");
        }
        let shared = shared();
        sink(&shared, "/a").entry_failed(&io::Error::other("I/O error"), "can't open b");
        assert!(shared.failed.load(Ordering::Relaxed));
    }

    /// A directory that can't be listed at all for lack of permission is left out quietly, unless
    /// it is the root; one refused after some of it was listed can't be, so it's reported.
    #[test]
    fn a_directory_refused_at_its_first_listing_is_left_out() {
        let denied = io::Error::from(ErrorKind::PermissionDenied);
        let shared = shared();
        let mut refused = sink(&shared, "/a");
        refused.list_failed(&denied, "listing it");
        assert!(refused.left_out && !shared.failed.load(Ordering::Relaxed));

        let mut root = sink(&shared, "/");
        root.root = true;
        root.list_failed(&denied, "listing it");
        assert!(!root.left_out && shared.failed.load(Ordering::Relaxed));

        let shared = self::shared();
        let mut partly = sink(&shared, "/b");
        partly.file("f", 1, 0, None);
        partly.list_failed(&denied, "listing it");
        assert!(!partly.left_out && shared.failed.load(Ordering::Relaxed));

        let shared = self::shared();
        let mut gone = sink(&shared, "/c");
        gone.list_failed(&ErrorKind::NotFound.into(), "listing it");
        assert!(!gone.left_out && !shared.failed.load(Ordering::Relaxed));
    }

    #[test]
    fn child_paths_join_with_one_separator() {
        let sep = MAIN_SEPARATOR;
        for (dir, expected) in [
            (format!("{sep}"), format!("{sep}name")),
            (format!("{sep}a"), format!("{sep}a{sep}name")),
            (format!("C:{sep}"), format!("C:{sep}name")),
        ] {
            let shared = shared();
            let mut sink = sink(&shared, &dir);
            assert_eq!(sink.path(), Path::new(&dir));
            sink.dir(3, "name", ());
            let mut path = String::from("what the buffer held before");
            sink.children[0].write_path(&mut path);
            assert_eq!(path, expected);
        }
    }

    /// Siblings share their parent's path rather than each holding a copy, and a directory without
    /// subdirectories makes none.
    #[test]
    fn siblings_share_their_parents_path() {
        let shared = shared();
        let mut sink = sink(&shared, "/a");
        sink.file("f", 1, 0, None);
        assert!(sink.children_base.is_none());
        sink.dir(3, "b", ());
        sink.dir(4, "c", ());
        let [b, c] = &sink.children[..] else { panic!() };
        assert!(Arc::ptr_eq(&b.base, &c.base));
    }

    /// The root's path is its own, not its name joined onto it.
    #[test]
    fn the_roots_path_is_the_scan_root() {
        let root = DirJob {
            handle: (),
            name: "projects".into(),
            id: 1,
            parent_id: 0,
            base: "/home/user/projects".into(),
        };
        let mut path = String::new();
        root.write_path(&mut path);
        assert_eq!(path, "/home/user/projects");
    }

    /// One read from the OS can return tens of thousands of entries, each needing a syscall of its
    /// own; on slow storage that takes longer than the stall timeout, so the entries themselves
    /// must count as progress.
    #[test]
    fn reporting_entries_is_progress() {
        let shared = shared();
        let mut sink = sink(&shared, "/dir");
        let progress = || shared.queue.progress.load(Ordering::Relaxed);
        for index in 0..ENTRIES_PER_PROGRESS {
            sink.file(format!("f{index}"), 1, 0, None);
        }
        assert_eq!(progress(), 1);
        for index in 0..ENTRIES_PER_PROGRESS {
            sink.dir(index.into(), "d", ());
        }
        assert_eq!(progress(), 2);
    }

    #[test]
    fn root_name_is_the_last_component_or_the_whole_root() {
        assert_eq!(root_name(Path::new("/home/user/projects")), "projects");
        assert_eq!(root_name(Path::new("/")), "/");
    }

    #[test]
    fn plain_paths_lose_the_verbatim_prefix() {
        let plain = |path: &str| plain_path(Path::new(path)).to_str().unwrap().to_owned();
        assert_eq!(plain(r"\\?\C:\Users\me\x.txt"), r"C:\Users\me\x.txt");
        assert_eq!(plain(r"\\?\UNC\server\share\x.txt"), r"\\server\share\x.txt");
        for unchanged in [
            r"C:\Users\me\x.txt",
            r"\\?\Volume{0b1c2d3e-0000-0000-0000-100000000000}\x.txt",
            "/home/me/x.txt",
        ] {
            assert_eq!(plain(unchanged), unchanged);
        }
    }

    #[test]
    fn node_id_is_deterministic_and_nonzero() {
        assert_eq!(node_id(0, 12345), node_id(0, 12345));
        for ino in [0u64, 1, 2, 999, u64::MAX] {
            for dev in [0u64, 1, 16777220, u64::MAX] {
                assert_ne!(node_id(dev, ino), 0, "node id must never be the root sentinel 0");
            }
        }
    }

    #[test]
    fn node_id_distinguishes_same_inode_across_devices() {
        // The whole point: the same inode on two different devices must not collide.
        assert_ne!(node_id(1, 2), node_id(2, 2));
        assert_ne!(node_id(0x0100_0004, 2), node_id(0x0100_0005, 2));
    }
}
