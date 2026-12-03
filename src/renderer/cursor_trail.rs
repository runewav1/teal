//! Cursor trail animation model.
//!
//! A port of Kitty's built-in cursor trail (`kitty/cursor_trail.c` and
//! `kitty/shaders/trail.slang`), following the clean-room reimplementation in
//! the Partty xterm.js fork (`CursorTrailModel.ts`, research notes in
//! `CURSOR_TRAIL.md`). This module is platform-neutral: it owns the animated
//! geometry and produces a [`TrailQuad`] that a backend draws.
//!
//! # Model
//!
//! The trail is a four-corner quad. Each corner eases exponentially toward the
//! matching corner of the cursor rectangle; corners on the leading side of the
//! motion use the fast decay and trailing corners the slow decay, blended by
//! how far each corner's motion projects onto the cursor's center. Motion is
//! computed in coordinates normalized by the surface size, a uniform scale of
//! Kitty's NDC, so the motion matches Kitty exactly, including the effect of
//! the cell aspect ratio.
//!
//! Explicit client positioning (CUP/HVP/VPA) starts a short coalescing window
//! of [`CursorTrailOptions::stationary`]. The trail follows the latest visible
//! position when the window expires, even if the client is still moving it.
//! Moves within [`CursorTrailOptions::start_threshold`] cells snap without a trail.
//!
//! # Divergence from Kitty and Partty
//!
//! - **Retarget delay.** Kitty waits after the last positioning command. Teal
//!   starts the delay on the first observed explicit move and does not restart
//!   it for subsequent commands in the same window.
//! - **Wide cursors.** Like Partty, the target uses the real cursor width, so
//!   a cursor over a wide character trails from two cells.
//! - **Cursor mask.** The mask follows the live cursor even while the trail
//!   target waits for debounce.
//! - **Scheduling.** There is no `requestAnimationFrame`; the host asks
//!   [`CursorTrail::next_wakeup`] and redraws at its own frame cadence.
//! - **Reduced motion.** Backends disable the trail when the OS asks for
//!   reduced animation, as Partty honors `prefers-reduced-motion`.

use std::time::{Duration, Instant};

pub use crate::config::cursor_trail::{
    DEFAULT_DECAY as DEFAULT_CURSOR_TRAIL_DECAY,
    DEFAULT_THRESHOLD as DEFAULT_CURSOR_TRAIL_START_THRESHOLD, parse_color, parse_decay,
    parse_start_threshold,
};

/// Corner-to-edge maps, matching Kitty's `corner_index`: corner 0 is
/// (right, top), 1 is (right, bottom), 2 is (left, bottom), 3 is (left, top).
/// `edge_x` is `[left, right]` and `edge_y` is `[top, bottom]`.
const CORNER_X: [usize; 4] = [1, 1, 0, 0];
const CORNER_Y: [usize; 4] = [0, 1, 1, 0];

/// Kitty compares deltas against `1e-6` in NDC; normalized coordinates are
/// half of NDC.
const EDGE_EPSILON: f32 = 5e-7;

/// Cursor trail configuration.
///
/// The fields mirror Kitty's options one to one. Teal config keys and the
/// helpers that parse their values:
///
/// | Config key | Kitty option | Field | Parser |
/// |---|---|---|---|
/// | `cursor-trail:stationary` | `cursor_trail` (ms) | [`Self::stationary`] | duration or integer milliseconds |
/// | `cursor-trail:decay` | `cursor_trail_decay` | [`Self::decay`] | [`parse_decay`] |
/// | `cursor-trail:start-threshold` | `cursor_trail_start_threshold` | [`Self::start_threshold`] | [`parse_start_threshold`] |
/// | `cursor-trail:color` | `cursor_trail_color` | [`Self::color`] | [`parse_color`] |
///
/// The `TEAL_CURSOR_TRAIL*` environment variables read by [`Self::from_env`]
/// use the same value syntax.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CursorTrailOptions {
    /// Maximum delay before the trail follows explicit cursor moves.
    /// Zero disables the trail (Kitty's default).
    pub stationary: Duration,
    /// `(fast, slow)` decay times in seconds. Leading corners use `fast`,
    /// trailing corners `slow`, and the trail fades in and out over `slow`.
    /// Zero snaps.
    pub decay: (f32, f32),
    /// `(x, y)` distance in cells that a move must exceed to leave a trail.
    pub start_threshold: (u32, u32),
    /// Trail color; `None` uses the cursor color.
    pub color: Option<[u8; 3]>,
    /// Carry motion between focused terminals on the same render surface.
    pub terminal_hopping: bool,
}

