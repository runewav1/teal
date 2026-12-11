//! Scroll accumulation and kinetic (inertial) scrolling.
//!
//! Turns raw wheel and touchpad deltas into whole-line scroll steps and
//! continues a precise (touchpad) gesture with momentum after release.
//!
//! The momentum model follows Kitty's momentum scroller
//! (`glfw/momentum-scroll.c`): each axis coasts at a signed speed that decays
//! exponentially with [`GLIDE_TAU_MS`], integrated exactly per tick so the
//! frame rate does not change the distance. The release speed mirrors Kitty's
//! `set_velocity_from_samples`: a 1.0→2.0 recency-weighted average of each
//! event's pixel delta over the last 150 ms, giving pixels per 8 ms momentum
//! tick, converted to px/ms via `MOMENTUM_TICK_MS`. Averaging per event
//! rather than per px/ms makes the initial speed depend on the event interval:
//! at 60 Hz a 16.7 ms interval is boosted ~2x versus the same physical px/ms,
//! matching Kitty. A new scroll event cancels any glide in progress, but a
//! precise gesture retains the interrupted glide's decayed velocity and the
//! next release accumulates onto it, also as in Kitty.
//!
//! # Divergence from Kitty
//!
//! - **Release detection.** Where the platform reports a stop (Wayland
//!   `axis_stop`, surfaced by winit as `TouchPhase::Ended`), the host calls
//!   [`Scroller::release`] in that same event and the glide starts then,
//!   like Kitty. Where it does not (X11; Windows wheel phases are always
//!   `Moved` and never reach this code), a gesture is considered released
//!   once no precise event has arrived for [`RELEASE_GAP`]. The inferred
//!   glide starts at the inferred release, so the first tick does not jump
//!   ahead by the quiet period.
//! - **Precise versus discrete input.** Only precise deltas (pixel deltas, or
//!   fractional line deltas from a precision touchpad) feed momentum. Discrete
//!   wheel notches scroll [`DISCRETE_LINES`] lines each with no momentum,
//!   matching Ghostty's default `mouse-scroll-multiplier = discrete:3`.
//! - **Platform momentum.** macOS already delivers system momentum events, so
//!   the host disables inertia there to avoid doubling it. Windows viewport
//!   wheel messages use [`Scroller::native_wheel`] for the same reason.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Exponential decay time constant for the glide speed, in ms.
///
/// Kitty's `momentum-scroll.c` applies 0.96 friction per `MOMENTUM_TICK_MS`
/// tick: τ = 8 / −ln(0.96) ≈ 196 ms. (GTK4's `DECELERATION_FRICTION = 4/s`
/// corresponds to 250 ms; this follows Kitty, the benchmark target.)
pub const GLIDE_TAU_MS: f64 = 196.0;

/// Upper bound on initial speed, in px/ms. Matches Kitty's `max_velocity`
/// of 100 unscaled px per 8 ms momentum tick (100 / 8 = 12.5 px/ms); a lower
/// cap measurably weakens hard flicks versus Kitty at frame-coalesced
/// cadences, where a single event can carry 50+ px.
pub const MAX_GLIDE_SPEED: f64 = 12.5;

/// Speed below which a glide is treated as stopped, in px/ms. Kitty stops
/// below `min_velocity = 0.5` unscaled px/tick ≈ 0.0625·scale px/ms; 0.05 is
/// the closest physical equivalent. At [`GLIDE_TAU_MS`] this leaves ≤≈10 px.
const GLIDE_STOP_SPEED: f64 = 0.05;

/// Kitty's momentum timer interval, in ms: `momentum-scroll.c` defaults
/// (friction 0.96, timer 8 ms in `set_velocity_from_samples`). Release speed
/// is measured per event but emitted per tick, so this converts to px/ms.
const MOMENTUM_TICK_MS: f64 = 8.0;

/// Quiet period after the last precise delta that counts as the fingers
/// lifting off the touchpad.
pub const RELEASE_GAP: Duration = Duration::from_millis(32);

/// Interval between inertia frames. The integration uses the real elapsed
/// time, so this only sets the cadence.
pub const FRAME: Duration = Duration::from_millis(8);

