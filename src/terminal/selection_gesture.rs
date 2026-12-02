//! Gesture-based terminal text selection for one pointer stream: press, drag,
//! release, autoscroll, and pressure/deep-press selection.
//!
//! This is a port of `src/terminal/SelectionGesture.zig`.
//!
//! This type owns only the state required to interpret a gesture. It does not
//! modify the terminal selection directly, except for scrolling the viewport
//! during [`SelectionGesture::autoscroll_tick`]. The caller feeds platform
//! events into this type and applies the returned [`Selection`] to the active
//! screen when appropriate.
//!
//! A typical single-click drag flow looks like this:
//!
//! ```text
//! let selection = gesture.press(&mut terminal, event);
//! terminal.screens.active_mut().select(selection);
//! if let Some(selection) = gesture.drag(&mut terminal, drag) {
//!     terminal.screens.active_mut().select(Some(selection));
//! }
//! gesture.release(&terminal, release);
//! ```
//!
//! Double- and triple-click gestures use the same event flow. Repeated presses
//! inside [`Press::repeat_interval`] and within [`Press::max_distance`]
//! increment the internal click count up to three. [`Press::behaviors`] maps
//! single-, double-, and triple-clicks to behavior. By default, a single press
//! returns `None` to clear any existing selection, a double-click returns a word
//! selection, and a triple-click returns a line selection. Drags use the
//! behavior selected by the corresponding press. A new press that is too late,
//! too far away, or on another active screen starts a new single-click gesture.
//!
//! # Resetting and lifetime
//!
//! [`SelectionGesture::release`] ends the active drag/autoscroll phase but
//! intentionally preserves enough state for a subsequent press to become a
//! double- or triple-click. Call [`SelectionGesture::reset`] when the gesture is
//! cancelled rather than released normally, or when another subsystem takes
//! ownership of pointer input. Examples include enabling mouse reporting for an
//! application, losing pointer/button state, destroying the surface, switching
//! to a mode that must not continue text selection, or otherwise abandoning the
//! current click sequence. Call [`SelectionGesture::deinit`] once before
//! discarding the gesture object so any tracked click pin is released.
//!
//! # Terminal and screen changes
//!
//! The initial press pin is tracked in the active screen's [`PageList`], so
//! normal terminal output and viewport scrolling can move rows without making
//! the gesture immediately stale. Selection results are computed against the
//! current terminal contents at the time of each call. For example, a
//! double-click drag selects word boundaries from the screen as it exists during
//! [`SelectionGesture::drag`], not from a snapshot captured at press time.
//!
//! The tracked pin is tied to both a [`Key`] and that screen's generation. If
//! the active screen changes, or a screen is removed/recycled,
//! [`SelectionGesture::validated_left_click_pin`] returns `None` and drag-style
//! operations stop producing selections. [`SelectionGesture::autoscroll_tick`]
//! treats this as cancellation and calls [`SelectionGesture::reset`] so callers
//! can stop their timers. This avoids exposing pins from inactive or freed
//! screens, but it does not make a historical snapshot of terminal data.
//!
//! # Concurrency
//!
//! `SelectionGesture` is not concurrency safe. It has mutable gesture state and
//! mutates/tracks pins inside the terminal page list without taking locks. The
//! caller must serialize all calls that touch the same gesture and terminal,
//! typically by holding the same terminal/renderer mutex used for other screen
//! mutations. Do not call [`SelectionGesture::press`],
//! [`SelectionGesture::drag`], [`SelectionGesture::release`],
//! [`SelectionGesture::reset`], [`SelectionGesture::deinit`], or
//! [`SelectionGesture::autoscroll_tick`] concurrently with each other or with
//! unrelated terminal mutations unless the caller provides that synchronization.
//!
//! # Divergence from Ghostty
//!
//! - Timestamps are the monotonic millisecond [`Timestamp`] newtype instead of
//!   `std.Io.Timestamp`. [`Press::repeat_interval`] is therefore expressed in
//!   milliseconds as well.
//! - Upstream stores a `*Pin` in `left_click_pin`. The Rust port stores the
//!   tracked [`PinId`] slot because [`PageList::track_pin`] returns an id;
//!   [`SelectionGesture::validated_left_click_pin`] resolves it to a [`Pin`].
//! - [`SelectionGesture::press`] is infallible (`Option<Selection>` instead of
//!   `Allocator.Error!?Selection`) because [`PageList::track_pin`] cannot fail.
//! - `Drag.Geometry` is the module-level [`Geometry`] because Rust does not
//!   allow associated structs in inherent impls.
//! - [`SelectionGesture::deinit`] clears the tracked-pin slot after untracking.
//!   Upstream leaves the soon-to-be-discarded pointer in place.
//! - [`SelectionGesture::reset`], [`SelectionGesture::deinit`], and pin
//!   tracking take `&mut Terminal`; read-only operations take `&Terminal` or
//!   `&ScreenSet`.
//! - The tests replace `std.Io.Timestamp.now` with explicit [`Timestamp`]
//!   values so the click-count tests do not depend on wall-clock timing.

use std::cmp::Ordering;

use super::pagelist::{PageList, Pin, PinId};
use super::point::{Coordinate, Point};
use super::screen::{Screen, SelectLine};
use super::screen_set::{Key, ScreenSet};
use super::selection::Selection;
use super::terminal::{ScrollViewport, Terminal};

/// A monotonic timestamp in milliseconds.
///
/// This replaces `std.Io.Timestamp`. Only forward differences matter to the
/// click-count logic; backwards timestamps reset the repeat sequence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub struct Timestamp(u64);

impl Timestamp {
    /// Create a timestamp from a millisecond value.
    pub const fn from_millis(millis: u64) -> Self {
        Self(millis)
    }

    /// The timestamp as milliseconds.
    pub const fn as_millis(self) -> u64 {
        self.0
    }
}

/// SelectionGesture manages gesture-based terminal text selection for one
/// pointer stream.
pub struct SelectionGesture {
    /// The tracked pin of the initial left click, if any.
    ///
    /// Upstream stores a `*Pin`; this is the page-list slot identity returned by
    /// [`PageList::track_pin`].
    pub left_click_pin: Option<PinId>,

    /// The screen that the tracked pin belongs to.
    pub left_click_screen: Key,

    /// The generation of `left_click_screen` when the pin was tracked.
    pub left_click_screen_generation: usize,

    /// The count of clicks, used to detect double and triple clicks.
    ///
    /// The left click time was the last time the left click was done, if the
    /// caller could provide one. If this is `None` then we only support single
    /// clicks.
    pub left_click_count: u8,

    /// The time of the last press, if the caller provided one.
    pub left_click_time: Option<Timestamp>,

    /// The selection behavior chosen for the active left-click gesture.
    pub left_click_behavior: Behavior,

    /// The starting x position of the left click.
    ///
    /// If scrolling occurs, these point to different cells, but remain stable
    /// relative to the surface.
    pub left_click_xpos: f64,

    /// The starting y position of the left click.
    pub left_click_ypos: f64,

    /// True once the active left-click gesture has moved away from the initially
    /// pressed cell.
    ///
    /// This is reset on every press that starts or continues a multi-click
    /// sequence, and is left available for callers to inspect while handling the
    /// corresponding release.
    pub left_click_dragged: bool,

    /// The current autoscroll state for the active left-click drag gesture.
    pub left_drag_autoscroll: Autoscroll,
}

impl SelectionGesture {
    /// Create a gesture with no active click sequence.
    pub const fn init() -> Self {
        Self {
            left_click_pin: None,
            left_click_screen: Key::Primary,
            left_click_screen_generation: 0,
            left_click_count: 0,
            left_click_time: None,
            left_click_behavior: Behavior::Cell,
            left_click_xpos: 0.0,
            left_click_ypos: 0.0,
            left_click_dragged: false,
            left_drag_autoscroll: Autoscroll::None,
        }
    }

    /// Release the tracked click pin.
    ///
    /// Call this once before discarding the gesture so per-screen best practices
    /// around tracked pins are maintained.
    pub fn deinit(&mut self, t: &mut Terminal) {
        self.untrack_pin(t);
    }

    /// Reset any active gesture state and untrack the tracked click pin.
    ///
    /// Use this for cancellation/abandonment, not for the ordinary left-button
    /// release path. [`SelectionGesture::release`] deliberately keeps the last
    /// press time/count so a following press can become a double- or
    /// triple-click; `reset` clears that sequence and makes the next press a
    /// fresh single click.
    pub fn reset(&mut self, t: &mut Terminal) {
        self.left_click_count = 0;
        self.left_click_time = None;
        self.left_click_behavior = Behavior::Cell;
        self.left_click_dragged = false;
        self.left_drag_autoscroll = Autoscroll::None;
        self.untrack_pin(t);
    }

    /// Return the tracked left-click pin only if it still belongs to the current
    /// active screen instance.
    ///
    /// This validates the screen key, generation, and whether the anchor row
    /// still exists, so a stale pin is never exposed to callers. A
    /// `None` result means callers should treat the in-progress gesture as
    /// temporarily or permanently unable to produce a selection.
    pub fn validated_left_click_pin(&self, screens: &ScreenSet) -> Option<Pin> {
        let id = self.left_click_pin?;
        if self.left_click_screen != screens.active_key() {
            return None;
        }
        if screens.generation(self.left_click_screen) != self.left_click_screen_generation {
            return None;
        }
        let screen = screens.get(self.left_click_screen)?;
        let pin = screen.pages.pin_get(id);
        (!pin.garbage).then_some(pin)
    }

