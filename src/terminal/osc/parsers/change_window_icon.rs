//! OSC 1: change the window icon.
//!
//! This is a port of `src/terminal/osc/parsers/change_window_icon.zig`.

use crate::terminal::osc::{Command, Parser, State};

/// Parse OSC 1.
pub(crate) fn parse(parser: &mut Parser) -> Option<()> {
    let icon = {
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

    parser.command = Command::ChangeWindowIcon { icon };
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn change_window_icon() {
        let mut p = Parser::new();
        for &ch in b"1;ab" {
            p.next(ch);
        }
        let cmd = p.end(None).unwrap();
        match cmd {
            Command::ChangeWindowIcon { icon } => assert_eq!(icon, b"ab"),
            other => panic!("unexpected command: {other:?}"),
        }
    }
}
