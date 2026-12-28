use std::collections::BTreeMap;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

use guise_cdp::{CdpError, StealthCdpClient};
use guise_profile::{
    FingerprintProfile, HostOs, LaunchArgOptions, launch_environment, to_chromium_args,
};
use serde::Serialize;
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tracing::{debug, info, warn};

use crate::error::PoolError;
use crate::process_guard::{ChildGuard, configure_child_isolation};

/// Unique ASCII switch baked into `fingerprint-chromium` binaries (`000-add-fingerprint-switches.patch`).
const FINGERPRINT_BINARY_MARKER: &[u8] = b"fingerprint-hardware-concurrency";

/// Distinguishes a patched `fingerprint-chromium` binary from standard Chrome/Chromium.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BrowserKind {
    FingerprintChromium,
    StockChromium,
}

#[derive(Debug, Clone, Serialize)]
pub struct BrowserCapabilities {
    pub path: PathBuf,
    pub kind: BrowserKind,
    pub supports_fingerprint_switches: bool,
}

#[derive(Debug, Clone)]
pub struct LaunchConfig {
    pub executable_path: Option<PathBuf>,
    /// When `false` (default), launching stock Chrome/Chromium fails loudly because
    /// `--fingerprint` switches would be silently ignored.
    pub allow_stock_chromium: bool,
    pub headless: bool,
    pub low_memory_mode: bool,
    pub no_sandbox: bool,
    pub startup_timeout: Duration,
    /// Optional persistent `--user-data-dir`. When `None`, an ephemeral temp dir is used and deleted on exit.
    pub persistent_profile_dir: Option<PathBuf>,
    /// Browser-wide `--proxy-server`. Needed for sessions that run in the default browser
    /// context, which cannot be given a proxy of its own over CDP.
    pub proxy_server: Option<String>,
    /// The process will serve only `base_profile` (see `LaunchArgOptions::single_identity`).
    pub single_identity: bool,
}

impl Default for LaunchConfig {
    fn default() -> Self {
        Self {
            executable_path: None,
            allow_stock_chromium: false,
            headless: true,
            low_memory_mode: true,
            no_sandbox: false,
            startup_timeout: Duration::from_secs(20),
            persistent_profile_dir: None,
            proxy_server: None,
            single_identity: true,
        }
    }
}

/// How long a browser with a persistent profile gets to exit on its own and write its
/// data to disk before it is killed.
const GRACEFUL_EXIT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long to wait for the browser to acknowledge `Browser.close`.
const CLOSE_COMMAND_TIMEOUT: Duration = Duration::from_secs(3);

enum ProfileStorage {
    Ephemeral(EphemeralDir),
    Persistent(PathBuf),
}

impl ProfileStorage {
    fn path(&self) -> &Path {
        match self {
            Self::Ephemeral(dir) => dir.path(),
            Self::Persistent(path) => path.as_path(),
        }
    }

    /// Removes the directory if it was made for one browser, after that browser has
    /// been killed and reaped. A directory that was handed in stays.
    async fn discard(self) {
        if let Self::Ephemeral(dir) = self {
            dir.discard().await;
        }
    }
}

/// A temporary directory that a browser writes to, and that goes with it or with the
/// session it was made for.
pub(crate) struct EphemeralDir {
    dir: Option<TempDir>,
    /// What is in it, for the log.
    holds: &'static str,
}

impl EphemeralDir {
    /// Makes one that nobody else on the machine can look into.
    pub(crate) fn new(prefix: &str, holds: &'static str) -> std::io::Result<Self> {
        let mut builder = tempfile::Builder::new();
        builder.prefix(prefix);
        #[cfg(unix)]
        builder.permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700));
        Ok(Self {
            dir: Some(builder.tempdir()?),
            holds,
        })
    }

    /// Removes it, once whoever wrote to it is gone.
    pub(crate) async fn discard(mut self) {
        if let Some(dir) = self.dir.take() {
            let holds = self.holds;
            // Removing a directory tree is file work, and may have to wait and try again.
            let _ = tokio::task::spawn_blocking(move || remove_dir(dir, holds)).await;
        }
    }

    pub(crate) fn path(&self) -> &Path {
        self.dir
            .as_ref()
            .expect("the directory is there until it is discarded")
            .path()
    }
}

impl Drop for EphemeralDir {
    /// For a browser that was dropped instead of shut down (a launch that was given up
    /// half-way, say). Its processes have been told to die a moment ago and are still
    /// writing, so the directory is removed from a thread that can wait for them.
    fn drop(&mut self) {
        if let Some(dir) = self.dir.take() {
            let holds = self.holds;
            let removal = std::thread::Builder::new().name("guise-dir-removal".to_string());
            let _ = removal.spawn(move || remove_dir(dir, holds));
        }
    }
}

/// How long to wait before each further attempt at removing a profile directory, in
/// milliseconds: a second and a half in all.
const REMOVAL_PAUSES_MS: [u64; 7] = [10, 20, 50, 100, 200, 400, 800];

