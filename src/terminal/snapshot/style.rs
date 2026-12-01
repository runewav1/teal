//! Snapshot style entry encoding.
//!
//! This is a port of `src/terminal/snapshot/style.zig`.
//!
//! Each entry is a fixed sixteen-byte value:
//!
//! | Offset | Size | Field                |
//! | -----: | ---: | :------------------- |
//! |      0 |    4 | Foreground color     |
//! |      4 |    4 | Background color     |
//! |      8 |    4 | Underline color      |
//! |     12 |    2 | Style flags (`u16`)  |
//! |     14 |    2 | Reserved, zero       |
//!
//! A color starts with a one-byte kind (0 none, 1 palette, 2 RGB) followed by
//! three data bytes. Style flag bits 0-7 are bold, italic, faint, blink,
//! inverse, invisible, strikethrough, and overline; bits 8-10 are the
//! underline kind. Bits 11-15 must be zero.

use super::io;
use super::{Error, Result};
use crate::terminal::color::RGB;
use crate::terminal::sgr;
use crate::terminal::style::{Color, ColorValue, Style};

/// Number of bytes in one encoded style entry.
pub const LEN: usize = 16;

const KIND_NONE: u8 = 0;
const KIND_PALETTE: u8 = 1;
const KIND_RGB: u8 = 2;

const FLAG_BOLD: u16 = 1 << 0;
const FLAG_ITALIC: u16 = 1 << 1;
const FLAG_FAINT: u16 = 1 << 2;
const FLAG_BLINK: u16 = 1 << 3;
const FLAG_INVERSE: u16 = 1 << 4;
const FLAG_INVISIBLE: u16 = 1 << 5;
const FLAG_STRIKETHROUGH: u16 = 1 << 6;
const FLAG_OVERLINE: u16 = 1 << 7;
const UNDERLINE_SHIFT: u16 = 8;
const FLAG_RESERVED: u16 = 0b1111_1000_0000_0000;

/// Encode one terminal style as a fixed-size snapshot style entry.
pub fn encode(value: Style, out: &mut Vec<u8>) {
    let mut encoded = [0u8; LEN];
    encode_color(&mut encoded[0..4], value.fg_color());
    encode_color(&mut encoded[4..8], value.bg_color());
    encode_color(&mut encoded[8..12], value.underline_color());

    let mut flags = 0u16;
    flags |= if value.bold() { FLAG_BOLD } else { 0 };
    flags |= if value.italic() { FLAG_ITALIC } else { 0 };
    flags |= if value.faint() { FLAG_FAINT } else { 0 };
    flags |= if value.blink() { FLAG_BLINK } else { 0 };
    flags |= if value.inverse() { FLAG_INVERSE } else { 0 };
    flags |= if value.invisible() { FLAG_INVISIBLE } else { 0 };
    flags |= if value.strikethrough() {
        FLAG_STRIKETHROUGH
    } else {
        0
    };
    flags |= if value.overline() { FLAG_OVERLINE } else { 0 };
    flags |= (value.underline() as u16) << UNDERLINE_SHIFT;

    encoded[12..14].copy_from_slice(&flags.to_le_bytes());
    out.extend_from_slice(&encoded);
}

fn encode_color(encoded: &mut [u8], value: Color) {
    match value.value() {
        ColorValue::None => encoded[0] = KIND_NONE,
        ColorValue::Palette(index) => {
            encoded[0] = KIND_PALETTE;
            encoded[1] = index;
        }
        ColorValue::Rgb(rgb) => {
            encoded[0] = KIND_RGB;
            encoded[1] = rgb.r;
            encoded[2] = rgb.g;
            encoded[3] = rgb.b;
        }
    }
}

/// Decode and validate one fixed-size snapshot style entry.
pub fn decode(reader: &mut io::Reader<'_>) -> Result<Style> {
    let encoded = reader.read_exact(LEN)?;
    parse(encoded)
}

/// Decode strictly after consuming one complete fixed-size style entry.
///
/// A semantic error leaves the reader positioned at the next entry. An
/// enclosing codec can therefore choose a fallback without losing framing.
pub fn decode_or_discard(reader: &mut io::Reader<'_>) -> Result<Style> {
    let encoded = reader.read_exact(LEN)?;
    parse(encoded)
}

