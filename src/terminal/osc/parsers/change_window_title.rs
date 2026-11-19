//! OSC 0 and OSC 2: change the window title.
//!
//! This is a port of `src/terminal/osc/parsers/change_window_title.zig`.

use crate::terminal::osc::{Command, Parser, State};

/// Parse OSC 0 and OSC 2.
pub(crate) fn parse(parser: &mut Parser) -> Option<()> {
    let title = {
        let Some(capture) = parser.capture.as_mut() else {
            parser.state = State::Invalid;
            return None;
        };
        if capture.write_byte(0).is_err() {
            parser.state = State::Invalid;
            return None;
        }
        let data = capture.trailing();
        data[..data.len() - 1].to_vec()
    };

    parser.command = Command::ChangeWindowTitle { title };
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::osc::Parser;

    fn feed(p: &mut Parser, input: &[u8]) {
        for &ch in input {
            p.next(ch);
        }
    }

    #[test]
    fn osc_0_change_window_title() {
        let mut p = Parser::new();
        for &ch in b"0;ab" {
            p.next(ch);
        }
        let cmd = p.end(None).unwrap();
        match cmd {
            Command::ChangeWindowTitle { title } => assert_eq!(title, b"ab"),
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn osc_0_longer_than_buffer() {
        let mut p = Parser::new();
        feed(&mut p, b"0;");
        for _ in 0..Parser::MAX_BUF + 2 {
            p.next(b'a');
        }
        assert!(p.end(None).is_none());
    }

    #[test]
    fn osc_0_one_shorter_than_buffer_length() {
        let mut p = Parser::new();
        feed(&mut p, b"0;");
        let title = vec![b'a'; Parser::MAX_BUF - 1];
        for &ch in &title {
            p.next(ch);
        }
        let cmd = p.end(None).unwrap();
        match cmd {
            Command::ChangeWindowTitle { title: actual } => assert_eq!(actual, &title),
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn osc_0_exactly_at_buffer_length() {
        let mut p = Parser::new();
        feed(&mut p, b"0;");
        for _ in 0..Parser::MAX_BUF {
            p.next(b'a');
        }
        // This should be null because we always reserve space for a NUL
        // terminator.
        assert!(p.end(None).is_none());
    }

    #[test]
    fn osc_2_change_window_title_with_2() {
        let mut p = Parser::new();
        for &ch in b"2;ab" {
            p.next(ch);
        }
        let cmd = p.end(None).unwrap();
        match cmd {
            Command::ChangeWindowTitle { title } => assert_eq!(title, b"ab"),
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn osc_2_change_window_title_with_utf8() {
        let mut p = Parser::new();
        for &ch in b"2;" {
            p.next(ch);
        }
        // '—' EM DASH U+2014 (E2 80 94)
        for &ch in &[0xE2, 0x80, 0x94] {
            p.next(ch);
        }
        p.next(b' ');
        // '‐' HYPHEN U+2010 (E2 80 90), intentionally chosen to conflict with
        // the 0x90 C1 control.
        for &ch in &[0xE2, 0x80, 0x90] {
            p.next(ch);
        }
        let cmd = p.end(None).unwrap();
        match cmd {
            Command::ChangeWindowTitle { title } => {
                assert_eq!(title, "— ‐".as_bytes());
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn osc_2_change_window_title_empty() {
        let mut p = Parser::new();
        for &ch in b"2;" {
            p.next(ch);
        }
        let cmd = p.end(None).unwrap();
        match cmd {
            Command::ChangeWindowTitle { title } => assert!(title.is_empty()),
            other => panic!("unexpected command: {other:?}"),
        }
    }
}
