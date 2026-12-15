//! The devices a generated profile can claim to be.
//!
//! `fingerprint-chromium` 148 decides two things from the seed alone, and guise cannot
//! change either: the GPU that WebGL reports (`011-gpu-info.patch`,
//! `configs[seed % configs.size()]`: thirteen Windows laptop GPUs, two Apple chips) and
//! `navigator.deviceMemory` (`021-device-memory-cap.patch`). What guise does choose - the
//! logical core count, the OS release and the display - is therefore drawn from what
//! machines with that GPU were sold with, so a page never sees an Apple M4 with twelve
//! cores or a 2019 ultrabook chip with twenty-two threads.
//!
//! The tables are a snapshot. OS releases age fastest and are the first thing to refresh.

use crate::model::{Platform, expected_device_memory_gb, macos_menu_bar_height};

/// Deterministic SplitMix64 PRNG so a seed produces identical profiles across OS/arch.
#[derive(Debug, Clone)]
pub(crate) struct SplitMix64(u64);

impl SplitMix64 {
    pub(crate) fn new(seed: u64) -> Self {
        Self(seed.wrapping_add(0x9E37_79B9_7F4A_7C15))
    }

    pub(crate) fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Picks one item, each with a chance proportional to its weight.
    fn weighted<'a, T>(&mut self, items: &'a [(T, u32)]) -> &'a T {
        let total: u64 = items.iter().map(|(_, weight)| u64::from(*weight)).sum();
        let mut point = self.next_u64() % total.max(1);
        for (item, weight) in items {
            let weight = u64::from(*weight);
            if point < weight {
                return item;
            }
            point -= weight;
        }
        &items[items.len() - 1].0
    }
}

/// A display in CSS pixels, as `screen.width` and `screen.height` report it, with the
/// scale factor (`devicePixelRatio`) that maps it onto the physical panel.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Display {
    pub width: u32,
    pub height: u32,
    pub scale: f64,
}

impl Display {
    /// Pixels of the panel itself, which is what the browser has to draw and keep.
    pub fn physical_pixels(&self) -> u64 {
        let side = |css: u32| (f64::from(css) * self.scale).round() as u64;
        side(self.width) * side(self.height)
    }
}

/// The lowest `max_display_pixels` the generator takes, a 1920x1080 panel: every GPU and
/// every Mac in the tables is found with a display that fits it.
pub const SMALLEST_DISPLAY_LIMIT: u64 = 1920 * 1080;

/// Draws a display from `pool`, leaving out those with more pixels than `max_pixels`. If
/// none fits, the smallest one is drawn.
fn pick_display(rng: &mut SplitMix64, pool: Weighted<Display>, max_pixels: Option<u64>) -> Display {
    let Some(limit) = max_pixels else {
        return *rng.weighted(pool);
    };
    let fitting: Vec<_> = pool
        .iter()
        .filter(|(display, _)| display.physical_pixels() <= limit)
        .copied()
        .collect();
    if fitting.is_empty() {
        // One draw all the same, so that what is picked after the display does not move.
        rng.weighted(pool);
        return smallest(pool);
    }
    *rng.weighted(&fitting)
}

fn smallest(pool: Weighted<Display>) -> Display {
    pool.iter()
        .map(|(display, _)| *display)
        .min_by_key(Display::physical_pixels)
        .expect("display pools are not empty")
}

const fn display(width: u32, height: u32, scale: f64) -> Display {
    Display {
        width,
        height,
        scale,
    }
}

/// What the generator picked for one profile.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Device {
    pub platform_version: String,
    pub display: Display,
    /// CSS pixels of the display's height taken by the taskbar, the menu bar and Dock, or
    /// the desktop's top bar.
    pub reserved_height: u32,
    pub cores: u8,
}

type Weighted<T> = &'static [(T, u32)];

// ---------------------------------------------------------------------------------------
// Windows
// ---------------------------------------------------------------------------------------

/// A Windows release as `Sec-CH-UA-Platform-Version` tells them apart.
#[derive(Debug, Clone, Copy, PartialEq)]
struct WindowsRelease {
    platform_version: &'static str,
    /// Taskbar height in CSS pixels; it scales with the display, so this holds at any DPI.
    taskbar: u32,
}

const WINDOWS_10: WindowsRelease = WindowsRelease {
    platform_version: "10.0.0",
    taskbar: 40,
};
/// Windows 11 22H2 and 23H2.
const WINDOWS_11_23H2: WindowsRelease = WindowsRelease {
    platform_version: "15.0.0",
    taskbar: 48,
};
/// Windows 11 24H2 and later.
const WINDOWS_11_24H2: WindowsRelease = WindowsRelease {
    platform_version: "19.0.0",
    taskbar: 48,
};

/// Machines from before Windows 11 existed: many still run what they shipped with.
const RELEASES_SINCE_2018: Weighted<WindowsRelease> =
    &[(WINDOWS_10, 5), (WINDOWS_11_23H2, 2), (WINDOWS_11_24H2, 3)];
