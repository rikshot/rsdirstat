//! Scanning an NTFS volume by reading its master file table (MFT) off the disk, which `ntfs` parses.
//! Reading the volume needs administrator rights. Where it can be read, this is several times faster
//! than the folder walk, whose cost is Windows' own work for every folder opened, listed and closed
//! (its file system filters above all), and it doesn't depend on what Windows has cached.

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, OwnedHandle};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Sender};

use anyhow::{Context, Result, bail};
use rsdirstat_core::scan::{ScanEvent, ScanOutcome, Started};
use windows_sys::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_NO_BUFFERING, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, FlushFileBuffers, GetFinalPathNameByHandleW, VOLUME_NAME_GUID,
};
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Ioctl::{
    FSCTL_GET_NTFS_VOLUME_DATA, FSCTL_GET_RETRIEVAL_POINTERS, NTFS_VOLUME_DATA_BUFFER,
};

use crate::ScanPriority;
use crate::entry::reparse_tag_by_id;
use crate::ntfs::{Mft, Record, parse_record, torn_records};

/// How much of the MFT one read takes.
const CHUNK: usize = 4 << 20;
/// Reads in flight at most: an NVMe drive needs several at once to reach its speed. On the test
/// box's, one reader was ~20% slower than two, and four as fast as eight.
const MAX_READERS: usize = 4;
/// Unbuffered reads need a buffer aligned to the disk's sectors; a page covers any sector size.
const ALIGNMENT: usize = 4096;
/// How many times a read is made while it has a record caught being rewritten.
const READ_ATTEMPTS: usize = 3;

/// The volume a scan root is on, open for reading its MFT.
pub(crate) struct Volume {
    /// Its device path (see `volume_path`).
    path: String,
    device: File,
    /// Whether `device` is open for writing too, which flushing it needs.
    writable: bool,
}

impl Volume {
    /// The volume `root` is on, opened for reading its MFT. An error where it can't be (no
    /// administrator rights, a network share): the folder walk scans it instead.
    pub(crate) fn open(root: &OwnedHandle) -> Result<Self> {
        let path = volume_path(root)?;
        let open = |access| {
            OpenOptions::new()
                .access_mode(access)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
                .open(&path)
        };
        let (device, writable) = match open(GENERIC_READ | GENERIC_WRITE) {
            Ok(device) => (device, true),
            Err(_) => (
                open(GENERIC_READ).with_context(|| format!("opening {path} (needs administrator rights)"))?,
                false,
            ),
        };
        Ok(Self { path, device, writable })
    }

