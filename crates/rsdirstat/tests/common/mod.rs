#![allow(dead_code)]

use std::io::{BufRead, BufReader};
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant, SystemTime};

use futures_util::FutureExt;
use playwright_rs::protocol::WaitForFunctionOptions;
use rsdirstat_core::scan::ScanEvent;
use rsdirstat_core::tree::DirTree;

#[cfg(target_os = "linux")]
pub use rsdirstat_linux as scanner;
#[cfg(target_os = "macos")]
pub use rsdirstat_macos as scanner;
#[cfg(target_os = "windows")]
pub use rsdirstat_windows as scanner;

/// The tree a scan of `root` with the default options builds, which must be complete.
pub fn scan_to_tree(root: &Path) -> DirTree {
    let (tx, rx) = mpsc::channel();
    let root = root.to_path_buf();
    let handle =
        std::thread::spawn(move || scanner::scan::scan(&root, Default::default(), tx, Default::default()).unwrap());
    // The scan's own failure first, before what it left out.
    handle.join().unwrap();
    tree_from(rx)
}

/// The tree a scan's `events` build, which must be complete.
pub fn tree_from(events: mpsc::Receiver<ScanEvent>) -> DirTree {
    let mut tree = DirTree::new();
    // `ScanDone` is the last event, and applying it recomputes the sizes.
    for event in events {
        tree.apply(event);
    }
    assert!(tree.is_complete(), "the scan must read everything");
    tree
}

/// Ensure the trunk frontend bundle is built and up to date; debug builds of the server read it
/// from `crates/rsdirstat/dist` on disk (rust-embed only embeds in release), so the e2e/visual
/// tests need it, and a bundle older than the frontend sources would test stale code. This is
/// test-only orchestration (it never runs during a normal `cargo build`), so it does not
/// reintroduce a build script.
///
/// nextest runs every test in its own process, so a `std::sync::Once` cannot serialize this —
/// dozens of test processes would launch `trunk build` concurrently and race on trunk's shared
/// wasm-bindgen download. Each process takes an OS file lock, which the OS releases when the
/// process exits (so a killed run can't leave the next one waiting), and the first to find the
/// bundle stale rebuilds it. CI builds it up front, so there it is always fresh.
fn ensure_frontend_built() {
    // Trunk.toml lives at the workspace root (two levels up from this crate).
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    std::fs::create_dir_all(root.join("target")).unwrap();
    let lock = std::fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(root.join("target/.trunk-build.lock"))
        .unwrap();
    lock.lock().unwrap();
    if frontend_is_fresh(&root) {
        return;
    }
    let status = Command::new("trunk")
        .arg("build")
        .current_dir(&root)
        .status()
        .expect("failed to run `trunk build` — is trunk installed? (cargo install trunk)");
    assert!(status.success(), "trunk build failed with status {status}");
}

/// Whether the bundle exists and is newer than everything trunk builds it from.
fn frontend_is_fresh(root: &Path) -> bool {
    let Ok(built) =
        std::fs::metadata(root.join("crates/rsdirstat/dist/rsdirstat-wasm_bg.wasm")).and_then(|m| m.modified())
    else {
        return false;
    };
    [
        "crates/wasm",
        "crates/protocol/src",
        "crates/protocol/Cargo.toml",
        "Cargo.toml",
        "Trunk.toml",
        "Cargo.lock",
    ]
    .iter()
    .all(|input| newest_mtime(&root.join(input)) <= built)
}

fn newest_mtime(path: &Path) -> SystemTime {
    let Ok(meta) = std::fs::metadata(path) else {
        return SystemTime::UNIX_EPOCH;
    };
    let own = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
    if !meta.is_dir() {
        return own;
    }
    std::fs::read_dir(path)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| newest_mtime(&entry.path()))
        .fold(own, SystemTime::max)
}

pub struct TestServer {
    child: Child,
    /// The address it prints, which starts a browser's session: `http://127.0.0.1:<port>/?token=…`.
    pub url: String,
}

impl TestServer {
    pub fn start(scan_path: &Path) -> Self {
        Self::spawn(&["--port", "0", "--no-open", scan_path.to_str().unwrap()])
    }

