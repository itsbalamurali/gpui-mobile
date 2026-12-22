//! A platform's touch sample times as `Instant`s.
//!
//! GPUI's recognizer estimates a release velocity from the times a contact was
//! *sampled* (`gpui::TouchEvent::timestamp`), and reads a gap of 40 ms between
//! two samples as "the finger stopped". A touch that carries `None` is stamped
//! with the moment it was dispatched, so after a slow frame, when the platform
//! hands over the late moves of one finger together, the samples look
//! simultaneous (a runaway fling) or a lone sample trails a long gap (the fling
//! is lost). Android converts its `MotionEvent` times (`TouchPoint::sampled_at`
//! in `android/mod.rs`); iOS converts `UITouch.timestamp` here.
//!
//! Plain `std`, so it is unit-tested on the host (`cargo test --lib touch_time`).

use std::time::{Duration, Instant};

/// One reading of the platform's touch clock beside one reading of
/// [`Instant`], taken together once per input callback: every sample of the
/// callback is the same distance in the past of the same `now`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SampleClock {
    /// [`Instant::now`] when the platform clock was read.
    now: Instant,
    /// The platform's touch clock at that moment, in seconds (iOS:
    /// `CACurrentMediaTime()`, which is the clock of `UITouch.timestamp`).
    platform_now_s: f64,
}

impl SampleClock {
    pub(crate) fn new(now: Instant, platform_now_s: f64) -> Self {
        Self {
            now,
            platform_now_s,
        }
    }

    /// The `Instant` of a sample the platform stamped `sample_s` seconds on its
    /// own clock: now minus the sample's age. A sample stamped after the
    /// reading is as old as zero (a skewed clock cannot put it in the future).
    /// `None` when the time is not a number or lies before the first `Instant`;
    /// the event then carries no timestamp and is stamped on dispatch.
    pub(crate) fn sampled_at(&self, sample_s: f64) -> Option<Instant> {
        let age_s = self.platform_now_s - sample_s;
        if !age_s.is_finite() {
            return None;
        }
        let age = Duration::try_from_secs_f64(age_s.max(0.0)).ok()?;
        self.now.checked_sub(age)
    }
}

/// Whether a sample stamped `at` is later than the last one kept (`last`), and
/// if so it becomes the last. Samples of one touch are sent oldest first; a
/// repeat or an older one (UIKit's list of coalesced touches ends with the
/// touch itself, which the caller adds again) would be a zero or negative
/// interval in the velocity fit. A sample with no time cannot be compared and
/// is kept.
pub(crate) fn is_later(last: &mut Option<Instant>, at: Option<Instant>) -> bool {
    let Some(at) = at else {
        return true;
    };
    if last.is_some_and(|last| at <= last) {
        return false;
    }
    *last = Some(at);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sample_is_its_age_before_now() {
        let now = Instant::now();
        // All values are exact in binary: 100.0 - 99.75 = 0.25 s.
        let clock = SampleClock::new(now, 100.0);
        assert_eq!(
            clock.sampled_at(99.75),
            Some(now - Duration::from_millis(250))
        );
        assert_eq!(clock.sampled_at(100.0), Some(now));
    }

    #[test]
    fn samples_of_one_callback_keep_their_spacing() {
        let now = Instant::now();
        let clock = SampleClock::new(now, 5000.0);
        let earlier = clock.sampled_at(4999.875).unwrap();
        let later = clock.sampled_at(4999.9375).unwrap();
        assert_eq!(later.duration_since(earlier), Duration::from_micros(62_500));
    }

    #[test]
    fn a_sample_after_the_reading_is_now() {
        let now = Instant::now();
        let clock = SampleClock::new(now, 100.0);
        assert_eq!(clock.sampled_at(100.5), Some(now));
    }

    #[test]
    fn a_sample_that_is_not_a_time_has_none() {
        let clock = SampleClock::new(Instant::now(), 100.0);
        assert_eq!(clock.sampled_at(f64::NAN), None);
        assert_eq!(clock.sampled_at(f64::INFINITY), None);
        assert_eq!(clock.sampled_at(f64::NEG_INFINITY), None);
        // Older than any `Instant` can reach back.
        assert_eq!(clock.sampled_at(-1.0e30), None);
    }

    #[test]
    fn only_a_later_sample_is_kept() {
        let base = Instant::now();
        let at = |ms: u64| Some(base + Duration::from_millis(ms));
        let mut last = None;
        assert!(is_later(&mut last, at(10)));
        assert!(is_later(&mut last, at(18)));
        // The touch itself repeats the last coalesced sample.
        assert!(!is_later(&mut last, at(18)));
        assert!(!is_later(&mut last, at(12)));
        assert_eq!(last, at(18));
        assert!(is_later(&mut last, at(26)));
        assert_eq!(last, at(26));
    }

    #[test]
    fn a_sample_with_no_time_is_kept_and_does_not_move_the_last() {
        let base = Instant::now();
        let mut last = Some(base);
        assert!(is_later(&mut last, None));
        assert_eq!(last, Some(base));
    }
}
