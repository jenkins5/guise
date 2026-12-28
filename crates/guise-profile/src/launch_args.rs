use serde::{Deserialize, Serialize};

use crate::locale::{is_plausible_timezone, is_valid_language_tag, language_list};
use crate::model::{FingerprintProfile, Geolocation, NoisePolicy, SpoofFeature};

/// The operating system a browser is started on. Each has its own way of telling a
/// browser which language to come up in, which time zone it is in and how its display is
/// scaled (see [`to_chromium_args`] and [`launch_environment`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostOs {
    MacOs,
    Linux,
    /// Windows, and whatever else takes the language from `--lang` and has no variable
    /// for the time zone.
    Other,
}

impl HostOs {
    /// The system this program runs on, which is the one it starts browsers on.
    pub fn current() -> Self {
        if cfg!(target_os = "macos") {
            Self::MacOs
        } else if cfg!(target_os = "linux") {
            Self::Linux
        } else {
            Self::Other
        }
    }
}

/// Additional launch-time knobs for building Chromium command-line arguments.
#[derive(Debug, Clone)]
pub struct LaunchArgOptions {
    /// Where the browser is started.
    pub host: HostOs,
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
    /// `true` when the whole browser process serves this one profile. Its user agent,
    /// timezone and screen are then set on the command line, where they apply to every
    /// page, popup and worker alike. A shared worker hosts several profiles and leaves
    /// these to per-context overrides, which a process-wide switch would defeat.
    pub single_identity: bool,
    /// Pass `--disable-blink-features=AutomationControlled`, which stock Chromium needs to
    /// keep `navigator.webdriver` false while it is being driven. `fingerprint-chromium`
    /// patches that itself, and the switch would only add an "unsupported command-line
    /// flag" infobar that shrinks the page area by a telltale 52 px.
    pub automation_flag: bool,
}

/// One entry of a client-hint brand list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrandVersion {
    pub brand: String,
    pub version: String,
}

/// Client-hint data matching a profile, in the shape of CDP's `Emulation.UserAgentMetadata`.
///
/// It has to accompany every user-agent override: without it the browser stops sending
/// the `Sec-CH-UA` request headers and empties `navigator.userAgentData.brands`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserAgentMetadata {
    pub brands: Vec<BrandVersion>,
    pub full_version_list: Vec<BrandVersion>,
    pub platform: String,
    pub platform_version: String,
    pub architecture: String,
    pub model: String,
    pub mobile: bool,
    pub bitness: String,
    pub wow64: bool,
}

/// Builds the client hints `fingerprint-chromium` itself reports for `profile`, so a page
/// whose user agent is overridden agrees with workers and popups that are not.
pub fn user_agent_metadata(profile: &FingerprintProfile) -> UserAgentMetadata {
    const GREASE_BRAND: &str = "Not/A)Brand";
    let major = profile.chromium_major.to_string();
    let full = &profile.chromium_full_version;
    let mut brands = vec![("Chromium", major.clone(), full.clone())];
    if let Some(product) = profile.brand.ch_ua_brand() {
        brands.push((product, major, full.clone()));
    }
    brands.push((GREASE_BRAND, "99".to_string(), "99.0.0.0".to_string()));

    let list = |full_version: bool| {
        brands
            .iter()
            .map(|(brand, major, full)| BrandVersion {
                brand: brand.to_string(),
                version: if full_version {
                    full.clone()
                } else {
                    major.clone()
                },
            })
            .collect()
    };
    UserAgentMetadata {
        brands: list(false),
        full_version_list: list(true),
        platform: profile.platform.ch_ua_platform().to_string(),
        platform_version: profile.platform_version.clone(),
        architecture: profile.platform.ch_ua_architecture().to_string(),
        model: String::new(),
        mobile: false,
        bitness: "64".to_string(),
        wow64: false,
    }
}

/// Headless Chromium's `--screen-info` value describing the profile's display.
///
/// The switch takes physical pixels, so CSS sizes are multiplied by the scale factor;
/// the work-area insets carve the taskbar, menu bar or Dock out of `screen.availHeight`.
pub fn screen_info_switch(profile: &FingerprintProfile) -> String {
    let screen = &profile.screen;
    let scale = screen.device_scale_factor;
    let physical = |css: u32| (css as f64 * scale).round() as u32;
    let (top, bottom) = screen.work_area_insets(profile.platform);

    let mut spec = format!(
        "{}x{} devicePixelRatio={scale} colorDepth={}",
        physical(screen.width),
        physical(screen.height),
        screen.color_depth
    );
    if top > 0 {
        spec.push_str(&format!(" workAreaTop={}", physical(top)));
    }
    if bottom > 0 {
        spec.push_str(&format!(" workAreaBottom={}", physical(bottom)));
    }
    format!("--screen-info={{{spec}}}")
}

