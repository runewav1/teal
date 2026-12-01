//! OSC color operations (OSC 4, 5, 10-19, 104, 105, 110-119).
//!
//! This is a port of `src/terminal/osc/parsers/color.zig`.
//!
//! # Divergence from Ghostty
//!
//! The request [`List`] is a [`Vec`] instead of a `std.SegmentedList`, and
//! command data is owned. The parse results are otherwise identical.

use crate::terminal::color::{Dynamic, RGB, Special as SpecialColor};
use crate::terminal::osc::{Command, Parser, State, Terminator, parse_uint};

/// The possible operations we support for colors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operation {
    Osc4,
    Osc5,
    Osc10,
    Osc11,
    Osc12,
    Osc13,
    Osc14,
    Osc15,
    Osc16,
    Osc17,
    Osc18,
    Osc19,
    Osc104,
    Osc105,
    Osc110,
    Osc111,
    Osc112,
    Osc113,
    Osc114,
    Osc115,
    Osc116,
    Osc117,
    Osc118,
    Osc119,
}

/// Parse OSCs 4, 5, 10-19, 104, 105, 110-119.
pub(crate) fn parse(parser: &mut Parser, terminator_ch: Option<u8>) -> Option<()> {
    if !parser.has_allocator {
        parser.state = State::Invalid;
        return None;
    }

    // If we've collected any extra data parse that, otherwise use an empty
    // string.
    let data = parser
        .capture
        .as_ref()
        .map(|capture| capture.trailing().to_vec())
        .unwrap_or_default();

    // Check and make sure that we're parsing the correct OSCs.
    let op = match parser.state {
        State::S4 => Operation::Osc4,
        State::S5 => Operation::Osc5,
        State::S10 => Operation::Osc10,
        State::S11 => Operation::Osc11,
        State::S12 => Operation::Osc12,
        State::S13 => Operation::Osc13,
        State::S14 => Operation::Osc14,
        State::S15 => Operation::Osc15,
        State::S16 => Operation::Osc16,
        State::S17 => Operation::Osc17,
        State::S18 => Operation::Osc18,
        State::S19 => Operation::Osc19,
        State::S104 => Operation::Osc104,
        State::S105 => Operation::Osc105,
        State::S110 => Operation::Osc110,
        State::S111 => Operation::Osc111,
        State::S112 => Operation::Osc112,
        State::S113 => Operation::Osc113,
        State::S114 => Operation::Osc114,
        State::S115 => Operation::Osc115,
        State::S116 => Operation::Osc116,
        State::S117 => Operation::Osc117,
        State::S118 => Operation::Osc118,
        State::S119 => Operation::Osc119,
        _ => {
            parser.state = State::Invalid;
            return None;
        }
    };
    parser.command = Command::ColorOperation {
        op,
        requests: parse_color(op, &data),
        terminator: Terminator::from_char(terminator_ch),
    };
    Some(())
}

