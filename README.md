# rsdirstat

[![CI](https://github.com/rikshot/rsdirstat/actions/workflows/ci.yml/badge.svg)](https://github.com/rikshot/rsdirstat/actions/workflows/ci.yml)
[![codecov](https://codecov.io/gh/rikshot/rsdirstat/branch/main/graph/badge.svg)](https://codecov.io/gh/rikshot/rsdirstat)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](https://github.com/rikshot/rsdirstat/blob/main/LICENSE)
![Platforms](https://img.shields.io/badge/platforms-macOS%20%7C%20Linux%20%7C%20Windows-informational)

Fast, cross-platform disk usage analyzer with an interactive treemap GUI.

<!-- Absolute URL: crates.io resolves relative paths against crates/rsdirstat/, where the image isn't. -->
![rsdirstat showing a treemap of the macOS Command Line Tools, with a tooltip on libclang.dylib](https://raw.githubusercontent.com/rikshot/rsdirstat/main/assets/screenshot.png)

## Features

- **Multi-threaded scanning** using platform-native APIs for maximum speed
  - macOS: `getattrlistbulk` for batch directory + metadata reads
  - Linux: `getdents64` + `statx` via raw syscalls, so it needs kernel 4.11 or later, the first
    with `statx`
  - Windows: `GetFileInformationByHandleEx(FileIdBothDirectoryInfo)`; scanning a whole NTFS drive
    as administrator, it reads the drive's file index (the MFT) straight off the disk instead,
    several times faster
- **Interactive treemap GUI** served as a local web app over WebSocket
  - Squarified treemap layout with zoom navigation, updated live while the scan runs
  - Color by file type or modification time
  - Filter by extension, size, or name
  - Click to navigate, right-click to reveal in file manager
- **CLI mode** for quick top-N reports

## Installation

### Homebrew (macOS / Linux)

```sh
brew install rikshot/tap/rsdirstat
```

### Prebuilt binaries

No Rust toolchain required — the installer scripts drop a self-contained binary for your
platform onto your `PATH`:

**macOS / Linux**

```sh
curl --proto '=https' --tlsv1.2 -LsSf https://github.com/rikshot/rsdirstat/releases/latest/download/rsdirstat-installer.sh | sh
```

**Windows (PowerShell)**

```powershell
powershell -ExecutionPolicy Bypass -c "irm https://github.com/rikshot/rsdirstat/releases/latest/download/rsdirstat-installer.ps1 | iex"
```

Or download an archive for your platform directly from the
[latest release](https://github.com/rikshot/rsdirstat/releases/latest).

### With Cargo

```sh
cargo binstall rsdirstat           # fetches the prebuilt binaries from the GitHub release
cargo install --locked rsdirstat   # compiles from source (requires Rust 1.89+, edition 2024)
```

`--locked` builds with the dependency versions in the published `Cargo.lock`, the ones the
release was tested with, rather than the newest each dependency allows.

Every method installs two binaries: **`rsdirstat`** (the GUI server, with the web frontend
embedded — a single self-contained binary, no extra files needed) and **`rsdirstat-cli`**
(the terminal top-N reporter). To build the frontend bundle from a checkout, see
[Building](#building).

## Usage

### GUI

```sh
rsdirstat                 # no path: pick a volume in the browser, then scan
rsdirstat [path]          # scan a path, opens the treemap in your browser
rsdirstat --all [path]    # cross filesystem boundaries (not into /proc or /sys; on Windows, not into volumes mounted in folders)
rsdirstat --threads 16 [path]  # scan with 16 threads (default: one per CPU; two per CPU on Linux; at most 4 on macOS)
rsdirstat --no-mft [path]      # Windows: walk the folders even as administrator
rsdirstat --port 8080 [path]   # fixed port (default: random)
rsdirstat --no-open [path]     # don't auto-open the browser
rsdirstat --wait [path]        # show a Start button instead of scanning at once (for profiling)
```

`rsdirstat` prints the address it serves (`Listening on http://127.0.0.1:<port>/?token=…`) and
opens it in your browser; with `--no-open`, open that address yourself. It stops on Ctrl-C, or by itself a few seconds after the last browser tab
is closed (reloading the page is fine).

The server only listens on `127.0.0.1`, and only answers the page it opened: the address carries
a random token, made anew each run, which the browser trades for a cookie before it goes on to the
page (so the token doesn't stay in the address bar), and requests from other websites open in your
browser, or from pages that other servers on your machine serve, are refused. So neither other
machines, nor other users on yours, nor other websites can read the file listing or start a scan.
Nothing leaves your machine. (The address says `127.0.0.1`, not `localhost`: for that name a
browser tries IPv6's `[::1]` first, where rsdirstat doesn't listen and another user could.)

### The treemap

Every file is a rectangle sized by its share of the disk space; each folder is a box with a
header showing its name and total size, with its contents drawn inside. Files too small to
draw are grouped into one *(other files)* block per folder.

- **Hover** a rectangle to see its name, size, share of the current view and modification
  date; its path is shown at the bottom.
- **Click** a folder to zoom into it. The breadcrumb bar at the top shows where you are —
  click any parent to zoom back out.
- **Right-click** a file or folder to reveal it in Finder, Explorer or your file manager.
- **Depth** sets how many levels below the current folder are drawn (1–10, default 6).
  Folders below that depth, or too small to fit their contents, are drawn as a single
  block — click one to zoom in.
- **Color** by **Type** colors files by kind: images green, video blue, audio purple, text
  yellow, fonts pink, and most others (binaries, archives, documents, ...) red; a folder drawn
  as a single block gets a color from its name. **Age** colors files and folders by
  modification time, from red (oldest) to green (newest).
- **Filters** narrow the treemap to matching files, and folder sizes are recomputed from just
  those: **Ext** takes a comma-separated list of extensions (`mp4,mov`; `.mp4`, `*.mp4` and
  `tar.gz` work too), **Name** matches part of the file name (case-insensitive), and **Min**
  hides files smaller than the given size. **Clear** resets them.
- **Rescan** scans the same path again; **Change** goes back to the volume picker.
- Each browser tab has its own view: zooming, depth, colors and filters in one tab leave the others
  as they are.

### CLI

```sh
rsdirstat-cli [path]          # top 10 directories by size
rsdirstat-cli --files [path]  # top 10 files by size
rsdirstat-cli --top 20 [path] # show more results
rsdirstat-cli --all [path]    # cross filesystem boundaries (not into /proc or /sys; on Windows, not into volumes mounted in folders)
rsdirstat-cli --threads 16 [path] # scan with 16 threads (default: one per CPU; two per CPU on Linux; at most 4 on macOS)
rsdirstat-cli --no-mft [path]     # Windows: walk the folders even as administrator
```

### What a scan counts

The treemap and the CLI count every file once, at its size (its length, as `ls -l` shows it):

- A file with several names (hardlinks) counts under the first name the scan finds, and a folder
  reachable under two (a bind mount, a macOS firmlink) is read once.
- A cloud file that isn't on this machine (a Dropbox, OneDrive or iCloud placeholder) counts as 0.
  The scan never downloads one, nor fetches the contents of a cloud folder.
- Symlinks and junctions aren't followed or counted.
- Other filesystems mounted inside the scanned folder are left out unless you pass `--all`. Even
  then, Linux's `/proc`, `/sys` and the like are left out, and so are volumes mounted in folders on
  Windows.
- Folders you have no permission to read are left out quietly. A folder that can't be read in full
  for any other reason is reported in the terminal, and so is one that stops answering for 30
  seconds (a dead network mount, say), which ends the scan. Either way the scan is marked
  incomplete, in the status bar and by the CLI, which then exits with status 1, as `du` does.

## Building

The browser frontend is a Rust/WASM app built with [trunk](https://trunkrs.dev), which
drives `wasm-bindgen` and `wasm-opt` for you. A release build **embeds** the bundle into the
`rsdirstat` binary (via `rust-embed`), so the result is a single self-contained executable —
no separate files to deploy.

```sh
rustup target add wasm32-unknown-unknown
cargo install trunk

# trunk runs from the project root (Trunk.toml lives there) and writes the bundle to
# crates/rsdirstat/dist (git-ignored). Build it first, then the release binary embeds it:
trunk build --release
cargo build --release
```

For frontend development, debug builds read the bundle from `crates/rsdirstat/dist` on disk
instead of embedding it, so run `trunk watch` (rebuilds on change) alongside
`cargo run -p rsdirstat` and just refresh the browser.

Only the native platform scanner is compiled in: each scanner crate is empty on any other OS.
Release binaries are built natively on each platform by the release workflow. Cross-compiling
needs a C cross-compiler for the target as well as the Rust target, because `mimalloc` is a C
library.

## Development

The test suite runs with [cargo-nextest](https://nexte.st). The browser tests (`e2e_*`,
`visual_*`) drive the real server in Chromium, Firefox and WebKit through
[playwright-rs](https://crates.io/crates/playwright-rs), whose CLI must match the version in
`Cargo.lock`:

```sh
cargo install --locked cargo-nextest trunk
cargo install --locked playwright-rs@0.22.0 --features cli   # the version in Cargo.lock
playwright-rs install chromium firefox webkit   # add --with-deps on Linux

cargo nextest run   # the browser tests build the frontend first if it's missing or stale
```

The cross-browser cases run as one test per browser (`e2e_chromium`, `e2e_firefox`, `e2e_webkit`),
each launching its browser once. To run only some cases, name them:
`RSDIRSTAT_E2E_CASES=navigate,reload cargo nextest run -E 'test(e2e_firefox)'`.

The visual tests compare screenshots against baselines in `crates/rsdirstat/tests/snapshots/`. CI
uses the committed set for its OS (`linux/`, `macos/`, `windows/`), recorded on CI's own runners,
and fails if one is missing. Your machine renders text differently from those runners, so local
runs use `local/` instead: git-ignored, recorded on the first run, and re-recorded when you delete
it.

After an intentional change to what the treemap draws, re-record the committed baselines: push the
change, run the **Update visual baselines** workflow on that branch
(`gh workflow run visual-baselines.yml --ref <branch>`), then run
`scripts/download-visual-baselines.sh` to put its results in place for review and commit.

Pull requests and pushes to `main` that touch the tree, the layout or the protocol also run the
benchmarks in `crates/bench`, which count the instructions these take with
[Gungraun](https://github.com/gungraun/gungraun) and fail if one takes over 5% more than before.
That's a reason to look, not a rule: the check isn't required. They need Valgrind, so Linux:
`cargo bench -p rsdirstat-bench --features callgrind`. `scripts/bench.sh` times whole scans.

## Project Structure

```
crates/
  core/       Shared library: directory tree, scan work queue, treemap layout, filters, colors
  protocol/   Shared wire protocol for server and wasm frontend
  rsdirstat/  App crate — `rsdirstat` (axum + WebSocket GUI) and `rsdirstat-cli` binaries
  wasm/       Browser frontend compiled to WebAssembly (embedded into rsdirstat)
  macos/      macOS scanner
  linux/      Linux scanner
  windows/    Windows scanner
  bench/      Benchmarks of core and protocol, counted in instructions (unpublished)
```

## License

[MIT](https://github.com/rikshot/rsdirstat/blob/main/LICENSE)
