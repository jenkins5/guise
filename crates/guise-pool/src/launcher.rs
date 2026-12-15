use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use guise_cdp::{CdpError, StealthCdpClient};
use guise_profile::{FingerprintProfile, LaunchArgOptions, to_chromium_args};
use serde::Serialize;
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tracing::{info, warn};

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
    Ephemeral(TempDir),
    Persistent(PathBuf),
}

impl ProfileStorage {
    fn path(&self) -> &Path {
        match self {
            Self::Ephemeral(dir) => dir.path(),
            Self::Persistent(path) => path.as_path(),
        }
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
        let capabilities = match &config.executable_path {
            Some(path) if path.exists() => probe_browser_binary(path),
            _ => discover_chromium_binary().ok_or(PoolError::BrowserNotFound)?,
        };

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
            None => ProfileStorage::Ephemeral(
                tempfile::Builder::new().prefix("guise-profile-").tempdir()?,
            ),
        };
        let user_data_dir_str = storage.path().to_string_lossy().to_string();

        // Use `--remote-debugging-port=0` so Chromium binds an OS-ephemeral port itself
        // and announces `DevTools listening on ws://...` on stderr (zero TOCTOU race).
        let args = to_chromium_args(
            &base_profile,
            &LaunchArgOptions {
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

        let ws_url = match read_ws_url_from_stderr(stderr, config.startup_timeout).await {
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
                return Err(PoolError::Cdp(err));
            }
        };

        let cdp = match StealthCdpClient::connect(&ws_url).await {
            Ok(client) => client,
            Err(err) => {
                child.shutdown().await;
                return Err(PoolError::Cdp(err));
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
        drop(storage);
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

/// Inspects a browser binary (and macOS `.app` Framework binary when applicable)
/// to determine whether it contains `fingerprint-chromium`'s native switches.
pub fn probe_browser_binary(path: &Path) -> BrowserCapabilities {
    let mut scan_targets = vec![path.to_path_buf()];

    // On macOS `.app` bundles, `Contents/MacOS/Chromium` is a small launcher stub;
    // the actual Blink/Chromium code lives inside `Contents/Frameworks/.../Chromium Framework`.
    if let Some(macos_dir) = path.parent() {
        if macos_dir.file_name().and_then(|s| s.to_str()) == Some("MacOS") {
            if let Some(contents_dir) = macos_dir.parent() {
                let frameworks_dir = contents_dir.join("Frameworks");
                collect_macos_framework_binaries(&frameworks_dir, &mut scan_targets);
            }
        }
    }

    let supports = scan_targets
        .iter()
        .any(|p| file_contains_bytes(p, FINGERPRINT_BINARY_MARKER));

    BrowserCapabilities {
        path: path.to_path_buf(),
        kind: if supports {
            BrowserKind::FingerprintChromium
        } else {
            BrowserKind::StockChromium
        },
        supports_fingerprint_switches: supports,
    }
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

/// SIMD-accelerated streaming byte search across a binary file with overlap across chunk boundaries.
fn file_contains_bytes(path: &Path, needle: &[u8]) -> bool {
    let Ok(mut file) = File::open(path) else {
        return false;
    };
    let finder = memchr::memmem::Finder::new(needle);
    let overlap = needle.len().saturating_sub(1);
    let mut buf = vec![0u8; 1024 * 1024 + overlap];
    let mut carry = 0usize;

    loop {
        let Ok(n) = file.read(&mut buf[carry..]) else {
            return false;
        };
        if n == 0 {
            return false;
        }
        let total = carry + n;
        if finder.find(&buf[..total]).is_some() {
            return true;
        }
        if total >= overlap && overlap > 0 {
            buf.copy_within(total - overlap..total, 0);
            carry = overlap;
        } else {
            carry = total;
        }
    }
}

/// Discovers a Chromium binary across macOS, Linux, and Windows, preferring any
/// detected `fingerprint-chromium` build over stock Chrome/Chromium.
pub fn discover_chromium_binary() -> Option<BrowserCapabilities> {
    if let Ok(env_path) = std::env::var("GUISE_BROWSER_PATH") {
        let p = PathBuf::from(env_path);
        if p.exists() {
            return Some(probe_browser_binary(&p));
        }
    }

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
