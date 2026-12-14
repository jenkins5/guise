use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::model::{
    BrowserBrand, FingerprintProfile, LocaleTimezone, NoisePolicy, Platform, ScreenProfile,
    SpoofFeature, WebGlProfile,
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
}

struct DevicePreset {
    platform_version: &'static str,
    width: u32,
    height: u32,
    taskbar_h: u32,
    scale: f64,
    cores: u8,
    memory_gb: u8,
    webgl_vendor: &'static str,
    webgl_renderer: &'static str,
}

const WINDOWS_PRESETS: &[DevicePreset] = &[
    DevicePreset {
        platform_version: "15.0.0",
        width: 1920,
        height: 1080,
        taskbar_h: 40,
        scale: 1.0,
        cores: 8,
        memory_gb: 8,
        webgl_vendor: "Google Inc. (NVIDIA)",
        webgl_renderer: "ANGLE (NVIDIA, NVIDIA GeForce RTX 3060 Direct3D11 vs_5_0 ps_5_0, D3D11)",
    },
    DevicePreset {
        platform_version: "15.0.0",
        width: 2560,
        height: 1440,
        taskbar_h: 40,
        scale: 1.25,
        cores: 16,
        memory_gb: 8,
        webgl_vendor: "Google Inc. (NVIDIA)",
        webgl_renderer: "ANGLE (NVIDIA, NVIDIA GeForce RTX 4070 Direct3D11 vs_5_0 ps_5_0, D3D11)",
    },
    DevicePreset {
        platform_version: "10.0.0",
        width: 1920,
        height: 1080,
        taskbar_h: 40,
        scale: 1.0,
        cores: 8,
        memory_gb: 8,
        webgl_vendor: "Google Inc. (Intel)",
        webgl_renderer: "ANGLE (Intel, Intel(R) Iris(R) Xe Graphics Direct3D11 vs_5_0 ps_5_0, D3D11)",
    },
    DevicePreset {
        platform_version: "15.0.0",
        width: 1920,
        height: 1080,
        taskbar_h: 40,
        scale: 1.25,
        cores: 12,
        memory_gb: 8,
        webgl_vendor: "Google Inc. (AMD)",
        webgl_renderer: "ANGLE (AMD, AMD Radeon RX 6700 XT Direct3D11 vs_5_0 ps_5_0, D3D11)",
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
        memory_gb: 8,
        webgl_vendor: "Google Inc. (Apple)",
        webgl_renderer: "ANGLE (Apple, ANGLE Metal Renderer: Apple M2, Unspecified Version)",
    },
    DevicePreset {
        platform_version: "15.3.0",
        width: 1512,
        height: 982,
        taskbar_h: 68,
        scale: 2.0,
        cores: 10,
        memory_gb: 8,
        webgl_vendor: "Google Inc. (Apple)",
        webgl_renderer: "ANGLE (Apple, ANGLE Metal Renderer: Apple M3 Pro, Unspecified Version)",
    },
    DevicePreset {
        platform_version: "14.7.0",
        width: 1728,
        height: 1117,
        taskbar_h: 68,
        scale: 2.0,
        cores: 12,
        memory_gb: 8,
        webgl_vendor: "Google Inc. (Apple)",
        webgl_renderer: "ANGLE (Apple, ANGLE Metal Renderer: Apple M2 Pro, Unspecified Version)",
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
        memory_gb: 8,
        webgl_vendor: "Google Inc. (Intel)",
        webgl_renderer: "ANGLE (Intel, Mesa Intel(R) UHD Graphics 770 (ADL-S GT1), OpenGL 4.6)",
    },
    DevicePreset {
        platform_version: "6.11.0",
        width: 2560,
        height: 1440,
        taskbar_h: 32,
        scale: 1.0,
        cores: 16,
        memory_gb: 8,
        webgl_vendor: "Google Inc. (AMD)",
        webgl_renderer: "ANGLE (AMD, AMD Radeon RX 6800 (radeonsi, navi21, LLVM 18.1.3), OpenGL 4.6)",
    },
    DevicePreset {
        platform_version: "6.8.0",
        width: 1920,
        height: 1080,
        taskbar_h: 32,
        scale: 1.0,
        cores: 12,
        memory_gb: 8,
        webgl_vendor: "Google Inc. (NVIDIA Corporation)",
        webgl_renderer: "ANGLE (NVIDIA Corporation, NVIDIA GeForce RTX 3070/PCIe/SSE2, OpenGL 4.5)",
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
            // Avoid seed == 0 since some downstream switches treat 0 as disabled.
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

        let chromium_major = DEFAULT_CHROMIUM_MAJOR;
        let chromium_full_version = DEFAULT_CHROMIUM_FULL_VERSION.to_string();
        let user_agent = build_user_agent(platform, brand, chromium_major);

        let locale = opts.locale.unwrap_or_else(|| "en-US".to_string());
        let accept_language = opts
            .accept_language
            .unwrap_or_else(|| format!("{locale},en;q=0.9"));
        let timezone = opts
            .timezone
            .unwrap_or_else(|| "America/New_York".to_string());

        // Match Camoucat's stealth insight: on the same host OS, avoid synthetic canvas/audio noise
        // by default; when emulating another OS, enable seeded spoofing to mask host rasterization.
        let noise_policy = opts.noise_policy.unwrap_or_else(|| {
            if platform == Platform::current_host() {
                NoisePolicy::DeterministicSeeded {
                    disabled: vec![SpoofFeature::Canvas, SpoofFeature::Audio],
                }
            } else {
                NoisePolicy::DeterministicSeeded {
                    disabled: Vec::new(),
                }
            }
        });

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
            device_memory_gb: preset.memory_gb,
            screen: ScreenProfile {
                width: preset.width,
                height: preset.height,
                avail_width: preset.width,
                avail_height: preset.height.saturating_sub(preset.taskbar_h),
                device_scale_factor: preset.scale,
                color_depth: 24,
            },
            webgl: WebGlProfile {
                vendor: "WebKit".to_string(),
                renderer: "WebKit WebGL".to_string(),
                unmasked_vendor: preset.webgl_vendor.to_string(),
                unmasked_renderer: preset.webgl_renderer.to_string(),
            },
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
        assert_eq!(a.webgl, b.webgl);
        assert_eq!(a.screen, b.screen);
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
