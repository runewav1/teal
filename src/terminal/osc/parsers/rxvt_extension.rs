//! OSC 777: rxvt-unicode extensions.
//!
//! This is a port of `src/terminal/osc/parsers/rxvt_extension.zig`.

use crate::terminal::osc::{Command, Parser, State};

/// Parse OSC 777.
pub(crate) fn parse(parser: &mut Parser) -> Option<()> {
    let (title, body) = {
        let Some(capture) = parser.capture.as_mut() else {
            parser.state = State::Invalid;
            return None;
        };
        // Ensure that the data is sentinel terminated.
        if capture.write_byte(0).is_err() {
            parser.state = State::Invalid;
            return None;
        }
        let data = capture.trailing();
        let Some(k) = data.iter().position(|&b| b == b';') else {
            parser.state = State::Invalid;
            return None;
        };
        let ext = &data[..k];
        if ext != b"notify" {
            // Unknown rxvt extension; Ghostty logs a warning.
            parser.state = State::Invalid;
            return None;
        }
        let Some(t) = data[k + 1..]
            .iter()
            .position(|&b| b == b';')
            .map(|i| k + 1 + i)
        else {
            // The notify extension is missing the title.
            parser.state = State::Invalid;
            return None;
        };
        (
            data[k + 1..t].to_vec(),
            data[t + 1..data.len() - 1].to_vec(),
        )
    };

    parser.command = Command::ShowDesktopNotification { title, body };
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn show_desktop_notification_with_title() {
        let mut p = Parser::new();
        for &ch in b"777;notify;Title;Body" {
            p.next(ch);
        }
        match p.end(Some(0x1b)).unwrap() {
            Command::ShowDesktopNotification { title, body } => {
                assert_eq!(title, b"Title");
                assert_eq!(body, b"Body");
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }
}
