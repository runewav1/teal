//! Scroll accumulation and kinetic (inertial) scrolling.
//!
//! Turns raw wheel and touchpad deltas into whole-line scroll steps and
//! continues a precise (touchpad) gesture with momentum after release.
//!
//! The momentum model is a port of xterm.js's touch inertia
//! (`Gesture._inertia` in `src/browser/scrollable/touch.ts`): the release
//! velocity is measured over the last four samples, and every animation frame
//! applies a constant friction of [`FRICTION`] px/ms² to the speed of each axis
//! independently until it reaches zero. A new scroll event cancels any glide in
//! progress, like a new `touchstart` does in xterm.js.
//!
//! # Divergence from xterm.js
//!
//! - **Release detection.** Browsers report `touchend`; winit has no gesture
//!   end on Windows (wheel events are always `TouchPhase::Moved`). A gesture is
//!   considered released once no precise event has arrived for
//!   [`RELEASE_GAP`]. The glide starts at the inferred release, so the first
//!   tick does not jump ahead by the quiet period.
//! - **Frame independence.** Integrate constant friction over each tick
//!   instead of applying the end-of-frame speed to the whole interval.
//! - **Precise versus discrete input.** Only precise deltas (pixel deltas, or
//!   fractional line deltas from a precision touchpad) feed momentum. Discrete
//!   wheel notches scroll [`DISCRETE_LINES`] lines each with no momentum,
//!   matching Ghostty's default `mouse-scroll-multiplier = discrete:3`.
//! - **Platform momentum.** macOS already delivers system momentum events, so
//!   the host disables inertia there to avoid doubling it. Windows viewport
//!   wheel messages use [`Scroller::native_wheel`] for the same reason.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Constant friction applied to the glide speed, in px/ms².
///
/// This is xterm.js `Gesture._scrollFriction`.
pub const FRICTION: f64 = -0.005;

/// Quiet period after the last precise delta that counts as the fingers
/// lifting off the touchpad.
pub const RELEASE_GAP: Duration = Duration::from_millis(32);

/// Interval between inertia frames. The integration uses the real elapsed
/// time, so this only sets the cadence.
pub const FRAME: Duration = Duration::from_millis(8);

/// Lines scrolled by one discrete wheel notch by default, Ghostty's
/// `mouse-scroll-multiplier = discrete:3`.
pub const DISCRETE_LINES: f64 = 3.0;

/// Rolling samples kept for the release velocity. xterm.js keeps four
/// positions per touch.
const SAMPLES: usize = 4;
/// Bound the inferred speed when several wheel messages arrive in a burst.
const MAX_GLIDE_MS: f64 = 750.0;

/// The unit of a raw scroll delta.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unit {
    /// Lines, as reported for mouse wheels and Windows touchpads.
    Lines,
    /// Physical pixels, as reported by high-precision devices.
    Pixels,
}

/// One raw scroll delta. Positive `y` scrolls down (toward newer output) and
/// positive `x` scrolls right.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Delta {
    pub x: f64,
    pub y: f64,
    pub unit: Unit,
}

impl Delta {
    /// Whether this delta comes from a precise device (touchpad or
    /// high-resolution wheel) rather than discrete wheel notches.
    pub fn is_precise(self) -> bool {
        match self.unit {
            Unit::Pixels => true,
            Unit::Lines => self.x.fract() != 0.0 || self.y.fract() != 0.0,
        }
    }
}

/// Whole-line scroll steps. Positive `y` scrolls down, positive `x` right.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Steps {
    pub x: i32,
    pub y: i32,
}

impl Steps {
    pub const fn is_zero(self) -> bool {
        self.x == 0 && self.y == 0
    }
}

#[derive(Debug, Clone, Copy)]
struct Sample {
    at: Instant,
    x: f64,
    y: f64,
}

/// One axis of an active glide: speed in px/ms and direction.
#[derive(Debug, Clone, Copy)]
struct Axis {
    speed: f64,
    dir: f64,
}