/// Removes the directory of a browser that has been killed, such as its profile, and says
/// so when it cannot.
///
/// One attempt is not enough. The helper processes of the browser (its network and
/// storage services write into the profile) die a little after the browser process,
/// and one that is on its way out still finishes the file it was making. A file that
/// appears in a directory after its entries were removed leaves it "not empty", and the
/// directory would stay behind for good: once in a hundred times on a busy machine,
/// with Chrome 159. A moment later nobody writes any more.
fn remove_dir(dir: TempDir, holds: &str) {
    let path = dir.path().to_path_buf();
    let mut outcome = dir.close();
    for pause in REMOVAL_PAUSES_MS {
        if removed(&outcome) {
            return;
        }
        std::thread::sleep(Duration::from_millis(pause));
        outcome = std::fs::remove_dir_all(&path);
    }
    if let Err(err) = outcome
        && err.kind() != std::io::ErrorKind::NotFound
    {
        warn!(
            dir = %path.display(),
            "{holds} could not be removed and are left behind: {err}"
        );
    }
}

/// Whether an attempt at removing a directory left none: it went, or was gone already.
fn removed(outcome: &std::io::Result<()>) -> bool {
    match outcome {
        Ok(()) => true,
        Err(err) => err.kind() == std::io::ErrorKind::NotFound,
    }
}

/// A live Chromium OS process with an attached multiplexed CDP client and user-data-dir.
pub struct BrowserInstance {
    // Declared before `storage` so the process tree is killed before its profile directory
    // is removed.
    child: ChildGuard,
    storage: ProfileStorage,
    capabilities: BrowserCapabilities,
    ws_url: String,
    cdp: StealthCdpClient,
    launched_at: Instant,
    base_profile: FingerprintProfile,
}

impl BrowserInstance {
    pub async fn launch(
        base_profile: FingerprintProfile,
        config: &LaunchConfig,
    ) -> Result<Self, PoolError> {
        Self::launch_unless(base_profile, config, std::future::pending()).await
    }

    /// [`launch`](Self::launch), given up with [`PoolError::PoolClosed`] as soon as `stop`
    /// resolves. Nothing is left of the browser then: neither its processes nor its
    /// ephemeral profile directory.
    pub(crate) async fn launch_unless(
        base_profile: FingerprintProfile,
        config: &LaunchConfig,
        stop: impl Future<Output = ()>,
    ) -> Result<Self, PoolError> {
        let capabilities =
            resolve_browser_binary_off_thread(config.executable_path.clone()).await?;

        if !capabilities.supports_fingerprint_switches {
            if !config.allow_stock_chromium {
                return Err(PoolError::UnsupportedBrowser {
                    path: capabilities.path,
                });
            }
            warn!(
                executable = %capabilities.path.display(),
                "running stock Chromium/Chrome (`--allow-stock-chromium`); `--fingerprint` switches will NOT take effect"
            );
        }

        let storage = match &config.persistent_profile_dir {
            Some(dir) => {
                std::fs::create_dir_all(dir)?;
                ProfileStorage::Persistent(dir.clone())
            }
            None => ProfileStorage::Ephemeral(EphemeralDir::new(
                "guise-profile-",
                "the profile files of a closed browser",
            )?),
        };
        let user_data_dir_str = storage.path().to_string_lossy().to_string();

        // Use `--remote-debugging-port=0` so Chromium binds an OS-ephemeral port itself
        // and announces `DevTools listening on ws://...` on stderr (zero TOCTOU race).
        let host = HostOs::current();
        let args = to_chromium_args(
            &base_profile,
            &LaunchArgOptions {
                host,
                headless: config.headless,
                remote_debugging_port: 0,
                user_data_dir: user_data_dir_str,
                proxy_server: config.proxy_server.clone(),
                low_memory_mode: config.low_memory_mode,
                no_sandbox: config.no_sandbox,
                single_identity: config.single_identity,
                automation_flag: !capabilities.supports_fingerprint_switches,
            },
        );

        let mut cmd = Command::new(&capabilities.path);
        cmd.args(&args)
            .envs(launch_environment(&base_profile, host))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        configure_child_isolation(&mut cmd);

        info!(
            executable = %capabilities.path.display(),
            kind = ?capabilities.kind,
            platform = ?base_profile.platform,
            headless = config.headless,
            persistent = config.persistent_profile_dir.is_some(),
            "launching Chromium worker process"
        );

        // From here on the guard kills the browser if this future fails or is dropped.
        let mut child = ChildGuard::new(cmd.spawn()?);
        let stderr = child.child_mut().stderr.take().ok_or_else(|| {
            PoolError::Cdp(CdpError::Discovery(
                "failed to capture Chromium stderr pipe".to_string(),
            ))
        })?;

        tokio::pin!(stop);
        let started = tokio::select! {
            started = read_ws_url_from_stderr(stderr, config.startup_timeout) => started,
            () = &mut stop => {
                child.shutdown().await;
                storage.discard().await;
                return Err(PoolError::PoolClosed);
            }
        };
        let ws_url = match started {
            Ok(url) => url,
            Err(err) => {
                child.shutdown().await;
                // A browser started on a profile that another browser process already has
                // open hands over to that process and exits straight away.
                if let ProfileStorage::Persistent(dir) = &storage
                    && profile_locked_by_other_browser(dir)
                {
                    return Err(PoolError::ProfileDirInUse(dir.clone()));
                }
                storage.discard().await;
                return Err(PoolError::Cdp(err));
            }
        };

        let connected = tokio::select! {
            connected = StealthCdpClient::connect(&ws_url) => connected.map_err(PoolError::Cdp),
            () = &mut stop => Err(PoolError::PoolClosed),
        };
        let cdp = match connected {
            Ok(client) => client,
            Err(err) => {
                child.shutdown().await;
                storage.discard().await;
                return Err(err);
            }
        };

        Ok(Self {
            child,
            storage,
            capabilities,
            ws_url,
            cdp,
            launched_at: Instant::now(),
            base_profile,
        })
    }