/// Per-context override payload used by `guise-cdp` in Phase 1 (and future Mojo/IPC patches in Phase 2).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextOverride {
    pub seed: u32,
    pub user_agent: String,
    pub user_agent_metadata: UserAgentMetadata,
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
    pub geolocation: Option<Geolocation>,
}

pub fn to_context_override(profile: &FingerprintProfile) -> ContextOverride {
    ContextOverride {
        seed: profile.seed,
        user_agent: profile.user_agent.clone(),
        user_agent_metadata: user_agent_metadata(profile),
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
        geolocation: profile.locale_tz.geolocation,
    }
}

/// Chromium features switched off by `LaunchArgOptions::low_memory_mode`.
const LOW_MEMORY_DISABLED_FEATURES: &[&str] = &[
    "Translate",
    "BackForwardCache",
    "AcceptCHFrame",
    "MediaRouter",
    "OptimizationHints",
    "ProcessPerSiteUpToMainFrameThreshold",
    "SpareRendererForSitePerProcess",
];

/// Converts a `FingerprintProfile` + `LaunchArgOptions` into command-line flags that are
/// genuinely read by `fingerprint-chromium` 148 and stock Chromium (omitting dead switches).
pub fn to_chromium_args(profile: &FingerprintProfile, opts: &LaunchArgOptions) -> Vec<String> {
    // A browser that hosts several profiles runs at a scale of 1 and gives each page its
    // own through CDP. The page's scale is then applied as a factor relative to the
    // browser's, in single precision: on a browser started at 1.25, a page asking for 1
    // reports a `devicePixelRatio` of 1.0000000149011612, which no real display has.
    let device_scale_factor = if opts.single_identity {
        profile.screen.device_scale_factor
    } else {
        1.0
    };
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
        // Prevent WebRTC real-IP leak outside proxy.
        "--force-webrtc-ip-handling-policy=disable_non_proxied_udp".to_string(),
        // Switches actively consumed by `fingerprint-chromium` 148 patches:
        format!("--fingerprint={}", profile.seed),
        format!("--fingerprint-platform={}", profile.platform.as_cli_value()),
        format!(
            "--fingerprint-platform-version={}",
            profile.platform_version
        ),
        format!("--fingerprint-brand={}", profile.brand.as_cli_value()),
        format!(
            "--fingerprint-brand-version={}",
            profile.chromium_full_version
        ),
        format!(
            "--fingerprint-hardware-concurrency={}",
            profile.hardware_concurrency
        ),
        // The language of the browser itself, which `Intl`, the messages of form
        // controls and its own pages are in. This is the switch Chromium has for it.
        // On macOS and Linux it does not read it (Chromium 148, 156 and Chrome 159 were
        // tried) and is told below and in `launch_environment`.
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
    ];

    // On Windows a browser that is given a scale takes it off the size of its screen
    // twice: at 1.25 a display of 1536x864 is one of 1228x691 to pages, smaller than the
    // part of it that windows can use (Chrome 159 and Chromium 162, with a window and
    // without). There only a shared browser is given one, which is 1 and does no harm. One
    // of a single profile has it from `--screen-info` if it is headless, and else that of
    // the display its window is on.
    if !(opts.host == HostOs::Other && opts.single_identity) {
        args.push(format!("--force-device-scale-factor={device_scale_factor}"));
    }

    if opts.automation_flag {
        args.push("--disable-blink-features=AutomationControlled".to_string());
    }

    if opts.single_identity {
        let (top_inset, _) = profile.screen.work_area_insets(profile.platform);
        args.push(format!("--timezone={}", profile.locale_tz.timezone));
        args.push(format!("--user-agent={}", profile.user_agent));
        // A maximized window: it fills the work area, starting below any top bar.
        args.push(format!("--window-position=0,{top_inset}"));
        if opts.headless {
            // Without this a headless browser reports its built-in 800x600 screen.
            args.push(screen_info_switch(profile));
        }
    }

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
        // Chromium reads only the last `--disable-features`, so everything goes in this one.
        // `SpareRendererForSitePerProcess`: Chromium keeps one idle renderer process warm
        // for the next cross-site navigation. Each browser pays about 26 MB for it, which a
        // browser per session cannot afford; without it such a navigation takes some 30 ms
        // longer.
        args.push(format!(
            "--disable-features={}",
            LOW_MEMORY_DISABLED_FEATURES.join(",")
        ));
        args.push("--disk-cache-size=1".to_string());
        args.push("--media-cache-size=1".to_string());
    }

    if opts.no_sandbox {
        args.push("--no-sandbox".to_string());
    }

    if let Some(proxy) = &opts.proxy_server {
        args.push(format!("--proxy-server={proxy}"));
    }

    args.extend(macos_language_arguments(profile, opts.host));
    // A browser that is given no page opens its start page, and for some builds that is
    // a web site: Debian's Chromium goes to a search engine, in the name of the session
    // and through its proxy, before anyone has asked for anything. On macOS the one
    // argument that is not a switch is taken (see above), and the start page is one of
    // the browser's own.
    if opts.host != HostOs::MacOs {
        args.push("about:blank".to_string());
    }

    args
}

