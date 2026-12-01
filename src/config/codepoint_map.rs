//! Codepoint range maps.
//!
//! This ports `Config.RepeatableCodepointMap` and
//! `Config.RepeatableClipboardCodepointMap` from Ghostty's
//! `src/config/Config.zig`, including the shared `UnicodeRangeParser`.
//!
//! A map value is `RANGES=REPLACEMENT`, where `RANGES` is one or more
//! `U+XXXX` codepoints or `U+XXXX-U+YYYY` ranges separated by commas.
//!
//! # Divergence from Ghostty
//!
//! - Entries own `String`s instead of arena-allocated sentinel slices.
//! - `font-codepoint-map` stores the family name directly; Ghostty stores a
//!   font descriptor with an implicit `monospace = false`.
//! - Clipboard replacements are an enum rather than a tagged union matching the
//!   terminal formatter, because Mina's formatter does not consume them yet.

use super::value::ValueError;

/// One inclusive codepoint range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CodepointRange {
    /// First codepoint in the range.
    pub start: u32,
    /// Last codepoint in the range.
    pub end: u32,
}

/// A `font-codepoint-map` entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FontCodepointMapEntry {
    /// The codepoints mapped to `family`.
    pub range: CodepointRange,
    /// The font family to use for these codepoints.
    pub family: String,
}

/// A repeatable `font-codepoint-map`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FontCodepointMap {
    /// Entries in configuration order.
    pub entries: Vec<FontCodepointMapEntry>,
}

impl FontCodepointMap {
    /// Parse one `RANGES=FAMILY` entry.
    pub fn parse(&mut self, input: &str) -> Result<(), ValueError> {
        let (key, value) = input.split_once('=').ok_or(ValueError::InvalidValue)?;
        let key = key.trim_matches([' ', '\t']);
        let value = value.trim_matches([' ', '\t']);

        let mut parser = UnicodeRangeParser::new(key);
        while let Some(range) = parser.next_range()? {
            self.entries.push(FontCodepointMapEntry {
                range,
                family: value.to_owned(),
            });
        }
        Ok(())
    }
}

/// A replacement applied when copying text to the clipboard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodepointReplacement {
    /// Replace with a single codepoint.
    Codepoint(u32),
    /// Replace with a literal string.
    Text(String),
}

/// A `clipboard-codepoint-map` entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardCodepointMapEntry {
    /// The codepoints to replace.
    pub range: CodepointRange,
    /// The replacement value.
    pub replacement: CodepointReplacement,
}

/// A repeatable `clipboard-codepoint-map`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClipboardCodepointMap {
    /// Entries in configuration order. Later entries win for overlaps.
    pub entries: Vec<ClipboardCodepointMapEntry>,
}

impl ClipboardCodepointMap {
    /// Parse one `RANGES=REPLACEMENT` entry.
    pub fn parse(&mut self, input: &str) -> Result<(), ValueError> {
        let (key, value) = input.split_once('=').ok_or(ValueError::InvalidValue)?;
        let key = key.trim_matches([' ', '\t']);
        let value = value.trim_matches([' ', '\t']);

        let replacement = match value.strip_prefix("U+") {
            Some(codepoint) => CodepointReplacement::Codepoint(parse_codepoint(codepoint)?),
            None => CodepointReplacement::Text(value.to_owned()),
        };

        let mut parser = UnicodeRangeParser::new(key);
        while let Some(range) = parser.next_range()? {
            self.entries.push(ClipboardCodepointMapEntry {
                range,
                replacement: replacement.clone(),
            });
        }
        Ok(())
    }
}

/// Parse the list of Unicode codepoint ranges used by both map types.
///
/// Valid syntax, matching upstream:
///
/// - `U+1234`
/// - `U+1234-U+5678`
/// - `U+1234,U+5678`
/// - `U+1234-U+5678, U+5678`
#[derive(Debug, Clone)]
pub struct UnicodeRangeParser<'a> {
    input: &'a str,
    index: usize,
}

impl<'a> UnicodeRangeParser<'a> {
    /// Create a parser for `input`.
    pub const fn new(input: &'a str) -> Self {
        Self { input, index: 0 }
    }

    /// Parse the next range, or `None` at the end of the input.
    pub fn next_range(&mut self) -> Result<Option<CodepointRange>, ValueError> {
        if self.eof() {
            return Ok(None);
        }

        let start = self.parse_codepoint()?;
        if self.eof() {
            return Ok(Some(CodepointRange { start, end: start }));
        }

        self.consume_whitespace();

        match self.peek() {
            // A comma means the next codepoint starts a separate range.
            ',' => {
                self.advance();
                self.consume_whitespace();
                if self.eof() {
                    return Err(ValueError::InvalidValue);
                }
                Ok(Some(CodepointRange { start, end: start }))
            }

            // A hyphen introduces the end of the range.
            '-' => {
                self.advance();
                self.consume_whitespace();
                if self.eof() {
                    return Err(ValueError::InvalidValue);
                }
                let end = self.parse_codepoint()?;
                self.consume_whitespace();
                if !self.eof() && self.peek() != ',' {
                    return Err(ValueError::InvalidValue);
                }
                self.advance();
                self.consume_whitespace();
                if start > end {
                    return Err(ValueError::InvalidValue);
                }
                Ok(Some(CodepointRange { start, end }))
            }

            _ => Err(ValueError::InvalidValue),
        }
    }

