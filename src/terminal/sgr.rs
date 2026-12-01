//! SGR (Select Graphic Rendition) attribute parsing and types.
//!
//! This is a port of `src/terminal/sgr.zig`.
//!
//! # Divergence from Ghostty
//!
//! The libghostty C ABI tag/payload machinery (`Attribute.C`,
//! `Attribute.Value`, `cval`) is not ported; it belongs to the C bindings
//! layer. [`Attribute::Unknown`] borrows the parameter list, so the attribute
//! carries a lifetime in Rust.

use super::color;
use super::color::RGB;
use super::parser::SepList;

/// Attribute type for SGR.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Attribute<'a> {
    /// Unset all attributes.
    Unset,

    /// Unknown attribute; the raw CSI command parameters are here.
    Unknown(Unknown<'a>),

    /// Bold the text.
    Bold,
    ResetBold,

    /// Italic text.
    Italic,
    ResetItalic,

    /// Faint/dim text.
    ///
    /// Note: resetting faint uses the same SGR code as resetting bold.
    Faint,

    /// Underline the text.
    Underline(Underline),
    UnderlineColor(RGB),
    UnderlineColor256(u8),
    ResetUnderlineColor,

    /// Overline the text.
    Overline,
    ResetOverline,

    /// Blink the text.
    Blink,
    ResetBlink,

    /// Invert fg/bg colors.
    Inverse,
    ResetInverse,

    /// Invisible.
    Invisible,
    ResetInvisible,

    /// Strikethrough the text.
    Strikethrough,
    ResetStrikethrough,

    /// Set foreground color as RGB values.
    DirectColorFg(RGB),

    /// Set background color as RGB values.
    DirectColorBg(RGB),

    /// Set the background/foreground as a named color attribute.
    Bg8(color::Name),
    Fg8(color::Name),

    /// Reset the fg/bg to their default values.
    ResetFg,
    ResetBg,

    /// Set the background/foreground as a named bright color attribute.
    BrightBg8(color::Name),
    BrightFg8(color::Name),

    /// Set background color as 256-color palette.
    Bg256(u8),

    /// Set foreground color as 256-color palette.
    Fg256(u8),
}

/// An unknown SGR attribute.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Unknown<'a> {
    /// The full SGR input.
    pub full: &'a [u16],

    /// The remaining input where parsing got stuck.
    pub partial: &'a [u16],
}

/// Underline styles.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Underline {
    None = 0,
    Single = 1,
    Double = 2,
    Curly = 3,
    Dotted = 4,
    Dashed = 5,
}

impl Underline {
    /// Build an underline style from its raw SGR value.
    pub const fn from_u8(value: u8) -> Option<Self> {
        Some(match value {
            0 => Self::None,
            1 => Self::Single,
            2 => Self::Double,
            3 => Self::Curly,
            4 => Self::Dotted,
            5 => Self::Dashed,
            _ => return None,
        })
    }
}

/// Parses the attributes from a list of SGR parameters.
#[derive(Debug, Clone, Copy)]
pub struct Parser<'a> {
    /// The full parameter list for the sequence.
    pub params: &'a [u16],

    /// Which parameter separators are colons.
    pub params_sep: SepList,

    /// The next parameter index to parse.
    pub idx: usize,
}

impl Default for Parser<'_> {
    fn default() -> Self {
        Self::EMPTY
    }
}

impl<'a> Parser<'a> {
    /// An empty parser.
    pub const EMPTY: Self = Self {
        params: &[],
        params_sep: SepList::EMPTY,
        idx: 0,
    };
}

impl<'a> Iterator for Parser<'a> {
    type Item = Attribute<'a>;