/// Parse any color operation string. This should NOT include the operation
/// itself, but only the body of the operation.
fn parse_color(op: Operation, buf: &[u8]) -> List {
    match op {
        Operation::Osc4 => parse_get_set_ansi_color(Operation::Osc4, buf),
        Operation::Osc5 => parse_get_set_ansi_color(Operation::Osc5, buf),
        Operation::Osc104 => parse_reset_ansi_color(Operation::Osc104, buf),
        Operation::Osc105 => parse_reset_ansi_color(Operation::Osc105, buf),
        Operation::Osc10 => parse_get_set_dynamic_color(Dynamic::Foreground, buf),
        Operation::Osc11 => parse_get_set_dynamic_color(Dynamic::Background, buf),
        Operation::Osc12 => parse_get_set_dynamic_color(Dynamic::Cursor, buf),
        Operation::Osc13 => parse_get_set_dynamic_color(Dynamic::PointerForeground, buf),
        Operation::Osc14 => parse_get_set_dynamic_color(Dynamic::PointerBackground, buf),
        Operation::Osc15 => parse_get_set_dynamic_color(Dynamic::TektronixForeground, buf),
        Operation::Osc16 => parse_get_set_dynamic_color(Dynamic::TektronixBackground, buf),
        Operation::Osc17 => parse_get_set_dynamic_color(Dynamic::HighlightBackground, buf),
        Operation::Osc18 => parse_get_set_dynamic_color(Dynamic::TektronixCursor, buf),
        Operation::Osc19 => parse_get_set_dynamic_color(Dynamic::HighlightForeground, buf),
        Operation::Osc110 => parse_reset_dynamic_color(Dynamic::Foreground, buf),
        Operation::Osc111 => parse_reset_dynamic_color(Dynamic::Background, buf),
        Operation::Osc112 => parse_reset_dynamic_color(Dynamic::Cursor, buf),
        Operation::Osc113 => parse_reset_dynamic_color(Dynamic::PointerForeground, buf),
        Operation::Osc114 => parse_reset_dynamic_color(Dynamic::PointerBackground, buf),
        Operation::Osc115 => parse_reset_dynamic_color(Dynamic::TektronixForeground, buf),
        Operation::Osc116 => parse_reset_dynamic_color(Dynamic::TektronixBackground, buf),
        Operation::Osc117 => parse_reset_dynamic_color(Dynamic::HighlightBackground, buf),
        Operation::Osc118 => parse_reset_dynamic_color(Dynamic::TektronixCursor, buf),
        Operation::Osc119 => parse_reset_dynamic_color(Dynamic::HighlightForeground, buf),
    }
}

/// Tokenize a color operation body, skipping empty tokens.
fn tokens(buf: &[u8]) -> impl Iterator<Item = &[u8]> {
    buf.split(|&b| b == b';').filter(|s| !s.is_empty())
}

const fn special_from_int(value: u64) -> Option<SpecialColor> {
    match value {
        0 => Some(SpecialColor::Bold),
        1 => Some(SpecialColor::Underline),
        2 => Some(SpecialColor::Blink),
        3 => Some(SpecialColor::Reverse),
        4 => Some(SpecialColor::Italic),
        _ => None,
    }
}

fn parse_ansi_target(op: Operation, color: u16) -> Option<Target> {
    match op {
        // OSC 5/105 maps directly to the Special enum.
        Operation::Osc5 | Operation::Osc105 => {
            Some(Target::Special(special_from_int(u64::from(color))?))
        }
        // OSC 4/104 maps 0-255 to palette, 256-259 to special offset by the
        // palette count.
        Operation::Osc4 | Operation::Osc104 => {
            if let Ok(idx) = u8::try_from(color) {
                Some(Target::Palette(idx))
            } else {
                Some(Target::Special(special_from_int(u64::from(color - 256))?))
            }
        }
        _ => None,
    }
}

fn parse_rgb(spec: &[u8]) -> Option<RGB> {
    let value = std::str::from_utf8(spec).ok()?;
    RGB::parse(value).ok()
}

/// OSC 4/5.
fn parse_get_set_ansi_color(op: Operation, buf: &[u8]) -> List {
    // Note: in ANY error scenario below we return the accumulated results.
    // This matches the xterm behavior (see misc.c ChangeAnsiColorRequest).
    let mut result = List::new();
    let mut it = tokens(buf);
    loop {
        // We expect a `c; spec` pair. If either doesn't exist then we return
        // the results up to this point.
        let Some(color_str) = it.next() else {
            return result;
        };
        let Some(spec_str) = it.next() else {
            return result;
        };

        // Color must be numeric. u9 because that'll fit our palette + special.
        let Some(color) = parse_uint(color_str, 10) else {
            return result;
        };
        if color > 511 {
            return result;
        }
        let color = color as u16;

        let Some(target) = parse_ansi_target(op, color) else {
            return result;
        };

        // "?" always results in a query.
        if spec_str == b"?" {
            result.push(Request::Query(target));
            continue;
        }

        let Some(rgb) = parse_rgb(spec_str) else {
            return result;
        };
        result.push(Request::Set(ColoredTarget { target, color: rgb }));
    }
}

