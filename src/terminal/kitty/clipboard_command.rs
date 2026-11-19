//! Kitty clipboard protocol (OSC 5522) request decoding.
//!
//! OSC 5522 format: `<OSC>5522;metadata;payload<ST>`
//!
//! Per the spec: "metadata is a colon separated list of key-value
//! pairs and payload is base64 encoded data."
//!
//! This contains the logic for parsing this.
//!
//! This is a port of `src/terminal/kitty/clipboard_command.zig`.
//!
//! # Divergence from Ghostty
//!
//! - [`Metadata`] and [`Payload`] own their decoded bytes. Zig takes an arena
//!   allocator scoped to the packet and returns borrowed slices; allocation
//!   failure aborts in this port.
//! - The scalar base64 helpers live in [`base64`] because `src/simd/base64.zig`
//!   is not part of this port. They implement the same strict RFC 4648
//!   decoding (required padding, no whitespace, padding only as a terminal
//!   suffix) and the same streaming decoder, including the reset-at-terminal-
//!   padding behavior.
//! - [`Payload`] stores only the decoded data; the Zig `buf`/`data` split
//!   exists to free the allocation and is not needed for an owning `Vec`.
//! - `mimeIterator` becomes [`Payload::mime_iterator`], which yields
//!   whitespace-separated byte slices like `std.mem.tokenizeAny`.

use crate::terminal::clipboard::Location;
use crate::terminal::osc::parsers::kitty_clipboard_protocol::Operation;

/// Maximum id length, nothing specified but this is the limit used
/// in Kitty's source so we'll match it.
pub const MAX_ID_LEN: usize = 512;

/// Maximum decoded password length. Kitty has no limit. Passwords are
/// UUID-sized in practice so anything longer simply never matches a
/// stored grant anyway.
pub const MAX_PW_LEN: usize = 128;

/// Maximum decoded MIME type length. Kitty has no limit but real MIME
/// types are tiny; anything longer drops the packet.
pub const MAX_MIME_LEN: usize = 256;

/// Maximum decoded name length. Kitty has no limit but names are shown
/// in permission prompts so anything longer drops the packet.
pub const MAX_NAME_LEN: usize = 256;

/// The error parsing metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetadataError {
    /// A decoded textual value was not valid UTF-8 or exceeded a local
    /// safety limit. Callers use the raw operation to decide whether that
    /// invalid value aborts an in-flight write transaction.
    InvalidValue,
}

/// The error decoding a payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PayloadError {
    /// The payload is not strictly padded standard base64.
    Invalid,
}

/// The decoded, validated metadata of one OSC 5522 sequence.
///
/// All values are owned and sized to their contents. Unlike Ghostty there is
/// no allocator lifetime: the value releases its memory on drop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Metadata {
    pub op: Operation,

    /// The clipboard this operation targets. Per the spec: "To read
    /// from the primary selection instead of the clipboard, add the
    /// key `loc=primary` to the metadata section." Any other value
    /// means the clipboard, so only standard and primary are possible
    /// here.
    pub loc: Location,

    /// Sanitized id: invalid characters stripped, truncated to
    /// [`MAX_ID_LEN`]. Empty means no id.
    pub id: String,

    /// Decoded mime metadata value. Empty means absent; kitty treats an
    /// empty mime the same as a missing one everywhere it matters (a
    /// wdata packet with either commits the transaction).
    pub mime: String,

    /// Decoded password. Empty means absent. Per the spec:
    /// "Specifying a password without a human friendly name is
    /// equivalent to not specifying a password and the terminal must
    /// treat the request as though it had no password."
    pub pw: String,

    /// Decoded human friendly name of the requesting program, shown in
    /// permission prompts. Empty means absent. Its presence opts into
    /// password grants.
    pub name: String,
}

