use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Exact `navigator.deviceMemory` buckets returned by `fingerprint-chromium` 148
/// (`021-device-memory-cap.patch`: `kDeviceMemoryValues[fingerprint % 3]`).
pub const FINGERPRINT_CHROMIUM_DEVICE_MEMORY_BUCKETS: [u8; 3] = [8, 16, 32];

/// Computes the exact `navigator.deviceMemory` value `fingerprint-chromium` 148
/// will report for a given `seed`.
pub fn expected_device_memory_gb(seed: u32) -> u8 {
    FINGERPRINT_CHROMIUM_DEVICE_MEMORY_BUCKETS[(seed as usize) % 3]
}

/// Target operating system identity claimed by a browser profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Platform {
    Windows,
    MacOs,
    Linux,
}

impl Platform {
    /// Returns the OS of the host machine running `guise`.
    pub fn current_host() -> Self {
        #[cfg(target_os = "windows")]
        {
            Self::Windows
        }
        #[cfg(target_os = "macos")]
        {
            Self::MacOs
        }
        #[cfg(not(any(target_os = "windows", target_os = "macos")))]
        {
            Self::Linux
        }
    }

    /// Value expected by `fingerprint-chromium`'s `--fingerprint-platform`.
    pub fn as_cli_value(self) -> &'static str {
        match self {
            Self::Windows => "windows",
            Self::MacOs => "macos",
            Self::Linux => "linux",
        }
    }

    /// Value reported by `navigator.platform` in stock Chrome.
    pub fn navigator_platform(self) -> &'static str {
        match self {
            Self::Windows => "Win32",
            Self::MacOs => "MacIntel",
            Self::Linux => "Linux x86_64",
        }
    }

    /// Value reported by `Sec-CH-UA-Platform`.
    pub fn ch_ua_platform(self) -> &'static str {
        match self {
            Self::Windows => "Windows",
            Self::MacOs => "macOS",
            Self::Linux => "Linux",
        }
    }

    /// Value reported by the `architecture` client hint, as `fingerprint-chromium` reports it.
    pub fn ch_ua_architecture(self) -> &'static str {
        match self {
            Self::MacOs => "arm",
            Self::Windows | Self::Linux => "x86",
        }
    }

    /// Unified OS segment inside Chromium's User-Agent string.
    pub fn ua_os_token(self) -> &'static str {
        match self {
            Self::Windows => "Windows NT 10.0; Win64; x64",
            Self::MacOs => "Macintosh; Intel Mac OS X 10_15_7",
            Self::Linux => "X11; Linux x86_64",
        }
    }
}

/// Browser brand advertised in User-Agent and Client Hints.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BrowserBrand {
    Chrome,
    Edge,
    Chromium,
}

impl BrowserBrand {
    pub fn as_cli_value(self) -> &'static str {
        match self {
            Self::Chrome => "Chrome",
            Self::Edge => "Edge",
            Self::Chromium => "Chromium",
        }
    }

    /// The product name listed next to `Chromium` in the client-hint brand lists
    /// (`Sec-CH-UA`, `navigator.userAgentData.brands`); plain Chromium lists none.
    pub fn ch_ua_brand(self) -> Option<&'static str> {
        match self {
            Self::Chrome => Some("Google Chrome"),
            Self::Edge => Some("Microsoft Edge"),
            Self::Chromium => None,
        }
    }
}

/// Display geometry applied via `--window-size`, `--screen-info`,
/// `--force-device-scale-factor` and CDP `Emulation.setDeviceMetricsOverride`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScreenProfile {
    pub width: u32,
    pub height: u32,
    pub avail_width: u32,
    pub avail_height: u32,
    pub device_scale_factor: f64,
    pub color_depth: u8,
}

impl ScreenProfile {
    /// Splits the height taken by OS chrome (`height - avail_height`) into what sits above
    /// and below the usable area, in CSS pixels: the taskbar at the bottom on Windows, the
    /// top bar on Linux desktops, and the menu bar on top plus the Dock below on macOS.
    pub fn work_area_insets(&self, platform: Platform) -> (u32, u32) {
        let reserved = self.height.saturating_sub(self.avail_height);
        match platform {
            Platform::Windows => (0, reserved),
            Platform::Linux => (reserved, 0),
            Platform::MacOs => {
                let top = reserved.min(macos_menu_bar_height(self.width, self.height));
                (top, reserved - top)
            }
        }
    }
}