/// OSC 104/105: Reset ANSI Colors.
fn parse_reset_ansi_color(op: Operation, buf: &[u8]) -> List {
    // Note: xterm stops parsing the reset list on any error, but we're more
    // flexible and try the next value.
    let mut result = List::new();
    let mut it = tokens(buf);
    loop {
        let Some(color_str) = it.next() else {
            // If no parameters are given, we reset the full table.
            if result.is_empty() {
                result.push(match op {
                    Operation::Osc104 => Request::ResetPalette,
                    Operation::Osc105 => Request::ResetSpecial,
                    _ => unreachable!(),
                });
            }
            return result;
        };

        // Empty color strings are ignored, not treated as an error.
        if color_str.is_empty() {
            continue;
        }

        let Some(color) = parse_uint(color_str, 10) else {
            continue;
        };
        if color > 511 {
            continue;
        }
        let color = color as u16;

        let Some(target) = parse_ansi_target(op, color) else {
            continue;
        };
        result.push(Request::Reset(target));
    }
}

/// OSC 10-19: Get/Set Dynamic Colors.
fn parse_get_set_dynamic_color(start: Dynamic, buf: &[u8]) -> List {
    // Note: in ANY error scenario below we return the accumulated results.
    let mut result = List::new();
    let mut color = start;
    for spec_str in tokens(buf) {
        if spec_str == b"?" {
            result.push(Request::Query(Target::Dynamic(color)));
        } else {
            let Some(rgb) = parse_rgb(spec_str) else {
                return result;
            };
            result.push(Request::Set(ColoredTarget {
                target: Target::Dynamic(color),
                color: rgb,
            }));
        }

        // Each successive value uses the next color so long as it exists.
        let Some(next) = color.next() else {
            return result;
        };
        color = next;
    }
    result
}

/// OSC 110-119: Reset Dynamic Colors.
fn parse_reset_dynamic_color(color: Dynamic, buf: &[u8]) -> List {
    let mut result = List::new();
    if tokens(buf).next().is_some() {
        return result;
    }
    result.push(Request::Reset(Target::Dynamic(color)));
    result
}

/// The accumulated color requests for one OSC.
///
/// A [`Vec`] replaces Zig's `SegmentedList`; most operations send only one
/// request so the preallocation hint is retained.
pub type List = Vec<Request>;

/// A single operation related to the terminal color palette.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Request {
    Set(ColoredTarget),
    Query(Target),
    Reset(Target),
    ResetPalette,
    ResetSpecial,
}

/// The target of a color operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Palette(u8),
    Special(SpecialColor),
    Dynamic(Dynamic),
}

/// A target paired with a color.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ColoredTarget {
    pub target: Target,
    pub color: RGB,
}

#[cfg(test)]
mod tests {
    use super::*;

    const RED: RGB = RGB { r: 255, g: 0, b: 0 };
    const BLUE: RGB = RGB { r: 0, g: 0, b: 255 };

    fn special(i: usize) -> SpecialColor {
        special_from_int(i as u64).unwrap()
    }

    #[test]
    fn color_indexes_reject_digit_separators() {
        for op in [Operation::Osc4, Operation::Osc5] {
            let list = parse_color(op, b"1;red;0_3;blue;2;green");
            // Invalid indexes stop get/set requests at the valid prefix.
            assert_eq!(list.len(), 1);
        }

        for op in [Operation::Osc104, Operation::Osc105] {
            let list = parse_color(op, b"1;0_3;2");
            // Invalid indexes are skipped in reset requests.
            assert_eq!(list.len(), 2);
        }
    }