/// Sold with Windows 10 or the first Windows 11.
const RELEASES_SINCE_2020: Weighted<WindowsRelease> =
    &[(WINDOWS_10, 3), (WINDOWS_11_23H2, 3), (WINDOWS_11_24H2, 4)];
/// Sold with Windows 11.
const RELEASES_SINCE_2022: Weighted<WindowsRelease> = &[(WINDOWS_11_23H2, 2), (WINDOWS_11_24H2, 3)];

// Windows displays. Each entry is a standard panel at a scaling Windows offers for it whose
// CSS size is a whole number; popular settings that are not (2560x1600 at 150%) are left
// out, because the size a page sees would then depend on how the browser rounds.

/// Business and budget laptops with integrated graphics from 2018-2020.
const OFFICE_DISPLAYS: Weighted<Display> = &[
    (display(1536, 864, 1.25), 5), // 1920x1080, 15.6"
    (display(1920, 1080, 1.0), 3), // 1920x1080 at 100%, or a desk monitor
    (display(1366, 768, 1.0), 3),
    (display(1280, 720, 1.5), 2),  // 1920x1080, 13-14"
    (display(2560, 1440, 1.0), 1), // desk monitor
];

/// Thin-and-light laptops with integrated graphics from 2020 on.
const ULTRABOOK_DISPLAYS: Weighted<Display> = &[
    (display(1536, 864, 1.25), 6), // 1920x1080, 15.6"
    (display(1920, 1080, 1.0), 4),
    (display(1280, 720, 1.5), 3),   // 1920x1080, 13-14"
    (display(1536, 960, 1.25), 3),  // 1920x1200
    (display(1280, 800, 1.5), 2),   // 1920x1200, 13-14"
    (display(1280, 800, 2.0), 2),   // 2560x1600, 13-14"
    (display(1440, 900, 2.0), 2),   // 2880x1800
    (display(2560, 1440, 1.0), 2),  // desk monitor
    (display(2048, 1152, 1.25), 1), // 2560x1440 desk monitor at 125%
    (display(2560, 1440, 1.5), 1),  // 3840x2160 desk monitor
];

/// Premium thin-and-light laptops from 2024 on, where 16:10 and high-density panels are
/// the norm.
const PREMIUM_DISPLAYS: Weighted<Display> = &[
    (display(1536, 960, 1.25), 4), // 1920x1200
    (display(1280, 800, 1.5), 3),  // 1920x1200, 13-14"
    (display(1440, 900, 2.0), 3),  // 2880x1800
    (display(1280, 800, 2.0), 2),  // 2560x1600, 13-14"
    (display(1920, 1200, 1.5), 2), // 2880x1800 at 150%
    (display(1920, 1200, 1.0), 2),
    (display(1536, 864, 1.25), 2),
    (display(1920, 1080, 1.0), 2),
    (display(2560, 1440, 1.0), 2), // desk monitor
    (display(2560, 1440, 1.5), 1), // 3840x2160 desk monitor
];

/// Gaming laptops with a discrete GPU, often on a desk monitor.
const GAMING_DISPLAYS: Weighted<Display> = &[
    (display(1920, 1080, 1.0), 5),
    (display(1536, 864, 1.25), 5),
    (display(2560, 1440, 1.0), 3),
    (display(2048, 1152, 1.25), 3), // 2560x1440 at 125%
    (display(1536, 960, 1.25), 2),  // 1920x1200, 16"
    (display(1920, 1200, 1.0), 2),
    (display(2048, 1280, 1.25), 2), // 2560x1600, 16"
    (display(3440, 1440, 1.0), 1),  // ultrawide desk monitor
    (display(2560, 1440, 1.5), 1),  // 3840x2160 desk monitor
];

/// One entry of the browser's Windows GPU table and the machines it is found in.
struct WindowsGpu {
    renderer: &'static str,
    /// Logical processors of the CPUs this GPU is built into or paired with.
    cores: Weighted<u8>,
    releases: Weighted<WindowsRelease>,
    displays: Weighted<Display>,
}

