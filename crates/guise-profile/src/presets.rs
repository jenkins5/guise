use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::devices::{SMALLEST_DISPLAY_LIMIT, SplitMix64, pick_device, seed_fits_a_real_device};
use crate::locale::{
    accept_language_header, default_language_tags, is_valid_language_tag, language_tags,
};
use crate::model::{
    BrowserBrand, FingerprintProfile, Geolocation, LocaleTimezone, NoisePolicy, Platform,
    ScreenProfile, SpoofFeature, WebGlMode, expected_device_memory_gb,
};

/// Default Chromium version aligned with the bundled `fingerprint-chromium` tag.
pub const DEFAULT_CHROMIUM_MAJOR: u16 = 148;
pub const DEFAULT_CHROMIUM_FULL_VERSION: &str = "148.0.7778.215";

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
    /// Optional position to give pages that ask for the visitor's.
    #[serde(default)]
    pub geolocation: Option<Geolocation>,
    /// Optional noise policy override.
    pub noise_policy: Option<NoisePolicy>,
    /// Full version of the browser that will run the profile (`150.0.7871.186`), so the
    /// claimed version matches the engine. Defaults to the bundled `fingerprint-chromium` tag.
    #[serde(default)]
    pub chromium_version: Option<String>,
    /// Largest display to generate, in physical pixels (`screen.width * devicePixelRatio`
    /// times the same for the height), for when memory matters more than variety: what a
    /// browser keeps per page grows with the display. `8294400` allows up to 3840x2160,
    /// `3686400` up to 2560x1440; nothing below `2073600` (1920x1080) is accepted. It is
    /// part of what a seed stands for: the same seed gives another device with another
    /// limit.
    #[serde(default)]
    pub max_display_pixels: Option<u64>,
}

impl GenerateOptions {
    /// Says what is wrong with options no device can be generated from. Language, time
    /// zone and the like are not looked at here: they end up in the profile, where
    /// `validate_coherence` finds them.
    pub fn validate(&self) -> Result<(), String> {
        match self.max_display_pixels {
            Some(limit) if limit < SMALLEST_DISPLAY_LIMIT => Err(format!(
                "max_display_pixels is {limit}, but must be at least {SMALLEST_DISPLAY_LIMIT} (1920x1080): not every device comes with a smaller display"
            )),
            _ => Ok(()),
        }
    }
}

/// Synthesizes internally consistent Chromium device identities.
pub struct ProfileGenerator;

impl ProfileGenerator {
    /// Builds a profile. Options that fail [`GenerateOptions::validate`] still give one: a
    /// display limit nothing fits gives the smallest display the device has.
    pub fn generate(opts: GenerateOptions) -> FingerprintProfile {
        let id = Uuid::new_v4();
        let platform = opts.platform.unwrap_or_else(Platform::current_host);
        let brand = opts.brand.unwrap_or(BrowserBrand::Chrome);
        let seed = opts.seed.unwrap_or_else(|| random_seed(&id, platform));

        let mut rng = SplitMix64::new(seed as u64);
        let device = pick_device(platform, seed, &mut rng, opts.max_display_pixels);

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
        let webgl_mode =
            if platform == Platform::Linux || noise_policy.is_feature_disabled(SpoofFeature::Gpu) {
                WebGlMode::HostNative
            } else {
                WebGlMode::BrowserSeedDerived
            };

        FingerprintProfile {
            id,
            seed,
            platform,
            platform_version: device.platform_version,
            brand,
            chromium_major,
            chromium_full_version,
            user_agent,
            hardware_concurrency: device.cores,
            device_memory_gb: expected_device_memory_gb(seed),
            screen: ScreenProfile {
                width: device.display.width,
                height: device.display.height,
                avail_width: device.display.width,
                avail_height: device.display.height.saturating_sub(device.reserved_height),
                device_scale_factor: device.display.scale,
                color_depth: 24,
            },
            webgl_mode,
            locale_tz: LocaleTimezone {
                timezone,
                locale,
                accept_language,
                geolocation: opts.geolocation,
            },
            noise_policy,
            webrtc_public_ip: None,
        }
    }
}

