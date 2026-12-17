//! A made-up scan for the benchmarks to work on: the same one every time, so that two commits are
//! measured on the same work, and shaped like a real disk's rather than evenly.

use std::path::PathBuf;

use rsdirstat_core::scan::{ScanEvent, ScanOutcome, ScannedFile, node_id};
use rsdirstat_core::tree::DirTree;

// Only the benchmarks use it, which cargo's `unused_dependencies` lint doesn't count.
#[cfg(feature = "callgrind")]
use gungraun as _;

/// Folders in the scan the benchmarks use. With about eight files each, it's a developer's home
/// folder rather than a whole disk: what is measured grows with the number of files, so a change
/// shows in this as it would in a disk's, and under Valgrind a disk's would take minutes.
pub const FOLDERS: u64 = 20_000;

/// File types, with how many files in a hundred are of each. The rest have no extension.
const EXTENSIONS: [(&str, u64); 12] = [
    ("rs", 14),
    ("js", 14),
    ("json", 10),
    ("o", 9),
    ("png", 9),
    ("html", 7),
    ("txt", 6),
    ("md", 6),
    ("dll", 5),
    ("JPG", 5),
    ("mp4", 2),
    ("zip", 2),
];

const WORDS: [&str; 16] = [
    "build",
    "cache",
    "config",
    "data",
    "Documents",
    "images",
    "index",
    "lib",
    "main",
    "module",
    "package",
    "report",
    "src",
    "test",
    "utils",
    "vendor",
];

/// SplitMix64: numbers that look random and are the same on every run and machine.
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// A number under `end`.
    fn below(&mut self, end: u64) -> u64 {
        self.next() % end
    }

    fn word(&mut self) -> &'static str {
        WORDS[self.below(WORDS.len() as u64) as usize]
    }
}

/// The events a scanner sends for `folders` folders and their files.
pub fn scan_events(folders: u64) -> Vec<ScanEvent> {
    let mut random = Random(2026);
    let mut events = Vec::with_capacity(folders as usize + 2);
    events.push(ScanEvent::ScanStart {
        root: PathBuf::from("/home/someone"),
    });
    for n in 1..=folders {
        // Ids as the scanners make them: the tree's hasher takes them as they are, so numbers in a
        // row would fill its table unlike any scan does.
        let (parent, name) = if n == 1 {
            (0, "someone".to_owned())
        } else {
            // Half go in one of the last few folders, which makes for deep branches, and half
            // anywhere, which makes for a few folders with very many in them.
            let parent = if random.below(2) == 0 {
                n - 1 - random.below((n - 1).min(8))
            } else {
                1 + random.below(n - 1) * random.below(n) / n
            };
            (node_id(1, parent), format!("{}-{n}", random.word()))
        };
        // Most folders hold a handful of files, and one in fifty hundreds.
        let count = if random.below(50) == 0 {
            100 + random.below(200)
        } else {
            random.below(10)
        };
        let files: Vec<ScannedFile> = (0..count).map(|i| file(&mut random, i)).collect();
        events.push(ScanEvent::Dir {
            id: node_id(1, n),
            parent,
            name,
            mtime: files.iter().map(|file| file.mtime).max().unwrap_or(0),
            files,
        });
    }
    events.push(ScanEvent::ScanDone {
        outcome: ScanOutcome::Complete,
    });
    events
}

fn file(random: &mut Random, i: u64) -> ScannedFile {
    let word = random.word();
    let mut share = random.below(100);
    let extension = EXTENSIONS.iter().find(|&&(_, percent)| {
        let this = share < percent;
        share = share.saturating_sub(percent);
        this
    });
    ScannedFile {
        name: extension.map_or_else(
            || format!("{word}{i}"),
            |(extension, _)| format!("{word}{i}.{extension}"),
        ),
        // From bytes to 256 MiB, with as many files in each power of two: small ones are the most
        // of the files, and big ones the most of the bytes.
        size: (1 << random.below(28)) + random.below(1 << 10),
        mtime: 1_500_000_000 + random.below(250_000_000) as i64,
    }
}

/// The tree a finished scan of `folders` folders leaves.
pub fn scanned_tree(folders: u64) -> DirTree {
    let mut tree = DirTree::new();
    for event in scan_events(folders) {
        tree.apply(event);
    }
    tree
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_scan_is_the_same_every_time() {
        assert_eq!(format!("{:?}", scan_events(500)), format!("{:?}", scan_events(500)));
    }

    /// The benchmarks say little about a real disk if the tree stops looking like one.
    #[test]
    fn the_tree_is_shaped_like_a_disk() {
        let tree = scanned_tree(FOLDERS);
        assert!(tree.is_complete());
        assert_eq!(
            tree.nodes().len() as u64,
            FOLDERS,
            "a folder was lost, or two share an id"
        );

        let files: usize = tree.nodes().values().map(|node| node.files().len()).sum();
        assert!((100_000..250_000).contains(&files), "{files} files");

        let depth = |mut id: u64| {
            let mut depth = 0;
            while let Some(node) = tree.node(id) {
                id = node.parent();
                depth += 1;
            }
            depth
        };
        let deepest = tree.nodes().keys().map(|&id| depth(id)).max().unwrap();
        assert!((10..100).contains(&deepest), "{deepest} levels");
        let widest = tree.nodes().values().map(|node| node.children().len()).max().unwrap();
        assert!(widest > 20, "at most {widest} subfolders");
    }
}