/// Tiger Lake-U (i5-1135G7, i7-1165G7): 4 cores, 8 threads.
const IRIS_XE_TIGER_LAKE: WindowsGpu = WindowsGpu {
    renderer: "ANGLE (Intel, Intel(R) Iris(R) Xe Graphics (0x00009A49) Direct3D11 vs_5_0 ps_5_0, D3D11)",
    cores: &[(8, 1)],
    releases: RELEASES_SINCE_2020,
    displays: ULTRABOOK_DISPLAYS,
};
/// Alder Lake-P (i5-1240P, i7-1260P: 16 threads; i7-1280P, i7-12700H: 20).
const IRIS_XE_ALDER_LAKE: WindowsGpu = WindowsGpu {
    renderer: "ANGLE (Intel, Intel(R) Iris(R) Xe Graphics (0x000046A6) Direct3D11 vs_5_0 ps_5_0, D3D11)",
    cores: &[(16, 3), (20, 2)],
    releases: RELEASES_SINCE_2022,
    displays: ULTRABOOK_DISPLAYS,
};
/// Paired with 6- and 8-core H-series chips of 2021-2022 (Ryzen 5 5600H, i7-11800H,
/// Ryzen 7 5800H, i7-12700H).
const RTX_3060_LAPTOP: WindowsGpu = WindowsGpu {
    renderer: "ANGLE (NVIDIA, NVIDIA GeForce RTX 3060 Laptop GPU (0x00002560) Direct3D11 vs_5_0 ps_5_0, D3D11)",
    cores: &[(12, 2), (16, 5), (20, 2)],
    releases: RELEASES_SINCE_2020,
    displays: GAMING_DISPLAYS,
};
/// Raptor Lake-P (i5-1340P, i7-1360P: 16 threads; i7-13700H: 20).
const IRIS_XE_RAPTOR_LAKE: WindowsGpu = WindowsGpu {
    renderer: "ANGLE (Intel, Intel(R) Iris(R) Xe Graphics (0x0000A7A0) Direct3D11 vs_5_0 ps_5_0, D3D11)",
    cores: &[(16, 3), (20, 2)],
    releases: RELEASES_SINCE_2022,
    displays: ULTRABOOK_DISPLAYS,
};
/// Cezanne (Ryzen 5 5600U/H: 12 threads; Ryzen 7 5800U/H: 16).
const RADEON_CEZANNE: WindowsGpu = WindowsGpu {
    renderer: "ANGLE (AMD, AMD Radeon(TM) Graphics (0x00001638) Direct3D11 vs_5_0 ps_5_0, D3D11)",
    cores: &[(12, 1), (16, 1)],
    releases: RELEASES_SINCE_2020,
    displays: ULTRABOOK_DISPLAYS,
};
/// Comet Lake-U (i5-10210U, i7-10510U: 8 threads; i7-10710U: 12; i3-10110U: 4).
const UHD_COMET_LAKE: WindowsGpu = WindowsGpu {
    renderer: "ANGLE (Intel, Intel(R) UHD Graphics (0x00009B41) Direct3D11 vs_5_0 ps_5_0, D3D11)",
    cores: &[(8, 5), (12, 1), (4, 1)],
    releases: RELEASES_SINCE_2018,
    displays: OFFICE_DISPLAYS,
};
/// Meteor Lake-H (Core Ultra 5 125H: 18 threads; Core Ultra 7 155H: 22).
const ARC_METEOR_LAKE: WindowsGpu = WindowsGpu {
    renderer: "ANGLE (Intel, Intel(R) Arc(TM) Graphics (0x00007D55) Direct3D11 vs_5_0 ps_5_0, D3D11)",
    cores: &[(18, 2), (22, 3)],
    releases: RELEASES_SINCE_2022,
    displays: PREMIUM_DISPLAYS,
};
/// Whiskey Lake-U (i5-8265U, i7-8565U: 8 threads; i3-8145U: 4).
const UHD_620_WHISKEY_LAKE: WindowsGpu = WindowsGpu {
    renderer: "ANGLE (Intel, Intel(R) UHD Graphics 620 (0x00003EA0) Direct3D11 vs_5_0 ps_5_0, D3D11)",
    cores: &[(8, 5), (4, 1)],
    releases: RELEASES_SINCE_2018,
    displays: OFFICE_DISPLAYS,
};
/// Paired with 2023-2024 H- and HX-series chips (i5-12450H: 12 threads; i7-13620H,
/// Ryzen 7 7840HS: 16; i7-13700H: 20; i7-13700HX: 24).
const RTX_4060_LAPTOP: WindowsGpu = WindowsGpu {
    renderer: "ANGLE (NVIDIA, NVIDIA GeForce RTX 4060 Laptop GPU (0x000028E0) Direct3D11 vs_5_0 ps_5_0, D3D11)",
    cores: &[(12, 1), (16, 3), (20, 3), (24, 1)],
    releases: RELEASES_SINCE_2022,
    displays: GAMING_DISPLAYS,
};
/// The integrated GPU of Raptor Lake HX chips (i5-13450HX: 16 threads; i7-13650HX: 20;
/// i7-14650HX: 24), which sit in gaming laptops next to a discrete GPU.
const UHD_RAPTOR_LAKE_HX: WindowsGpu = WindowsGpu {
    renderer: "ANGLE (Intel, Intel(R) UHD Graphics (0x0000A78B) Direct3D11 vs_5_0 ps_5_0, D3D11)",
    cores: &[(16, 1), (20, 3), (24, 1)],
    releases: RELEASES_SINCE_2022,
    displays: GAMING_DISPLAYS,
};

