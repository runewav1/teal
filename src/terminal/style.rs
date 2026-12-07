//! Cell style attributes.
//!
//! This is a port of `src/terminal/style.zig`.
//!
//! # Divergence from Ghostty
//!
//! [`Style`] is a transparent 128-bit integer with accessors rather than a Zig
//! packed struct. The bit layout is identical, so [`Style::bits`], equality,
//! and hashing behave the same way.
//!
//! The `bg` and `bgCell` helpers are not ported yet because they depend on
//! `page.Cell`; they will arrive with the page module.

use std::fmt::Write as _;

use super::color;
use super::color::RGB;
use super::page::{Cell, CellRgb, ContentTag};
use super::ref_counted_set::{Context, RefCountedSet};
use super::sgr;
use super::size;

/// The unique identifier for a style. This is at most the number of cells
/// that can fit into a terminal page.
pub type Id = size::StyleCountInt;

/// The ID to use for default styling.
pub const DEFAULT_ID: Id = 0;

const FG_SHIFT: u32 = 0;
const BG_SHIFT: u32 = 32;
const UNDERLINE_COLOR_SHIFT: u32 = 64;
const FLAGS_SHIFT: u32 = 96;
const UNDERLINE_SHIFT: u32 = FLAGS_SHIFT + 8;

const COLOR_MASK: u128 = 0xFFFF_FFFF;

const FLAG_BOLD: u128 = 1 << FLAGS_SHIFT;
const FLAG_ITALIC: u128 = 1 << (FLAGS_SHIFT + 1);
const FLAG_FAINT: u128 = 1 << (FLAGS_SHIFT + 2);
const FLAG_BLINK: u128 = 1 << (FLAGS_SHIFT + 3);
const FLAG_INVERSE: u128 = 1 << (FLAGS_SHIFT + 4);
const FLAG_INVISIBLE: u128 = 1 << (FLAGS_SHIFT + 5);
const FLAG_STRIKETHROUGH: u128 = 1 << (FLAGS_SHIFT + 6);
const FLAG_OVERLINE: u128 = 1 << (FLAGS_SHIFT + 7);
const FLAG_UNDERLINE_MASK: u128 = 0b111 << UNDERLINE_SHIFT;

/// The style attributes for a cell.
///
/// Unused bits must be zero so equal styles have identical bits. This lets us
/// compare and hash styles directly, with all zero bits for the default.
#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Style(u128);

/// The rendition fields selected by XTPUSHSGR.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RenditionMask {
    bits: u128,
    underline: bool,
    double_underline: bool,
}

impl RenditionMask {
    pub(super) fn from_params(params: &[u16]) -> Self {
        let mut mask = Self {
            bits: 0,
            underline: false,
            double_underline: false,
        };
        if params.is_empty() {
            mask.bits = u128::MAX;
            return mask;
        }

        for &param in params {
            mask.bits |= match param {
                1 => FLAG_BOLD,
                2 => FLAG_FAINT,
                3 => FLAG_ITALIC,
                4 => {
                    mask.underline = true;
                    0
                }
                5 => FLAG_BLINK,
                7 => FLAG_INVERSE,
                8 => FLAG_INVISIBLE,
                9 => FLAG_STRIKETHROUGH,
                21 => {
                    mask.double_underline = true;
                    0
                }
                10 | 30 => COLOR_MASK << FG_SHIFT,
                11 | 31 => COLOR_MASK << BG_SHIFT,
                _ => 0,
            };
        }
        mask
    }

    pub(super) fn restore(self, current: Style, saved: Style) -> Style {
        let mut result = Style((current.0 & !self.bits) | (saved.0 & self.bits));
        // Single/extended and double underline are separate selectors, but
        // the grid stores only one style. Restore the selected kind without
        // clearing an unselected kind when the saved kind was off.
        let selected = |underline| match underline {
            sgr::Underline::None => false,
            sgr::Underline::Double => self.double_underline,
            _ => self.underline,
        };
        if selected(saved.underline()) {
            result.set_underline(saved.underline());
        } else if selected(current.underline()) {
            result.set_underline(sgr::Underline::None);
        }
        result
    }
}

/// The color to use for bold text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoldColor {
    Color(RGB),
    Bright,
}

/// Options for resolving the foreground color.
#[derive(Debug, Clone, Copy)]
pub struct Fg<'a> {
    /// The default color to use if the style doesn't specify a foreground
    /// color and no configuration options override it.
    pub default: RGB,

    /// The current color palette. Required to map palette indexes to real
    /// color values.
    pub palette: &'a color::Palette,

    /// If specified, the color to use for bold text.
    pub bold: Option<BoldColor>,
}

impl Style {
    /// The default style (all zero bits).
    pub const DEFAULT: Self = Self(0);

    /// Build a style from its raw bits.
    pub const fn from_bits(bits: u128) -> Self {
        Self(bits)
    }

    /// The style as a single integer.
    pub const fn bits(self) -> u128 {
        self.0
    }

    /// True if the style is the default style.
    pub const fn is_default(self) -> bool {
        self.0 == 0
    }

    /// True if the style is equal to another style.
    pub const fn eql(self, other: Self) -> bool {
        self.0 == other.0
    }

    /// Return the foreground color.
    pub const fn fg_color(self) -> Color {
        Color(((self.0 >> FG_SHIFT) & COLOR_MASK) as u32)
    }

