//! Fingerprint profile modeling, real-world device preset synthesis,
//! cross-dimension coherence checking, and Chromium launch/context flag generation.

pub mod coherence;
mod devices;
pub mod launch_args;
pub mod locale;
pub mod model;
pub mod presets;

pub use coherence::{CoherenceIssue, CoherenceSeverity, validate_coherence};
pub use devices::{
    SMALLEST_DISPLAY_LIMIT, expected_webgl_renderer, plausible_hardware_concurrency,
    seed_fits_a_real_device,
};
pub use launch_args::{
    BrandVersion, ContextOverride, HostOs, LaunchArgOptions, UserAgentMetadata, launch_environment,
    screen_info_switch, to_chromium_args, to_context_override, user_agent_metadata,
};
pub use model::{
    BrowserBrand, FingerprintProfile, Geolocation, LocaleTimezone, NoisePolicy, Platform,
    ScreenProfile, SpoofFeature, WebGlMode, expected_device_memory_gb,
};
pub use presets::{GenerateOptions, ProfileGenerator, parse_chromium_version};