impl Axis {
    fn from_travel(travel: f64, ms: f64) -> Self {
        Self {
            speed: finite(travel.abs() / ms).min(MAX_GLIDE_MS * -FRICTION),
            dir: if travel > 0.0 { 1.0 } else { -1.0 },
        }
    }

    /// Integrate the distance until this tick or until the axis stops.
    fn advance(&mut self, dt: f64) -> f64 {
        let stop = self.speed / -FRICTION;
        let next = if dt >= stop {
            0.0
        } else {
            FRICTION.mul_add(dt, self.speed)
        };
        let dt = dt.min(stop);
        let distance = self.dir * f64::mul_add(next, 0.5, self.speed * 0.5) * dt;
        self.speed = next;
        finite(distance)
    }
}

#[derive(Debug, Clone, Copy)]
struct Glide {
    at: Instant,
    x: Axis,
    y: Axis,
}

/// Scroll state for one surface.
#[derive(Debug)]
pub struct Scroller {
    inertia: bool,
    /// `mouse-scroll-multiplier` for precise deltas.
    precise_multiplier: f64,
    /// `mouse-scroll-multiplier` for discrete notches, in lines per notch.
    discrete_multiplier: f64,
    /// Unconsumed distance per axis, in pixels.
    remainder: [f64; 2],
    /// Unconsumed native wheel movement per axis, in Windows wheel units.
    report_remainder: [f64; 2],
    samples: VecDeque<Sample>,
    glide: Option<Glide>,
}

impl Scroller {
    /// Create a scroller. `inertia` enables momentum after precise gestures.
    pub fn new(inertia: bool) -> Self {
        Self {
            inertia,
            precise_multiplier: 1.0,
            discrete_multiplier: DISCRETE_LINES,
            remainder: [0.0; 2],
            report_remainder: [0.0; 2],
            samples: VecDeque::with_capacity(SAMPLES),
            glide: None,
        }
    }

    /// Apply Ghostty's `mouse-scroll-multiplier`: `precise` scales touchpad
    /// and high-resolution deltas, `discrete` is lines per wheel notch.
    /// Non-finite or non-positive values keep the defaults.
    pub fn set_multipliers(&mut self, precise: f64, discrete: f64) {
        self.precise_multiplier = if precise.is_finite() && precise > 0.0 {
            precise
        } else {
            1.0
        };
        self.discrete_multiplier = if discrete.is_finite() && discrete > 0.0 {
            discrete
        } else {
            DISCRETE_LINES
        };
    }

    /// Whether a glide is in progress.
    pub const fn is_gliding(&self) -> bool {
        self.glide.is_some()
    }

    /// Enable/disable synthetic inertia for the current scroll destination.
    pub fn set_inertia(&mut self, enabled: bool) {
        if enabled != self.inertia {
            self.cancel();
            self.inertia = enabled;
        }
    }

    /// Stop any glide and forget the gesture, for example when the viewport is
    /// moved by something other than scrolling.
    pub fn cancel(&mut self) {
        self.glide = None;
        self.samples.clear();
        self.remainder = [0.0; 2];
        self.report_remainder = [0.0; 2];
    }

    /// Convert Windows wheel notches into terminal mouse reports or arrow
    /// presses. The default is one app event per notch on either axis,
    /// independent of the number of scrollback rows per notch.
    pub fn native_wheel_reports(&mut self, delta: Delta) -> Steps {
        const WHEEL_DELTA: f64 = 120.0;
        let sensitivity = if delta.is_precise() {
            self.precise_multiplier
        } else {
            self.discrete_multiplier / DISCRETE_LINES
        };
        // Winit divides the original integer wheel delta by 120 as f32.
        // Recover those units before accumulation so one exact notch does not
        // get stuck just below the threshold due to f32 rounding.
        let [x, y] =
            [delta.x, delta.y].map(|notches| finite((notches * WHEEL_DELTA).round() * sensitivity));
        Steps {
            x: take_lines(&mut self.report_remainder[0], x, WHEEL_DELTA),
            y: take_lines(&mut self.report_remainder[1], y, WHEEL_DELTA),
        }
    }