/// Lines scrolled by one discrete wheel notch by default, Ghostty's
/// `mouse-scroll-multiplier = discrete:3`.
pub const DISCRETE_LINES: f64 = 3.0;

/// Samples older than this do not describe the release speed.
const VELOCITY_WINDOW: Duration = Duration::from_millis(150);
/// Safety cap; the velocity window normally holds far fewer samples.
const MAX_SAMPLES: usize = 32;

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

#[derive(Debug, Clone, Copy)]
struct Glide {
    at: Instant,
    /// Signed speed per axis, in px/ms.
    vx: f64,
    vy: f64,
}

/// Advance a signed speed by `dt` ms and return the exact distance travelled.
fn advance(speed: &mut f64, dt: f64) -> f64 {
    let decay = (-dt / GLIDE_TAU_MS).exp();
    let distance = *speed * GLIDE_TAU_MS * (1.0 - decay);
    *speed *= decay;
    if (*speed).abs() < GLIDE_STOP_SPEED {
        *speed = 0.0;
    }
    finite(distance)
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
    /// Velocity retained from a glide interrupted by a new precise gesture,
    /// in px/ms. Kitty's `add_velocity` accumulates the next release speed
    /// onto the retained velocity instead of starting from zero, so
    /// repeated flicks build on each other; clearing it on `cancel`
    /// mirrors Kitty's reset paths.
    carry_velocity: [f64; 2],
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
            samples: VecDeque::with_capacity(MAX_SAMPLES),
            glide: None,
            carry_velocity: [0.0; 2],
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

    /// Current glide velocity in px/ms, if gliding (debug diagnostics).
    pub fn glide_velocity(&self) -> Option<[f64; 2]> {
        self.glide.map(|glide| [glide.vx, glide.vy])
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
        self.carry_velocity = [0.0; 2];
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
        self.carry_velocity = [0.0; 2];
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
        self.carry_velocity = [0.0; 2];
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
        // A precise gesture interrupting a glide retains its decayed
        // velocity as carry-over for the next release (Kitty's
        // `add_velocity` accumulates onto the retained velocity); other
        // input drops it.
        if precise && self.inertia {
            if let Some(glide) = self.glide.take() {
                let dt = now.saturating_duration_since(glide.at).as_secs_f64() * 1000.0;
                let decay = (-dt / GLIDE_TAU_MS).exp();
                self.carry_velocity = [finite(glide.vx * decay), finite(glide.vy * decay)];
            }
        } else {
            self.glide = None;
            self.carry_velocity = [0.0; 2];
        }

        if precise && self.inertia {
            if self
                .samples
                .back()
                .is_some_and(|last| now.saturating_duration_since(last.at) >= RELEASE_GAP)
            {
                self.samples.clear();
            }
            self.trim_samples(now);
            if self.samples.len() == MAX_SAMPLES {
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
        let x = advance(&mut glide.vx, dt);
        let y = advance(&mut glide.vy, dt);
        if glide.vx == 0.0 && glide.vy == 0.0 {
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

    /// Mark the precise gesture released at `now` and start gliding from
    /// the samples collected so far, without waiting for [`RELEASE_GAP`].
    ///
    /// The host calls this when the platform reports the gesture stopped
    /// (Wayland `axis_stop`, `TouchPhase::Ended` in winit), mirroring
    /// Kitty: momentum begins in the stop event itself, and the first tick
    /// at `now` already covers the first tick interval. A no-op without
    /// inertia, samples, or when a glide is already running.
    pub fn release(&mut self, now: Instant) {
        if !self.inertia || self.glide.is_some() || self.samples.is_empty() {
            return;
        }
        let [vx, vy] = self.release_velocity(now);
        self.samples.clear();
        if vx == 0.0 && vy == 0.0 {
            return;
        }
        // Backdate by one frame so the tick at `now` emits the first
        // interval instead of a zero-distance step.
        let at = now.checked_sub(FRAME).unwrap_or(now);
        self.glide = Some(Glide { at, vx, vy });
    }

    /// Start a glide once the precise gesture has gone quiet.
    fn start_glide(&mut self, now: Instant) {
        let Some(last_at) = self.samples.back().map(|sample| sample.at) else {
            return;
        };
        if now.saturating_duration_since(last_at) < RELEASE_GAP {
            return;
        }

        let [vx, vy] = self.release_velocity(last_at);
        self.samples.clear();
        if vx == 0.0 && vy == 0.0 {
            return;
        }
        self.glide = Some(Glide {
            at: last_at + RELEASE_GAP,
            vx,
            vy,
        });
    }

    /// Kitty's release speed per axis, in px/ms, from the samples in the
    /// velocity window ending at `at`.
    ///
    /// `set_velocity_from_samples` averages the sample deltas with 1.0→2.0
    /// weights over the window (first sample included) to get px per
    /// momentum tick; dividing by `MOMENTUM_TICK_MS` yields px/ms. A lone
    /// sample contributes its own delta, as in Kitty. Neither form glides
    /// unless the gesture displaced more than 10 px on an axis and lasted
    /// more than 2 ms (Kitty's `is_suitable_for_momentum`).
    fn release_velocity(&mut self, at: Instant) -> [f64; 2] {
        // Consume any carry-over from an interrupted glide now, whether or
        // not this gesture ends up suitable for momentum.
        let carry = std::mem::take(&mut self.carry_velocity);
        self.trim_samples(at);
        let Some(first) = self.samples.front() else {
            return [0.0; 2];
        };
        let first_at = first.at;
        let duration_ms = at.saturating_duration_since(first_at).as_secs_f64() * 1000.0;
        let (mut sum_x, mut sum_y) = (0.0, 0.0);
        for sample in &self.samples {
            sum_x += sample.x;
            sum_y += sample.y;
        }
        if sum_x.abs().max(sum_y.abs()) <= 10.0 || duration_ms <= 2.0 {
            return [0.0; 2];
        }

        let average = if self.samples.len() == 1 {
            let sample = self.samples.front().unwrap();
            [sample.x, sample.y]
        } else {
            let Some(last_at) = self.samples.back().map(|sample| sample.at) else {
                return [0.0; 2];
            };
            let span = last_at.saturating_duration_since(first_at).as_secs_f64() * 1000.0;
            let (mut dx, mut dy, mut weight) = (0.0, 0.0, 0.0);
            for sample in &self.samples {
                let age = sample.at.saturating_duration_since(first_at).as_secs_f64() * 1000.0;
                let w = if span > 0.0 { 1.0 + age / span } else { 1.0 };
                dx += w * sample.x;
                dy += w * sample.y;
                weight += w;
            }
            if weight <= 0.0 {
                return [0.0; 2];
            }
            [dx / weight, dy / weight]
        };

        // Kitty's `add_velocity`: accumulate onto retained velocity when it
        // agrees in sign (or is absent), otherwise replace it.
        std::array::from_fn(|axis| {
            let avg = average[axis] / MOMENTUM_TICK_MS;
            let retained = carry[axis];
            let combined = if avg == 0.0 || retained == 0.0 || retained.signum() == avg.signum() {
                retained + avg
            } else {
                avg
            };
            clamp_speed(combined)
        })
    }

    fn trim_samples(&mut self, now: Instant) {
        while self
            .samples
            .front()
            .is_some_and(|sample| now.saturating_duration_since(sample.at) > VELOCITY_WINDOW)
        {
            self.samples.pop_front();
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

fn clamp_speed(speed: f64) -> f64 {
    finite(speed).clamp(-MAX_GLIDE_SPEED, MAX_GLIDE_SPEED)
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

#[test]
fn glide_distance_matches_release_velocity_times_tau() {
    let start = Instant::now();
    let gesture = |y| Delta {
        x: 0.0,
        y,
        unit: Unit::Pixels,
    };
    let mut scroller = Scroller::new(true);
    // Three equal 20 px deltas at 10 ms spacing. Kitty's weighted average is
    // 20 px per 8 ms tick, so v0 = 20 / 8 = 2.5 px/ms.
    for step in 0..3 {
        let at = start + Duration::from_millis(step * 10);
        scroller.scroll_pixels(gesture(20.0), [1.0; 2], at);
    }
    let release = scroller.next_wakeup().unwrap();
    assert_eq!(scroller.tick_pixels(release), [0.0; 2]);
    assert!(scroller.is_gliding());

    let mut total = 0.0;
    let mut now = release;
    while scroller.is_gliding() {
        now += FRAME;
        total += scroller.tick_pixels(now)[1];
    }
    let expected = 2.5 * GLIDE_TAU_MS; // v0 = 2.5 px/ms, so v0 * tau.
    assert!(
        (total - expected).abs() < expected * 0.04,
        "glide travelled {total} px, expected about {expected} px"
    );
    assert_eq!(scroller.next_wakeup(), None);
}

#[test]
fn accelerating_flick_uses_the_weighted_average_delta() {
    let start = Instant::now();
    let gesture = |y| Delta {
        x: 0.0,
        y,
        unit: Unit::Pixels,
    };
    let mut scroller = Scroller::new(true);
    for (step, y) in [5.0, 8.5, 10.0].into_iter().enumerate() {
        let at = start + Duration::from_millis(step as u64 * 10);
        scroller.scroll_pixels(gesture(y), [1.0; 2], at);
    }
    let release = scroller.next_wakeup().unwrap();
    scroller.tick_pixels(release);

    // Kitty's 1.0->2.0 weights over three samples at 0/10/20 ms:
    // v_tick = (1*5 + 1.5*8.5 + 2*10) / (1 + 1.5 + 2) ~= 8.389 px/tick,
    // so v0 = 8.389 / 8 ~= 1.049 px/ms.
    let tick = (5.0 + 1.5 * 8.5 + 2.0 * 10.0) / (1.0 + 1.5 + 2.0);
    let expected = tick / MOMENTUM_TICK_MS;
    let speed = scroller.glide.unwrap().vy;
    assert!(
        (speed - expected).abs() < expected * 0.01,
        "release speed {speed} px/ms, expected {expected} px/ms"
    );
}

#[test]
fn glide_terminates_and_clears_the_wakeup() {
    let start = Instant::now();
    let gesture = |y| Delta {
        x: 0.0,
        y,
        unit: Unit::Pixels,
    };
    let mut scroller = Scroller::new(true);
    for step in 0..3 {
        let at = start + Duration::from_millis(step * 10);
        scroller.scroll_pixels(gesture(10.0), [1.0; 2], at);
    }
    let mut now = scroller.next_wakeup().unwrap();
    scroller.tick_pixels(now);
    assert!(scroller.is_gliding());

    for _ in 0..200 {
        now += FRAME;
        scroller.tick_pixels(now);
        if !scroller.is_gliding() {
            break;
        }
    }
    assert!(!scroller.is_gliding());
    assert_eq!(scroller.next_wakeup(), None);
    assert_eq!(scroller.tick_pixels(now + FRAME), [0.0; 2]);
}

#[test]
fn a_short_or_zero_span_gesture_does_not_glide() {
    let now = Instant::now();
    let gesture = |y| Delta {
        x: 0.0,
        y,
        unit: Unit::Pixels,
    };
    let release = now + RELEASE_GAP;

    let mut single = Scroller::new(true);
    single.scroll_pixels(gesture(10.0), [1.0; 2], now);
    assert_eq!(single.tick_pixels(release), [0.0; 2]);
    assert!(!single.is_gliding());
    assert_eq!(single.next_wakeup(), None);

    let mut stationary = Scroller::new(true);
    for _ in 0..3 {
        stationary.scroll_pixels(gesture(10.0), [1.0; 2], now);
    }
    assert_eq!(stationary.tick_pixels(release), [0.0; 2]);
    assert!(!stationary.is_gliding());
    assert_eq!(stationary.next_wakeup(), None);
}

#[test]
fn ended_release_starts_gliding_without_the_quiet_gap() {
    let start = Instant::now();
    let gesture = |y| Delta {
        x: 0.0,
        y,
        unit: Unit::Pixels,
    };
    let mut scroller = Scroller::new(true);
    for step in 0..3 {
        let at = start + Duration::from_millis(step * 10);
        scroller.scroll_pixels(gesture(20.0), [1.0; 2], at);
    }

    // axis_stop 5 ms after the last frame, well before RELEASE_GAP: the
    // glide starts at the stop, and the tick there already emits the
    // first interval (~20 px at 2.5 px/ms over one 8 ms frame).
    let stop = start + Duration::from_millis(25);
    scroller.release(stop);
    assert!(scroller.is_gliding());

    let mut total = scroller.tick_pixels(stop)[1];
    assert!(total > 15.0, "first tick emitted only {total} px");
    let mut now = stop;
    while scroller.is_gliding() {
        now += FRAME;
        total += scroller.tick_pixels(now)[1];
    }
    let expected = 2.5 * GLIDE_TAU_MS;
    assert!(
        (total - expected).abs() < expected * 0.04,
        "glide travelled {total} px, expected about {expected} px"
    );
}

#[test]
fn single_sample_flick_glides_on_release_like_kitty() {
    let start = Instant::now();
    let gesture = |y| Delta {
        x: 0.0,
        y,
        unit: Unit::Pixels,
    };
    let mut scroller = Scroller::new(true);
    scroller.scroll_pixels(gesture(30.0), [1.0; 2], start);

    // The stop arrives in a later frame, as a lone touchpad frame flick
    // followed by axis_stop would: velocity is the sample's own delta.
    scroller.release(start + Duration::from_millis(10));
    assert!(scroller.is_gliding());
    let speed = scroller.glide.unwrap().vy;
    assert!(
        (speed - 30.0 / MOMENTUM_TICK_MS).abs() < 0.01,
        "release speed {speed} px/ms, expected {}",
        30.0 / MOMENTUM_TICK_MS,
    );
}

#[test]
fn tiny_gesture_does_not_glide_on_release() {
    let start = Instant::now();
    let gesture = |y| Delta {
        x: 0.0,
        y,
        unit: Unit::Pixels,
    };
    let mut scroller = Scroller::new(true);
    scroller.scroll_pixels(gesture(5.0), [1.0; 2], start);
    scroller.release(start + Duration::from_millis(10));
    assert!(!scroller.is_gliding());
    assert_eq!(scroller.next_wakeup(), None);
}

#[test]
fn release_speed_is_capped_at_kitty_maximum() {
    let start = Instant::now();
    let gesture = |y| Delta {
        x: 0.0,
        y,
        unit: Unit::Pixels,
    };
    let mut scroller = Scroller::new(true);
    // 160 px in one frame: uncapped speed would be 20 px/ms, Kitty caps
    // the tick velocity at 100 px, i.e. 12.5 px/ms here.
    scroller.scroll_pixels(gesture(160.0), [1.0; 2], start);
    scroller.release(start + Duration::from_millis(10));
    assert_eq!(scroller.glide_velocity(), Some([0.0, MAX_GLIDE_SPEED]));
}

#[test]
fn interrupted_glide_velocity_carries_into_the_next_release() {
    let start = Instant::now();
    let gesture = |y| Delta {
        x: 0.0,
        y,
        unit: Unit::Pixels,
    };
    let mut scroller = Scroller::new(true);
    for step in 0..3 {
        let at = start + Duration::from_millis(step * 10);
        scroller.scroll_pixels(gesture(20.0), [1.0; 2], at);
    }
    scroller.release(start + Duration::from_millis(25));
    assert_eq!(scroller.glide_velocity(), Some([0.0, 2.5]));

    // A new flick interrupts the glide 100 ms after its (backdated) start:
    // retained velocity decays to 2.5 * exp(-108/196) ~= 1.44 px/ms, and
    // the next release adds its own 2.5 px/ms average on top, like
    // Kitty's `add_velocity`.
    for step in 0..3 {
        let at = start + Duration::from_millis(125 + step * 10);
        scroller.scroll_pixels(gesture(20.0), [1.0; 2], at);
    }
    scroller.release(start + Duration::from_millis(150));
    let vy = scroller.glide_velocity().unwrap()[1];
    let retained = 2.5 * (-108.0 / GLIDE_TAU_MS).exp();
    assert!(
        (vy - (2.5 + retained)).abs() < 0.05,
        "carried release speed {vy} px/ms, expected about {}",
        2.5 + retained,
    );

    // An explicit cancel drops the retained velocity: the following
    // release is the gesture average alone.
    scroller.cancel();
    for step in 0..3 {
        let at = start + Duration::from_millis(300 + step * 10);
        scroller.scroll_pixels(gesture(20.0), [1.0; 2], at);
    }
    scroller.release(start + Duration::from_millis(325));
    assert_eq!(scroller.glide_velocity(), Some([0.0, 2.5]));
}
