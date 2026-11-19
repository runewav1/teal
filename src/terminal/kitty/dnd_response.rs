//! Kitty drag and drop protocol (OSC 72) response encoding.
//!
//! This is a port of `src/terminal/kitty/dnd_response.zig`.
//!
//! # Divergence from Ghostty
//!
//! - Messages are encoded into a `Vec<u8>` instead of `std.Io.Writer`.
//!   Writing to a `Vec` cannot fail, so every encoder returns `()`.
//! - [`RequestKeys`] names the protocol's `Y` key `y_upper`, because Rust
//!   field names must be snake_case.
//! - [`Errno`] variant names use Rust casing; the wire names are unchanged.
//! - The standard base64 encoder is shared with the clipboard port, from
//!   [`super::clipboard_command::base64`].

use std::io::Write;

use crate::terminal::osc::Terminator;

use super::clipboard_command::base64;

/// The maximum raw bytes per base64-encoded chunk, chosen by kitty so a
/// chunk is exactly 4096 base64 characters (the protocol's chunk limit).
pub const MAX_CHUNK_RAW: usize = 3072;

/// The maximum bytes per plain-text (non-base64) chunk.
pub const MAX_CHUNK_PLAIN: usize = 4096;

/// Error names used in protocol error payloads. The wire encoding is
/// the tag name itself. This matches kitty's `get_errno_name` vocabulary,
/// which extends the spec's list with EISDIR, ENOSPC, and OK.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Errno {
    Ok,
    Eperm,
    Enoent,
    Eio,
    Einval,
    Emfile,
    Enomem,
    Efbig,
    Eisdir,
    Enospc,
    Eunknown,
}

impl Errno {
    /// The wire name of the error.
    pub const fn as_str(self) -> &'static str {
        match self {
            Errno::Ok => "OK",
            Errno::Eperm => "EPERM",
            Errno::Enoent => "ENOENT",
            Errno::Eio => "EIO",
            Errno::Einval => "EINVAL",
            Errno::Emfile => "EMFILE",
            Errno::Enomem => "ENOMEM",
            Errno::Efbig => "EFBIG",
            Errno::Eisdir => "EISDIR",
            Errno::Enospc => "ENOSPC",
            Errno::Eunknown => "EUNKNOWN",
        }
    }
}

/// The payload encoding for a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Encoding {
    /// Payload bytes are sent as-is (MIME lists, error strings).
    Plain,

    /// Payload bytes are base64-encoded (all binary data).
    Base64,
}

/// Which error response header to use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    /// `t=R`, for drop data request errors.
    Drop,

    /// `t=E`, for drag offer errors.
    Drag,
}

/// The `x`/`y`/`Y` keys of the data request currently being answered,
/// echoed in responses and errors so the client can match them up. Only
/// non-zero keys are written, matching kitty's `drop_append_request_keys`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RequestKeys {
    pub x: i32,
    pub y: i32,

    /// The protocol's `Y` key.
    pub y_upper: i32,
}

impl RequestKeys {
    /// Append the non-zero keys, each prefixed with `:`.
    pub fn append_to(&self, out: &mut Vec<u8>) {
        if self.x != 0 {
            write!(out, ":x={}", self.x).unwrap();
        }
        if self.y != 0 {
            write!(out, ":y={}", self.y).unwrap();
        }
        if self.y_upper != 0 {
            write!(out, ":Y={}", self.y_upper).unwrap();
        }
    }
}

/// Encode a complete protocol message: one bare OSC when `data` is
/// empty, otherwise one complete OSC per chunk of `data`, each
/// repeating the header. The final chunk carries `m=0`, earlier
/// chunks `m=1`.
///
/// `header` is the metadata without the OSC introducer, e.g. "t=q" or
/// "t=m:x=5:y=3". The client ID is appended as `:i=N` when non-zero.
pub fn encode(
    out: &mut Vec<u8>,
    header: &[u8],
    client_id: u32,
    data: &[u8],
    encoding: Encoding,
    terminator: Terminator,
) {
    if data.is_empty() {
        out.extend_from_slice(b"\x1b]72;");
        out.extend_from_slice(header);
        if client_id != 0 {
            write!(out, ":i={client_id}").unwrap();
        }
        out.extend_from_slice(terminator.as_bytes());
        return;
    }

    let limit = match encoding {
        Encoding::Base64 => MAX_CHUNK_RAW,
        Encoding::Plain => MAX_CHUNK_PLAIN,
    };

    let mut offset: usize = 0;
    while offset < data.len() {
        let chunk_len = (data.len() - offset).min(limit);
        let chunk = &data[offset..offset + chunk_len];
        offset += chunk_len;
        let last = if offset >= data.len() { b'0' } else { b'1' };

        out.extend_from_slice(b"\x1b]72;");
        out.extend_from_slice(header);
        if client_id != 0 {
            write!(out, ":i={client_id}").unwrap();
        }
        out.extend_from_slice(b":m=");
        out.push(last);
        out.push(b';');
        match encoding {
            Encoding::Plain => out.extend_from_slice(chunk),
            Encoding::Base64 => base64::encode_into(chunk, out),
        }
        out.extend_from_slice(terminator.as_bytes());
    }
}

