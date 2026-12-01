//! Kitty's clipboard protocol (OSC 5522).
//!
//! Specification: <https://sw.kovidgoyal.net/kitty/clipboard/>
//! <https://rockorager.dev/misc/bracketed-paste-mime/>
//!
//! This is a port of `src/terminal/osc/parsers/kitty_clipboard_protocol.zig`.
//!
//! # Divergence from Ghostty
//!
//! [`OSC`] owns its metadata and payload bytes; Zig borrows them from the
//! parser buffer. The comptime-typed `readOption` is exposed as one typed
//! accessor per option.

use crate::terminal::osc::kitty_metadata::ValueIterator;
use crate::terminal::osc::{Command, Parser, State, Terminator};

/// A parsed OSC 5522 sequence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OSC {
    /// The raw metadata that was received.
    pub metadata: Vec<u8>,
    /// The raw payload. It may be Base64 encoded, check the `e` option.
    pub payload: Option<Vec<u8>>,
    /// The terminator that was used in case we need to send a response.
    pub terminator: Terminator,
}

impl OSC {
    fn first_value<'a>(&'a self, key: &'a [u8]) -> Option<&'a [u8]> {
        ValueIterator::new(&self.metadata, key, None).next()
    }

    /// Read the `id` option.
    pub fn id(&self) -> Option<&[u8]> {
        parse_identifier(self.first_value(b"id")?)
    }

    /// Read the `loc` option.
    pub fn loc(&self) -> Option<Location> {
        Location::init(self.first_value(b"loc")?)
    }

    /// Read the `mime` option.
    pub fn mime(&self) -> Option<&[u8]> {
        self.first_value(b"mime")
    }

    /// Read the `name` option.
    pub fn name(&self) -> Option<&[u8]> {
        self.first_value(b"name")
    }

    /// Read the `password` option.
    pub fn password(&self) -> Option<&[u8]> {
        self.first_value(b"password")
    }

    /// Read the `pw` option.
    pub fn pw(&self) -> Option<&[u8]> {
        self.first_value(b"pw")
    }

    /// Read the `status` option.
    pub fn status(&self) -> Option<Status> {
        Status::init(self.first_value(b"status")?)
    }

    /// Read the `type` option.
    pub fn operation(&self) -> Option<Operation> {
        Operation::init(self.first_value(b"type")?)
    }
}

/// Clipboard location.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Location {
    Primary,
}

impl Location {
    const fn init(str: &[u8]) -> Option<Self> {
        match str {
            b"primary" => Some(Self::Primary),
            _ => None,
        }
    }
}

/// Clipboard operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operation {
    Read,
    Walias,
    Wdata,
    Write,
}

impl Operation {
    const fn init(str: &[u8]) -> Option<Self> {
        match str {
            b"read" => Some(Self::Read),
            b"walias" => Some(Self::Walias),
            b"wdata" => Some(Self::Wdata),
            b"write" => Some(Self::Write),
            _ => None,
        }
    }
}

/// Clipboard operation status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Data,
    Done,
    Ebusy,
    Efbig,
    Einval,
    Eio,
    Enosys,
    Eperm,
    Ok,
}

impl Status {
    const fn init(str: &[u8]) -> Option<Self> {
        match str {
            b"DATA" => Some(Self::Data),
            b"DONE" => Some(Self::Done),
            b"EBUSY" => Some(Self::Ebusy),
            b"EFBIG" => Some(Self::Efbig),
            b"EINVAL" => Some(Self::Einval),
            b"EIO" => Some(Self::Eio),
            b"ENOSYS" => Some(Self::Enosys),
            b"EPERM" => Some(Self::Eperm),
            b"OK" => Some(Self::Ok),
            _ => None,
        }
    }
}

/// Characters that are valid in identifiers.
const VALID_IDENTIFIER_CHARACTERS: &[u8] =
    b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789-_+.";

fn is_valid_identifier(str: &[u8]) -> bool {
    !str.is_empty() && str.iter().all(|b| VALID_IDENTIFIER_CHARACTERS.contains(b))
}

fn parse_identifier(str: &[u8]) -> Option<&[u8]> {
    is_valid_identifier(str).then_some(str)
}

