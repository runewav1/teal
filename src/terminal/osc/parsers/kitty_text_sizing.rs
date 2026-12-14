//! Kitty's text sizing protocol (OSC 66).
//!
//! Specification: <https://sw.kovidgoyal.net/kitty/text-sizing-protocol/>
//!
//! This is a port of `src/terminal/osc/parsers/kitty_text_sizing.zig`.
//!
//! # Divergence from Ghostty
//!
//! [`OSC`] owns its text bytes instead of borrowing a `[:0]const u8` slice
//! from the parser buffer.

use crate::terminal::osc::encoding::is_safe_utf8;
use crate::terminal::osc::{Command, Parser, State, parse_uint};
use crate::terminal::text_sizing::FractionalSize;
pub use crate::terminal::text_sizing::{HAlign, VAlign};

pub const MAX_PAYLOAD_LENGTH: usize = 4096;

/// The parsed OSC 66 payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OSC {
    pub scale: u8,
    pub width: u8,
    pub numerator: u8,
    pub denominator: u8,
    pub valign: VAlign,
    pub halign: HAlign,
    /// First column of the block to draw (`x`).
    pub part_x: u8,
    /// First row of the block to draw (`y`).
    pub part_y: u8,
    /// Number of columns to draw (`c`), zero for the rest of the block.
    pub part_columns: u8,
    /// Number of rows to draw (`r`), zero for the rest of the block.
    pub part_rows: u8,
    pub text: Vec<u8>,
}

impl Default for OSC {
    fn default() -> Self {
        Self {
            scale: 1,
            width: 0,
            numerator: 0,
            denominator: 0,
            valign: VAlign::Top,
            halign: HAlign::Left,
            part_x: 0,
            part_y: 0,
            part_columns: 0,
            part_rows: 0,
            text: Vec::new(),
        }
    }
}

impl OSC {
    pub(crate) fn fractional_size(&self) -> Option<FractionalSize> {
        FractionalSize::new(self.numerator, self.denominator, self.valign, self.halign)
    }

    fn update(&mut self, key: u8, value: &[u8]) -> Result<(), ()> {
        // All values are numeric. Values that are out of range are ignored by
        // the caller, leaving the default in place for that key.
        let v = parse_uint(value, 10).ok_or(())?;
        let v = u8::try_from(v).map_err(|_| ())?;

        match key {
            b's' => {
                if v == 0 || v > 7 {
                    return Err(());
                }
                self.scale = v;
            }
            b'w' => {
                if v > 7 {
                    return Err(());
                }
                self.width = v;
            }
            b'n' => {
                if v > 15 {
                    return Err(());
                }
                self.numerator = v;
            }
            b'd' => {
                if v > 15 {
                    return Err(());
                }
                self.denominator = v;
            }
            b'v' => {
                self.valign = match v {
                    0 => VAlign::Top,
                    1 => VAlign::Bottom,
                    2 => VAlign::Center,
                    _ => return Err(()),
                };
            }
            b'h' => {
                self.halign = match v {
                    0 => HAlign::Left,
                    1 => HAlign::Right,
                    2 => HAlign::Center,
                    _ => return Err(()),
                };
            }
            b'x' => {
                if v > 48 {
                    return Err(());
                }
                self.part_x = v;
            }
            b'y' => {
                if v > 6 {
                    return Err(());
                }
                self.part_y = v;
            }
            b'c' => {
                if v > 49 {
                    return Err(());
                }
                self.part_columns = v;
            }
            b'r' => {
                if v > 7 {
                    return Err(());
                }
                self.part_rows = v;
            }
            _ => return Err(()),
        }
        Ok(())
    }
}

