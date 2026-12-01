//! Parsing and decoding for Glyph Protocol APC requests.
//!
//! This is a port of `src/terminal/apc/glyph/request.zig`.
//!
//! Requests retain their raw command bytes so individual options can be
//! decoded lazily. Options are semicolon-delimited `key=value` pairs, and the
//! last occurrence of a key wins. A register request treats the final
//! semicolon-delimited segment as its base64 payload and does not validate it
//! until the glyph is decoded.

use super::glyf::{self, Outline};
use crate::terminal::fraction;

/// Maximum decoded glyph payload size accepted by the protocol.
/// This is documented in the spec.
const MAX_PAYLOAD_SIZE: usize = 64 * 1024; // 64 KiB

/// Stateful parser for a single glyph APC payload after the `25a1;` prefix.
#[derive(Debug, Clone)]
pub struct CommandParser {
    data: Vec<u8>,

    /// Maximum bytes the data payload can buffer. This prevents malicious
    /// input from causing us to allocate too much memory.
    max_bytes: usize,
}

/// Errors that can occur while feeding or completing a glyph command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandParserError {
    /// The buffered command exceeded the configured maximum size.
    TooLarge,

    /// The completed command was not a valid glyph request.
    InvalidFormat,
}

impl CommandParser {
    /// Create a glyph APC parser that buffers the raw command bytes.
    pub const fn new(max_bytes: usize) -> Self {
        Self {
            data: Vec::new(),
            max_bytes,
        }
    }

    /// Append one more byte of APC payload to the buffered command.
    pub fn feed(&mut self, byte: u8) -> Result<(), CommandParserError> {
        if self.data.len() >= self.max_bytes {
            return Err(CommandParserError::TooLarge);
        }
        self.data.push(byte);
        Ok(())
    }

    /// Append a slice of APC payload bytes to the buffered command.
    ///
    /// Equivalent to calling [`feed`](Self::feed) for each byte, but appends
    /// in bulk.
    pub fn feed_slice(&mut self, bytes: &[u8]) -> Result<(), CommandParserError> {
        if self.data.len() + bytes.len() > self.max_bytes {
            return Err(CommandParserError::TooLarge);
        }
        self.data.extend_from_slice(bytes);
        Ok(())
    }

    /// Finish parsing and return an owned request.
    pub fn complete(&mut self) -> Result<Request, CommandParserError> {
        // Normalize bare single-byte verbs like `s` into `s;` so the parsed
        // command always has the standard `verb;...` layout.
        if self.data.len() == 1 {
            self.data.push(b';');
        }

        let raw = std::mem::take(&mut self.data);
        Request::parse(raw).map_err(|_| CommandParserError::InvalidFormat)
    }
}

/// Parsed glyph APC request with the verb classified eagerly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    /// Support query (bare `s` verb, no options).
    Support,

    /// Codepoint coverage query.
    Query(Query),

    /// Glyph registration request.
    Register(Register),

    /// Registration clear request.
    Clear(Clear),
}

/// Invalid glyph APC command framing or verb.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidFormat;

impl Request {
    /// Parse an owned glyph APC payload into its eagerly-classified request
    /// form.
    ///
    /// The raw format is strict: it must contain the request and the request
    /// must be at least two bytes (`verb` followed by `;`). The spec itself
    /// does not require the trailing semicolon, but the command parser inserts
    /// it for bare single-byte verbs to simplify parsing later.
    pub fn parse(raw: Vec<u8>) -> Result<Self, InvalidFormat> {
        if raw.len() < 2 {
            return Err(InvalidFormat);
        }
        if raw[1] != b';' {
            return Err(InvalidFormat);
        }

        match raw[0] {
            b's' => Ok(Self::Support),
            b'q' => Ok(Self::Query(Query::new(raw))),
            b'r' => Ok(Self::Register(Register::new(raw).ok_or(InvalidFormat)?)),
            b'c' => Ok(Self::Clear(Clear::new(raw))),
            _ => Err(InvalidFormat),
        }
    }
}

/// Query verb payload with lazily-decoded options.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Query {
    raw: Vec<u8>,
}

impl Query {
    /// Initialize a query command from owned raw command bytes.
    pub fn new(raw: Vec<u8>) -> Self {
        debug_assert!(raw.len() >= 2);
        debug_assert_eq!(raw[0], b'q');
        debug_assert_eq!(raw[1], b';');
        Self { raw }
    }

