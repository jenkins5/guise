use serde::{Deserialize, Serialize};

use crate::model::{FingerprintProfile, NoisePolicy, Platform};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CoherenceSeverity {
    /// Impossible real-world combination; should be rejected before launch.
    Error,
    /// Plausible but weaker stealth; caller should be warned.
    Warning,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoherenceIssue {
    pub code: &'static str,
    pub severity: CoherenceSeverity,
    pub message: String,
}

/// Validates cross-dimension coherence of a `FingerprintProfile` against real-world
/// Chromium constraints and the host OS executing the browser.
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

    // 2. WebGL renderer backend must agree with OS graphics stack.
    let renderer_lower = profile.webgl.unmasked_renderer.to_ascii_lowercase();
    match profile.platform {
        Platform::Windows => {
            if renderer_lower.contains("apple") || renderer_lower.contains("metal") || renderer_lower.contains("mesa") {
                issues.push(CoherenceIssue {
                    code: "gpu_os_mismatch",
                    severity: CoherenceSeverity::Error,
                    message: format!(
                        "Windows profile cannot use non-Windows WebGL renderer: {}",
                        profile.webgl.unmasked_renderer
                    ),
                });
            }
        }
        Platform::MacOs => {
            if renderer_lower.contains("direct3d") || renderer_lower.contains("d3d11") || renderer_lower.contains("mesa") {
                issues.push(CoherenceIssue {
                    code: "gpu_os_mismatch",
                    severity: CoherenceSeverity::Error,
                    message: format!(
                        "macOS profile cannot use Windows/Linux WebGL renderer: {}",
                        profile.webgl.unmasked_renderer
                    ),
                });
            }
        }
        Platform::Linux => {
            if renderer_lower.contains("direct3d") || renderer_lower.contains("d3d11") || renderer_lower.contains("metal") {
                issues.push(CoherenceIssue {
                    code: "gpu_os_mismatch",
                    severity: CoherenceSeverity::Error,
                    message: format!(
                        "Linux profile cannot use Direct3D/Metal WebGL renderer: {}",
                        profile.webgl.unmasked_renderer
                    ),
                });
            }
        }
    }

    // 3. Hardware concurrency & deviceMemory sanity checks.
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

    if !matches!(profile.device_memory_gb, 1 | 2 | 4 | 8) {
        issues.push(CoherenceIssue {
            code: "invalid_device_memory",
            severity: CoherenceSeverity::Error,
            message: format!(
                "Chromium caps navigator.deviceMemory to {{1, 2, 4, 8}}, got {}",
                profile.device_memory_gb
            ),
        });
    }

    // 4. Screen bounds.
    if profile.screen.avail_width > profile.screen.width
        || profile.screen.avail_height > profile.screen.height
    {
        issues.push(CoherenceIssue {
            code: "invalid_screen_avail",
            severity: CoherenceSeverity::Error,
            message: "avail screen dimensions exceed full screen dimensions".to_string(),
        });
    }

    // 5. Cross-OS host parity warning (inspired by Camoucat's canvas/rasterization matrix).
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
    fn detects_gpu_os_mismatch() {
        let mut p = ProfileGenerator::generate(GenerateOptions {
            seed: Some(7),
            platform: Some(Platform::Windows),
            ..Default::default()
        });
        p.webgl.unmasked_renderer = "ANGLE (Apple, ANGLE Metal Renderer: Apple M3)".to_string();
        let issues = validate_coherence(&p, Platform::Windows);
        assert!(issues.iter().any(|i| i.code == "gpu_os_mismatch"));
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