    /// Set the foreground color.
    pub const fn set_fg_color(&mut self, color: Color) {
        self.0 = (self.0 & !(COLOR_MASK << FG_SHIFT)) | ((color.bits() as u128) << FG_SHIFT);
    }

    /// Return the background color.
    pub const fn bg_color(self) -> Color {
        Color(((self.0 >> BG_SHIFT) & COLOR_MASK) as u32)
    }

    /// Set the background color.
    pub const fn set_bg_color(&mut self, color: Color) {
        self.0 = (self.0 & !(COLOR_MASK << BG_SHIFT)) | ((color.bits() as u128) << BG_SHIFT);
    }

    /// Return the underline color.
    pub const fn underline_color(self) -> Color {
        Color(((self.0 >> UNDERLINE_COLOR_SHIFT) & COLOR_MASK) as u32)
    }

    /// Set the underline color.
    pub const fn set_underline_color(&mut self, color: Color) {
        self.0 = (self.0 & !(COLOR_MASK << UNDERLINE_COLOR_SHIFT))
            | ((color.bits() as u128) << UNDERLINE_COLOR_SHIFT);
    }

    const fn flag(self, flag: u128) -> bool {
        self.0 & flag != 0
    }

    const fn set_flag(&mut self, flag: u128, value: bool) {
        if value {
            self.0 |= flag;
        } else {
            self.0 &= !flag;
        }
    }

    pub const fn bold(self) -> bool {
        self.flag(FLAG_BOLD)
    }

    pub const fn set_bold(&mut self, value: bool) {
        self.set_flag(FLAG_BOLD, value);
    }

    pub const fn italic(self) -> bool {
        self.flag(FLAG_ITALIC)
    }

    pub const fn set_italic(&mut self, value: bool) {
        self.set_flag(FLAG_ITALIC, value);
    }

    pub const fn faint(self) -> bool {
        self.flag(FLAG_FAINT)
    }

    pub const fn set_faint(&mut self, value: bool) {
        self.set_flag(FLAG_FAINT, value);
    }

    pub const fn blink(self) -> bool {
        self.flag(FLAG_BLINK)
    }

    pub const fn set_blink(&mut self, value: bool) {
        self.set_flag(FLAG_BLINK, value);
    }

    pub const fn inverse(self) -> bool {
        self.flag(FLAG_INVERSE)
    }

    pub const fn set_inverse(&mut self, value: bool) {
        self.set_flag(FLAG_INVERSE, value);
    }

    pub const fn invisible(self) -> bool {
        self.flag(FLAG_INVISIBLE)
    }

    pub const fn set_invisible(&mut self, value: bool) {
        self.set_flag(FLAG_INVISIBLE, value);
    }

    pub const fn strikethrough(self) -> bool {
        self.flag(FLAG_STRIKETHROUGH)
    }

    pub const fn set_strikethrough(&mut self, value: bool) {
        self.set_flag(FLAG_STRIKETHROUGH, value);
    }

    pub const fn overline(self) -> bool {
        self.flag(FLAG_OVERLINE)
    }

    pub const fn set_overline(&mut self, value: bool) {
        self.set_flag(FLAG_OVERLINE, value);
    }

    pub const fn underline(self) -> sgr::Underline {
        match ((self.0 >> UNDERLINE_SHIFT) & 0b111) as u8 {
            0 => sgr::Underline::None,
            1 => sgr::Underline::Single,
            2 => sgr::Underline::Double,
            3 => sgr::Underline::Curly,
            4 => sgr::Underline::Dotted,
            5 => sgr::Underline::Dashed,
            _ => sgr::Underline::None,
        }
    }

    pub const fn set_underline(&mut self, value: sgr::Underline) {
        self.0 = (self.0 & !FLAG_UNDERLINE_MASK) | ((value as u128) << UNDERLINE_SHIFT);
    }

    /// Return this style with an SGR attribute applied.
    pub const fn with_attribute(self, attr: sgr::Attribute<'_>) -> Self {
        let mut s = self;
        match attr {
            // Unknown attributes are ignored. They are common enough in real
            // output (a bare `38`, font selection `10`) that logging each one
            // costs more than the sequence itself.
            sgr::Attribute::Unknown(_) => {}
            sgr::Attribute::Unset => s = Self::DEFAULT,

            sgr::Attribute::Bold => s.set_bold(true),
            sgr::Attribute::Faint => s.set_faint(true),
            sgr::Attribute::ResetBold => {
                // Bold and faint share the same SGR code for reset.
                s.set_bold(false);
                s.set_faint(false);
            }
            sgr::Attribute::Italic => s.set_italic(true),
            sgr::Attribute::ResetItalic => s.set_italic(false),
            sgr::Attribute::Underline(v) => s.set_underline(v),
            sgr::Attribute::Overline => s.set_overline(true),
            sgr::Attribute::ResetOverline => s.set_overline(false),
            sgr::Attribute::Blink => s.set_blink(true),
            sgr::Attribute::ResetBlink => s.set_blink(false),
            sgr::Attribute::Inverse => s.set_inverse(true),
            sgr::Attribute::ResetInverse => s.set_inverse(false),
            sgr::Attribute::Invisible => s.set_invisible(true),
            sgr::Attribute::ResetInvisible => s.set_invisible(false),
            sgr::Attribute::Strikethrough => s.set_strikethrough(true),
            sgr::Attribute::ResetStrikethrough => s.set_strikethrough(false),

            sgr::Attribute::DirectColorFg(rgb) => {
                s.set_fg_color(Color::rgb(rgb));
            }
            sgr::Attribute::Fg8(name) | sgr::Attribute::BrightFg8(name) => {
                s.set_fg_color(Color::palette(name.cval()));
            }
            sgr::Attribute::Fg256(idx) => {
                s.set_fg_color(Color::palette(idx));
            }
            sgr::Attribute::ResetFg => s.set_fg_color(Color::NONE),

            sgr::Attribute::DirectColorBg(rgb) => {
                s.set_bg_color(Color::rgb(rgb));
            }
            sgr::Attribute::Bg8(name) | sgr::Attribute::BrightBg8(name) => {
                s.set_bg_color(Color::palette(name.cval()));
            }
            sgr::Attribute::Bg256(idx) => {
                s.set_bg_color(Color::palette(idx));
            }
            sgr::Attribute::ResetBg => s.set_bg_color(Color::NONE),

            sgr::Attribute::UnderlineColor(rgb) => {
                s.set_underline_color(Color::rgb(rgb));
            }
            sgr::Attribute::UnderlineColor256(idx) => {
                s.set_underline_color(Color::palette(idx));
            }
            sgr::Attribute::ResetUnderlineColor => {
                s.set_underline_color(Color::NONE);
            }
        }
        s
    }