impl Default for CursorTrailOptions {
    fn default() -> Self {
        Self {
            stationary: Duration::ZERO,
            decay: DEFAULT_CURSOR_TRAIL_DECAY,
            start_threshold: DEFAULT_CURSOR_TRAIL_START_THRESHOLD,
            color: None,
            terminal_hopping: false,
        }
    }
}

impl CursorTrailOptions {
    pub(crate) const fn from_config(
        config: crate::config::cursor_trail::CursorTrailConfig,
    ) -> Self {
        Self {
            stationary: Duration::from_nanos(config.stationary.duration),
            decay: config.decay,
            start_threshold: config.start_threshold,
            color: config.color,
            terminal_hopping: config.terminal_hopping,
        }
    }

    /// Kitty-like enabled options: `cursor_trail 3` with default decay and
    /// threshold. Convenient for hosts and tests that just want a trail.
    pub fn enabled_default() -> Self {
        Self {
            stationary: Duration::from_millis(3),
            ..Self::default()
        }
    }

    /// Whether the trail can produce any output.
    pub const fn enabled(&self) -> bool {
        !self.stationary.is_zero()
    }

    /// Read the development environment overrides on top of `self`:
    /// `TEAL_CURSOR_TRAIL` (milliseconds), `TEAL_CURSOR_TRAIL_DECAY`,
    /// `TEAL_CURSOR_TRAIL_START_THRESHOLD`, and `TEAL_CURSOR_TRAIL_COLOR`.
    /// Invalid values are reported and ignored.
    pub fn with_env_overrides(mut self) -> Self {
        fn var(name: &str) -> Option<String> {
            std::env::var_os(name).map(|value| value.to_string_lossy().trim().to_owned())
        }
        fn invalid(name: &str, value: &str, expected: &str) {
            eprintln!("teal: ignoring invalid {name}={value:?} (expected {expected})");
        }

        if let Some(value) = var("TEAL_CURSOR_TRAIL") {
            match value.parse::<u64>() {
                Ok(ms) => self.stationary = Duration::from_millis(ms),
                Err(_) => invalid("TEAL_CURSOR_TRAIL", &value, "milliseconds"),
            }
        }
        if let Some(value) = var("TEAL_CURSOR_TRAIL_DECAY") {
            match parse_decay(&value) {
                Some(decay) => self.decay = decay,
                None => invalid("TEAL_CURSOR_TRAIL_DECAY", &value, "FAST SLOW seconds"),
            }
        }
        if let Some(value) = var("TEAL_CURSOR_TRAIL_START_THRESHOLD") {
            match parse_start_threshold(&value) {
                Some(threshold) => self.start_threshold = threshold,
                None => invalid(
                    "TEAL_CURSOR_TRAIL_START_THRESHOLD",
                    &value,
                    "N or X Y cells",
                ),
            }
        }
        if let Some(value) = var("TEAL_CURSOR_TRAIL_COLOR") {
            match parse_color(&value) {
                Some(color) => self.color = color,
                None => invalid("TEAL_CURSOR_TRAIL_COLOR", &value, "none or RRGGBB"),
            }
        }
        self.normalized()
    }

    /// Options from the environment only. See [`Self::with_env_overrides`].
    pub fn from_env() -> Self {
        Self::default().with_env_overrides()
    }

    /// Clamp the values the way Kitty does: negative or non-finite decays
    /// fall back to the defaults, and `slow` is at least `fast`.
    pub fn normalized(mut self) -> Self {
        let sanitize = |value: f32, fallback: f32| {
            if value.is_finite() {
                value.max(0.0)
            } else {
                fallback
            }
        };
        let fast = sanitize(self.decay.0, DEFAULT_CURSOR_TRAIL_DECAY.0);
        let slow = sanitize(self.decay.1, DEFAULT_CURSOR_TRAIL_DECAY.1).max(fast);
        self.decay = (fast, slow);
        self
    }
}

