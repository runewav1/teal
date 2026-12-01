//! Color configuration values.
//!
//! This ports the color-related types from Ghostty's `src/config/Config.zig`:
//! `Color`, `TerminalColor`, `BoldColor`, and `Palette`.
//!
//! # Divergence from Ghostty
//!
//! - [`Color`] is the terminal layer's [`RGB`] type rather than a separate
//!   three-byte struct. The field layout and parsing are identical, and
//!   duplicating the type would force conversions at every boundary.
//! - `parseCLI` is [`parse`], and it returns [`ValueError`] instead of Zig's
//!   error set. Formatter methods are omitted until the config formatter is
//!   ported.
//! - Values are owned `String`s in [`Theme`]; there is no arena allocator.

use crate::terminal::color::{self, PaletteMask, parse_palette_entry};

use super::value::{ValueError, split_comma};

/// A direct RGB color.
pub use crate::terminal::color::RGB as Color;

/// A color that can also reference the cell foreground or background.
///
/// This mirrors Ghostty's `Config.TerminalColor`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalColor {
    /// A direct RGB color.
    Rgb(Color),
    /// Match the cell foreground at runtime.
    CellForeground,
    /// Match the cell background at runtime.
    CellBackground,
}

impl TerminalColor {
    /// Parse a direct color or one of the special cell references.
    pub fn parse(value: &str) -> Result<Self, ValueError> {
        match value {
            "cell-foreground" => Ok(Self::CellForeground),
            "cell-background" => Ok(Self::CellBackground),
            _ => Ok(Self::Rgb(parse_color(value)?)),
        }
    }

    /// Resolve to an RGB value, or `None` for a cell reference.
    pub const fn to_rgb(self) -> Option<Color> {
        match self {
            Self::Rgb(color) => Some(color),
            Self::CellForeground | Self::CellBackground => None,
        }
    }
}

/// A color that can be the literal `bright` for bold text.
///
/// This mirrors Ghostty's `Config.BoldColor`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoldColor {
    /// A direct RGB color.
    Rgb(Color),
    /// Use the bright variant of the cell's palette index.
    Bright,
}

impl BoldColor {
    /// Parse a direct color or `bright`.
    pub fn parse(value: &str) -> Result<Self, ValueError> {
        if value == "bright" {
            return Ok(Self::Bright);
        }
        Ok(Self::Rgb(parse_color(value)?))
    }
}

/// Parse a direct color (`#RRGGBB`, `RRGGBB`, short hex, or an X11 name).
pub fn parse_color(value: &str) -> Result<Color, ValueError> {
    Color::parse(value).map_err(|_| ValueError::InvalidValue)
}

/// The 256-color palette plus the set of indexes the user changed.
///
/// This mirrors Ghostty's `Config.Palette`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Palette {
    /// The effective palette.
    pub colors: [Color; 256],
    /// Indexes explicitly set by the user.
    pub mask: PaletteMask,
}

impl Default for Palette {
    fn default() -> Self {
        Self {
            colors: color::DEFAULT,
            mask: PaletteMask::EMPTY,
        }
    }
}

impl Palette {
    /// Parse and apply one `index=color` entry.
    pub fn parse(&mut self, value: &str) -> Result<(), ValueError> {
        let entry = parse_palette_entry(value).map_err(|err| match err {
            color::PaletteEntryError::Overflow | color::PaletteEntryError::InvalidFormat => {
                ValueError::InvalidValue
            }
        })?;
        self.colors[usize::from(entry.index)] = entry.color;
        self.mask.set(entry.index);
        Ok(())
    }
}

/// A theme name, path, or light/dark pair.
///
/// This mirrors Ghostty's `Config.Theme`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Theme {
    /// Theme used for light mode.
    pub light: String,
    /// Theme used for dark mode.
    pub dark: String,
}