/// In the order of the browser's own table; the seed picks `seed % 13`.
const WINDOWS_GPUS: [&WindowsGpu; 13] = [
    &IRIS_XE_TIGER_LAKE,
    &IRIS_XE_ALDER_LAKE,
    &RTX_3060_LAPTOP,
    &IRIS_XE_RAPTOR_LAKE,
    &IRIS_XE_RAPTOR_LAKE,
    &RADEON_CEZANNE,
    &UHD_COMET_LAKE,
    &IRIS_XE_ALDER_LAKE,
    &ARC_METEOR_LAKE,
    &IRIS_XE_TIGER_LAKE,
    &UHD_620_WHISKEY_LAKE,
    &RTX_4060_LAPTOP,
    &UHD_RAPTOR_LAKE_HX,
];

fn windows_gpu(seed: u32) -> &'static WindowsGpu {
    WINDOWS_GPUS[seed as usize % WINDOWS_GPUS.len()]
}

// ---------------------------------------------------------------------------------------
// macOS
// ---------------------------------------------------------------------------------------

/// A macOS release, reported in full by `Sec-CH-UA-Platform-Version` (`15.6.1`).
type MacOsVersion = (u16, u16, u16);

/// Releases in use, newest majors weighted highest. Apple jumped from 15 to 26.
const MACOS_RELEASES: Weighted<MacOsVersion> = &[
    ((14, 6, 1), 1),
    ((14, 7, 1), 1),
    ((14, 7, 6), 1),
    ((14, 8, 1), 2),
    ((15, 2, 0), 1),
    ((15, 3, 1), 1),
    ((15, 5, 0), 2),
    ((15, 6, 1), 3),
    ((15, 7, 1), 3),
    ((15, 7, 2), 3),
    ((26, 0, 1), 3),
    ((26, 1, 0), 5),
    ((26, 2, 0), 7),
    ((27, 1, 0), 5),
    ((27, 2, 0), 6),
    ((27, 2, 1), 8),
];

/// Height of the Dock in CSS pixels. It is a user setting; `0` is a Dock that hides itself.
const MACOS_DOCK_HEIGHTS: Weighted<u32> = &[
    (0, 3),
    (53, 2),
    (57, 3),
    (62, 3),
    (66, 3),
    (70, 3),
    (74, 2),
    (79, 2),
    (87, 1),
];

// Built-in displays list the default resolution first, then the scaled ones System
// Settings offers.
const MACBOOK_AIR_13: Weighted<Display> = &[
    (display(1470, 956, 2.0), 6),
    (display(1710, 1112, 2.0), 1),
    (display(1280, 832, 2.0), 1),
];
const MACBOOK_AIR_15: Weighted<Display> = &[(display(1710, 1112, 2.0), 1)];
const MACBOOK_PRO_13: Weighted<Display> = &[
    (display(1440, 900, 2.0), 5),
    (display(1680, 1050, 2.0), 2),
    (display(1280, 800, 2.0), 1),
];
const MACBOOK_PRO_14: Weighted<Display> = &[
    (display(1512, 982, 2.0), 6),
    (display(1800, 1169, 2.0), 2),
    (display(1352, 878, 2.0), 1),
];
const IMAC_24: Weighted<Display> = &[(display(2240, 1260, 2.0), 5), (display(2560, 1440, 2.0), 1)];
/// What a Mac mini is plugged into.
const DESK_MONITORS: Weighted<Display> = &[
    (display(1920, 1080, 1.0), 3),
    (display(2560, 1440, 1.0), 3),
    (display(1920, 1080, 2.0), 3), // 3840x2160
    (display(2560, 1440, 2.0), 3), // 5120x2880, or 3840x2160 scaled
    (display(3440, 1440, 1.0), 1),
];

/// A Mac that was sold with one of the two chips the browser can report.
struct MacModel {
    cores: u8,
    /// `navigator.deviceMemory` values its memory options produce (24 GB reports as 16).
    memory_gb: &'static [u8],
    /// The release it shipped with; it cannot run anything older.
    first_os: MacOsVersion,
    displays: Weighted<Display>,
    weight: u32,
}

struct AppleChip {
    renderer: &'static str,
    models: &'static [MacModel],
}

/// The plain M4: ten cores (eight in the entry iMac), 16 GB at the least.
const APPLE_M4: AppleChip = AppleChip {
    renderer: "ANGLE (Apple, ANGLE Metal Renderer: Apple M4, Unspecified Version)",
    models: &[
        // MacBook Air 13" (2025)
        MacModel {
            cores: 10,
            memory_gb: &[16, 32],
            first_os: (15, 4, 0),
            displays: MACBOOK_AIR_13,
            weight: 5,
        },
        // MacBook Air 15" (2025)
        MacModel {
            cores: 10,
            memory_gb: &[16, 32],
            first_os: (15, 4, 0),
            displays: MACBOOK_AIR_15,
            weight: 2,
        },
        // MacBook Pro 14" (2024)
        MacModel {
            cores: 10,
            memory_gb: &[16, 32],
            first_os: (15, 1, 0),
            displays: MACBOOK_PRO_14,
            weight: 4,
        },
        // iMac 24" (2024), 10-core
        MacModel {
            cores: 10,
            memory_gb: &[16, 32],
            first_os: (15, 1, 0),
            displays: IMAC_24,
            weight: 2,
        },
        // iMac 24" (2024), 8-core entry model
        MacModel {
            cores: 8,
            memory_gb: &[16],
            first_os: (15, 1, 0),
            displays: IMAC_24,
            weight: 1,
        },
        // Mac mini (2024)
        MacModel {
            cores: 10,
            memory_gb: &[16, 32],
            first_os: (15, 1, 0),
            displays: DESK_MONITORS,
            weight: 2,
        },
    ],
};

