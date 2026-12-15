use serde::{Deserialize, Serialize};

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
pub fn validate_coherence(
    profile: &FingerprintProfile,
    host_os: Platform,
) -> Vec<CoherenceIssue> {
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
            message: "WebGlMode::BrowserSeedDerived conflicts with SpoofFeature::Gpu disabled".to_string(),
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::presets::{GenerateOptions, ProfileGenerator};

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
                issues.iter().any(|i| i.code == "linux_profile_on_foreign_host"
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
            assert!(validate_coherence(&p, Platform::Linux).is_empty(), "{platform:?}");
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
