use serde::{Deserialize, Serialize};

use crate::devices::{
    expected_webgl_renderer, plausible_hardware_concurrency, seed_fits_a_real_device,
};
use crate::locale::{is_plausible_timezone, is_valid_language_tag, language_tags};
use crate::model::{
    FingerprintProfile, NoisePolicy, Platform, SpoofFeature, WebGlMode, expected_device_memory_gb,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CoherenceSeverity {
    /// Impossible real-world combination; should be rejected before launch.
    Error,
    /// Plausible but weaker stealth or browser mismatch; caller should be warned.
    Warning,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoherenceIssue {
    pub code: &'static str,
    pub severity: CoherenceSeverity,
    pub message: String,
}

/// Validates cross-dimension coherence of a `FingerprintProfile` against
/// `fingerprint-chromium` 148 behavior and the host OS executing the browser.
pub fn validate_coherence(profile: &FingerprintProfile, host_os: Platform) -> Vec<CoherenceIssue> {
    let mut issues = Vec::new();

    if profile.seed == 0 {
        issues.push(CoherenceIssue {
            code: "zero_seed",
            severity: CoherenceSeverity::Error,
            message: "fingerprint seed must be non-zero".to_string(),
        });
    }

    // 1. User-Agent must match claimed platform.
    let expected_token = profile.platform.ua_os_token();
    if !profile.user_agent.contains(expected_token) {
        issues.push(CoherenceIssue {
            code: "ua_platform_mismatch",
            severity: CoherenceSeverity::Error,
            message: format!(
                "User-Agent does not contain expected platform token `{expected_token}` for {:?}",
                profile.platform
            ),
        });
    }

    if profile.user_agent.contains("HeadlessChrome") {
        issues.push(CoherenceIssue {
            code: "headless_ua_leak",
            severity: CoherenceSeverity::Error,
            message: "User-Agent contains `HeadlessChrome`".to_string(),
        });
    }

    // 2. WebGL mode must agree with `fingerprint-chromium` 148 patch capabilities.
    if profile.platform == Platform::Linux && profile.webgl_mode == WebGlMode::BrowserSeedDerived {
        issues.push(CoherenceIssue {
            code: "linux_webgl_not_spoofed",
            severity: CoherenceSeverity::Error,
            message: "fingerprint-chromium 148 has no Linux WebGL config table; Linux profiles must use WebGlMode::HostNative".to_string(),
        });
    }
    if profile.platform == Platform::Linux && host_os != Platform::Linux {
        issues.push(CoherenceIssue {
            code: "linux_profile_on_foreign_host",
            severity: CoherenceSeverity::Error,
            message: format!(
                "a Linux profile cannot run on a {host_os:?} host: fingerprint-chromium does not spoof WebGL for Linux, so pages would see this machine's own GPU"
            ),
        });
    }
    if profile.noise_policy.is_feature_disabled(SpoofFeature::Gpu)
        && profile.webgl_mode == WebGlMode::BrowserSeedDerived
    {
        issues.push(CoherenceIssue {
            code: "gpu_spoofing_disabled_conflict",
            severity: CoherenceSeverity::Error,
            message: "WebGlMode::BrowserSeedDerived conflicts with SpoofFeature::Gpu disabled"
                .to_string(),
        });
    }

    // 3. Hardware concurrency & deviceMemory checks aligned with 021-device-memory-cap.patch.
    if profile.hardware_concurrency == 0 || profile.hardware_concurrency > 128 {
        issues.push(CoherenceIssue {
            code: "invalid_hardware_concurrency",
            severity: CoherenceSeverity::Error,
            message: format!(
                "hardware_concurrency={} is outside realistic bounds",
                profile.hardware_concurrency
            ),
        });
    }

    if !matches!(profile.device_memory_gb, 1 | 2 | 4 | 8 | 16 | 32) {
        issues.push(CoherenceIssue {
            code: "invalid_device_memory",
            severity: CoherenceSeverity::Error,
            message: format!(
                "device_memory_gb={} is not a valid Chromium/fingerprint-chromium bucket",
                profile.device_memory_gb
            ),
        });
    } else if profile.seed != 0 {
        let expected_mem = expected_device_memory_gb(profile.seed);
        if profile.device_memory_gb != expected_mem {
            issues.push(CoherenceIssue {
                code: "device_memory_seed_mismatch",
                severity: CoherenceSeverity::Warning,
                message: format!(
                    "profile specifies device_memory_gb={}, but fingerprint-chromium 148 will report {} GB for seed={}",
                    profile.device_memory_gb, expected_mem, profile.seed
                ),
            });
        }
    }

    // The browser picks the GPU from the seed as well; the rest of the hardware has to be
    // something that GPU is found in.
    if profile.seed != 0 && profile.webgl_mode == WebGlMode::BrowserSeedDerived {
        let gpu = expected_webgl_renderer(profile.seed, profile.platform).map(short_gpu_name);
        if let Some(gpu) = gpu
            && let Some(cores) = plausible_hardware_concurrency(profile.seed, profile.platform)
            && !cores.contains(&profile.hardware_concurrency)
        {
            let cores: Vec<String> = cores.iter().map(u8::to_string).collect();
            issues.push(CoherenceIssue {
                code: "hardware_concurrency_gpu_mismatch",
                severity: CoherenceSeverity::Warning,
                message: format!(
                    "profile specifies hardware_concurrency={}, but fingerprint-chromium 148 will report the GPU `{gpu}` for seed={}, and machines with it have {} logical cores",
                    profile.hardware_concurrency,
                    profile.seed,
                    cores.join(" or ")
                ),
            });
        }
        if let Some(gpu) = gpu
            && !seed_fits_a_real_device(profile.seed, profile.platform)
        {
            issues.push(CoherenceIssue {
                code: "seed_gpu_memory_mismatch",
                severity: CoherenceSeverity::Warning,
                message: format!(
                    "for seed={} fingerprint-chromium 148 will report the GPU `{gpu}` together with {} GB of memory, which no real machine has; another seed avoids this",
                    profile.seed,
                    expected_device_memory_gb(profile.seed)
                ),
            });
        }
    }

    // 4. Screen bounds & scale factor sanity.
    if profile.screen.avail_width > profile.screen.width
        || profile.screen.avail_height > profile.screen.height
    {
        issues.push(CoherenceIssue {
            code: "invalid_screen_avail",
            severity: CoherenceSeverity::Error,
            message: "avail screen dimensions exceed full screen dimensions".to_string(),
        });
    }
    if !(0.5..=4.0).contains(&profile.screen.device_scale_factor) {
        issues.push(CoherenceIssue {
            code: "invalid_device_scale_factor",
            severity: CoherenceSeverity::Error,
            message: format!(
                "device_scale_factor={} is outside realistic bounds [0.5, 4.0]",
                profile.screen.device_scale_factor
            ),
        });
    }

    // 5. Locale, languages and timezone. A value the browser cannot apply is not an error
    //    there: it silently keeps the host's own setting, which gives the real machine away.
    let locale = &profile.locale_tz.locale;
    let locale_ok = is_valid_language_tag(locale);
    if !locale_ok {
        issues.push(CoherenceIssue {
            code: "invalid_locale",
            severity: CoherenceSeverity::Error,
            message: format!("locale `{locale}` is not a language tag such as `en-US`"),
        });
    }
    let languages = language_tags(&profile.locale_tz.accept_language);
    if languages.is_empty() || !languages.iter().all(|tag| is_valid_language_tag(tag)) {
        issues.push(CoherenceIssue {
            code: "invalid_accept_language",
            severity: CoherenceSeverity::Error,
            message: format!(
                "accept_language `{}` is not a list of language tags such as `en-US,en;q=0.9`",
                profile.locale_tz.accept_language
            ),
        });
    } else if locale_ok && !languages[0].eq_ignore_ascii_case(locale) {
        issues.push(CoherenceIssue {
            code: "accept_language_locale_mismatch",
            severity: CoherenceSeverity::Warning,
            message: format!(
                "navigator.language will be `{}` while Intl reports locale `{locale}`",
                languages[0]
            ),
        });
    }
    let timezone = &profile.locale_tz.timezone;
    if !is_plausible_timezone(timezone) {
        issues.push(CoherenceIssue {
            code: "invalid_timezone",
            severity: CoherenceSeverity::Error,
            message: format!(
                "timezone `{timezone}` is not an IANA zone name such as `Europe/Berlin`"
            ),
        });
    }

    if let Some(position) = &profile.locale_tz.geolocation
        && !position.is_valid()
    {
        issues.push(CoherenceIssue {
            code: "invalid_geolocation",
            severity: CoherenceSeverity::Error,
            message: format!(
                "geolocation {}, {} with an accuracy of {} m is not a position: latitude goes from -90 to 90, longitude from -180 to 180, and accuracy is not negative",
                position.latitude, position.longitude, position.accuracy
            ),
        });
    }

    // 6. Cross-OS host parity warning (inspired by Camoucat's canvas/rasterization matrix).
    if profile.platform != host_os && matches!(profile.noise_policy, NoisePolicy::NativeStrict) {
        issues.push(CoherenceIssue {
            code: "cross_os_without_canvas_mask",
            severity: CoherenceSeverity::Warning,
            message: format!(
                "Claiming {:?} on {:?} host with NativeStrict noise policy may leak host font/GPU rasterization",
                profile.platform, host_os
            ),
        });
    }

    issues
}

/// The model name inside a WebGL renderer string, e.g. `Apple M4` or
/// `Intel(R) Iris(R) Xe Graphics (0x00009A49)`.
fn short_gpu_name(renderer: &str) -> &str {
    let name = renderer
        .strip_prefix("ANGLE (")
        .and_then(|rest| rest.split_once(", "))
        .map_or(renderer, |(_, name)| name);
    let name = name.strip_prefix("ANGLE Metal Renderer: ").unwrap_or(name);
    let end = name
        .find(" Direct3D11")
        .or_else(|| name.find(", "))
        .unwrap_or(name.len());
    &name[..end]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Geolocation;
    use crate::presets::{GenerateOptions, ProfileGenerator};

    #[test]
    fn warns_when_the_hardware_cannot_have_the_gpu_the_seed_selects() {
        let issue = |p: &FingerprintProfile, code: &str| {
            validate_coherence(p, Platform::MacOs)
                .into_iter()
                .find(|i| i.code == code)
        };
        let generate = |seed: u32, platform: Platform| {
            ProfileGenerator::generate(GenerateOptions {
                seed: Some(seed),
                platform: Some(platform),
                ..Default::default()
            })
        };

        // Seed 2 on macOS is an Apple M4, which has 8 or 10 cores.
        let mut p = generate(2, Platform::MacOs);
        assert!(validate_coherence(&p, Platform::MacOs).is_empty());
        p.hardware_concurrency = 12;
        let found = issue(&p, "hardware_concurrency_gpu_mismatch").expect("warning");
        assert_eq!(found.severity, CoherenceSeverity::Warning);
        assert!(found.message.contains("`Apple M4`"), "{}", found.message);
        assert!(
            found.message.contains("8 or 10 logical cores"),
            "{}",
            found.message
        );

        // Seed 8 on Windows is Meteor Lake's Arc graphics: 18 or 22 threads.
        let mut p = generate(8, Platform::Windows);
        p.hardware_concurrency = 8;
        let found = issue(&p, "hardware_concurrency_gpu_mismatch").expect("warning");
        assert!(
            found
                .message
                .contains("`Intel(R) Arc(TM) Graphics (0x00007D55)`"),
            "{}",
            found.message
        );

        // With the GPU left to the host, the seed says nothing about the hardware.
        let mut p = ProfileGenerator::generate(GenerateOptions {
            seed: Some(8),
            platform: Some(Platform::Windows),
            noise_policy: Some(NoisePolicy::DeterministicSeeded {
                disabled: vec![SpoofFeature::Gpu],
            }),
            ..Default::default()
        });
        p.hardware_concurrency = 2;
        assert!(issue(&p, "hardware_concurrency_gpu_mismatch").is_none());

        // Seed 6 on macOS is an M4 (6 % 2 == 0) with 8 GB (6 % 3 == 0); the M4 starts at 16.
        let p = generate(6, Platform::MacOs);
        let found = issue(&p, "seed_gpu_memory_mismatch").expect("warning");
        assert_eq!(found.severity, CoherenceSeverity::Warning);
        assert!(
            found.message.contains("`Apple M4` together with 8 GB"),
            "{}",
            found.message
        );
        assert!(issue(&generate(6, Platform::Windows), "seed_gpu_memory_mismatch").is_none());
    }

    #[test]
    fn rejects_linux_browser_seed_derived_webgl() {
        let mut p = ProfileGenerator::generate(GenerateOptions {
            seed: Some(7),
            platform: Some(Platform::Linux),
            ..Default::default()
        });
        p.webgl_mode = WebGlMode::BrowserSeedDerived;
        let issues = validate_coherence(&p, Platform::Linux);
        assert!(issues.iter().any(|i| i.code == "linux_webgl_not_spoofed"));
    }

    #[test]
    fn warns_when_device_memory_deviates_from_seed() {
        let mut p = ProfileGenerator::generate(GenerateOptions {
            seed: Some(1), // 1 % 3 == 1 -> 16 GB
            platform: Some(Platform::Windows),
            ..Default::default()
        });
        assert_eq!(p.device_memory_gb, 16);
        p.device_memory_gb = 8;
        let issues = validate_coherence(&p, Platform::Windows);
        assert!(
            issues
                .iter()
                .any(|i| i.code == "device_memory_seed_mismatch"
                    && i.severity == CoherenceSeverity::Warning)
        );
    }

    #[test]
    fn linux_profiles_are_only_accepted_on_a_linux_host() {
        let p = ProfileGenerator::generate(GenerateOptions {
            seed: Some(7),
            platform: Some(Platform::Linux),
            ..Default::default()
        });
        assert!(validate_coherence(&p, Platform::Linux).is_empty());
        for host in [Platform::MacOs, Platform::Windows] {
            let issues = validate_coherence(&p, host);
            assert!(
                issues
                    .iter()
                    .any(|i| i.code == "linux_profile_on_foreign_host"
                        && i.severity == CoherenceSeverity::Error),
                "{host:?}"
            );
        }
        // Windows and macOS profiles get a GPU from the seed and may run anywhere.
        for platform in [Platform::Windows, Platform::MacOs] {
            let p = ProfileGenerator::generate(GenerateOptions {
                seed: Some(7),
                platform: Some(platform),
                ..Default::default()
            });
            assert!(
                validate_coherence(&p, Platform::Linux).is_empty(),
                "{platform:?}"
            );
        }
    }

    #[test]
    fn generated_profiles_have_coherent_locale_settings() {
        for locale in [None, Some("ja-JP"), Some("de"), Some("zh-Hant-TW")] {
            let p = ProfileGenerator::generate(GenerateOptions {
                seed: Some(3),
                platform: Some(Platform::Windows),
                locale: locale.map(str::to_string),
                ..Default::default()
            });
            let issues = validate_coherence(&p, Platform::Windows);
            assert!(issues.is_empty(), "{locale:?}: {issues:?}");
        }
    }

    #[test]
    fn rejects_malformed_locale_languages_and_timezone() {
        let base = ProfileGenerator::generate(GenerateOptions {
            seed: Some(3),
            platform: Some(Platform::Windows),
            ..Default::default()
        });
        let codes = |p: &FingerprintProfile| -> Vec<(&'static str, CoherenceSeverity)> {
            validate_coherence(p, Platform::Windows)
                .into_iter()
                .map(|i| (i.code, i.severity))
                .collect()
        };

        let mut p = base.clone();
        p.locale_tz.locale = "!!!".to_string();
        assert!(codes(&p).contains(&("invalid_locale", CoherenceSeverity::Error)));

        let mut p = base.clone();
        p.locale_tz.timezone = "not a zone".to_string();
        assert!(codes(&p).contains(&("invalid_timezone", CoherenceSeverity::Error)));

        let mut p = base.clone();
        p.locale_tz.accept_language = "en US".to_string();
        assert!(codes(&p).contains(&("invalid_accept_language", CoherenceSeverity::Error)));

        let mut p = base.clone();
        p.locale_tz.accept_language = "fr-FR,fr;q=0.9".to_string();
        assert!(codes(&p).contains(&(
            "accept_language_locale_mismatch",
            CoherenceSeverity::Warning
        )));
    }

    #[test]
    fn rejects_a_position_that_is_not_on_earth() {
        let coherent = |latitude: f64, longitude: f64, accuracy: f64| {
            let p = ProfileGenerator::generate(GenerateOptions {
                seed: Some(7),
                platform: Some(Platform::Windows),
                geolocation: Some(Geolocation {
                    latitude,
                    longitude,
                    accuracy,
                }),
                ..Default::default()
            });
            !validate_coherence(&p, Platform::Windows)
                .iter()
                .any(|i| i.code == "invalid_geolocation" && i.severity == CoherenceSeverity::Error)
        };
        assert!(coherent(52.52, 13.405, 40.0));
        assert!(coherent(-90.0, 180.0, 0.0));
        assert!(!coherent(90.1, 0.0, 10.0));
        assert!(!coherent(0.0, -180.1, 10.0));
        assert!(!coherent(0.0, 0.0, -1.0));
        assert!(!coherent(f64::NAN, 0.0, 10.0));
        assert!(!coherent(0.0, 0.0, f64::INFINITY));
    }

    #[test]
    fn warns_on_cross_os_native_strict() {
        let p = ProfileGenerator::generate(GenerateOptions {
            seed: Some(9),
            platform: Some(Platform::Windows),
            noise_policy: Some(NoisePolicy::NativeStrict),
            ..Default::default()
        });
        let issues = validate_coherence(&p, Platform::Linux);
        assert!(
            issues
                .iter()
                .any(|i| i.code == "cross_os_without_canvas_mask"
                    && i.severity == CoherenceSeverity::Warning)
        );
    }
}