/// What the renderer observed in one frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TrailFrame {
    /// Surface size in pixels.
    pub surface: [f32; 2],
    /// Cell size in pixels.
    pub cell: [f32; 2],
    /// The drawn cursor rectangle in pixels, `[left, top, right, bottom]`, or
    /// `None` when the cursor is hidden or outside the viewport. Blinking must
    /// not clear it.
    pub cursor: Option<[f32; 4]>,
    /// The cursor color, used when the options have no trail color.
    pub cursor_color: [u8; 3],
    /// [`crate::terminal::render::RenderCursor::positioned_by_client`].
    pub positioned_by_client: u64,
}

/// The trail geometry for one frame, in pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TrailQuad {
    /// Corners in Kitty order: (right, top), (right, bottom), (left, bottom),
    /// (left, top). The quad may be sheared or concave; draw it as the
    /// triangles `(0, 1, 2)` and `(0, 2, 3)`.
    pub corners: [[f32; 2]; 4],
    /// The current cursor rectangle, `[left, top, right, bottom]`. The trail
    /// is masked out inside it so the real cursor stays crisp.
    pub cursor_rect: [f32; 4],
    /// Trail color, `0.0..=1.0` per channel.
    pub color: [f32; 3],
    /// Trail opacity, `0.0..=1.0`. Draw with premultiplied alpha.
    pub opacity: f32,
}

/// When the host should next run a frame for the trail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wakeup {
    /// The trail is moving: render the next frame at the display cadence.
    Frame,
    /// Nothing moves until this instant, when the debounce expires.
    At(Instant),
}

/// The cursor trail state for one surface.
#[derive(Debug, Clone)]
pub struct CursorTrail {
    options: CursorTrailOptions,
    reduced_motion: bool,

    corner_x: [f32; 4],
    corner_y: [f32; 4],
    edge_x: [f32; 2],
    edge_y: [f32; 2],
    opacity: f32,
    has_geometry: bool,
    needs_render: bool,

    /// Clock for corner motion; only advanced by [`Self::update`].
    motion_at: Option<Instant>,
    /// Clock for opacity, attributed to the previous cursor visibility.
    opacity_at: Option<Instant>,

    surface: [f32; 2],
    cell: [f32; 2],
    cursor: Option<[f32; 4]>,
    color: [u8; 3],

    positioned: Option<u64>,
    positioned_at: Option<Instant>,
}

impl CursorTrail {
    pub fn new(options: CursorTrailOptions) -> Self {
        Self {
            options: options.normalized(),
            reduced_motion: false,
            corner_x: [0.0; 4],
            corner_y: [0.0; 4],
            edge_x: [0.0; 2],
            edge_y: [0.0; 2],
            opacity: 0.0,
            has_geometry: false,
            needs_render: false,
            motion_at: None,
            opacity_at: None,
            surface: [0.0; 2],
            cell: [0.0; 2],
            cursor: None,
            color: [0xFF; 3],
            positioned: None,
            positioned_at: None,
        }
    }

    pub const fn options(&self) -> &CursorTrailOptions {
        &self.options
    }

    /// Replace the options. In-flight motion continues unless the trail was
    /// disabled.
    pub fn set_options(&mut self, options: CursorTrailOptions) {
        self.options = options.normalized();
        if !self.is_enabled() {
            self.reset();
        }
    }

    /// Disable the trail while the OS asks for reduced motion.
    pub const fn set_reduced_motion(&mut self, reduced: bool) {
        self.reduced_motion = reduced;
        if !self.is_enabled() {
            self.reset();
        }
    }

    /// Whether the trail can produce output with the current options.
    pub const fn is_enabled(&self) -> bool {
        self.options.enabled() && !self.reduced_motion
    }

