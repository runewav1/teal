//! Kitty clipboard protocol (OSC 5522) response encoding.
//!
//! This is a port of `src/terminal/kitty/clipboard_response.zig`.
//!
//! # Divergence from Ghostty
//!
//! - Responses are encoded into a `Vec<u8>` instead of `std.Io.Writer`.
//!   Writing to a `Vec` cannot fail, so the encode methods return `()`.
//! - [`ReadSuccess`] and [`PasteEvent`] borrow their contents like the Zig
//!   values; the `Default` implementation of [`ReadSuccess`] reproduces the
//!   Zig field defaults.
//! - The standard base64 encoder from `src/simd/base64.zig` lives in
//!   [`super::clipboard_command::base64`].

use crate::terminal::clipboard::Content;
use crate::terminal::osc::Terminator;
use crate::terminal::osc::parsers::kitty_clipboard_protocol::{Operation, Status};

use super::clipboard_command::base64;

/// Maximum raw (pre-base64) bytes per DATA packet in read responses.
/// This is specified by the protocol.
pub const READ_CHUNK_SIZE: usize = 4096;

/// Maximum requested MIME types served by a single read request.
/// Requests beyond this simply see no DATA packets for the extras,
/// which is how the protocol communicates an unavailable type anyway.
pub const MAX_READ_MIMES: usize = 4;

/// The special MIME type that requests the list of available types.
pub const TARGETS_MIME: &str = ".";

/// Maximum MIME types reported in a paste event's targets listing.
pub const MAX_LISTING_MIMES: usize = 16;

/// A single response packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Response<'a> {
    pub op: Operation,
    pub status: Status,
    pub primary: bool,
    pub id: &'a str,
    pub mime: Option<&'a str>,
    pub pw: Option<&'a str>,
    /// The raw payload; the encoder base64-encodes it. An empty payload
    /// emits no payload section at all (no ';').
    pub payload: &'a [u8],
    pub terminator: Terminator,
}

impl<'a> Response<'a> {
    /// Create a response with all optional fields at their defaults.
    pub const fn new(op: Operation, status: Status) -> Self {
        Self {
            op,
            status,
            primary: false,
            id: "",
            mime: None,
            pw: None,
            payload: b"",
            terminator: Terminator::St,
        }
    }

    /// Encode the response. Errors may result in partially written data
    /// so it is up to callers to buffer it if they need to.
    pub fn encode(&self, out: &mut Vec<u8>) {
        self.encode_metadata(out);
        if !self.payload.is_empty() {
            out.push(b';');
            base64::encode_into(self.payload, out);
        }
        out.extend_from_slice(self.terminator.as_bytes());
    }

    /// Encode the escape prefix and metadata section only: everything
    /// up to (and not including) the payload section and terminator.
    fn encode_metadata(&self, out: &mut Vec<u8>) {
        // The exact order of fields here matches what Kitty does.
        out.extend_from_slice(b"\x1b]5522;type=");
        out.extend_from_slice(operation_name(self.op).as_bytes());
        out.extend_from_slice(b":status=");
        out.extend_from_slice(status_name(self.status).as_bytes());
        if self.primary {
            out.extend_from_slice(b":loc=primary");
        }
        if !self.id.is_empty() {
            out.extend_from_slice(b":id=");
            out.extend_from_slice(self.id.as_bytes());
        }
        if let Some(mime) = self.mime {
            out.extend_from_slice(b":mime=");
            base64::encode_into(mime.as_bytes(), out);
        }
        if let Some(pw) = self.pw {
            out.extend_from_slice(b":pw=");
            base64::encode_into(pw.as_bytes(), out);
        }
    }
}

/// Encode a full successful read response: the OK packet, the targets
/// listing if requested, DATA chunks for each served representation,
/// and the final DONE packet. This is also the shape of an unsolicited
/// paste event (list=true, pw set to the one-time password).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadSuccess<'a> {
    pub primary: bool,
    pub id: &'a str,

    /// One-time password echoed in every packet. Only used for
    /// terminal-initiated paste events.
    pub pw: Option<&'a str>,

    /// True when the targets ('.') listing was requested.
    pub list: bool,

    /// The MIME types available on the clipboard, reported by the
    /// targets listing. Kitty reports these space-separated in one
    /// packet with a trailing newline when non-empty.
    pub available: &'a [&'a str],

    /// The representations to serve, in request order. Each entry's
    /// data is chunked into DATA packets under its own MIME type. An
    /// entry with empty data produces no packets, which is how the
    /// protocol communicates an unavailable type.
    pub contents: &'a [Content<'a>],

    pub terminator: Terminator,
}