    pub fn start_picker() -> Self {
        Self::spawn(&["--port", "0", "--no-open"])
    }

    /// Like `start`, but with `--wait`: the scan begins when the page's Start button is clicked.
    pub fn start_waiting(scan_path: &Path) -> Self {
        Self::spawn(&["--port", "0", "--no-open", "--wait", scan_path.to_str().unwrap()])
    }

    fn spawn(args: &[&str]) -> Self {
        ensure_frontend_built();
        let mut command = Command::new(env!("CARGO_BIN_EXE_rsdirstat"));
        command.args(args).stderr(Stdio::piped()).stdout(Stdio::null());
        // In a process group of its own, so `stop` can send it Ctrl+Break.
        #[cfg(windows)]
        std::os::windows::process::CommandExt::creation_flags(
            &mut command,
            windows_sys::Win32::System::Threading::CREATE_NEW_PROCESS_GROUP,
        );
        let mut child = command.spawn().expect("failed to start rsdirstat");

        // Every line the server writes goes on to the test's own stderr, which nextest shows when
        // the test fails: a scan error, a panic or a missing frontend bundle is often the reason.
        // The lines also come here, for the address, and for the failure message of a server that
        // never prints one. Once the address is found nobody receives them, and the sends fail.
        let stderr = child.stderr.take().unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                eprintln!("[server] {line}");
                let _ = tx.send(line);
            }
        });

        // The guard first, so a server that never prints its URL is stopped (its `Drop`) rather
        // than left running: a `Child` dropped on its own keeps the process alive.
        let mut server = TestServer {
            child,
            url: String::new(),
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut before = Vec::new();
        loop {
            match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(line) => match line.strip_prefix("Listening on ") {
                    Some(url) => {
                        server.url = url.to_string();
                        return server;
                    }
                    None => before.push(line),
                },
                Err(RecvTimeoutError::Timeout) => panic!(
                    "the server did not print its URL within 10s; it wrote:\n{}",
                    before.join("\n")
                ),
                // Its stderr closed: the server has exited, or is about to.
                Err(RecvTimeoutError::Disconnected) => {
                    let status = server
                        .wait_for_exit(Duration::from_secs(1))
                        .map_or_else(|| "still running".to_string(), |status| status.to_string());
                    panic!(
                        "the server closed its stderr ({status}) without printing its URL; it wrote:\n{}",
                        before.join("\n")
                    );
                }
            }
        }
    }

    /// `host:port`, as a `Host` header names the server.
    pub fn authority(&self) -> &str {
        let rest = self.url.trim_start_matches("http://");
        rest.split_once('/').map_or(rest, |(authority, _)| authority)
    }

    /// The port it listens on.
    pub fn port(&self) -> u16 {
        self.authority().rsplit_once(':').unwrap().1.parse().unwrap()
    }

    /// The session's token, from the address.
    pub fn token(&self) -> &str {
        self.url.rsplit_once("token=").expect("the URL carries a token").1
    }

    /// The cookie a browser gets for the session, as a `Cookie` header's value, for requests made
    /// without one.
    pub fn cookie(&self) -> String {
        format!("rsdirstat-{}={}", self.port(), self.token())
    }

    pub fn is_running(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    /// Wait up to `timeout` for the server to exit; how it exited, if it did.
    pub fn wait_for_exit(&mut self, timeout: Duration) -> Option<ExitStatus> {
        wait_for_exit(&mut self.child, timeout)
    }

    /// Stop the server the way a terminal would (SIGTERM, or Ctrl+Break on Windows) and wait for it
    /// to exit, killing it after 10s. A clean exit writes the server's coverage data, which a kill
    /// would lose.
    pub fn stop(&mut self) -> ExitStatus {
        // Never signal a process that has already exited: its id may belong to another by now.
        if let Ok(Some(status)) = self.child.try_wait() {
            return status;
        }
        let stopped = match ask_to_stop(&self.child) {
            Ok(()) => self.wait_for_exit(Duration::from_secs(10)),
            // Nothing will stop it but a kill, so no use waiting for one.
            Err(error) => {
                eprintln!("couldn't ask the server to stop ({error}), so killing it: its coverage data is lost");
                None
            }
        };
        stopped.unwrap_or_else(|| {
            let _ = self.child.kill();
            self.child.wait().expect("failed to wait for rsdirstat")
        })
    }
}