    /// Decode the target Unicode codepoint encoded in hexadecimal.
    pub fn cp(&self) -> Option<u32> {
        parse_hex(option_value(self.raw_options(), b"cp")?)
    }

    /// Return the raw option portion of a valid query command.
    fn raw_options(&self) -> &[u8] {
        debug_assert!(self.raw.len() >= 2);
        debug_assert_eq!(self.raw[0], b'q');
        debug_assert_eq!(self.raw[1], b';');
        &self.raw[2..]
    }
}

/// Errors that can occur while decoding a register glyph payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeError {
    /// The decoded payload exceeds the protocol limit.
    PayloadTooLarge,

    /// The payload could not be decoded or parsed as the declared format.
    MalformedPayload,

    /// The glyf payload is composite, which the protocol forbids.
    CompositeUnsupported,

    /// The glyf payload contains hinting instructions, which the protocol
    /// forbids.
    HintingUnsupported,
}

/// Register verb payload with lazily-decoded options and optional base64 data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Register {
    raw: Vec<u8>,
    payload_idx: usize,
}

impl Register {
    /// Initialize a register command from owned raw command bytes.
    ///
    /// The final semicolon-delimited segment is the payload, so a valid
    /// register command always has a semicolon after the verb that is not the
    /// final byte.
    pub fn new(raw: Vec<u8>) -> Option<Self> {
        if raw.len() < 2 {
            return None;
        }
        if raw[0] != b'r' {
            return None;
        }
        if raw[1] != b';' {
            return None;
        }
        let payload_idx = raw.iter().rposition(|&byte| byte == b';')?;
        if payload_idx <= 1 {
            return None;
        }

        Some(Self { raw, payload_idx })
    }

    /// Decode the target Unicode codepoint encoded in hexadecimal.
    pub fn cp(&self) -> Option<u32> {
        parse_hex(self.option(b"cp")?)
    }

    /// Decode the glyph payload format. Missing values default to `glyf`.
    pub fn fmt(&self) -> Option<Format> {
        match self.option(b"fmt") {
            None => Some(Format::Glyf),
            Some(value) => Format::from_wire(value),
        }
    }

    /// Decode the reply verbosity. Missing or invalid values fall back to
    /// `reply=1` (`all`).
    pub fn reply(&self) -> Reply {
        match self.option(b"reply") {
            None => Reply::All,
            Some(value) => Reply::from_wire(value).unwrap_or(Reply::All),
        }
    }

    /// Decode units-per-em for the glyph coordinate system.
    /// Missing values default to 1000.
    pub fn upm(&self) -> Option<u32> {
        match self.option(b"upm") {
            None => Some(1000),
            Some(value) => parse_decimal_u32(value),
        }
    }

    /// Decode the authored advance width in upm units.
    /// Missing values default to `upm`.
    pub fn advance_width(&self) -> Option<u32> {
        match self.option(b"aw") {
            None => self.upm(),
            Some(value) => parse_decimal_u32(value),
        }
    }

    /// Decode the authored line height in upm units.
    /// Missing values default to `upm`.
    pub fn line_height(&self) -> Option<u32> {
        match self.option(b"lh") {
            None => self.upm(),
            Some(value) => parse_decimal_u32(value),
        }
    }

    /// Decode the Unicode cell width. Missing values default to `narrow`.
    pub fn width(&self) -> Option<Width> {
        match self.option(b"width") {
            None => Some(Width::Narrow),
            Some(value) => Width::from_wire(value),
        }
    }

    /// Decode the glyph scale policy. Missing values default to `height`.
    pub fn size(&self) -> Option<Size> {
        match self.option(b"size") {
            None => Some(Size::Height),
            Some(value) => Size::from_wire(value),
        }
    }

    /// Decode glyph placement within the render span.
    /// Missing values default to `center,center`.
    pub fn align(&self) -> Option<Align> {
        match self.option(b"align") {
            None => Some(Align::default()),
            Some(value) => Align::from_wire(value),
        }
    }

    /// Decode fractional insets from the render span edges.
    /// Missing values default to `0,0,0,0`.
    pub fn pad(&self) -> Option<Pad> {
        match self.option(b"pad") {
            None => Some(Pad::default()),
            Some(value) => Pad::from_wire(value),
        }
    }