    /// Scroll the viewport from native Windows wheel notches, including
    /// fractional notches. Windows supplies the touchpad's momentum in the
    /// same stream; the magnitude of a packet doesn't identify its device.
    pub fn native_wheel(&mut self, delta: Delta, rows_per_notch: f64, row_px: f64) -> Steps {
        self.glide = None;
        self.samples.clear();
        if rows_per_notch == 0.0 {
            self.remainder[1] = 0.0;
            return Steps::default();
        }
        if delta.y == 0.0 {
            return Steps::default();
        }
        let row_px = finite(row_px).max(1.0);
        // Like Windows Terminal's fractional scrollbar position, round to the
        // nearest row but keep the signed error, including on a reversal.
        let rows = self.remainder[1] / row_px + self.native_wheel_distance(delta, rows_per_notch);
        let whole = rows.round();
        self.remainder[1] = (rows - whole) * row_px;
        Steps {
            x: 0,
            y: whole as i32,
        }
    }

    /// Native wheel travel for direct viewport motion rather than line steps.
    #[cfg(windows)]
    pub(crate) fn native_wheel_pixels(
        &mut self,
        delta: Delta,
        rows_per_notch: f64,
        row_px: f64,
    ) -> f64 {
        self.glide = None;
        self.samples.clear();
        finite(self.native_wheel_distance(delta, rows_per_notch) * finite(row_px).max(1.0))
    }

    fn native_wheel_distance(&self, delta: Delta, rows_per_notch: f64) -> f64 {
        let sensitivity = if delta.is_precise() {
            self.precise_multiplier
        } else {
            self.discrete_multiplier / DISCRETE_LINES
        };
        finite(delta.y * rows_per_notch * sensitivity)
    }

    /// Feed one raw delta. `cell_px` is the cell width and height in physical pixels.
    pub fn scroll(&mut self, delta: Delta, cell_px: [f64; 2], now: Instant) -> Steps {
        let cell_px = cell_px.map(|axis| finite(axis).max(1.0));
        let [x, y] = self.scroll_pixels(delta, cell_px, now);
        self.accumulate(x, y, cell_px)
    }

    pub(crate) fn scroll_pixels(
        &mut self,
        delta: Delta,
        cell_px: [f64; 2],
        now: Instant,
    ) -> [f64; 2] {
        let precise = delta.is_precise();
        let [x, y] = std::array::from_fn(|axis| {
            let scale = match (delta.unit, precise) {
                (Unit::Pixels, _) => self.precise_multiplier,
                (Unit::Lines, true) => cell_px[axis] * self.precise_multiplier,
                (Unit::Lines, false) => cell_px[axis] * self.discrete_multiplier,
            };
            finite([delta.x, delta.y][axis] * scale)
        });
        if x == 0.0 && y == 0.0 {
            return [0.0; 2];
        }
        // Any new input takes over from the glide, like a new touchstart.
        self.glide = None;

        if precise && self.inertia {
            if self
                .samples
                .back()
                .is_some_and(|last| now.saturating_duration_since(last.at) >= RELEASE_GAP)
            {
                self.samples.clear();
            }
            if self.samples.len() == SAMPLES {
                self.samples.pop_front();
            }
            self.samples.push_back(Sample { at: now, x, y });
        } else {
            self.samples.clear();
        }

        [x, y]
    }

    /// Advance momentum to `now`. Call this whenever [`Self::next_wakeup`]
    /// elapses.
    pub fn tick(&mut self, cell_px: [f64; 2], now: Instant) -> Steps {
        let [x, y] = self.tick_pixels(now);
        self.accumulate(x, y, cell_px.map(|axis| finite(axis).max(1.0)))
    }