    /// Record a press event and return the standard selection for this click.
    ///
    /// If this press continues the existing click sequence, the click count is
    /// incremented up to three and the original anchor pin is kept. Otherwise,
    /// the previous gesture state is cleared and this press becomes the new
    /// anchor. The returned selection is untracked and represents the standard
    /// terminal click behavior for the resulting click count. The caller is
    /// responsible for applying it to the screen, usually with
    /// [`Screen::select`], and for arranging any copy-on-select behavior.
    pub fn press(&mut self, t: &mut Terminal, p: Press<'_>) -> Option<Selection> {
        if self.left_click_count > 0 && self.press_repeat(t, p).is_ok() {
            return self.press_selection(t.screens.active_mut(), p);
        }

        // Initial click or the repeat failed for some reason such as the
        // subsequent click being too far away.
        self.press_initial(t, p);
        self.press_selection(t.screens.active_mut(), p)
    }

    /// Record a drag event and return the current untracked drag selection.
    ///
    /// The returned selection is untracked and represents the best selection for
    /// the terminal contents at the time of this call. A `None` result means
    /// either there is no active selection gesture, the original press is no
    /// longer valid for the active screen, or the drag has not crossed the
    /// threshold required to select a cell.
    ///
    /// This method also updates [`SelectionGesture::left_click_dragged`] and
    /// [`SelectionGesture::left_drag_autoscroll`].
    pub fn drag(&mut self, t: &mut Terminal, d: Drag<'_>) -> Option<Selection> {
        // If we aren't currently clicked then we don't do any dragging behavior.
        if self.left_click_count == 0 {
            debug_assert_eq!(self.left_drag_autoscroll, Autoscroll::None);
            return None;
        }

        // Get our click pin. We get a validated pin because if our screen
        // changed out from under us then we aren't actually clicking anymore.
        let click_pin = self.validated_left_click_pin(&t.screens)?;
        if !d.pin.eql(click_pin) {
            self.left_click_dragged = true;
        }

        // Determine if we should autoscroll. If our drag position is above the
        // top, we go up. If its below the bottom we go down.
        let max_y = f64::from(d.geometry.screen_height);
        self.left_drag_autoscroll = if d.ypos <= AUTOSCROLL_BUFFER {
            Autoscroll::Up
        } else if d.ypos > max_y - AUTOSCROLL_BUFFER {
            Autoscroll::Down
        } else {
            Autoscroll::None
        };

        let selection = match self.left_click_behavior {
            Behavior::Cell => drag_selection(
                click_pin,
                d.pin,
                pixel_from_float(self.left_click_xpos),
                pixel_from_float(d.xpos),
                d.rectangle,
                d.geometry,
                &t.screens.active().pages,
            ),
            Behavior::Word => drag_selection_word(
                t.screens.active_mut(),
                click_pin,
                d.pin,
                d.word_boundary_codepoints,
            ),
            Behavior::Line => drag_selection_line(t.screens.active_mut(), click_pin, d.pin),
            Behavior::Output => drag_selection_output(t.screens.active_mut(), click_pin, d.pin),
        };

        // Same-cell cell selections can still become real selections when the
        // drag crosses the within-cell threshold. Treat those as drags so
        // callers don't also process click-only actions such as opening links.
        if self.left_click_behavior == Behavior::Cell && selection.is_some() {
            self.left_click_dragged = true;
        }

        selection
    }

    /// Record a selection autoscroll tick for the active left-click drag
    /// gesture.
    ///
    /// This scrolls the viewport in the active autoscroll direction and then
    /// continues the drag at the provided viewport position. The viewport
    /// position is resolved to a pin after scrolling so the drag applies to the
    /// row now under the pointer.
    ///
    /// This always scrolls the viewport by exactly one row in the current
    /// autoscroll direction.
    pub fn autoscroll_tick(
        &mut self,
        t: &mut Terminal,
        tick: AutoscrollTick<'_>,
    ) -> Option<Selection> {
        if self.left_click_count == 0 {
            debug_assert_eq!(self.left_drag_autoscroll, Autoscroll::None);
            return None;
        }

        let delta: isize = match self.left_drag_autoscroll {
            Autoscroll::None => return None,
            Autoscroll::Up => -1,
            Autoscroll::Down => 1,
        };

        // If our click pin no longer belongs to the active screen, the gesture
        // is no longer valid. Stop it so callers can stop their autoscroll timer
        // without clearing the current selection as if this were a real drag.
        if self.validated_left_click_pin(&t.screens).is_none() {
            self.reset(t);
            return None;
        }

        t.scroll_viewport(ScrollViewport::Delta(delta));

        let pin = t
            .screens
            .active()
            .pages
            .pin(Point::Viewport(tick.viewport))?;
        self.drag(
            t,
            Drag {
                pin,
                xpos: tick.xpos,
                ypos: tick.ypos,
                rectangle: tick.rectangle,
                word_boundary_codepoints: tick.word_boundary_codepoints,
                geometry: tick.geometry,
            },
        )
    }

    /// Record a deep press event for the active left-click gesture.
    ///
    /// A deep press is a force/pressure activation while the primary pointer is
    /// already down. It selects the word under the original press, then consumes
    /// the gesture so further cursor movement while the button remains pressed
    /// does not drag or autoscroll the selection.
    pub fn deep_press(&mut self, t: &mut Terminal, p: DeepPress<'_>) -> Option<Selection> {
        let click_pin = self.validated_left_click_pin(&t.screens)?;
        let sel = t
            .screens
            .active_mut()
            .select_word(click_pin, p.word_boundary_codepoints);

        self.left_click_count = 0;
        self.left_click_time = None;
        self.left_click_behavior = Behavior::Cell;
        self.left_click_dragged = true;
        self.left_drag_autoscroll = Autoscroll::None;
        self.untrack_pin(t);

        sel
    }

    /// Record a release event for the active left-click gesture.
    ///
    /// This stops autoscroll and updates [`SelectionGesture::left_click_dragged`],
    /// but it does not clear the click count or time. Keeping that state is what
    /// lets the next nearby press become a double- or triple-click.
    pub fn release(&mut self, t: &Terminal, r: Release) {
        if self.left_click_count == 0 {
            debug_assert_eq!(self.left_drag_autoscroll, Autoscroll::None);
            return;
        }

        if let Some(release_pin) = r.pin {
            if let Some(click_pin) = self.validated_left_click_pin(&t.screens) {
                if !release_pin.eql(click_pin) {
                    self.left_click_dragged = true;
                }
            } else {
                // If the original anchor is no longer valid, conservatively
                // treat this as a drag/cancelled click so callers don't perform
                // click-only actions on a different or recycled screen.
                self.left_click_dragged = true;
            }
        } else {
            self.left_click_dragged = true;
        }
        self.left_drag_autoscroll = Autoscroll::None;
    }

    fn press_initial(&mut self, t: &mut Terminal, p: Press<'_>) {
        // Setup our pin first, reusing our existing pin if we can.
        if let Some(id) = self.left_click_pin {
            debug_assert_eq!(self.left_click_screen, t.screens.active_key());
            debug_assert_eq!(
                self.left_click_screen_generation,
                t.screens.generation(t.screens.active_key())
            );
            *t.screens.active_mut().pages.pin_mut(id) = p.pin;
        } else {
            let key = t.screens.active_key();
            let generation = t.screens.generation(key);
            let id = t.screens.active_mut().pages.track_pin(p.pin);
            self.left_click_pin = Some(id);
            self.left_click_screen = key;
            self.left_click_screen_generation = generation;
        }

        self.left_click_count = 1;
        self.left_click_behavior = p.behaviors[0];
        self.left_click_xpos = p.xpos;
        self.left_click_ypos = p.ypos;
        self.left_click_time = p.time;
        self.left_click_dragged = false;
        self.left_drag_autoscroll = Autoscroll::None;
    }

    fn press_repeat(&mut self, t: &mut Terminal, p: Press<'_>) -> Result<(), PressRequiresReset> {
        let result = self.press_repeat_inner(t, p);
        if result.is_err() {
            // This mirrors upstream's `errdefer`: a failed repeat clears the
            // sequence and releases the tracked pin so the next press is fresh.
            self.left_click_count = 0;
            self.left_click_behavior = Behavior::Cell;
            self.untrack_pin(t);
        }
        result
    }

    fn press_repeat_inner(&mut self, t: &Terminal, p: Press<'_>) -> Result<(), PressRequiresReset> {
        // If too much time has passed then we always reset.
        let time = p.time.ok_or(PressRequiresReset)?;
        let prev_time = self.left_click_time.ok_or(PressRequiresReset)?;
        let since = time_since(time, prev_time).ok_or(PressRequiresReset)?;
        if since > p.repeat_interval {
            return Err(PressRequiresReset);
        }

        // If the click is too far away from the initial click we can't continue.
        let dx = p.xpos - self.left_click_xpos;
        let dy = p.ypos - self.left_click_ypos;
        let distance = dx.hypot(dy);
        if distance > p.max_distance {
            return Err(PressRequiresReset);
        }

        // An inactive, recycled, or erased anchor cannot continue a click sequence.
        self.validated_left_click_pin(&t.screens)
            .ok_or(PressRequiresReset)?;

        self.left_click_time = Some(time);
        self.left_click_dragged = false;
        self.left_drag_autoscroll = Autoscroll::None;
        self.left_click_count = (self.left_click_count + 1).min(3);
        self.left_click_behavior = p.behaviors[usize::from(self.left_click_count - 1)];
        Ok(())
    }