/// Height in CSS pixels of the macOS menu bar on a display of this size. Displays with a
/// camera notch have a taller one; they are the only ones with an aspect ratio near
/// 1.54:1 (1512x982, 1470x956, 1710x1112, 1728x1117), between 16:10 and 3:2.
pub(crate) fn macos_menu_bar_height(width: u32, height: u32) -> u32 {
    let notched = height > 0 && (1530..=1550).contains(&(width * 1000 / height));
    if notched { 38 } else { 25 }
}

/// Honest representation of how WebGL vendor/renderer/parameters are determined.
///
/// In `fingerprint-chromium` 144+, explicit `--fingerprint-gpu-vendor/renderer` flags
/// were removed; instead `011-gpu-info.patch` selects a full self-consistent GPU
/// parameter set internally from `seed` on Windows/macOS, and leaves Linux untouched.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum WebGlMode {
    /// Browser selects a full WebGL parameter set internally using `seed + platform`.
    BrowserSeedDerived,
    /// Host GPU is reported directly (either `--disable-spoofing=gpu` or Linux on 148).
    HostNative,
}

/// Where a page that asks for the visitor's position is told they are.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Geolocation {
    /// Degrees north of the equator, -90 to 90.
    pub latitude: f64,
    /// Degrees east of Greenwich, -180 to 180.
    pub longitude: f64,
    /// Radius in metres within which the position is said to be right.
    pub accuracy: f64,
}

impl Geolocation {
    /// Whether these are values a browser takes as a position.
    pub fn is_valid(&self) -> bool {
        (-90.0..=90.0).contains(&self.latitude)
            && (-180.0..=180.0).contains(&self.longitude)
            && self.accuracy.is_finite()
            && self.accuracy >= 0.0
    }
}

/// Locale, Accept-Language, timezone, and optional geolocation bundle.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LocaleTimezone {
    pub timezone: String,
    pub locale: String,
    pub accept_language: String,
    /// The position pages are given when they ask for it. `None`: they get none, and
    /// what the browser does with the question is left to it.
    pub geolocation: Option<Geolocation>,
}

/// Granular spoofing surfaces that `fingerprint-chromium` allows disabling via `--disable-spoofing`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SpoofFeature {
    Font,
    Audio,
    Canvas,
    ClientRects,
    Gpu,
}

impl SpoofFeature {
    pub fn as_cli_value(self) -> &'static str {
        match self {
            Self::Font => "font",
            Self::Audio => "audio",
            Self::Canvas => "canvas",
            Self::ClientRects => "clientrects",
            Self::Gpu => "gpu",
        }
    }
}

/// Controls whether pixel/audio/rect noise is injected.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum NoisePolicy {
    NativeStrict,
    DeterministicSeeded {
        #[serde(default)]
        disabled: Vec<SpoofFeature>,
    },
}

impl Default for NoisePolicy {
    fn default() -> Self {
        Self::DeterministicSeeded {
            disabled: Vec::new(),
        }
    }
}

impl NoisePolicy {
    pub fn is_feature_disabled(&self, feature: SpoofFeature) -> bool {
        match self {
            Self::NativeStrict => matches!(
                feature,
                SpoofFeature::Canvas
                    | SpoofFeature::Audio
                    | SpoofFeature::ClientRects
                    | SpoofFeature::Font
            ),
            Self::DeterministicSeeded { disabled } => disabled.contains(&feature),
        }
    }
}

/// Complete, self-consistent browser fingerprint identity aligned with `fingerprint-chromium` 148.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FingerprintProfile {
    pub id: Uuid,
    /// 32-bit deterministic seed passed to `--fingerprint=<seed>`.
    pub seed: u32,
    pub platform: Platform,
    pub platform_version: String,
    pub brand: BrowserBrand,
    pub chromium_major: u16,
    pub chromium_full_version: String,
    pub user_agent: String,
    pub hardware_concurrency: u8,
    /// Matches `fingerprint-chromium` 148 (`{8, 16, 32}` derived from `seed % 3`).
    pub device_memory_gb: u8,
    pub screen: ScreenProfile,
    pub webgl_mode: WebGlMode,
    pub locale_tz: LocaleTimezone,
    pub noise_policy: NoisePolicy,
    /// Optional WebRTC public IP override aligned with proxy exit IP.
    pub webrtc_public_ip: Option<String>,
}