impl Theme {
    /// Parse a single theme name or a `light:...,dark:...` pair.
    ///
    /// A comma, `=`, or (except for a Windows drive letter) colon selects the
    /// pair syntax. Whitespace around pair values is trimmed. Both `light` and
    /// `dark` are required in pair syntax, matching upstream.
    pub fn parse(input: &str) -> Result<Self, ValueError> {
        let has_colon = match input.find(':') {
            Some(idx) => !(cfg!(windows) && idx == 1),
            None => false,
        };

        if !input.contains(',') && !input.contains('=') && !has_colon {
            let name = input.trim();
            if name.is_empty() {
                return Err(ValueError::ValueRequired);
            }
            return Ok(Self {
                light: name.to_owned(),
                dark: name.to_owned(),
            });
        }

        let mut light = None;
        let mut dark = None;
        for part in split_comma(input) {
            let part = part.trim();
            if part.is_empty() {
                continue;
            }
            let (key, value) = part
                .split_once([':', '='])
                .ok_or(ValueError::InvalidValue)?;
            let key = key.trim();
            let value = super::value::unquote(value.trim());
            if value.is_empty() {
                return Err(ValueError::InvalidValue);
            }
            match key {
                "light" => light = Some(value.to_owned()),
                "dark" => dark = Some(value.to_owned()),
                _ => return Err(ValueError::InvalidValue),
            }
        }

        Ok(Self {
            light: light.ok_or(ValueError::InvalidValue)?,
            dark: dark.ok_or(ValueError::InvalidValue)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Mirrors `Config.Color.parseCLI` tests.
    #[test]
    fn parses_hex_colors() {
        assert_eq!(parse_color("#000000"), Ok(Color { r: 0, g: 0, b: 0 }));
        assert_eq!(
            parse_color("#0A0B0C"),
            Ok(Color {
                r: 10,
                g: 11,
                b: 12
            })
        );
        assert_eq!(
            parse_color("0A0B0C"),
            Ok(Color {
                r: 10,
                g: 11,
                b: 12
            })
        );
        assert_eq!(
            parse_color("FFF"),
            Ok(Color {
                r: 255,
                g: 255,
                b: 255
            })
        );
        assert_eq!(
            parse_color("#345"),
            Ok(Color {
                r: 51,
                g: 68,
                b: 85
            })
        );
    }

    // Mirrors `Config.Color.parseCLI from name`.
    #[test]
    fn parses_named_colors() {
        assert_eq!(parse_color("black"), Ok(Color { r: 0, g: 0, b: 0 }));
    }

    // Mirrors `Config.Color.parseCLI with whitespace`.
    #[test]
    fn parses_colors_with_whitespace() {
        assert_eq!(
            parse_color(" #AABBCC   "),
            Ok(Color {
                r: 0xAA,
                g: 0xBB,
                b: 0xCC
            })
        );
        assert_eq!(parse_color("  black "), Ok(Color { r: 0, g: 0, b: 0 }));
    }

    // Mirrors `Config.TerminalColor.parseCLI`.
    #[test]
    fn parses_terminal_colors() {
        assert_eq!(
            TerminalColor::parse("#4e2a84"),
            Ok(TerminalColor::Rgb(Color {
                r: 78,
                g: 42,
                b: 132
            }))
        );
        assert_eq!(
            TerminalColor::parse("cell-foreground"),
            Ok(TerminalColor::CellForeground)
        );
        assert_eq!(
            TerminalColor::parse("cell-background"),
            Ok(TerminalColor::CellBackground)
        );
        assert_eq!(TerminalColor::parse("a"), Err(ValueError::InvalidValue));
    }

    // Mirrors `Config.BoldColor.parseCLI`.
    #[test]
    fn parses_bold_colors() {
        assert_eq!(BoldColor::parse("bright"), Ok(BoldColor::Bright));
        assert_eq!(
            BoldColor::parse("#4e2a84"),
            Ok(BoldColor::Rgb(Color {
                r: 78,
                g: 42,
                b: 132
            }))
        );
    }

    // Mirrors `Config.Palette.parseCLI` and its base-prefix variants.
    #[test]
    fn parses_palette_entries() {
        let mut palette = Palette::default();
        palette.parse("0=#AABBCC").unwrap();
        assert_eq!(
            palette.colors[0],
            Color {
                r: 0xAA,
                g: 0xBB,
                b: 0xCC
            }
        );
        assert!(palette.mask.is_set(0));
        assert!(!palette.mask.is_set(1));

        palette.parse("0b1=#014589").unwrap();
        palette.parse("0o7=#234567").unwrap();
        palette.parse("0xF=#ABCDEF").unwrap();
        assert_eq!(palette.colors[1].r, 0x01);
        assert_eq!(palette.colors[7].r, 0x23);
        assert_eq!(palette.colors[15].r, 0xAB);
    }

    // Mirrors `Config.Palette.parseCLI` overflow behavior: the mask is not
    // modified when parsing fails.
    #[test]
    fn rejects_out_of_range_palette_entries() {
        let mut palette = Palette::default();
        assert_eq!(palette.parse("256=#AABBCC"), Err(ValueError::InvalidValue));
        assert_eq!(palette.mask.count(), 0);
    }

    #[test]
    fn parses_theme_names_and_pairs() {
        assert_eq!(
            Theme::parse(" Rose Pine "),
            Ok(Theme {
                light: "Rose Pine".into(),
                dark: "Rose Pine".into(),
            })
        );
        assert_eq!(
            Theme::parse("light:Rose Pine Dawn, dark:Rose Pine"),
            Ok(Theme {
                light: "Rose Pine Dawn".into(),
                dark: "Rose Pine".into(),
            })
        );
        assert_eq!(
            Theme::parse("dark=Dark,light=Light"),
            Ok(Theme {
                light: "Light".into(),
                dark: "Dark".into(),
            })
        );
        assert_eq!(Theme::parse("light:Only"), Err(ValueError::InvalidValue));
        assert_eq!(Theme::parse(""), Err(ValueError::ValueRequired));
    }
}