    /// Scan the folder of `scan`, open as `root` with file reference `root_reference` on this volume
    /// (serial number `volume_serial`), from the volume's MFT, reading with up to `threads` reads in
    /// flight. The whole MFT is read however small the folder. An error means it unexpectedly can't
    /// be read (not NTFS after all, say), and nothing has been sent: the folder walk should scan it
    /// instead.
    ///
    /// Cancelling stops the reading between reads of up to `CHUNK` bytes, which a working disk
    /// makes in milliseconds. A read that doesn't return (a dying disk retrying a bad sector) holds
    /// the scan until it does: unlike the folder walk, which gives up on workers that make no
    /// progress for `STALL_TIMEOUT` and leaves them behind, this waits for its readers, and has no
    /// stall timeout.
    pub(crate) fn scan(
        self,
        scan: &Started,
        root: &OwnedHandle,
        root_reference: u64,
        volume_serial: u32,
        threads: usize,
        cancel: &AtomicBool,
    ) -> Result<()> {
        let Self {
            path: volume,
            device,
            writable,
        } = self;
        // The MFT on the disk lags what Windows has cached by a few seconds; flushing the volume
        // brings it up to date, so files made or deleted just before the scan are seen as they are.
        // A volume that can't be written is read as it is.
        if writable {
            // SAFETY: `device` is open, so its handle is valid for the call.
            unsafe { FlushFileBuffers(device.as_raw_handle()) };
        }
        let mut data = NTFS_VOLUME_DATA_BUFFER::default();
        ioctl(&device, FSCTL_GET_NTFS_VOLUME_DATA, &[], &mut data)
            .with_context(|| format!("{volume} isn't an NTFS volume"))?;
        drop(device);

        let cluster = data.BytesPerCluster as usize;
        let record_size = data.BytesPerFileRecordSegment as usize;
        if record_size == 0 || cluster == 0 || !cluster.is_multiple_of(record_size) || !CHUNK.is_multiple_of(cluster) {
            bail!("unexpected NTFS geometry: {cluster}-byte clusters, {record_size}-byte records");
        }
        // Too big for this machine's address space only on a 32-bit one, whose records couldn't all
        // be held anyway.
        let valid = usize::try_from(data.MftValidDataLength)
            .with_context(|| format!("an MFT of {} bytes", data.MftValidDataLength))?;
        let record_count = valid / record_size;
        let reads = mft_reads(&volume, cluster, valid)?;

        // Each reader takes the next read, parses its records and hands them over; this thread
        // gathers them as they come. An error ends the gathering, which stops the readers.
        let next = AtomicUsize::new(0);
        let torn = AtomicUsize::new(0);
        let (records_tx, records_rx) = mpsc::channel::<Result<Vec<(usize, Record)>>>();
        let mut mft = std::thread::scope(|scope| -> Result<Mft> {
            for _ in 0..threads.clamp(1, MAX_READERS) {
                let records_tx = records_tx.clone();
                let (volume, reads, next, torn) = (&volume, &reads, &next, &torn);
                let records = Records {
                    size: record_size,
                    count: record_count,
                };
                scope.spawn(move || {
                    let _priority = ScanPriority::enter();
                    if let Err(e) = read_records(volume, reads, next, records, cancel, torn, &records_tx) {
                        let _ = records_tx.send(Err(e));
                    }
                });
            }
            drop(records_tx);
            // Made while the first reads are under way: a big MFT's table takes a while to set up.
            let mut mft = Mft::new(record_count);
            for records in records_rx {
                for (number, record) in records? {
                    mft.insert(number, record);
                }
            }
            Ok(mft)
        })?;

        let outcome = if cancel.load(Ordering::Relaxed) {
            ScanOutcome::Cancelled
        } else if mft.send_scan(scan.root(), root_reference, volume_serial as u64, scan.tx(), |file| {
            reparse_tag_by_id(root, file as i64)
        }) {
            match torn.load(Ordering::Relaxed) {
                0 => ScanOutcome::Complete,
                // What a folder's record held, and so everything under it, is missing.
                torn => {
                    eprintln!(
                        "{torn} records of the MFT were being rewritten each time they were read, and are left out"
                    );
                    ScanOutcome::Incomplete
                }
            }
        } else {
            bail!("the scan root isn't in its volume's MFT");
        };
        // Before the table is freed, so nothing waits for that.
        let _ = scan.tx().send(ScanEvent::ScanDone { outcome });
        Ok(())
    }
}

/// The volume `handle` is on, as a device path (`\\?\Volume{GUID}`): what the volume opens as,
/// whether it has a drive letter or is mounted in a folder.
fn volume_path(handle: &OwnedHandle) -> Result<String> {
    let mut buffer = vec![0u16; 32 * 1024];
    // SAFETY: `handle` is open, borrowed for the call, and `buffer` is valid for writes of the
    // length in u16s passed with it, which the call stays within.
    let length = unsafe {
        GetFinalPathNameByHandleW(
            handle.as_raw_handle(),
            buffer.as_mut_ptr(),
            buffer.len() as u32,
            VOLUME_NAME_GUID,
        )
    } as usize;
    if length == 0 || length >= buffer.len() {
        bail!("the scan root's volume has no GUID path (a network share?)");
    }
    let path = String::from_utf16_lossy(&buffer[..length]);
    match path.find(r"}\") {
        Some(end) if path.starts_with(r"\\?\Volume{") => Ok(path[..=end].to_owned()),
        _ => bail!("unexpected volume path {path}"),
    }
}

/// One read of the MFT off the disk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct MftRead {
    /// Where in the MFT it starts, in bytes.
    mft_offset: usize,
    /// Where on the disk it starts, in bytes.
    disk_offset: u64,
    /// How many bytes it takes: whole clusters, at most `CHUNK`.
    length: usize,
}

