//! Timing and interpolation for presentation-only transitions. The host drives
//! frames; callers own their visual endpoints and commit logical state.

use std::time::{Duration, Instant};

#[derive(Clone, Copy)]
pub(crate) enum Easing {
    OutCubic,
    OutQuart,
    InOut,
    CubicBezier([f64; 4]),
}

impl Easing {
    fn sample(self, t: f64) -> f64 {
        match self {
            Self::OutCubic => 1.0 - (1.0 - t).powi(3),
            Self::OutQuart => 1.0 - (1.0 - t).powi(4),
            Self::InOut => t * t * (3.0 - 2.0 * t),
            Self::CubicBezier([x1, y1, x2, y2]) => {
                if t <= 0.0 || t >= 1.0 {
                    return t;
                }
                let bezier = |u: f64, a, b| {
                    let v = 1.0 - u;
                    3.0 * v * u * (v * a + u * b) + u * u * u
                };
                let (mut lo, mut hi) = (0.0, 1.0);
                for _ in 0..18 {
                    let u = (lo + hi) * 0.5;
                    if bezier(u, x1, x2) < t {
                        lo = u
                    } else {
                        hi = u
                    }
                }
                bezier((lo + hi) * 0.5, y1, y2)
            }
        }
    }
}

/// A finite transition sampled from a monotonic clock.
pub(crate) struct Timeline {
    start: Instant,
    end: Instant,
    easing: Easing,
}

impl Timeline {
    pub(crate) fn new(start: Instant, duration: Duration) -> Option<Self> {
        Self::with_easing(start, duration, Easing::OutCubic)
    }

    pub(crate) fn with_easing(start: Instant, duration: Duration, easing: Easing) -> Option<Self> {
        if duration.is_zero() {
            return None;
        }
        Some(Self {
            start,
            end: start.checked_add(duration)?,
            easing,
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
        self.easing.sample(linear)
    }

    /// Wake at the next refresh or at completion, whichever comes first.
    pub(crate) fn next_frame(&self, now: Instant, interval: Duration) -> Option<Instant> {
        (!self.finished(now)).then(|| now + interval.min(self.end - now))
    }
}

/// Independent visual presence: the owner builds on show and may release
/// its content once the exit finishes. Retargeting starts at the current value.
pub(crate) struct Presence {
    shown: bool,
    from: f64,
    timeline: Option<Timeline>,
}

impl Default for Presence {
    fn default() -> Self {
        Self {
            shown: false,
            from: 0.0,
            timeline: None,
        }
    }
}

impl Presence {
    pub(crate) fn set(&mut self, shown: bool, now: Instant, duration: Duration, easing: Easing) {
        if self.shown == shown {
            return;
        }
        self.from = self.sample(now);
        self.shown = shown;
        let distance = (f64::from(u8::from(shown)) - self.from).abs();
        self.timeline = Timeline::with_easing(now, duration.mul_f64(distance), easing);
    }

    pub(crate) fn sample(&self, now: Instant) -> f64 {
        let to = f64::from(u8::from(self.shown));
        self.timeline.as_ref().map_or(to, |timeline| {
            Tween::new([self.from], [to]).sample(timeline.progress(now))[0]
        })
    }

    pub(crate) fn next_frame(&self, now: Instant, interval: Duration) -> Option<Instant> {
        self.timeline.as_ref()?.next_frame(now, interval)
    }

    pub(crate) const fn shown(&self) -> bool {
        self.shown
    }

    pub(crate) fn finish(&mut self) {
        self.timeline = None;
    }
}

/// A cheap, layout-independent translation and opacity for one shell component.
#[derive(Clone, Copy)]
pub(crate) struct Presentation {
    pub translation: [f32; 2],
    pub opacity: f32,
}

/// Scale a rectangle around its center in continuous edge coordinates.
pub(crate) fn scale_edges([left, top, right, bottom]: [f64; 4], scale: f64) -> [f64; 4] {
    let dx = (right - left) * (1.0 - scale) * 0.5;
    let dy = (bottom - top) * (1.0 - scale) * 0.5;
    [left + dx, top + dy, right - dx, bottom - dy]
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

    #[test]
    fn presence_reverses_from_its_current_sample_and_settles_immediately() {
        let now = Instant::now();
        let duration = Duration::from_millis(180);
        let mut presence = Presence::default();
        presence.set(true, now, duration, Easing::OutQuart);
        let mid = now + duration / 3;
        let visible = presence.sample(mid);
        assert!(visible > 0.0 && visible < 1.0);
        presence.set(false, mid, duration, Easing::OutQuart);
        assert_eq!(presence.sample(mid), visible);
        assert!(presence.next_frame(mid, Duration::from_millis(8)).is_some());
        presence.finish();
        assert_eq!(presence.sample(mid), 0.0);
        assert!(presence.next_frame(mid, Duration::from_millis(8)).is_none());
    }
}