/// Send `child` SIGTERM, as a terminal's `kill` does.
#[cfg(unix)]
fn ask_to_stop(child: &Child) -> std::io::Result<()> {
    let pid = libc::pid_t::try_from(child.id()).expect("a process id fits a pid_t");
    // SAFETY: `kill` takes two integers and touches none of this process's memory. And it reaches
    // the server, not another process that has taken its id: the caller found the child still
    // running, and until it is waited for, even once it has exited, its id stays its own.
    if unsafe { libc::kill(pid, libc::SIGTERM) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// Send `child` Ctrl+Break, as pressing it in its console would. It goes to the child's process
/// group, which is the child alone (see `TestServer::spawn`).
#[cfg(windows)]
fn ask_to_stop(child: &Child) -> std::io::Result<()> {
    use windows_sys::Win32::System::Console::{CTRL_BREAK_EVENT, GenerateConsoleCtrlEvent};
    // SAFETY: `GenerateConsoleCtrlEvent` takes two integers and touches none of this process's
    // memory. And the group it signals is the server's alone: the caller found the child still
    // running, and until it is waited for, even once it has exited, its id stays its own.
    if unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, child.id()) } != 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Wait up to `timeout` for `child` to exit; how it exited, if it did.
pub fn wait_for_exit(child: &mut Child, timeout: Duration) -> Option<ExitStatus> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(Some(status)) = child.try_wait() {
            return Some(status);
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The files of the test tree, by their paths from its root, with their sizes: 17.3 MB in all.
/// Tests that check a total the page shows add it up from here, so the two can't disagree.
pub const TEST_FILES: &[(&str, u64)] = &[
    ("src/main.rs", 5_000_000),
    ("src/lib.rs", 3_000_000),
    ("src/nested/deep.rs", 1_000_000),
    ("docs/readme.md", 2_000_000),
    ("docs/guide.txt", 1_500_000),
    ("assets/logo.png", 4_000_000),
    ("assets/style.css", 800_000),
];

/// The total size of the test tree's files that `keep` keeps, given each one's name (not its path)
/// and size, as a filter sees them.
pub fn test_files_size(keep: impl Fn(&str, u64) -> bool) -> u64 {
    TEST_FILES
        .iter()
        .map(|&(path, size)| (path.rsplit('/').next().unwrap(), size))
        .filter(|&(name, size)| keep(name, size))
        .map(|(_, size)| size)
        .sum()
}

/// The test tree (`TEST_FILES`), in a new temporary folder.
pub fn create_test_dir() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    write_test_tree(dir.path());
    dir
}

/// The test tree in a folder named `fixture` in a new temporary folder; the folder to scan, and
/// the guard that removes it. A scan of it shows the same root in the breadcrumb on every run,
/// where the temporary folder's own name is random, as a screenshot needs.
pub fn create_named_test_dir() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("fixture");
    write_test_tree(&root);
    (dir, root)
}

fn write_test_tree(root: &Path) {
    for &(path, size) in TEST_FILES {
        let path = path.split('/').fold(root.to_path_buf(), |path, part| path.join(part));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, vec![0u8; size as usize]).unwrap();
    }
}

/// Launch `browser_name` ("chromium", "firefox" or "webkit"), with no page open.
pub async fn launch(browser_name: &str) -> (playwright_rs::Playwright, playwright_rs::Browser) {
    let pw = playwright_rs::Playwright::launch().await.unwrap();
    let browser = match browser_name {
        "chromium" => pw.chromium().launch().await.unwrap(),
        "firefox" => pw.firefox().launch().await.unwrap(),
        "webkit" => pw.webkit().launch().await.unwrap(),
        _ => panic!("unknown browser: {browser_name}"),
    };
    (pw, browser)
}

