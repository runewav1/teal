//! OSC 7: report the current working directory.
//!
//! This is a port of `src/terminal/osc/parsers/report_pwd.zig`.

use crate::terminal::osc::{Command, Parser, State};

/// Parse OSC 7.
pub(crate) fn parse(parser: &mut Parser) -> Option<()> {
    let value = {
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

    parser.command = Command::ReportPwd { value };
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_pwd() {
        let mut p = Parser::new();
        for &ch in b"7;file:///tmp/example" {
            p.next(ch);
        }
        match p.end(None).unwrap() {
            Command::ReportPwd { value } => assert_eq!(value, b"file:///tmp/example"),
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn report_pwd_empty() {
        let mut p = Parser::new();
        for &ch in b"7;" {
            p.next(ch);
        }
        match p.end(None).unwrap() {
            Command::ReportPwd { value } => assert!(value.is_empty()),
            other => panic!("unexpected command: {other:?}"),
        }
    }
}