    pub fn cdp(&self) -> &StealthCdpClient {
        &self.cdp
    }

    pub fn ws_url(&self) -> &str {
        &self.ws_url
    }

    pub fn capabilities(&self) -> &BrowserCapabilities {
        &self.capabilities
    }

    pub fn user_data_dir(&self) -> &Path {
        self.storage.path()
    }

    pub fn age(&self) -> Duration {
        self.launched_at.elapsed()
    }

    pub fn base_profile(&self) -> &FingerprintProfile {
        &self.base_profile
    }

    /// Checks whether the browser is still usable: the OS process is running and the CDP
    /// connection to it is open. A browser that lost its connection cannot be driven any more.
    pub fn is_alive(&mut self) -> bool {
        matches!(self.child.child_mut().try_wait(), Ok(None)) && !self.cdp.is_closed()
    }

    /// `true` when the browser runs on a caller-supplied profile directory that outlives it.
    pub fn is_persistent(&self) -> bool {
        matches!(self.storage, ProfileStorage::Persistent(_))
    }

    /// Stops the browser and releases its profile directory.
    ///
    /// A browser with a persistent profile is asked to exit normally first, because cookies
    /// and site storage are written to disk lazily and a killed browser loses the most
    /// recent ones. Everything else is simply killed.
    pub async fn shutdown(self) {
        let Self {
            child,
            storage,
            cdp,
            ..
        } = self;
        let persistent = matches!(storage, ProfileStorage::Persistent(_));
        if persistent && !cdp.is_closed() {
            // The connection may drop before the acknowledgement arrives; either way the
            // process exit below is what counts.
            let _ = cdp.close_browser(CLOSE_COMMAND_TIMEOUT).await;
            if !child.shutdown_after_exit(GRACEFUL_EXIT_TIMEOUT).await {
                warn!(
                    profile_dir = %storage.path().display(),
                    "browser was killed before it finished exiting; recent profile data may not have been saved"
                );
            }
        } else {
            child.shutdown().await;
        }
        drop(cdp);
        storage.discard().await;
    }
}

/// Asks a browser binary for its full version (`148.0.7778.215`) by running it with
/// `--version`. Returns `None` when it does not answer; Windows builds print nothing.
pub async fn detect_browser_version(path: &Path) -> Option<String> {
    let mut cmd = Command::new(path);
    cmd.arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let output = tokio::time::timeout(Duration::from_secs(5), cmd.output())
        .await
        .ok()?
        .ok()?;
    version_from_banner(&String::from_utf8_lossy(&output.stdout))
}

/// Picks the version out of a banner such as `Chromium 148.0.7778.215` or
/// `Google Chrome 159.0.1234.56 beta`.
fn version_from_banner(banner: &str) -> Option<String> {
    banner
        .split_whitespace()
        .find_map(guise_profile::parse_chromium_version)
        .map(|(_, full)| full)
}

/// Checks for the lock a running Chromium keeps in its profile directory (`SingletonLock`
/// on Unix, `lockfile` on Windows).
fn profile_locked_by_other_browser(dir: &Path) -> bool {
    ["SingletonLock", "lockfile"]
        .iter()
        .any(|name| dir.join(name).symlink_metadata().is_ok())
}

async fn read_ws_url_from_stderr(
    stderr: tokio::process::ChildStderr,
    timeout: Duration,
) -> Result<String, CdpError> {
    let mut reader = BufReader::new(stderr);
    let mut line = String::new();
    let deadline = tokio::time::Instant::now() + timeout;

    let found_url = loop {
        line.clear();
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(CdpError::Discovery(
                "timed out waiting for `DevTools listening on ws://...` on stderr".to_string(),
            ));
        }

        let n = tokio::time::timeout(remaining, reader.read_line(&mut line))
            .await
            .map_err(|_| {
                CdpError::Discovery(
                    "timed out waiting for `DevTools listening on ws://...` on stderr".to_string(),
                )
            })?
            .map_err(|e| CdpError::Discovery(format!("stderr read error: {e}")))?;

        if n == 0 {
            return Err(CdpError::Discovery(
                "Chromium exited before printing DevTools WebSocket URL".to_string(),
            ));
        }

        if let Some(ws) = extract_devtools_ws_url(&line) {
            break ws;
        }
    };

    // Keep draining stderr in the background so the OS pipe buffer never stalls Chromium.
    tokio::spawn(async move {
        let mut sink = String::new();
        loop {
            sink.clear();
            match reader.read_line(&mut sink).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
        }
    });

    Ok(found_url)
}