    /// Return the base64 payload carried by a register request.
    ///
    /// If no payload is present, this returns an empty slice. The returned
    /// bytes may still be invalid base64; this function only exposes the raw
    /// payload segment and does not validate or decode it.
    pub fn payload(&self) -> &[u8] {
        debug_assert!(self.raw.len() >= 2);
        debug_assert_eq!(self.raw[0], b'r');
        debug_assert_eq!(self.raw[1], b';');
        if self.payload_idx == self.raw.len() {
            &[]
        } else {
            &self.raw[self.payload_idx + 1..]
        }
    }

    /// Decode this request's base64 glyf payload into an owned outline.
    ///
    /// `max_allocation_bytes` limits each individual allocation made by the
    /// glyph decoder.
    pub fn decode_glyf_payload(&self, max_allocation_bytes: usize) -> Result<Outline, DecodeError> {
        // Prep base64 decoding, initial validation.
        let payload = self.payload();
        let decoded_size = base64_decoded_size(payload).ok_or(DecodeError::MalformedPayload)?;
        if decoded_size > MAX_PAYLOAD_SIZE {
            return Err(DecodeError::PayloadTooLarge);
        }
        let data =
            decode_base64(payload, decoded_size).map_err(|_| DecodeError::MalformedPayload)?;

        // Glyf.Entry borrows from `data`, but only for the duration of the
        // decode call below. Decode returns an owned Outline.
        let entry = glyf::Entry::new(&data).map_err(|_| DecodeError::MalformedPayload)?;

        // The points slice is the dominant decoded allocation. Limiting every
        // allocation made by the decoder prevents a compact record from
        // expanding into an unbounded persistent outline.
        match entry.decode(max_allocation_bytes) {
            Ok(outline) => Ok(outline),
            Err(glyf::DecodeError::AllocationLimitExceeded) => Err(DecodeError::PayloadTooLarge),
            Err(glyf::DecodeError::CompositeNotSupported) => Err(DecodeError::CompositeUnsupported),
            Err(glyf::DecodeError::InstructionsNotSupported) => {
                Err(DecodeError::HintingUnsupported)
            }
            Err(_) => Err(DecodeError::MalformedPayload),
        }
    }

    /// Look up an option in the raw option portion of the command.
    fn option(&self, key: &[u8]) -> Option<&[u8]> {
        option_value(self.raw_options(), key)
    }

    /// Return the raw option portion of a valid register command.
    fn raw_options(&self) -> &[u8] {
        debug_assert!(self.raw.len() >= 2);
        debug_assert_eq!(self.raw[0], b'r');
        debug_assert_eq!(self.raw[1], b';');
        debug_assert!(self.payload_idx >= 2);
        debug_assert!(self.payload_idx <= self.raw.len());
        &self.raw[2..self.payload_idx]
    }
}

/// Clear verb payload with lazily-decoded options.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Clear {
    raw: Vec<u8>,
}

impl Clear {
    /// Initialize a clear command from owned raw command bytes.
    pub fn new(raw: Vec<u8>) -> Self {
        debug_assert!(raw.len() >= 2);
        debug_assert_eq!(raw[0], b'c');
        debug_assert_eq!(raw[1], b';');
        Self { raw }
    }

    /// Decode the target Unicode codepoint encoded in hexadecimal.
    pub fn cp(&self) -> Option<u32> {
        parse_hex(option_value(self.raw_options(), b"cp")?)
    }

    /// Return whether the `cp` option was provided, even if malformed.
    pub fn has_cp(&self) -> bool {
        option_value(self.raw_options(), b"cp").is_some()
    }

    /// Return the raw option portion of a valid clear command.
    fn raw_options(&self) -> &[u8] {
        debug_assert!(self.raw.len() >= 2);
        debug_assert_eq!(self.raw[0], b'c');
        debug_assert_eq!(self.raw[1], b';');
        &self.raw[2..]
    }
}

/// Glyph payload formats named by the protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    /// TrueType simple glyph outline data.
    Glyf,

    /// OpenType COLR version 0 layered color glyph data.
    Colrv0,

    /// OpenType COLR version 1 paint graph glyph data.
    Colrv1,
}

