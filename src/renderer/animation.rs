//! Timing and interpolation for presentation-only transitions. The host drives
//! frames; callers own their visual endpoints and commit logical state.

use std::time::{Duration, Instant};

/// A monotonic, finite transition using cubic ease-out.
pub(crate) struct Timeline {
    start: Instant,
    end: Instant,
}

impl Timeline {
    pub(crate) fn new(start: Instant, duration: Duration) -> Option<Self> {
        if duration.is_zero() {
            return None;
        }
        Some(Self {
            start,
            end: start.checked_add(duration)?,
        })
    }

    pub(crate) fn finished(&self, now: Instant) -> bool {
        now >= self.end
    }

    pub(crate) fn progress(&self, now: Instant) -> f64 {
        if self.finished(now) {
            return 1.0;
        }
        let elapsed = now.saturating_duration_since(self.start);
        let linear = elapsed.as_secs_f64() / (self.end - self.start).as_secs_f64();
        1.0 - (1.0 - linear).powi(3)
    }

    /// Wake at the next refresh or at completion, whichever comes first.
    pub(crate) fn next_frame(&self, now: Instant, interval: Duration) -> Option<Instant> {
        (!self.finished(now)).then(|| now + interval.min(self.end - now))
    }
}

/// Fixed-size visual values sampled together from one timeline. The sample can
/// be used as the starting value of another tween when input retargets it.
pub(crate) struct Tween<const N: usize> {
    from: [f64; N],
    to: [f64; N],
}

impl<const N: usize> Tween<N> {
    pub(crate) const fn new(from: [f64; N], to: [f64; N]) -> Self {
        Self { from, to }
    }

    pub(crate) fn sample(&self, progress: f64) -> [f64; N] {
        if progress == 1.0 {
            return self.to;
        }
        std::array::from_fn(|i| (self.to[i] - self.from[i]).mul_add(progress, self.from[i]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeline_clamps_samples_and_wakes_for_completion() {
        let before = Instant::now();
        let start = before + Duration::from_millis(10);
        let end = start + Duration::from_millis(100);
        let interval = Duration::from_millis(16);
        assert!(Timeline::new(start, Duration::ZERO).is_none());

        let timeline = Timeline::new(start, end - start).unwrap();
        assert_eq!(timeline.progress(before), 0.0);
        assert_eq!(timeline.progress(start + (end - start) / 2), 0.875);
        assert_eq!(timeline.progress(end + interval), 1.0);
        assert_eq!(timeline.next_frame(start, interval), Some(start + interval));
        assert_eq!(timeline.next_frame(end - interval / 2, interval), Some(end));
        assert_eq!(timeline.next_frame(end, interval), None);
    }
}