fn extract_devtools_ws_url(line: &str) -> Option<String> {
    let marker = "DevTools listening on ";
    let idx = line.find(marker)?;
    let url = line[idx + marker.len()..].trim();
    if url.starts_with("ws://") || url.starts_with("wss://") {
        Some(url.to_string())
    } else {
        None
    }
}

/// What a browser binary turned out to be, kept with the identity of the files that were
/// read to find out.
struct RememberedProbe {
    files: Vec<FileStamp>,
    supports_fingerprint_switches: bool,
}

/// Enough about a file to tell that it has been replaced or rewritten.
#[derive(Debug, Clone, PartialEq, Eq)]
struct FileStamp {
    path: PathBuf,
    len: u64,
    modified: SystemTime,
}

impl FileStamp {
    fn of(path: &Path) -> Option<Self> {
        let metadata = std::fs::metadata(path).ok()?;
        Some(Self {
            path: path.to_path_buf(),
            len: metadata.len(),
            modified: metadata.modified().ok()?,
        })
    }
}

/// Results of [`probe_browser_binary`] by browser path.
///
/// Finding out whether a binary is `fingerprint-chromium` means reading all of it, which
/// is hundreds of megabytes; every browser launch asks. The lock is held while a binary is
/// read, so launches that start together read it once between them.
static PROBES: Mutex<BTreeMap<PathBuf, RememberedProbe>> = Mutex::new(BTreeMap::new());

/// Inspects a browser binary (and macOS `.app` Framework binary when applicable)
/// to determine whether it contains `fingerprint-chromium`'s native switches.
///
/// The answer is remembered for as long as the inspected files keep their size and
/// modification time, so a browser that is updated or replaced is inspected again.
///
/// The first inspection reads the whole binary: call it from a blocking context.
pub fn probe_browser_binary(path: &Path) -> BrowserCapabilities {
    probe_browser_binary_traced(path).0
}

/// [`probe_browser_binary`], also telling whether the answer was a remembered one.
fn probe_browser_binary_traced(path: &Path) -> (BrowserCapabilities, bool) {
    let capabilities = |supports: bool| BrowserCapabilities {
        path: path.to_path_buf(),
        kind: if supports {
            BrowserKind::FingerprintChromium
        } else {
            BrowserKind::StockChromium
        },
        supports_fingerprint_switches: supports,
    };

    let targets = scan_targets(path);
    // `None` when a file cannot even be looked at; nothing is remembered then.
    let files: Option<Vec<FileStamp>> = targets.iter().map(|file| FileStamp::of(file)).collect();

    let mut probes = PROBES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let (Some(files), Some(remembered)) = (&files, probes.get(path))
        && remembered.files == *files
    {
        return (capabilities(remembered.supports_fingerprint_switches), true);
    }

    let started = Instant::now();
    let mut supports = false;
    let mut read_everything = true;
    for file in &targets {
        match file_contains_bytes(file, FINGERPRINT_BINARY_MARKER) {
            Ok(true) => {
                supports = true;
                break;
            }
            Ok(false) => {}
            Err(_) => read_everything = false,
        }
    }
    debug!(
        executable = %path.display(),
        supports_fingerprint_switches = supports,
        elapsed_ms = started.elapsed().as_millis() as u64,
        "inspected browser binary"
    );

    // "The marker was not found" is only an answer if every file could be read to its end:
    // a binary that is unreadable today must be looked at again once that is fixed.
    match files {
        Some(files) if supports || read_everything => {
            probes.insert(
                path.to_path_buf(),
                RememberedProbe {
                    files,
                    supports_fingerprint_switches: supports,
                },
            );
        }
        _ => {
            probes.remove(path);
        }
    }
    (capabilities(supports), false)
}

/// The files that make up a browser binary: `path` itself and, on macOS, the framework
/// binaries of its `.app` bundle.
fn scan_targets(path: &Path) -> Vec<PathBuf> {
    let mut targets = vec![path.to_path_buf()];

    // On macOS `.app` bundles, `Contents/MacOS/Chromium` is a small launcher stub;
    // the actual Blink/Chromium code lives inside `Contents/Frameworks/.../Chromium Framework`.
    if let Some(macos_dir) = path.parent()
        && macos_dir.file_name().and_then(|s| s.to_str()) == Some("MacOS")
        && let Some(contents_dir) = macos_dir.parent()
    {
        collect_macos_framework_binaries(&contents_dir.join("Frameworks"), &mut targets);
    }
    targets
}