impl Default for ReadSuccess<'_> {
    fn default() -> Self {
        Self {
            primary: false,
            id: "",
            pw: None,
            list: false,
            available: &[],
            contents: &[],
            terminator: Terminator::St,
        }
    }
}

impl ReadSuccess<'_> {
    pub fn encode(&self, out: &mut Vec<u8>) {
        // Initial read response
        Response {
            op: Operation::Read,
            status: Status::Ok,
            primary: self.primary,
            id: self.id,
            pw: self.pw,
            terminator: self.terminator,
            ..Response::new(Operation::Read, Status::Ok)
        }
        .encode(out);

        // Listing of mimes if requested
        if self.list {
            self.encode_listing(out);
        }

        // Encoding of each mime-type + content
        for content in self.contents {
            let mut i = 0;
            while i < content.data.len() {
                let n = (content.data.len() - i).min(READ_CHUNK_SIZE);
                Response {
                    op: Operation::Read,
                    status: Status::Data,
                    id: self.id,
                    mime: Some(content.mime),
                    pw: self.pw,
                    payload: &content.data[i..i + n],
                    terminator: self.terminator,
                    ..Response::new(Operation::Read, Status::Data)
                }
                .encode(out);
                i += n;
            }
        }

        // Trailing done.
        Response {
            op: Operation::Read,
            status: Status::Done,
            id: self.id,
            pw: self.pw,
            terminator: self.terminator,
            ..Response::new(Operation::Read, Status::Done)
        }
        .encode(out);
    }

    /// Encode the targets ('.') listing packet. The listing gets a
    /// trailing newline when non-empty.
    fn encode_listing(&self, out: &mut Vec<u8>) {
        let listing = Response {
            mime: Some(TARGETS_MIME),
            id: self.id,
            pw: self.pw,
            terminator: self.terminator,
            ..Response::new(Operation::Read, Status::Data)
        };
        listing.encode_metadata(out);
        if !self.available.is_empty() {
            out.push(b';');

            // Join the types into one chunk before encoding. The
            // listing is a DATA packet, so it shares the pre-encoding
            // chunk size bound of any other data packet; types that
            // don't fit are dropped (a listing that large doesn't
            // happen in practice).
            let mut raw = Vec::with_capacity(READ_CHUNK_SIZE);
            for (i, mime) in self.available.iter().enumerate() {
                let sep = usize::from(i > 0);
                if raw.len() + sep + mime.len() + b"\n".len() > READ_CHUNK_SIZE {
                    break;
                }
                if i > 0 {
                    raw.push(b' ');
                }
                raw.extend_from_slice(mime.as_bytes());
            }
            raw.push(b'\n');
            base64::encode_into(&raw, out);
        }
        out.extend_from_slice(self.terminator.as_bytes());
    }
}

/// An unsolicited Kitty paste event (mode 5522): a read response that
/// lists the clipboard's available MIME types and carries the one-time
/// password the program uses for its follow-up read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PasteEvent<'a> {
    /// True if the paste came from the primary selection, reported as
    /// `loc=primary` on the OK packet.
    pub primary: bool,

    /// The one-time password, echoed in every packet.
    pub pw: &'a str,

    /// The MIME types available on the clipboard.
    pub available: &'a [&'a str],

    pub terminator: Terminator,
}

impl PasteEvent<'_> {
    pub fn encode(&self, out: &mut Vec<u8>) {
        ReadSuccess {
            primary: self.primary,
            pw: Some(self.pw),
            list: true,
            available: self.available,
            terminator: self.terminator,
            ..ReadSuccess::default()
        }
        .encode(out);
    }
}

/// The wire name of an operation.
const fn operation_name(op: Operation) -> &'static str {
    match op {
        Operation::Read => "read",
        Operation::Walias => "walias",
        Operation::Wdata => "wdata",
        Operation::Write => "write",
    }
}

