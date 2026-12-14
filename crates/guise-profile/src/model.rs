use serde::{Deserialize, Serialize};
use uuid::Uuid;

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
}

/// Display geometry reported by `window.screen` and CSS media queries.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScreenProfile {
    pub width: u32,
    pub height: u32,
    pub avail_width: u32,
    pub avail_height: u32,
    pub device_scale_factor: f64,
    pub color_depth: u8,
}

/// Self-consistent WebGL vendor/renderer identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebGlProfile {
    pub vendor: String,
    pub renderer: String,
    pub unmasked_vendor: String,
    pub unmasked_renderer: String,
}

/// Geographic coordinates aligned with proxy exit IP.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Geolocation {
    pub latitude: f64,
    pub longitude: f64,
    pub accuracy: f64,
}

/// Locale, Accept-Language, timezone, and optional geolocation bundle.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LocaleTimezone {
    pub timezone: String,
    pub locale: String,
    pub accept_language: String,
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
///
/// Inspired by Camoucat's "stock Firefox does not add noise" principle combined
/// with `fingerprint-chromium`'s `--disable-spoofing` switches:
/// - `NativeStrict`: best stealth when claimed OS matches host OS (disables synthetic noise).
/// - `DeterministicSeeded`: enables seeded spoofing across all or selected surfaces.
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

/// Complete, self-consistent browser fingerprint identity.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FingerprintProfile {
    pub id: Uuid,
    /// 32-bit deterministic seed used by both `guise-profile` and `fingerprint-chromium --fingerprint`.
    pub seed: u32,
    pub platform: Platform,
    pub platform_version: String,
    pub brand: BrowserBrand,
    pub chromium_major: u16,
    pub chromium_full_version: String,
    pub user_agent: String,
    pub hardware_concurrency: u8,
    /// Capped at 8 GB per Chromium's deviceMemory privacy spec.
    pub device_memory_gb: u8,
    pub screen: ScreenProfile,
    pub webgl: WebGlProfile,
    pub locale_tz: LocaleTimezone,
    pub noise_policy: NoisePolicy,
    /// Optional WebRTC public IP override aligned with proxy exit IP.
    pub webrtc_public_ip: Option<String>,
}