impl Format {
    /// Parse a glyph payload format name.
    pub const fn from_wire(value: &[u8]) -> Option<Self> {
        match value {
            b"glyf" => Some(Self::Glyf),
            b"colrv0" => Some(Self::Colrv0),
            b"colrv1" => Some(Self::Colrv1),
            _ => None,
        }
    }
}

/// Register command reply verbosity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Reply {
    /// Suppress both success and failure replies.
    None,

    /// Emit replies for both success and failure cases.
    #[default]
    All,

    /// Emit replies only for failure cases.
    Failures,
}

impl Reply {
    /// Parse the register command reply mode from its single-digit encoding.
    pub const fn from_wire(value: &[u8]) -> Option<Self> {
        if value.len() != 1 {
            return None;
        }
        match value[0] {
            b'0' => Some(Self::None),
            b'1' => Some(Self::All),
            b'2' => Some(Self::Failures),
            _ => None,
        }
    }
}

/// Register command width override for terminal layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum Width {
    /// One terminal cell.
    #[default]
    Narrow = 1,

    /// Two terminal cells.
    Wide = 2,
}

impl Width {
    /// Parse the register command width from its single-digit encoding.
    pub const fn from_wire(value: &[u8]) -> Option<Self> {
        if value.len() != 1 {
            return None;
        }
        match value[0] {
            b'1' => Some(Self::Narrow),
            b'2' => Some(Self::Wide),
            _ => None,
        }
    }
}

/// Register command glyph scale policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Size {
    #[default]
    Height,
    Advance,
    Contain,
    Cover,
    Stretch,
}

impl Size {
    /// Parse a glyph scale policy name.
    pub const fn from_wire(value: &[u8]) -> Option<Self> {
        match value {
            b"height" => Some(Self::Height),
            b"advance" => Some(Self::Advance),
            b"contain" => Some(Self::Contain),
            b"cover" => Some(Self::Cover),
            b"stretch" => Some(Self::Stretch),
            _ => None,
        }
    }
}

/// Register command glyph placement within the render span.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Align {
    pub horizontal: Horizontal,
    pub vertical: Vertical,
}

impl Default for Align {
    fn default() -> Self {
        Self {
            horizontal: Horizontal::Center,
            vertical: Vertical::Center,
        }
    }
}

/// Horizontal glyph alignment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Horizontal {
    Start,
    Center,
    End,
}

impl Horizontal {
    const fn from_wire(value: &[u8]) -> Option<Self> {
        match value {
            b"start" => Some(Self::Start),
            b"center" => Some(Self::Center),
            b"end" => Some(Self::End),
            _ => None,
        }
    }
}

/// Vertical glyph alignment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Vertical {
    Start,
    Center,
    End,
    Baseline,
}

impl Vertical {
    const fn from_wire(value: &[u8]) -> Option<Self> {
        match value {
            b"start" => Some(Self::Start),
            b"center" => Some(Self::Center),
            b"end" => Some(Self::End),
            b"baseline" => Some(Self::Baseline),
            _ => None,
        }
    }
}

impl Align {
    /// Parse an align value in `<horizontal>,<vertical>` form.
    pub fn from_wire(value: &[u8]) -> Option<Self> {
        let mut it = value.split(|&byte| byte == b',');
        let horizontal = Horizontal::from_wire(it.next()?)?;
        let vertical = Vertical::from_wire(it.next()?)?;
        if it.next().is_some() {
            return None;
        }

        Some(Self {
            horizontal,
            vertical,
        })
    }
}

/// Register command fractional insets from the render span edges.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Pad {
    pub top: f64,
    pub right: f64,
    pub bottom: f64,
    pub left: f64,
}

impl Pad {
    /// Parse a pad value in `<top>,<right>,<bottom>,<left>` form.
    pub fn from_wire(value: &[u8]) -> Option<Self> {
        let mut it = value.split(|&byte| byte == b',');
        let top = fraction::parse(it.next()?)?;
        let right = fraction::parse(it.next()?)?;
        let bottom = fraction::parse(it.next()?)?;
        let left = fraction::parse(it.next()?)?;
        if it.next().is_some() {
            return None;
        }

        // Glyph Protocol §8.5.2: "If `l + r >= 1` or `t + b >= 1`
        // the terminal MUST treat the request as if `pad=0,0,0,0`."
        if left + right >= 1.0 || top + bottom >= 1.0 {
            return Some(Self::default());
        }

        Some(Self {
            top,
            right,
            bottom,
            left,
        })
    }
}