    /// Return the next attribute, or `None` when there are no more.
    fn next(&mut self) -> Option<Self::Item> {
        if self.idx >= self.params.len() {
            // We're more likely to not be done than to be done.

            // Add one to ensure we don't loop on unset. If we're at index
            // zero then it means we have an empty list, and an empty list
            // implicitly means unset; otherwise we're done.
            let idx = self.idx;
            self.idx += 1;
            return if idx == 0 {
                Some(Attribute::Unset)
            } else {
                None
            };
        }

        // Copy the parameter slice out so that we can mutate `self.idx`
        // while keeping the returned attribute borrowed from the input.
        let params = self.params;
        let slice = &params[self.idx..];
        let colon = self.params_sep.is_set(self.idx);
        self.idx += 1;

        // Our last one will have an idx be the last value.
        if slice.is_empty() {
            return None;
        }

        // If we have a colon separator then ensure we're parsing a value
        // that allows it.
        if colon && !matches!(slice[0], 4 | 38 | 48 | 58) {
            // Consume all the colon separated values and return them as
            // unknown.
            let start = self.idx;
            while self.params_sep.is_set(self.idx) {
                self.idx += 1;
            }
            self.idx += 1;
            return Some(Attribute::Unknown(Unknown {
                full: params,
                partial: &slice[..usize::min(self.idx - start + 1, slice.len())],
            }));
        }

        let attr = match slice[0] {
            0 => Some(Attribute::Unset),

            1 => Some(Attribute::Bold),

            2 => Some(Attribute::Faint),

            3 => Some(Attribute::Italic),

            4 => {
                if !colon {
                    Some(Attribute::Underline(Underline::Single))
                } else if slice.len() < 2 {
                    // A trailing colon with no following sub-param (e.g.
                    // "ESC[58:4:m") leaves the colon separator bit set on
                    // the last param without adding another entry.
                    //
                    // Invalid/unknown SGRs fall through as unknown.
                    None
                } else if self.is_colon() {
                    // Too many colon-separated sub-params.
                    self.consume_unknown_colon();
                    None
                } else {
                    self.idx += 1;
                    Some(Attribute::Underline(match slice[1] {
                        0 => Underline::None,
                        1 => Underline::Single,
                        2 => Underline::Double,
                        3 => Underline::Curly,
                        4 => Underline::Dotted,
                        5 => Underline::Dashed,

                        // For unknown underline styles, just render a single
                        // underline.
                        _ => Underline::Single,
                    }))
                }
            }

            5 | 6 => Some(Attribute::Blink),

            7 => Some(Attribute::Inverse),

            8 => Some(Attribute::Invisible),

            9 => Some(Attribute::Strikethrough),

            21 => Some(Attribute::Underline(Underline::Double)),

            22 => Some(Attribute::ResetBold),

            23 => Some(Attribute::ResetItalic),

            24 => Some(Attribute::Underline(Underline::None)),

            25 => Some(Attribute::ResetBlink),

            27 => Some(Attribute::ResetInverse),

            28 => Some(Attribute::ResetInvisible),

            29 => Some(Attribute::ResetStrikethrough),

            30..=37 => Some(Attribute::Fg8(color::Name((slice[0] - 30) as u8))),

            38 => {
                let mut result = None;
                if slice.len() >= 2 {
                    match slice[1] {
                        // `2` indicates direct-color (r, g, b). We need at
                        // least 3 more params for this to make sense.
                        2 => {
                            result = self
                                .parse_direct_color(slice, colon)
                                .map(Attribute::DirectColorFg);
                        }

                        // `5` indicates indexed color.
                        5 if slice.len() >= 3 => {
                            self.idx += 2;
                            result = Some(Attribute::Fg256(slice[2] as u8));
                        }

                        _ => {}
                    }
                }
                result
            }

            39 => Some(Attribute::ResetFg),

            40..=47 => Some(Attribute::Bg8(color::Name((slice[0] - 40) as u8))),

            48 => {
                let mut result = None;
                if slice.len() >= 2 {
                    match slice[1] {
                        2 => {
                            result = self
                                .parse_direct_color(slice, colon)
                                .map(Attribute::DirectColorBg);
                        }

                        5 if slice.len() >= 3 => {
                            self.idx += 2;
                            result = Some(Attribute::Bg256(slice[2] as u8));
                        }

                        _ => {}
                    }
                }
                result
            }

            49 => Some(Attribute::ResetBg),

            53 => Some(Attribute::Overline),
            55 => Some(Attribute::ResetOverline),

            58 => {
                let mut result = None;
                if slice.len() >= 2 {
                    match slice[1] {
                        2 => {
                            result = self
                                .parse_direct_color(slice, colon)
                                .map(Attribute::UnderlineColor);
                        }

                        5 if slice.len() >= 3 => {
                            self.idx += 2;
                            result = Some(Attribute::UnderlineColor256(slice[2] as u8));
                        }

                        _ => {}
                    }
                }
                result
            }

            59 => Some(Attribute::ResetUnderlineColor),

            // 82 instead of 90 to offset to "bright" colors.
            90..=97 => Some(Attribute::BrightFg8(color::Name((slice[0] - 82) as u8))),

            100..=107 => Some(Attribute::BrightBg8(color::Name((slice[0] - 92) as u8))),

            _ => None,
        };

        if let Some(attr) = attr {
            return Some(attr);
        }

        Some(Attribute::Unknown(Unknown {
            full: params,
            partial: slice,
        }))
    }
}

