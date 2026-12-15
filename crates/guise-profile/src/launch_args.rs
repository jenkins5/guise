use serde::{Deserialize, Serialize};

use crate::locale::language_list;
use crate::model::{FingerprintProfile, NoisePolicy, SpoofFeature};

/// Additional launch-time knobs for building Chromium command-line arguments.
#[derive(Debug, Clone)]
pub struct LaunchArgOptions {
    pub headless: bool,
    /// Pass `0` to let Chromium pick an OS-ephemeral port and announce its WS URL on stderr.
    pub remote_debugging_port: u16,
    pub user_data_dir: String,
    /// Local proxy bridge URL (e.g. `http://127.0.0.1:18080`).
    pub proxy_server: Option<String>,
    /// Apply memory-saving flags safe for unattended high-concurrency runs.
    pub low_memory_mode: bool,
    /// Disable Linux sandbox only when explicitly required (e.g. unprivileged containers).
    pub no_sandbox: bool,
}

/// Per-context override payload used by `guise-cdp` in Phase 1 (and future Mojo/IPC patches in Phase 2).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextOverride {
    pub seed: u32,
    pub user_agent: String,
    /// Bare, ordered language list (`en-US,en`), not an `Accept-Language` header: the
    /// browser adds the `q` weights itself.
    pub accept_language: String,
    pub platform: String,
    pub timezone: String,
    pub locale: String,
    pub screen_width: u32,
    pub screen_height: u32,
    pub viewport_width: u32,
    pub viewport_height: u32,
    pub device_scale_factor: f64,
    pub hardware_concurrency: u8,
}

pub fn to_context_override(profile: &FingerprintProfile) -> ContextOverride {
    ContextOverride {
        seed: profile.seed,
        user_agent: profile.user_agent.clone(),
        accept_language: language_list(&profile.locale_tz.accept_language),
        platform: profile.platform.navigator_platform().to_string(),
        timezone: profile.locale_tz.timezone.clone(),
        locale: profile.locale_tz.locale.clone(),
        screen_width: profile.screen.width,
        screen_height: profile.screen.height,
        viewport_width: profile.screen.avail_width,
        viewport_height: profile.screen.avail_height,
        device_scale_factor: profile.screen.device_scale_factor,
        hardware_concurrency: profile.hardware_concurrency,
    }
}

/// Converts a `FingerprintProfile` + `LaunchArgOptions` into command-line flags that are
/// genuinely read by `fingerprint-chromium` 148 and stock Chromium (omitting dead switches).
pub fn to_chromium_args(profile: &FingerprintProfile, opts: &LaunchArgOptions) -> Vec<String> {
    let mut args = vec![
        format!("--remote-debugging-port={}", opts.remote_debugging_port),
        format!("--user-data-dir={}", opts.user_data_dir),
        "--no-first-run".to_string(),
        "--no-default-browser-check".to_string(),
        "--disable-background-networking".to_string(),
        "--disable-background-timer-throttling".to_string(),
        "--disable-backgrounding-occluded-windows".to_string(),
        "--disable-breakpad".to_string(),
        "--disable-component-update".to_string(),
        "--disable-default-apps".to_string(),
        "--disable-domain-reliability".to_string(),
        "--disable-hang-monitor".to_string(),
        "--disable-popup-blocking".to_string(),
        "--disable-prompt-on-repost".to_string(),
        "--disable-renderer-backgrounding".to_string(),
        "--disable-sync".to_string(),
        "--metrics-recording-only".to_string(),
        "--password-store=basic".to_string(),
        "--use-mock-keychain".to_string(),
        // Hide AutomationControlled blink feature flag.
        "--disable-blink-features=AutomationControlled".to_string(),
        // Prevent WebRTC real-IP leak outside proxy.
        "--force-webrtc-ip-handling-policy=disable_non_proxied_udp".to_string(),
        // Switches actively consumed by `fingerprint-chromium` 148 patches:
        format!("--fingerprint={}", profile.seed),
        format!("--fingerprint-platform={}", profile.platform.as_cli_value()),
        format!("--fingerprint-platform-version={}", profile.platform_version),
        format!("--fingerprint-brand={}", profile.brand.as_cli_value()),
        format!(
            "--fingerprint-brand-version={}",
            profile.chromium_full_version
        ),
        format!(
            "--fingerprint-hardware-concurrency={}",
            profile.hardware_concurrency
        ),
        format!("--timezone={}", profile.locale_tz.timezone),
        format!("--lang={}", profile.locale_tz.locale),
        format!(
            "--accept-lang={}",
            language_list(&profile.locale_tz.accept_language)
        ),
        // Real Chromium switches for display geometry & DPI (note: `--fingerprint-screen-*`
        // are declared in 148's `000` patch but never read by any Blink patch).
        format!(
            "--window-size={},{}",
            profile.screen.avail_width, profile.screen.avail_height
        ),
        format!(
            "--force-device-scale-factor={}",
            profile.screen.device_scale_factor
        ),
    ];

    match &profile.noise_policy {
        NoisePolicy::NativeStrict => {
            let all = [
                SpoofFeature::Canvas,
                SpoofFeature::Audio,
                SpoofFeature::ClientRects,
                SpoofFeature::Font,
            ]
            .into_iter()
            .map(SpoofFeature::as_cli_value)
            .collect::<Vec<_>>()
            .join(",");
            args.push(format!("--disable-spoofing={all}"));
        }
        NoisePolicy::DeterministicSeeded { disabled } if !disabled.is_empty() => {
            let joined = disabled
                .iter()
                .map(|f| f.as_cli_value())
                .collect::<Vec<_>>()
                .join(",");
            args.push(format!("--disable-spoofing={joined}"));
        }
        NoisePolicy::DeterministicSeeded { .. } => {}
    }

    if opts.headless {
        args.push("--headless=new".to_string());
    }

    if opts.low_memory_mode {
        args.push("--disable-dev-shm-usage".to_string());
        args.push("--disable-extensions".to_string());
        args.push("--disable-features=Translate,BackForwardCache,AcceptCHFrame,MediaRouter,OptimizationHints,ProcessPerSiteUpToMainFrameThreshold".to_string());
        args.push("--disk-cache-size=1".to_string());
        args.push("--media-cache-size=1".to_string());
    }

    if opts.no_sandbox {
        args.push("--no-sandbox".to_string());
    }

    if let Some(proxy) = &opts.proxy_server {
        args.push(format!("--proxy-server={proxy}"));
    }

    args
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Platform;
    use crate::presets::{GenerateOptions, ProfileGenerator};

    #[test]
    fn emits_effective_switches_and_omits_dead_screen_switches() {
        let profile = ProfileGenerator::generate(GenerateOptions {
            seed: Some(1000),
            platform: Some(Platform::Linux),
            ..Default::default()
        });
        let args = to_chromium_args(
            &profile,
            &LaunchArgOptions {
                headless: true,
                remote_debugging_port: 0,
                user_data_dir: "/tmp/guise-test".to_string(),
                proxy_server: Some("http://127.0.0.1:18080".to_string()),
                low_memory_mode: true,
                no_sandbox: false,
            },
        );
        assert!(args.iter().any(|a| a == "--remote-debugging-port=0"));
        assert!(args.iter().any(|a| a == "--fingerprint=1000"));
        assert!(args.iter().any(|a| a == "--fingerprint-platform=linux"));
        assert!(args.iter().any(|a| a.starts_with("--force-device-scale-factor=")));
        assert!(args.iter().all(|a| !a.starts_with("--fingerprint-screen-")));
        assert!(args.iter().all(|a| !a.starts_with("--fingerprint-device-scale-factor")));
    }
}