/// Find the last occurrence of `key=value` for a lazily-parsed option list.
fn option_value<'a>(raw: &'a [u8], key: &[u8]) -> Option<&'a [u8]> {
    let mut remaining = raw;
    let mut result = None;
    while !remaining.is_empty() {
        // Options are semicolon-delimited, so each loop peels off one segment
        // and checks whether it matches the requested key.
        let len = remaining
            .iter()
            .position(|&byte| byte == b';')
            .unwrap_or(remaining.len());
        let full = &remaining[..len];

        if let Some(eql_idx) = full.iter().position(|&byte| byte == b'=')
            && &full[..eql_idx] == key
        {
            result = Some(&full[eql_idx + 1..]);
        }

        if len == remaining.len() {
            break;
        }
        remaining = &remaining[len + 1..];
    }

    result
}

/// Parse a hexadecimal u21 value as used by codepoint options.
fn parse_hex(value: &[u8]) -> Option<u32> {
    const U21_MAX: u32 = 0x1F_FFFF;
    parse_unsigned(value, 16, U21_MAX)
}

/// Parse a decimal u32 value as used by metric options.
fn parse_decimal_u32(value: &[u8]) -> Option<u32> {
    parse_unsigned(value, 10, u32::MAX)
}

/// Parse an unsigned integer, allowing a leading `+` or `-` and `_`
/// separators like `std.fmt.parseInt`.
///
/// A leading `-` is only accepted for negative zero, matching Zig's behavior
/// for unsigned integer types.
fn parse_unsigned(value: &[u8], radix: u32, max: u32) -> Option<u32> {
    let mut digits = value;
    let mut negative = false;
    if let Some(&sign) = digits.first() {
        match sign {
            b'+' => digits = &digits[1..],
            b'-' => {
                negative = true;
                digits = &digits[1..];
            }
            _ => {}
        }
    }
    if digits.is_empty() {
        return None;
    }
    if digits[0] == b'_' || digits[digits.len() - 1] == b'_' {
        return None;
    }

    let mut result: u32 = 0;
    let mut any = false;
    for &byte in digits {
        if byte == b'_' {
            continue;
        }
        let digit = (byte as char).to_digit(radix)?;
        any = true;
        result = result.checked_mul(radix)?.checked_add(digit)?;
        if result > max {
            return None;
        }
    }

    if !any || (negative && result != 0) {
        None
    } else {
        Some(result)
    }
}

/// Compute the exact decoded size of standard base64 with padding.
///
/// Returns `None` for invalid lengths or misplaced padding.
fn base64_decoded_size(src: &[u8]) -> Option<usize> {
    if !src.len().is_multiple_of(4) {
        return None;
    }
    if src.is_empty() {
        return Some(0);
    }

    let last = &src[src.len() - 4..];
    let padding = if last[2] == b'=' && last[3] == b'=' {
        2
    } else if last[3] == b'=' {
        1
    } else {
        0
    };

    // Padding is only valid at the very end of the input.
    if src[..src.len() - padding].contains(&b'=') {
        return None;
    }

    Some(src.len() / 4 * 3 - padding)
}

/// Decode standard base64 with padding into exactly `size` bytes.
#[allow(clippy::chunks_exact_to_as_chunks)]
fn decode_base64(src: &[u8], size: usize) -> Result<Vec<u8>, ()> {
    let mut out = Vec::with_capacity(size);
    for chunk in src.chunks_exact(4) {
        let a = base64_value(chunk[0])?;
        let b = base64_value(chunk[1])?;

        let c_padding = chunk[2] == b'=';
        let d_padding = chunk[3] == b'=';
        let c = if c_padding {
            0
        } else {
            base64_value(chunk[2])?
        };
        let d = if d_padding {
            0
        } else {
            base64_value(chunk[3])?
        };

        // Reject non-zero trailing bits, matching the strict standard decoder.
        if c_padding && b & 0x0f != 0 {
            return Err(());
        }
        if d_padding && !c_padding && c & 0x03 != 0 {
            return Err(());
        }

        out.push((a << 2) | (b >> 4));
        if !c_padding {
            out.push(((b & 0x0f) << 4) | (c >> 2));
        }
        if !d_padding {
            out.push(((c & 0x03) << 6) | d);
        }
    }

    if out.len() != size {
        return Err(());
    }
    Ok(out)
}