/// Parse OSC 66.
pub(crate) fn parse(parser: &mut Parser) -> Option<()> {
    debug_assert_eq!(parser.state, State::S66);

    let data = {
        let Some(capture) = parser.capture.as_mut() else {
            parser.state = State::Invalid;
            return None;
        };

        // Write a NUL byte to ensure that `text` is NUL-terminated.
        if capture.write_byte(0).is_err() {
            parser.state = State::Invalid;
            return None;
        }
        capture.trailing().to_vec()
    };

    let payload_start = data.iter().position(|&b| b == b';').unwrap_or_else(|| {
        parser.state = State::Invalid;
        usize::MAX
    });
    if payload_start == usize::MAX {
        return None;
    }

    let payload = &data[payload_start + 1..data.len() - 1];

    // Payload has to be a URL-safe UTF-8 string, and be under the size limit.
    if payload.len() > MAX_PAYLOAD_LENGTH {
        parser.state = State::Invalid;
        return None;
    }
    if !is_safe_utf8(payload) {
        parser.state = State::Invalid;
        return None;
    }

    let mut osc = OSC {
        text: payload.to_vec(),
        ..OSC::default()
    };

    // Parse any arguments if given.
    if payload_start > 0 {
        for kv in data[..payload_start].split(|&b| b == b':') {
            let mut it = kv.split(|&b| b == b'=');
            let Some(k) = it.next() else {
                continue;
            };
            if k.len() != 1 {
                continue;
            }
            let Some(value) = it.next() else {
                continue;
            };
            let _ = osc.update(k[0], value);
        }
    }

    parser.command = Command::KittyTextSizing(osc);
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(input: &[u8]) -> Parser {
        let mut p = Parser::new();
        for &ch in input {
            p.next(ch);
        }
        p
    }

    fn osc(input: &[u8]) -> OSC {
        match feed(input).end(None).cloned().unwrap() {
            Command::KittyTextSizing(osc) => osc,
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn numeric_fields_reject_digit_separators() {
        let osc = osc(b"66;s=0_2;text");
        assert_eq!(
            osc,
            OSC {
                text: b"text".to_vec(),
                ..OSC::default()
            }
        );
    }

    #[test]
    fn empty_parameters() {
        let osc = osc(b"66;;bobr");
        assert_eq!(osc.scale, 1);
        assert_eq!(osc.text, b"bobr");
    }

    #[test]
    fn single_parameter() {
        let osc = osc(b"66;s=2;kurwa");
        assert_eq!(osc.scale, 2);
        assert_eq!(osc.text, b"kurwa");
    }

    #[test]
    fn multiple_parameters() {
        let osc = osc(b"66;s=2:w=7:n=13:d=15:v=1:h=2;long");
        assert_eq!(osc.scale, 2);
        assert_eq!(osc.width, 7);
        assert_eq!(osc.numerator, 13);
        assert_eq!(osc.denominator, 15);
        assert_eq!(osc.valign, VAlign::Bottom);
        assert_eq!(osc.halign, HAlign::Center);
        assert_eq!(osc.text, b"long");
    }

    #[test]
    fn scale_is_zero() {
        assert_eq!(osc(b"66;s=0;nope").scale, 1);
    }

    #[test]
    fn invalid_parameters() {
        let osc = osc(b"66;w=8:v=3:n=16;");
        assert_eq!(osc.width, 0);
        assert_eq!(osc.valign, VAlign::Top);
        assert_eq!(osc.numerator, 0);
    }

    #[test]
    fn utf8() {
        let osc = osc("66;;👻魑魅魍魉ゴースッティ".as_bytes());
        assert_eq!(osc.text, "👻魑魅魍魉ゴースッティ".as_bytes());
    }

    #[test]
    fn unsafe_utf8() {
        assert!(feed(b"66;;\n").end(None).is_none());
    }

    #[test]
    fn overlong_utf8() {
        let mut p = Parser::new();
        for &ch in b"66;;" {
            p.next(ch);
        }
        for _ in 0..1025 {
            for &ch in b"bobr" {
                p.next(ch);
            }
        }
        assert!(p.end(None).is_none());
    }
}