/// Draws a seed for a profile that was not given one. The browser derives both the GPU and
/// the amount of memory it reports from the seed, and some seeds pair them in a way no real
/// machine does; those are passed over.
fn random_seed(id: &Uuid, platform: Platform) -> u32 {
    let (high, low) = id.as_u64_pair();
    let mut rng = SplitMix64::new(high ^ low);
    let mut seed = 1;
    for _ in 0..64 {
        seed = (rng.next_u64() >> 32) as u32;
        if seed != 0 && seed_fits_a_real_device(seed, platform) {
            break;
        }
    }
    seed.max(1)
}

/// Reads a full Chromium version such as `148.0.7778.215` into (major, full version).
pub fn parse_chromium_version(version: &str) -> Option<(u16, String)> {
    let version = version.trim();
    let parts: Vec<&str> = version.split('.').collect();
    if parts.len() != 4
        || !parts
            .iter()
            .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
    {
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
                NoisePolicy::DeterministicSeeded {
                    disabled: Vec::new()
                },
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
        assert_eq!(
            (p.chromium_major, p.chromium_full_version.as_str()),
            (150, "150.0.7871.186")
        );
        assert!(
            p.user_agent.contains("Chrome/150.0.0.0") && p.user_agent.ends_with("Edg/150.0.0.0")
        );

        // No version, or one that is not a version, falls back to the bundled default.
        for fallback in [None, Some("Chromium"), Some("150.0"), Some("")] {
            let p = generate(fallback);
            assert_eq!(p.chromium_major, DEFAULT_CHROMIUM_MAJOR, "{fallback:?}");
            assert_eq!(p.chromium_full_version, DEFAULT_CHROMIUM_FULL_VERSION);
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
        assert_eq!(
            generate("ja-JP", None),
            "ja-JP,ja;q=0.9,en-US;q=0.8,en;q=0.7"
        );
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
    fn generated_profiles_are_coherent() {
        for platform in [Platform::Windows, Platform::MacOs, Platform::Linux] {
            for seed in 1..=3000 {
                let p = ProfileGenerator::generate(GenerateOptions {
                    seed: Some(seed),
                    platform: Some(platform),
                    ..Default::default()
                });
                // Run where the profile can run: Linux profiles need a Linux host.
                let issues = validate_coherence(&p, platform);
                let errors: Vec<_> = issues
                    .iter()
                    .filter(|i| i.severity == CoherenceSeverity::Error)
                    .collect();
                assert!(errors.is_empty(), "{platform:?} seed {seed}: {errors:?}");
                // The one thing generation cannot make right is a seed whose GPU and
                // memory, both fixed by the browser, belong to no real machine.
                let codes: Vec<_> = issues.iter().map(|i| i.code).collect();
                if seed_fits_a_real_device(seed, platform) {
                    assert!(codes.is_empty(), "{platform:?} seed {seed}: {issues:?}");
                } else {
                    assert_eq!(
                        codes,
                        ["seed_gpu_memory_mismatch"],
                        "{platform:?} seed {seed}"
                    );
                }

                assert!(
                    p.screen.avail_height < p.screen.height,
                    "{platform:?} seed {seed}"
                );
                assert!(
                    p.screen.avail_height >= 600,
                    "{platform:?} seed {seed}: {:?}",
                    p.screen
                );
            }
        }
    }

    #[test]
    fn a_seed_always_gives_the_same_device() {
        for platform in [Platform::Windows, Platform::MacOs, Platform::Linux] {
            for seed in [1, 2, 3, 77, 424_242, u32::MAX] {
                let generate = || {
                    let mut p = ProfileGenerator::generate(GenerateOptions {
                        seed: Some(seed),
                        platform: Some(platform),
                        ..Default::default()
                    });
                    p.id = Uuid::nil();
                    p
                };
                assert_eq!(
                    serde_json::to_value(generate()).unwrap(),
                    serde_json::to_value(generate()).unwrap(),
                    "{platform:?} seed {seed}"
                );
            }
        }
    }

    #[test]
    fn a_display_limit_reaches_the_screen_of_the_profile() {
        for platform in [Platform::Windows, Platform::MacOs, Platform::Linux] {
            for seed in 1..=500 {
                let options = GenerateOptions {
                    seed: Some(seed),
                    platform: Some(platform),
                    max_display_pixels: Some(2560 * 1440),
                    ..Default::default()
                };
                assert_eq!(options.validate(), Ok(()));
                let screen = ProfileGenerator::generate(options).screen;
                let side = |css: u32| (f64::from(css) * screen.device_scale_factor).round();
                assert!(
                    side(screen.width) * side(screen.height) <= 2560.0 * 1440.0,
                    "{platform:?} seed {seed}: {screen:?}"
                );
                assert!(screen.avail_height < screen.height);
            }
        }
    }

    #[test]
    fn a_display_limit_below_1920x1080_is_refused() {
        let with_limit = |limit| GenerateOptions {
            max_display_pixels: limit,
            ..Default::default()
        };
        assert_eq!(with_limit(None).validate(), Ok(()));
        assert_eq!(with_limit(Some(1920 * 1080)).validate(), Ok(()));
        let reason = with_limit(Some(1920 * 1080 - 1)).validate().unwrap_err();
        assert!(reason.contains("max_display_pixels"), "{reason}");
        assert!(reason.contains("2073600"), "{reason}");
    }

    #[test]
    fn options_without_a_display_limit_still_parse() {
        let options: GenerateOptions = serde_json::from_str(r#"{"seed": 7}"#).unwrap();
        assert_eq!(options.max_display_pixels, None);
        let options: GenerateOptions =
            serde_json::from_str(r#"{"max_display_pixels": 8294400}"#).unwrap();
        assert_eq!(options.max_display_pixels, Some(3840 * 2160));
    }

    /// Fails when the device tables or the order of the draws change. Do that knowingly:
    /// every identity that is kept by its seed alone then turns into another machine.
    #[test]
    fn the_device_behind_a_seed_is_pinned() {
        let device = |platform: Platform| {
            let p = ProfileGenerator::generate(GenerateOptions {
                seed: Some(1000),
                platform: Some(platform),
                ..Default::default()
            });
            (
                p.platform_version,
                p.hardware_concurrency,
                p.device_memory_gb,
                (p.screen.width, p.screen.height, p.screen.avail_height),
                p.screen.device_scale_factor,
            )
        };
        // Raptor Lake HX graphics: a gaming laptop on a 2560x1440 panel at 125%.
        assert_eq!(
            device(Platform::Windows),
            ("15.0.0".to_string(), 16, 16, (2048, 1152, 1104), 1.25)
        );
        // Apple M4 with 16 GB: a Mac mini on a 1920x1080 monitor, menu bar 25 + Dock 57.
        assert_eq!(
            device(Platform::MacOs),
            ("15.7.1".to_string(), 10, 16, (1920, 1080, 998), 1.0)
        );
        assert_eq!(
            device(Platform::Linux),
            ("5.15.0".to_string(), 12, 16, (1920, 1080, 1048), 1.0)
        );
    }

    #[test]
    fn seeds_drawn_at_random_fit_a_real_device() {
        for platform in [Platform::Windows, Platform::MacOs, Platform::Linux] {
            let mut seeds = std::collections::BTreeSet::new();
            for _ in 0..600 {
                let p = ProfileGenerator::generate(GenerateOptions {
                    platform: Some(platform),
                    ..Default::default()
                });
                assert_ne!(p.seed, 0);
                assert!(
                    seed_fits_a_real_device(p.seed, platform),
                    "{platform:?} seed {}",
                    p.seed
                );
                assert!(
                    validate_coherence(&p, platform).is_empty(),
                    "{platform:?} seed {}",
                    p.seed
                );
                seeds.insert(p.seed);
            }
            assert!(
                seeds.len() > 590,
                "{platform:?}: only {} distinct seeds",
                seeds.len()
            );
        }
    }
}