    pub(crate) fn tick_pixels(&mut self, now: Instant) -> [f64; 2] {
        if self.glide.is_none() {
            self.start_glide(now);
        }
        let Some(glide) = self.glide.as_mut() else {
            return [0.0; 2];
        };

        let dt = now.saturating_duration_since(glide.at).as_secs_f64() * 1000.0;
        glide.at = now;
        let x = glide.x.advance(dt);
        let y = glide.y.advance(dt);
        if glide.x.speed <= 0.0 && glide.y.speed <= 0.0 {
            self.glide = None;
        }

        [x, y]
    }

    /// When the host should call [`Self::tick`] next, if ever.
    pub fn next_wakeup(&self) -> Option<Instant> {
        if let Some(glide) = self.glide {
            return Some(glide.at + FRAME);
        }
        self.samples.back().map(|last| last.at + RELEASE_GAP)
    }

    /// Start a glide once the precise gesture has gone quiet.
    fn start_glide(&mut self, now: Instant) {
        let (Some(first), Some(last)) = (self.samples.front(), self.samples.back()) else {
            return;
        };
        if now.saturating_duration_since(last.at) < RELEASE_GAP {
            return;
        }

        // Velocity over the rolling window, as xterm.js measures from the
        // first to the last rolling position. The first sample's own delta
        // happened before the window starts.
        let ms = last.at.saturating_duration_since(first.at).as_secs_f64() * 1000.0;
        let (travel_x, travel_y) = self
            .samples
            .iter()
            .skip(1)
            .fold((0.0, 0.0), |(x, y), s| (x + s.x, y + s.y));
        let start = last.at + RELEASE_GAP;
        self.samples.clear();
        if ms <= 0.0 {
            return;
        }

        let glide = Glide {
            at: start,
            x: Axis::from_travel(travel_x, ms),
            y: Axis::from_travel(travel_y, ms),
        };
        if glide.x.speed > 0.0 || glide.y.speed > 0.0 {
            self.glide = Some(glide);
        }
    }

    fn accumulate(&mut self, x: f64, y: f64, [width, height]: [f64; 2]) -> Steps {
        Steps {
            x: take_lines(&mut self.remainder[0], x, width),
            y: take_lines(&mut self.remainder[1], y, height),
        }
    }
}

/// Add `px` to `remainder` and remove the whole lines it now holds.
fn take_lines(remainder: &mut f64, px: f64, line_px: f64) -> i32 {
    if px == 0.0 {
        return 0;
    }
    // A reversal must not first pay off distance left over from the
    // opposite direction.
    if remainder.signum() != px.signum() {
        *remainder = 0.0;
    }
    *remainder = finite(*remainder + px);
    let lines = (*remainder / line_px).trunc();
    *remainder %= line_px;
    lines.clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32
}

const fn finite(value: f64) -> f64 {
    if value.is_finite() { value } else { 0.0 }
}

/// Anchor a fractional viewport at the row containing its top edge, with
/// the remainder always pointing toward newer output.
pub(crate) fn split_pixels(pixels: f64, row_px: u32) -> (isize, f64) {
    let height = f64::from(row_px.max(1));
    if (0.0..height).contains(&pixels) {
        return (0, pixels);
    }
    (
        (pixels / height).floor() as isize,
        pixels.rem_euclid(height),
    )
}

#[test]
fn pixel_scroll_keeps_its_position_when_crossing_or_reversing_a_row() {
    assert_eq!(split_pixels(-1.0, 16), (-1, 15.0));
    assert_eq!(split_pixels(15.0 + 1.0, 16), (1, 0.0));
    assert_eq!(split_pixels(15.0 - 2.0, 16), (0, 13.0));
    assert_eq!(split_pixels(-33.0, 16), (-3, 15.0));
    assert_eq!(split_pixels(3.25, 16), (0, 3.25));
}
