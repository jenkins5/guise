//! Fingerprint profile modeling, real-world device preset synthesis,
//! cross-dimension coherence checking, and Chromium launch/context flag generation.

pub mod coherence;
pub mod launch_args;
pub mod model;
pub mod presets;

pub use coherence::{CoherenceIssue, CoherenceSeverity, validate_coherence};
pub use launch_args::{ContextOverride, LaunchArgOptions, to_context_override, to_chromium_args};
pub use model::{
    BrowserBrand, FingerprintProfile, Geolocation, LocaleTimezone, NoisePolicy, Platform,
    ScreenProfile, SpoofFeature, WebGlProfile,
};
pub use presets::{GenerateOptions, ProfileGenerator};