    /// Returns the fg color for a cell with this style given the palette and
    /// various configuration options.
    pub fn fg(self, opts: Fg<'_>) -> RGB {
        // Note we don't pull the bold check to the top-level here because we
        // don't want to duplicate the conditional multiple times since
        // certain colors require more checks (e.g. `bold_is_bright`).
        match self.fg_color().value() {
            ColorValue::None => {
                match opts.bold {
                    Some(BoldColor::Color(v)) if self.bold() => return v,
                    _ => {}
                }

                opts.default
            }

            ColorValue::Palette(idx) => {
                if self.bold() && opts.bold.is_some() {
                    let bright_offset = color::Name::BRIGHT_BLACK.cval();
                    if idx < bright_offset {
                        return opts.palette[usize::from(idx + bright_offset)];
                    }
                }

                opts.palette[usize::from(idx)]
            }

            ColorValue::Rgb(rgb) => {
                match opts.bold {
                    Some(BoldColor::Color(v)) if self.bold() && rgb == opts.default => {
                        return v;
                    }
                    _ => {}
                }

                rgb
            }
        }
    }

    /// Returns the underline color for this style.
    pub fn resolved_underline_color(self, palette: &color::Palette) -> Option<RGB> {
        match self.underline_color().value() {
            ColorValue::None => None,
            ColorValue::Palette(idx) => Some(palette[usize::from(idx)]),
            ColorValue::Rgb(rgb) => Some(rgb),
        }
    }

    /// Returns the bg color for a cell with this style given the cell that
    /// has this style and the palette to use.
    ///
    /// Note that generally if a cell is a color-only cell, it SHOULD only
    /// have the default style, but this is meant to work with the default
    /// style as well.
    pub fn bg(self, cell: &Cell, palette: &color::Palette) -> Option<RGB> {
        match cell.content_tag() {
            ContentTag::BgColorPalette => Some(palette[usize::from(cell.content_palette())]),
            ContentTag::BgColorRgb => {
                let rgb = cell.content_rgb();
                Some(RGB::new(rgb.r, rgb.g, rgb.b))
            }

            _ => match self.bg_color().value() {
                ColorValue::None => None,
                ColorValue::Palette(idx) => Some(palette[usize::from(idx)]),
                ColorValue::Rgb(rgb) => Some(rgb),
            },
        }
    }

    /// Returns a bg-color-only cell from this style, if it exists.
    pub fn bg_cell(self) -> Option<Cell> {
        match self.bg_color().value() {
            ColorValue::None => None,
            ColorValue::Palette(idx) => {
                let mut cell = Cell::default();
                cell.set_content_palette(idx);
                Some(cell)
            }
            ColorValue::Rgb(rgb) => {
                let mut cell = Cell::default();
                cell.set_content_rgb(CellRgb {
                    r: rgb.r,
                    g: rgb.g,
                    b: rgb.b,
                });
                Some(cell)
            }
        }
    }

    /// Formatting to make debug logs easier to read by only including
    /// non-default attributes.
    pub fn debug_string(self) -> String {
        let mut out = String::from("Style{ ");

        let mut started = false;
        let mut item = |out: &mut String, name: &str, value: String| {
            if started {
                out.push_str(", ");
            }
            write!(out, "{name}={value}").unwrap();
            started = true;
        };

        // Flags.
        let mut flags = String::from("flags={ ");
        let mut flag_started = false;
        let mut flag = |flags: &mut String, name: &str| {
            if flag_started {
                flags.push_str(", ");
            }
            flags.push_str(name);
            flag_started = true;
        };

        if self.bold() {
            flag(&mut flags, "bold");
        }
        if self.italic() {
            flag(&mut flags, "italic");
        }
        if self.faint() {
            flag(&mut flags, "faint");
        }
        if self.blink() {
            flag(&mut flags, "blink");
        }
        if self.inverse() {
            flag(&mut flags, "inverse");
        }
        if self.invisible() {
            flag(&mut flags, "invisible");
        }
        if self.strikethrough() {
            flag(&mut flags, "strikethrough");
        }
        if self.overline() {
            flag(&mut flags, "overline");
        }
        if self.underline() != sgr::Underline::None {
            if flag_started {
                flags.push_str(", ");
            }
            write!(flags, "underline={:?}", self.underline()).unwrap();
        }
        flags.push_str(" }");
        item(&mut out, "flags", flags);

        // Colors.
        if self.fg_color().value() != ColorValue::None {
            item(&mut out, "fg_color", format!("{:?}", self.fg_color()));
        }
        if self.bg_color().value() != ColorValue::None {
            item(&mut out, "bg_color", format!("{:?}", self.bg_color()));
        }
        if self.underline_color().value() != ColorValue::None {
            item(
                &mut out,
                "underline_color",
                format!("{:?}", self.underline_color()),
            );
        }

        out.push_str(" }");
        out
    }

