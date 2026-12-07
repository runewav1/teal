//! OSC 21: the Kitty Color Protocol.
//!
//! This is a port of `src/terminal/osc/parsers/kitty_color.zig`.
//!
//! # Divergence from Ghostty
//!
//! The request list is an owned [`Vec`] inside [`crate::terminal::kitty::color::OSC`].

use crate::terminal::color::RGB;
use crate::terminal::kitty::color::{Kind, OSC, Request};
use crate::terminal::osc::{Command, Parser, State, Terminator};

/// Parse OSC 21, the Kitty Color Protocol.
pub(crate) fn parse(parser: &mut Parser, terminator_ch: Option<u8>) -> Option<()> {
    debug_assert_eq!(parser.state, State::S21);

    if !parser.has_allocator {
        parser.state = State::Invalid;
        return None;
    }
    let Some(capture) = parser.capture.as_ref() else {
        parser.state = State::Invalid;
        return None;
    };

    let mut list = Vec::new();
    for kv in capture.trailing().split(|&b| b == b';') {
        let (k, rest) = match kv.iter().position(|&b| b == b'=') {
            Some(eq) => (&kv[..eq], Some(trim_spaces(&kv[eq + 1..]))),
            None => (kv, None),
        };
        if k.is_empty() {
            continue;
        }
        if list.len() >= Kind::MAX * 2 {
            parser.state = State::Invalid;
            return None;
        }
        let Some(key) = Kind::parse(k) else {
            list.push(Request::Unknown(k.to_vec()));
            continue;
        };
        let Some(value) = rest else {
            list.push(Request::Reset(key));
            continue;
        };
        if value.is_empty() {
            list.push(Request::Dynamic(key));
        } else if value == b"?" {
            list.push(Request::Query(key));
        } else {
            let Ok(value) = std::str::from_utf8(value) else {
                continue;
            };
            match RGB::parse(value) {
                Ok(color) => list.push(Request::Set { key, color }),
                Err(_) => continue,
            }
        }
    }

    parser.command = Command::KittyColorProtocol(OSC {
        list,
        terminator: Terminator::from_char(terminator_ch),
    });
    Some(())
}

/// Trim only spaces, matching the upstream `std.mem.trim(u8, value, " ")`.
const fn trim_spaces(mut value: &[u8]) -> &[u8] {
    while let [b' ', rest @ ..] = value {
        value = rest;
    }
    while let [rest @ .., b' '] = value {
        value = rest;
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::kitty::color::Special;

    const INPUT: &[u8] = b"21;foreground=?;background=rgb:f0/f8/ff;cursor=aliceblue;cursor_text;visual_bell=;selection_foreground=#xxxyyzz;selection_background=?;selection_background=#aabbcc;2=?;3=rgbi:1.0/1.0/1.0";

    fn feed(input: &[u8]) -> Parser {
        let mut p = Parser::with_allocator();
        for &ch in input {
            p.next(ch);
        }
        p
    }

    fn osc(input: &[u8]) -> OSC {
        match feed(input).end(Some(0x1b)).cloned().unwrap() {
            Command::KittyColorProtocol(osc) => osc,
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn kitty_color_protocol() {
        let osc = osc(INPUT);
        assert_eq!(osc.list.len(), 9);
        assert_eq!(
            osc.list[0],
            Request::Query(Kind::Special(Special::Foreground))
        );
        assert_eq!(
            osc.list[1],
            Request::Set {
                key: Kind::Special(Special::Background),
                color: RGB {
                    r: 0xf0,
                    g: 0xf8,
                    b: 0xff
                },
            }
        );
        assert_eq!(
            osc.list[2],
            Request::Set {
                key: Kind::Special(Special::Cursor),
                color: RGB {
                    r: 0xf0,
                    g: 0xf8,
                    b: 0xff
                },
            }
        );
        assert_eq!(
            osc.list[3],
            Request::Reset(Kind::Special(Special::CursorText))
        );
        assert_eq!(
            osc.list[4],
            Request::Dynamic(Kind::Special(Special::VisualBell))
        );
        assert_eq!(
            osc.list[5],
            Request::Query(Kind::Special(Special::SelectionBackground))
        );
        assert_eq!(
            osc.list[6],
            Request::Set {
                key: Kind::Special(Special::SelectionBackground),
                color: RGB {
                    r: 0xaa,
                    g: 0xbb,
                    b: 0xcc
                },
            }
        );
        assert_eq!(osc.list[7], Request::Query(Kind::Palette(2)));
        assert_eq!(
            osc.list[8],
            Request::Set {
                key: Kind::Palette(3),
                color: RGB {
                    r: 0xff,
                    g: 0xff,
                    b: 0xff
                },
            }
        );
    }

    #[test]
    fn kitty_color_protocol_without_allocator() {
        let mut p = Parser::new();
        for &ch in b"21;foreground=?" {
            p.next(ch);
        }
        assert!(p.end(Some(0x1b)).is_none());
    }

    #[test]
    fn kitty_color_protocol_double_reset() {
        let mut p = feed(INPUT);
        assert!(matches!(
            p.end(Some(0x1b)),
            Some(Command::KittyColorProtocol(_))
        ));

        p.reset();
        p.reset();
    }

    #[test]
    fn kitty_color_protocol_reset_after_invalid() {
        let mut p = feed(INPUT);
        assert!(matches!(
            p.end(Some(0x1b)),
            Some(Command::KittyColorProtocol(_))
        ));

        p.reset();
        assert_eq!(p.state, State::Start);
        p.next(b'X');
        assert_eq!(p.state, State::Invalid);

        p.reset();
    }

    #[test]
    fn kitty_color_protocol_no_key() {
        let osc = osc(b"21;");
        assert_eq!(osc.list.len(), 0);
    }

    #[test]
    fn kitty_color_protocol_unknown_keys_count_toward_the_request_limit() {
        let mut input = b"21;".to_vec();
        for _ in 0..Kind::MAX * 2 {
            input.extend_from_slice(b"x;");
        }
        assert_eq!(osc(&input).list.len(), Kind::MAX * 2);
        input.extend_from_slice(b"x");
        assert!(feed(&input).end(Some(0x1b)).is_none());
    }
}