    fn press_selection(&self, screen: &mut Screen, p: Press<'_>) -> Option<Selection> {
        match self.left_click_behavior {
            Behavior::Cell => None,
            Behavior::Word => screen.select_word(p.pin, p.word_boundary_codepoints),
            Behavior::Line => screen.select_line(SelectLine::new(p.pin)),
            Behavior::Output => screen.select_output(p.pin),
        }
    }

    fn untrack_pin(&mut self, t: &mut Terminal) {
        // Can't untrack unless we have a pin.
        let Some(id) = self.left_click_pin.take() else {
            return;
        };

        // If the generation changed our pin is already invalid.
        if t.screens.generation(self.left_click_screen) != self.left_click_screen_generation {
            return;
        }

        // If we can't get a screen then its already freed.
        if let Some(screen) = t.screens.get_mut(self.left_click_screen) {
            screen.pages.untrack_pin(id);
        }
    }
}

impl Default for SelectionGesture {
    fn default() -> Self {
        Self::init()
    }
}

/// The direction that selection dragging should autoscroll the viewport.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Autoscroll {
    /// No autoscroll.
    None,
    /// Scroll toward the top of the viewport.
    Up,
    /// Scroll toward the bottom of the viewport.
    Down,
}

/// The selection behavior for a click and subsequent drag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Behavior {
    /// Cell-granular drag selection. Press returns `None` to clear selection.
    Cell,
    /// Word selection on press and word-granular drag selection.
    Word,
    /// Line selection on press and line-granular drag selection.
    Line,
    /// Semantic command output selection on press and drag.
    Output,
}

/// Standard terminal selection behavior for single-, double-, and triple-clicks.
///
/// A single click uses cell behavior, which returns `None` on press so callers
/// can clear any existing selection and then drag by cell. A double-click selects
/// and drags by word. A triple-click selects and drags by line.
pub const DEFAULT_BEHAVIORS: [Behavior; 3] = [Behavior::Cell, Behavior::Word, Behavior::Line];

/// Distance from the top or bottom surface edge, in pixels, where dragging
/// should request autoscroll.
///
/// This preserves the historical 1px buffer used so fullscreen-edge drags can
/// still trigger autoscroll.
const AUTOSCROLL_BUFFER: f64 = 1.0;

/// A press event.
#[derive(Debug, Clone, Copy)]
pub struct Press<'a> {
    /// The time when the press event occurred.
    ///
    /// Prefer a monotonic timer; backwards timestamps reset the repeat sequence.
    /// This can be `None` if the caller can't provide one, in which case only
    /// single clicks are supported.
    pub time: Option<Timestamp>,

    /// The cell where the click was.
    ///
    /// [`SelectionGesture::press`] stores a tracked copy of this pin. The caller
    /// does not need to keep `pin` alive after the call returns, but the pin must
    /// belong to the terminal's active screen when passed in.
    pub pin: Pin,

    /// The x value of the click relative to the surface with (0,0) being
    /// top-left.
    ///
    /// This is used for distance detection for multi-clicks so double/triple
    /// clicks too far away from each other reset the click count, as well as for
    /// more accurate drag behaviors.
    pub xpos: f64,

    /// The y value of the click relative to the surface with (0,0) being
    /// top-left.
    pub ypos: f64,

    /// Maximum distance a click can be from the original click to register as a
    /// repeat. If uncertain, set this to the cell width.
    pub max_distance: f64,

    /// The maximum interval in milliseconds that a press is considered a repeat,
    /// e.g. to record double/triple clicks.
    pub repeat_interval: u64,

    /// The codepoints that delimit words for double-click selection.
    pub word_boundary_codepoints: &'a [u32],

    /// Selection behaviors for single-, double-, and triple-clicks.
    pub behaviors: &'a [Behavior; 3],
}

/// A drag event.
#[derive(Debug, Clone, Copy)]
pub struct Drag<'a> {
    /// The cell where the current drag position is.
    ///
    /// This is used synchronously to calculate the selection and is not tracked.
    pub pin: Pin,

    /// The x value of the drag relative to the surface with (0,0) being
    /// top-left.
    pub xpos: f64,

    /// The y value of the drag relative to the surface with (0,0) being
    /// top-left.
    pub ypos: f64,

    /// True if the current drag should produce a rectangular selection.
    pub rectangle: bool,

    /// The codepoints that delimit words for double-click drag selection.
    pub word_boundary_codepoints: &'a [u32],

    /// Geometry required for selection threshold and autoscroll calculations.
    pub geometry: Geometry,
}

/// Geometry required for selection threshold and autoscroll calculations.
///
/// This is `Drag.Geometry` upstream. Rust does not allow associated structs in
/// inherent impls, so it lives at module scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Geometry {
    /// The number of columns in the rendered terminal grid.
    pub columns: u32,

    /// The width of one terminal cell in surface pixels.
    pub cell_width: u32,

    /// The left padding before the terminal grid begins, in surface pixels.
    pub padding_left: u32,

    /// The height of the rendered terminal surface in surface pixels.
    pub screen_height: u32,
}

/// An autoscroll tick.
#[derive(Debug, Clone, Copy)]
pub struct AutoscrollTick<'a> {
    /// The viewport cell where the current drag position is.
    ///
    /// This is resolved after the viewport is scrolled so the selection tracks
    /// the newly visible row under the pointer.
    pub viewport: Coordinate,

    /// The x value of the drag relative to the surface with (0,0) being
    /// top-left.
    pub xpos: f64,

    /// The y value of the drag relative to the surface with (0,0) being
    /// top-left.
    pub ypos: f64,

    /// True if the current drag should produce a rectangular selection.
    pub rectangle: bool,

    /// The codepoints that delimit words for double-click drag selection.
    pub word_boundary_codepoints: &'a [u32],

    /// Geometry required for selection threshold and autoscroll calculations.
    pub geometry: Geometry,
}

/// A pressure-based activation during an existing left-click gesture.
///
/// This is the terminal gesture model for platform features such as macOS force
/// click / deep click on pressure-sensitive trackpads. It is not a distinct
/// mouse button and it is not part of the normal single/double/triple click
/// count sequence; it can only occur after a left press is already active.
#[derive(Debug, Clone, Copy)]
pub struct DeepPress<'a> {
    /// The codepoints that delimit words for the word selection produced by the
    /// deep press.
    pub word_boundary_codepoints: &'a [u32],
}

/// A release event.
#[derive(Debug, Clone, Copy)]
pub struct Release {
    /// The cell where the release occurred, if the release position mapped to a
    /// valid cell.
    ///
    /// This is used synchronously to update gesture state and is not tracked.
    pub pin: Option<Pin>,
}

/// Why a repeat press cannot extend the current click sequence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PressRequiresReset;

/// Return the elapsed time in milliseconds, or `None` if time went backwards.
const fn time_since(time: Timestamp, prev_time: Timestamp) -> Option<u64> {
    time.0.checked_sub(prev_time.0)
}

/// Convert a caller-provided floating-point position to a pixel coordinate.
///
/// Negative and NaN values clamp to the origin, matching the drag behavior
/// outside the left edge of the surface. Positive infinity and oversized
/// coordinates saturate.
fn pixel_from_float(value: f64) -> u32 {
    if value.is_nan() || value <= 0.0 {
        return 0;
    }

    let max = f64::from(u32::MAX);
    if value >= max {
        return u32::MAX;
    }
    value as u32
}

/// Build a line selection that keeps the untrimmed range.
const fn select_line_untrimmed(pin: Pin) -> SelectLine<'static> {
    SelectLine {
        pin,
        whitespace: None,
        semantic_prompt_boundary: true,
    }
}