    /// Drop any in-flight trail and forget the cursor. Hosts call this on
    /// viewport scrolls; resizes are detected from [`TrailFrame::surface`].
    pub const fn reset(&mut self) {
        self.cursor = None;
        self.has_geometry = false;
        self.needs_render = false;
        self.opacity = 0.0;
        self.motion_at = None;
        self.opacity_at = None;
        self.positioned = None;
        self.positioned_at = None;
    }

    /// Retarget the existing trail to another terminal's cursor without treating
    /// the incoming terminal's independent position counter as a VT move.
    pub fn retarget_terminal(&mut self, frame: &TrailFrame, now: Instant) -> Option<TrailQuad> {
        if self.cursor.is_none() || frame.cursor.is_none() || frame.surface != self.surface {
            self.reset();
        } else {
            // Corners are stored in surface coordinates. Only thresholds
            // and the new target use the destination pane's cell size.
            self.cell = frame.cell;
            self.positioned = Some(frame.positioned_by_client);
            self.positioned_at = None;
        }
        self.update(frame, now)
    }

    /// Advance the trail to `now` with this frame's observation. Returns the
    /// quad to draw, if the trail is visible this frame.
    pub fn update(&mut self, frame: &TrailFrame, now: Instant) -> Option<TrailQuad> {
        if !self.is_enabled() {
            return None;
        }

        if frame.surface != self.surface || frame.cell != self.cell {
            // Geometry is normalized by the surface, so a resize must drop the
            // in-flight trail instead of re-projecting stale coordinates.
            self.reset();
            self.surface = frame.surface;
            self.cell = frame.cell;
        }

        if self.positioned != Some(frame.positioned_by_client) {
            // Redraws can position the cursor repeatedly, even when it ends
            // up in the same cell. Only a visible move starts the window.
            if self.positioned.is_some()
                && self.has_geometry
                && self.positioned_at.is_none()
                && frame.cursor.is_some_and(|cursor| {
                    Some(cursor) != self.cursor && self.normalize(cursor) != self.edges()
                })
            {
                self.positioned_at = Some(now);
            }
            self.positioned = Some(frame.positioned_by_client);
        }

        // Advance opacity against the previous visibility before recording the
        // new cursor, so the elapsed interval is attributed correctly.
        self.update_opacity(now);
        self.cursor = frame.cursor;
        self.color = self.options.color.unwrap_or(frame.cursor_color);

        self.advance(now);
        self.quad()
    }

    /// When the host should run the next frame for the trail, if ever.
    pub fn next_wakeup(&self, now: Instant) -> Option<Wakeup> {
        if !self.is_enabled() {
            return None;
        }
        if self.needs_render {
            return Some(Wakeup::Frame);
        }
        let cursor = self.cursor?;
        if self.has_geometry && self.normalize(cursor) == self.edges() {
            return None;
        }
        match self.debounce_deadline() {
            Some(at) if at > now => Some(Wakeup::At(at)),
            _ => Some(Wakeup::Frame),
        }
    }

    fn debounce_deadline(&self) -> Option<Instant> {
        self.positioned_at
            .and_then(|at| at.checked_add(self.options.stationary))
    }

    fn debounce_passed(&self, now: Instant) -> bool {
        self.debounce_deadline().is_none_or(|at| at <= now)
    }

    const fn edges(&self) -> [f32; 4] {
        [
            self.edge_x[0],
            self.edge_y[0],
            self.edge_x[1],
            self.edge_y[1],
        ]
    }

    fn normalize(&self, rect: [f32; 4]) -> [f32; 4] {
        let [w, h] = self.surface;
        [rect[0] / w, rect[1] / h, rect[2] / w, rect[3] / h]
    }