/// A new page in `browser`, with a `width` × `height` viewport, in a context of its own (a fresh
/// profile: no cookies or storage shared with any other page).
pub async fn new_page(browser: &playwright_rs::Browser, width: u32, height: u32) -> playwright_rs::Page {
    let page = browser.new_page().await.unwrap();
    page.add_init_script(RECORD_CSP_VIOLATIONS).await.unwrap();
    page.set_viewport_size(playwright_rs::Viewport { width, height })
        .await
        .unwrap();
    page
}

/// Run on every page before its own scripts: keeps what the page's Content-Security-Policy blocks,
/// for `assert_no_csp_violations`. Not what WebKit's Web Inspector, through which Playwright drives
/// WebKit, blocks itself: it adds an inline `<style>` as a case fills a field or picks an option,
/// and reports it synchronously, with its own `web-inspector://` script on the stack.
const RECORD_CSP_VIOLATIONS: &str = "window.cspViolations = [];
document.addEventListener('securitypolicyviolation', e => {
    if (!new Error().stack.includes('web-inspector://'))
        window.cspViolations.push(`${e.effectiveDirective} ${e.blockedURI}`);
});";

/// Fail if the page's Content-Security-Policy blocked anything: the page should need nothing it
/// refuses.
pub async fn assert_no_csp_violations(page: &playwright_rs::Page) {
    let blocked = page
        .evaluate::<Option<Vec<String>>>("() => window.cspViolations ?? null", ())
        .await
        .unwrap()
        .expect("no CSP violation recorder on the page: open it with `new_page`");
    assert!(
        blocked.is_empty(),
        "the page's Content-Security-Policy blocked: {}",
        blocked.join("; ")
    );
}

/// Wait for the server's `ScanStart` to reach the page, which then shows the scan's running time in
/// the status bar (or, for a quick scan, its summary). It comes before the scan finds anything, so
/// this is quick whatever the disk's size.
pub async fn wait_for_scan_start(page: &playwright_rs::Page, what: &str) {
    page.wait_for_function(
        "() => /Scanning|dirs/.test(document.querySelector('#status')?.textContent ?? '')",
        WaitForFunctionOptions::default().timeout(10_000.0),
    )
    .await
    .expect(what);
}

/// Take every permission from `path` until the guard is dropped, which gives them back even when the
/// test fails, so its temporary folder can still be removed.
#[cfg(unix)]
pub fn lock(path: &Path) -> Unlock {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o000)).unwrap();
    Unlock(path.to_path_buf())
}

/// See `lock`.
#[cfg(unix)]
pub struct Unlock(PathBuf);

#[cfg(unix)]
impl Drop for Unlock {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
    }
}

/// Wait for the scan to finish and its last layout to be drawn, so callers can assert on or
/// screenshot a stable treemap.
pub async fn wait_for_scan_done(page: &playwright_rs::Page) {
    wait_for_layout_after(page, 0).await;
}

/// How many layouts the page has received (`data-layout-seq` on the canvas, 0 before the first).
/// Read it before an action that should produce a new layout, then pass it to
/// [`wait_for_layout_after`].
pub async fn layout_seq(page: &playwright_rs::Page) -> u64 {
    page.evaluate(
        "() => Number(document.querySelector('#treemap')?.dataset.layoutSeq ?? 0)",
        (),
    )
    .await
    .unwrap()
}

/// Wait until the page has received a layout newer than `after`, the scan is done, and that
/// layout's final frame is drawn (any zoom animation has finished).
///
/// The frontend writes these markers as `data-*` attributes on the canvas, so the wait polls
/// inside the page: one driver round-trip, and the driver enforces the timeout, so a hang reports
/// `Timeout 10000ms exceeded` instead of a bare panic.
pub async fn wait_for_layout_after(page: &playwright_rs::Page, after: u64) {
    let settled = format!(
        "() => {{ const d = document.querySelector('#treemap')?.dataset; \
         return !!d && Number(d.layoutSeq) > {after} && d.scanDone === 'true' \
         && d.renderedSeq === d.layoutSeq; }}"
    );
    page.wait_for_function(&settled, WaitForFunctionOptions::default().timeout(10_000.0))
        .await
        .unwrap_or_else(|e| panic!("no settled layout after #{after} within 10 seconds: {e}"));
}