/// Parse OSC 5522.
pub(crate) fn parse(parser: &mut Parser, terminator_ch: Option<u8>) -> Option<()> {
    debug_assert_eq!(parser.state, State::S5522);

    let data = {
        let Some(capture) = parser.capture.as_ref() else {
            parser.state = State::Invalid;
            return None;
        };
        capture.trailing().to_vec()
    };

    let (metadata, payload) = match data.iter().position(|&b| b == b';') {
        Some(start) => (data[..start].to_vec(), Some(data[start + 1..].to_vec())),
        None => (data, None),
    };

    parser.command = Command::KittyClipboardProtocol(OSC {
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
            Command::KittyClipboardProtocol(osc) => osc,
            other => panic!("unexpected command: {other:?}"),
        }
    }

    fn assert_all_options_none(osc: &OSC) {
        assert_eq!(osc.id(), None);
        assert_eq!(osc.loc(), None);
        assert_eq!(osc.mime(), None);
        assert_eq!(osc.name(), None);
        assert_eq!(osc.password(), None);
        assert_eq!(osc.pw(), None);
        assert_eq!(osc.status(), None);
        assert_eq!(osc.operation(), None);
    }

    #[test]
    fn empty_metadata_and_missing_payload() {
        let osc = osc(b"5522;");
        assert!(osc.metadata.is_empty());
        assert_eq!(osc.payload, None);
        assert_all_options_none(&osc);
    }

    #[test]
    fn empty_metadata_and_empty_payload() {
        let osc = osc(b"5522;;");
        assert!(osc.metadata.is_empty());
        assert_eq!(osc.payload.as_deref(), Some(b"".as_slice()));
        assert_all_options_none(&osc);
    }

    #[test]
    fn non_empty_metadata_and_payload() {
        let osc = osc(b"5522;type=read;dGV4dC9wbGFpbg==");
        assert_eq!(osc.metadata, b"type=read");
        assert_eq!(osc.payload.as_deref(), Some(b"dGV4dC9wbGFpbg==".as_slice()));
        assert_eq!(osc.id(), None);
        assert_eq!(osc.loc(), None);
        assert_eq!(osc.mime(), None);
        assert_eq!(osc.name(), None);
        assert_eq!(osc.password(), None);
        assert_eq!(osc.pw(), None);
        assert_eq!(osc.status(), None);
        assert_eq!(osc.operation(), Some(Operation::Read));
    }

    #[test]
    fn empty_id() {
        let osc = osc(b"5522;id=");
        assert_eq!(osc.id(), None);
    }

    #[test]
    fn valid_id() {
        let osc = osc(b"5522;id=5c076ad9-d36f-4705-847b-d4dbf356cc0d");
        assert_eq!(osc.id().unwrap(), b"5c076ad9-d36f-4705-847b-d4dbf356cc0d");
    }

    #[test]
    fn invalid_id() {
        let osc = osc(b"5522;id=*42*");
        assert_eq!(osc.id(), None);
    }

    #[test]
    fn invalid_status() {
        let osc = osc(b"5522;status=BOBR");
        assert_eq!(osc.status(), None);
    }

    #[test]
    fn valid_status() {
        let osc = osc(b"5522;status=DONE");
        assert_eq!(osc.status(), Some(Status::Done));
    }

    #[test]
    fn invalid_location() {
        let osc = osc(b"5522;loc=bobr");
        assert_eq!(osc.loc(), None);
    }

    #[test]
    fn valid_location() {
        let osc = osc(b"5522;loc=primary");
        assert_eq!(osc.loc(), Some(Location::Primary));
    }

    #[test]
    fn password_1() {
        let osc = osc(b"5522;pw=R2hvc3R0eQ==:name=Qk9CUiBLVVJXQQ==");
        assert_eq!(osc.pw().unwrap(), b"R2hvc3R0eQ==");
        assert_eq!(osc.name().unwrap(), b"Qk9CUiBLVVJXQQ==");
    }

    #[test]
    fn password_2() {
        let osc = osc(b"5522;password=R2hvc3R0eQ==");
        assert_eq!(osc.password().unwrap(), b"R2hvc3R0eQ==");
    }

    #[test]
    fn example_1() {
        let osc = osc(b"5522;type=read:status=OK");
        assert_eq!(osc.payload, None);
        assert_eq!(osc.id(), None);
        assert_eq!(osc.loc(), None);
        assert_eq!(osc.mime(), None);
        assert_eq!(osc.name(), None);
        assert_eq!(osc.password(), None);
        assert_eq!(osc.pw(), None);
        assert_eq!(osc.status(), Some(Status::Ok));
        assert_eq!(osc.operation(), Some(Operation::Read));
    }

    #[test]
    fn example_2() {
        let osc = osc(b"5522;type=read:mime=dGV4dC9wbGFpbg==;R2hvc3R0eQ==");
        assert_eq!(osc.payload.as_deref(), Some(b"R2hvc3R0eQ==".as_slice()));
        assert_eq!(osc.id(), None);
        assert_eq!(osc.loc(), None);
        assert_eq!(osc.mime().unwrap(), b"dGV4dC9wbGFpbg==");
        assert_eq!(osc.name(), None);
        assert_eq!(osc.password(), None);
        assert_eq!(osc.pw(), None);
        assert_eq!(osc.status(), None);
        assert_eq!(osc.operation(), Some(Operation::Read));
    }

    #[test]
    fn example_3() {
        let osc = osc(b"5522;type=read:status=OK");
        assert_eq!(osc.payload, None);
        assert_eq!(osc.status(), Some(Status::Ok));
        assert_eq!(osc.operation(), Some(Operation::Read));
    }

    #[test]
    fn example_4() {
        let osc = osc(b"5522;type=write");
        assert_eq!(osc.payload, None);
        assert_eq!(osc.operation(), Some(Operation::Write));
    }

    #[test]
    fn example_5() {
        let osc = osc(b"5522;type=wdata:mime=dGV4dC9wbGFpbg==;R2hvc3R0eQ==");
        assert_eq!(osc.payload.as_deref(), Some(b"R2hvc3R0eQ==".as_slice()));
        assert_eq!(osc.mime().unwrap(), b"dGV4dC9wbGFpbg==");
        assert_eq!(osc.operation(), Some(Operation::Wdata));
    }

    #[test]
    fn example_6() {
        let osc = osc(b"5522;type=wdata");
        assert_eq!(osc.operation(), Some(Operation::Wdata));
    }

    #[test]
    fn example_7() {
        let osc = osc(b"5522;type=write:status=DONE");
        assert_eq!(osc.status(), Some(Status::Done));
        assert_eq!(osc.operation(), Some(Operation::Write));
    }

    #[test]
    fn example_8() {
        let osc = osc(b"5522;type=write:status=EPERM");
        assert_eq!(osc.status(), Some(Status::Eperm));
        assert_eq!(osc.operation(), Some(Operation::Write));
    }

    #[test]
    fn example_9() {
        let osc =
            osc(b"5522;type=walias:mime=dGV4dC9wbGFpbg==;dGV4dC9odG1sIGFwcGxpY2F0aW9uL2pzb24=");
        assert_eq!(
            osc.payload.as_deref(),
            Some(b"dGV4dC9odG1sIGFwcGxpY2F0aW9uL2pzb24=".as_slice())
        );
        assert_eq!(osc.mime().unwrap(), b"dGV4dC9wbGFpbg==");
        assert_eq!(osc.operation(), Some(Operation::Walias));
    }

    #[test]
    fn example_10() {
        let osc = osc(b"5522;type=read:status=OK:password=Qk9CUiBLVVJXQQ==");
        assert_eq!(osc.payload, None);
        assert_eq!(osc.password().unwrap(), b"Qk9CUiBLVVJXQQ==");
        assert_eq!(osc.pw(), None);
        assert_eq!(osc.status(), Some(Status::Ok));
        assert_eq!(osc.operation(), Some(Operation::Read));
    }

    #[test]
    fn example_11() {
        let osc = osc(b"5522;type=read:status=DATA:mime=dGV4dC9wbGFpbg==");
        assert_eq!(osc.payload, None);
        assert_eq!(osc.mime().unwrap(), b"dGV4dC9wbGFpbg==");
        assert_eq!(osc.status(), Some(Status::Data));
        assert_eq!(osc.operation(), Some(Operation::Read));
    }

    #[test]
    fn example_12() {
        let osc = osc(b"5522;type=read:mime=dGV4dC9wbGFpbg==:password=Qk9CUiBLVVJXQQ==");
        assert_eq!(osc.payload, None);
        assert_eq!(osc.mime().unwrap(), b"dGV4dC9wbGFpbg==");
        assert_eq!(osc.password().unwrap(), b"Qk9CUiBLVVJXQQ==");
        assert_eq!(osc.pw(), None);
        assert_eq!(osc.status(), None);
        assert_eq!(osc.operation(), Some(Operation::Read));
    }

    #[test]
    fn example_13() {
        let osc = osc(b"5522;type=read:status=OK");
        assert_eq!(osc.payload, None);
        assert_eq!(osc.status(), Some(Status::Ok));
        assert_eq!(osc.operation(), Some(Operation::Read));
    }

    #[test]
    fn example_14() {
        let osc = osc(b"5522;type=read:status=DATA:mime=dGV4dC9wbGFpbg==;Qk9CUiBLVVJXQQ==");
        assert_eq!(osc.payload.as_deref(), Some(b"Qk9CUiBLVVJXQQ==".as_slice()));
        assert_eq!(osc.mime().unwrap(), b"dGV4dC9wbGFpbg==");
        assert_eq!(osc.status(), Some(Status::Data));
        assert_eq!(osc.operation(), Some(Operation::Read));
    }

    #[test]
    fn example_15() {
        let osc = osc(b"5522;type=read:status=OK");
        assert_eq!(osc.payload, None);
        assert_eq!(osc.status(), Some(Status::Ok));
        assert_eq!(osc.operation(), Some(Operation::Read));
    }
}