impl<'a> Parser<'a> {
    fn parse_direct_color(&mut self, slice: &[u16], colon: bool) -> Option<RGB> {
        // Any direct color style must have at least 5 values.
        if slice.len() < 5 {
            return None;
        }

        // Only used for direct color sets (38, 48, 58) and subparam 2.
        debug_assert_eq!(slice[1], 2);

        // Note: values should be 0 to 255. If they aren't, the behavior is
        // undefined, so they are just truncated.

        // If we don't have a colon, then we expect exactly 3 semicolon
        // separated values.
        if !colon {
            self.idx += 4;
            return Some(RGB::new(slice[2] as u8, slice[3] as u8, slice[4] as u8));
        }

        // We have a colon, so there may be either 5 or 6 values depending on
        // whether the color space is present.
        match self.count_colon() {
            3 => {
                self.idx += 4;
                Some(RGB::new(slice[2] as u8, slice[3] as u8, slice[4] as u8))
            }

            4 => {
                self.idx += 5;
                Some(RGB::new(slice[3] as u8, slice[4] as u8, slice[5] as u8))
            }

            _ => {
                self.consume_unknown_colon();
                None
            }
        }
    }

    /// Return true if the present position has a colon separator.
    ///
    /// This is always false for the last value since it has no separator.
    const fn is_colon(&self) -> bool {
        self.params_sep.is_set(self.idx)
    }

    const fn count_colon(&self) -> usize {
        let mut count = 0;
        let mut idx = self.idx;
        while idx + 1 < self.params.len() && self.params_sep.is_set(idx) {
            count += 1;
            idx += 1;
        }
        count
    }