/// Encode an error response. `kind` selects the header: `t=R` for drop
/// data request errors, `t=E` for drag offer errors. The payload is
/// "NAME" or "NAME:description", sent plain (not base64).
pub fn encode_error(
    out: &mut Vec<u8>,
    kind: ErrorKind,
    keys: RequestKeys,
    client_id: u32,
    errno: Errno,
    desc: &[u8],
    terminator: Terminator,
) {
    let mut header = Vec::new();
    header.extend_from_slice(b"t=");
    header.push(match kind {
        ErrorKind::Drop => b'R',
        ErrorKind::Drag => b'E',
    });
    keys.append_to(&mut header);

    let mut payload = Vec::new();
    payload.extend_from_slice(errno.as_str().as_bytes());
    if !desc.is_empty() {
        payload.push(b':');
        payload.extend_from_slice(desc);
    }

    encode(
        out,
        &header,
        client_id,
        &payload,
        Encoding::Plain,
        terminator,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_bare_message() {
        let mut out = Vec::new();
        encode(&mut out, b"t=q", 0, b"", Encoding::Plain, Terminator::St);
        assert_eq!(b"\x1b]72;t=q\x1b\\".as_slice(), out.as_slice());
    }

    #[test]
    fn encode_bare_message_with_client_id() {
        let mut out = Vec::new();
        encode(&mut out, b"t=q", 7, b"", Encoding::Plain, Terminator::St);
        assert_eq!(b"\x1b]72;t=q:i=7\x1b\\".as_slice(), out.as_slice());
    }

    #[test]
    fn encode_plain_payload_single_chunk() {
        let mut out = Vec::new();
        encode(
            &mut out,
            b"t=m:x=1:y=2",
            0,
            b"text/plain ",
            Encoding::Plain,
            Terminator::St,
        );
        assert_eq!(
            b"\x1b]72;t=m:x=1:y=2:m=0;text/plain \x1b\\".as_slice(),
            out.as_slice()
        );
    }

    #[test]
    fn encode_base64_payload_chunking() {
        // Exactly one byte more than a chunk to force two chunks.
        let data = vec![b'A'; MAX_CHUNK_RAW + 1];
        let mut out = Vec::new();
        encode(
            &mut out,
            b"t=r:x=1",
            3,
            &data,
            Encoding::Base64,
            Terminator::St,
        );

        // First chunk: full header, m=1, 4096 base64 chars.
        let prefix = b"\x1b]72;t=r:x=1:i=3:m=1;";
        assert!(out.starts_with(prefix));
        let first_end = out
            .windows(2)
            .position(|pair| pair == b"\x1b\\".as_slice())
            .unwrap();
        assert_eq!(prefix.len() + 4096, first_end);

        // Second chunk: m=0 with the single remaining byte.
        let rest = &out[first_end + 2..];
        assert!(rest.starts_with(b"\x1b]72;t=r:x=1:i=3:m=0;"));

        // Decodes back to the original data.
        let mut decoded = Vec::new();
        let mut osc_start = 0;
        for (i, pair) in out.windows(2).enumerate() {
            if pair != b"\x1b\\".as_slice() {
                continue;
            }
            let osc = &out[osc_start..i];
            osc_start = i + 2;
            if osc.is_empty() {
                continue;
            }
            let payload_start = osc.iter().position(|&b| b == b';').unwrap();
            let payload = &osc[payload_start + 1..];
            let payload = &payload[payload.iter().position(|&b| b == b';').unwrap() + 1..];
            decoded.extend_from_slice(&base64::decode_strict(payload).unwrap());
        }
        assert_eq!(data.as_slice(), decoded.as_slice());
    }

    #[test]
    fn encode_error_with_and_without_description() {
        let mut out = Vec::new();
        encode_error(
            &mut out,
            ErrorKind::Drop,
            RequestKeys {
                x: 2,
                ..RequestKeys::default()
            },
            0,
            Errno::Enoent,
            b"drop data request index out of bounds",
            Terminator::St,
        );
        assert_eq!(
            b"\x1b]72;t=R:x=2:m=0;ENOENT:drop data request index out of bounds\x1b\\".as_slice(),
            out.as_slice()
        );

        out.clear();
        encode_error(
            &mut out,
            ErrorKind::Drag,
            RequestKeys::default(),
            5,
            Errno::Eperm,
            b"",
            Terminator::St,
        );
        assert_eq!(
            b"\x1b]72;t=E:i=5:m=0;EPERM\x1b\\".as_slice(),
            out.as_slice()
        );
    }

    #[test]
    fn request_keys_only_non_zero_keys_written() {
        let mut out = Vec::new();
        RequestKeys::default().append_to(&mut out);
        assert_eq!(b"".as_slice(), out.as_slice());

        out.clear();
        RequestKeys {
            x: 1,
            y: 2,
            y_upper: 3,
        }
        .append_to(&mut out);
        assert_eq!(b":x=1:y=2:Y=3".as_slice(), out.as_slice());

        out.clear();
        RequestKeys {
            y_upper: 4,
            ..RequestKeys::default()
        }
        .append_to(&mut out);
        assert_eq!(b":Y=4".as_slice(), out.as_slice());
    }
}