    #[test]
    fn osc_4() {
        // Test every palette index.
        for idx in 0..u8::MAX {
            // Simple color set.
            let body = format!("{idx};red");
            let list = parse_color(Operation::Osc4, body.as_bytes());
            assert_eq!(list.len(), 1);
            assert_eq!(
                list[0],
                Request::Set(ColoredTarget {
                    target: Target::Palette(idx),
                    color: RED,
                })
            );

            // Simple color query.
            let body = format!("{idx};?");
            let list = parse_color(Operation::Osc4, body.as_bytes());
            assert_eq!(list.len(), 1);
            assert_eq!(list[0], Request::Query(Target::Palette(idx)));

            // Trailing invalid data produces results up to that point.
            let body = format!("{idx};red;");
            let list = parse_color(Operation::Osc4, body.as_bytes());
            assert_eq!(list.len(), 1);
            assert_eq!(
                list[0],
                Request::Set(ColoredTarget {
                    target: Target::Palette(idx),
                    color: RED,
                })
            );

            // Whitespace doesn't produce a working value in xterm but we allow
            // it because Kitty does and it seems harmless.
            let body = format!("{idx};red ");
            let list = parse_color(Operation::Osc4, body.as_bytes());
            assert_eq!(list.len(), 1);
            assert_eq!(
                list[0],
                Request::Set(ColoredTarget {
                    target: Target::Palette(idx),
                    color: RED,
                })
            );
        }

        // Test every special color.
        for i in 0..5 {
            let special = special(i);
            let body = format!("{};red", 256 + i);
            let list = parse_color(Operation::Osc4, body.as_bytes());
            assert_eq!(list.len(), 1);
            assert_eq!(
                list[0],
                Request::Set(ColoredTarget {
                    target: Target::Special(special),
                    color: RED,
                })
            );
        }
    }

    #[test]
    fn osc_5() {
        for i in 0..5 {
            let special = special(i);
            let body = format!("{i};red");
            let list = parse_color(Operation::Osc5, body.as_bytes());
            assert_eq!(list.len(), 1);
            assert_eq!(
                list[0],
                Request::Set(ColoredTarget {
                    target: Target::Special(special),
                    color: RED,
                })
            );
        }
    }

    #[test]
    fn osc_4_multiple_requests() {
        let list = parse_color(Operation::Osc4, b"0;red;1;blue");
        assert_eq!(list.len(), 2);
        assert_eq!(
            list[0],
            Request::Set(ColoredTarget {
                target: Target::Palette(0),
                color: RED,
            })
        );
        assert_eq!(
            list[1],
            Request::Set(ColoredTarget {
                target: Target::Palette(1),
                color: BLUE,
            })
        );

        // Multiple requests with same index overwrite each other.
        let list = parse_color(Operation::Osc4, b"0;red;0;blue");
        assert_eq!(list.len(), 2);
        assert_eq!(
            list[0],
            Request::Set(ColoredTarget {
                target: Target::Palette(0),
                color: RED,
            })
        );
        assert_eq!(
            list[1],
            Request::Set(ColoredTarget {
                target: Target::Palette(0),
                color: BLUE,
            })
        );
    }

    #[test]
    fn osc_104() {
        for idx in 0..u8::MAX {
            let body = format!("{idx}");
            let list = parse_color(Operation::Osc104, body.as_bytes());
            assert_eq!(list.len(), 1);
            assert_eq!(list[0], Request::Reset(Target::Palette(idx)));
        }

        for i in 0..5 {
            let special = special(i);
            let body = format!("{}", 256 + i);
            let list = parse_color(Operation::Osc104, body.as_bytes());
            assert_eq!(list.len(), 1);
            assert_eq!(list[0], Request::Reset(Target::Special(special)));
        }
    }

    #[test]
    fn osc_104_empty_index() {
        let list = parse_color(Operation::Osc104, b"0;;1");
        assert_eq!(list.len(), 2);
        assert_eq!(list[0], Request::Reset(Target::Palette(0)));
        assert_eq!(list[1], Request::Reset(Target::Palette(1)));
    }