    /// Consume all the remaining parameters separated by a colon.
    const fn consume_unknown_colon(&mut self) {
        let count = self.count_colon();
        self.idx += count + 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::parser::SepList;

    fn rgb(r: u8, g: u8, b: u8) -> RGB {
        RGB::new(r, g, b)
    }

    fn test_parse(params: &'static [u16]) -> Attribute<'static> {
        let mut p = Parser {
            params,
            params_sep: SepList::EMPTY,
            idx: 0,
        };
        p.next().unwrap()
    }

    fn test_parse_colon(params: &'static [u16]) -> Attribute<'static> {
        let mut sep = SepList::EMPTY;
        for i in 0..params.len() - 1 {
            sep.set(i);
        }
        let mut p = Parser {
            params,
            params_sep: sep,
            idx: 0,
        };
        p.next().unwrap()
    }

    fn sep_at(indexes: &[usize]) -> SepList {
        let mut list = SepList::EMPTY;
        for &idx in indexes {
            list.set(idx);
        }
        list
    }

    fn underline(attr: &Attribute<'_>) -> Underline {
        match attr {
            Attribute::Underline(style) => *style,
            other => panic!("expected underline, got {other:?}"),
        }
    }

    fn direct_fg(attr: &Attribute<'_>) -> RGB {
        match attr {
            Attribute::DirectColorFg(color) => *color,
            other => panic!("expected direct_color_fg, got {other:?}"),
        }
    }

    fn direct_bg(attr: &Attribute<'_>) -> RGB {
        match attr {
            Attribute::DirectColorBg(color) => *color,
            other => panic!("expected direct_color_bg, got {other:?}"),
        }
    }

    fn underline_color(attr: &Attribute<'_>) -> RGB {
        match attr {
            Attribute::UnderlineColor(color) => *color,
            other => panic!("expected underline_color, got {other:?}"),
        }
    }

    fn fg8(attr: &Attribute<'_>) -> color::Name {
        match attr {
            Attribute::Fg8(name) => *name,
            other => panic!("expected 8_fg, got {other:?}"),
        }
    }

    fn bg8(attr: &Attribute<'_>) -> color::Name {
        match attr {
            Attribute::Bg8(name) => *name,
            other => panic!("expected 8_bg, got {other:?}"),
        }
    }

    fn bright_fg8(attr: &Attribute<'_>) -> color::Name {
        match attr {
            Attribute::BrightFg8(name) => *name,
            other => panic!("expected 8_bright_fg, got {other:?}"),
        }
    }

    fn bright_bg8(attr: &Attribute<'_>) -> color::Name {
        match attr {
            Attribute::BrightBg8(name) => *name,
            other => panic!("expected 8_bright_bg, got {other:?}"),
        }
    }

    #[test]
    fn parser_basics() {
        assert_eq!(Attribute::Unset, test_parse(&[]));
        assert_eq!(Attribute::Unset, test_parse(&[0]));

        {
            let v = test_parse(&[38, 2, 40, 44, 52]);
            assert_eq!(rgb(40, 44, 52), direct_fg(&v));
        }

        assert!(matches!(
            test_parse(&[38, 2, 44, 52]),
            Attribute::Unknown(_)
        ));

        {
            let v = test_parse(&[48, 2, 40, 44, 52]);
            assert_eq!(rgb(40, 44, 52), direct_bg(&v));
        }

        assert!(matches!(
            test_parse(&[48, 2, 44, 52]),
            Attribute::Unknown(_)
        ));
    }

    #[test]
    fn parser_multiple() {
        let mut p = Parser {
            params: &[0, 38, 2, 40, 44, 52],
            params_sep: SepList::EMPTY,
            idx: 0,
        };
        assert_eq!(Some(Attribute::Unset), p.next());
        assert!(matches!(p.next(), Some(Attribute::DirectColorFg(_))));
        assert_eq!(None, p.next());
        assert_eq!(None, p.next());
    }

    #[test]
    fn unsupported_with_colon() {
        let mut p = Parser {
            params: &[0, 4, 1],
            params_sep: sep_at(&[0]),
            idx: 0,
        };
        assert!(matches!(p.next(), Some(Attribute::Unknown(_))));
        assert_eq!(Some(Attribute::Bold), p.next());
        assert_eq!(None, p.next());
    }

    #[test]
    fn unsupported_with_multiple_colon() {
        let mut p = Parser {
            params: &[0, 4, 2, 1],
            params_sep: sep_at(&[0, 1]),
            idx: 0,
        };
        assert!(matches!(p.next(), Some(Attribute::Unknown(_))));
        assert_eq!(Some(Attribute::Bold), p.next());
        assert_eq!(None, p.next());
    }

    #[test]
    fn bold() {
        assert_eq!(Attribute::Bold, test_parse(&[1]));
        assert_eq!(Attribute::ResetBold, test_parse(&[22]));
    }

    #[test]
    fn italic() {
        assert_eq!(Attribute::Italic, test_parse(&[3]));
        assert_eq!(Attribute::ResetItalic, test_parse(&[23]));
    }

    #[test]
    fn underline_test() {
        {
            let v = test_parse(&[4]);
            assert_eq!(Underline::Single, underline(&v));
        }

        {
            let v = test_parse(&[24]);
            assert_eq!(Underline::None, underline(&v));
        }
    }

    #[test]
    fn underline_styles() {
        {
            let v = test_parse_colon(&[4, 2]);
            assert_eq!(Underline::Double, underline(&v));
        }

        {
            let v = test_parse_colon(&[4, 0]);
            assert_eq!(Underline::None, underline(&v));
        }

        {
            let v = test_parse_colon(&[4, 1]);
            assert_eq!(Underline::Single, underline(&v));
        }

        {
            let v = test_parse_colon(&[4, 3]);
            assert_eq!(Underline::Curly, underline(&v));
        }

        {
            let v = test_parse_colon(&[4, 4]);
            assert_eq!(Underline::Dotted, underline(&v));
        }

        {
            let v = test_parse_colon(&[4, 5]);
            assert_eq!(Underline::Dashed, underline(&v));
        }
    }

    #[test]
    fn underline_style_with_more() {
        let mut p = Parser {
            params: &[4, 2, 1],
            params_sep: sep_at(&[0]),
            idx: 0,
        };

        assert!(matches!(p.next(), Some(Attribute::Underline(_))));
        assert_eq!(Some(Attribute::Bold), p.next());
        assert_eq!(None, p.next());
    }

    #[test]
    fn underline_style_with_too_many_colons() {
        let mut p = Parser {
            params: &[4, 2, 3, 1],
            params_sep: sep_at(&[0, 1]),
            idx: 0,
        };

        assert!(matches!(p.next(), Some(Attribute::Unknown(_))));
        assert_eq!(Some(Attribute::Bold), p.next());
        assert_eq!(None, p.next());
    }

    #[test]
    fn blink_test() {
        assert_eq!(Attribute::Blink, test_parse(&[5]));
        assert_eq!(Attribute::Blink, test_parse(&[6]));
        assert_eq!(Attribute::ResetBlink, test_parse(&[25]));
    }

    #[test]
    fn inverse_test() {
        assert_eq!(Attribute::Inverse, test_parse(&[7]));
        assert_eq!(Attribute::ResetInverse, test_parse(&[27]));
    }

    #[test]
    fn strikethrough_test() {
        assert_eq!(Attribute::Strikethrough, test_parse(&[9]));
        assert_eq!(Attribute::ResetStrikethrough, test_parse(&[29]));
    }

    #[test]
    fn eight_color() {
        let mut p = Parser {
            params: &[31, 43, 90, 103],
            params_sep: SepList::EMPTY,
            idx: 0,
        };

        {
            let v = p.next().unwrap();
            assert_eq!(color::Name::RED, fg8(&v));
        }

        {
            let v = p.next().unwrap();
            assert_eq!(color::Name::YELLOW, bg8(&v));
        }

        {
            let v = p.next().unwrap();
            assert_eq!(color::Name::BRIGHT_BLACK, bright_fg8(&v));
        }

        {
            let v = p.next().unwrap();
            assert_eq!(color::Name::BRIGHT_YELLOW, bright_bg8(&v));
        }
    }

    #[test]
    fn color_256() {
        let mut p = Parser {
            params: &[38, 5, 161, 48, 5, 236],
            params_sep: SepList::EMPTY,
            idx: 0,
        };
        assert_eq!(Some(Attribute::Fg256(161)), p.next());
        assert_eq!(Some(Attribute::Bg256(236)), p.next());
        assert_eq!(None, p.next());
    }

    #[test]
    fn color_256_underline() {
        let mut p = Parser {
            params: &[58, 5, 9],
            params_sep: SepList::EMPTY,
            idx: 0,
        };
        assert_eq!(Some(Attribute::UnderlineColor256(9)), p.next());
        assert_eq!(None, p.next());
    }

    #[test]
    fn bg_24bit() {
        let v = test_parse_colon(&[48, 2, 1, 2, 3]);
        assert_eq!(rgb(1, 2, 3), direct_bg(&v));
    }

    #[test]
    fn underline_color_test() {
        {
            let v = test_parse_colon(&[58, 2, 1, 2, 3]);
            assert_eq!(rgb(1, 2, 3), underline_color(&v));
        }

        {
            let v = test_parse_colon(&[58, 2, 0, 1, 2, 3]);
            assert_eq!(rgb(1, 2, 3), underline_color(&v));
        }
    }

    #[test]
    fn reset_underline_color() {
        let mut p = Parser {
            params: &[59],
            params_sep: SepList::EMPTY,
            idx: 0,
        };
        assert_eq!(Some(Attribute::ResetUnderlineColor), p.next());
    }

    #[test]
    fn invisible_test() {
        let mut p = Parser {
            params: &[8, 28],
            params_sep: SepList::EMPTY,
            idx: 0,
        };
        assert_eq!(Some(Attribute::Invisible), p.next());
        assert_eq!(Some(Attribute::ResetInvisible), p.next());
    }

    #[test]
    fn underline_bg_and_fg() {
        let mut p = Parser {
            params: &[4, 38, 2, 255, 247, 219, 48, 2, 242, 93, 147, 4],
            params_sep: SepList::EMPTY,
            idx: 0,
        };
        {
            let v = p.next().unwrap();
            assert_eq!(Underline::Single, underline(&v));
        }
        {
            let v = p.next().unwrap();
            assert_eq!(rgb(255, 247, 219), direct_fg(&v));
        }
        {
            let v = p.next().unwrap();
            assert_eq!(rgb(242, 93, 147), direct_bg(&v));
        }
        {
            let v = p.next().unwrap();
            assert_eq!(Underline::Single, underline(&v));
        }
    }

    #[test]
    fn direct_color_fg_missing_color() {
        // This used to crash.
        let mut p = Parser {
            params: &[38, 5],
            params_sep: SepList::EMPTY,
            idx: 0,
        };
        while p.next().is_some() {}
    }

    #[test]
    fn direct_color_bg_missing_color() {
        // This used to crash.
        let mut p = Parser {
            params: &[48, 5],
            params_sep: SepList::EMPTY,
            idx: 0,
        };
        while p.next().is_some() {}
    }

    #[test]
    fn direct_colors_ignore_optional_color_space() {
        // These behaviors have been verified against xterm.

        // Colon version should skip the optional color space identifier.
        {
            let v = test_parse_colon(&[38, 2, 0, 1, 2, 3]);
            assert_eq!(rgb(1, 2, 3), direct_fg(&v));
        }
        {
            let v = test_parse_colon(&[48, 2, 0, 1, 2, 3]);
            assert_eq!(rgb(1, 2, 3), direct_bg(&v));
        }
        {
            let v = test_parse_colon(&[58, 2, 0, 1, 2, 3]);
            assert_eq!(rgb(1, 2, 3), underline_color(&v));
        }

        // Semicolon version should not parse the optional color space
        // identifier.
        {
            let v = test_parse(&[38, 2, 0, 1, 2, 3]);
            assert_eq!(rgb(0, 1, 2), direct_fg(&v));
        }
        {
            let v = test_parse(&[48, 2, 0, 1, 2, 3]);
            assert_eq!(rgb(0, 1, 2), direct_bg(&v));
        }
        {
            let v = test_parse(&[58, 2, 0, 1, 2, 3]);
            assert_eq!(rgb(0, 1, 2), underline_color(&v));
        }
    }

    #[test]
    fn direct_fg_colon_with_too_many_colons() {
        let mut p = Parser {
            params: &[38, 2, 0, 1, 2, 3, 4, 1],
            params_sep: sep_at(&[0, 1, 2, 3, 4, 5]),
            idx: 0,
        };

        assert!(matches!(p.next(), Some(Attribute::Unknown(_))));
        assert_eq!(Some(Attribute::Bold), p.next());
        assert_eq!(None, p.next());
    }

    #[test]
    fn direct_fg_colon_with_colorspace_and_extra_param() {
        let mut p = Parser {
            params: &[38, 2, 0, 1, 2, 3, 1],
            params_sep: sep_at(&[0, 1, 2, 3, 4]),
            idx: 0,
        };

        {
            let v = p.next().unwrap();
            assert_eq!(rgb(1, 2, 3), direct_fg(&v));
        }

        assert_eq!(Some(Attribute::Bold), p.next());
        assert_eq!(None, p.next());
    }

    #[test]
    fn direct_fg_colon_no_colorspace_and_extra_param() {
        let mut p = Parser {
            params: &[38, 2, 1, 2, 3, 1],
            params_sep: sep_at(&[0, 1, 2, 3]),
            idx: 0,
        };

        {
            let v = p.next().unwrap();
            assert_eq!(rgb(1, 2, 3), direct_fg(&v));
        }

        assert_eq!(Some(Attribute::Bold), p.next());
        assert_eq!(None, p.next());
    }

    #[test]
    fn kakoune_input() {
        // Kakoune sent this complex SGR sequence that caused invalid
        // behavior.
        let mut p = Parser {
            params: &[0, 4, 3, 38, 2, 175, 175, 215, 58, 2, 0, 190, 80, 70],
            params_sep: sep_at(&[1, 8, 9, 10, 11, 12]),
            idx: 0,
        };

        {
            let v = p.next().unwrap();
            assert_eq!(Attribute::Unset, v);
        }
        {
            let v = p.next().unwrap();
            assert_eq!(Underline::Curly, underline(&v));
        }
        {
            let v = p.next().unwrap();
            assert_eq!(rgb(175, 175, 215), direct_fg(&v));
        }
        {
            let v = p.next().unwrap();
            assert_eq!(rgb(190, 80, 70), underline_color(&v));
        }
    }

    #[test]
    fn kakoune_input_issue_underline_fg_and_bg() {
        // echo -e "\033[4:3;38;2;51;51;51;48;2;170;170;170;58;2;255;97;136m..."
        let mut p = Parser {
            params: &[
                4, 3, 38, 2, 51, 51, 51, 48, 2, 170, 170, 170, 58, 2, 255, 97, 136,
            ],
            params_sep: sep_at(&[0]),
            idx: 0,
        };

        {
            let v = p.next().unwrap();
            assert_eq!(Underline::Curly, underline(&v));
        }

        {
            let v = p.next().unwrap();
            assert_eq!(rgb(51, 51, 51), direct_fg(&v));
        }

        {
            let v = p.next().unwrap();
            assert_eq!(rgb(170, 170, 170), direct_bg(&v));
        }

        {
            let v = p.next().unwrap();
            assert_eq!(rgb(255, 97, 136), underline_color(&v));
        }

        assert_eq!(None, p.next());
    }

    #[test]
    fn underline_colon_with_trailing_separator_and_short_slice() {
        // Fuzz crash: "ESC [ 5 8 : 4 : m" produces params [58, 4] with colon
        // separator bits set at indices 0 and 1.
        let mut p = Parser {
            params: &[58, 4],
            params_sep: sep_at(&[0, 1]),
            idx: 0,
        };

        // 58:4 is not a valid underline color (sub-param 4 is not 2 or 5), so
        // it falls through as unknown.
        assert!(matches!(p.next(), Some(Attribute::Unknown(_))));

        // Param 4 with a trailing colon but no sub-param is malformed, so it
        // also falls through as unknown rather than panicking.
        assert!(matches!(p.next(), Some(Attribute::Unknown(_))));

        assert_eq!(None, p.next());
    }
}