    fn parse_codepoint(&mut self) -> Result<u32, ValueError> {
        if self.peek() != 'U' {
            return Err(ValueError::InvalidValue);
        }
        self.advance();
        if self.eof() || self.peek() != '+' {
            return Err(ValueError::InvalidValue);
        }
        self.advance();
        if self.eof() {
            return Err(ValueError::InvalidValue);
        }

        let start = self.index;
        while !self.eof() && self.peek().is_ascii_hexdigit() {
            self.advance();
        }
        if start == self.index {
            return Err(ValueError::InvalidValue);
        }

        parse_codepoint(&self.input[start..self.index])
    }

    fn consume_whitespace(&mut self) {
        while !self.eof() && matches!(self.peek(), ' ' | '\t') {
            self.advance();
        }
    }

    fn peek(&self) -> char {
        self.input[self.index..].chars().next().unwrap_or('\0')
    }

    fn advance(&mut self) {
        if let Some(ch) = self.input[self.index..].chars().next() {
            self.index += ch.len_utf8();
        }
    }

    const fn eof(&self) -> bool {
        self.index >= self.input.len()
    }
}

/// Parse a hexadecimal codepoint, rejecting values outside the Unicode range.
fn parse_codepoint(value: &str) -> Result<u32, ValueError> {
    let codepoint = u32::from_str_radix(value, 16).map_err(|_| ValueError::InvalidValue)?;
    if codepoint > 0x10FFFF {
        return Err(ValueError::InvalidValue);
    }
    Ok(codepoint)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Mirrors `Config.RepeatableCodepointMap` "parseCLI".
    #[test]
    fn parses_font_codepoint_map() {
        let mut list = FontCodepointMap::default();
        list.parse("U+ABCD=Comic Sans").unwrap();
        list.parse("U+0001 - U+0005=Verdana").unwrap();
        list.parse("U+0006-U+0009, U+ABCD=Courier").unwrap();

        assert_eq!(list.entries.len(), 4);
        assert_eq!(
            list.entries[0].range,
            CodepointRange {
                start: 0xABCD,
                end: 0xABCD
            }
        );
        assert_eq!(list.entries[0].family, "Comic Sans");
        assert_eq!(list.entries[1].range, CodepointRange { start: 1, end: 5 });
        assert_eq!(list.entries[1].family, "Verdana");
        assert_eq!(list.entries[2].range, CodepointRange { start: 6, end: 9 });
        assert_eq!(list.entries[2].family, "Courier");
        assert_eq!(
            list.entries[3].range,
            CodepointRange {
                start: 0xABCD,
                end: 0xABCD
            }
        );
        assert_eq!(list.entries[3].family, "Courier");
    }

    // Mirrors `Config.RepeatableClipboardCodepointMap` "parseCLI codepoint
    // replacement".
    #[test]
    fn parses_clipboard_codepoint_replacement() {
        let mut list = ClipboardCodepointMap::default();
        list.parse("U+2500=U+002D").unwrap();

        assert_eq!(list.entries.len(), 1);
        assert_eq!(
            list.entries[0].range,
            CodepointRange {
                start: 0x2500,
                end: 0x2500
            }
        );
        assert_eq!(
            list.entries[0].replacement,
            CodepointReplacement::Codepoint(0x002D)
        );
    }

    // Mirrors "parseCLI string replacement".
    #[test]
    fn parses_clipboard_string_replacement() {
        let mut list = ClipboardCodepointMap::default();
        list.parse("U+03A3=SUM").unwrap();
        assert_eq!(
            list.entries[0].replacement,
            CodepointReplacement::Text("SUM".to_owned())
        );
    }

    // Mirrors "parseCLI range replacement".
    #[test]
    fn parses_clipboard_range_replacement() {
        let mut list = ClipboardCodepointMap::default();
        list.parse("U+2500-U+2503=|").unwrap();
        assert_eq!(
            list.entries[0].range,
            CodepointRange {
                start: 0x2500,
                end: 0x2503
            }
        );
        assert_eq!(
            list.entries[0].replacement,
            CodepointReplacement::Text("|".to_owned())
        );
    }

    #[test]
    fn rejects_invalid_ranges() {
        let mut list = FontCodepointMap::default();
        assert_eq!(list.parse("U+0005-U+0001=A"), Err(ValueError::InvalidValue));
        assert_eq!(list.parse("U+0001-=A"), Err(ValueError::InvalidValue));
        assert_eq!(list.parse("U+0001,A"), Err(ValueError::InvalidValue));
        assert_eq!(list.parse("0001=A"), Err(ValueError::InvalidValue));
        assert_eq!(list.parse("U+0001"), Err(ValueError::InvalidValue));
    }
}