impl Metadata {
    /// Parse the metadata field. The raw value is expected to be exactly
    /// the metadata (prefix and payload and separators stripped out).
    ///
    /// `Ok(None)` means the packet should be silently dropped.
    /// [`MetadataError::InvalidValue`] means a decoded textual value was not
    /// valid UTF-8 or exceeded a local safety limit.
    pub fn parse(raw: &[u8]) -> Result<Option<Metadata>, MetadataError> {
        let Some(fields) = Raw::parse(raw) else {
            return Ok(None);
        };
        let Some(op) = fields.op.and_then(parse_operation) else {
            return Ok(None);
        };

        let loc = if fields.loc == b"primary" {
            Location::Primary
        } else {
            Location::Standard
        };
        let id = sanitize_id(fields.id);

        let mime = match decode_value(fields.mime, MAX_MIME_LEN) {
            Ok(value) => value,
            Err(
                DecodeValueError::Overflow
                | DecodeValueError::InvalidBase64
                | DecodeValueError::InvalidUtf8,
            ) => {
                return Err(MetadataError::InvalidValue);
            }
        };
        let pw = match decode_value(fields.pw, MAX_PW_LEN) {
            Ok(value) => value,
            Err(DecodeValueError::InvalidBase64 | DecodeValueError::InvalidUtf8) => {
                return Err(MetadataError::InvalidValue);
            }
            // An over-long password behaves as if none was given: it can
            // never match a stored grant.
            Err(DecodeValueError::Overflow) => String::new(),
        };
        let name = match decode_value(fields.name, MAX_NAME_LEN) {
            Ok(value) => value,
            Err(
                DecodeValueError::Overflow
                | DecodeValueError::InvalidBase64
                | DecodeValueError::InvalidUtf8,
            ) => {
                return Err(MetadataError::InvalidValue);
            }
        };

        Ok(Some(Metadata {
            op,
            loc,
            id,
            mime,
            pw,
            name,
        }))
    }

    /// Return the last recognized operation from syntactically valid raw
    /// metadata. This intentionally does not decode any values, so callers
    /// can still classify an InvalidValue parse error.
    pub fn operation(raw: &[u8]) -> Option<Operation> {
        Raw::parse(raw)?.op.and_then(parse_operation)
    }
}

/// Parse an operation name.
fn parse_operation(value: &[u8]) -> Option<Operation> {
    match value {
        b"read" => Some(Operation::Read),
        b"walias" => Some(Operation::Walias),
        b"wdata" => Some(Operation::Wdata),
        b"write" => Some(Operation::Write),
        _ => None,
    }
}

struct Raw<'a> {
    op: Option<&'a [u8]>,
    loc: &'a [u8],
    id: &'a [u8],
    mime: &'a [u8],
    pw: &'a [u8],
    name: &'a [u8],
}

impl<'a> Raw<'a> {
    fn parse(raw: &'a [u8]) -> Option<Self> {
        let mut result = Raw {
            op: None,
            loc: b"",
            id: b"",
            mime: b"",
            pw: b"",
            name: b"",
        };

        // This visits every record even though an empty raw string
        // yields one empty record. Validating the complete structure
        // before decoding also ensures the last duplicate value wins.
        for record in raw.split(|&b| b == b':') {
            let eql_idx = record.iter().position(|&b| b == b'=')?;
            let key = &record[..eql_idx];
            let value = &record[eql_idx + 1..];

            match key {
                b"type" => result.op = Some(value),
                b"loc" => result.loc = value,
                b"id" => result.id = value,
                b"mime" => result.mime = value,
                b"pw" => result.pw = value,
                b"name" => result.name = value,
                // Unknown keys are ignored.
                _ => {}
            }
        }

        Some(result)
    }
}

/// Sanitize the ID according to the spec:
///
/// Valid ids must include only characters from the set: [a-zA-Z0-9-_+.].
/// Any other characters must be stripped out from the id by the terminal
/// emulator before retransmitting it.
fn sanitize_id(value: &[u8]) -> String {
    let mut id = String::with_capacity(value.len().min(MAX_ID_LEN));
    for &c in value {
        if !matches!(c, b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'+' | b'.') {
            continue;
        }
        if id.len() >= MAX_ID_LEN {
            break;
        }
        id.push(c as char);
    }
    id
}

enum DecodeValueError {
    Overflow,
    InvalidBase64,
    InvalidUtf8,
}

