use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::locale::{
    accept_language_header, default_language_tags, is_valid_language_tag, language_tags,
};
use crate::model::{
    BrowserBrand, FingerprintProfile, LocaleTimezone, NoisePolicy, Platform, ScreenProfile,
    SpoofFeature, WebGlMode, expected_device_memory_gb,
};

/// Default Chromium version aligned with the bundled `fingerprint-chromium` tag.
pub const DEFAULT_CHROMIUM_MAJOR: u16 = 148;
pub const DEFAULT_CHROMIUM_FULL_VERSION: &str = "148.0.7778.215";

/// Deterministic SplitMix64 PRNG so a seed produces identical profiles across OS/arch.
#[derive(Debug, Clone)]
struct SplitMix64(u64);

impl SplitMix64 {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_add(0x9E37_79B9_7F4A_7C15))
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        let idx = (self.next_u64() as usize) % items.len();
        &items[idx]
    }
}

/// Options controlling fingerprint profile synthesis.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GenerateOptions {
    /// Fixed 32-bit seed; random when `None`.
    pub seed: Option<u32>,
    /// Target OS; defaults to the host OS for maximum stealth.
    pub platform: Option<Platform>,
    /// Target browser brand; defaults to Chrome.
    pub brand: Option<BrowserBrand>,
    /// Optional explicit timezone (e.g. from GeoIP of proxy exit IP).
    pub timezone: Option<String>,
    /// Optional explicit BCP-47 locale (e.g. `"en-US"`).
    pub locale: Option<String>,
    /// Optional explicit Accept-Language header.
    pub accept_language: Option<String>,
    /// Optional noise policy override.
    pub noise_policy: Option<NoisePolicy>,
    /// Full version of the browser that will run the profile (`150.0.7871.186`), so the
    /// claimed version matches the engine. Defaults to the bundled `fingerprint-chromium` tag.
    #[serde(default)]
    pub chromium_version: Option<String>,
}

struct DevicePreset {
    platform_version: &'static str,
    width: u32,
    height: u32,
    taskbar_h: u32,
    scale: f64,
    cores: u8,
}

// Sizes are CSS pixels, as `screen.width` reports them: a 1920x1080 panel at 125% scaling
// is 1536x864. The Windows 11 taskbar is 48 px tall, the Windows 10 one 40 px.
const WINDOWS_PRESETS: &[DevicePreset] = &[
    DevicePreset {
        platform_version: "15.0.0",
        width: 1920,
        height: 1080,
        taskbar_h: 48,
        scale: 1.0,
        cores: 8,
    },
    DevicePreset {
        platform_version: "15.0.0",
        width: 2048,
        height: 1152,
        taskbar_h: 48,
        scale: 1.25,
        cores: 16,
    },
    DevicePreset {
        platform_version: "10.0.0",
        width: 1920,
        height: 1080,
        taskbar_h: 40,
        scale: 1.0,
        cores: 8,
    },
    DevicePreset {
        platform_version: "15.0.0",
        width: 1536,
        height: 864,
        taskbar_h: 48,
        scale: 1.25,
        cores: 12,
    },
];

const MACOS_PRESETS: &[DevicePreset] = &[
    DevicePreset {
        platform_version: "15.2.0",
        width: 1440,
        height: 900,
        taskbar_h: 65,
        scale: 2.0,
        cores: 8,
    },
    DevicePreset {
        platform_version: "15.3.0",
        width: 1512,
        height: 982,
        taskbar_h: 68,
        scale: 2.0,
        cores: 10,
    },
    DevicePreset {
        platform_version: "14.7.0",
        width: 1728,
        height: 1117,
        taskbar_h: 68,
        scale: 2.0,
        cores: 12,
    },
];

const LINUX_PRESETS: &[DevicePreset] = &[
    DevicePreset {
        platform_version: "6.8.0",
        width: 1920,
        height: 1080,
        taskbar_h: 32,
        scale: 1.0,
        cores: 8,
    },
    DevicePreset {
        platform_version: "6.11.0",
        width: 2560,
        height: 1440,
        taskbar_h: 32,
        scale: 1.0,
        cores: 16,
    },
    DevicePreset {
        platform_version: "6.8.0",
        width: 1920,
        height: 1080,
        taskbar_h: 32,
        scale: 1.0,
        cores: 12,
    },
];

/// Synthesizes internally consistent Chromium device identities.
pub struct ProfileGenerator;

