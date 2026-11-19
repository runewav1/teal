//! OSC 22: set the mouse shape.
//!
//! This is a port of `src/terminal/osc/parsers/mouse_shape.zig`.

use crate::terminal::osc::{Command, Parser, State};

/// Parse OSC 22.
pub(crate) fn parse(parser: &mut Parser) -> Option<()> {
    debug_assert_eq!(parser.state, State::S22);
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

    parser.command = Command::MouseShape { value };
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pointer_cursor() {
        let mut p = Parser::new();
        for &ch in b"22;pointer" {
            p.next(ch);
        }
        match p.end(None).unwrap() {
            Command::MouseShape { value } => assert_eq!(value, b"pointer"),
            other => panic!("unexpected command: {other:?}"),
        }
    }
}