    #[test]
    fn osc_104_invalid_index() {
        let list = parse_color(Operation::Osc104, b"ffff;1");
        assert_eq!(list.len(), 1);
        assert_eq!(list[0], Request::Reset(Target::Palette(1)));
    }

    #[test]
    fn osc_104_reset_all() {
        let list = parse_color(Operation::Osc104, b"");
        assert_eq!(list.len(), 1);
        assert_eq!(list[0], Request::ResetPalette);
    }

    #[test]
    fn osc_105_reset_all() {
        let list = parse_color(Operation::Osc105, b"");
        assert_eq!(list.len(), 1);
        assert_eq!(list[0], Request::ResetSpecial);
    }

    #[test]
    fn dynamic() {
        let all = [
            Dynamic::Foreground,
            Dynamic::Background,
            Dynamic::Cursor,
            Dynamic::PointerForeground,
            Dynamic::PointerBackground,
            Dynamic::TektronixForeground,
            Dynamic::TektronixBackground,
            Dynamic::HighlightBackground,
            Dynamic::TektronixCursor,
            Dynamic::HighlightForeground,
        ];
        let ops = [
            Operation::Osc10,
            Operation::Osc11,
            Operation::Osc12,
            Operation::Osc13,
            Operation::Osc14,
            Operation::Osc15,
            Operation::Osc16,
            Operation::Osc17,
            Operation::Osc18,
            Operation::Osc19,
        ];

        for (color, op) in all.into_iter().zip(ops) {
            let list = parse_color(op, b"red");
            assert_eq!(list.len(), 1);
            assert_eq!(
                list[0],
                Request::Set(ColoredTarget {
                    target: Target::Dynamic(color),
                    color: RED,
                })
            );
        }
    }

    #[test]
    fn dynamic_multiple() {
        let list = parse_color(Operation::Osc11, b"red;blue");
        assert_eq!(list.len(), 2);
        assert_eq!(
            list[0],
            Request::Set(ColoredTarget {
                target: Target::Dynamic(Dynamic::Background),
                color: RED,
            })
        );
        assert_eq!(
            list[1],
            Request::Set(ColoredTarget {
                target: Target::Dynamic(Dynamic::Cursor),
                color: BLUE,
            })
        );
    }

    #[test]
    fn reset_dynamic() {
        let all = [
            Dynamic::Foreground,
            Dynamic::Background,
            Dynamic::Cursor,
            Dynamic::PointerForeground,
            Dynamic::PointerBackground,
            Dynamic::TektronixForeground,
            Dynamic::TektronixBackground,
            Dynamic::HighlightBackground,
            Dynamic::TektronixCursor,
            Dynamic::HighlightForeground,
        ];
        let ops = [
            Operation::Osc110,
            Operation::Osc111,
            Operation::Osc112,
            Operation::Osc113,
            Operation::Osc114,
            Operation::Osc115,
            Operation::Osc116,
            Operation::Osc117,
            Operation::Osc118,
            Operation::Osc119,
        ];

        for (color, op) in all.into_iter().zip(ops) {
            let list = parse_color(op, b"");
            assert_eq!(list.len(), 1);
            assert_eq!(list[0], Request::Reset(Target::Dynamic(color)));

            // xterm allows a trailing semicolon.
            let list = parse_color(op, b";");
            assert_eq!(list.len(), 1);
            assert_eq!(list[0], Request::Reset(Target::Dynamic(color)));

            // xterm does NOT allow any whitespace.
            let list = parse_color(op, b" ");
            assert_eq!(list.len(), 0);
        }
    }

    #[test]
    fn osc_4_empty_param() {
        let mut p = Parser::new();
        for &ch in b"4;;" {
            p.next(ch);
        }
        assert!(p.end(Some(0x1b)).is_none());
    }
}