impl ProfileGenerator {
    pub fn generate(opts: GenerateOptions) -> FingerprintProfile {
        let id = Uuid::new_v4();
        let seed = opts.seed.unwrap_or_else(|| {
            let bytes = id.as_bytes();
            let raw = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
            if raw == 0 { 1 } else { raw }
        });

        let mut rng = SplitMix64::new(seed as u64);
        let platform = opts.platform.unwrap_or_else(Platform::current_host);
        let brand = opts.brand.unwrap_or(BrowserBrand::Chrome);

        let preset = match platform {
            Platform::Windows => rng.pick(WINDOWS_PRESETS),
            Platform::MacOs => rng.pick(MACOS_PRESETS),
            Platform::Linux => rng.pick(LINUX_PRESETS),
        };

        let (chromium_major, chromium_full_version) = opts
            .chromium_version
            .as_deref()
            .and_then(parse_chromium_version)
            .unwrap_or((
                DEFAULT_CHROMIUM_MAJOR,
                DEFAULT_CHROMIUM_FULL_VERSION.to_string(),
            ));
        let user_agent = build_user_agent(platform, brand, chromium_major);

        let locale = opts.locale.unwrap_or_else(|| "en-US".to_string());
        // Stored the way a server will see it. A caller may give a header or a bare list;
        // either way the browser assigns the weights, so a well-formed value is rewritten
        // to what will really be sent. A malformed one is kept for the coherence check.
        let accept_language = match opts.accept_language {
            Some(given) => {
                let tags = language_tags(&given);
                if !tags.is_empty() && tags.iter().all(|tag| is_valid_language_tag(tag)) {
                    accept_language_header(&tags)
                } else {
                    given
                }
            }
            None => accept_language_header(&default_language_tags(&locale)),
        };
        let timezone = opts
            .timezone
            .unwrap_or_else(|| "America/New_York".to_string());

        // Every spoofing feature on by default, also when the profile claims the host's own
        // OS: with canvas and audio left native, every session on one machine would report
        // the same canvas and audio fingerprint and could be linked through it.
        let noise_policy = opts
            .noise_policy
            .unwrap_or(NoisePolicy::DeterministicSeeded {
                disabled: Vec::new(),
            });

        // Align honestly with `fingerprint-chromium` 148's `011-gpu-info.patch`:
        // Windows & macOS select WebGL params by seed; Linux falls back to host GPU.
        let webgl_mode = if platform == Platform::Linux
            || noise_policy.is_feature_disabled(SpoofFeature::Gpu)
        {
            WebGlMode::HostNative
        } else {
            WebGlMode::BrowserSeedDerived
        };

        FingerprintProfile {
            id,
            seed,
            platform,
            platform_version: preset.platform_version.to_string(),
            brand,
            chromium_major,
            chromium_full_version,
            user_agent,
            hardware_concurrency: preset.cores,
            device_memory_gb: expected_device_memory_gb(seed),
            screen: ScreenProfile {
                width: preset.width,
                height: preset.height,
                avail_width: preset.width,
                avail_height: preset.height.saturating_sub(preset.taskbar_h),
                device_scale_factor: preset.scale,
                color_depth: 24,
            },
            webgl_mode,
            locale_tz: LocaleTimezone {
                timezone,
                locale,
                accept_language,
                geolocation: None,
            },
            noise_policy,
            webrtc_public_ip: None,
        }
    }
}

/// Reads a full Chromium version such as `148.0.7778.215` into (major, full version).
pub fn parse_chromium_version(version: &str) -> Option<(u16, String)> {
    let version = version.trim();
    let parts: Vec<&str> = version.split('.').collect();
    if parts.len() != 4 || !parts.iter().all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit())) {
        return None;
    }
    let major: u16 = parts[0].parse().ok()?;
    (major > 0).then(|| (major, version.to_string()))
}

