//! OSC 52: clipboard contents.
//!
//! This is a port of `src/terminal/osc/parsers/clipboard_operation.zig`.

use crate::terminal::osc::{Command, Parser, State, Terminator};

/// Parse OSC 52.
pub(crate) fn parse(parser: &mut Parser, terminator_ch: Option<u8>) -> Option<()> {
    debug_assert_eq!(parser.state, State::S52);

    let (kind, data) = {
        let Some(capture) = parser.capture.as_mut() else {
            parser.state = State::Invalid;
            return None;
        };
        if capture.write_byte(0).is_err() {
            parser.state = State::Invalid;
            return None;
        }
        let data = capture.trailing();
        if data.len() == 1 {
            parser.state = State::Invalid;
            return None;
        }
        if data[0] == b';' {
            (b'c', data[1..data.len() - 1].to_vec())
        } else {
            if data.len() < 2 || data[1] != b';' {
                parser.state = State::Invalid;
                return None;
            }
            (data[0], data[2..data.len() - 1].to_vec())
        }
    };

    parser.command = Command::ClipboardContents {
        kind,
        data,
        terminator: Terminator::from_char(terminator_ch),
    };
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn get_set_clipboard() {
        let mut p = Parser::new();
        for &ch in b"52;s;?" {
            p.next(ch);
        }
        match p.end(None).unwrap() {
            Command::ClipboardContents {
                kind,
                data,
                terminator,
            } => {
                assert_eq!(*kind, b's');
                assert_eq!(data, b"?");
                assert_eq!(*terminator, Terminator::St);
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn get_clipboard_with_bel_terminator() {
        let mut p = Parser::new();
        for &ch in b"52;c;?" {
            p.next(ch);
        }
        match p.end(Some(0x07)).unwrap() {
            Command::ClipboardContents { terminator, .. } => {
                assert_eq!(*terminator, Terminator::Bel);
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn get_set_clipboard_optional_parameter() {
        let mut p = Parser::new();
        for &ch in b"52;;?" {
            p.next(ch);
        }
        match p.end(None).unwrap() {
            Command::ClipboardContents { kind, data, .. } => {
                assert_eq!(*kind, b'c');
                assert_eq!(data, b"?");
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn get_set_clipboard_with_allocator() {
        let mut p = Parser::with_allocator();
        for &ch in b"52;s;?" {
            p.next(ch);
        }
        match p.end(None).unwrap() {
            Command::ClipboardContents { kind, data, .. } => {
                assert_eq!(*kind, b's');
                assert_eq!(data, b"?");
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn clear_clipboard() {
        let mut p = Parser::new();
        for &ch in b"52;;" {
            p.next(ch);
        }
        match p.end(None).unwrap() {
            Command::ClipboardContents { kind, data, .. } => {
                assert_eq!(*kind, b'c');
                assert!(data.is_empty());
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }
}