fn collect_macos_framework_binaries(frameworks_dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(frameworks_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        let Some(name) = p.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if !name.ends_with(".framework") {
            continue;
        }
        let stem = name.trim_end_matches(".framework");
        let versions_dir = p.join("Versions");
        let current = versions_dir.join("Current").join(stem);
        if current.is_file() {
            out.push(current);
            continue;
        }
        if let Ok(versions) = std::fs::read_dir(&versions_dir) {
            for v in versions.flatten() {
                let candidate = v.path().join(stem);
                if candidate.is_file() {
                    out.push(candidate);
                    break;
                }
            }
        }
    }
}

/// SIMD-accelerated streaming byte search across a binary file with overlap across chunk
/// boundaries. An error means the file could not be read to its end.
fn file_contains_bytes(path: &Path, needle: &[u8]) -> std::io::Result<bool> {
    let mut file = File::open(path)?;
    let finder = memchr::memmem::Finder::new(needle);
    let overlap = needle.len().saturating_sub(1);
    let mut buf = vec![0u8; 1024 * 1024 + overlap];
    let mut carry = 0usize;

    loop {
        let n = file.read(&mut buf[carry..])?;
        if n == 0 {
            return Ok(false);
        }
        let total = carry + n;
        if finder.find(&buf[..total]).is_some() {
            return Ok(true);
        }
        if total >= overlap && overlap > 0 {
            buf.copy_within(total - overlap..total, 0);
            carry = overlap;
        } else {
            carry = total;
        }
    }
}

/// Environment variable that names the browser binary to launch.
pub const BROWSER_PATH_ENV: &str = "GUISE_BROWSER_PATH";

/// The browser binary that was asked for by name, if any: `explicit` (a `--browser-path`,
/// say), or else the `GUISE_BROWSER_PATH` environment variable. An empty path counts as
/// not given.
///
/// Such a path is either usable or an error. Another browser is never used in its place:
/// whoever names a browser expects that browser, and a different one would report a
/// different fingerprint without any sign that something is off.
///
/// The returned path is absolute, so it launches the same file from any directory.
pub fn requested_browser_path(explicit: Option<&Path>) -> Result<Option<PathBuf>, PoolError> {
    let from_env = std::env::var_os(BROWSER_PATH_ENV).map(PathBuf::from);
    let requested = explicit
        .filter(|path| !path.as_os_str().is_empty())
        .or_else(|| {
            from_env
                .as_deref()
                .filter(|path| !path.as_os_str().is_empty())
        });
    let Some(requested) = requested else {
        return Ok(None);
    };

    let unusable = |reason: String| PoolError::BrowserPathUnusable {
        path: requested.to_path_buf(),
        reason,
    };
    check_browser_path(requested).map_err(unusable)?;
    std::path::absolute(requested)
        .map(Some)
        .map_err(|err| unusable(err.to_string()))
}

/// Says why `path` cannot be launched as a browser, if it cannot.
fn check_browser_path(path: &Path) -> Result<(), String> {
    let metadata = match std::fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err("it does not exist".to_string());
        }
        Err(err) => return Err(err.to_string()),
    };

    if metadata.is_dir() {
        // The usual slip on macOS: naming the application instead of the program in it.
        let inside_bundle = std::fs::read_dir(path.join("Contents").join("MacOS"))
            .ok()
            .and_then(|entries| {
                entries
                    .flatten()
                    .map(|entry| entry.path())
                    .find(|inner| inner.is_file())
            });
        return Err(match inside_bundle {
            Some(inner) => format!(
                "it is an application bundle, not an executable; use `{}`",
                inner.display()
            ),
            None => "it is a directory, not an executable".to_string(),
        });
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o111 == 0 {
            return Err("it is not executable".to_string());
        }
    }
    Ok(())
}

/// Picks the browser binary to launch and inspects it: the one that was asked for (see
/// [`requested_browser_path`]), or, when none was, the first usable one among the usual
/// install locations.
///
/// Inspecting a binary for the first time reads all of it; async code uses
/// [`resolve_browser_binary_off_thread`].
pub fn resolve_browser_binary(explicit: Option<&Path>) -> Result<BrowserCapabilities, PoolError> {
    match requested_browser_path(explicit)? {
        Some(path) => Ok(probe_browser_binary(&path)),
        None => discover_installed_browser().ok_or(PoolError::BrowserNotFound),
    }
}

/// [`resolve_browser_binary`] on the blocking thread pool, so that reading a large binary
/// does not stall the async workers that serve every other request.
pub async fn resolve_browser_binary_off_thread(
    explicit: Option<PathBuf>,
) -> Result<BrowserCapabilities, PoolError> {
    tokio::task::spawn_blocking(move || resolve_browser_binary(explicit.as_deref()))
        .await
        .unwrap_or_else(|err| Err(PoolError::SetupAborted(err.to_string())))
}