    fn advance(&mut self, now: Instant) {
        let gdx = self.cell[0] / self.surface[0];
        let gdy = self.cell[1] / self.surface[1];
        if !(gdx > 0.0 && gdx.is_finite() && gdy > 0.0 && gdy.is_finite()) {
            self.motion_at = Some(now);
            return;
        }

        if !self.has_geometry {
            if let Some(cursor) = self.cursor
                && self.debounce_passed(now)
            {
                self.update_target(cursor);
            }
            self.motion_at = Some(now);
            return;
        }

        let was_animating = self.needs_render;
        let mut target_changed = false;
        if let Some(cursor) = self.cursor
            && (self.normalize(cursor) == self.edges() || self.debounce_passed(now))
        {
            self.positioned_at = None;
            target_changed = self.update_target(cursor);
        }

        if !was_animating && !target_changed {
            return;
        }

        // A fresh start after an idle period must not snap to the new target
        // because of the idle gap: the first step uses dt = 0.
        let dt = match self.motion_at {
            Some(at) if !(target_changed && !was_animating) => {
                now.saturating_duration_since(at).as_secs_f32()
            }
            _ => 0.0,
        };
        self.update_corners(gdx, gdy, dt);
        self.motion_at = Some(now);
        self.update_needs_render();
    }

    /// Update the target rectangle. Returns whether it changed. The first
    /// observation snaps the corners so no trail appears from the origin.
    fn update_target(&mut self, cursor: [f32; 4]) -> bool {
        let [left, top, right, bottom] = self.normalize(cursor);
        let mut changed = false;
        if self.edges() != [left, top, right, bottom] {
            self.edge_x = [left, right];
            self.edge_y = [top, bottom];
            changed = true;
        }
        if !self.has_geometry {
            self.snap_corners();
            self.has_geometry = true;
            changed = true;
        }
        changed
    }

    fn snap_corners(&mut self) {
        for i in 0..4 {
            self.corner_x[i] = self.edge_x[CORNER_X[i]];
            self.corner_y[i] = self.edge_y[CORNER_Y[i]];
        }
    }

    /// Per-corner exponential ease-out, blended between the fast and slow
    /// decays by each corner's projection onto the cursor center.
    fn update_corners(&mut self, gdx: f32, gdy: f32, dt: f32) {
        let (threshold_x, threshold_y) = self.options.start_threshold;
        let threshold_active = threshold_x > 0 || threshold_y > 0;
        let skip = if self.options.decay.1 == 0.0 || (self.cursor.is_none() && self.opacity <= 0.0)
        {
            true
        } else if threshold_active && !self.needs_render {
            // Kitty measures the previous top-right corner against the new
            // right/top edges in whole cells with C's round().
            let dx = ((self.corner_x[0] - self.edge_x[1]) / gdx).abs().round();
            let dy = ((self.corner_y[0] - self.edge_y[0]) / gdy).abs().round();
            dx <= threshold_x as f32 && dy <= threshold_y as f32
        } else {
            false
        };
        if skip {
            self.snap_corners();
            return;
        }
        if !(dt > 0.0) {
            return;
        }

        let center_x = (self.edge_x[0] + self.edge_x[1]) * 0.5;
        let center_y = (self.edge_y[0] + self.edge_y[1]) * 0.5;
        let edge_dx = self.edge_x[1] - self.edge_x[0];
        let edge_dy = self.edge_y[1] - self.edge_y[0];
        let half_diagonal = edge_dx.hypot(edge_dy) * 0.5;

        let mut dx = [0.0f32; 4];
        let mut dy = [0.0f32; 4];
        let mut dot = [0.0f32; 4];
        for i in 0..4 {
            let ax = self.edge_x[CORNER_X[i]];
            let ay = self.edge_y[CORNER_Y[i]];
            let dxi = ax - self.corner_x[i];
            let dyi = ay - self.corner_y[i];
            if dxi.abs() < EDGE_EPSILON && dyi.abs() < EDGE_EPSILON {
                continue;
            }
            let length = dxi.hypot(dyi);
            let denom = if half_diagonal > 0.0 {
                half_diagonal
            } else {
                1.0
            } * length;
            dx[i] = dxi;
            dy[i] = dyi;
            dot[i] = if denom > 0.0 {
                dyi.mul_add(ay - center_y, dxi * (ax - center_x)) / denom
            } else {
                0.0
            };
        }

        // Kitty takes min/max over all four dots, so corners already on
        // target contribute their dot of 0.
        let min_dot = dot.iter().copied().fold(f32::INFINITY, f32::min);
        let max_dot = dot.iter().copied().fold(f32::NEG_INFINITY, f32::max);
        let span = max_dot - min_dot;
        let (fast, slow) = self.options.decay;
        for i in 0..4 {
            if dx[i] == 0.0 && dy[i] == 0.0 {
                continue;
            }
            let decay = if span == 0.0 {
                slow
            } else {
                slow + (fast - slow) * (dot[i] - min_dot) / span
            };
            let step = if decay > 0.0 {
                1.0 - (-10.0 * dt / decay).exp2()
            } else {
                1.0
            };
            self.corner_x[i] = f32::mul_add(dx[i], step, self.corner_x[i]);
            self.corner_y[i] = f32::mul_add(dy[i], step, self.corner_y[i]);
        }
    }

