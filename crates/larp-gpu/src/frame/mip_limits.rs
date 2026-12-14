//! Opt-in adaptive texture-mip request limits.
//!
//! The title owns the actual page budget. During consecutive slow frames we
//! let its eligibility check admit more requests per frame, but stop scaling
//! as soon as the card budget or host RAM is under pressure. The hook changes
//! only a stack-local copy of the exact request counters the checked game
//! build reads; it never mutates the title's job or retains its pointer.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use std::time::{Duration, Instant};

const NATIVE: u32 = 4;
/// Zero until the exact-build eligibility detour has actually been installed.
static QUARTERS: AtomicU32 = AtomicU32::new(0);
/// Updated once at frame origin, not once for every texture eligibility check.
static PRESSURE: AtomicBool = AtomicBool::new(false);
static SAMPLE: Mutex<Option<Sample>> = Mutex::new(None);

pub fn enable() {
    QUARTERS.store(NATIVE, Relaxed);
}

struct Sample {
    at: Instant,
    target: Duration,
    slow: bool,
}

fn under_pressure() -> bool {
    crate::cardmem::figures().is_some_and(|figures| figures.used >= figures.target())
        || !crate::host::host_ram_ok()
}

/// Called once at each title frame origin. Only the multiplier crosses to the
/// streaming hook; no title-owned pointer or mutable job memory is published.
pub(super) fn frame() {
    if QUARTERS.load(Relaxed) == 0 {
        return;
    }
    let target = super::clock_interval();
    let pressure = under_pressure();
    let quarters = {
        let mut previous = SAMPLE.lock().unwrap_or_else(|e| e.into_inner());
        sample(&mut previous, Instant::now(), target, pressure)
    };
    PRESSURE.store(pressure, Relaxed);
    QUARTERS.store(quarters, Relaxed);
}

fn sample(previous: &mut Option<Sample>, at: Instant, target: Duration, pressure: bool) -> u32 {
    let old = previous.take();
    let current = previous.insert(Sample {
        at,
        target,
        slow: false,
    });
    let Some(old) = old else { return NATIVE };
    let elapsed = at.saturating_duration_since(old.at);
    if pressure || target.is_zero() || target != old.target || elapsed >= Duration::from_millis(250)
    {
        return NATIVE;
    }
    // Nearest quarter absorbs pacing jitter and rounded periods (e.g.
    // 50,000 us at a 16,667 us interval is three frame periods).
    let period = target.as_nanos();
    let quarters = ((elapsed.as_nanos() * 4 + period / 2) / period).min(16) as u32;
    if quarters <= NATIVE {
        return NATIVE;
    }
    current.slow = true;
    if old.slow { quarters } else { NATIVE }
}

#[derive(Clone, Copy)]
pub struct Scale(u32);

pub fn scale() -> Option<Scale> {
    let quarters = QUARTERS.load(Relaxed);
    (quarters > NATIVE && !PRESSURE.load(Relaxed)).then_some(Scale(quarters))
}

impl Scale {
    /// Preserve the title's unsigned comparison while increasing only the
    /// request-count side. Large sentinel limits remain unchanged.
    pub fn count(self, count: u32) -> u32 {
        if count >= 1 << 16 {
            count
        } else {
            (4 * count + 3) / self.0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn series(target_us: u64, intervals_us: &[u64]) -> Vec<u32> {
        let target = Duration::from_micros(target_us);
        let mut at = Instant::now();
        let mut previous = None;
        assert_eq!(sample(&mut previous, at, target, false), NATIVE);
        intervals_us
            .iter()
            .map(|&us| {
                at += Duration::from_micros(us);
                sample(&mut previous, at, target, false)
            })
            .collect()
    }

    #[test]
    fn steady_caps_and_small_jitter_stay_native() {
        for us in [33_333, 25_000, 16_667] {
            assert_eq!(series(us, &[us, us, us + 500, us + 500, us - 500]), [4; 5]);
        }
        assert_eq!(series(0, &[50_000; 3]), [4; 3]);
    }

    #[test]
    fn two_slow_frames_then_track_the_rate_until_recovery_or_pause() {
        assert_eq!(
            series(
                16_667,
                &[50_000, 16_667, 50_000, 50_000, 62_500, 100_000, 16_667]
            ),
            [4, 4, 4, 12, 15, 16, 4]
        );
        assert_eq!(
            series(
                16_667,
                &[249_999, 249_999, 250_000, 50_000, 500_000, 50_000, 50_000]
            ),
            [4, 16, 4, 4, 4, 4, 12]
        );
        assert_eq!(series(25_000, &[50_000; 2]), [4, 8]);
        assert_eq!(series(33_333, &[50_000; 2]), [4, 6]);
    }

    #[test]
    fn pressure_disables_scaling_and_breaks_the_slow_streak() {
        let mut previous = None;
        let mut at = Instant::now();
        assert_eq!(sample(&mut previous, at, Duration::from_millis(25), false), 4);
        at += Duration::from_millis(50);
        assert_eq!(sample(&mut previous, at, Duration::from_millis(25), false), 4);
        at += Duration::from_millis(50);
        assert_eq!(sample(&mut previous, at, Duration::from_millis(25), false), 8);
        at += Duration::from_millis(50);
        assert_eq!(sample(&mut previous, at, Duration::from_millis(25), true), 4);
        at += Duration::from_millis(50);
        assert_eq!(sample(&mut previous, at, Duration::from_millis(25), false), 4);
        at += Duration::from_millis(50);
        assert_eq!(sample(&mut previous, at, Duration::from_millis(25), false), 8);
    }

    #[test]
    fn transformed_counts_match_scaled_limits_at_each_boundary() {
        for q in 4..=16 {
            for limit in [0u32, 1, 3, 127, 128, 512, 1536, 16_383, 1 << 16, 1 << 20, u32::MAX] {
                let expected = if limit >= 1 << 16 {
                    u64::from(limit)
                } else {
                    u64::from(limit) * u64::from(q) / 4
                };
                for n in [
                    0u32,
                    u32::try_from(expected.saturating_sub(1)).unwrap_or(u32::MAX),
                    u32::try_from(expected).unwrap_or(u32::MAX),
                    u32::try_from(expected.saturating_add(1)).unwrap_or(u32::MAX),
                    u32::MAX,
                ] {
                    assert_eq!(
                        Scale(q).count(n) >= limit,
                        u64::from(n) >= expected,
                        "{q} {limit} {n}"
                    );
                }
            }
        }
    }
}