/// Calculates the appropriate selection given pins and pixel x positions for the
/// click point and the drag point, as well as selection mode and geometry.
fn drag_selection(
    click_pin: Pin,
    drag_pin: Pin,
    click_x: u32,
    drag_x: u32,
    rectangle_selection: bool,
    geometry: Geometry,
    pages: &PageList,
) -> Option<Selection> {
    // Explanation:
    //
    // # Normal selections
    //
    // ## Left-to-right selections
    // - The clicked cell is included if it was clicked to the left of its
    //   threshold point and the drag location is right of the threshold point.
    // - The cell under the cursor (the "drag cell") is included if the drag
    //   location is right of its threshold point.
    //
    // ## Right-to-left selections
    // - The clicked cell is included if it was clicked to the right of its
    //   threshold point and the drag location is left of the threshold point.
    // - The cell under the cursor (the "drag cell") is included if the drag
    //   location is left of its threshold point.
    //
    // # Rectangular selections
    //
    // Rectangular selections are handled similarly, except that entire columns
    // are considered rather than individual cells.

    if geometry.columns == 0 || geometry.cell_width == 0 {
        return None;
    }

    // We only include cells in the selection if the threshold point lies between
    // the start and end points of the selection. A threshold of 60% of the cell
    // width was chosen empirically because it felt good.
    let threshold_point = (f64::from(geometry.cell_width) * 0.6).round() as u32;

    // We use this to clamp the pixel positions below.
    let pixel_span = geometry.columns.saturating_mul(geometry.cell_width);
    let max_x = pixel_span - 1;

    // We need to know how far across in the cell the drag pos is, so we subtract
    // the padding and then take it modulo the cell width.
    let drag_x_frac = drag_x.saturating_sub(geometry.padding_left).min(max_x) % geometry.cell_width;

    // We figure out the fractional part of the click x position similarly.
    let click_x_frac =
        click_x.saturating_sub(geometry.padding_left).min(max_x) % geometry.cell_width;

    // Whether the click pin and drag pin are equal.
    let same_pin = drag_pin.eql(click_pin);

    // Whether or not the end point of our selection is before the start point.
    let end_before_start = if same_pin {
        drag_x_frac < click_x_frac
    } else if rectangle_selection {
        // Special handling for rectangular selections, we only use x position.
        match drag_pin.x.cmp(&click_pin.x) {
            Ordering::Equal => drag_x_frac < click_x_frac,
            Ordering::Less => true,
            Ordering::Greater => false,
        }
    } else {
        pages.pin_before(drag_pin, click_pin)
    };

    // Whether or not the click pin cell should be included in the selection.
    let include_click_cell = if end_before_start {
        click_x_frac >= threshold_point
    } else {
        click_x_frac < threshold_point
    };

    // Whether or not the drag pin cell should be included in the selection.
    let include_drag_cell = if end_before_start {
        drag_x_frac < threshold_point
    } else {
        drag_x_frac >= threshold_point
    };

    // If the click cell should be included in the selection then it's the start,
    // otherwise we get the previous or next cell to it depending on the type and
    // direction of the selection.
    let start_pin = if include_click_cell {
        click_pin
    } else if end_before_start {
        if rectangle_selection {
            pages.pin_left_clamp(click_pin, 1)
        } else {
            pages.pin_left_wrap(click_pin, 1).unwrap_or(click_pin)
        }
    } else if rectangle_selection {
        pages.pin_right_clamp(click_pin, 1)
    } else {
        pages.pin_right_wrap(click_pin, 1).unwrap_or(click_pin)
    };

    // Likewise for the end pin with the drag cell.
    let end_pin = if include_drag_cell {
        drag_pin
    } else if end_before_start {
        if rectangle_selection {
            pages.pin_right_clamp(drag_pin, 1)
        } else {
            pages.pin_right_wrap(drag_pin, 1).unwrap_or(drag_pin)
        }
    } else if rectangle_selection {
        pages.pin_left_clamp(drag_pin, 1)
    } else {
        pages.pin_left_wrap(drag_pin, 1).unwrap_or(drag_pin)
    };

    // If the click cell is the same as the drag cell and the click cell
    // shouldn't be included, or if the cells are adjacent such that the start or
    // end pin becomes the other cell, and that cell should not be included, then
    // we have no selection.
    //
    // If in rectangular selection mode, we compare columns as well.
    if (!include_click_cell && same_pin)
        || (!include_click_cell && rectangle_selection && click_pin.x == drag_pin.x)
        || (!include_click_cell && end_pin.eql(click_pin))
        || (!include_click_cell && rectangle_selection && end_pin.x == click_pin.x)
        || (!include_drag_cell && start_pin.eql(drag_pin))
        || (!include_drag_cell && rectangle_selection && start_pin.x == drag_pin.x)
    {
        return None;
    }

    Some(Selection::init(start_pin, end_pin, rectangle_selection))
}

/// Calculates the appropriate word-wise selection for a double-click drag.
fn drag_selection_word(
    screen: &mut Screen,
    click_pin: Pin,
    drag_pin: Pin,
    boundary_codepoints: &[u32],
) -> Option<Selection> {
    // Get the word closest to our starting click.
    let word_start = screen.select_word_between(click_pin, drag_pin, boundary_codepoints)?;

    // Get the word closest to our current point.
    let word_current = screen.select_word_between(drag_pin, click_pin, boundary_codepoints)?;

    let pages = &screen.pages;

    // If our current mouse position is before the starting position, then the
    // selection start is the word nearest our current position.
    Some(if pages.pin_before(drag_pin, click_pin) {
        Selection::init(word_current.start(pages), word_start.end(pages), false)
    } else {
        Selection::init(word_start.start(pages), word_current.end(pages), false)
    })
}

/// Calculates the appropriate line-wise selection for a triple-click drag.
fn drag_selection_line(screen: &mut Screen, click_pin: Pin, drag_pin: Pin) -> Option<Selection> {
    // Get the line selection under our current drag point. If the line is blank,
    // we fall back to selecting it so the selection doesn't disappear.
    let line = screen
        .select_line(SelectLine::new(drag_pin))
        .or_else(|| screen.select_line(select_line_untrimmed(drag_pin)))?;

    // Get the selection under our click point. We first try to trim whitespace if
    // we've selected a word. But if no word exists then we select the blank line.
    let mut sel = screen
        .select_line(SelectLine::new(click_pin))
        .or_else(|| screen.select_line(select_line_untrimmed(click_pin)))?;

    if screen.pages.pin_before(drag_pin, click_pin) {
        let start = line.start(&screen.pages);
        sel.set_start(&mut screen.pages, start);
    } else {
        let end = line.end(&screen.pages);
        sel.set_end(&mut screen.pages, end);
    }
    Some(sel)
}

