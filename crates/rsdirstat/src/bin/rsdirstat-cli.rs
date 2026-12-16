#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use anyhow::Result;
use clap::Parser;
use rsdirstat_core::scan::{ScanEvent, ScannedFile};
use rsdirstat_core::tree::DirTree;
use rsdirstat_protocol::format_size;

#[path = "../scanning.rs"]
mod scanning;
use scanning::{ScanArgs, scanner};

#[derive(Parser)]
#[command(
    name = "rsdirstat-cli",
    version,
    about = "Blazing fast disk usage scanner",
    after_help = "Exits with 1, as du does, when some folders couldn't be read and the results are incomplete."
)]
struct Args {
    /// Path to scan
    #[arg(default_value = ".")]
    path: PathBuf,

    /// Show individual files instead of directories
    #[arg(long)]
    files: bool,

    /// Number of results to display
    #[arg(long, default_value_t = 10)]
    top: usize,

    #[command(flatten)]
    scan: ScanArgs,
}

/// The results, then, like `du`, a failure if they're incomplete: a script sees what was found, and
/// can tell it isn't everything.
fn main() -> Result<ExitCode> {
    let Args {
        path,
        files: list_files,
        top,
        scan,
    } = Args::parse();
    #[cfg(windows)]
    scanner::fail_critical_errors();

    let (tx, rx) = std::sync::mpsc::channel();
    let options = scan.into();
    let handle = std::thread::spawn(move || scanner::scan::scan(&path, options, tx, Arc::default()));

    let mut tree = DirTree::new();
    // With `--files`, the largest files so far as (size, directory, name), the smallest on top to
    // be dropped first.
    let mut files = BinaryHeap::new();

    let mut done = false;
    while !done && let Ok(event) = rx.recv() {
        match event {
            // The tree only needs each directory's total, so files are kept (outside the tree, and
            // only the largest) only when listing them.
            ScanEvent::Dir {
                id,
                parent,
                name,
                mtime,
                files: dir_files,
            } => {
                let size = ScannedFile::total(&dir_files);
                if list_files {
                    for file in dir_files {
                        files.push(Reverse((file.size, id, file.name)));
                        if files.len() > top {
                            files.pop();
                        }
                    }
                }
                tree.insert_dir_deferred(id, parent, name, size, mtime);
            }
            // `ScanDone`, the last event, computes the totals.
            event => {
                done = matches!(event, ScanEvent::ScanDone { .. });
                tree.apply(event);
            }
        }
    }

    // A scan that sent `ScanDone` succeeded, and what it still has to free isn't waited for. One
    // that didn't is, for its error; without one, its totals were never computed.
    if !done {
        handle.join().map_err(|_| anyhow::anyhow!("scan thread panicked"))??;
        tree.recompute_totals();
    }
    if !tree.is_complete() {
        eprintln!("Some folders couldn't be read (see above), so these results are incomplete.");
    }

    if list_files {
        // Sorted by `Reverse`, so largest first.
        print_entries(
            files
                .into_sorted_vec()
                .into_iter()
                .map(|Reverse((size, parent, name))| (tree.full_path(parent).unwrap_or_default().join(name), size)),
        )?;
    } else {
        let mut dirs: Vec<(u64, u64)> = tree.nodes().iter().map(|(&id, node)| (id, node.size())).collect();
        top_n(&mut dirs, top, |&(_, size)| size);
        print_entries(
            dirs.iter()
                .map(|&(id, size)| (tree.full_path(id).unwrap_or_default(), size)),
        )?;
    }
    Ok(if tree.is_complete() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

/// Keep only the `n` entries with the largest `key`, sorted largest first.
fn top_n<T>(items: &mut Vec<T>, n: usize, key: impl Fn(&T) -> u64) {
    let n = n.min(items.len());
    if n == 0 {
        items.clear();
        return;
    }
    items.select_nth_unstable_by_key(n - 1, |item| Reverse(key(item)));
    items.truncate(n);
    items.sort_unstable_by_key(|item| Reverse(key(item)));
}

/// Print `entries`, stopping without complaint once whatever reads the output has stopped reading
/// it (`rsdirstat-cli | head`): `println!` would panic there.
fn print_entries(entries: impl Iterator<Item = (PathBuf, u64)>) -> Result<()> {
    let rows: Vec<(String, PathBuf)> = entries.map(|(path, size)| (format_size(size), path)).collect();
    let width = rows.iter().map(|(size, _)| size.len()).max().unwrap_or(0);
    // Buffered: stdout writes each line on its own otherwise, a syscall per row.
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    let written = rows
        .iter()
        .try_for_each(|(size, path)| writeln!(out, "{size:>width$}  {}", path.display()))
        .and_then(|()| out.flush());
    match written {
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
        written => Ok(written?),
    }
}