/// Where the MFT's first `valid` bytes lie on `volume`, as reads of whole clusters, each up to
/// `CHUNK` bytes.
fn mft_reads(volume: &str, cluster: usize, valid: usize) -> Result<Vec<MftRead>> {
    let path = format!(r"{volume}\$MFT");
    let mft = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(&path)
        .with_context(|| format!("opening {path}"))?;
    // Room for 65,535 extents; an MFT has a handful. Words, as RETRIEVAL_POINTERS_BUFFER's fields
    // are, so it is aligned for them. The input asks for them from the first cluster on.
    let mut pointers = vec![0u64; (1 << 20) / 8];
    let written = ioctl(&mft, FSCTL_GET_RETRIEVAL_POINTERS, &[0], &mut pointers[..])
        .with_context(|| format!("finding {path} on the disk"))?;
    let pointers = &pointers[..(written / 8).min(pointers.len())];
    reads_of_extents(pointers, cluster, valid)
        .with_context(|| format!("{path}'s extents on the disk don't hold its {valid} bytes"))
}

/// The reads that cover the MFT's first `valid` bytes, from where it lies on the disk as the words
/// of the `RETRIEVAL_POINTERS_BUFFER` that `FSCTL_GET_RETRIEVAL_POINTERS` wrote in `pointers`: how
/// many extents there are (the first word's low half; Windows is little-endian), the virtual cluster
/// number (VCN, a cluster's place in the MFT) the first starts at, and for each, the VCN the next
/// starts at and the logical cluster number (LCN, its place on the disk) it starts at. Each read is
/// whole clusters, up to `CHUNK` bytes, and the last runs on past `valid` only to its cluster's
/// end. `None` if the buffer doesn't hold what it says it does, if the extents don't cover every
/// byte below `valid` with clusters on the disk (an LCN of -1 is a sparse run, which an MFT never
/// has: records left unread would be left out of the scan without a word), or if a number doesn't
/// fit what it's used as.
fn reads_of_extents(pointers: &[u64], cluster: usize, valid: usize) -> Option<Vec<MftRead>> {
    let (&[count, mut vcn], extents) = pointers.split_first_chunk::<2>()?;
    let extents = extents.as_chunks::<2>().0.get(..usize::try_from(count as u32).ok()?)?;
    let cluster = u64::try_from(cluster).ok().filter(|&cluster| cluster > 0)?;
    let chunk = u64::try_from(CHUNK).ok()? / cluster;
    let valid = u64::try_from(valid).ok()?;
    if vcn != 0 || chunk == 0 {
        return None;
    }
    let mut reads = Vec::new();
    for &[next_vcn, lcn] in extents {
        if next_vcn < vcn {
            return None;
        }
        let mut at = vcn;
        while at < next_vcn {
            let mft_offset = at.checked_mul(cluster)?;
            if mft_offset >= valid {
                break;
            }
            let lcn = u64::try_from(lcn as i64).ok()?;
            let clusters = (next_vcn - at).min(chunk).min((valid - mft_offset).div_ceil(cluster));
            reads.push(MftRead {
                mft_offset: usize::try_from(mft_offset).ok()?,
                disk_offset: lcn.checked_add(at - vcn)?.checked_mul(cluster)?,
                length: usize::try_from(clusters * cluster).ok()?,
            });
            at += clusters;
        }
        vcn = next_vcn;
    }
    // An end past what a u64 holds is past `valid` too.
    if vcn.checked_mul(cluster).is_some_and(|end| end < valid) {
        return None;
    }
    Some(reads)
}

/// The size of the MFT's records, and how many its valid data holds.
#[derive(Clone, Copy)]
struct Records {
    size: usize,
    count: usize,
}