/// The wire name of a status.
const fn status_name(status: Status) -> &'static str {
    match status {
        Status::Data => "DATA",
        Status::Done => "DONE",
        Status::Ebusy => "EBUSY",
        Status::Efbig => "EFBIG",
        Status::Einval => "EINVAL",
        Status::Eio => "EIO",
        Status::Enosys => "ENOSYS",
        Status::Eperm => "EPERM",
        Status::Ok => "OK",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_response(response: Response<'_>) -> Vec<u8> {
        let mut out = Vec::new();
        response.encode(&mut out);
        out
    }

    #[test]
    fn response_basic_status_packet() {
        assert_eq!(
            b"\x1b]5522;type=write:status=DONE\x1b\\".as_slice(),
            encode_response(Response::new(Operation::Write, Status::Done))
        );
    }

    #[test]
    fn response_id_echo_and_terminator() {
        assert_eq!(
            b"\x1b]5522;type=write:status=EPERM:id=42\x07".as_slice(),
            encode_response(Response {
                id: "42",
                terminator: Terminator::Bel,
                ..Response::new(Operation::Write, Status::Eperm)
            })
        );
    }

    #[test]
    fn response_key_order_type_status_loc_id_mime_pw_and_payload() {
        assert_eq!(
            b"\x1b]5522;type=read:status=DATA:loc=primary:id=x\
              :mime=dGV4dC9wbGFpbg==:pw=b3Rw;R2hvc3R0eQ==\x1b\\"
                .as_slice(),
            encode_response(Response {
                primary: true,
                id: "x",
                mime: Some("text/plain"),
                pw: Some("otp"),
                payload: b"Ghostty",
                ..Response::new(Operation::Read, Status::Data)
            })
        );
    }

    #[test]
    fn read_success_empty_request_is_ok_then_done() {
        let mut out = Vec::new();
        ReadSuccess {
            id: "7",
            ..ReadSuccess::default()
        }
        .encode(&mut out);
        assert_eq!(
            b"\x1b]5522;type=read:status=OK:id=7\x1b\\\
              \x1b]5522;type=read:status=DONE:id=7\x1b\\"
                .as_slice(),
            out
        );
    }

    #[test]
    fn read_success_targets_listing_with_text() {
        let mut out = Vec::new();
        ReadSuccess {
            list: true,
            available: &["text/plain"],
            ..ReadSuccess::default()
        }
        .encode(&mut out);
        // "." => "Lg==", "text/plain\n" => "dGV4dC9wbGFpbgo="
        assert_eq!(
            b"\x1b]5522;type=read:status=OK\x1b\\\
              \x1b]5522;type=read:status=DATA:mime=Lg==;dGV4dC9wbGFpbgo=\x1b\\\
              \x1b]5522;type=read:status=DONE\x1b\\"
                .as_slice(),
            out
        );
    }

    #[test]
    fn read_success_targets_listing_joins_multiple_types() {
        let mut out = Vec::new();
        ReadSuccess {
            list: true,
            available: &["text/plain", "image/png"],
            ..ReadSuccess::default()
        }
        .encode(&mut out);
        // Payload is base64 of "text/plain image/png\n".
        assert_eq!(
            b"\x1b]5522;type=read:status=OK\x1b\\\
              \x1b]5522;type=read:status=DATA:mime=Lg==;dGV4dC9wbGFpbiBpbWFnZS9wbmcK\x1b\\\
              \x1b]5522;type=read:status=DONE\x1b\\"
                .as_slice(),
            out
        );
    }

    #[test]
    fn read_success_empty_targets_listing_packet_still_sent() {
        let mut out = Vec::new();
        ReadSuccess {
            list: true,
            ..ReadSuccess::default()
        }
        .encode(&mut out);
        assert_eq!(
            b"\x1b]5522;type=read:status=OK\x1b\\\
              \x1b]5522;type=read:status=DATA:mime=Lg==\x1b\\\
              \x1b]5522;type=read:status=DONE\x1b\\"
                .as_slice(),
            out
        );
    }

    #[test]
    fn read_success_data_chunks_under_requested_mime() {
        let mut out = Vec::new();
        ReadSuccess {
            contents: &[Content {
                mime: "text/plain",
                data: b"Ghostty",
            }],
            ..ReadSuccess::default()
        }
        .encode(&mut out);
        assert_eq!(
            b"\x1b]5522;type=read:status=OK\x1b\\\
              \x1b]5522;type=read:status=DATA:mime=dGV4dC9wbGFpbg==;R2hvc3R0eQ==\x1b\\\
              \x1b]5522;type=read:status=DONE\x1b\\"
                .as_slice(),
            out
        );
    }

    #[test]
    fn read_success_each_representation_carries_its_own_data() {
        let mut out = Vec::new();
        ReadSuccess {
            contents: &[
                Content {
                    mime: "text/plain",
                    data: b"hello",
                },
                Content {
                    mime: "image/png",
                    data: b"\x89\x50\x4e\x47\x0d\x0a\x1a\x0a",
                },
            ],
            ..ReadSuccess::default()
        }
        .encode(&mut out);
        assert_eq!(
            b"\x1b]5522;type=read:status=OK\x1b\\\
              \x1b]5522;type=read:status=DATA:mime=dGV4dC9wbGFpbg==;aGVsbG8=\x1b\\\
              \x1b]5522;type=read:status=DATA:mime=aW1hZ2UvcG5n;iVBORw0KGgo=\x1b\\\
              \x1b]5522;type=read:status=DONE\x1b\\"
                .as_slice(),
            out
        );
    }

    #[test]
    fn read_success_chunking_at_read_chunk_size() {
        let data = vec![b'z'; READ_CHUNK_SIZE + 1];
        let mut out = Vec::new();
        ReadSuccess {
            contents: &[Content {
                mime: "text/plain",
                data: &data,
            }],
            ..ReadSuccess::default()
        }
        .encode(&mut out);

        // OK + 2 DATA packets + DONE = 4 packets.
        let count = out
            .windows(b"\x1b]5522;".len())
            .filter(|window| *window == b"\x1b]5522;")
            .count();
        assert_eq!(4, count);

        // The first chunk is exactly READ_CHUNK_SIZE bytes, base64 encoded
        // with padding.
        let mut first = Vec::new();
        base64::encode_into(&data[..READ_CHUNK_SIZE], &mut first);
        assert!(
            out.windows(first.len())
                .any(|window| window == first.as_slice())
        );
    }

    #[test]
    fn read_success_no_data_packets_for_empty_clipboard() {
        let mut out = Vec::new();
        ReadSuccess {
            contents: &[Content {
                mime: "text/plain",
                data: b"",
            }],
            ..ReadSuccess::default()
        }
        .encode(&mut out);
        assert_eq!(
            b"\x1b]5522;type=read:status=OK\x1b\\\
              \x1b]5522;type=read:status=DONE\x1b\\"
                .as_slice(),
            out
        );
    }

    #[test]
    fn read_success_paste_event_carries_pw_in_every_packet() {
        let mut out = Vec::new();
        ReadSuccess {
            list: true,
            pw: Some("otp"),
            available: &["text/plain"],
            ..ReadSuccess::default()
        }
        .encode(&mut out);
        assert_eq!(
            b"\x1b]5522;type=read:status=OK:pw=b3Rw\x1b\\\
              \x1b]5522;type=read:status=DATA:mime=Lg==:pw=b3Rw;dGV4dC9wbGFpbgo=\x1b\\\
              \x1b]5522;type=read:status=DONE:pw=b3Rw\x1b\\"
                .as_slice(),
            out
        );
    }

    #[test]
    fn paste_event_pw_in_every_packet_listing_of_every_type() {
        let mut out = Vec::new();
        PasteEvent {
            primary: false,
            pw: "otp",
            available: &["text/plain", "image/png"],
            terminator: Terminator::St,
        }
        .encode(&mut out);
        // Payload is base64 of "text/plain image/png\n".
        assert_eq!(
            b"\x1b]5522;type=read:status=OK:pw=b3Rw\x1b\\\
              \x1b]5522;type=read:status=DATA:mime=Lg==:pw=b3Rw;dGV4dC9wbGFpbiBpbWFnZS9wbmcK\x1b\\\
              \x1b]5522;type=read:status=DONE:pw=b3Rw\x1b\\"
                .as_slice(),
            out
        );
    }

    #[test]
    fn paste_event_primary_is_reported_only_on_the_ok_packet() {
        let mut out = Vec::new();
        PasteEvent {
            primary: true,
            pw: "otp",
            available: &["text/plain"],
            terminator: Terminator::Bel,
        }
        .encode(&mut out);
        assert_eq!(
            b"\x1b]5522;type=read:status=OK:loc=primary:pw=b3Rw\x07\
              \x1b]5522;type=read:status=DATA:mime=Lg==:pw=b3Rw;dGV4dC9wbGFpbgo=\x07\
              \x1b]5522;type=read:status=DONE:pw=b3Rw\x07"
                .as_slice(),
            out
        );
    }

    #[test]
    fn paste_event_empty_listing_packet_is_still_sent() {
        let mut out = Vec::new();
        PasteEvent {
            primary: false,
            pw: "otp",
            available: &[],
            terminator: Terminator::St,
        }
        .encode(&mut out);
        assert_eq!(
            b"\x1b]5522;type=read:status=OK:pw=b3Rw\x1b\\\
              \x1b]5522;type=read:status=DATA:mime=Lg==:pw=b3Rw\x1b\\\
              \x1b]5522;type=read:status=DONE:pw=b3Rw\x1b\\"
                .as_slice(),
            out
        );
    }
}