/// Base64-decode a metadata value. Per the spec these values "are
/// UTF-8 strings that are base64 encoded", so the decoded result
/// must be valid UTF-8, and the encoding is strict RFC 4648 with
/// required padding per the spec's "Encoding of payloads" section.
fn decode_value(value: &[u8], max_len: usize) -> Result<String, DecodeValueError> {
    // Avoid hostile large payloads.
    if value.len() > encoded_size(max_len) {
        return Err(DecodeValueError::Overflow);
    }

    let decoded = base64::decode_strict(value).map_err(|_| DecodeValueError::InvalidBase64)?;

    // Must be valid UTF-8
    let text = String::from_utf8(decoded).map_err(|_| DecodeValueError::InvalidUtf8)?;
    if text.len() > max_len {
        return Err(DecodeValueError::Overflow);
    }
    Ok(text)
}

/// The encoded size of `len` raw bytes, matching `std.base64.standard.Encoder.calcSize`.
fn encoded_size(len: usize) -> usize {
    len.div_ceil(3) * 4
}

/// A decoded base64 payload of one OSC 5522 sequence, e.g. the MIME
/// type list of a read request or the alias list of a walias packet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Payload {
    data: Vec<u8>,
}

impl Payload {
    /// Decode a base64 payload into freshly allocated memory. The
    /// encoding is strict RFC 4648 with required padding per the
    /// spec's "Encoding of payloads" section; how an invalid payload
    /// is reported (or not) depends on the packet type.
    pub fn new(payload: &[u8]) -> Result<Self, PayloadError> {
        let data = base64::decode_strict(payload).map_err(|_| PayloadError::Invalid)?;
        Ok(Self { data })
    }

    /// The decoded bytes.
    pub fn data(&self) -> &[u8] {
        &self.data
    }

    /// Whether the decoded data is valid UTF-8.
    pub fn is_valid_utf8(&self) -> bool {
        std::str::from_utf8(&self.data).is_ok()
    }

    /// Iterate the whitespace-separated MIME types of the payload.
    /// Matches Python str.split() used by kitty.
    pub fn mime_iterator(&self) -> impl Iterator<Item = &[u8]> {
        // `std.ascii.whitespace` includes vertical tab, unlike Rust's
        // `is_ascii_whitespace`, so use the explicit set.
        const ASCII_WHITESPACE: &[u8] = b" \t\n\r\x0b\x0c";
        self.data
            .split(|b| ASCII_WHITESPACE.contains(b))
            .filter(|token| !token.is_empty())
    }
}

/// Whether a read request with this many data MIME types (the targets
/// type '.' excluded) is exempt from the user permission prompt.
pub fn read_prompt_exempt(data_mimes: usize) -> bool {
    data_mimes == 0
}

/// Scalar base64 helpers replacing `src/simd/base64.zig`.
///
/// Only the strict, padding-required decoding used by the Kitty clipboard
/// protocol is ported, plus the streaming decoder for `wdata` chunks and the
/// standard encoder used by responses.
pub(crate) mod base64 {
    /// A strict base64 decoding error.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) struct Base64Error;

    /// Decode strict RFC 4648 standard-alphabet base64: characters outside
    /// the alphabet (including whitespace) and misplaced padding are errors
    /// rather than being skipped, and the input must be padded to a multiple
    /// of four bytes (RFC 4648 section 3.2).
    pub(crate) fn decode_strict(input: &[u8]) -> Result<Vec<u8>, Base64Error> {
        // Padding can only be a suffix of at most two bytes; any '='
        // elsewhere is rejected by the decoding pass below.
        let mut pad = 0;
        if input.last() == Some(&b'=') {
            pad += 1;
        }
        if input.len() > 1 && input[input.len() - 2] == b'=' {
            pad += 1;
        }

        if !input.len().is_multiple_of(4) {
            return Err(Base64Error);
        }

        // The decoder proper strips terminal padding and rejects any
        // remaining '=' as a non-alphabet character.
        let decoded = decode_unpadded(strip_padding(input))?;

        // Whitespace (and any other non-alphabet byte) being skipped would
        // make the decoded length fall short of what the input length
        // implies; comparing the two rejects it without a second pass.
        let expected = match input.len() % 4 {
            0 => input.len() / 4 * 3 - pad,
            2 => input.len() / 4 * 3 + 1,
            3 => input.len() / 4 * 3 + 2,
            // Rejected above.
            _ => return Err(Base64Error),
        };
        if decoded.len() != expected {
            return Err(Base64Error);
        }
        Ok(decoded)
    }