    /// Returns a formatter that renders this style as VT sequences.
    ///
    /// This always resets the style first (`\x1b[0m`) since a style is meant
    /// to be fully self-contained.
    pub const fn formatter_vt(&self) -> VTFormatter<'_> {
        VTFormatter {
            style: self,
            palette: None,
        }
    }

    /// Returns a formatter that renders this style as inline CSS properties.
    pub const fn formatter_html(&self) -> HtmlFormatter<'_> {
        HtmlFormatter {
            style: self,
            palette: None,
        }
    }

    /// Hash the style for use in a style set.
    pub const fn hash(&self) -> u64 {
        // Multiply the upper half (underline color and flags) by an odd
        // constant to spread its bits before combining it with the lower half
        // (foreground and background colors). This makes the hash sensitive
        // to which half a value comes from.
        const FIBONACCI_MULTIPLIER: u64 = 0x9e37_79b9_7f4a_7c15;

        let wide = self.0;
        let lo = wide as u64;
        let hi = (wide >> 64) as u64;
        let mut x = lo ^ hi.wrapping_mul(FIBONACCI_MULTIPLIER);

        // splitmix64 finalizer.
        x ^= x >> 30;
        x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
        x ^= x >> 27;
        x = x.wrapping_mul(0x94d0_49bb_1331_11eb);
        x ^= x >> 31;
        x
    }
}

/// A style color: either unset, a palette index, or an RGB value.
#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Color(u32);

/// A tagged-union view of a [`Color`], for switching on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorValue {
    None,
    Palette(u8),
    Rgb(RGB),
}

impl Color {
    /// The unset color.
    pub const NONE: Self = Self(0);

    /// A palette color.
    pub const fn palette(idx: u8) -> Self {
        Self(1 | ((idx as u32) << 8))
    }

    /// An RGB color.
    ///
    /// The data bits use the packed `r, g, b` byte order, matching Zig's
    /// `@bitCast` of the packed `RGB` struct.
    pub const fn rgb(value: RGB) -> Self {
        Self(2 | ((value.r as u32) | ((value.g as u32) << 8) | ((value.b as u32) << 16)) << 8)
    }

    /// Return the raw bits.
    pub const fn bits(self) -> u32 {
        self.0
    }

    /// Return the color as a tagged union.
    pub fn value(self) -> ColorValue {
        match self.0 as u8 {
            0 => {
                // Unused bits must be zero (see the Style doc comment). A
                // violation would make eql/hash disagree with value().
                debug_assert_eq!(self.0 >> 8, 0);
                ColorValue::None
            }
            1 => {
                debug_assert!(self.0 >> 8 <= u32::from(u8::MAX));
                ColorValue::Palette((self.0 >> 8) as u8)
            }
            2 => {
                let data = self.0 >> 8;
                ColorValue::Rgb(RGB::new(data as u8, (data >> 8) as u8, (data >> 16) as u8))
            }
            _ => unreachable!("invalid color tag"),
        }
    }
}

/// Formats a [`Style`] as VT sequences.
#[derive(Debug, Clone, Copy)]
pub struct VTFormatter<'a> {
    pub style: &'a Style,

    /// If set, palette colors are emitted as RGB values instead of palette
    /// indices.
    pub palette: Option<&'a color::Palette>,
}

impl VTFormatter<'_> {
    /// Write the VT representation of the style.
    pub fn write(&self, out: &mut String) {
        // Always reset the style. Styles are fully self-contained.
        out.push_str("\x1b[0m");

        if self.style.bold() {
            out.push_str("\x1b[1m");
        }
        if self.style.faint() {
            out.push_str("\x1b[2m");
        }
        if self.style.italic() {
            out.push_str("\x1b[3m");
        }
        if self.style.blink() {
            out.push_str("\x1b[5m");
        }
        if self.style.inverse() {
            out.push_str("\x1b[7m");
        }
        if self.style.invisible() {
            out.push_str("\x1b[8m");
        }
        if self.style.strikethrough() {
            out.push_str("\x1b[9m");
        }
        if self.style.overline() {
            out.push_str("\x1b[53m");
        }
        match self.style.underline() {
            sgr::Underline::None => {}
            sgr::Underline::Single => out.push_str("\x1b[4m"),
            sgr::Underline::Double => out.push_str("\x1b[4:2m"),
            sgr::Underline::Curly => out.push_str("\x1b[4:3m"),
            sgr::Underline::Dotted => out.push_str("\x1b[4:4m"),
            sgr::Underline::Dashed => out.push_str("\x1b[4:5m"),
        }

        // Various colors.
        self.append_color(out, 38, self.style.fg_color());
        self.append_color(out, 48, self.style.bg_color());
        self.append_color(out, 58, self.style.underline_color());
    }

    /// Append a standalone `\x1b[{prefix};5;{idx}m` or
    /// `\x1b[{prefix};2;{r};{g};{b}m` sequence.
    fn append_color(&self, out: &mut String, prefix: u8, value: Color) {
        match value.value() {
            ColorValue::None => {}

            ColorValue::Palette(idx) => {
                if let Some(palette) = self.palette {
                    append_color_rgb(out, prefix, palette[usize::from(idx)]);
                    return;
                }

                write!(out, "\x1b[{prefix};5;{idx}m").unwrap();
            }

            ColorValue::Rgb(rgb) => append_color_rgb(out, prefix, rgb),
        }
    }
}