/// Decode one complete entry, returning `None` for invalid semantic contents.
///
/// Reader errors remain structural and are propagated.
pub fn decode_or_null(reader: &mut io::Reader<'_>) -> Result<Option<Style>> {
    match decode_or_discard(reader) {
        Ok(value) => Ok(Some(value)),
        Err(
            Error::InvalidColorKind
            | Error::InvalidColor
            | Error::InvalidUnderline
            | Error::InvalidFlags
            | Error::InvalidReserved,
        ) => Ok(None),
        Err(err) => Err(err),
    }
}

/// Parse one already-buffered entry, returning `None` for invalid semantics.
pub fn parse_or_null(encoded: &[u8]) -> Option<Style> {
    parse(encoded).ok()
}

fn parse(encoded: &[u8]) -> Result<Style> {
    let fg_color = parse_color(&encoded[0..4])?;
    let bg_color = parse_color(&encoded[4..8])?;
    let underline_color = parse_color(&encoded[8..12])?;

    let flags = u16::from_le_bytes([encoded[12], encoded[13]]);
    if flags & FLAG_RESERVED != 0 {
        return Err(Error::InvalidFlags);
    }

    let underline = match (flags >> UNDERLINE_SHIFT) & 0b111 {
        0 => sgr::Underline::None,
        1 => sgr::Underline::Single,
        2 => sgr::Underline::Double,
        3 => sgr::Underline::Curly,
        4 => sgr::Underline::Dotted,
        5 => sgr::Underline::Dashed,
        _ => return Err(Error::InvalidUnderline),
    };

    if u16::from_le_bytes([encoded[14], encoded[15]]) != 0 {
        return Err(Error::InvalidReserved);
    }

    let mut result = Style::DEFAULT;
    result.set_fg_color(fg_color);
    result.set_bg_color(bg_color);
    result.set_underline_color(underline_color);
    result.set_bold(flags & FLAG_BOLD != 0);
    result.set_italic(flags & FLAG_ITALIC != 0);
    result.set_faint(flags & FLAG_FAINT != 0);
    result.set_blink(flags & FLAG_BLINK != 0);
    result.set_inverse(flags & FLAG_INVERSE != 0);
    result.set_invisible(flags & FLAG_INVISIBLE != 0);
    result.set_strikethrough(flags & FLAG_STRIKETHROUGH != 0);
    result.set_overline(flags & FLAG_OVERLINE != 0);
    result.set_underline(underline);
    Ok(result)
}

