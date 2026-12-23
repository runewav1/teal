//! Terminal state, without copying screen or selection contents.

use anyhow::Result;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{Resources, methods::Target, resources::Terminal};
use crate::api::private;

#[derive(Serialize, JsonSchema)]
struct Inspection {
    #[serde(flatten)]
    terminal: Terminal,
    cell_width_px: u32,
    cell_height_px: u32,
    cursor: Cursor,
    selection_range: Option<Selection>,
    scrollback: Scrollback,
    modes: Modes,
}

#[derive(Serialize, JsonSchema)]
struct Cursor {
    /// Zero-based physical row from terminal.rows.
    row: usize,
    /// Zero-based column in cells.
    col: u16,
    /// Row relative to the program's active screen, independent of scrolling.
    active_row: u16,
    /// Program's visibility setting, independent of viewport and blink phase.
    visible: bool,
    blinking: bool,
    /// bar, block, hollow_block or underline.
    style: &'static str,
}

impl From<private::Cursor> for Cursor {
    fn from(c: private::Cursor) -> Self {
        Self {
            row: c.row,
            col: c.col,
            active_row: c.active_row,
            visible: c.visible,
            blinking: c.blinking,
            style: c.style,
        }
    }
}

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Cell {
    row: u32,
    col: u16,
}

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Selection {
    /// First selected cell, zero-based from the oldest retained row.
    start: Cell,
    /// Last selected cell, inclusive.
    end: Cell,
    #[serde(default)]
    rectangular: bool,
}

impl From<Selection> for private::Selection {
    fn from(s: Selection) -> Self {
        Self {
            start: (s.start.row, s.start.col),
            end: (s.end.row, s.end.col),
            rectangular: s.rectangular,
        }
    }
}

impl From<private::Selection> for Selection {
    fn from(s: private::Selection) -> Self {
        Self {
            start: Cell {
                row: s.start.0,
                col: s.start.1,
            },
            end: Cell {
                row: s.end.0,
                col: s.end.1,
            },
            rectangular: s.rectangular,
        }
    }
}

#[derive(Serialize, JsonSchema)]
struct Scrollback {
    /// Physical rows, including the active screen.
    total: usize,
    /// Rows before the active screen.
    history: usize,
    /// Zero-based first visible row.
    viewport: usize,
    /// Visible rows.
    height: usize,
    at_bottom: bool,
}

impl From<private::Scrollback> for Scrollback {
    fn from(s: private::Scrollback) -> Self {
        Self {
            total: s.total,
            history: s.history,
            viewport: s.viewport,
            height: s.height,
            at_bottom: s.viewport == s.history,
        }
    }
}

#[derive(Serialize, JsonSchema)]
struct Modes {
    alternate_screen: bool,
    bracketed_paste: bool,
    application_cursor_keys: bool,
    focus_events: bool,
    application_keypad: bool,
    /// Mouse reporting: none, x10, normal, button or any.
    mouse: &'static str,
    synchronized_output: bool,
    wraparound: bool,
    /// Kitty keyboard protocol bitmask; zero means disabled.
    kitty_keyboard_flags: u8,
}

impl From<private::Modes> for Modes {
    fn from(m: private::Modes) -> Self {
        Self {
            alternate_screen: m.alternate_screen,
            bracketed_paste: m.bracketed_paste,
            application_cursor_keys: m.application_cursor_keys,
            focus_events: m.focus_events,
            application_keypad: m.application_keypad,
            mouse: m.mouse,
            synchronized_output: m.synchronized_output,
            wraparound: m.wraparound,
            kitty_keyboard_flags: m.kitty_keyboard_flags,
        }
    }
}

impl Resources<'_> {
    pub(super) fn inspection_methods(&mut self, owner: &private::Owner<'_>) -> Result<()> {
        let token = self.query.token;
        let terminal = |target: Target| owner.selected(token, &target.id);
        self.method(
            "terminal.inspect",
            "Inspect identity, dimensions, cursor, selection, scrollback and modes",
            |target| {
                let entry = terminal(target)?;
                let mut terminal = Terminal::from(entry.inspect());
                let state = entry.state();
                terminal.selection = state.selection.is_some();
                Ok(Inspection {
                    terminal,
                    cell_width_px: state.cell_width_px,
                    cell_height_px: state.cell_height_px,
                    cursor: state.cursor.into(),
                    selection_range: state.selection.map(Selection::from),
                    scrollback: state.scrollback.into(),
                    modes: state.modes.into(),
                })
            },
        )?;
        self.method(
            "terminal.cursor",
            "Read cursor position and appearance",
            |target| Ok(Cursor::from(terminal(target)?.state().cursor)),
        )?;
        self.method(
            "terminal.selection",
            "Read inclusive selection bounds or null; use terminal.read for text",
            |target| Ok(terminal(target)?.state().selection.map(Selection::from)),
        )?;
        self.method(
            "terminal.scrollback",
            "Read retained row counts and viewport position",
            |target| Ok(Scrollback::from(terminal(target)?.state().scrollback)),
        )?;
        self.method(
            "terminal.modes",
            "Inspect the active screen and input modes",
            |target| Ok(Modes::from(terminal(target)?.modes())),
        )
    }
}
