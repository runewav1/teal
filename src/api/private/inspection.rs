//! Read terminal positions in the same physical row space as paged output.

use crate::session::Session;
use crate::terminal::{
    cursor::Style, modes::Mode, mouse::Event, point::Tag, screen_set::Key, terminal::Terminal,
};

pub(crate) struct State {
    pub cell_width_px: u32,
    pub cell_height_px: u32,
    pub cursor: Cursor,
    pub selection: Option<Selection>,
    pub scrollback: Scrollback,
    pub modes: Modes,
}

pub(crate) struct Cursor {
    pub row: usize,
    pub col: u16,
    pub active_row: u16,
    pub visible: bool,
    pub blinking: bool,
    pub style: &'static str,
}

pub(crate) struct Selection {
    pub start: (u32, u16),
    pub end: (u32, u16),
    pub rectangular: bool,
}

pub(crate) struct Scrollback {
    pub total: usize,
    pub history: usize,
    pub viewport: usize,
    pub height: usize,
}

pub(crate) struct Modes {
    pub alternate_screen: bool,
    pub bracketed_paste: bool,
    pub application_cursor_keys: bool,
    pub focus_events: bool,
    pub application_keypad: bool,
    pub mouse: &'static str,
    pub synchronized_output: bool,
    pub wraparound: bool,
    pub kitty_keyboard_flags: u8,
}

impl Modes {
    pub(super) fn read(t: &Terminal) -> Self {
        Self {
            alternate_screen: t.screens.active_key() == Key::Alternate,
            bracketed_paste: t.modes.get(Mode::BracketedPaste),
            application_cursor_keys: t.modes.get(Mode::CursorKeys),
            focus_events: t.modes.get(Mode::FocusEvent),
            application_keypad: t.modes.get(Mode::KeypadKeys),
            mouse: match t.flags.mouse_event {
                Event::None => "none",
                Event::X10 => "x10",
                Event::Normal => "normal",
                Event::Button => "button",
                Event::Any => "any",
            },
            synchronized_output: t.modes.get(Mode::SynchronizedOutput),
            wraparound: t.modes.get(Mode::Wraparound),
            kitty_keyboard_flags: t.screens.active().kitty_keyboard.current().int(),
        }
    }
}

impl State {
    pub(super) fn read(session: &Session) -> Self {
        let (cell_width_px, cell_height_px) = session.cell_size();
        session.with_scrollbar(|t, bar| {
            let screen = t.screens.active();
            let pages = &screen.pages;
            let history = bar.total.saturating_sub(bar.len);
            let cursor = &screen.cursor;
            let point = |pin| {
                let pos = pages.point_from_pin(Tag::Screen, pin)?.coord();
                Some((pos.y, pos.x))
            };
            Self {
                cell_width_px,
                cell_height_px,
                cursor: Cursor {
                    row: history + usize::from(cursor.y),
                    active_row: cursor.y,
                    col: cursor.x,
                    visible: t.modes.get(Mode::CursorVisible),
                    blinking: t.modes.get(Mode::CursorBlinking),
                    style: match cursor.cursor_style {
                        Style::Bar => "bar",
                        Style::Block => "block",
                        Style::Underline => "underline",
                        Style::BlockHollow => "hollow_block",
                    },
                },
                selection: screen.selection.and_then(|sel| {
                    Some(Selection {
                        start: point(sel.top_left(pages))?,
                        end: point(sel.bottom_right(pages))?,
                        rectangular: sel.rectangle,
                    })
                }),
                scrollback: Scrollback {
                    total: bar.total,
                    viewport: bar.offset,
                    height: bar.len,
                    history,
                },
                modes: Modes::read(t),
            }
        })
    }
}