    fn update_opacity(&mut self, now: Instant) {
        let dt = self
            .opacity_at
            .map(|at| now.saturating_duration_since(at).as_secs_f32())
            .unwrap_or(0.0);
        self.opacity_at = Some(now);
        let rate = self.options.decay.1;
        if !(rate > 0.0) {
            self.opacity = if self.cursor.is_some() { 1.0 } else { 0.0 };
        } else if self.cursor.is_some() {
            self.opacity = (self.opacity + dt / rate).min(1.0);
        } else {
            self.opacity = (self.opacity - dt / rate).max(0.0);
        }
    }

    /// The trail keeps animating while any corner is at least half a pixel
    /// from its target, Kitty's settle threshold.
    fn update_needs_render(&mut self) {
        let threshold_x = 0.5 / self.surface[0];
        let threshold_y = 0.5 / self.surface[1];
        self.needs_render = (0..4).any(|i| {
            (self.edge_x[CORNER_X[i]] - self.corner_x[i]).abs() >= threshold_x
                || (self.edge_y[CORNER_Y[i]] - self.corner_y[i]).abs() >= threshold_y
        });
        if !self.needs_render {
            self.snap_corners();
        }
    }

    fn quad(&self) -> Option<TrailQuad> {
        // Only a moving trail is visible: once settled, the quad collapses
        // behind the masked cursor rectangle.
        if !self.has_geometry || !self.needs_render || self.opacity <= 0.0 {
            return None;
        }
        let [w, h] = self.surface;
        let corners = std::array::from_fn(|i| [self.corner_x[i] * w, self.corner_y[i] * h]);
        Some(TrailQuad {
            corners,
            // The animation target may lag the drawn cursor during debounce.
            // An empty mask lets a hidden cursor's trail fade unobstructed.
            cursor_rect: self.cursor.unwrap_or([-1.0; 4]),
            color: self.color.map(|c| f32::from(c) / 255.0),
            opacity: self.opacity,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SURFACE: [f32; 2] = [800.0, 600.0];
    const CELL: [f32; 2] = [10.0, 20.0];

    fn frame(x: f32, y: f32, positioned: u64) -> TrailFrame {
        TrailFrame {
            surface: SURFACE,
            cell: CELL,
            cursor: Some([
                x * CELL[0],
                y * CELL[1],
                (x + 1.0) * CELL[0],
                (y + 1.0) * CELL[1],
            ]),
            cursor_color: [0xFF, 0xFF, 0xFF],
            positioned_by_client: positioned,
        }
    }

    fn trail() -> CursorTrail {
        CursorTrail::new(CursorTrailOptions {
            stationary: Duration::from_millis(5),
            ..CursorTrailOptions::default()
        })
    }

    fn at(base: Instant, ms: u64) -> Instant {
        base + Duration::from_millis(ms)
    }

    #[test]
    fn disabled_by_default() {
        let mut trail = CursorTrail::new(CursorTrailOptions::default());
        let now = Instant::now();
        assert_eq!(trail.update(&frame(0.0, 0.0, 0), now), None);
        assert_eq!(trail.next_wakeup(now), None);
    }

    #[test]
    fn first_observation_snaps_without_a_trail() {
        let mut trail = trail();
        let t0 = Instant::now();
        assert_eq!(trail.update(&frame(10.0, 5.0, 0), t0), None);
        assert_eq!(trail.next_wakeup(t0), None);
    }

    #[test]
    fn moves_within_the_threshold_snap() {
        let mut trail = trail();
        let t0 = Instant::now();
        trail.update(&frame(10.0, 5.0, 0), t0);
        assert_eq!(trail.update(&frame(12.0, 5.0, 0), at(t0, 500)), None);
        assert_eq!(trail.next_wakeup(at(t0, 500)), None);
    }

    #[test]
    fn a_long_jump_animates_and_settles() {
        let mut trail = trail();
        let t0 = Instant::now();
        trail.update(&frame(0.0, 0.0, 0), t0);

        // The first frame after idle accepts the target with dt = 0.
        let first = trail.update(&frame(40.0, 20.0, 0), at(t0, 500)).unwrap();
        assert_eq!(first.cursor_rect, [400.0, 400.0, 410.0, 420.0]);
        assert_eq!(first.corners[3], [0.0, 0.0]);
        assert_eq!(trail.next_wakeup(at(t0, 500)), Some(Wakeup::Frame));

        // Leading corners close in faster than trailing ones.
        let second = trail.update(&frame(40.0, 20.0, 0), at(t0, 516)).unwrap();
        let leading = second.corners[1];
        let trailing = second.corners[3];
        assert!(leading[0] > trailing[0] && leading[1] > trailing[1]);

        let mut now = 516;
        while trail.next_wakeup(at(t0, now)) == Some(Wakeup::Frame) {
            now += 16;
            trail.update(&frame(40.0, 20.0, 0), at(t0, now));
            assert!(now < 5_000, "the trail never settled");
        }
        assert_eq!(trail.update(&frame(40.0, 20.0, 0), at(t0, now + 16)), None);
    }

    #[test]
    fn terminal_handoff_preserves_corners_with_different_font_metrics() {
        let mut trail = trail();
        let t0 = Instant::now();
        let source = frame(4.0, 5.0, 7);
        trail.update(&source, t0);

        let mut target = frame(40.0, 20.0, 1);
        target.cell = [12.0, 24.0];
        let switch = at(t0, 500);
        let first = trail.retarget_terminal(&target, switch).unwrap();
        assert_eq!(first.corners[3], [40.0, 100.0]);
        assert_eq!(first.cursor_rect, target.cursor.unwrap());
        assert_eq!(trail.next_wakeup(switch), Some(Wakeup::Frame));

        let second = trail.update(&target, at(t0, 516)).unwrap();
        assert!(second.corners[3][0] > first.corners[3][0]);
        let reverse = trail.retarget_terminal(&source, at(t0, 516)).unwrap();
        assert_eq!(reverse.corners, second.corners);
        assert_eq!(reverse.cursor_rect, source.cursor.unwrap());
    }

    #[test]
    fn terminal_handoff_does_not_draw_from_a_hidden_cursor_or_after_resize() {
        let mut trail = trail();
        let t0 = Instant::now();
        let source = frame(4.0, 5.0, 0);
        trail.update(&source, t0);
        let mut target = frame(40.0, 20.0, 1);
        target.cursor = None;
        assert_eq!(trail.retarget_terminal(&target, at(t0, 500)), None);
        assert_eq!(trail.next_wakeup(at(t0, 500)), None);
        assert_eq!(trail.retarget_terminal(&source, at(t0, 600)), None);
        let resized = TrailFrame {
            surface: [1000.0, 600.0],
            ..frame(40.0, 20.0, 1)
        };
        assert_eq!(trail.retarget_terminal(&resized, at(t0, 700)), None);
        assert_eq!(trail.next_wakeup(at(t0, 700)), None);
    }

    #[test]
    fn client_positioning_debounces_the_retarget() {
        let mut trail = trail();
        let t0 = Instant::now();
        trail.update(&frame(0.0, 0.0, 0), t0);

        // A CUP moves the cursor; the trail waits out the stationary time.
        assert_eq!(trail.update(&frame(40.0, 20.0, 1), at(t0, 500)), None);
        assert_eq!(
            trail.next_wakeup(at(t0, 500)),
            Some(Wakeup::At(at(t0, 505)))
        );
        assert!(trail.update(&frame(40.0, 20.0, 1), at(t0, 505)).is_some());
    }

    #[test]
    fn continuous_client_positioning_retargets_to_the_latest_visible_cursor() {
        let mut trail = trail();
        let t0 = Instant::now();
        trail.update(&frame(0.0, 0.0, 0), t0);
        // A TUI can issue CUP even on a repaint that leaves the cursor in place.
        trail.update(&frame(0.0, 0.0, 1), at(t0, 498));
        assert_eq!(trail.next_wakeup(at(t0, 498)), None);
        assert_eq!(trail.update(&frame(3.0, 0.0, 2), at(t0, 500)), None);
        assert_eq!(trail.update(&frame(4.0, 0.0, 3), at(t0, 503)), None);
        assert_eq!(
            trail.next_wakeup(at(t0, 503)),
            Some(Wakeup::At(at(t0, 505)))
        );
        let latest = frame(5.0, 0.0, 4);
        let quad = trail.update(&latest, at(t0, 505)).unwrap();
        assert_eq!(quad.cursor_rect, latest.cursor.unwrap());
        assert_eq!(trail.edges(), trail.normalize(latest.cursor.unwrap()));
    }

    #[test]
    fn a_resize_drops_the_trail() {
        let mut trail = trail();
        let t0 = Instant::now();
        trail.update(&frame(0.0, 0.0, 0), t0);
        assert!(trail.update(&frame(40.0, 20.0, 0), at(t0, 500)).is_some());

        let mut resized = frame(40.0, 20.0, 0);
        resized.surface = [1000.0, 700.0];
        assert_eq!(trail.update(&resized, at(t0, 516)), None);
    }

    #[test]
    fn reset_discards_the_previous_panes_pending_debounce() {
        let mut trail = trail();
        let t0 = Instant::now();
        trail.update(&frame(0.0, 0.0, 9), t0);
        trail.update(&frame(40.0, 20.0, 10), at(t0, 500));
        assert_eq!(
            trail.next_wakeup(at(t0, 500)),
            Some(Wakeup::At(at(t0, 505)))
        );

        trail.reset();
        assert_eq!(trail.update(&frame(60.0, 20.0, 2), at(t0, 501)), None);
        assert_eq!(trail.next_wakeup(at(t0, 501)), None);
    }

    #[test]
    fn an_active_trail_masks_the_drawn_cursor_during_debounce() {
        let mut trail = trail();
        let t0 = Instant::now();
        trail.update(&frame(0.0, 0.0, 0), t0);
        trail.update(&frame(40.0, 20.0, 0), at(t0, 500));

        let next = frame(5.0, 2.0, 1);
        let quad = trail.update(&next, at(t0, 501)).unwrap();
        assert_eq!(quad.cursor_rect, next.cursor.unwrap());
    }

    #[test]
    fn zero_decay_never_leaves_a_one_frame_ghost() {
        let mut trail = CursorTrail::new(CursorTrailOptions {
            decay: (0.0, 0.0),
            ..CursorTrailOptions::enabled_default()
        });
        let t0 = Instant::now();
        trail.update(&frame(0.0, 0.0, 0), t0);
        assert_eq!(trail.update(&frame(40.0, 20.0, 0), at(t0, 500)), None);
        assert_eq!(trail.next_wakeup(at(t0, 500)), None);
    }

    #[test]
    fn parses_option_values() {
        assert_eq!(parse_decay("0.1 0.4"), Some((0.1, 0.4)));
        assert_eq!(parse_decay("0.3,0.2"), Some((0.3, 0.3)));
        assert_eq!(parse_decay("0.1"), None);
        assert_eq!(parse_decay("-1 0.4"), None);
        assert_eq!(parse_start_threshold("2"), Some((2, 2)));
        assert_eq!(parse_start_threshold("1 3"), Some((1, 3)));
        assert_eq!(parse_start_threshold("x"), None);
        assert_eq!(parse_color("none"), Some(None));
        assert_eq!(parse_color("#ff8000"), Some(Some([0xFF, 0x80, 0x00])));
        assert_eq!(parse_color("red"), None);
    }
}