const fn base64_value(byte: u8) -> Result<u8, ()> {
    match byte {
        b'A'..=b'Z' => Ok(byte - b'A'),
        b'a'..=b'z' => Ok(byte - b'a' + 26),
        b'0'..=b'9' => Ok(byte - b'0' + 52),
        b'+' => Ok(62),
        b'/' => Ok(63),
        _ => Err(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_parse(data: &str) -> Result<Request, CommandParserError> {
        let mut parser = CommandParser::new(1024 * 1024);
        for byte in data.bytes() {
            parser.feed(byte)?;
        }
        parser.complete()
    }

    fn test_parse_register(data: &str) -> Register {
        match test_parse(data).unwrap() {
            Request::Register(register) => register,
            other => panic!("expected register request, got {other:?}"),
        }
    }

    #[test]
    fn support_command() {
        let cmd = test_parse("s").unwrap();
        assert_eq!(Request::Support, cmd);
    }

    #[test]
    fn query_command() {
        let cmd = test_parse("q;cp=E0A0").unwrap();
        let Request::Query(query) = cmd else {
            panic!("expected query request");
        };
        assert_eq!(Some(0xE0A0), query.cp());
    }

    #[test]
    fn register_command_with_payload() {
        let cmd = test_parse("r;cp=e0a0;fmt=glyf;upm=1000;reply=2;QQ==").unwrap();
        let Request::Register(register) = cmd else {
            panic!("expected register request");
        };
        assert_eq!(Some(0xE0A0), register.cp());
        assert_eq!(Some(Format::Glyf), register.fmt());
        assert_eq!(Some(1000), register.upm());
        assert_eq!(Reply::Failures, register.reply());
        assert_eq!(&b"QQ=="[..], register.payload());
    }

    #[test]
    fn register_command_with_sizing_and_placement_options() {
        let cmd = test_parse(
            "r;cp=e0a0;upm=2048;aw=1024;lh=1536;width=2;size=contain;align=end,baseline;pad=0.1,0.2,0.3,0.4;QQ==",
        )
        .unwrap();
        let Request::Register(register) = cmd else {
            panic!("expected register request");
        };
        assert_eq!(Some(2048), register.upm());
        assert_eq!(Some(1024), register.advance_width());
        assert_eq!(Some(1536), register.line_height());
        assert_eq!(Some(Width::Wide), register.width());
        assert_eq!(Some(Size::Contain), register.size());
        assert_eq!(
            Some(Align {
                horizontal: Horizontal::End,
                vertical: Vertical::Baseline,
            }),
            register.align()
        );
        assert_eq!(
            Some(Pad {
                top: 0.1,
                right: 0.2,
                bottom: 0.3,
                left: 0.4,
            }),
            register.pad()
        );
        assert_eq!(&b"QQ=="[..], register.payload());
    }

    #[test]
    fn register_option_defaults() {
        let register = test_parse_register("r;cp=e0a0;QQ==");
        assert_eq!(Some(0xE0A0), register.cp());
        assert_eq!(Some(Format::Glyf), register.fmt());
        assert_eq!(Some(1000), register.upm());
        assert_eq!(Some(1000), register.advance_width());
        assert_eq!(Some(1000), register.line_height());
        assert_eq!(Some(Width::Narrow), register.width());
        assert_eq!(Some(Size::Height), register.size());
        assert_eq!(Some(Align::default()), register.align());
        assert_eq!(Some(Pad::default()), register.pad());
        assert_eq!(Reply::All, register.reply());
    }

    #[test]
    fn register_command_aw_and_lh_default_to_upm() {
        let register = test_parse_register("r;cp=e0a0;upm=2048;QQ==");
        assert_eq!(Some(2048), register.advance_width());
        assert_eq!(Some(2048), register.line_height());
    }

    #[test]
    fn register_command_invalid_sizing_and_placement_options() {
        let register = test_parse_register(
            "r;cp=e0a0;width=3;size=invalid;align=center,middle;pad=0,1.2,0,0;QQ==",
        );
        assert_eq!(None, register.width());
        assert_eq!(None, register.size());
        assert_eq!(None, register.align());
        assert_eq!(None, register.pad());
    }

    #[test]
    fn register_command_degenerate_padding_defaults_to_no_padding() {
        let register = test_parse_register("r;cp=e0a0;pad=0.4,0.2,0.6,0.1;QQ==");
        assert_eq!(Some(Pad::default()), register.pad());
    }

    #[test]
    fn register_command_invalid_reply_falls_back_to_all() {
        let register = test_parse_register("r;cp=e0a0;reply=9;QQ==");
        assert_eq!(Reply::All, register.reply());
    }

    #[test]
    fn register_command_duplicate_options_use_the_last_value() {
        let register = test_parse_register("r;cp=e0a0;reply=1;reply=2;QQ==");
        assert_eq!(Reply::Failures, register.reply());
    }

    #[test]
    fn register_command_with_invalid_payload() {
        let register = test_parse_register("r;cp=e0a0;fmt=glyf;%%%not-base64%%%");
        assert_eq!(Some(0xE0A0), register.cp());
        assert_eq!(Some(Format::Glyf), register.fmt());
        assert_eq!(&b"%%%not-base64%%%"[..], register.payload());
    }

    #[test]
    fn register_command_rejects_missing_payload_separator() {
        for data in ["r", "r;cp=e0a0", "r;foo"] {
            assert_eq!(
                Err(CommandParserError::InvalidFormat),
                test_parse(data),
                "expected {data:?} to be rejected"
            );
        }
    }

    #[test]
    fn register_decodes_glyf_payload() {
        let register = test_parse_register("r;cp=e0a0;AAAAAAAAAAAAAA==");
        let outline = register
            .decode_glyf_payload(usize::MAX)
            .expect("glyf payload should decode");
        assert!(outline.points.is_empty());
        assert!(outline.contours.is_empty());
    }

    #[test]
    fn register_rejects_malformed_glyf_payload() {
        let register = test_parse_register("r;cp=e0a0;%%%not-base64%%%");
        assert_eq!(
            Err(DecodeError::MalformedPayload),
            register.decode_glyf_payload(usize::MAX)
        );
    }

    #[test]
    fn register_response_without_payload() {
        let register = test_parse_register("r;cp=E0A0;status=4;reason=out_of_namespace");

        // Register parsing is request-only, so the final segment is always
        // treated as payload rather than as a response field.
        assert_eq!(Some(0xE0A0), register.cp());
        assert_eq!(&b"reason=out_of_namespace"[..], register.payload());
    }

    #[test]
    fn clear_command() {
        let cmd = test_parse("c;cp=e0a0").unwrap();
        let Request::Clear(clear) = cmd else {
            panic!("expected clear request");
        };
        assert!(clear.has_cp());
        assert_eq!(Some(0xE0A0), clear.cp());
    }

    #[test]
    fn clear_command_tracks_malformed_cp_presence() {
        for data in ["c;cp=zz", "c;cp=", "c;cp=200000"] {
            let cmd = test_parse(data).unwrap();
            let Request::Clear(clear) = cmd else {
                panic!("expected clear request");
            };
            assert!(clear.has_cp(), "{data:?}");
            assert_eq!(None, clear.cp(), "{data:?}");
        }
    }

    #[test]
    fn invalid_command() {
        assert_eq!(Err(CommandParserError::InvalidFormat), test_parse("x"));
    }

    #[test]
    fn base64_size_and_decoding() {
        assert_eq!(Some(0), base64_decoded_size(b""));
        assert_eq!(Some(1), base64_decoded_size(b"AA=="));
        assert_eq!(Some(2), base64_decoded_size(b"AAA="));
        assert_eq!(Some(3), base64_decoded_size(b"AAAA"));

        for invalid in [&b"A"[..], b"AA", b"AAA", b"AA=A", b"A===", b"===="] {
            assert_eq!(None, base64_decoded_size(invalid), "{invalid:?}");
        }

        // Trailing-bit validation happens during decoding, not size
        // calculation.
        assert_eq!(Some(2), base64_decoded_size(b"AA/="));
        assert!(decode_base64(b"AA/=", 2).is_err());
        assert_eq!(Some(1), base64_decoded_size(b"A/=="));
        assert!(decode_base64(b"A/==", 1).is_err());
    }
}
