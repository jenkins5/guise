//! Timing and paths for mouse and keyboard input, so that it does not arrive with the
//! regularity only a program has.
//!
//! A page sees every pointer position and the time of every key. A hand does not move at
//! constant speed, does not land on fractions of a pixel, and holds no two keys for
//! exactly as long; what is sent here varies the way a hand does.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Time between two pointer positions. A browser hands a page one mouse move per frame,
/// and most displays show 60 frames a second.
const FRAME: Duration = Duration::from_micros(16_667);

/// A small generator of random numbers (SplitMix64). Nothing secret depends on it.
pub(crate) struct Rng(u64);

impl Rng {
    /// Seeded differently on every call.
    pub(crate) fn new() -> Self {
        static CALLS: AtomicU64 = AtomicU64::new(0);
        let clock = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|since| since.as_nanos() as u64)
            .unwrap_or_default();
        let call = CALLS.fetch_add(1, Ordering::Relaxed);
        Self::seeded(clock ^ call.wrapping_mul(0x9E37_79B9_7F4A_7C15))
    }

    pub(crate) fn seeded(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Evenly spread over `0.0..1.0`.
    fn unit(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }

    /// Evenly spread over `low..high`.
    pub(crate) fn between(&mut self, low: f64, high: f64) -> f64 {
        low + (high - low) * self.unit()
    }

    /// Bell-shaped around 0 with a spread of 1; never beyond about 3.5 either way.
    fn bell(&mut self) -> f64 {
        // The sum of twelve even draws has a variance of exactly one.
        (0..12).map(|_| self.unit()).sum::<f64>() - 6.0
    }

    /// A factor around 1 that is as likely to halve as to double: most draws are near 1,
    /// a few well above. `spread` is how far a typical draw strays (0.3 is some 30%).
    fn factor(&mut self, spread: f64) -> f64 {
        (self.bell() * spread).exp()
    }

    /// A duration evenly spread between two numbers of milliseconds.
    pub(crate) fn millis(&mut self, low: f64, high: f64) -> Duration {
        Duration::from_secs_f64(self.between(low, high) / 1000.0)
    }
}

/// One pointer position and how long to wait before sending it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct PointerStep {
    pub wait: Duration,
    pub x: f64,
    pub y: f64,
}

/// Puts a coordinate where a pointer can be: on a pixel of the display. `grid` is the
/// number of display pixels per CSS pixel the operating system positions the pointer by.
pub(crate) fn snap(value: f64, grid: f64) -> f64 {
    if grid > 0.0 {
        (value * grid).round() / grid
    } else {
        value.round()
    }
}

/// How far along its way a hand is after the fraction `time` of the movement: it sets off
/// slowly, is fastest about half-way and slows down into the target (the minimum-jerk
/// profile of a reaching movement).
fn progress(time: f64) -> f64 {
    let t = time.clamp(0.0, 1.0);
    t * t * t * (10.0 - 15.0 * t + 6.0 * t * t)
}

/// How long a hand takes to move the pointer over `distance` CSS pixels: longer for a
/// longer way, but far from in proportion (Fitts's law).
fn travel_time(distance: f64, rng: &mut Rng) -> Duration {
    let millis = (140.0 + 95.0 * (distance / 40.0 + 1.0).log2()) * rng.factor(0.15);
    Duration::from_secs_f64(millis.clamp(90.0, 1600.0) / 1000.0)
}