/// Searches the usual install locations on macOS, Linux, and Windows, preferring any
/// detected `fingerprint-chromium` build over stock Chrome/Chromium.
fn discover_installed_browser() -> Option<BrowserCapabilities> {
    let candidates: &[&str] = {
        #[cfg(target_os = "macos")]
        {
            &[
                "/Applications/Fingerprint Chromium.app/Contents/MacOS/Chromium",
                "/Applications/Ungoogled Chromium.app/Contents/MacOS/Chromium",
                "/Applications/Chromium.app/Contents/MacOS/Chromium",
                "/opt/homebrew/bin/chromium",
                "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
            ]
        }
        #[cfg(target_os = "linux")]
        {
            &[
                "/usr/local/bin/fingerprint-chromium",
                "/usr/bin/fingerprint-chromium",
                "/usr/bin/ungoogled-chromium",
                "/usr/bin/chromium",
                "/usr/bin/chromium-browser",
                "/usr/bin/google-chrome",
                "/usr/bin/google-chrome-stable",
            ]
        }
        #[cfg(target_os = "windows")]
        {
            &[
                r"C:\Program Files\Fingerprint Chromium\Application\chrome.exe",
                r"C:\Program Files\Ungoogled Chromium\Application\chrome.exe",
                r"C:\Program Files\Chromium\Application\chrome.exe",
                r"C:\Program Files\Google\Chrome\Application\chrome.exe",
                r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe",
            ]
        }
    };

    let mut fallback: Option<BrowserCapabilities> = None;
    for candidate in candidates {
        let path = Path::new(candidate);
        if !path.exists() {
            continue;
        }
        let caps = probe_browser_binary(path);
        if caps.supports_fingerprint_switches {
            return Some(caps);
        }
        if fallback.is_none() {
            fallback = Some(caps);
        }
    }

    fallback
}

#[cfg(test)]
mod tests {
    #[test]
    fn reads_the_version_out_of_a_version_banner() {
        assert_eq!(
            super::version_from_banner("Chromium 148.0.7778.215 \n").as_deref(),
            Some("148.0.7778.215")
        );
        assert_eq!(
            super::version_from_banner("Google Chrome 159.0.1234.56 beta").as_deref(),
            Some("159.0.1234.56")
        );
        assert_eq!(super::version_from_banner(""), None);
        assert_eq!(super::version_from_banner("Chromium 148.0"), None);
    }

    use super::*;

    /// A directory that something still writes into while it is being removed, as the
    /// helper processes of a browser do for a moment after it was killed.
    #[test]
    fn a_profile_directory_that_is_still_written_to_is_removed_in_the_end() {
        for round in 0..20 {
            let dir = tempfile::Builder::new()
                .prefix("guise-profile-")
                .tempdir()
                .expect("temp dir");
            let path = dir.path().to_path_buf();
            let inner = path.join("Default");
            std::fs::create_dir(&inner).expect("inner dir");
            for file in 0..200 {
                std::fs::write(inner.join(format!("old-{file}")), b"x").expect("write");
            }
            // The writer makes files for a short while and then is gone. It does not
            // make the directory again: a file in one that was removed is not made.
            let writing = std::thread::spawn({
                let inner = inner.clone();
                move || {
                    let started = Instant::now();
                    let mut made = 0u32;
                    while started.elapsed() < Duration::from_millis(60) {
                        let _ = std::fs::write(inner.join(format!("late-{made}")), b"x");
                        made += 1;
                    }
                }
            });
            remove_dir(dir, "test files");
            writing.join().expect("writer");
            assert!(
                !path.exists(),
                "round {round}: {} is still there",
                path.display()
            );
        }
    }

    #[test]
    fn a_directory_that_is_gone_already_counts_as_removed() {
        let dir = tempfile::tempdir().expect("temp dir");
        std::fs::remove_dir_all(dir.path()).expect("remove");
        assert!(removed(&std::fs::remove_dir_all(dir.path())));
        assert!(removed(&Ok(())));
        assert!(!removed(&Err(std::io::Error::from(
            std::io::ErrorKind::DirectoryNotEmpty
        ))));
        // Says nothing and does not wait: there is nothing to try again.
        let started = Instant::now();
        remove_dir(dir, "test files");
        assert!(started.elapsed() < Duration::from_millis(200));
    }
    use std::io::Write;

    #[test]
    fn extracts_ws_url_from_chromium_stderr_line() {
        let line = "\nDevTools listening on ws://127.0.0.1:54321/devtools/browser/abc-123\r\n";
        assert_eq!(
            extract_devtools_ws_url(line).as_deref(),
            Some("ws://127.0.0.1:54321/devtools/browser/abc-123")
        );
        assert_eq!(extract_devtools_ws_url("unrelated log"), None);
    }

    /// An executable file in `dir`.
    fn fake_browser(dir: &Path, name: &str) -> PathBuf {
        let path = dir.join(name);
        File::create(&path)
            .unwrap()
            .write_all(b"#!/bin/sh\n")
            .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        path
    }