fn append_color_rgb(out: &mut String, prefix: u8, rgb: RGB) {
    write!(out, "\x1b[{prefix};2;{};{};{}m", rgb.r, rgb.g, rgb.b).unwrap();
}

/// Formats a [`Style`] as inline CSS properties.
#[derive(Debug, Clone, Copy)]
pub struct HtmlFormatter<'a> {
    pub style: &'a Style,

    /// If set, palette colors are emitted as RGB values instead of CSS
    /// variables.
    pub palette: Option<&'a color::Palette>,
}

impl HtmlFormatter<'_> {
    /// Write the CSS representation of the style.
    pub fn write(&self, out: &mut String) {
        // Colors.
        self.format_color(out, "color", self.style.fg_color());
        self.format_color(out, "background-color", self.style.bg_color());
        self.format_color(out, "text-decoration-color", self.style.underline_color());

        // Text decoration line.
        let has_line = self.style.underline() != sgr::Underline::None
            || self.style.strikethrough()
            || self.style.overline()
            || self.style.blink();
        if has_line {
            out.push_str("text-decoration-line:");
            if self.style.underline() != sgr::Underline::None {
                out.push_str(" underline");
            }
            if self.style.strikethrough() {
                out.push_str(" line-through");
            }
            if self.style.overline() {
                out.push_str(" overline");
            }
            if self.style.blink() {
                out.push_str(" blink");
            }
            out.push(';');
        }

        // Text decoration style.
        match self.style.underline() {
            sgr::Underline::None => {}
            sgr::Underline::Single => {
                out.push_str("text-decoration-style: solid;");
            }
            sgr::Underline::Double => {
                out.push_str("text-decoration-style: double;");
            }
            sgr::Underline::Curly => {
                out.push_str("text-decoration-style: wavy;");
            }
            sgr::Underline::Dotted => {
                out.push_str("text-decoration-style: dotted;");
            }
            sgr::Underline::Dashed => {
                out.push_str("text-decoration-style: dashed;");
            }
        }

        if self.style.bold() {
            out.push_str("font-weight: bold;");
        }
        if self.style.italic() {
            out.push_str("font-style: italic;");
        }
        if self.style.faint() {
            out.push_str("opacity: 0.5;");
        }
        if self.style.invisible() {
            out.push_str("visibility: hidden;");
        }
        if self.style.inverse() {
            out.push_str("filter: invert(100%);");
        }
    }

    fn format_color(&self, out: &mut String, property: &str, color: Color) {
        match color.value() {
            ColorValue::None => {}

            ColorValue::Palette(idx) => {
                if let Some(palette) = self.palette {
                    let rgb = palette[usize::from(idx)];
                    format_color_rgb(out, property, rgb);
                } else {
                    write!(out, "{property}: var(--vt-palette-{idx});").unwrap();
                }
            }

            ColorValue::Rgb(rgb) => format_color_rgb(out, property, rgb),
        }
    }
}

fn format_color_rgb(out: &mut String, property: &str, rgb: RGB) {
    write!(out, "{property}: rgb({}, {}, {});", rgb.r, rgb.g, rgb.b).unwrap();
}

/// Hashing and equality for a [`Set`].
#[derive(Debug, Clone, Copy, Default)]
pub struct SetContext;

impl Context<Style> for SetContext {
    fn hash(&self, value: &Style) -> u64 {
        value.hash()
    }

    fn eql(&self, a: &Style, b: &Style) -> bool {
        a.eql(*b)
    }
}

