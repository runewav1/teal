//! OSC 8: hyperlinks.
//!
//! This is a port of `src/terminal/osc/parsers/hyperlink.zig`.

use crate::terminal::osc::{Command, Parser, State};

/// Parse OSC 8 hyperlinks.
pub(crate) fn parse(parser: &mut Parser) -> Option<()> {
    let (uri, options) = {
        let Some(capture) = parser.capture.as_mut() else {
            parser.state = State::Invalid;
            return None;
        };
        if capture.write_byte(0).is_err() {
            parser.state = State::Invalid;
            return None;
        }
        let data = capture.trailing();
        let Some(s) = data.iter().position(|&b| b == b';') else {
            parser.state = State::Invalid;
            return None;
        };
        (data[s + 1..data.len() - 1].to_vec(), data[..s].to_vec())
    };

    let mut kvs = options;
    for b in &mut kvs {
        if *b == b':' {
            *b = 0;
        }
    }
    // The byte that used to hold ';' is a NUL sentinel in Ghostty's buffer.
    kvs.push(0);

    let mut kv_start = 0;
    let mut id = None;
    while kv_start < kvs.len() {
        let Some(offset) = kvs[kv_start + 1..].iter().position(|&b| b == 0) else {
            break;
        };
        let kv_end = kv_start + 1 + offset;
        let kv = &kvs[kv_start..kv_end + 1];
        let Some(v) = kv.iter().position(|&b| b == b'=') else {
            break;
        };
        let key = &kv[..v];
        let value = &kv[v + 1..kv.len() - 1];
        if key == b"id" {
            if !value.is_empty() {
                id = Some(value.to_vec());
            }
        } else {
            // Unknown hyperlink option; Ghostty logs a warning.
        }
        kv_start = kv_end + 1;
    }

    if uri.is_empty() {
        if id.is_some() {
            parser.state = State::Invalid;
            return None;
        }
        parser.command = Command::HyperlinkEnd;
        return Some(());
    }

    parser.command = Command::HyperlinkStart { id, uri };
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_input(input: &[u8]) -> Option<Command> {
        let mut p = Parser::new();
        for &ch in input {
            p.next(ch);
        }
        p.end(Some(0x1b)).cloned()
    }

    #[test]
    fn hyperlink() {
        match parse_input(b"8;;http://example.com").unwrap() {
            Command::HyperlinkStart { id, uri } => {
                assert_eq!(id, None);
                assert_eq!(uri, b"http://example.com");
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn hyperlink_with_id_set() {
        match parse_input(b"8;id=foo;http://example.com").unwrap() {
            Command::HyperlinkStart { id, uri } => {
                assert_eq!(id, Some(b"foo".to_vec()));
                assert_eq!(uri, b"http://example.com");
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn hyperlink_with_empty_id() {
        match parse_input(b"8;id=;http://example.com").unwrap() {
            Command::HyperlinkStart { id, uri } => {
                assert_eq!(id, None);
                assert_eq!(uri, b"http://example.com");
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn hyperlink_with_incomplete_key() {
        match parse_input(b"8;id;http://example.com").unwrap() {
            Command::HyperlinkStart { id, uri } => {
                assert_eq!(id, None);
                assert_eq!(uri, b"http://example.com");
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn hyperlink_with_empty_key() {
        match parse_input(b"8;=value;http://example.com").unwrap() {
            Command::HyperlinkStart { id, uri } => {
                assert_eq!(id, None);
                assert_eq!(uri, b"http://example.com");
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn hyperlink_with_empty_key_and_id() {
        match parse_input(b"8;=value:id=foo;http://example.com").unwrap() {
            Command::HyperlinkStart { id, uri } => {
                assert_eq!(id, Some(b"foo".to_vec()));
                assert_eq!(uri, b"http://example.com");
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn hyperlink_with_empty_uri() {
        assert!(parse_input(b"8;id=foo;").is_none());
    }

    #[test]
    fn hyperlink_end() {
        assert!(matches!(
            parse_input(b"8;;").unwrap(),
            Command::HyperlinkEnd
        ));
    }
}
