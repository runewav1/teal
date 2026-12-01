//! IME composition state for the winit host.
//!
//! winit reports input-method state through [`winit::event::WindowEvent::Ime`],
//! separately from [`winit::event::WindowEvent::KeyboardInput`]. This module is
//! host glue, not a port of an upstream file. It keeps the small amount of
//! state the key path needs:
//!
//! - A non-empty preedit means a composition is active. While active,
//!   `KeyboardInput` must not be encoded as terminal key input; the host sets
//!   [`crate::input::winit_bridge::key_event_from_winit_composing`]'s
//!   `composing` flag, and the encoders emit only plain modifier keys.
//! - [`State::update`] returns committed text exactly once, for the host to
//!   write directly to the PTY. Committed text is *not* passed through key
//!   encoding, which would either encode a physical key sequence or duplicate
//!   the text.
//! - `Enabled`/`Disabled` are tracked for completeness and for clearing stale
//!   preedit state. An IME can be enabled without a preedit (normal Latin
//!   typing on macOS), so [`State::composing`] is false in that case and
//!   ordinary `KeyboardInput` text continues to flow.
//!
//! winit sends an empty `Preedit` immediately before `Commit`, and its macOS
//! backend suppresses forwarding the key event that produced committed text.
//! The host therefore writes each `Commit` exactly once and does not add its
//! own "last commit" de-duplication heuristic, which would risk dropping a
//! legitimate repeat of the same character.
//!
//! # What remains for the renderer
//!
//! Full preedit display is a renderer task. The renderer still needs to:
//!
//! - draw the preedit string at the terminal cursor, with the platform cursor
//!   range applied to the correct byte offsets, instead of committing it;
//! - show or hide the composition underline/caret from the optional
//!   `(begin, end)` byte range;
//! - call `winit::window::Window::set_ime_cursor_area` with the terminal
//!   cursor's pixel rectangle so candidate windows appear in the right place.
//!
//! The state needed for those steps is exposed by [`State::preedit`],
//! [`State::preedit_cursor`], and [`State::enabled`]. Until the renderer
//! consumes it, the host only suppresses the preedit from the PTY and commits
//! the final string.

use winit::event::Ime;

/// IME enablement and preedit state.
#[derive(Debug, Default)]
pub struct State {
    /// True between `Ime::Enabled` and `Ime::Disabled`.
    enabled: bool,
    /// The current preedit string. Empty means no composition is active.
    preedit: String,
    /// Byte offsets of the preedit cursor, as reported by winit.
    preedit_cursor: Option<(usize, usize)>,
}

impl State {
    /// Create an idle IME state.
    pub fn new() -> Self {
        Self::default()
    }

    /// True while the platform input method has been enabled.
    pub const fn enabled(&self) -> bool {
        self.enabled
    }

    /// True while a non-empty preedit (composition) is active.
    ///
    /// This is the value the host passes as the key event's `composing` flag
    /// and uses to suppress text from `KeyboardInput`. It is false when an IME
    /// is enabled but not currently composing, so ordinary typing is not
    /// affected.
    pub const fn composing(&self) -> bool {
        !self.preedit.is_empty()
    }

    /// The current preedit string for renderer consumption.
    pub fn preedit(&self) -> &str {
        &self.preedit
    }

    /// Byte offsets of the preedit cursor for renderer consumption.
    ///
    /// `None` means the preedit cursor should be hidden. The range is only
    /// meaningful together with [`State::preedit`].
    pub const fn preedit_cursor(&self) -> Option<(usize, usize)> {
        self.preedit_cursor
    }

    /// Apply a winit IME event.
    ///
    /// Returns the text of an `Ime::Commit` exactly once. `Preedit`,
    /// `Enabled`, and `Disabled` return `None`; `Preedit` only updates the
    /// composition state and cursor range, which the renderer can read with
    /// [`State::preedit`] and [`State::preedit_cursor`].
    pub fn update<'a>(&mut self, event: &'a Ime) -> Option<&'a str> {
        match event {
            Ime::Enabled => {
                self.enabled = true;
                self.preedit.clear();
                self.preedit_cursor = None;
                None
            }
            Ime::Preedit(text, cursor) => {
                self.preedit.clone_from(text);
                self.preedit_cursor = *cursor;
                None
            }
            Ime::Commit(text) => {
                // The commit ends the preedit; the text itself is written by
                // the host, never encoded as a key event.
                self.preedit.clear();
                self.preedit_cursor = None;
                Some(text)
            }
            Ime::Disabled => {
                self.enabled = false;
                self.preedit.clear();
                self.preedit_cursor = None;
                None
            }
        }
    }

    /// Clear all state, for example when the window loses focus.
    pub fn reset(&mut self) {
        self.enabled = false;
        self.preedit.clear();
        self.preedit_cursor = None;
    }
}