    /// Trim all terminal padding bytes. `decode_strict` separately bounds
    /// how much padding is legal.
    fn strip_padding(input: &[u8]) -> &[u8] {
        let mut end = input.len();
        while end > 0 && input[end - 1] == b'=' {
            end -= 1;
        }
        &input[..end]
    }

    /// Decode unpadded standard base64. Trailing bits of a partial group are
    /// ignored, matching the scalar decoder Ghostty uses.
    fn decode_unpadded(input: &[u8]) -> Result<Vec<u8>, Base64Error> {
        if input.len() % 4 == 1 {
            return Err(Base64Error);
        }

        let mut output = Vec::with_capacity(input.len() / 4 * 3 + 2);
        let mut acc: u32 = 0;
        let mut acc_len: u32 = 0;
        for &c in input {
            let value = value(c).ok_or(Base64Error)? as u32;
            acc = ((acc << 6) | value) & 0xFFF;
            acc_len += 6;
            if acc_len >= 8 {
                acc_len -= 8;
                output.push((acc >> acc_len) as u8);
                acc &= (1u32 << acc_len) - 1;
            }
        }
        Ok(output)
    }

    /// Decode one complete four character group, the only place padding is
    /// legal. Returns the decoded bytes and whether the group was padded.
    fn decode_group(group: &[u8; 4]) -> Result<(Vec<u8>, bool), Base64Error> {
        let padded = group[3] == b'=';
        Ok((decode_strict(group)?, padded))
    }

    /// Whether `c` is valid at the given position of a partial group still
    /// waiting for its remaining characters: the first two positions must be
    /// alphabet characters and only the last two may open the padding suffix.
    fn valid_partial_char(pos: usize, c: u8) -> bool {
        value(c).is_some() || (pos >= 2 && c == b'=')
    }

    /// A streaming strict base64 decoder for one logical payload split
    /// across multiple chunks at arbitrary byte boundaries (e.g. the Kitty
    /// clipboard protocol's wdata packets): the concatenation of the fed
    /// chunks must be valid RFC 4648 standard-alphabet base64.
    ///
    /// Padding is terminal within a feed: a padded group followed by more
    /// data in the same feed is an error. A feed that ends exactly at
    /// terminal padding resets the decoder so the next feed starts a fresh
    /// stream, exactly like the kitty reference implementation.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
    pub(crate) struct Streaming {
        /// Partial group carried between feeds; a group only decodes once
        /// all four of its characters have arrived.
        carry: [u8; 4],
        carry_len: usize,
    }

    impl Streaming {
        /// Decode the complete groups of `input` (with any carried bytes
        /// prepended) and carry the remainder for the next feed.
        pub(crate) fn feed(&mut self, input: &[u8]) -> Result<Vec<u8>, Base64Error> {
            if input.is_empty() {
                return Ok(Vec::new());
            }

            let mut output = Vec::new();
            let mut rem = input;

            // Complete a carried partial group first.
            if self.carry_len > 0 {
                let take = (4 - self.carry_len).min(rem.len());
                for (pos, &c) in rem[..take].iter().enumerate() {
                    if !valid_partial_char(self.carry_len + pos, c) {
                        return Err(Base64Error);
                    }
                }
                self.carry[self.carry_len..self.carry_len + take].copy_from_slice(&rem[..take]);
                self.carry_len += take;
                rem = &rem[take..];
                if self.carry_len < 4 {
                    return Ok(output);
                }
                self.carry_len = 0;
                let (decoded, padded) = decode_group(&self.carry)?;
                output.extend_from_slice(&decoded);
                if padded {
                    if !rem.is_empty() {
                        return Err(Base64Error);
                    }
                    return Ok(output);
                }
            }

            // Bulk-decode all complete groups with the strict single-shot
            // decode, which also enforces that padding only appears as a
            // terminal suffix. Terminal padding must then end the feed.
            let bulk_len = rem.len() - (rem.len() % 4);
            let bulk = &rem[..bulk_len];
            output.extend_from_slice(&decode_strict(bulk)?);
            if bulk.last() == Some(&b'=') {
                if bulk_len != rem.len() {
                    return Err(Base64Error);
                }
                return Ok(output);
            }

            // Carry the trailing partial group, validated eagerly so
            // garbage is reported on the feed that contains it.
            let tail = &rem[bulk_len..];
            for (pos, &c) in tail.iter().enumerate() {
                if !valid_partial_char(pos, c) {
                    return Err(Base64Error);
                }
            }
            self.carry[..tail.len()].copy_from_slice(tail);
            self.carry_len = tail.len();
            Ok(output)
        }