/// Assert that the page gets no layout newer than `after` within a second: long enough for one sent
/// in response to whatever the caller just did to arrive.
pub async fn assert_no_layout_after(page: &playwright_rs::Page, after: u64, message: &str) {
    let newer = format!("() => Number(document.querySelector('#treemap')?.dataset.layoutSeq ?? 0) > {after}");
    let arrived = page
        .wait_for_function(&newer, WaitForFunctionOptions::default().timeout(1_000.0))
        .await;
    assert!(arrived.is_err(), "{message}");
}

/// Directory where Playwright failure traces are written. Only failed attempts
/// populate it, including ones a nextest retry then passed; CI uploads it as an
/// artifact so a red or flaky cross-OS browser run is debuggable postmortem
/// (DOM snapshots + screenshots + console/network timeline).
pub fn trace_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/traces")
}

/// Build a filesystem-safe, unique trace label from the browser and the test
/// body's name. `name` is typically `std::any::type_name::<F>()` (e.g.
/// `"e2e::page_title"`); we keep the final path segment.
pub fn trace_label(browser: &str, name: &str) -> String {
    let short = name.rsplit("::").next().unwrap_or(name);
    let safe: String = short
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    format!("{browser}-{safe}")
}

/// Run `body` with Playwright tracing active on `page`'s context, saving the
/// trace to `tests/traces/<label>.zip` only if the body fails — either by
/// panicking (an assertion) or by returning `Err`. On success the trace is
/// discarded, but a zip an earlier failed attempt saved is kept: a test that
/// fails and then passes on a retry is the flake whose trace is worth having.
/// Panics are re-raised afterwards so the test still fails as usual. This
/// mirrors Playwright's own `retain-on-failure` trace policy.
///
/// Tracing is best-effort: if it can't be started (e.g. an unexpected driver
/// state) the body still runs untraced, so tracing never turns a green test red.
pub async fn with_trace<F, T, E>(page: &playwright_rs::Page, label: &str, body: F) -> Result<T, E>
where
    F: std::future::Future<Output = Result<T, E>>,
{
    let tracing = trace_start(page, label).await;
    let outcome = AssertUnwindSafe(body).catch_unwind().await;
    let failed = !matches!(outcome, Ok(Ok(_)));
    trace_stop(tracing, label, failed).await;
    match outcome {
        Ok(result) => result,
        Err(payload) => std::panic::resume_unwind(payload),
    }
}

/// [`with_trace`] for bodies that signal failure only by panicking (the e2e
/// tests, which assert rather than return `Result`). Keeps the `Infallible`
/// plumbing in one place instead of at every call site.
pub async fn with_trace_unit<F>(page: &playwright_rs::Page, label: &str, body: F)
where
    F: std::future::Future<Output = ()>,
{
    let _ = with_trace(page, label, async move {
        body.await;
        Ok::<(), std::convert::Infallible>(())
    })
    .await;
}

async fn trace_start(page: &playwright_rs::Page, label: &str) -> Option<playwright_rs::Tracing> {
    let tracing = page.context().ok()?.tracing().await.ok()?;
    tracing
        .start(Some(
            playwright_rs::TracingStartOptions::default()
                .name(label)
                .screenshots(true)
                .snapshots(true),
        ))
        .await
        .ok()?;
    Some(tracing)
}

async fn trace_stop(tracing: Option<playwright_rs::Tracing>, label: &str, failed: bool) {
    let Some(tracing) = tracing else { return };
    let path = trace_dir().join(format!("{label}.zip"));
    if !failed {
        // Discard the in-memory trace. A zip an earlier attempt of this case left is kept: under
        // nextest's retries that is a flaky test's failure, which CI uploads (see ci.yml).
        let _ = tracing.stop(None).await;
        return;
    }
    let _ = std::fs::create_dir_all(trace_dir());
    let opts = playwright_rs::TracingStopOptions::default().path(path.to_string_lossy().into_owned());
    if tracing.stop(Some(opts)).await.is_ok() {
        // Surface the path so it's greppable in CI logs alongside the failure.
        eprintln!("playwright trace saved: {}", path.display());
    }
}