    fn refusal(path: &Path) -> String {
        match requested_browser_path(Some(path)) {
            Err(err @ PoolError::BrowserPathUnusable { .. }) => err.to_string(),
            other => panic!("expected {} to be refused, got {other:?}", path.display()),
        }
    }

    #[test]
    fn a_requested_browser_path_that_exists_is_used() {
        let dir = tempfile::tempdir().unwrap();
        let browser = fake_browser(dir.path(), "chromium");
        assert_eq!(
            requested_browser_path(Some(&browser)).unwrap(),
            Some(browser.clone())
        );
        let resolved = resolve_browser_binary(Some(&browser)).unwrap();
        assert_eq!(resolved.path, browser);
        assert_eq!(resolved.kind, BrowserKind::StockChromium);
    }

    #[test]
    fn a_requested_browser_path_that_cannot_be_used_is_an_error_not_a_fallback() {
        let dir = tempfile::tempdir().unwrap();

        let missing = dir.path().join("no-such-browser");
        let message = refusal(&missing);
        assert!(message.contains("it does not exist"), "{message}");
        assert!(message.contains("no other browser is tried"), "{message}");
        assert!(
            message.contains(&missing.display().to_string()),
            "{message}"
        );
        // Launching and inspecting refuse it the same way instead of discovering another.
        assert!(matches!(
            resolve_browser_binary(Some(&missing)),
            Err(PoolError::BrowserPathUnusable { .. })
        ));

        let message = refusal(dir.path());
        assert!(message.contains("it is a directory"), "{message}");

        let bundle = dir.path().join("Chromium.app");
        std::fs::create_dir_all(bundle.join("Contents").join("MacOS")).unwrap();
        let inner = fake_browser(&bundle.join("Contents").join("MacOS"), "Chromium");
        let message = refusal(&bundle);
        assert!(message.contains("application bundle"), "{message}");
        assert!(message.contains(&inner.display().to_string()), "{message}");
    }