/// The plain M2: eight cores, 8 to 24 GB.
const APPLE_M2: AppleChip = AppleChip {
    renderer: "ANGLE (Apple, ANGLE Metal Renderer: Apple M2, Unspecified Version)",
    models: &[
        // MacBook Air 13" (2022)
        MacModel {
            cores: 8,
            memory_gb: &[8, 16],
            first_os: (12, 4, 0),
            displays: MACBOOK_AIR_13,
            weight: 6,
        },
        // MacBook Air 15" (2023)
        MacModel {
            cores: 8,
            memory_gb: &[8, 16],
            first_os: (13, 4, 0),
            displays: MACBOOK_AIR_15,
            weight: 2,
        },
        // MacBook Pro 13" (2022)
        MacModel {
            cores: 8,
            memory_gb: &[8, 16],
            first_os: (12, 4, 0),
            displays: MACBOOK_PRO_13,
            weight: 2,
        },
        // Mac mini (2023)
        MacModel {
            cores: 8,
            memory_gb: &[8, 16],
            first_os: (13, 2, 0),
            displays: DESK_MONITORS,
            weight: 2,
        },
    ],
};

/// In the order of the browser's own table; the seed picks `seed % 2`.
const APPLE_CHIPS: [&AppleChip; 2] = [&APPLE_M4, &APPLE_M2];

fn apple_chip(seed: u32) -> &'static AppleChip {
    APPLE_CHIPS[seed as usize % APPLE_CHIPS.len()]
}

/// The Macs with the seed's chip that also come with the seed's amount of memory.
fn mac_models(seed: u32) -> Vec<&'static MacModel> {
    let memory = expected_device_memory_gb(seed);
    apple_chip(seed)
        .models
        .iter()
        .filter(|model| model.memory_gb.contains(&memory))
        .collect()
}

// ---------------------------------------------------------------------------------------
// Linux
// ---------------------------------------------------------------------------------------

// The browser does not replace the GPU on Linux, so nothing ties these to the seed.

const LINUX_CORES: Weighted<u8> = &[(4, 2), (8, 5), (12, 3), (16, 4), (20, 1), (24, 2), (32, 1)];

/// Kernels of the long-lived desktop distributions (Ubuntu and its relatives, Debian).
const LINUX_KERNELS: Weighted<&str> = &[
    ("5.15.0", 2),
    ("6.1.0", 1),
    ("6.5.0", 1),
    ("6.8.0", 5),
    ("6.11.0", 2),
    ("6.14.0", 3),
    ("6.17.0", 2),
];

const LINUX_DISPLAYS: Weighted<Display> = &[
    (display(1920, 1080, 1.0), 8),
    (display(2560, 1440, 1.0), 4),
    (display(1920, 1200, 1.0), 1),
    (display(1366, 768, 1.0), 1),
    (display(2560, 1080, 1.0), 1),
    (display(3440, 1440, 1.0), 1),
    (display(3840, 2160, 1.0), 1),
    (display(1920, 1080, 2.0), 1), // 3840x2160 at 200%
];

/// Height of the GNOME top bar in CSS pixels.
const LINUX_TOP_BAR: u32 = 32;

// ---------------------------------------------------------------------------------------
// Selection
// ---------------------------------------------------------------------------------------

/// Picks the device a profile with this seed claims to be. The same seed, platform and
/// display limit always give the same device.
pub(crate) fn pick_device(
    platform: Platform,
    seed: u32,
    rng: &mut SplitMix64,
    max_display_pixels: Option<u64>,
) -> Device {
    match platform {
        Platform::Windows => {
            let gpu = windows_gpu(seed);
            let cores = *rng.weighted(gpu.cores);
            let release = rng.weighted(gpu.releases);
            let display = pick_display(rng, gpu.displays, max_display_pixels);
            Device {
                platform_version: release.platform_version.to_string(),
                display,
                reserved_height: release.taskbar,
                cores,
            }
        }
        Platform::MacOs => {
            let mut models = mac_models(seed);
            if models.is_empty() {
                // No Mac has this chip with this much memory (see `seed_fits_a_real_device`);
                // the rest of the device is still made to fit the chip.
                models = apple_chip(seed).models.iter().collect();
            }
            if let Some(limit) = max_display_pixels {
                // A Mac whose displays are all larger is not offered: an iMac has no small
                // display to fall back to. If that leaves none, the limit cannot be met.
                let fits = |model: &&MacModel| smallest(model.displays).physical_pixels() <= limit;
                if models.iter().any(fits) {
                    models.retain(fits);
                }
            }
            let models: Vec<_> = models
                .into_iter()
                .map(|model| (model, model.weight))
                .collect();
            let model = *rng.weighted(&models);
            let display = pick_display(rng, model.displays, max_display_pixels);
            let releases: Vec<_> = MACOS_RELEASES
                .iter()
                .filter(|(version, _)| *version >= model.first_os)
                .copied()
                .collect();
            let (major, minor, patch) = *rng.weighted(&releases);
            let dock = *rng.weighted(MACOS_DOCK_HEIGHTS);
            Device {
                platform_version: format!("{major}.{minor}.{patch}"),
                display,
                reserved_height: macos_menu_bar_height(display.width, display.height) + dock,
                cores: model.cores,
            }
        }
        Platform::Linux => {
            let cores = *rng.weighted(LINUX_CORES);
            let kernel = *rng.weighted(LINUX_KERNELS);
            let display = pick_display(rng, LINUX_DISPLAYS, max_display_pixels);
            Device {
                platform_version: kernel.to_string(),
                display,
                reserved_height: LINUX_TOP_BAR,
                cores,
            }
        }
    }
}