fn build_user_agent(platform: Platform, brand: BrowserBrand, major: u16) -> String {
    let base = format!(
        "Mozilla/5.0 ({}) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/{}.0.0.0 Safari/537.36",
        platform.ua_os_token(),
        major
    );
    match brand {
        BrowserBrand::Edge => format!("{base} Edg/{major}.0.0.0"),
        BrowserBrand::Chrome | BrowserBrand::Chromium => base,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spoofing_is_fully_on_by_default_for_every_platform() {
        for platform in [Platform::Windows, Platform::MacOs, Platform::Linux] {
            let p = ProfileGenerator::generate(GenerateOptions {
                seed: Some(21),
                platform: Some(platform),
                ..Default::default()
            });
            assert_eq!(
                p.noise_policy,
                NoisePolicy::DeterministicSeeded { disabled: Vec::new() },
                "{platform:?}"
            );
        }
    }

    #[test]
    fn claimed_version_follows_the_browser_that_runs_the_profile() {
        let generate = |version: Option<&str>| {
            ProfileGenerator::generate(GenerateOptions {
                seed: Some(21),
                platform: Some(Platform::Windows),
                brand: Some(BrowserBrand::Edge),
                chromium_version: version.map(str::to_string),
                ..Default::default()
            })
        };
        let p = generate(Some("150.0.7871.186"));
        assert_eq!((p.chromium_major, p.chromium_full_version.as_str()), (150, "150.0.7871.186"));
        assert!(p.user_agent.contains("Chrome/150.0.0.0") && p.user_agent.ends_with("Edg/150.0.0.0"));

        // No version, or one that is not a version, falls back to the bundled default.
        for fallback in [None, Some("Chromium"), Some("150.0"), Some("")] {
            let p = generate(fallback);
            assert_eq!(p.chromium_major, DEFAULT_CHROMIUM_MAJOR, "{fallback:?}");
            assert_eq!(p.chromium_full_version, DEFAULT_CHROMIUM_FULL_VERSION);
        }
    }

    #[test]
    fn windows_presets_use_css_pixel_sizes_that_exist() {
        for preset in WINDOWS_PRESETS {
            // The physical panel behind each preset is a standard one.
            let physical = (
                (preset.width as f64 * preset.scale).round() as u32,
                (preset.height as f64 * preset.scale).round() as u32,
            );
            assert!(
                [(1920, 1080), (2560, 1440)].contains(&physical),
                "{}x{} @{} is a {physical:?} panel",
                preset.width, preset.height, preset.scale
            );
        }
    }

    #[test]
    fn accept_language_is_stored_as_the_header_the_browser_sends() {
        let generate = |locale: &str, accept_language: Option<&str>| {
            ProfileGenerator::generate(GenerateOptions {
                seed: Some(11),
                locale: Some(locale.to_string()),
                accept_language: accept_language.map(str::to_string),
                ..Default::default()
            })
            .locale_tz
            .accept_language
        };
        assert_eq!(generate("en-US", None), "en-US,en;q=0.9");
        assert_eq!(generate("ja-JP", None), "ja-JP,ja;q=0.9,en-US;q=0.8,en;q=0.7");
        // A bare list and a header with other weights both end up as what is really sent.
        assert_eq!(generate("de-DE", Some("de-DE,de")), "de-DE,de;q=0.9");
        assert_eq!(generate("de-DE", Some("de-DE,de;q=0.5")), "de-DE,de;q=0.9");
        // Malformed input is left alone so that validation can name it.
        assert_eq!(generate("en-US", Some("en US;;")), "en US;;");
    }
    use crate::coherence::{CoherenceSeverity, validate_coherence};

    #[test]
    fn deterministic_generation_matches_across_calls() {
        let a = ProfileGenerator::generate(GenerateOptions {
            seed: Some(424242),
            platform: Some(Platform::Linux),
            ..Default::default()
        });
        let b = ProfileGenerator::generate(GenerateOptions {
            seed: Some(424242),
            platform: Some(Platform::Linux),
            ..Default::default()
        });
        assert_eq!(a.seed, b.seed);
        assert_eq!(a.user_agent, b.user_agent);
        assert_eq!(a.device_memory_gb, b.device_memory_gb);
        assert_eq!(a.webgl_mode, WebGlMode::HostNative);
        assert_eq!(a.screen, b.screen);
    }

    #[test]
    fn device_memory_matches_fingerprint_chromium_148_formula() {
        for seed in 1..=12 {
            let p = ProfileGenerator::generate(GenerateOptions {
                seed: Some(seed),
                platform: Some(Platform::MacOs),
                ..Default::default()
            });
            assert_eq!(p.device_memory_gb, [8, 16, 32][(seed as usize) % 3]);
        }
    }

    #[test]
    fn generated_presets_have_no_coherence_errors() {
        for platform in [Platform::Windows, Platform::MacOs, Platform::Linux] {
            for seed in 1..=8 {
                let p = ProfileGenerator::generate(GenerateOptions {
                    seed: Some(seed),
                    platform: Some(platform),
                    ..Default::default()
                });
                let issues = validate_coherence(&p, platform);
                let errors: Vec<_> = issues
                    .iter()
                    .filter(|i| i.severity == CoherenceSeverity::Error)
                    .collect();
                assert!(errors.is_empty(), "platform={platform:?}, errors={errors:?}");
            }
        }
    }
}