    #[cfg(unix)]
    #[test]
    fn a_requested_browser_path_that_is_not_executable_is_an_error() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let file = fake_browser(dir.path(), "notes.txt");
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        let message = refusal(&file);
        assert!(message.contains("it is not executable"), "{message}");
    }

    #[test]
    fn a_relative_browser_path_is_made_absolute() {
        // The test binary itself: a file that surely exists, named relative to here.
        let exe = std::env::current_exe().unwrap();
        let cwd = std::env::current_dir().unwrap();
        let Ok(relative) = exe.strip_prefix(&cwd) else {
            return; // built outside the working directory
        };
        assert_eq!(
            requested_browser_path(Some(relative)).unwrap(),
            Some(cwd.join(relative))
        );
    }

    const PATCHED: &[u8] = b"ELF...fingerprint-hardware-concurrency...end";
    const STOCK: &[u8] = b"ELF..........no such switch in here......end";

    /// Probes `path`: the kind found, and whether the answer was a remembered one.
    fn probe(path: &Path) -> (BrowserKind, bool) {
        let (capabilities, remembered) = probe_browser_binary_traced(path);
        (capabilities.kind, remembered)
    }

    #[test]
    fn an_unchanged_binary_is_inspected_once() {
        let dir = tempfile::tempdir().unwrap();
        let browser = dir.path().join("browser");
        std::fs::write(&browser, PATCHED).unwrap();

        assert_eq!(probe(&browser), (BrowserKind::FingerprintChromium, false));
        assert_eq!(probe(&browser), (BrowserKind::FingerprintChromium, true));
        assert_eq!(probe(&browser), (BrowserKind::FingerprintChromium, true));
        // What is remembered belongs to one path.
        let other = dir.path().join("other-browser");
        std::fs::write(&other, STOCK).unwrap();
        assert_eq!(probe(&other), (BrowserKind::StockChromium, false));
        assert_eq!(probe(&other), (BrowserKind::StockChromium, true));
        assert_eq!(probe(&browser), (BrowserKind::FingerprintChromium, true));
    }

    #[test]
    fn a_replaced_binary_is_inspected_again() {
        let dir = tempfile::tempdir().unwrap();
        let browser = dir.path().join("browser");
        std::fs::write(&browser, STOCK).unwrap();
        assert_eq!(probe(&browser), (BrowserKind::StockChromium, false));
        assert_eq!(probe(&browser), (BrowserKind::StockChromium, true));

        // A different size.
        std::fs::write(&browser, [PATCHED, b"more"].concat()).unwrap();
        assert_eq!(probe(&browser), (BrowserKind::FingerprintChromium, false));
        assert_eq!(probe(&browser), (BrowserKind::FingerprintChromium, true));

        // The same size, written at another time.
        assert_eq!(PATCHED.len(), STOCK.len());
        std::fs::write(&browser, [STOCK, b"more"].concat()).unwrap();
        let earlier = SystemTime::now() - Duration::from_secs(3600);
        File::options()
            .write(true)
            .open(&browser)
            .unwrap()
            .set_modified(earlier)
            .unwrap();
        assert_eq!(probe(&browser), (BrowserKind::StockChromium, false));
        assert_eq!(probe(&browser), (BrowserKind::StockChromium, true));
    }

    #[test]
    fn the_framework_binary_of_a_macos_bundle_counts_as_part_of_the_browser() {
        let dir = tempfile::tempdir().unwrap();
        let contents = dir.path().join("Chromium.app").join("Contents");
        let stub = contents.join("MacOS").join("Chromium");
        let framework = contents
            .join("Frameworks")
            .join("Chromium Framework.framework")
            .join("Versions")
            .join("148.0.0.0")
            .join("Chromium Framework");
        std::fs::create_dir_all(stub.parent().unwrap()).unwrap();
        std::fs::create_dir_all(framework.parent().unwrap()).unwrap();
        std::fs::write(&stub, b"launcher stub").unwrap();
        std::fs::write(&framework, STOCK).unwrap();
        assert_eq!(probe(&stub), (BrowserKind::StockChromium, false));
        assert_eq!(probe(&stub), (BrowserKind::StockChromium, true));

        // An update replaces the framework and leaves the stub as it was.
        std::fs::write(&framework, [PATCHED, b"v2"].concat()).unwrap();
        assert_eq!(probe(&stub), (BrowserKind::FingerprintChromium, false));
        assert_eq!(probe(&stub), (BrowserKind::FingerprintChromium, true));
    }

    #[cfg(unix)]
    #[test]
    fn a_binary_that_could_not_be_read_is_not_remembered_as_stock() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let browser = dir.path().join("browser");
        std::fs::write(&browser, PATCHED).unwrap();
        std::fs::set_permissions(&browser, std::fs::Permissions::from_mode(0o000)).unwrap();
        if File::open(&browser).is_ok() {
            return; // running as a user that file permissions do not stop
        }
        assert_eq!(probe(&browser), (BrowserKind::StockChromium, false));

        // Making it readable changes neither its size nor its modification time.
        std::fs::set_permissions(&browser, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(probe(&browser), (BrowserKind::FingerprintChromium, false));
        assert_eq!(probe(&browser), (BrowserKind::FingerprintChromium, true));
    }

    #[test]
    fn a_missing_binary_is_reported_as_stock_and_not_remembered() {
        let dir = tempfile::tempdir().unwrap();
        let browser = dir.path().join("browser");
        assert_eq!(probe(&browser), (BrowserKind::StockChromium, false));
        assert_eq!(probe(&browser), (BrowserKind::StockChromium, false));
        std::fs::write(&browser, PATCHED).unwrap();
        assert_eq!(probe(&browser), (BrowserKind::FingerprintChromium, false));
    }

    #[test]
    fn finds_the_marker_across_read_boundaries() {
        // The marker straddles the end of the first one-megabyte read.
        let dir = tempfile::tempdir().unwrap();
        let browser = dir.path().join("browser");
        let mut content = vec![b'.'; 1024 * 1024 - 10];
        content.extend_from_slice(FINGERPRINT_BINARY_MARKER);
        content.extend_from_slice(&vec![b'.'; 3 * 1024 * 1024]);
        std::fs::write(&browser, &content).unwrap();
        assert!(file_contains_bytes(&browser, FINGERPRINT_BINARY_MARKER).unwrap());
        assert!(!file_contains_bytes(&browser, b"not-in-the-file").unwrap());
        assert!(file_contains_bytes(&dir.path().join("missing"), b"x").is_err());
    }

    #[tokio::test]
    async fn the_browser_is_resolved_off_the_async_threads() {
        let dir = tempfile::tempdir().unwrap();
        let browser = fake_browser(dir.path(), "chromium");
        let resolved = resolve_browser_binary_off_thread(Some(browser.clone()))
            .await
            .unwrap();
        assert_eq!(resolved.path, browser);
        let missing = dir.path().join("missing");
        assert!(matches!(
            resolve_browser_binary_off_thread(Some(missing)).await,
            Err(PoolError::BrowserPathUnusable { .. })
        ));
    }

    #[test]
    fn probes_fingerprint_vs_stock_binary_marker() {
        let dir = tempfile::tempdir().unwrap();
        let patched = dir.path().join("fingerprint-chromium");
        let stock = dir.path().join("chrome");

        let mut f1 = File::create(&patched).unwrap();
        f1.write_all(b"ELF...some data...fingerprint-hardware-concurrency...end")
            .unwrap();
        let mut f2 = File::create(&stock).unwrap();
        f2.write_all(b"ELF...stock chromium binary without patches...")
            .unwrap();

        let c1 = probe_browser_binary(&patched);
        assert_eq!(c1.kind, BrowserKind::FingerprintChromium);
        assert!(c1.supports_fingerprint_switches);

        let c2 = probe_browser_binary(&stock);
        assert_eq!(c2.kind, BrowserKind::StockChromium);
        assert!(!c2.supports_fingerprint_switches);
    }
}