/// The `UNMASKED_RENDERER_WEBGL` string `fingerprint-chromium` 148 reports for a seed
/// (`011-gpu-info.patch`), or `None` on Linux, where it reports the host's GPU.
pub fn expected_webgl_renderer(seed: u32, platform: Platform) -> Option<&'static str> {
    match platform {
        Platform::Windows => Some(windows_gpu(seed).renderer),
        Platform::MacOs => Some(apple_chip(seed).renderer),
        Platform::Linux => None,
    }
}

/// The logical core counts machines with the seed's GPU have, lowest first, or `None` on
/// Linux, where the GPU does not follow from the seed.
pub fn plausible_hardware_concurrency(seed: u32, platform: Platform) -> Option<Vec<u8>> {
    let mut cores: Vec<u8> = match platform {
        Platform::Windows => windows_gpu(seed).cores.iter().map(|(n, _)| *n).collect(),
        Platform::MacOs => apple_chip(seed).models.iter().map(|m| m.cores).collect(),
        Platform::Linux => return None,
    };
    cores.sort_unstable();
    cores.dedup();
    Some(cores)
}

/// Whether some real machine has both the GPU and the amount of memory the browser will
/// report for this seed. Both follow from the seed alone, and on macOS a third of all seeds
/// pair them impossibly: an M4 with 8 GB, or an M2 with 32 GB.
pub fn seed_fits_a_real_device(seed: u32, platform: Platform) -> bool {
    match platform {
        Platform::MacOs => !mac_models(seed).is_empty(),
        Platform::Windows | Platform::Linux => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all_displays() -> Vec<(&'static str, Display)> {
        let mut out = Vec::new();
        for (name, pool) in [
            ("windows", OFFICE_DISPLAYS),
            ("windows", ULTRABOOK_DISPLAYS),
            ("windows", PREMIUM_DISPLAYS),
            ("windows", GAMING_DISPLAYS),
            ("macos", MACBOOK_AIR_13),
            ("macos", MACBOOK_AIR_15),
            ("macos", MACBOOK_PRO_13),
            ("macos", MACBOOK_PRO_14),
            ("macos", IMAC_24),
            ("macos", DESK_MONITORS),
            ("linux", LINUX_DISPLAYS),
        ] {
            out.extend(pool.iter().map(|(display, _)| (name, *display)));
        }
        out
    }

    #[test]
    fn every_display_maps_onto_a_whole_number_of_physical_pixels() {
        for (platform, d) in all_displays() {
            for css in [d.width, d.height] {
                let physical = css as f64 * d.scale;
                assert_eq!(physical, physical.round(), "{platform}: {d:?}");
            }
        }
    }

    #[test]
    fn windows_displays_are_standard_panels() {
        const PANELS: &[(u32, u32)] = &[
            (1366, 768),
            (1920, 1080),
            (1920, 1200),
            (2560, 1440),
            (2560, 1600),
            (2880, 1800),
            (3440, 1440),
            (3840, 2160),
        ];
        for (platform, d) in all_displays() {
            if platform != "windows" {
                continue;
            }
            let physical = (
                (d.width as f64 * d.scale) as u32,
                (d.height as f64 * d.scale) as u32,
            );
            assert!(PANELS.contains(&physical), "{d:?} is a {physical:?} panel");
        }
    }

    #[test]
    fn every_weighted_table_can_be_drawn_from() {
        fn usable<T>(name: &str, table: &[(T, u32)]) {
            assert!(!table.is_empty(), "{name} is empty");
            assert!(
                table.iter().all(|(_, weight)| *weight > 0),
                "{name} has a zero weight"
            );
        }
        for gpu in WINDOWS_GPUS {
            usable(gpu.renderer, gpu.cores);
            usable(gpu.renderer, gpu.releases);
            usable(gpu.renderer, gpu.displays);
        }
        for chip in APPLE_CHIPS {
            assert!(!chip.models.is_empty());
            for model in chip.models {
                assert!(model.weight > 0);
                usable(chip.renderer, model.displays);
                // Every Mac has a release it can run.
                assert!(
                    MACOS_RELEASES
                        .iter()
                        .any(|(version, _)| *version >= model.first_os),
                    "{}: nothing runs on a Mac that needs {:?}",
                    chip.renderer,
                    model.first_os
                );
            }
        }
        usable("macos releases", MACOS_RELEASES);
        usable("dock", MACOS_DOCK_HEIGHTS);
        usable("linux cores", LINUX_CORES);
        usable("linux kernels", LINUX_KERNELS);
        usable("linux displays", LINUX_DISPLAYS);
    }

    #[test]
    fn weighted_choice_follows_the_weights() {
        let table: &[(char, u32)] = &[('a', 1), ('b', 3), ('c', 0), ('d', 4)];
        let mut rng = SplitMix64::new(7);
        let mut seen = std::collections::BTreeMap::new();
        for _ in 0..8000 {
            *seen.entry(*rng.weighted(table)).or_insert(0u32) += 1;
        }
        assert!(!seen.contains_key(&'c'), "{seen:?}");
        for (item, expected) in [('a', 1000.0), ('b', 3000.0), ('d', 4000.0)] {
            let got = f64::from(seen[&item]);
            assert!(
                (got - expected).abs() < expected * 0.15,
                "{item}: {got} vs {expected}"
            );
        }
    }

    #[test]
    fn gpu_follows_the_browser_table() {
        // Spot checks against what fingerprint-chromium 148.0.7778.215 reported for these
        // seeds when asked.
        for (seed, platform, needle) in [
            (1, Platform::Windows, "Iris(R) Xe Graphics (0x000046A6)"),
            (2, Platform::Windows, "RTX 3060 Laptop GPU"),
            (8, Platform::Windows, "Arc(TM) Graphics (0x00007D55)"),
            (10, Platform::Windows, "UHD Graphics 620"),
            (11, Platform::Windows, "RTX 4060 Laptop GPU"),
            (13, Platform::Windows, "Iris(R) Xe Graphics (0x00009A49)"),
            (26, Platform::Windows, "Iris(R) Xe Graphics (0x00009A49)"),
            (1, Platform::MacOs, "Apple M2"),
            (2, Platform::MacOs, "Apple M4"),
        ] {
            let renderer = expected_webgl_renderer(seed, platform).unwrap();
            assert!(renderer.contains(needle), "seed {seed}: {renderer}");
        }
        assert_eq!(expected_webgl_renderer(1, Platform::Linux), None);
    }

    #[test]
    fn a_third_of_macos_seeds_fit_no_real_mac() {
        // seed % 2 picks the chip (0: M4, 1: M2), seed % 3 the memory (8, 16, 32 GB).
        let fits: Vec<bool> = (0..6)
            .map(|seed| seed_fits_a_real_device(seed + 600, Platform::MacOs))
            .collect();
        assert_eq!(fits, [false, true, true, true, true, false]);
        for seed in 1..=60 {
            assert!(seed_fits_a_real_device(seed, Platform::Windows));
            assert!(seed_fits_a_real_device(seed, Platform::Linux));
        }
    }

    #[test]
    fn devices_are_built_around_the_gpu_the_browser_reports() {
        for seed in 1..=3000u32 {
            let windows = pick_device(
                Platform::Windows,
                seed,
                &mut SplitMix64::new(seed.into()),
                None,
            );
            let allowed = plausible_hardware_concurrency(seed, Platform::Windows).unwrap();
            assert!(allowed.contains(&windows.cores), "seed {seed}: {windows:?}");
            // Chips that came out after Windows 10 stopped being sold do not run it.
            let gpu = expected_webgl_renderer(seed, Platform::Windows).unwrap();
            if gpu.contains("Arc(TM)") || gpu.contains("RTX 4060") {
                assert_ne!(windows.platform_version, "10.0.0", "seed {seed}");
            }
            let taskbar = if windows.platform_version == "10.0.0" {
                40
            } else {
                48
            };
            assert_eq!(windows.reserved_height, taskbar, "seed {seed}");

            let mac = pick_device(
                Platform::MacOs,
                seed,
                &mut SplitMix64::new(seed.into()),
                None,
            );
            let chip = expected_webgl_renderer(seed, Platform::MacOs).unwrap();
            if chip.contains("Apple M2") {
                assert_eq!(mac.cores, 8, "seed {seed}");
            } else {
                assert!([8, 10].contains(&mac.cores), "seed {seed}");
                // The M4 shipped with macOS 15.1.
                let version: Vec<u16> = mac
                    .platform_version
                    .split('.')
                    .map(|part| part.parse().unwrap())
                    .collect();
                assert!(
                    version >= vec![15, 1, 0],
                    "seed {seed}: {}",
                    mac.platform_version
                );
            }
            assert_eq!(mac.platform_version.split('.').count(), 3);
        }
    }

    #[test]
    fn an_eight_core_m4_is_only_ever_an_imac() {
        for seed in (2..=4000u32).step_by(2) {
            let mac = pick_device(
                Platform::MacOs,
                seed,
                &mut SplitMix64::new(seed.into()),
                None,
            );
            if mac.cores == 8 {
                assert!(
                    IMAC_24.iter().any(|(display, _)| *display == mac.display),
                    "seed {seed}: {mac:?}"
                );
            }
        }
    }

    #[test]
    fn many_distinct_devices_come_out_of_each_platform() {
        for (platform, at_least) in [
            (Platform::Windows, 150),
            (Platform::MacOs, 300),
            (Platform::Linux, 150),
        ] {
            let mut seen = std::collections::BTreeSet::new();
            for seed in 1..=20_000u32 {
                let d = pick_device(platform, seed, &mut SplitMix64::new(seed.into()), None);
                seen.insert((
                    d.platform_version,
                    d.display.width,
                    d.display.height,
                    (d.display.scale * 100.0) as u32,
                    d.reserved_height,
                    d.cores,
                ));
            }
            assert!(
                seen.len() >= at_least,
                "{platform:?}: only {} devices",
                seen.len()
            );
        }
    }

    const PLATFORMS: [Platform; 3] = [Platform::Windows, Platform::MacOs, Platform::Linux];

    fn device(platform: Platform, seed: u32, limit: Option<u64>) -> Device {
        pick_device(platform, seed, &mut SplitMix64::new(seed.into()), limit)
    }

    #[test]
    fn a_display_limit_is_kept_by_every_seed() {
        for limit in [SMALLEST_DISPLAY_LIMIT, 2560 * 1440, 3840 * 2160] {
            for platform in PLATFORMS {
                for seed in 0..5_000u32 {
                    let display = device(platform, seed, Some(limit)).display;
                    assert!(
                        display.physical_pixels() <= limit,
                        "{platform:?} seed {seed}: {display:?} is over {limit}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_limit_that_leaves_nothing_out_changes_nothing() {
        for platform in PLATFORMS {
            for seed in 0..5_000u32 {
                assert_eq!(
                    device(platform, seed, Some(u64::MAX)),
                    device(platform, seed, None)
                );
            }
        }
    }

    #[test]
    fn a_display_limit_moves_only_the_display_on_windows_and_linux() {
        for platform in [Platform::Windows, Platform::Linux] {
            for seed in 0..5_000u32 {
                let free = device(platform, seed, None);
                let capped = device(platform, seed, Some(SMALLEST_DISPLAY_LIMIT));
                assert_eq!(capped.cores, free.cores, "{platform:?} seed {seed}");
                assert_eq!(capped.platform_version, free.platform_version);
            }
        }
    }

    #[test]
    fn a_display_limit_leaves_out_the_macs_that_cannot_meet_it() {
        let displays = |limit: u64| {
            let mut seen = std::collections::BTreeSet::new();
            for seed in 0..5_000u32 {
                let d = device(Platform::MacOs, seed, Some(limit)).display;
                seen.insert((d.width, d.height, (d.scale * 100.0) as u32));
            }
            seen
        };
        // Up to 3840x2160 there are still MacBooks, but no iMac: its panel is larger.
        let up_to_4k = displays(3840 * 2160);
        assert!(up_to_4k.contains(&(1470, 956, 200)));
        assert!(up_to_4k.contains(&(1920, 1080, 200)));
        assert!(!up_to_4k.contains(&(2240, 1260, 200)));
        assert!(!up_to_4k.contains(&(2560, 1440, 200)));
        // At the lowest limit only a Mac mini on a 1920x1080 monitor is left.
        let lowest: Vec<_> = displays(SMALLEST_DISPLAY_LIMIT).into_iter().collect();
        assert_eq!(lowest, [(1920, 1080, 100)]);
    }

    /// Only reached by callers that skip `GenerateOptions::validate`.
    #[test]
    fn a_limit_no_display_meets_gives_the_smallest_one_the_device_has() {
        for platform in [Platform::Windows, Platform::Linux] {
            for seed in 0..500u32 {
                let pixels = device(platform, seed, Some(1)).display.physical_pixels();
                assert!(pixels <= SMALLEST_DISPLAY_LIMIT, "{platform:?} seed {seed}");
            }
        }
        // A Mac is still one of those the seed allows, on the smallest display it has.
        for seed in 0..500u32 {
            let mac = device(Platform::MacOs, seed, Some(1));
            let offered = apple_chip(seed)
                .models
                .iter()
                .any(|model| model.cores == mac.cores && smallest(model.displays) == mac.display);
            assert!(offered, "seed {seed}: {mac:?}");
        }
    }

    #[test]
    fn physical_pixels_are_those_of_the_panel() {
        assert_eq!(display(1536, 864, 1.25).physical_pixels(), 1920 * 1080);
        assert_eq!(display(1470, 956, 2.0).physical_pixels(), 2940 * 1912);
        assert_eq!(display(2560, 1440, 1.5).physical_pixels(), 3840 * 2160);
    }
}