/// The positions a pointer passes on its way from `from` to `to`, the last one being `to`
/// itself (on the pixel grid). Empty when the pointer is there already.
///
/// With `steps`, the path has about that many positions a frame apart; without, it takes
/// as long as a hand takes for the distance.
pub(crate) fn pointer_path(
    from: (f64, f64),
    to: (f64, f64),
    steps: Option<usize>,
    grid: f64,
    rng: &mut Rng,
) -> Vec<PointerStep> {
    let target = (snap(to.0, grid), snap(to.1, grid));
    let (dx, dy) = (target.0 - from.0, target.1 - from.1);
    let distance = dx.hypot(dy);
    if distance < 0.5 / grid.max(1.0) {
        return Vec::new();
    }

    let duration = match steps {
        Some(steps) => FRAME.mul_f64(steps.max(2) as f64),
        None => travel_time(distance, rng),
    };

    // A slightly bent path: the control point of the curve lies off the straight line, to
    // either side, by a few percent of the way.
    let bend = (rng.bell() * 0.06).clamp(-0.18, 0.18);
    let along = rng.between(0.4, 0.6);
    let control = (
        from.0 + dx * along - dy * bend,
        from.1 + dy * along + dx * bend,
    );
    // A hand is quicker to speed up than to slow down again.
    let skew = rng.between(0.82, 1.0);
    // An unsteady hand: a slow drift of up to a pixel or so, none at either end.
    let tremor = rng.between(0.3, 1.1).min(distance / 20.0);
    let (mut drift_x, mut drift_y) = (0.0, 0.0);

    let mut path: Vec<PointerStep> = Vec::new();
    let mut last = from;
    let mut elapsed = Duration::ZERO;
    let mut pending = Duration::ZERO;
    while elapsed < duration {
        // Frames are not perfectly regular, and now and then one is missed.
        let mut wait = FRAME.mul_f64(rng.between(0.9, 1.1));
        if rng.unit() < 0.03 {
            wait += FRAME;
        }
        elapsed += wait;
        pending += wait;

        let time = (elapsed.as_secs_f64() / duration.as_secs_f64()).min(1.0);
        let s = progress(time.powf(skew));
        let inv = 1.0 - s;
        drift_x = drift_x * 0.8 + rng.bell() * 0.35;
        drift_y = drift_y * 0.8 + rng.bell() * 0.35;
        let fade = (std::f64::consts::PI * s).sin() * tremor;
        let point = if time >= 1.0 {
            target
        } else {
            (
                snap(
                    inv * inv * from.0
                        + 2.0 * inv * s * control.0
                        + s * s * target.0
                        + drift_x * fade,
                    grid,
                ),
                snap(
                    inv * inv * from.1
                        + 2.0 * inv * s * control.1
                        + s * s * target.1
                        + drift_y * fade,
                    grid,
                ),
            )
        };
        // A pointer that has not moved to another pixel reports nothing.
        if point == last {
            continue;
        }
        path.push(PointerStep {
            wait: pending,
            x: point.0,
            y: point.1,
        });
        pending = Duration::ZERO;
        last = point;
    }
    if last != target {
        path.push(PointerStep {
            wait: pending.max(FRAME),
            x: target.0,
            y: target.1,
        });
    }
    path
}

/// Where the pointer is taken to be before it was ever moved: somewhere between the top
/// left corner and the place it is asked to go, which is always inside the page.
pub(crate) fn resting_place(target: (f64, f64), grid: f64, rng: &mut Rng) -> (f64, f64) {
    (
        snap(target.0 * rng.between(0.15, 0.85), grid),
        snap(target.1 * rng.between(0.15, 0.85), grid),
    )
}

/// The pause between arriving at a target and pressing the button.
pub(crate) fn settle_time(rng: &mut Rng) -> Duration {
    rng.millis(50.0, 160.0)
}

/// How long a mouse button stays down in a click.
pub(crate) fn click_hold(rng: &mut Rng) -> Duration {
    rng.millis(55.0, 125.0)
}

/// The pause between the two clicks of a double click.
pub(crate) fn double_click_gap(rng: &mut Rng) -> Duration {
    rng.millis(60.0, 130.0)
}

/// The rhythm of typing at a given pace.
pub(crate) struct Typing {
    /// The average pause between releasing one key and pressing the next.
    pace: Duration,
}

impl Typing {
    pub(crate) fn at(pace: Duration) -> Self {
        Self { pace }
    }

    /// How long a key stays down: the faster the typing, the shorter.
    pub(crate) fn hold(&self, rng: &mut Rng) -> Duration {
        let typical = (self.pace.as_secs_f64() * 1000.0 * 1.3).clamp(12.0, 95.0);
        Duration::from_secs_f64(typical * rng.between(0.7, 1.35) / 1000.0)
    }

    /// The pause after typing `typed` before the next key: never twice the same, and
    /// longer after a word or a sentence than within a word.
    pub(crate) fn pause_after(&self, typed: char, rng: &mut Rng) -> Duration {
        let mut factor = rng.factor(0.35).clamp(0.45, 2.6);
        if typed.is_whitespace() || typed.is_ascii_punctuation() {
            factor *= rng.between(1.0, 1.6);
        }
        self.pace.mul_f64(factor)
    }

    /// How long Shift is down before the key it is held for.
    pub(crate) fn shift_lead(&self, rng: &mut Rng) -> Duration {
        let scale = (self.pace.as_secs_f64() / 0.055).clamp(0.3, 1.0);
        rng.millis(30.0 * scale, 75.0 * scale)
    }
}