        /// Finish the stream: the concatenation of the fed chunks must have
        /// formed complete groups, so a carried partial group is an error
        /// (the stream was not correctly padded). The decoder is ready for a
        /// fresh stream afterwards either way.
        pub(crate) fn finish(&mut self) -> Result<(), Base64Error> {
            let result = if self.carry_len == 0 {
                Ok(())
            } else {
                Err(Base64Error)
            };
            *self = Self::default();
            result
        }
    }

    /// The standard base64 alphabet.
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

    /// The value of a standard alphabet byte, or `None` for anything else
    /// (including padding).
    const fn value(c: u8) -> Option<u8> {
        match c {
            b'A'..=b'Z' => Some(c - b'A'),
            b'a'..=b'z' => Some(c - b'a' + 26),
            b'0'..=b'9' => Some(c - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }

    /// Append standard base64 with padding to `out`.
    pub(crate) fn encode_into(input: &[u8], out: &mut Vec<u8>) {
        out.reserve(input.len().div_ceil(3) * 4);
        for chunk in input.chunks(3) {
            let b0 = chunk[0];
            let b1 = chunk.get(1).copied().unwrap_or(0);
            let b2 = chunk.get(2).copied().unwrap_or(0);

            out.push(ALPHABET[(b0 >> 2) as usize]);
            out.push(ALPHABET[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize]);
            if chunk.len() > 1 {
                out.push(ALPHABET[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize]);
            } else {
                out.push(b'=');
            }
            if chunk.len() > 2 {
                out.push(ALPHABET[(b2 & 0x3f) as usize]);
            } else {
                out.push(b'=');
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(raw: &str) -> Result<Option<Metadata>, MetadataError> {
        Metadata::parse(raw.as_bytes())
    }

    #[test]
    fn metadata_empty_is_dropped() {
        assert_eq!(Ok(None), parse(""));
    }

    #[test]
    fn metadata_record_without_equals_is_dropped() {
        assert_eq!(Ok(None), parse("type=read:bare"));
        assert_eq!(Ok(None), parse("bare:type=read"));
    }

    #[test]
    fn metadata_missing_or_unknown_type_is_dropped() {
        assert_eq!(Ok(None), parse("loc=primary"));
        assert_eq!(Ok(None), parse("type=bobr"));
        assert_eq!(Ok(None), parse("type="));
    }

    #[test]
    fn metadata_duplicate_keys_keep_the_last_occurrence() {
        assert_eq!(
            Operation::Read,
            parse("type=bobr:type=read").unwrap().unwrap().op
        );
        assert_eq!(Ok(None), parse("type=read:type=bobr"));
    }

    #[test]
    fn metadata_basic_read() {
        let meta = parse("type=read").unwrap().unwrap();
        assert_eq!(Operation::Read, meta.op);
        assert_eq!(Location::Standard, meta.loc);
        assert_eq!(0, meta.id.len());
    }

    #[test]
    fn metadata_unknown_keys_ignored() {
        let meta = parse("type=read:bobr=kurwa").unwrap().unwrap();
        assert_eq!(Operation::Read, meta.op);
    }

    #[test]
    fn metadata_loc() {
        assert_eq!(
            Location::Primary,
            parse("type=read:loc=primary").unwrap().unwrap().loc
        );
        // Anything other than "primary" means the clipboard; it is not an
        // error.
        assert_eq!(
            Location::Standard,
            parse("type=read:loc=bobr").unwrap().unwrap().loc
        );
    }

    #[test]
    fn metadata_id_sanitized() {
        {
            let meta = parse("type=read:id=abc-123_x.Y+z").unwrap().unwrap();
            assert_eq!("abc-123_x.Y+z", meta.id);
        }
        {
            // Invalid characters are stripped, not rejected.
            let meta = parse("type=read:id=*4 2*").unwrap().unwrap();
            assert_eq!("42", meta.id);
        }
    }

    #[test]
    fn metadata_id_truncated_to_max() {
        let long_id = "a".repeat(MAX_ID_LEN + 100);
        let raw = format!("type=read:id={long_id}");
        let meta = parse(&raw).unwrap().unwrap();
        assert_eq!(MAX_ID_LEN, meta.id.len());
    }

    #[test]
    fn metadata_mime_decoded() {
        // "text/plain"
        let meta = parse("type=wdata:mime=dGV4dC9wbGFpbg==").unwrap().unwrap();
        assert_eq!("text/plain", meta.mime);
    }

    #[test]
    fn metadata_invalid_mime_base64_reported() {
        // Invalid base64 in a metadata value aborts an in-flight write
        // per the spec, so like invalid UTF-8 it is reported rather than
        // silently dropping the packet. Unpadded or whitespace-laced
        // values are invalid too: metadata values use the same strict
        // encoding as payloads.
        let cases = [
            "type=wdata:mime=!!!",
            // "text/plain" without its padding.
            "type=wdata:mime=dGV4dC9wbGFpbg",
            // "text/plain" with its final byte replaced by '!'.
            "type=wdata:mime=dGV4dC9wbGFpbg=!",
            // A newline inside otherwise valid base64.
            "type=wdata:mime=dGV4dC9w\nbGFpbg==",
        ];
        for case in cases {
            assert_eq!(Err(MetadataError::InvalidValue), parse(case));
            assert_eq!(Some(Operation::Wdata), Metadata::operation(case.as_bytes()));
        }
    }

    #[test]
    fn metadata_invalid_mime_utf8_reported() {
        // base64 of 0xff 0xfe
        assert_eq!(
            Err(MetadataError::InvalidValue),
            parse("type=wdata:mime=//4=")
        );
        assert_eq!(
            Some(Operation::Wdata),
            Metadata::operation(b"type=wdata:mime=//4=")
        );
    }

    #[test]
    fn metadata_pw_and_name() {
        // pw="secret", name="app"
        let meta = parse("type=read:pw=c2VjcmV0:name=YXBw").unwrap().unwrap();
        assert_eq!("secret", meta.pw);
        assert_eq!("app", meta.name);
    }

    #[test]
    fn metadata_over_long_name_reported() {
        let long = vec![b'n'; MAX_NAME_LEN + 1];
        let mut encoded = Vec::new();
        base64::encode_into(&long, &mut encoded);
        let mut raw = b"type=read:name=".to_vec();
        raw.extend_from_slice(&encoded);
        assert_eq!(Err(MetadataError::InvalidValue), Metadata::parse(&raw));
    }

    #[test]
    fn metadata_empty_name() {
        let meta = parse("type=read:pw=c2VjcmV0:name=").unwrap().unwrap();
        assert_eq!(0, meta.name.len());
    }

    #[test]
    fn read_prompt_exemption_only_requests_without_data_types() {
        // A targets-only ('.') read parses to zero data MIME types and is
        // served without a prompt; any data type, even alongside the
        // targets listing, still prompts.
        assert!(read_prompt_exempt(0));
        assert!(!read_prompt_exempt(1));
    }

    #[test]
    fn payload_mime_iterator() {
        // base64 of "text/plain  text/html\ntext/uri-list"
        let payload = Payload::new(b"dGV4dC9wbGFpbiAgdGV4dC9odG1sCnRleHQvdXJpLWxpc3Q=").unwrap();
        let mut it = payload.mime_iterator();
        assert_eq!(Some(b"text/plain".as_slice()), it.next());
        assert_eq!(Some(b"text/html".as_slice()), it.next());
        assert_eq!(Some(b"text/uri-list".as_slice()), it.next());
        assert_eq!(None, it.next());
    }

    #[test]
    fn payload_invalid_base64() {
        let cases = [
            "!!!",
            // "text/plain" without its padding: payloads use the strict
            // encoding, so missing padding is rejected.
            "dGV4dC9wbGFpbg",
            // A newline inside otherwise valid base64.
            "dGV4dC9w\nbGFpbg==",
        ];
        for case in cases {
            assert_eq!(Err(PayloadError::Invalid), Payload::new(case.as_bytes()));
        }
    }

    #[test]
    fn payload_decoded_text_must_be_valid_utf8() {
        // Valid base64 encoding of a single 0xff byte.
        let payload = Payload::new(b"/w==").unwrap();
        assert!(!payload.is_valid_utf8());
    }
}
