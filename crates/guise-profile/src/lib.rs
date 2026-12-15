//! Fingerprint profile modeling, real-world device preset synthesis,
//! cross-dimension coherence checking, and Chromium launch/context flag generation.

pub mod coherence;
pub mod launch_args;
pub mod locale;
pub mod model;
pub mod presets;

pub use coherence::{CoherenceIssue, CoherenceSeverity, validate_coherence};
pub use launch_args::{ContextOverride, LaunchArgOptions, to_chromium_args, to_context_override};
pub use model::{
    BrowserBrand, FingerprintProfile, Geolocation, LocaleTimezone, NoisePolicy, Platform,
    ScreenProfile, SpoofFeature, WebGlMode, expected_device_memory_gb,
};
pub use presets::{GenerateOptions, ProfileGenerator};
