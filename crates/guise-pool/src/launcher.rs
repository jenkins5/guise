use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use guise_cdp::{StealthCdpClient, fetch_browser_ws_url};
use guise_profile::{FingerprintProfile, LaunchArgOptions, to_chromium_args};
use tempfile::TempDir;
use tokio::process::{Child, Command};
use tracing::info;

use crate::error::PoolError;
use crate::process_guard::{configure_child_isolation, terminate_and_reap, terminate_sync};

#[derive(Debug, Clone)]
pub struct LaunchConfig {
    pub executable_path: Option<PathBuf>,
    pub headless: bool,
    pub low_memory_mode: bool,
    pub no_sandbox: bool,
    pub startup_timeout: Duration,
}

impl Default for LaunchConfig {
    fn default() -> Self {
        Self {
            executable_path: None,
            headless: true,
            low_memory_mode: true,
            no_sandbox: false,
            startup_timeout: Duration::from_secs(20),
        }
    }
}

/// A live Chromium OS process with an attached multiplexed CDP client and ephemeral user-data-dir.
pub struct BrowserInstance {
    child: Child,
    _user_data_dir: TempDir,
    debugging_port: u16,
    cdp: StealthCdpClient,
    launched_at: Instant,
    base_profile: FingerprintProfile,
}

impl BrowserInstance {
    pub async fn launch(
        base_profile: FingerprintProfile,
        config: &LaunchConfig,
    ) -> Result<Self, PoolError> {
        let executable = match &config.executable_path {
            Some(path) if path.exists() => path.clone(),
            _ => discover_chromium_binary().ok_or(PoolError::BrowserNotFound)?,
        };

        let debugging_port = allocate_ephemeral_port()?;
        let user_data_dir = tempfile::Builder::new().prefix("guise-profile-").tempdir()?;
        let user_data_dir_str = user_data_dir.path().to_string_lossy().to_string();

        let args = to_chromium_args(
            &base_profile,
            &LaunchArgOptions {
                headless: config.headless,
                remote_debugging_port: debugging_port,
                user_data_dir: user_data_dir_str,
                proxy_server: None, // Per-context proxies are attached via `Target.createBrowserContext`.
                low_memory_mode: config.low_memory_mode,
                no_sandbox: config.no_sandbox,
            },
        );

        let mut cmd = Command::new(&executable);
        cmd.args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        configure_child_isolation(&mut cmd);

        info!(
            executable = %executable.display(),
            port = debugging_port,
            platform = ?base_profile.platform,
            headless = config.headless,
            "launching Chromium worker process"
        );

        let mut child = cmd.spawn()?;

        let ws_url = match fetch_browser_ws_url(debugging_port, config.startup_timeout).await {
            Ok(url) => url,
            Err(err) => {
                terminate_and_reap(&mut child).await;
                return Err(PoolError::Cdp(err));
            }
        };

        let cdp = match StealthCdpClient::connect(&ws_url).await {
            Ok(client) => client,
            Err(err) => {
                terminate_and_reap(&mut child).await;
                return Err(PoolError::Cdp(err));
            }
        };

        Ok(Self {
            child,
            _user_data_dir: user_data_dir,
            debugging_port,
            cdp,
            launched_at: Instant::now(),
            base_profile,
        })
    }

    pub fn cdp(&self) -> &StealthCdpClient {
        &self.cdp
    }

    pub fn debugging_port(&self) -> u16 {
        self.debugging_port
    }

    pub fn age(&self) -> Duration {
        self.launched_at.elapsed()
    }

    pub fn base_profile(&self) -> &FingerprintProfile {
        &self.base_profile
    }

    /// Checks whether the underlying OS process is still alive.
    pub fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    pub async fn shutdown(mut self) {
        terminate_and_reap(&mut self.child).await;
    }
}

impl Drop for BrowserInstance {
    fn drop(&mut self) {
        terminate_sync(&mut self.child);
    }
}

fn allocate_ephemeral_port() -> Result<u16, std::io::Error> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    Ok(listener.local_addr()?.port())
}

/// Discovers a `fingerprint-chromium`, `ungoogled-chromium`, or standard Chromium/Chrome binary
/// across macOS, Linux, and Windows.
pub fn discover_chromium_binary() -> Option<PathBuf> {
    if let Ok(env_path) = std::env::var("GUISE_BROWSER_PATH") {
        let p = PathBuf::from(env_path);
        if p.exists() {
            return Some(p);
        }
    }

    let candidates: &[&str] = {
        #[cfg(target_os = "macos")]
        {
            &[
                "/Applications/Chromium.app/Contents/MacOS/Chromium",
                "/Applications/Ungoogled Chromium.app/Contents/MacOS/Chromium",
                "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
                "/opt/homebrew/bin/chromium",
            ]
        }
        #[cfg(target_os = "linux")]
        {
            &[
                "/usr/local/bin/fingerprint-chromium",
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
                r"C:\Program Files\Chromium\Application\chrome.exe",
                r"C:\Program Files\Google\Chrome\Application\chrome.exe",
                r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe",
            ]
        }
    };

    candidates
        .iter()
        .map(Path::new)
        .find(|p| p.exists())
        .map(Path::to_path_buf)
}
