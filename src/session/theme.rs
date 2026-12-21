//! Terminal defaults shared by the PTY owner and its viewer.

use crate::config::{Config, CursorStyle};
use crate::terminal::color::{Palette, RGB, TerminalColor};
use crate::terminal::terminal::{Colors, Terminal};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Defaults {
    pub foreground: RGB,
    pub background: RGB,
    pub cursor: Option<TerminalColor>,
    pub cursor_text: Option<TerminalColor>,
    pub selection_foreground: Option<TerminalColor>,
    pub selection_background: Option<TerminalColor>,
}

/// An absent group leaves the current defaults unchanged.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Theme {
    pub(crate) colors: Option<Defaults>,
    pub(crate) palette: Option<Box<Palette>>,
    pub(crate) cursor: Option<(CursorStyle, bool)>,
}

impl Theme {
    pub(crate) fn changes_since(&self, previous: &Self) -> Option<Self> {
        if self == previous {
            return None;
        }
        Some(Self {
            colors: self.colors.filter(|_| self.colors != previous.colors),
            palette: self
                .palette
                .as_ref()
                .filter(|_| self.palette != previous.palette)
                .cloned(),
            cursor: self.cursor.filter(|_| self.cursor != previous.cursor),
        })
    }

    pub(crate) fn from_config(config: &Config) -> Self {
        let colors = &config.colors;
        Self {
            colors: Some(Defaults {
                foreground: colors.foreground,
                background: colors.background,
                cursor: colors.cursor_color,
                cursor_text: colors.cursor_text,
                selection_foreground: colors.selection_foreground,
                selection_background: colors.selection_background,
            }),
            palette: Some(Box::new(colors.palette.colors)),
            cursor: Some((config.cursor.style, config.cursor.blink.unwrap_or(false))),
        }
    }

    // OSC overrides belong to the running program, including across reattachment.
    pub(super) fn apply_colors(&self, colors: &mut Colors) {
        if let Some(c) = self.colors {
            colors.foreground.default = Some(c.foreground);
            colors.background.default = Some(c.background);
            colors.cursor.default = c.cursor.and_then(TerminalColor::to_rgb);
            colors.cursor_text.default = c.cursor_text;
            colors.selection_foreground.default = c.selection_foreground;
            colors.selection_background.default = c.selection_background;
        }
        if let Some(palette) = &self.palette {
            colors.palette.change_default(**palette);
        }
    }

    pub(crate) fn apply(&self, terminal: &mut Terminal) {
        self.apply_colors(&mut terminal.colors);
        terminal.flags.dirty.palette = true;
        if let Some((style, blink)) = self.cursor {
            terminal.set_default_cursor_style(super::cursor_style(style));
            terminal.set_default_cursor_blink(Some(blink));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changing_defaults_preserves_program_colors() {
        let mut terminal = Terminal::init(Default::default()).unwrap();
        let custom = RGB::new(1, 2, 3);
        terminal.colors.background.set(custom);
        terminal.colors.palette.set(4, custom);
        let mut config = Config::default();
        config.colors.palette.colors[4] = config.colors.foreground;
        Theme::from_config(&config).apply(&mut terminal);
        assert_eq!(terminal.colors.background.get(), Some(custom));
        assert_eq!(
            terminal.colors.background.default,
            Some(config.colors.background)
        );
        assert_eq!(terminal.colors.palette.current[4], custom);
        assert_eq!(
            terminal.colors.palette.original()[4],
            config.colors.foreground
        );
    }
}