/// One reader: take reads from `reads` until none are left, the scan is cancelled or the records stop
/// being gathered, and send each read's parsed records, counting in `torn` those it had to leave
/// out. Its own handle to `volume`, unbuffered, so the reads run side by side and don't fill
/// Windows' cache.
fn read_records(
    volume: &str,
    reads: &[MftRead],
    next: &AtomicUsize,
    records: Records,
    cancel: &AtomicBool,
    torn: &AtomicUsize,
    records_tx: &Sender<Result<Vec<(usize, Record)>>>,
) -> Result<()> {
    let mut device = OpenOptions::new()
        .access_mode(GENERIC_READ)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_NO_BUFFERING)
        .open(volume)
        .with_context(|| format!("opening {volume} for unbuffered reads"))?;
    let mut raw = vec![0u8; CHUNK + ALIGNMENT];
    let start = raw.as_ptr().align_offset(ALIGNMENT);
    let buffer = &mut raw[start..start + CHUNK];
    loop {
        // The only place a reader looks at `cancel`: see `Volume::scan`.
        let index = next.fetch_add(1, Ordering::Relaxed);
        if index >= reads.len() || cancel.load(Ordering::Relaxed) {
            return Ok(());
        }
        let read = reads[index];
        let bytes = &mut buffer[..read.length];
        let first = read.mft_offset / records.size;
        // A record NTFS is rewriting can be caught half written; read again, it won't be. One that
        // stays torn is left out.
        let mut still_torn = 0;
        for _ in 0..READ_ATTEMPTS {
            device
                .seek(SeekFrom::Start(read.disk_offset))
                .and_then(|_| device.read_exact(bytes))
                .with_context(|| format!("reading {} bytes at byte {} of {volume}", read.length, read.disk_offset))?;
            still_torn = torn_records(bytes, first, records.size, records.count);
            if still_torn == 0 {
                break;
            }
        }
        torn.fetch_add(still_torn, Ordering::Relaxed);
        let parsed = bytes
            .chunks_exact_mut(records.size)
            .enumerate()
            .map(|(i, bytes)| (first + i, bytes))
            .filter_map(|(number, bytes)| Some((number, parse_record(bytes)?)))
            .collect();
        if records_tx.send(Ok(parsed)).is_err() {
            return Ok(());
        }
    }
}

/// A type that any bytes are a valid value of, which a device can therefore be asked to fill.
///
/// # Safety
///
/// Implement it only for types made of integers alone.
unsafe trait Plain {}

// SAFETY: integers alone.
unsafe impl Plain for [u64] {}

// SAFETY: a repr(C) struct of i64 and u32 fields alone.
unsafe impl Plain for NTFS_VOLUME_DATA_BUFFER {}