/// Calculates the appropriate semantic-output-wise selection for an output drag.
///
/// This expands from the output block under the click point to the output block
/// under the current drag point. If the drag point is not output, keep the
/// original output selection.
fn drag_selection_output(screen: &mut Screen, click_pin: Pin, drag_pin: Pin) -> Option<Selection> {
    let mut sel = screen.select_output(click_pin)?;
    let Some(current) = screen.select_output(drag_pin) else {
        return Some(sel);
    };

    if screen.pages.pin_before(drag_pin, click_pin) {
        let start = current.start(&screen.pages);
        sel.set_start(&mut screen.pages, start);
    } else {
        let end = current.end(&screen.pages);
        sel.set_end(&mut screen.pages, end);
    }
    Some(sel)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::osc::semantic_prompt::PromptKind;
    use crate::terminal::screen::{Options as ScreenOptions, SemanticClear, SemanticContentUpdate};
    use crate::terminal::size::CellCountInt;

    const WORD_BOUNDARIES: &[u32] = &[b' ' as u32];

    fn now() -> Timestamp {
        Timestamp::from_millis(1)
    }

    fn test_term(cols: CellCountInt, rows: CellCountInt, scrollback: usize) -> Terminal {
        Terminal::init(crate::terminal::terminal::Options {
            cols,
            rows,
            max_scrollback_bytes: Some(scrollback),
            ..Default::default()
        })
        .unwrap()
    }

    fn test_press(
        t: &Terminal,
        x: CellCountInt,
        y: u32,
        time: Option<Timestamp>,
    ) -> Press<'static> {
        Press {
            time,
            pin: t
                .screens
                .active()
                .pages
                .pin(Point::Active(Coordinate::new(x, y)))
                .unwrap(),
            xpos: f64::from(x),
            ypos: f64::from(y),
            max_distance: 1.0,
            repeat_interval: u64::MAX,
            word_boundary_codepoints: &[],
            behaviors: &DEFAULT_BEHAVIORS,
        }
    }

    fn test_drag(t: &Terminal, x: CellCountInt, y: u32, xpos: f64, ypos: f64) -> Drag<'static> {
        Drag {
            pin: t
                .screens
                .active()
                .pages
                .pin(Point::Active(Coordinate::new(x, y)))
                .unwrap(),
            xpos,
            ypos,
            rectangle: false,
            word_boundary_codepoints: &[],
            geometry: Geometry {
                columns: 5,
                cell_width: 10,
                padding_left: 0,
                screen_height: 100,
            },
        }
    }

    fn test_autoscroll_tick(viewport: Coordinate, xpos: f64, ypos: f64) -> AutoscrollTick<'static> {
        AutoscrollTick {
            viewport,
            xpos,
            ypos,
            rectangle: false,
            word_boundary_codepoints: &[],
            geometry: Geometry {
                columns: 5,
                cell_width: 10,
                padding_left: 0,
                screen_height: 100,
            },
        }
    }

    fn test_pin(t: &Terminal, x: CellCountInt, y: u32) -> Pin {
        t.screens
            .active()
            .pages
            .pin(Point::Active(Coordinate::new(x, y)))
            .unwrap()
    }

    fn expect_selection(pages: &PageList, expected: Selection, actual: Selection) {
        assert!(
            expected.eql(actual, pages),
            "expected {expected:?}, got {actual:?}"
        );
    }

    /// Utility for the drag selection logic tests.
    ///
    /// Tests a click and drag on a 10x5 cell grid, x positions are given in
    /// fractional cells, e.g. 3.1 would be 10% through the cell at x = 3.
    ///
    /// NOTE: The geometry tested with has 10px wide cells, meaning only one
    /// digit after the decimal place has any meaning, e.g. 3.14 is equal to 3.1.
    ///
    /// The provided start/end coordinates are the expected start and end points
    /// of the resulting selection.
    #[allow(clippy::too_many_arguments)]
    fn test_drag_selection(
        click_x: f64,
        click_y: u32,
        drag_x: f64,
        drag_y: u32,
        start_x: CellCountInt,
        start_y: u32,
        end_x: CellCountInt,
        end_y: u32,
        rect: bool,
    ) {
        // Our screen size is 10x5 cells that are 10x20 px, with 5px padding on
        // all sides.
        let geometry = Geometry {
            columns: 10,
            cell_width: 10,
            padding_left: 5,
            screen_height: 110,
        };
        let screen = Screen::init(ScreenOptions {
            cols: 10,
            rows: 5,
            max_scrollback_bytes: Some(0),
            max_scrollback_lines: None,
        })
        .unwrap();

        let click_pin = screen
            .pages
            .pin(Point::Viewport(Coordinate::new(
                click_x.floor() as CellCountInt,
                click_y,
            )))
            .unwrap();
        let drag_pin = screen
            .pages
            .pin(Point::Viewport(Coordinate::new(
                drag_x.floor() as CellCountInt,
                drag_y,
            )))
            .unwrap();

        let cell_width_f64 = f64::from(geometry.cell_width);
        let click_x_pos = (click_x * cell_width_f64).floor() as u32 + geometry.padding_left;
        let drag_x_pos = (drag_x * cell_width_f64).floor() as u32 + geometry.padding_left;

        let start_pin = screen
            .pages
            .pin(Point::Viewport(Coordinate::new(start_x, start_y)))
            .unwrap();
        let end_pin = screen
            .pages
            .pin(Point::Viewport(Coordinate::new(end_x, end_y)))
            .unwrap();

        let actual = drag_selection(
            click_pin,
            drag_pin,
            click_x_pos,
            drag_x_pos,
            rect,
            geometry,
            &screen.pages,
        )
        .expect("expected a selection");
        expect_selection(
            &screen.pages,
            Selection::init(start_pin, end_pin, rect),
            actual,
        );
    }

    /// Like [`test_drag_selection`] but checks that the resulting selection is
    /// `None`.
    fn test_drag_selection_is_null(
        click_x: f64,
        click_y: u32,
        drag_x: f64,
        drag_y: u32,
        rect: bool,
    ) {
        // Our screen size is 10x5 cells that are 10x20 px, with 5px padding on
        // all sides.
        let geometry = Geometry {
            columns: 10,
            cell_width: 10,
            padding_left: 5,
            screen_height: 110,
        };
        let screen = Screen::init(ScreenOptions {
            cols: 10,
            rows: 5,
            max_scrollback_bytes: Some(0),
            max_scrollback_lines: None,
        })
        .unwrap();

        let click_pin = screen
            .pages
            .pin(Point::Viewport(Coordinate::new(
                click_x.floor() as CellCountInt,
                click_y,
            )))
            .unwrap();
        let drag_pin = screen
            .pages
            .pin(Point::Viewport(Coordinate::new(
                drag_x.floor() as CellCountInt,
                drag_y,
            )))
            .unwrap();

        let cell_width_f64 = f64::from(geometry.cell_width);
        let click_x_pos = (click_x * cell_width_f64).floor() as u32 + geometry.padding_left;
        let drag_x_pos = (drag_x * cell_width_f64).floor() as u32 + geometry.padding_left;

        assert!(
            drag_selection(
                click_pin,
                drag_pin,
                click_x_pos,
                drag_x_pos,
                rect,
                geometry,
                &screen.pages,
            )
            .is_none()
        );
    }

    #[test]
    fn selection_gesture_drag_selection_logic() {
        // -- LTR
        // single cell selection
        test_drag_selection(3.0, 3, 3.9, 3, 3, 3, 3, 3, false);
        // including click and drag pin cells
        test_drag_selection(3.0, 3, 5.9, 3, 3, 3, 5, 3, false);
        // including click pin cell but not drag pin cell
        test_drag_selection(3.0, 3, 5.0, 3, 3, 3, 4, 3, false);
        // including drag pin cell but not click pin cell
        test_drag_selection(3.9, 3, 5.9, 3, 4, 3, 5, 3, false);
        // including neither click nor drag pin cells
        test_drag_selection(3.9, 3, 5.0, 3, 4, 3, 4, 3, false);
        // empty selection (single cell on only left half)
        test_drag_selection_is_null(3.0, 3, 3.1, 3, false);
        // empty selection (single cell on only right half)
        test_drag_selection_is_null(3.8, 3, 3.9, 3, false);
        // empty selection (between two cells, not crossing threshold)
        test_drag_selection_is_null(3.9, 3, 4.0, 3, false);

        // -- RTL
        // single cell selection
        test_drag_selection(3.9, 3, 3.0, 3, 3, 3, 3, 3, false);
        // including click and drag pin cells
        test_drag_selection(5.9, 3, 3.0, 3, 5, 3, 3, 3, false);
        // including click pin cell but not drag pin cell
        test_drag_selection(5.9, 3, 3.9, 3, 5, 3, 4, 3, false);
        // including drag pin cell but not click pin cell
        test_drag_selection(5.0, 3, 3.0, 3, 4, 3, 3, 3, false);
        // including neither click nor drag pin cells
        test_drag_selection(5.0, 3, 3.9, 3, 4, 3, 4, 3, false);
        // empty selection (single cell on only left half)
        test_drag_selection_is_null(3.1, 3, 3.0, 3, false);
        // empty selection (single cell on only right half)
        test_drag_selection_is_null(3.9, 3, 3.8, 3, false);
        // empty selection (between two cells, not crossing threshold)
        test_drag_selection_is_null(4.0, 3, 3.9, 3, false);

        // -- Wrapping
        // LTR, wrap excluded cells
        test_drag_selection(9.9, 2, 0.0, 4, 0, 3, 9, 3, false);
        // RTL, wrap excluded cells
        test_drag_selection(0.0, 4, 9.9, 2, 9, 3, 0, 3, false);
    }

    #[test]
    fn selection_gesture_rectangle_drag_selection_logic() {
        // -- LTR
        // single column selection
        test_drag_selection(3.0, 2, 3.9, 4, 3, 2, 3, 4, true);
        // including click and drag pin columns
        test_drag_selection(3.0, 2, 5.9, 4, 3, 2, 5, 4, true);
        // including click pin column but not drag pin column
        test_drag_selection(3.0, 2, 5.0, 4, 3, 2, 4, 4, true);
        // including drag pin column but not click pin column
        test_drag_selection(3.9, 2, 5.9, 4, 4, 2, 5, 4, true);
        // including neither click nor drag pin columns
        test_drag_selection(3.9, 2, 5.0, 4, 4, 2, 4, 4, true);
        // empty selection (single column on only left half)
        test_drag_selection_is_null(3.0, 2, 3.1, 4, true);
        // empty selection (single column on only right half)
        test_drag_selection_is_null(3.8, 2, 3.9, 4, true);
        // empty selection (between two columns, not crossing threshold)
        test_drag_selection_is_null(3.9, 2, 4.0, 4, true);

        // -- RTL
        // single column selection
        test_drag_selection(3.9, 2, 3.0, 4, 3, 2, 3, 4, true);
        // including click and drag pin columns
        test_drag_selection(5.9, 2, 3.0, 4, 5, 2, 3, 4, true);
        // including click pin column but not drag pin column
        test_drag_selection(5.9, 2, 3.9, 4, 5, 2, 4, 4, true);
        // including drag pin column but not click pin column
        test_drag_selection(5.0, 2, 3.0, 4, 4, 2, 3, 4, true);
        // including neither click nor drag pin columns
        test_drag_selection(5.0, 2, 3.9, 4, 4, 2, 4, 4, true);
        // empty selection (single column on only left half)
        test_drag_selection_is_null(3.1, 2, 3.0, 4, true);
        // empty selection (single column on only right half)
        test_drag_selection_is_null(3.9, 2, 3.8, 4, true);
        // empty selection (between two columns, not crossing threshold)
        test_drag_selection_is_null(4.0, 2, 3.9, 4, true);

        // -- Wrapping
        // LTR, do not wrap
        test_drag_selection(9.9, 2, 0.0, 4, 9, 2, 0, 4, true);
        // RTL, do not wrap
        test_drag_selection(0.0, 4, 9.9, 2, 0, 4, 9, 2, true);
    }

    #[test]
    fn selection_gesture_press_records_initial_click() {
        let mut t = test_term(5, 5, 0);

        let mut gesture = SelectionGesture::init();

        let time = now();
        let event = test_press(&t, 1, 2, Some(time));
        let _ = gesture.press(&mut t, event);

        assert_eq!(1, gesture.left_click_count);
        assert_eq!(Some(time), gesture.left_click_time);
        assert_eq!(1.0, gesture.left_click_xpos);
        assert_eq!(2.0, gesture.left_click_ypos);
        assert!(!gesture.left_click_dragged);
    }

    #[test]
    fn selection_gesture_press_returns_standard_click_selections() {
        let mut t = test_term(20, 5, 0);
        t.print_string(b"alpha beta\none two").unwrap();

        let mut gesture = SelectionGesture::init();

        let time = now();
        let mut event = test_press(&t, 1, 0, Some(time));
        event.word_boundary_codepoints = WORD_BOUNDARIES;

        assert!(gesture.press(&mut t, event).is_none());

        let actual = gesture.press(&mut t, event).expect("word selection");
        expect_selection(
            &t.screens.active().pages,
            Selection::init(test_pin(&t, 0, 0), test_pin(&t, 4, 0), false),
            actual,
        );

        let actual = gesture.press(&mut t, event).expect("line selection");
        expect_selection(
            &t.screens.active().pages,
            Selection::init(test_pin(&t, 0, 0), test_pin(&t, 9, 0), false),
            actual,
        );
    }

    #[test]
    fn selection_gesture_press_behaviors_choose_press_and_drag_behavior() {
        let mut t = test_term(20, 5, 0);
        t.print_string(b"alpha beta\none two\nthree four").unwrap();

        let mut gesture = SelectionGesture::init();

        let time = now();
        let mut event = test_press(&t, 1, 0, Some(time));
        event.behaviors = &[Behavior::Cell, Behavior::Line, Behavior::Word];
        event.word_boundary_codepoints = WORD_BOUNDARIES;

        let _ = gesture.press(&mut t, event);
        assert_eq!(Behavior::Cell, gesture.left_click_behavior);

        let double_click = gesture.press(&mut t, event).expect("line selection");
        assert_eq!(Behavior::Line, gesture.left_click_behavior);
        expect_selection(
            &t.screens.active().pages,
            Selection::init(test_pin(&t, 0, 0), test_pin(&t, 9, 0), false),
            double_click,
        );

        let drag_event = test_drag(&t, 2, 2, 20.0, 50.0);
        let line_drag = gesture.drag(&mut t, drag_event).expect("line drag");
        expect_selection(
            &t.screens.active().pages,
            Selection::init(test_pin(&t, 0, 0), test_pin(&t, 9, 2), false),
            line_drag,
        );
    }

    #[test]
    fn selection_gesture_output_behavior_selects_and_drags_semantic_output() {
        let mut t = test_term(10, 6, 0);

        t.screens
            .active_mut()
            .cursor_set_semantic_content(SemanticContentUpdate::Output);
        t.screens.active_mut().test_write_string("out1\n").unwrap();
        t.screens
            .active_mut()
            .cursor_set_semantic_content(SemanticContentUpdate::Prompt(PromptKind::Initial));
        t.screens.active_mut().test_write_string("$ ").unwrap();
        t.screens
            .active_mut()
            .cursor_set_semantic_content(SemanticContentUpdate::Input(SemanticClear::Explicit));
        t.screens.active_mut().test_write_string("cmd\n").unwrap();
        t.screens
            .active_mut()
            .cursor_set_semantic_content(SemanticContentUpdate::Output);
        t.screens.active_mut().test_write_string("out2").unwrap();

        let mut gesture = SelectionGesture::init();

        let mut event = test_press(&t, 1, 0, Some(now()));
        event.behaviors = &[Behavior::Output, Behavior::Word, Behavior::Line];

        let press_selection = gesture.press(&mut t, event).expect("output selection");
        assert_eq!(Behavior::Output, gesture.left_click_behavior);
        expect_selection(
            &t.screens.active().pages,
            Selection::init(test_pin(&t, 0, 0), test_pin(&t, 3, 0), false),
            press_selection,
        );

        let drag_event = test_drag(&t, 1, 2, 10.0, 50.0);
        let output_drag = gesture.drag(&mut t, drag_event).expect("output drag");
        expect_selection(
            &t.screens.active().pages,
            Selection::init(test_pin(&t, 0, 0), test_pin(&t, 3, 2), false),
            output_drag,
        );
    }

    #[test]
    fn selection_gesture_drag_returns_selection_and_records_autoscroll() {
        let mut t = test_term(5, 5, 0);

        let mut gesture = SelectionGesture::init();

        let mut press_event = test_press(&t, 1, 1, Some(now()));
        press_event.xpos = 10.0;
        let _ = gesture.press(&mut t, press_event);

        let drag_event = test_drag(&t, 3, 1, 39.0, 50.0);
        let sel = gesture.drag(&mut t, drag_event).expect("drag selection");
        assert_eq!(Autoscroll::None, gesture.left_drag_autoscroll);
        assert!(gesture.left_click_dragged);

        expect_selection(
            &t.screens.active().pages,
            Selection::init(test_pin(&t, 1, 1), test_pin(&t, 3, 1), false),
            sel,
        );

        let drag_event = test_drag(&t, 3, 1, 39.0, 1.0);
        let _ = gesture.drag(&mut t, drag_event);
        assert_eq!(Autoscroll::Up, gesture.left_drag_autoscroll);

        let drag_event = test_drag(&t, 3, 1, 39.0, 100.0);
        let _ = gesture.drag(&mut t, drag_event);
        assert_eq!(Autoscroll::Down, gesture.left_drag_autoscroll);
    }

    #[test]
    fn selection_gesture_drag_clamps_unrepresentable_positions() {
        let mut t = test_term(5, 5, 0);

        let mut gesture = SelectionGesture::init();

        let mut press_event = test_press(&t, 1, 1, Some(now()));
        press_event.xpos = 10.0;
        let _ = gesture.press(&mut t, press_event);

        let drag_event = test_drag(&t, 1, 1, f64::INFINITY, 50.0);
        let positive = gesture.drag(&mut t, drag_event).expect("drag selection");
        assert!(test_pin(&t, 1, 1).eql(positive.start(&t.screens.active().pages)));
        assert!(test_pin(&t, 1, 1).eql(positive.end(&t.screens.active().pages)));

        let drag_event = test_drag(&t, 1, 1, f64::NAN, 50.0);
        assert!(gesture.drag(&mut t, drag_event).is_none());
    }

    #[test]
    fn selection_gesture_drag_saturates_overflowing_geometry() {
        let mut t = test_term(5, 5, 0);

        let mut gesture = SelectionGesture::init();

        let press_event = test_press(&t, 1, 1, Some(now()));
        let _ = gesture.press(&mut t, press_event);
        let mut drag_event = test_drag(&t, 1, 1, 10.0, 50.0);
        drag_event.geometry.columns = u32::MAX;
        drag_event.geometry.cell_width = u32::MAX;
        assert!(gesture.drag(&mut t, drag_event).is_none());
    }

    #[test]
    fn selection_gesture_drag_rejects_empty_geometry() {
        let mut t = test_term(5, 5, 0);

        let mut gesture = SelectionGesture::init();

        let press_event = test_press(&t, 1, 1, Some(now()));
        let _ = gesture.press(&mut t, press_event);
        let mut drag_event = test_drag(&t, 1, 1, 10.0, 50.0);
        drag_event.geometry.columns = 0;
        drag_event.geometry.cell_width = 0;
        assert!(gesture.drag(&mut t, drag_event).is_none());
    }

    #[test]
    fn selection_gesture_release_clears_autoscroll_and_records_drag() {
        let mut t = test_term(5, 5, 0);

        let mut gesture = SelectionGesture::init();

        let press_event = test_press(&t, 1, 1, Some(now()));
        let _ = gesture.press(&mut t, press_event);
        assert!(!gesture.left_click_dragged);

        let drag_event = test_drag(&t, 1, 1, 10.0, 1.0);
        let _ = gesture.drag(&mut t, drag_event);
        assert_eq!(Autoscroll::Up, gesture.left_drag_autoscroll);
        assert!(!gesture.left_click_dragged);

        gesture.release(
            &t,
            Release {
                pin: Some(test_pin(&t, 2, 1)),
            },
        );
        assert_eq!(Autoscroll::None, gesture.left_drag_autoscroll);
        assert!(gesture.left_click_dragged);
    }

    #[test]
    fn selection_gesture_release_with_invalidated_click_records_drag() {
        let mut t = test_term(5, 5, 0);

        let mut gesture = SelectionGesture::init();

        let press_event = test_press(&t, 1, 1, Some(now()));
        let _ = gesture.press(&mut t, press_event);
        assert!(!gesture.left_click_dragged);

        let cols = t.cols;
        let rows = t.rows;
        t.screens
            .get_init(
                Key::Alternate,
                ScreenOptions {
                    cols,
                    rows,
                    ..Default::default()
                },
            )
            .unwrap();
        t.screens.switch_to(Key::Alternate);

        gesture.release(
            &t,
            Release {
                pin: Some(test_pin(&t, 1, 1)),
            },
        );
        assert!(gesture.left_click_dragged);
        assert_eq!(Autoscroll::None, gesture.left_drag_autoscroll);
    }

    #[test]
    fn selection_gesture_same_cell_threshold_selection_records_drag() {
        let mut t = test_term(5, 5, 0);

        let mut gesture = SelectionGesture::init();

        let mut press_event = test_press(&t, 1, 1, Some(now()));
        press_event.xpos = 10.0;
        let _ = gesture.press(&mut t, press_event);
        assert!(!gesture.left_click_dragged);

        let drag_event = test_drag(&t, 1, 1, 19.0, 50.0);
        let sel = gesture.drag(&mut t, drag_event).expect("drag selection");
        assert!(gesture.left_click_dragged);
        expect_selection(
            &t.screens.active().pages,
            Selection::init(test_pin(&t, 1, 1), test_pin(&t, 1, 1), false),
            sel,
        );
    }

    #[test]
    fn selection_gesture_drag_without_press_returns_null() {
        let mut t = test_term(5, 5, 0);

        let mut gesture = SelectionGesture::init();

        let drag_event = test_drag(&t, 1, 1, 10.0, 50.0);
        assert!(gesture.drag(&mut t, drag_event).is_none());
        assert_eq!(Autoscroll::None, gesture.left_drag_autoscroll);
    }

    #[test]
    fn selection_gesture_drag_autoscroll_edge_boundaries() {
        let mut t = test_term(5, 5, 0);

        let mut gesture = SelectionGesture::init();

        let mut press_event = test_press(&t, 1, 1, Some(now()));
        press_event.xpos = 10.0;
        let _ = gesture.press(&mut t, press_event);

        let drag_event = test_drag(&t, 2, 1, 20.0, 1.0);
        let _ = gesture.drag(&mut t, drag_event);
        assert_eq!(Autoscroll::Up, gesture.left_drag_autoscroll);

        let drag_event = test_drag(&t, 2, 1, 20.0, 1.1);
        let _ = gesture.drag(&mut t, drag_event);
        assert_eq!(Autoscroll::None, gesture.left_drag_autoscroll);

        let drag_event = test_drag(&t, 2, 1, 20.0, 99.0);
        let _ = gesture.drag(&mut t, drag_event);
        assert_eq!(Autoscroll::None, gesture.left_drag_autoscroll);

        let drag_event = test_drag(&t, 2, 1, 20.0, 99.1);
        let _ = gesture.drag(&mut t, drag_event);
        assert_eq!(Autoscroll::Down, gesture.left_drag_autoscroll);
    }

    #[test]
    fn selection_gesture_autoscroll_tick_scrolls_and_continues_drag() {
        let mut t = test_term(5, 5, 0);

        let mut gesture = SelectionGesture::init();

        let mut press_event = test_press(&t, 1, 1, Some(now()));
        press_event.xpos = 10.0;
        let _ = gesture.press(&mut t, press_event);

        let drag_event = test_drag(&t, 3, 1, 39.0, 100.0);
        let _ = gesture.drag(&mut t, drag_event);
        assert_eq!(Autoscroll::Down, gesture.left_drag_autoscroll);

        let tick = test_autoscroll_tick(Coordinate::new(3, 2), 39.0, 100.0);
        let sel = gesture
            .autoscroll_tick(&mut t, tick)
            .expect("tick selection");
        assert_eq!(Autoscroll::Down, gesture.left_drag_autoscroll);
        assert!(gesture.left_click_dragged);
        expect_selection(
            &t.screens.active().pages,
            Selection::init(test_pin(&t, 1, 1), test_pin(&t, 3, 2), false),
            sel,
        );
    }

    #[test]
    fn selection_gesture_autoscroll_tick_resolves_drag_pin_after_scrolling() {
        let mut t = test_term(5, 3, 10);
        t.print_string(b"1111\n2222\n3333\n4444\n5555").unwrap();
        t.scroll_viewport(ScrollViewport::Delta(-2));

        let mut gesture = SelectionGesture::init();

        let mut press_event = test_press(&t, 1, 1, Some(now()));
        press_event.xpos = 10.0;
        let _ = gesture.press(&mut t, press_event);

        let drag_event = test_drag(&t, 3, 2, 39.0, 100.0);
        let _ = gesture.drag(&mut t, drag_event);
        assert_eq!(Autoscroll::Down, gesture.left_drag_autoscroll);

        let viewport = Coordinate::new(3, 2);
        let pre_scroll_pin = t
            .screens
            .active()
            .pages
            .pin(Point::Viewport(viewport))
            .unwrap();
        let tick = test_autoscroll_tick(viewport, 39.0, 100.0);
        let sel = gesture
            .autoscroll_tick(&mut t, tick)
            .expect("tick selection");
        let post_scroll_pin = t
            .screens
            .active()
            .pages
            .pin(Point::Viewport(viewport))
            .unwrap();

        assert!(!pre_scroll_pin.eql(post_scroll_pin));
        expect_selection(
            &t.screens.active().pages,
            Selection::init(test_pin(&t, 1, 1), post_scroll_pin, false),
            sel,
        );
    }

    #[test]
    fn selection_gesture_autoscroll_tick_stops_with_invalidated_click() {
        let mut t = test_term(5, 5, 0);

        let mut gesture = SelectionGesture::init();

        let mut press_event = test_press(&t, 1, 1, Some(now()));
        press_event.xpos = 10.0;
        let _ = gesture.press(&mut t, press_event);

        let drag_event = test_drag(&t, 2, 1, 20.0, 1.0);
        let _ = gesture.drag(&mut t, drag_event);
        assert_eq!(Autoscroll::Up, gesture.left_drag_autoscroll);

        let cols = t.cols;
        let rows = t.rows;
        t.screens
            .get_init(
                Key::Alternate,
                ScreenOptions {
                    cols,
                    rows,
                    ..Default::default()
                },
            )
            .unwrap();
        t.screens.switch_to(Key::Alternate);

        let tick = test_autoscroll_tick(Coordinate::new(2, 1), 20.0, 1.0);
        assert!(gesture.autoscroll_tick(&mut t, tick).is_none());
        assert_eq!(Autoscroll::None, gesture.left_drag_autoscroll);
        assert_eq!(0, gesture.left_click_count);
    }

    #[test]
    fn selection_gesture_deep_press_selects_word_and_consumes_drag() {
        let mut t = test_term(20, 5, 0);
        t.print_string(b"alpha beta").unwrap();

        let mut gesture = SelectionGesture::init();

        let press_event = test_press(&t, 1, 0, Some(now()));
        let _ = gesture.press(&mut t, press_event);
        let drag_event = test_drag(&t, 1, 0, 10.0, 1.0);
        let _ = gesture.drag(&mut t, drag_event);
        assert_eq!(Autoscroll::Up, gesture.left_drag_autoscroll);

        let sel = gesture
            .deep_press(
                &mut t,
                DeepPress {
                    word_boundary_codepoints: &[u32::from(b' ')],
                },
            )
            .expect("deep press selection");

        expect_selection(
            &t.screens.active().pages,
            Selection::init(test_pin(&t, 0, 0), test_pin(&t, 4, 0), false),
            sel,
        );
        assert_eq!(0, gesture.left_click_count);
        assert_eq!(None, gesture.left_click_time);
        assert!(gesture.left_click_dragged);
        assert_eq!(Autoscroll::None, gesture.left_drag_autoscroll);
        assert!(gesture.left_click_pin.is_none());

        let drag_event = test_drag(&t, 7, 0, 70.0, 50.0);
        assert!(gesture.drag(&mut t, drag_event).is_none());
        gesture.release(
            &t,
            Release {
                pin: Some(test_pin(&t, 7, 0)),
            },
        );
        assert!(gesture.left_click_dragged);
    }

    #[test]
    fn selection_gesture_drag_with_invalidated_click_returns_null() {
        let mut t = test_term(5, 5, 0);

        let mut gesture = SelectionGesture::init();

        let mut press_event = test_press(&t, 1, 1, Some(now()));
        press_event.xpos = 10.0;
        let _ = gesture.press(&mut t, press_event);

        let drag_event = test_drag(&t, 2, 1, 20.0, 1.0);
        let _ = gesture.drag(&mut t, drag_event);
        assert_eq!(Autoscroll::Up, gesture.left_drag_autoscroll);

        let cols = t.cols;
        let rows = t.rows;
        t.screens
            .get_init(
                Key::Alternate,
                ScreenOptions {
                    cols,
                    rows,
                    ..Default::default()
                },
            )
            .unwrap();
        t.screens.switch_to(Key::Alternate);

        let drag_event = test_drag(&t, 2, 1, 20.0, 50.0);
        assert!(gesture.drag(&mut t, drag_event).is_none());
        assert_eq!(Autoscroll::Up, gesture.left_drag_autoscroll);
    }

    #[test]
    fn selection_gesture_double_click_drag_selects_by_word() {
        let mut t = test_term(20, 5, 0);
        t.print_string(b"alpha beta gamma").unwrap();

        let mut gesture = SelectionGesture::init();

        let time = now();
        let press_event = test_press(&t, 1, 0, Some(time));
        let _ = gesture.press(&mut t, press_event);
        let press_event = test_press(&t, 1, 0, Some(time));
        let _ = gesture.press(&mut t, press_event);

        let mut drag_event = test_drag(&t, 7, 0, 70.0, 50.0);
        drag_event.word_boundary_codepoints = WORD_BOUNDARIES;
        let sel = gesture.drag(&mut t, drag_event).expect("word drag");

        expect_selection(
            &t.screens.active().pages,
            Selection::init(test_pin(&t, 0, 0), test_pin(&t, 9, 0), false),
            sel,
        );
    }

    #[test]
    fn selection_gesture_double_click_drag_selects_by_word_backwards() {
        let mut t = test_term(20, 5, 0);
        t.print_string(b"alpha beta gamma").unwrap();

        let mut gesture = SelectionGesture::init();

        let time = now();
        let press_event = test_press(&t, 7, 0, Some(time));
        let _ = gesture.press(&mut t, press_event);
        let press_event = test_press(&t, 7, 0, Some(time));
        let _ = gesture.press(&mut t, press_event);

        let mut drag_event = test_drag(&t, 1, 0, 10.0, 50.0);
        drag_event.word_boundary_codepoints = WORD_BOUNDARIES;
        let sel = gesture.drag(&mut t, drag_event).expect("word drag");

        expect_selection(
            &t.screens.active().pages,
            Selection::init(test_pin(&t, 0, 0), test_pin(&t, 9, 0), false),
            sel,
        );
    }

    #[test]
    fn selection_gesture_double_click_drag_on_empty_cell_selects_nearest_word() {
        let mut t = test_term(20, 5, 0);
        t.print_string(b"alpha beta").unwrap();

        let mut gesture = SelectionGesture::init();

        let time = now();
        let press_event = test_press(&t, 1, 0, Some(time));
        let _ = gesture.press(&mut t, press_event);
        let press_event = test_press(&t, 1, 0, Some(time));
        let _ = gesture.press(&mut t, press_event);

        let mut drag_event = test_drag(&t, 15, 0, 150.0, 50.0);
        drag_event.word_boundary_codepoints = WORD_BOUNDARIES;
        let sel = gesture.drag(&mut t, drag_event).expect("word drag");

        expect_selection(
            &t.screens.active().pages,
            Selection::init(test_pin(&t, 0, 0), test_pin(&t, 9, 0), false),
            sel,
        );
    }

    #[test]
    fn selection_gesture_triple_click_drag_selects_by_line() {
        let mut t = test_term(20, 5, 0);
        t.print_string(b"alpha beta\none two\nthree four").unwrap();

        let mut gesture = SelectionGesture::init();

        let time = now();
        let press_event = test_press(&t, 1, 0, Some(time));
        let _ = gesture.press(&mut t, press_event);
        let press_event = test_press(&t, 1, 0, Some(time));
        let _ = gesture.press(&mut t, press_event);
        let press_event = test_press(&t, 1, 0, Some(time));
        let _ = gesture.press(&mut t, press_event);

        let drag_event = test_drag(&t, 2, 2, 20.0, 50.0);
        let sel = gesture.drag(&mut t, drag_event).expect("line drag");

        expect_selection(
            &t.screens.active().pages,
            Selection::init(test_pin(&t, 0, 0), test_pin(&t, 9, 2), false),
            sel,
        );
    }

    #[test]
    fn selection_gesture_triple_click_drag_selects_by_line_backwards() {
        let mut t = test_term(20, 5, 0);
        t.print_string(b"alpha beta\none two\nthree four").unwrap();

        let mut gesture = SelectionGesture::init();

        let time = now();
        let press_event = test_press(&t, 2, 2, Some(time));
        let _ = gesture.press(&mut t, press_event);
        let press_event = test_press(&t, 2, 2, Some(time));
        let _ = gesture.press(&mut t, press_event);
        let press_event = test_press(&t, 2, 2, Some(time));
        let _ = gesture.press(&mut t, press_event);

        let drag_event = test_drag(&t, 1, 0, 10.0, 50.0);
        let sel = gesture.drag(&mut t, drag_event).expect("line drag");

        expect_selection(
            &t.screens.active().pages,
            Selection::init(test_pin(&t, 0, 0), test_pin(&t, 9, 2), false),
            sel,
        );
    }

    #[test]
    fn selection_gesture_triple_click_drag_extends_selection_through_blank_line() {
        let mut t = test_term(20, 5, 0);
        t.print_string(b"alpha beta").unwrap();

        let mut gesture = SelectionGesture::init();

        let time = now();
        let press_event = test_press(&t, 1, 0, Some(time));
        let _ = gesture.press(&mut t, press_event);
        let press_event = test_press(&t, 1, 0, Some(time));
        let _ = gesture.press(&mut t, press_event);
        let press_event = test_press(&t, 1, 0, Some(time));
        let _ = gesture.press(&mut t, press_event);

        let drag_event = test_drag(&t, 2, 1, 20.0, 50.0);
        let sel = gesture.drag(&mut t, drag_event).expect("line drag");

        expect_selection(
            &t.screens.active().pages,
            Selection::init(test_pin(&t, 0, 0), test_pin(&t, 19, 1), false),
            sel,
        );
    }

    #[test]
    fn selection_gesture_repeat_increments_click_count() {
        let mut t = test_term(5, 5, 0);

        let mut gesture = SelectionGesture::init();

        let time = now();
        let press_event = test_press(&t, 1, 1, Some(time));
        let _ = gesture.press(&mut t, press_event);
        let press_event = test_press(&t, 1, 1, Some(time));
        let _ = gesture.press(&mut t, press_event);

        assert_eq!(2, gesture.left_click_count);
    }

    #[test]
    fn selection_gesture_repeat_clamps_at_triple_click() {
        let mut t = test_term(5, 5, 0);

        let mut gesture = SelectionGesture::init();

        let time = now();
        for _ in 0..4 {
            let press_event = test_press(&t, 1, 1, Some(time));
            let _ = gesture.press(&mut t, press_event);
        }

        assert_eq!(3, gesture.left_click_count);
    }

    #[test]
    fn selection_gesture_null_initial_time_stays_single_click() {
        let mut t = test_term(5, 5, 0);

        let mut gesture = SelectionGesture::init();

        let press_event = test_press(&t, 1, 1, None);
        let _ = gesture.press(&mut t, press_event);
        let press_event = test_press(&t, 1, 1, Some(now()));
        let _ = gesture.press(&mut t, press_event);

        assert_eq!(1, gesture.left_click_count);
        assert!(gesture.left_click_time.is_some());
    }

    #[test]
    fn selection_gesture_null_repeat_time_stays_single_click() {
        let mut t = test_term(5, 5, 0);

        let mut gesture = SelectionGesture::init();

        let press_event = test_press(&t, 1, 1, Some(now()));
        let _ = gesture.press(&mut t, press_event);
        let press_event = test_press(&t, 1, 1, None);
        let _ = gesture.press(&mut t, press_event);

        assert_eq!(1, gesture.left_click_count);
        assert_eq!(None, gesture.left_click_time);
    }

    #[test]
    fn selection_gesture_distant_press_resets_click_count() {
        let mut t = test_term(5, 5, 0);

        let mut gesture = SelectionGesture::init();

        let time = now();
        let press_event = test_press(&t, 1, 1, Some(time));
        let _ = gesture.press(&mut t, press_event);
        let press_event = test_press(&t, 4, 1, Some(time));
        let _ = gesture.press(&mut t, press_event);

        assert_eq!(1, gesture.left_click_count);
        assert_eq!(4.0, gesture.left_click_xpos);
    }

    #[test]
    fn selection_gesture_expired_repeat_resets_click_count() {
        let mut t = test_term(5, 5, 0);

        let mut gesture = SelectionGesture::init();

        let mut event = test_press(&t, 1, 1, Some(Timestamp::from_millis(1)));
        event.repeat_interval = 0;
        let _ = gesture.press(&mut t, event);

        event.time = Some(Timestamp::from_millis(2));
        let _ = gesture.press(&mut t, event);

        assert_eq!(1, gesture.left_click_count);
    }

    #[test]
    fn selection_gesture_backwards_repeat_time_resets_click_count() {
        let mut t = test_term(5, 5, 0);

        let mut gesture = SelectionGesture::init();

        let earlier = Timestamp::from_millis(2_000);
        let later = Timestamp::from_millis(3_000);
        let press_event = test_press(&t, 1, 1, Some(later));
        let _ = gesture.press(&mut t, press_event);
        let press_event = test_press(&t, 1, 1, Some(earlier));
        let _ = gesture.press(&mut t, press_event);

        assert_eq!(1, gesture.left_click_count);
        assert_eq!(Some(earlier), gesture.left_click_time);
    }

    #[test]
    fn selection_gesture_screen_switch_resets_click_count() {
        let mut t = test_term(5, 5, 0);

        let mut gesture = SelectionGesture::init();

        let time = now();
        let primary_tracked = t.screens.active().pages.count_tracked_pins();
        let press_event = test_press(&t, 1, 1, Some(time));
        let _ = gesture.press(&mut t, press_event);

        let cols = t.cols;
        let rows = t.rows;
        t.screens
            .get_init(
                Key::Alternate,
                ScreenOptions {
                    cols,
                    rows,
                    ..Default::default()
                },
            )
            .unwrap();
        t.screens.switch_to(Key::Alternate);
        let press_event = test_press(&t, 1, 1, Some(time));
        let _ = gesture.press(&mut t, press_event);

        assert_eq!(1, gesture.left_click_count);
        assert_eq!(Key::Alternate, gesture.left_click_screen);
        assert_eq!(
            primary_tracked,
            t.screens
                .get(Key::Primary)
                .unwrap()
                .pages
                .count_tracked_pins()
        );
    }

    #[test]
    fn selection_gesture_terminal_reset_discards_the_anchor() {
        let mut t = test_term(5, 5, 0);
        let mut gesture = SelectionGesture::init();
        let time = Timestamp::from_millis(1);
        let press = test_press(&t, 1, 1, Some(time));
        gesture.press(&mut t, press);

        t.full_reset();
        assert!(gesture.validated_left_click_pin(&t.screens).is_none());

        let press = test_press(&t, 1, 1, Some(time));
        gesture.press(&mut t, press);
        assert_eq!(1, gesture.left_click_count);
        assert!(gesture.validated_left_click_pin(&t.screens).is_some());
    }

    #[test]
    fn selection_gesture_removed_screen_resets_without_untracking_stale_pin() {
        let mut t = test_term(5, 5, 0);

        let mut gesture = SelectionGesture::init();

        let cols = t.cols;
        let rows = t.rows;
        t.screens
            .get_init(
                Key::Alternate,
                ScreenOptions {
                    cols,
                    rows,
                    ..Default::default()
                },
            )
            .unwrap();
        t.screens.switch_to(Key::Alternate);
        let press_event = test_press(&t, 1, 1, Some(now()));
        let _ = gesture.press(&mut t, press_event);

        t.screens.switch_to(Key::Primary);
        t.screens.remove(Key::Alternate);
        let press_event = test_press(&t, 1, 1, Some(now()));
        let _ = gesture.press(&mut t, press_event);

        assert_eq!(1, gesture.left_click_count);
        assert_eq!(Key::Primary, gesture.left_click_screen);
    }

    #[test]
    fn selection_gesture_deinit_untracks_pin() {
        let mut t = test_term(5, 5, 0);

        let mut gesture = SelectionGesture::init();
        let tracked = t.screens.active().pages.count_tracked_pins();
        let press_event = test_press(&t, 1, 1, Some(now()));
        let _ = gesture.press(&mut t, press_event);
        assert_eq!(tracked + 1, t.screens.active().pages.count_tracked_pins());

        gesture.deinit(&mut t);
        assert_eq!(tracked, t.screens.active().pages.count_tracked_pins());
    }
}