const fn parse_color(encoded: &[u8]) -> Result<Color> {
    match encoded[0] {
        KIND_NONE => {
            if encoded[1] == 0 && encoded[2] == 0 && encoded[3] == 0 {
                Ok(Color::NONE)
            } else {
                Err(Error::InvalidColor)
            }
        }
        KIND_PALETTE => {
            if encoded[2] == 0 && encoded[3] == 0 {
                Ok(Color::palette(encoded[1]))
            } else {
                Err(Error::InvalidColor)
            }
        }
        KIND_RGB => Ok(Color::rgb(RGB::new(encoded[1], encoded[2], encoded[3]))),
        _ => Err(Error::InvalidColorKind),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::snapshot::fixture;

    fn all_flags() -> Style {
        let mut style = Style::DEFAULT;
        style.set_fg_color(Color::NONE);
        style.set_bg_color(Color::palette(0x7f));
        style.set_underline_color(Color::rgb(RGB::new(0x12, 0x34, 0x56)));
        style.set_bold(true);
        style.set_italic(true);
        style.set_faint(true);
        style.set_blink(true);
        style.set_inverse(true);
        style.set_invisible(true);
        style.set_strikethrough(true);
        style.set_overline(true);
        style.set_underline(sgr::Underline::Curly);
        style
    }

    #[test]
    fn golden_encoding_and_decoding() {
        let value = all_flags();
        let mut buf = Vec::new();
        encode(value, &mut buf);
        let reference = fixture::parse(include_str!("testdata/style-v1.hex"));
        fixture::expect_equal("style-v1.hex", &reference, &buf);

        let mut reader = io::Reader::new(&reference);
        assert_eq!(value, decode(&mut reader).unwrap());
    }

    #[test]
    fn flag_bit_layout() {
        let cases: &[(Style, u16)] = &[
            (
                {
                    let mut s = Style::DEFAULT;
                    s.set_bold(true);
                    s
                },
                1 << 0,
            ),
            (
                {
                    let mut s = Style::DEFAULT;
                    s.set_italic(true);
                    s
                },
                1 << 1,
            ),
            (
                {
                    let mut s = Style::DEFAULT;
                    s.set_faint(true);
                    s
                },
                1 << 2,
            ),
            (
                {
                    let mut s = Style::DEFAULT;
                    s.set_blink(true);
                    s
                },
                1 << 3,
            ),
            (
                {
                    let mut s = Style::DEFAULT;
                    s.set_inverse(true);
                    s
                },
                1 << 4,
            ),
            (
                {
                    let mut s = Style::DEFAULT;
                    s.set_invisible(true);
                    s
                },
                1 << 5,
            ),
            (
                {
                    let mut s = Style::DEFAULT;
                    s.set_strikethrough(true);
                    s
                },
                1 << 6,
            ),
            (
                {
                    let mut s = Style::DEFAULT;
                    s.set_overline(true);
                    s
                },
                1 << 7,
            ),
            (
                {
                    let mut s = Style::DEFAULT;
                    s.set_underline(sgr::Underline::Single);
                    s
                },
                1 << 8,
            ),
            (
                {
                    let mut s = Style::DEFAULT;
                    s.set_underline(sgr::Underline::Double);
                    s
                },
                2 << 8,
            ),
            (
                {
                    let mut s = Style::DEFAULT;
                    s.set_underline(sgr::Underline::Curly);
                    s
                },
                3 << 8,
            ),
            (
                {
                    let mut s = Style::DEFAULT;
                    s.set_underline(sgr::Underline::Dotted);
                    s
                },
                4 << 8,
            ),
            (
                {
                    let mut s = Style::DEFAULT;
                    s.set_underline(sgr::Underline::Dashed);
                    s
                },
                5 << 8,
            ),
        ];

        for (value, expected) in cases {
            let mut encoded = Vec::new();
            encode(*value, &mut encoded);
            assert_eq!(*expected, u16::from_le_bytes([encoded[12], encoded[13]]));
        }
    }

    #[test]
    fn reject_invalid_colors() {
        for offset in [0, 4, 8] {
            let mut invalid = [0u8; LEN];
            invalid[offset] = 3;
            let mut reader = io::Reader::new(&invalid);
            assert_eq!(Err(Error::InvalidColorKind), decode(&mut reader));
        }

        let mut invalid = [0u8; LEN];
        invalid[1] = 1;
        let mut reader = io::Reader::new(&invalid);
        assert_eq!(Err(Error::InvalidColor), decode(&mut reader));

        let mut invalid = [0u8; LEN];
        invalid[0] = KIND_PALETTE;
        invalid[2] = 1;
        let mut reader = io::Reader::new(&invalid);
        assert_eq!(Err(Error::InvalidColor), decode(&mut reader));
    }

    #[test]
    fn reject_invalid_flags_and_reserved_field() {
        for underline in [6u16, 7] {
            let mut invalid = [0u8; LEN];
            invalid[12..14].copy_from_slice(&(underline << UNDERLINE_SHIFT).to_le_bytes());
            let mut reader = io::Reader::new(&invalid);
            assert_eq!(Err(Error::InvalidUnderline), decode(&mut reader));
        }

        let mut invalid = [0u8; LEN];
        invalid[12..14].copy_from_slice(&(1u16 << 11).to_le_bytes());
        let mut reader = io::Reader::new(&invalid);
        assert_eq!(Err(Error::InvalidFlags), decode(&mut reader));

        let mut invalid = [0u8; LEN];
        invalid[14..16].copy_from_slice(&1u16.to_le_bytes());
        let mut reader = io::Reader::new(&invalid);
        assert_eq!(Err(Error::InvalidReserved), decode(&mut reader));
    }

    #[test]
    fn decode_or_discard_preserves_the_next_entry_boundary() {
        let mut fixture = [0u8; LEN + 1];
        fixture[0] = 3;
        fixture[LEN] = 0xFF;

        let mut reader = io::Reader::new(&fixture);
        assert_eq!(Err(Error::InvalidColorKind), decode_or_discard(&mut reader));
        assert_eq!(0xFF, reader.read_u8().unwrap());
    }

    #[test]
    fn decode_or_null_distinguishes_semantic_errors_from_truncation() {
        let mut invalid = [0u8; LEN];
        invalid[0] = 3;
        let mut reader = io::Reader::new(&invalid);
        assert_eq!(Ok(None), decode_or_null(&mut reader));

        let mut reader = io::Reader::new(&invalid[..LEN - 1]);
        assert_eq!(Err(Error::EndOfStream), decode_or_null(&mut reader));
    }

    #[test]
    fn reject_every_truncation() {
        let fixture = [0u8; LEN];
        for len in 0..LEN {
            let mut reader = io::Reader::new(&fixture[..len]);
            assert_eq!(Err(Error::EndOfStream), decode(&mut reader));
        }
    }
}