/// Send the control code `code` to `file` with `input`, for its answer in `output`; how many bytes
/// of it were written. Both are given as 8-byte aligned types, as the structures that control codes
/// take and give have 8-byte fields.
fn ioctl<T: Plain + ?Sized>(file: &File, code: u32, input: &[u64], output: &mut T) -> std::io::Result<usize> {
    let mut written = 0u32;
    // SAFETY: `file` is open; `input` is valid for reads, and `output` for writes, of the lengths
    // passed with them (no more than their own), and any bytes written into `output` leave it a valid
    // `T` (see `Plain`); `written` is valid for writes. `file` wasn't opened for overlapped I/O and no
    // OVERLAPPED is passed, so the call is done when it returns, and writes nothing after.
    let ok = unsafe {
        DeviceIoControl(
            file.as_raw_handle(),
            code,
            input.as_ptr().cast(),
            u32::try_from(size_of_val(input)).unwrap_or(u32::MAX),
            std::ptr::from_mut(output).cast(),
            u32::try_from(size_of_val(output)).unwrap_or(u32::MAX),
            &mut written,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(written as usize)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLUSTER: usize = 4096;
    /// Clusters per read.
    const CHUNK_CLUSTERS: u64 = (CHUNK / CLUSTER) as u64;

    /// A RETRIEVAL_POINTERS_BUFFER's words, for extents given as (next VCN, LCN), from VCN 0.
    fn pointers(extents: &[(u64, i64)]) -> Vec<u64> {
        let mut words = vec![extents.len() as u64, 0];
        for &(next_vcn, lcn) in extents {
            words.extend([next_vcn, lcn as u64]);
        }
        words
    }

    fn read(mft_cluster: u64, disk_cluster: u64, clusters: u64) -> MftRead {
        MftRead {
            mft_offset: (mft_cluster * CLUSTER as u64) as usize,
            disk_offset: disk_cluster * CLUSTER as u64,
            length: (clusters * CLUSTER as u64) as usize,
        }
    }

    fn clusters(count: u64) -> usize {
        count as usize * CLUSTER
    }

    #[test]
    fn an_extent_is_read_in_chunks() {
        assert_eq!(
            reads_of_extents(&pointers(&[(10, 100)]), CLUSTER, clusters(10)),
            Some(vec![read(0, 100, 10)])
        );
        let long = 2 * CHUNK_CLUSTERS + 452;
        assert_eq!(
            reads_of_extents(&pointers(&[(long, 1000)]), CLUSTER, clusters(long)),
            Some(vec![
                read(0, 1000, CHUNK_CLUSTERS),
                read(CHUNK_CLUSTERS, 1000 + CHUNK_CLUSTERS, CHUNK_CLUSTERS),
                read(2 * CHUNK_CLUSTERS, 1000 + 2 * CHUNK_CLUSTERS, 452),
            ])
        );
    }

    #[test]
    fn reads_follow_the_extents_and_stop_after_the_valid_data() {
        // Valid data ending a byte into cluster 10, in the second extent: read to that cluster's
        // end, and no further.
        assert_eq!(
            reads_of_extents(&pointers(&[(8, 50), (20, 500), (30, 900)]), CLUSTER, clusters(10) + 1),
            Some(vec![read(0, 50, 8), read(8, 500, 3)])
        );
        // Nothing valid, nothing to read.
        assert_eq!(reads_of_extents(&pointers(&[(8, 50)]), CLUSTER, 0), Some(vec![]));
        assert_eq!(reads_of_extents(&pointers(&[]), CLUSTER, 0), Some(vec![]));
    }

    #[test]
    fn a_sparse_run_is_left_unread_only_past_the_valid_data() {
        let extents = pointers(&[(4, 7), (8, -1)]);
        assert_eq!(
            reads_of_extents(&extents, CLUSTER, clusters(4)),
            Some(vec![read(0, 7, 4)])
        );
        assert_eq!(reads_of_extents(&extents, CLUSTER, clusters(5)), None);
    }

    #[test]
    fn extents_that_do_not_add_up_are_not_read() {
        // More extents counted than the buffer holds.
        let mut extents = pointers(&[(10, 100)]);
        extents[0] = 2;
        assert_eq!(reads_of_extents(&extents, CLUSTER, clusters(10)), None);
        // Too short for a header.
        assert_eq!(reads_of_extents(&[1], CLUSTER, clusters(10)), None);
        assert_eq!(reads_of_extents(&[], CLUSTER, 0), None);
        // A VCN going backwards.
        assert_eq!(
            reads_of_extents(&pointers(&[(10, 100), (5, 200)]), CLUSTER, clusters(5)),
            None
        );
        // Starting past the MFT's first cluster.
        let mut late = pointers(&[(10, 100)]);
        late[1] = 3;
        assert_eq!(reads_of_extents(&late, CLUSTER, clusters(10)), None);
        // Ending before its valid data does.
        assert_eq!(
            reads_of_extents(&pointers(&[(10, 100)]), CLUSTER, clusters(10) + 1),
            None
        );
        // Clusters on the disk past what a u64 counts in bytes.
        assert_eq!(
            reads_of_extents(&pointers(&[(10, i64::MAX)]), CLUSTER, clusters(10)),
            None
        );
        // No clusters at all, or bigger than a read.
        assert_eq!(reads_of_extents(&pointers(&[(10, 100)]), 0, clusters(10)), None);
        assert_eq!(reads_of_extents(&pointers(&[(10, 100)]), 2 * CHUNK, clusters(10)), None);
    }

    #[test]
    fn the_padding_after_the_extent_count_is_ignored() {
        let mut extents = pointers(&[(10, 100)]);
        extents[0] |= 0xDEAD_BEEF << 32;
        assert_eq!(
            reads_of_extents(&extents, CLUSTER, clusters(10)),
            Some(vec![read(0, 100, 10)])
        );
    }
}