/// What starts a browser on macOS in the profile's language.
///
/// There the browser takes its language from the system's list of preferred languages
/// and from nowhere else. Cocoa lets a program be given that list on its command line,
/// as `-AppleLanguages` followed by the list as a property list, and the browser, like
/// every Cocoa program, then picks the closest language it has an interface in.
///
/// The browser also reads its command line itself, and takes the list for the address
/// of a page to open. Written as `(de-DE)` it would open `http://(de-de)/`. Written as
/// XML it is no address the browser can make sense of, and is passed over. It stays the
/// one argument that is not a switch: a headless browser refuses to start with two.
fn macos_language_arguments(profile: &FingerprintProfile, host: HostOs) -> Vec<String> {
    let locale = &profile.locale_tz.locale;
    // Nothing but a language tag goes into the list. A profile with anything else is
    // turned away when its locale is set on the page.
    if host != HostOs::MacOs || !is_valid_language_tag(locale) {
        return Vec::new();
    }
    vec![
        "-AppleLanguages".to_string(),
        format!("<array><string>{locale}</string></array>"),
    ]
}

/// The environment variables that start a browser on `host` as the profile's own, beside
/// its command line: in its language, and in its time zone.
///
/// On Linux it is also told that text is UTF-8. A service or a container often runs
/// without a locale, and a browser started there cannot name a file in anything but
/// ASCII: a download called `résumé.csv` is saved without its name, and a page is not
/// given a file that has such a one. `C.UTF-8` is there on every current distribution
/// and says nothing about a language.
///
/// On Linux the browser takes its language from the environment, where `LANGUAGE` comes
/// before the locale variables, and does not read `--lang`. It needs its language pack
/// for it (the `locales/*.pak` files, which some distributions package separately) and
/// stays in English without.
///
/// `TZ` is where a program on macOS or Linux is told its time zone, and a browser there
/// takes it for the zone of the machine. Every page, frame and worker is then in it by
/// itself, where a zone that is set on a page (`Emulation.setTimezoneOverride`) reaches
/// that page's process only: a frame from another site lives in a process of its own and
/// would tell the zone of the machine. Stock Chrome has nothing else for it.
/// `fingerprint-chromium` has `--timezone`, which comes before this where both are
/// given. On Windows the variable means something else to the C runtime (`PST8PDT`,
/// not `America/Los_Angeles`) and is left alone.
pub fn launch_environment(profile: &FingerprintProfile, host: HostOs) -> Vec<(String, String)> {
    let mut environment = Vec::new();
    let locale = &profile.locale_tz.locale;
    if host == HostOs::Linux && is_valid_language_tag(locale) {
        environment.push(("LANGUAGE".to_string(), locale.replace('-', "_")));
    }
    if host == HostOs::Linux {
        environment.push(("LC_ALL".to_string(), "C.UTF-8".to_string()));
    }
    let timezone = &profile.locale_tz.timezone;
    // Nothing but the name of a zone is passed on. A profile with anything else is
    // turned away when its zone is set on the page.
    if matches!(host, HostOs::MacOs | HostOs::Linux) && is_plausible_timezone(timezone) {
        environment.push(("TZ".to_string(), timezone.clone()));
    }
    environment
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
                host: HostOs::Other,
                headless: true,
                remote_debugging_port: 0,
                user_data_dir: "/tmp/guise-test".to_string(),
                proxy_server: Some("http://127.0.0.1:18080".to_string()),
                low_memory_mode: true,
                no_sandbox: false,
                single_identity: true,
                automation_flag: false,
            },
        );
        assert!(args.iter().any(|a| a == "--remote-debugging-port=0"));
        assert!(args.iter().all(|a| !a.contains("AutomationControlled")));
        assert!(args.iter().any(|a| a == "--fingerprint=1000"));
        assert!(args.iter().any(|a| a == "--fingerprint-platform=linux"));
        assert!(args.iter().all(|a| !a.starts_with("--fingerprint-screen-")));
        assert!(
            args.iter()
                .all(|a| !a.starts_with("--fingerprint-device-scale-factor"))
        );
    }

    #[test]
    fn a_browser_shared_by_several_profiles_runs_at_scale_one() {
        let mut profile = ProfileGenerator::generate(GenerateOptions {
            seed: Some(1000),
            platform: Some(Platform::Windows),
            ..Default::default()
        });
        profile.screen.device_scale_factor = 1.25;
        let scale = |host, single_identity: bool| {
            args_on(host, &profile, single_identity, true)
                .into_iter()
                .find(|a| a.starts_with("--force-device-scale-factor="))
        };
        for host in [HostOs::MacOs, HostOs::Linux] {
            assert_eq!(
                scale(host, true).as_deref(),
                Some("--force-device-scale-factor=1.25")
            );
        }
        for host in [HostOs::MacOs, HostOs::Linux, HostOs::Other] {
            // Each page gets its own scale over CDP, relative to the browser's.
            assert_eq!(
                scale(host, false).as_deref(),
                Some("--force-device-scale-factor=1")
            );
        }
    }

    /// Given both, a browser on Windows takes the scale off its screen twice.
    #[test]
    fn a_browser_on_windows_is_told_its_scale_once() {
        let mut profile = ProfileGenerator::generate(GenerateOptions {
            seed: Some(1000),
            platform: Some(Platform::Windows),
            ..Default::default()
        });
        profile.screen.device_scale_factor = 1.25;
        for headless in [true, false] {
            let args = args_on(HostOs::Other, &profile, true, headless);
            assert!(
                args.iter()
                    .all(|a| !a.starts_with("--force-device-scale-factor")),
                "{args:?}"
            );
            let told = args.iter().any(|a| a.contains("devicePixelRatio=1.25"));
            assert_eq!(told, headless, "{args:?}");
        }
    }

    #[test]
    fn low_memory_mode_turns_features_off_in_a_single_switch() {
        let profile = ProfileGenerator::generate(GenerateOptions {
            seed: Some(1000),
            platform: Some(Platform::Windows),
            ..Default::default()
        });
        let disabled = |low_memory_mode: bool| -> Vec<String> {
            to_chromium_args(
                &profile,
                &LaunchArgOptions {
                    host: HostOs::Other,
                    headless: true,
                    remote_debugging_port: 0,
                    user_data_dir: "/tmp/guise-test".to_string(),
                    proxy_server: None,
                    low_memory_mode,
                    no_sandbox: false,
                    single_identity: true,
                    automation_flag: false,
                },
            )
            .into_iter()
            .filter(|a| a.starts_with("--disable-features="))
            .collect()
        };
        // Chromium honours only the last such switch, so there must be exactly one.
        let switches = disabled(true);
        assert_eq!(switches.len(), 1, "{switches:?}");
        let features: Vec<&str> = switches[0]
            .trim_start_matches("--disable-features=")
            .split(',')
            .collect();
        assert!(
            features.contains(&"SpareRendererForSitePerProcess"),
            "{features:?}"
        );
        assert!(features.contains(&"Translate"), "{features:?}");
        assert!(
            features.iter().all(|f| !f.is_empty() && !f.contains(' ')),
            "{features:?}"
        );
        assert!(disabled(false).is_empty());
    }

    fn args_for(
        profile: &FingerprintProfile,
        single_identity: bool,
        headless: bool,
    ) -> Vec<String> {
        args_on(HostOs::Other, profile, single_identity, headless)
    }

    fn args_on(
        host: HostOs,
        profile: &FingerprintProfile,
        single_identity: bool,
        headless: bool,
    ) -> Vec<String> {
        to_chromium_args(
            profile,
            &LaunchArgOptions {
                host,
                headless,
                remote_debugging_port: 0,
                user_data_dir: "/tmp/guise-test".to_string(),
                proxy_server: None,
                low_memory_mode: true,
                no_sandbox: false,
                single_identity,
                automation_flag: !single_identity,
            },
        )
    }

    #[test]
    fn a_single_identity_browser_gets_its_identity_on_the_command_line() {
        let profile = ProfileGenerator::generate(GenerateOptions {
            seed: Some(77),
            platform: Some(Platform::Windows),
            timezone: Some("Europe/Berlin".to_string()),
            ..Default::default()
        });
        let args = args_for(&profile, true, true);
        assert!(args.contains(&"--timezone=Europe/Berlin".to_string()));
        assert!(args.contains(&format!("--user-agent={}", profile.user_agent)));
        assert!(args.contains(&"--window-position=0,0".to_string()));
        assert!(args.iter().any(|a| a.starts_with("--screen-info={")));

        // A real display is used when the browser has a window.
        let headed = args_for(&profile, true, false);
        assert!(headed.iter().all(|a| !a.starts_with("--screen-info")));

        // `args_for` asks for the automation flag only in its shared variant.
        assert!(args.iter().all(|a| !a.contains("AutomationControlled")));

        // A shared worker must not pin these for all of its contexts.
        let shared = args_for(&profile, false, true);
        assert!(shared.contains(&"--disable-blink-features=AutomationControlled".to_string()));
        for switch in [
            "--timezone=",
            "--user-agent=",
            "--screen-info=",
            "--window-position=",
        ] {
            assert!(shared.iter().all(|a| !a.starts_with(switch)), "{switch}");
        }
    }

    /// The arguments that are not switches: what a browser takes for pages to open.
    fn not_switches(args: &[String]) -> Vec<&String> {
        args.iter().filter(|arg| !arg.starts_with('-')).collect()
    }

    #[test]
    fn each_system_is_told_the_language_of_the_browser_in_its_own_way() {
        let profile = ProfileGenerator::generate(GenerateOptions {
            seed: Some(77),
            platform: Some(Platform::Windows),
            locale: Some("de-DE".to_string()),
            ..Default::default()
        });
        // The time zone is told another way (see the next test).
        let env = |host| {
            let mut told = launch_environment(&profile, host);
            told.retain(|(name, _)| name != "TZ");
            told
        };

        // The switch is there for every system, and is all that Windows needs.
        let plain = args_on(HostOs::Other, &profile, true, true);
        assert!(plain.contains(&"--lang=de-DE".to_string()));
        assert!(plain.iter().all(|arg| !arg.contains("AppleLanguages")));
        // Started on an empty page, and not on whatever the browser would open.
        assert_eq!(not_switches(&plain), ["about:blank"]);
        assert!(env(HostOs::Other).is_empty());

        // macOS: the list of preferred languages, as the last two arguments.
        for single_identity in [true, false] {
            let mac = args_on(HostOs::MacOs, &profile, single_identity, true);
            assert_eq!(
                mac[mac.len() - 2..],
                [
                    "-AppleLanguages".to_string(),
                    "<array><string>de-DE</string></array>".to_string()
                ]
            );
            assert!(mac.contains(&"--lang=de-DE".to_string()));
            // A headless browser does not start with more than one argument that is
            // not a switch, and this one is nothing it could open.
            assert_eq!(
                not_switches(&mac),
                ["<array><string>de-DE</string></array>"]
            );
        }
        assert!(env(HostOs::MacOs).is_empty());

        // Linux: the environment, and nothing more on the command line.
        assert_eq!(
            args_on(HostOs::Linux, &profile, false, true),
            args_on(HostOs::Other, &profile, false, true)
        );
        assert_eq!(
            env(HostOs::Linux),
            [
                ("LANGUAGE".to_string(), "de_DE".to_string()),
                ("LC_ALL".to_string(), "C.UTF-8".to_string())
            ]
        );

        // Only a language tag is passed on: this would end the list and start another
        // element in it.
        let mut odd = profile.clone();
        odd.locale_tz.locale = "de</string><string>x".to_string();
        let mac = args_on(HostOs::MacOs, &odd, true, true);
        assert!(mac.iter().all(|arg| !arg.contains("AppleLanguages")));
        assert!(not_switches(&mac).is_empty(), "{mac:?}");
        let told = launch_environment(&odd, HostOs::Linux);
        assert!(told.iter().all(|(name, _)| name != "LANGUAGE"), "{told:?}");
    }

    #[test]
    fn a_browser_is_told_its_time_zone_where_the_system_has_a_variable_for_it() {
        let mut profile = ProfileGenerator::generate(GenerateOptions {
            seed: Some(77),
            platform: Some(Platform::Windows),
            timezone: Some("America/Argentina/Buenos_Aires".to_string()),
            ..Default::default()
        });
        let zone = |profile: &FingerprintProfile, host| {
            let told = launch_environment(profile, host);
            let zones: Vec<String> = told
                .into_iter()
                .filter(|(name, _)| name == "TZ")
                .map(|(_, value)| value)
                .collect();
            assert!(zones.len() <= 1, "{zones:?}");
            zones.into_iter().next()
        };
        let named = Some("America/Argentina/Buenos_Aires".to_string());
        assert_eq!(zone(&profile, HostOs::MacOs), named);
        assert_eq!(zone(&profile, HostOs::Linux), named);
        // To the C runtime of Windows the variable is a rule (`PST8PDT`), not a name.
        assert_eq!(zone(&profile, HostOs::Other), None);

        // A browser of its own gets the switch as well, which is the one that
        // `fingerprint-chromium` goes by. One that is shared has the variable only, and
        // is in the zone of the session it was started for.
        let alone = args_on(HostOs::MacOs, &profile, true, true);
        let shared = args_on(HostOs::MacOs, &profile, false, true);
        let switch = "--timezone=America/Argentina/Buenos_Aires".to_string();
        assert!(alone.contains(&switch));
        assert!(!shared.contains(&switch));

        // Only the name of a zone is passed on: `TZ` can also be a rule or name a file.
        for odd in [
            ":/etc/passwd",
            "/etc/localtime",
            "",
            "Europe/Ber lin",
            "<+03>-3",
        ] {
            profile.locale_tz.timezone = odd.to_string();
            assert_eq!(zone(&profile, HostOs::Linux), None, "{odd}");
            assert_eq!(zone(&profile, HostOs::MacOs), None, "{odd}");
        }
    }

    #[test]
    fn screen_info_is_given_in_physical_pixels_with_the_os_chrome_carved_out() {
        let mut profile = ProfileGenerator::generate(GenerateOptions {
            seed: Some(1),
            platform: Some(Platform::Windows),
            ..Default::default()
        });
        profile.screen = crate::model::ScreenProfile {
            width: 1536,
            height: 864,
            avail_width: 1536,
            avail_height: 816,
            device_scale_factor: 1.25,
            color_depth: 24,
        };
        assert_eq!(
            screen_info_switch(&profile),
            "--screen-info={1920x1080 devicePixelRatio=1.25 colorDepth=24 workAreaBottom=60}"
        );

        profile.platform = Platform::MacOs;
        profile.screen = crate::model::ScreenProfile {
            width: 1512,
            height: 982,
            avail_width: 1512,
            avail_height: 914,
            device_scale_factor: 2.0,
            color_depth: 24,
        };
        assert_eq!(
            screen_info_switch(&profile),
            "--screen-info={3024x1964 devicePixelRatio=2 colorDepth=24 workAreaTop=76 workAreaBottom=60}"
        );
    }

    #[test]
    fn client_hints_match_what_the_browser_reports_natively() {
        let profile = ProfileGenerator::generate(GenerateOptions {
            seed: Some(77),
            platform: Some(Platform::Windows),
            brand: Some(crate::model::BrowserBrand::Edge),
            ..Default::default()
        });
        let meta = user_agent_metadata(&profile);
        let names = |list: &[BrandVersion]| -> Vec<(String, String)> {
            list.iter()
                .map(|b| (b.brand.clone(), b.version.clone()))
                .collect()
        };
        assert_eq!(
            names(&meta.brands),
            [
                ("Chromium".to_string(), "148".to_string()),
                ("Microsoft Edge".to_string(), "148".to_string()),
                ("Not/A)Brand".to_string(), "99".to_string()),
            ]
        );
        assert_eq!(
            meta.full_version_list[1].version,
            profile.chromium_full_version
        );
        assert_eq!(
            (meta.platform.as_str(), meta.architecture.as_str()),
            ("Windows", "x86")
        );
        assert_eq!(meta.platform_version, profile.platform_version);

        // The CDP field names are camelCase.
        let json = serde_json::to_value(&meta).unwrap();
        assert!(json.get("fullVersionList").is_some() && json.get("platformVersion").is_some());

        let chromium = ProfileGenerator::generate(GenerateOptions {
            seed: Some(77),
            brand: Some(crate::model::BrowserBrand::Chromium),
            ..Default::default()
        });
        assert_eq!(user_agent_metadata(&chromium).brands.len(), 2);
    }
}