/// A reference-counted set of styles.
pub type Set = RefCountedSet<Style, Id, size::CellCountInt, SetContext>;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::size::OffsetBuf;

    fn rgb(r: u8, g: u8, b: u8) -> RGB {
        RGB::new(r, g, b)
    }

    fn style(f: impl FnOnce(&mut Style)) -> Style {
        let mut s = Style::DEFAULT;
        f(&mut s);
        s
    }

    fn vt(style: &Style) -> String {
        let mut out = String::new();
        style.formatter_vt().write(&mut out);
        out
    }

    fn html(style: &Style) -> String {
        let mut out = String::new();
        style.formatter_html().write(&mut out);
        out
    }

    #[test]
    fn layout() {
        assert_eq!(16, std::mem::size_of::<Style>());
        assert_eq!(0, Style::DEFAULT.bits());
        assert_eq!(0, Style::default().bits());
        assert_eq!(4, std::mem::size_of::<Color>());
    }

    #[test]
    fn color_constructors_leave_unused_bits_zero() {
        assert_eq!(0, Color::NONE.bits());
        assert_eq!(0x0000_2A01, Color::palette(42).bits());
        assert_eq!(0x0302_0102, Color::rgb(rgb(1, 2, 3)).bits());
    }

    #[test]
    fn color_values() {
        assert_eq!(ColorValue::None, Color::NONE.value());
        assert_eq!(ColorValue::Palette(42), Color::palette(42).value());
        assert_eq!(
            ColorValue::Rgb(rgb(1, 2, 3)),
            Color::rgb(rgb(1, 2, 3)).value()
        );
        assert_eq!(
            ColorValue::Rgb(rgb(0, 0, 0)),
            Color::rgb(rgb(0, 0, 0)).value()
        );
    }

    #[test]
    fn hash_distinguishes_the_same_value_in_different_fields() {
        let styles = [
            Style::DEFAULT,
            style(|s| s.set_fg_color(Color::palette(1))),
            style(|s| s.set_bg_color(Color::palette(1))),
            style(|s| s.set_underline_color(Color::palette(1))),
            style(|s| s.set_fg_color(Color::rgb(rgb(1, 2, 3)))),
            style(|s| s.set_underline_color(Color::rgb(rgb(1, 2, 3)))),
            style(|s| s.set_bold(true)),
            style(|s| s.set_underline(sgr::Underline::Single)),
            style(|s| {
                s.set_fg_color(Color::palette(1));
                s.set_underline_color(Color::palette(1));
            }),
            style(|s| {
                s.set_bg_color(Color::palette(0));
                s.set_bold(true);
            }),
        ];

        for (i, a) in styles.iter().enumerate() {
            // Hashing is a pure function of the value.
            assert_eq!(a.hash(), a.hash());
            assert!(a.eql(*a));

            for b in &styles[i + 1..] {
                assert!(!a.eql(*b));
                assert_ne!(a.hash(), b.hash());
            }
        }
    }

    #[test]
    fn with_attribute_reset_bold_clears_bold_and_faint_only() {
        let s = style(|s| {
            s.set_bold(true);
            s.set_faint(true);
            s.set_italic(true);
        });
        let expected = style(|s| s.set_italic(true));

        let actual = s.with_attribute(sgr::Attribute::ResetBold);
        assert_eq!(expected.bits(), actual.bits());
    }

    #[test]
    fn with_attribute_colors() {
        let mut s = Style::DEFAULT;

        s = s.with_attribute(sgr::Attribute::DirectColorFg(rgb(1, 2, 3)));
        assert_eq!(ColorValue::Rgb(rgb(1, 2, 3)), s.fg_color().value());

        s = s.with_attribute(sgr::Attribute::Fg8(color::Name::RED));
        assert_eq!(ColorValue::Palette(1), s.fg_color().value());

        s = s.with_attribute(sgr::Attribute::BrightFg8(color::Name::BRIGHT_YELLOW));
        assert_eq!(ColorValue::Palette(11), s.fg_color().value());

        s = s.with_attribute(sgr::Attribute::Fg256(200));
        assert_eq!(ColorValue::Palette(200), s.fg_color().value());

        s = s.with_attribute(sgr::Attribute::ResetFg);
        assert_eq!(ColorValue::None, s.fg_color().value());

        s = s.with_attribute(sgr::Attribute::DirectColorBg(rgb(4, 5, 6)));
        assert_eq!(ColorValue::Rgb(rgb(4, 5, 6)), s.bg_color().value());

        s = s.with_attribute(sgr::Attribute::Bg256(9));
        assert_eq!(ColorValue::Palette(9), s.bg_color().value());

        s = s.with_attribute(sgr::Attribute::ResetBg);
        assert_eq!(ColorValue::None, s.bg_color().value());

        s = s.with_attribute(sgr::Attribute::UnderlineColor(rgb(7, 8, 9)));
        assert_eq!(ColorValue::Rgb(rgb(7, 8, 9)), s.underline_color().value());

        s = s.with_attribute(sgr::Attribute::UnderlineColor256(3));
        assert_eq!(ColorValue::Palette(3), s.underline_color().value());

        s = s.with_attribute(sgr::Attribute::ResetUnderlineColor);
        assert_eq!(ColorValue::None, s.underline_color().value());

        let reset = s.with_attribute(sgr::Attribute::Unset);
        assert_eq!(0, reset.bits());
    }

    // ---- VT formatting ----

    #[test]
    fn vt_formatting_empty() {
        assert_eq!("\x1b[0m", vt(&Style::DEFAULT));
    }

    #[test]
    fn vt_formatting_flags() {
        assert_eq!("\x1b[0m\x1b[1m", vt(&style(|s| s.set_bold(true))));
        assert_eq!("\x1b[0m\x1b[2m", vt(&style(|s| s.set_faint(true))));
        assert_eq!("\x1b[0m\x1b[3m", vt(&style(|s| s.set_italic(true))));
        assert_eq!("\x1b[0m\x1b[5m", vt(&style(|s| s.set_blink(true))));
        assert_eq!("\x1b[0m\x1b[7m", vt(&style(|s| s.set_inverse(true))));
        assert_eq!("\x1b[0m\x1b[8m", vt(&style(|s| s.set_invisible(true))));
        assert_eq!("\x1b[0m\x1b[9m", vt(&style(|s| s.set_strikethrough(true))));
        assert_eq!("\x1b[0m\x1b[53m", vt(&style(|s| s.set_overline(true))));
    }

    #[test]
    fn vt_formatting_underline() {
        assert_eq!(
            "\x1b[0m\x1b[4m",
            vt(&style(|s| s.set_underline(sgr::Underline::Single)))
        );
        assert_eq!(
            "\x1b[0m\x1b[4:2m",
            vt(&style(|s| s.set_underline(sgr::Underline::Double)))
        );
        assert_eq!(
            "\x1b[0m\x1b[4:3m",
            vt(&style(|s| s.set_underline(sgr::Underline::Curly)))
        );
        assert_eq!(
            "\x1b[0m\x1b[4:4m",
            vt(&style(|s| s.set_underline(sgr::Underline::Dotted)))
        );
        assert_eq!(
            "\x1b[0m\x1b[4:5m",
            vt(&style(|s| s.set_underline(sgr::Underline::Dashed)))
        );
    }

    #[test]
    fn vt_formatting_colors() {
        assert_eq!(
            "\x1b[0m\x1b[38;5;42m",
            vt(&style(|s| s.set_fg_color(Color::palette(42))))
        );
        assert_eq!(
            "\x1b[0m\x1b[38;2;255;128;64m",
            vt(&style(|s| s.set_fg_color(Color::rgb(rgb(255, 128, 64)))))
        );
        assert_eq!(
            "\x1b[0m\x1b[48;5;7m",
            vt(&style(|s| s.set_bg_color(Color::palette(7))))
        );
        assert_eq!(
            "\x1b[0m\x1b[48;2;32;64;96m",
            vt(&style(|s| s.set_bg_color(Color::rgb(rgb(32, 64, 96)))))
        );
        assert_eq!(
            "\x1b[0m\x1b[58;5;15m",
            vt(&style(|s| s.set_underline_color(Color::palette(15))))
        );
        assert_eq!(
            "\x1b[0m\x1b[58;2;200;100;50m",
            vt(&style(|s| {
                s.set_underline_color(Color::rgb(rgb(200, 100, 50)))
            }))
        );
    }

    #[test]
    fn vt_formatting_multiple_flags() {
        let s = style(|s| {
            s.set_bold(true);
            s.set_italic(true);
            s.set_underline(sgr::Underline::Single);
        });
        assert_eq!("\x1b[0m\x1b[1m\x1b[3m\x1b[4m", vt(&s));
    }

    #[test]
    fn vt_formatting_all_flags() {
        let s = style(|s| {
            s.set_bold(true);
            s.set_faint(true);
            s.set_italic(true);
            s.set_blink(true);
            s.set_inverse(true);
            s.set_invisible(true);
            s.set_strikethrough(true);
            s.set_overline(true);
            s.set_underline(sgr::Underline::Curly);
        });
        assert_eq!(
            "\x1b[0m\x1b[1m\x1b[2m\x1b[3m\x1b[5m\x1b[7m\x1b[8m\x1b[9m\x1b[53m\x1b[4:3m",
            vt(&s)
        );
    }

    #[test]
    fn vt_formatting_combined_colors_and_flags() {
        let s = style(|s| {
            s.set_fg_color(Color::rgb(rgb(255, 0, 0)));
            s.set_bg_color(Color::palette(8));
            s.set_underline_color(Color::rgb(rgb(0, 255, 0)));
            s.set_bold(true);
            s.set_italic(true);
            s.set_underline(sgr::Underline::Double);
        });
        assert_eq!(
            "\x1b[0m\x1b[1m\x1b[3m\x1b[4:2m\x1b[38;2;255;0;0m\x1b[48;5;8m\x1b[58;2;0;255;0m",
            vt(&s)
        );
    }

    #[test]
    fn vt_formatting_all_colors_rgb() {
        let s = style(|s| {
            s.set_fg_color(Color::rgb(rgb(10, 20, 30)));
            s.set_bg_color(Color::rgb(rgb(40, 50, 60)));
            s.set_underline_color(Color::rgb(rgb(70, 80, 90)));
        });
        assert_eq!(
            "\x1b[0m\x1b[38;2;10;20;30m\x1b[48;2;40;50;60m\x1b[58;2;70;80;90m",
            vt(&s)
        );
    }

    #[test]
    fn vt_formatting_all_colors_palette() {
        let s = style(|s| {
            s.set_fg_color(Color::palette(1));
            s.set_bg_color(Color::palette(2));
            s.set_underline_color(Color::palette(3));
        });
        assert_eq!("\x1b[0m\x1b[38;5;1m\x1b[48;5;2m\x1b[58;5;3m", vt(&s));
    }

    #[test]
    fn vt_formatting_palette_with_palette_set_emits_rgb() {
        let s = style(|s| s.set_fg_color(Color::palette(1)));
        let palette = color::DEFAULT;
        let mut formatter = s.formatter_vt();
        formatter.palette = Some(&palette);

        let mut out = String::new();
        formatter.write(&mut out);
        assert_eq!("\x1b[0m\x1b[38;2;204;102;102m", out);
    }

    #[test]
    fn vt_formatting_all_palette_colors_with_palette_set() {
        let s = style(|s| {
            s.set_fg_color(Color::palette(1));
            s.set_bg_color(Color::palette(2));
            s.set_underline_color(Color::palette(3));
        });
        let palette = color::DEFAULT;
        let mut formatter = s.formatter_vt();
        formatter.palette = Some(&palette);

        let mut out = String::new();
        formatter.write(&mut out);
        assert_eq!(
            "\x1b[0m\x1b[38;2;204;102;102m\x1b[48;2;181;189;104m\x1b[58;2;240;198;116m",
            out
        );
    }

    // ---- HTML formatting ----

    #[test]
    fn html_formatting_basic_bold() {
        assert_eq!("font-weight: bold;", html(&style(|s| s.set_bold(true))));
    }

    #[test]
    fn html_formatting_fg_color_rgb() {
        assert_eq!(
            "color: rgb(255, 128, 64);",
            html(&style(|s| s.set_fg_color(Color::rgb(rgb(255, 128, 64)))))
        );
    }

    #[test]
    fn html_formatting_bg_color_palette() {
        assert_eq!(
            "background-color: var(--vt-palette-7);",
            html(&style(|s| s.set_bg_color(Color::palette(7))))
        );
    }

    #[test]
    fn html_formatting_combined_colors_and_flags() {
        let s = style(|s| {
            s.set_fg_color(Color::rgb(rgb(255, 0, 0)));
            s.set_bg_color(Color::rgb(rgb(0, 0, 255)));
            s.set_bold(true);
            s.set_italic(true);
        });
        let result = html(&s);
        assert!(result.contains("color: rgb(255, 0, 0);"));
        assert!(result.contains("background-color: rgb(0, 0, 255);"));
        assert!(result.contains("font-weight: bold;"));
        assert!(result.contains("font-style: italic;"));
    }

    #[test]
    fn html_formatting_single_decoration_line() {
        let result = html(&style(|s| s.set_underline(sgr::Underline::Single)));
        assert!(result.contains("text-decoration-line: underline;"));
        assert!(result.contains("text-decoration-style: solid;"));
    }

    #[test]
    fn html_formatting_multiple_decoration_lines() {
        let s = style(|s| {
            s.set_underline(sgr::Underline::Curly);
            s.set_strikethrough(true);
            s.set_overline(true);
        });
        let result = html(&s);
        assert!(result.contains("text-decoration-line: underline line-through overline;"));
        assert!(result.contains("text-decoration-style: wavy;"));
    }

    #[test]
    fn html_formatting_palette_with_palette_set_emits_rgb() {
        let s = style(|s| s.set_bg_color(Color::palette(7)));
        let palette = color::DEFAULT;
        let mut formatter = s.formatter_html();
        formatter.palette = Some(&palette);

        let mut out = String::new();
        formatter.write(&mut out);
        assert_eq!("background-color: rgb(197, 200, 198);", out);
    }

    #[test]
    fn html_formatting_all_palette_colors_with_palette_set() {
        let s = style(|s| {
            s.set_fg_color(Color::palette(1));
            s.set_bg_color(Color::palette(2));
            s.set_underline_color(Color::palette(3));
        });
        let palette = color::DEFAULT;
        let mut formatter = s.formatter_html();
        formatter.palette = Some(&palette);

        let mut out = String::new();
        formatter.write(&mut out);
        assert_eq!(
            "color: rgb(204, 102, 102);background-color: rgb(181, 189, 104);text-decoration-color: rgb(240, 198, 116);",
            out
        );
    }

    // ---- Set ----

    #[test]
    fn set_basic_usage() {
        let layout = Set::layout(16);
        let mut buf = vec![0u128; layout.total_size.div_ceil(16)];
        let base = buf.as_mut_ptr().cast::<u8>();

        let style1 = style(|s| s.set_bold(true));
        let style2 = style(|s| s.set_italic(true));

        let mut set = unsafe { Set::init(OffsetBuf::init(base), layout, SetContext) };

        // Add style.
        let id = unsafe { set.add(base, style1) }.unwrap();
        assert!(id > 0);

        // Second add should return the same metadata.
        {
            let id2 = unsafe { set.add(base, style1) }.unwrap();
            assert_eq!(id, id2);
        }

        // Look it up.
        {
            let v = unsafe { set.get(base, id) };
            assert!(v.bold());

            let v2 = unsafe { set.get(base, id) };
            assert_eq!(v, v2);
        }

        // Add a second style.
        let id2 = unsafe { set.add(base, style2) }.unwrap();

        {
            let v = unsafe { set.get(base, id2) };
            assert!(v.italic());
        }

        // Ref count.
        assert_eq!(2, unsafe { set.ref_count(base, id) });
        assert_eq!(1, unsafe { set.ref_count(base, id2) });

        // Release.
        unsafe { set.release(base, id) };
        assert_eq!(1, unsafe { set.ref_count(base, id) });
        unsafe { set.release(base, id2) };
        assert_eq!(0, unsafe { set.ref_count(base, id2) });

        // We added the first one twice.
        unsafe { set.release(base, id) };
        assert_eq!(0, unsafe { set.ref_count(base, id) });
    }

    #[test]
    fn set_capacities() {
        // We want to support at least this many styles without overflowing.
        let _ = Set::layout(16384);
    }

    #[test]
    fn set_zero_capacity() {
        // A zero-capacity set is a valid special case (see Layout.init).
        let layout = Set::layout(0);
        assert_eq!(0, layout.total_size);

        // Allocate a nonzero buffer filled with 0xFF to simulate the set
        // being embedded in a larger structure. Lookups must not probe the
        // zero-size table.
        let mut buf = [u128::MAX; 4];
        let base = buf.as_mut_ptr().cast::<u8>();
        let size = std::mem::size_of_val(&buf);
        unsafe {
            std::ptr::write_bytes(base, 0xFF, size);
        }

        let mut set = unsafe { Set::init(OffsetBuf::init(base), layout, SetContext) };

        let style1 = style(|s| s.set_bold(true));
        assert_eq!(None, unsafe { set.lookup(base, &style1) });
        assert_eq!(
            Err(super::super::ref_counted_set::AddError::OutOfMemory),
            unsafe { set.add(base, style1) }
        );
        assert_eq!(0, set.count());

        // The adjacent memory must be untouched.
        for i in 0..size {
            assert_eq!(0xFF, unsafe { *base.add(i) });
        }
    }
}
