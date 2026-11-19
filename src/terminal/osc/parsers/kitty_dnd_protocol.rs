//! Kitty's drag and drop protocol (OSC 72).
//!
//! This only captures the raw metadata and payload for the OSC. The actual
//! protocol grammar (metadata keys, event types, chunking) is implemented in
//! `terminal/kitty/dnd.zig` and its submodules, since the protocol requires
//! stateful handling that doesn't belong in the stateless OSC parser.
//!
//! Specification: <https://sw.kovidgoyal.net/kitty/dnd-protocol/>
//!
//! This is a port of `src/terminal/osc/parsers/kitty_dnd_protocol.zig`.
//!
//! # Divergence from Ghostty
//!
//! [`OSC`] owns its metadata and payload bytes.

use crate::terminal::osc::{Command, Parser, State, Terminator};

/// A parsed OSC 72 sequence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OSC {
    /// The raw metadata that was received.
    pub metadata: Vec<u8>,

    /// The raw payload. Its meaning and encoding depend on the event type
    /// (`t` metadata key). `None` when the OSC had no `;` after the metadata;
    /// an empty payload is distinct from no payload.
    pub payload: Option<Vec<u8>>,

    /// The terminator used for this OSC, so any response can match it.
    pub terminator: Terminator,
}

/// Parse OSC 72.
pub(crate) fn parse(parser: &mut Parser, terminator_ch: Option<u8>) -> Option<()> {
    debug_assert_eq!(parser.state, State::S72);

    let data = {
        let Some(capture) = parser.capture.as_ref() else {
            parser.state = State::Invalid;
            return None;
        };
        capture.trailing().to_vec()
    };

    let (metadata, payload) = match data.iter().position(|&b| b == b';') {
        Some(sep) => (data[..sep].to_vec(), Some(data[sep + 1..].to_vec())),
        None => (data, None),
    };

    parser.command = Command::KittyDndProtocol(OSC {
        metadata,
        payload,
        terminator: Terminator::from_char(terminator_ch),
    });

    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(input: &[u8]) -> Parser {
        let mut p = Parser::with_allocator();
        for &ch in input {
            p.next(ch);
        }
        p
    }

    fn osc(input: &[u8]) -> OSC {
        match feed(input).end(Some(0x1b)).cloned().unwrap() {
            Command::KittyDndProtocol(osc) => osc,
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn metadata_only_no_payload() {
        let osc = osc(b"72;t=a");
        assert_eq!(osc.metadata, b"t=a");
        assert_eq!(osc.payload, None);
    }

    #[test]
    fn metadata_and_empty_payload() {
        let osc = osc(b"72;t=a;");
        assert_eq!(osc.metadata, b"t=a");
        assert_eq!(osc.payload.as_deref(), Some(b"".as_slice()));
    }

    #[test]
    fn metadata_and_non_empty_payload() {
        let osc = osc(b"72;t=a:i=5;text/plain text/uri-list");
        assert_eq!(osc.metadata, b"t=a:i=5");
        assert_eq!(
            osc.payload.as_deref(),
            Some(b"text/plain text/uri-list".as_slice())
        );
    }

    #[test]
    fn empty_metadata_with_payload() {
        let osc = osc(b"72;;payload");
        assert!(osc.metadata.is_empty());
        assert_eq!(osc.payload.as_deref(), Some(b"payload".as_slice()));
    }

    #[test]
    fn bel_terminator_recorded() {
        let mut p = Parser::with_allocator();
        for &ch in b"72;t=q" {
            p.next(ch);
        }
        match p.end(Some(0x07)).unwrap() {
            Command::KittyDndProtocol(osc) => assert_eq!(osc.terminator, Terminator::Bel),
            other => panic!("unexpected command: {other:?}"),
        }
    }
}