/// How long a key pressed on its own (Enter, Tab, an arrow) stays down.
pub(crate) fn key_hold(rng: &mut Rng) -> Duration {
    rng.millis(45.0, 105.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn total(path: &[PointerStep]) -> Duration {
        path.iter().map(|step| step.wait).sum()
    }

    fn mean(values: &[f64]) -> f64 {
        values.iter().sum::<f64>() / values.len() as f64
    }

    /// Distance covered per millisecond between consecutive positions.
    fn speeds(from: (f64, f64), path: &[PointerStep]) -> Vec<f64> {
        let mut last = from;
        path.iter()
            .map(|step| {
                let moved = (step.x - last.0).hypot(step.y - last.1);
                last = (step.x, step.y);
                moved / (step.wait.as_secs_f64() * 1000.0)
            })
            .collect()
    }

    #[test]
    fn a_path_ends_on_the_target_whatever_it_passes() {
        for seed in 0..200 {
            let mut rng = Rng::seeded(seed);
            let path = pointer_path((100.0, 500.0), (900.4, 200.3), None, 1.0, &mut rng);
            let end = path.last().expect("a path");
            assert_eq!((end.x, end.y), (900.0, 200.0), "seed {seed}");
        }
    }

    #[test]
    fn a_pointer_only_stops_on_pixels_of_the_display() {
        for (grid, seed) in [(1.0, 1), (1.25, 2), (1.5, 3), (2.0, 4)] {
            let mut rng = Rng::seeded(seed);
            let path = pointer_path((13.0, 7.0), (640.3, 411.7), None, grid, &mut rng);
            for step in &path {
                for value in [step.x, step.y] {
                    let pixels = value * grid;
                    assert!(
                        (pixels - pixels.round()).abs() < 1e-9,
                        "{value} is between pixels at {grid}"
                    );
                }
            }
        }
        // At 125% a CSS pixel is a pixel and a quarter, so positions are steps of 0.8.
        assert_eq!(snap(100.3, 1.25), 100.0);
        assert_eq!(snap(100.5, 1.25), 100.8);
        assert_eq!(snap(100.5, 1.0), 101.0);
    }

    #[test]
    fn the_pointer_sets_off_slowly_and_slows_into_the_target() {
        let (mut start, mut middle, mut end) = (Vec::new(), Vec::new(), Vec::new());
        for seed in 0..100 {
            let mut rng = Rng::seeded(seed);
            let from = (100.0, 500.0);
            let speed = speeds(
                from,
                &pointer_path(from, (900.0, 200.0), None, 1.0, &mut rng),
            );
            let fifth = (speed.len() / 5).max(1);
            start.push(mean(&speed[..fifth]));
            end.push(mean(&speed[speed.len() - fifth..]));
            let mid = speed.len() / 2;
            middle.push(mean(&speed[mid - fifth / 2..mid - fifth / 2 + fifth]));
        }
        let (start, middle, end) = (mean(&start), mean(&middle), mean(&end));
        assert!(middle > 3.0 * start, "start {start}, middle {middle}");
        assert!(middle > 3.0 * end, "middle {middle}, end {end}");
    }

    #[test]
    fn a_longer_way_takes_longer_but_not_in_proportion() {
        let time = |distance: f64| {
            let all: Vec<f64> = (0..200)
                .map(|seed| {
                    let mut rng = Rng::seeded(seed);
                    let path = pointer_path((0.0, 0.0), (distance, 0.0), None, 1.0, &mut rng);
                    total(&path).as_secs_f64() * 1000.0
                })
                .collect();
            mean(&all)
        };
        let (near, far) = (time(40.0), time(1200.0));
        assert!((150.0..400.0).contains(&near), "{near} ms for 40 px");
        assert!((450.0..900.0).contains(&far), "{far} ms for 1200 px");
        assert!(far < 4.0 * near);
    }

    #[test]
    fn no_two_paths_are_the_same() {
        let path = |seed| {
            pointer_path(
                (100.0, 500.0),
                (900.0, 200.0),
                None,
                1.0,
                &mut Rng::seeded(seed),
            )
        };
        assert_eq!(path(7), path(7));
        assert_ne!(path(7), path(8));
        // Bent to either side of the straight line, not always the same one.
        let side = |seed| {
            let path = path(seed);
            let middle = path[path.len() / 2];
            // Above or below the line from (100, 500) to (900, 200).
            (middle.y - 500.0) * 800.0 - (middle.x - 100.0) * -300.0 > 0.0
        };
        let below = (0..200).filter(|&seed| side(seed)).count();
        assert!((40..160).contains(&below), "{below} of 200 on one side");
        // Positions come a frame apart, give or take, and not at a fixed interval.
        let waits: Vec<f64> = path(7)
            .iter()
            .map(|step| step.wait.as_secs_f64() * 1000.0)
            .collect();
        assert!(waits.iter().all(|wait| *wait > 14.0), "{waits:?}");
        let distinct: std::collections::BTreeSet<u64> =
            waits.iter().map(|wait| (wait * 100.0) as u64).collect();
        assert!(distinct.len() > waits.len() / 2);
    }

    #[test]
    fn a_given_number_of_steps_sets_how_long_the_way_takes() {
        let mut rng = Rng::seeded(3);
        let path = pointer_path((0.0, 0.0), (600.0, 300.0), Some(30), 1.0, &mut rng);
        assert!((25..=32).contains(&path.len()), "{} positions", path.len());
        // Thirty frames are 500 ms; the last pixel is reached a little before the end,
        // where the pointer hardly moves any more.
        let millis = total(&path).as_secs_f64() * 1000.0;
        assert!((430.0..540.0).contains(&millis), "{millis} ms");
    }

    #[test]
    fn a_pointer_that_is_there_already_does_not_move() {
        let mut rng = Rng::seeded(1);
        assert!(pointer_path((200.0, 40.0), (200.2, 39.9), None, 1.0, &mut rng).is_empty());
        // One pixel over is a single step, and it reports no position twice.
        let path = pointer_path((200.0, 40.0), (201.0, 40.0), None, 1.0, &mut rng);
        assert_eq!(path.len(), 1);
        for seed in 0..50 {
            let mut rng = Rng::seeded(seed);
            let mut last = (10.0, 10.0);
            for step in pointer_path(last, (60.0, 25.0), None, 1.0, &mut rng) {
                assert_ne!((step.x, step.y), last, "seed {seed}");
                last = (step.x, step.y);
            }
        }
    }

    #[test]
    fn the_resting_place_is_between_the_corner_and_the_target() {
        let mut rng = Rng::seeded(5);
        for _ in 0..100 {
            let (x, y) = resting_place((800.0, 300.0), 1.0, &mut rng);
            assert!((0.0..=800.0).contains(&x) && (0.0..=300.0).contains(&y));
        }
    }

    #[test]
    fn keys_are_held_and_spaced_unevenly_around_the_pace() {
        let typing = Typing::at(Duration::from_millis(55));
        let mut rng = Rng::seeded(11);
        let millis = |duration: Duration| duration.as_secs_f64() * 1000.0;
        let holds: Vec<f64> = (0..500).map(|_| millis(typing.hold(&mut rng))).collect();
        let pauses: Vec<f64> = (0..500)
            .map(|_| millis(typing.pause_after('a', &mut rng)))
            .collect();
        let after_words: Vec<f64> = (0..500)
            .map(|_| millis(typing.pause_after(' ', &mut rng)))
            .collect();

        assert!(holds.iter().all(|hold| (45.0..100.0).contains(hold)));
        assert!((48.0..70.0).contains(&mean(&pauses)), "{}", mean(&pauses));
        assert!(pauses.iter().all(|pause| (24.0..145.0).contains(pause)));
        assert!(mean(&after_words) > 1.15 * mean(&pauses));
        let spread = |values: &[f64]| {
            let low = values.iter().cloned().fold(f64::MAX, f64::min);
            let high = values.iter().cloned().fold(f64::MIN, f64::max);
            high / low
        };
        assert!(spread(&pauses) > 2.5 && spread(&holds) > 1.5);
    }

    #[test]
    fn fast_typing_holds_its_keys_briefly() {
        let fast = Typing::at(Duration::from_millis(10));
        let mut rng = Rng::seeded(2);
        for _ in 0..100 {
            assert!(fast.hold(&mut rng) < Duration::from_millis(20));
            assert!(fast.shift_lead(&mut rng) < Duration::from_millis(25));
            assert!(fast.pause_after('a', &mut rng) < Duration::from_millis(30));
        }
    }

    #[test]
    fn clicks_take_as_long_as_a_finger_does() {
        let mut rng = Rng::seeded(9);
        for _ in 0..200 {
            assert!((55..=125).contains(&(click_hold(&mut rng).as_millis() as u64)));
            assert!((60..=130).contains(&(double_click_gap(&mut rng).as_millis() as u64)));
            assert!((50..=160).contains(&(settle_time(&mut rng).as_millis() as u64)));
            assert!((45..=105).contains(&(key_hold(&mut rng).as_millis() as u64)));
        }
    }

    #[test]
    fn random_numbers_differ_from_call_to_call() {
        let (mut a, mut b) = (Rng::new(), Rng::new());
        assert_ne!(a.next_u64(), b.next_u64());
        let mut rng = Rng::seeded(1);
        let bells: Vec<f64> = (0..2000).map(|_| rng.bell()).collect();
        assert!(mean(&bells).abs() < 0.1);
        assert!(bells.iter().all(|value| value.abs() < 6.0));
    }
}
