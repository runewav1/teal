//! Kitty graphics protocol command parser.
//!
//! This is a port of `src/terminal/kitty/graphics_command.zig`.
//!
//! # Divergence from Ghostty
//!
//! * The parser and [`Command`] own their payload bytes in a [`Vec`], so
//!   there is no allocator parameter and no explicit `deinit`; dropping the
//!   value frees the payload.
//! * Base64 payloads are decoded with a scalar loop that mirrors the scalar
//!   fallback in Ghostty's `simd/base64.zig`, rather than the `simdutf` fast
//!   path.
//! * [`Usage`] and [`Background`] keep their raw 32-bit bit patterns so the
//!   wire representation is preserved.
//! * Nested Zig types (`Control.Identifiers`, `Delete.Action`,
//!   `Display.CursorMovement`, `AnimationControl.AnimationAction`, and
//!   `AnimationFrameLoading.Background`) are module-level Rust types.
//! * [`Response::message`] is a static string, matching every message Ghostty
//!   constructs in practice.

use std::fmt;

/// The number of possible control keys: `a`-`z` and `A`-`Z`.
const KV_VALUES: usize = 52;

/// The key-value pairs for the control information for a command. The
/// recognized keys are always single ASCII letters and the values are either
/// single characters or 32-bit unsigned integers. Unknown non-letter keys are
/// ignored, matching how unknown letter keys are ignored when building a
/// command.
///
/// This is deliberately a dense value table plus a presence bitmap. There are
/// only 52 possible keys, so a lookup is one machine-word bit test followed by
/// an indexed load. The values are zero until their presence bit is set.
#[derive(Debug, Clone, Copy)]
struct Kv {
    values: [u32; KV_VALUES],
    present: u64,
}

impl Default for Kv {
    fn default() -> Self {
        Self {
            values: [0; KV_VALUES],
            present: 0,
        }
    }
}

impl Kv {
    fn index(key: u8) -> Option<usize> {
        match key {
            b'a'..=b'z' => Some(usize::from(key - b'a')),
            b'A'..=b'Z' => Some(26 + usize::from(key - b'A')),
            _ => None,
        }
    }

    fn get(&self, key: u8) -> Option<u32> {
        let idx = Self::index(key)?;
        if self.present & (1u64 << idx) == 0 {
            return None;
        }
        Some(self.values[idx])
    }

    fn put(&mut self, key: u8, value: u32) {
        let Some(idx) = Self::index(key) else {
            return;
        };
        self.values[idx] = value;
        self.present |= 1u64 << idx;
    }
}

/// Errors produced while parsing a Kitty graphics command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParseError {
    /// A flag key or the overall command shape is invalid.
    InvalidFormat,
    /// A numeric value contained a non-digit character.
    InvalidCharacter,
    /// A numeric value did not fit in its target integer type.
    Overflow,
    /// The payload exceeded the configured maximum size.
    OutOfMemory,
    /// The payload was not valid Base64.
    InvalidData,
}

/// Command parser parses the Kitty graphics protocol escape sequence.
#[derive(Debug)]
pub struct Parser {
    /// This is the list of KV pairs that we're building up.
    kv: Kv,

    /// This is used as a buffer to store the key/value of a KV pair. The value
    /// of a KV pair is at most a 32-bit integer which at most is 10 characters
    /// (4294967295), plus one character for the sign bit on signed ints.
    kv_temp: [u8; 11],
    kv_temp_len: usize,
    /// Current kv key.
    kv_current: u8,

    /// This is the list we use to collect the bytes from the data payload.
    /// The Kitty Graphics protocol specification seems to imply that the
    /// payload content of a single command should never exceed 4096 bytes,
    /// but Kitty itself supports larger payloads, so we use a growable vector
    /// here instead of a fixed buffer so that we can too.
    data: Vec<u8>,

    /// Maximum bytes the data payload can take. This is to prevent
    /// malicious input from causing us to allocate too much memory.
    max_bytes: usize,

    /// Internal state for parsing.
    state: State,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// Parsing k/v pairs. The "ignore" variants are in that state
    /// but ignore any data because we know they're invalid.
    ControlKey,
    ControlKeyIgnore,
    ControlValue,
    ControlValueIgnore,

    /// Collecting the data payload blob.
    Data,
}

impl Parser {
    /// Initialize the parser. `max_bytes` bounds the encoded payload size;
    /// the parser owns all of its storage.
    pub fn new(max_bytes: usize) -> Self {
        Self {
            kv: Kv::default(),
            kv_temp: [0; 11],
            kv_temp_len: 0,
            kv_current: 0,
            data: Vec::new(),
            max_bytes,
            state: State::ControlKey,
        }
    }

    /// Parse a complete command string.
    pub fn parse_string(data: &[u8]) -> Result<Command, ParseError> {
        let mut parser = Self::new(1024 * 1024);
        for &c in data {
            parser.feed(c)?;
        }
        parser.complete()
    }

    /// Feed a single byte to the parser.
    ///
    /// The first byte to start parsing should be the byte immediately following
    /// the "G" in the APC sequence, i.e. `"\x1b_G123"` the first byte should
    /// be "1".
    pub fn feed(&mut self, c: u8) -> Result<(), ParseError> {
        match self.state {
            State::ControlKey => match c {
                // '=' means the key is complete and we're moving to the value.
                b'=' => {
                    if self.kv_temp_len != 1 {
                        // All control keys are a single character right now so
                        // if we're not a single character just ignore follow-up
                        // data.
                        self.state = State::ControlValueIgnore;
                        self.kv_temp_len = 0;
                    } else {
                        self.kv_current = self.kv_temp[0];
                        self.kv_temp_len = 0;
                        self.state = State::ControlValue;
                    }
                }

                // This can be encountered if we have a sequence with no
                // control data, only payload data (i.e. `"\x1b_G;<data>"`).
                //
                // Kitty treats this as valid so we do as well.
                b';' => self.state = State::Data,

                _ => self.accumulate_value(c, State::ControlKeyIgnore),
            },

            State::ControlKeyIgnore => {
                if c == b'=' {
                    self.state = State::ControlValueIgnore;
                }
            }

            State::ControlValue => match c {
                b',' => self.finish_value(State::ControlKey)?, // move to next key
                b';' => self.finish_value(State::Data)?,       // move to data
                _ => self.accumulate_value(c, State::ControlValueIgnore),
            },

            State::ControlValueIgnore => match c {
                b',' => self.state = State::ControlKeyIgnore,
                b';' => self.state = State::Data,
                _ => {}
            },

            State::Data => {
                if self.data.len() >= self.max_bytes {
                    return Err(ParseError::OutOfMemory);
                }
                self.data.push(c);
            }
        }

        Ok(())
    }

    /// Feed a slice of bytes to the parser. This is equivalent to
    /// calling feed for each byte in order, but once we're in the data
    /// state the remainder of the slice is appended in bulk, avoiding
    /// per-byte overhead for large payloads.
    pub fn feed_slice(&mut self, bytes: &[u8]) -> Result<(), ParseError> {
        let mut rem = bytes;
        while !rem.is_empty() {
            if self.state == State::Data {
                if self.data.len() + rem.len() > self.max_bytes {
                    return Err(ParseError::OutOfMemory);
                }
                self.data.extend_from_slice(rem);
                return Ok(());
            }

            self.feed(rem[0])?;
            rem = &rem[1..];
        }

        Ok(())
    }

    /// Complete the parsing. This must be called after all the
    /// bytes have been fed to the parser.
    pub fn complete(&mut self) -> Result<Command, ParseError> {
        match self.state {
            // We can't ever end in the control key state and be valid.
            // This means the command looked something like "a=1,b"
            State::ControlKey | State::ControlKeyIgnore => {
                return Err(ParseError::InvalidFormat);
            }

            // Some commands (i.e. placements) end without extra data so
            // we end in the value state. i.e. "a=1,b=2"
            State::ControlValue => self.finish_value(State::Data)?,
            State::ControlValueIgnore => {}

            // Most commands end in data, i.e. "a=1,b=2;1234"
            State::Data => {}
        }

        // Determine our action, which is always a single character.
        let action = match self.kv.get(b'a') {
            Some(value) => u8::try_from(value).map_err(|_| ParseError::InvalidFormat)?,
            None => b't',
        };
        let control = match action {
            b'q' => Control::Query(Transmission::parse(&self.kv)?),
            b't' => Control::Transmit(Transmission::parse(&self.kv)?),
            b'T' => Control::TransmitAndDisplay {
                transmission: Transmission::parse(&self.kv)?,
                display: Display::parse(&self.kv)?,
            },
            b'p' => Control::Display(Display::parse(&self.kv)?),
            b'd' => Control::Delete(Delete::parse(&self.kv)?),
            b'f' => Control::TransmitAnimationFrame(AnimationFrameLoading::parse(&self.kv)?),
            b'a' => Control::ControlAnimation(AnimationControl::parse(&self.kv)),
            b'c' => Control::ComposeAnimation(AnimationFrameComposition::parse(&self.kv)),
            _ => return Err(ParseError::InvalidFormat),
        };

        // Determine our quiet value. The spec specifies 0 and 1 but Kitty
        // allows anything greater than 1 to suppress.
        let quiet = match self.kv.get(b'q') {
            Some(0) => Quiet::No,
            Some(1) => Quiet::Ok,
            Some(_) => Quiet::Failures,
            None => Quiet::No,
        };

        Ok(Command {
            control,
            quiet,
            data: self.decode_data()?,
        })
    }

    /// Decodes the payload data from base64 and returns it as a vector.
    /// This consumes the contents of `self.data`; it should only be used
    /// once we are done collecting payload bytes.
    fn decode_data(&mut self) -> Result<Vec<u8>, ParseError> {
        if self.data.is_empty() {
            return Ok(Vec::new());
        }

        let max_len = base64_max_len(&self.data);
        debug_assert!(max_len <= self.data.len());

        let data = std::mem::take(&mut self.data);
        let decoded = decode_base64(&data)?;
        debug_assert!(decoded.len() <= max_len);

        Ok(decoded)
    }

    const fn accumulate_value(&mut self, c: u8, overflow_state: State) {
        let idx = self.kv_temp_len;
        self.kv_temp_len += 1;
        if self.kv_temp_len > self.kv_temp.len() {
            self.state = overflow_state;
            self.kv_temp_len = 0;
            return;
        }
        self.kv_temp[idx] = c;
    }

    fn finish_value(&mut self, next_state: State) -> Result<(), ParseError> {
        // We can move states right away, we don't use it.
        self.state = next_state;

        // Check for ASCII chars first.
        if self.kv_temp_len == 1 {
            let c = self.kv_temp[0];
            if !c.is_ascii_digit() {
                self.kv.put(self.kv_current, u32::from(c));
                self.kv_temp_len = 0;
                return Ok(());
            }
        }

        // Handle integer fields, parsing signed fields accordingly. We still
        // store the fields as u32 as they can be bitcast back later during
        // building of the higher-level command tree.
        let signed = matches!(self.kv_current, b'z' | b'H' | b'V');
        let value = parse_number(&self.kv_temp[..self.kv_temp_len], signed)?;
        self.kv.put(self.kv_current, value);

        // Clear our temp buffer.
        self.kv_temp_len = 0;

        Ok(())
    }
}

/// Parse a decimal integer with the same acceptance rules as Zig's
/// `std.fmt.parseInt`: an optional sign, decimal digits, and interior
/// underscores. Signed fields are range-checked against `i32` and returned as
/// their `u32` bit pattern; unsigned fields are checked against `u32`.
fn parse_number(value: &[u8], signed: bool) -> Result<u32, ParseError> {
    if value.is_empty() {
        return Err(ParseError::InvalidCharacter);
    }

    let (negative, digits) = match value[0] {
        b'+' => (false, &value[1..]),
        b'-' => (true, &value[1..]),
        _ => (false, value),
    };
    if digits.is_empty() {
        return Err(ParseError::InvalidCharacter);
    }
    if digits[0] == b'_' || digits[digits.len() - 1] == b'_' {
        return Err(ParseError::InvalidCharacter);
    }

    let mut accumulate: i64 = 0;
    for &c in digits {
        if c == b'_' {
            continue;
        }
        let digit = match c {
            b'0'..=b'9' => i64::from(c - b'0'),
            _ => return Err(ParseError::InvalidCharacter),
        };
        accumulate = accumulate
            .checked_mul(10)
            .and_then(|v| v.checked_add(digit))
            .ok_or(ParseError::Overflow)?;
    }

    if negative {
        accumulate = -accumulate;
    }

    if signed {
        if !(i64::from(i32::MIN)..=i64::from(i32::MAX)).contains(&accumulate) {
            return Err(ParseError::Overflow);
        }
        Ok((accumulate as i32) as u32)
    } else {
        if !(0..=i64::from(u32::MAX)).contains(&accumulate) {
            return Err(ParseError::Overflow);
        }
        Ok(accumulate as u32)
    }
}

/// Remove trailing Base64 padding, matching Ghostty's scalar decoder input.
fn strip_base64_padding(input: &[u8]) -> &[u8] {
    let mut end = input.len();
    while end > 0 && input[end - 1] == b'=' {
        end -= 1;
    }
    &input[..end]
}

/// The maximum decoded length for an encoded payload, matching the scalar
/// `calcSizeForSlice` fallback. A one-byte remainder is not decodable and
/// yields zero.
fn base64_max_len(input: &[u8]) -> usize {
    let input = strip_base64_padding(input);
    let result = input.len() / 4 * 3;
    match input.len() % 4 {
        1 => 0,
        leftover => result + leftover * 3 / 4,
    }
}

/// Decode a permissive standard-alphabet Base64 payload the way the scalar
/// fallback in `simd/base64.zig` does. Padding is trimmed before decoding, so
/// unpadded payloads decode successfully.
fn decode_base64(input: &[u8]) -> Result<Vec<u8>, ParseError> {
    let input = strip_base64_padding(input);
    let size = base64_max_len(input);
    if size == 0 {
        return Ok(Vec::new());
    }

    let mut output = Vec::with_capacity(size);
    let mut acc: u32 = 0;
    let mut acc_len: u32 = 0;
    for &c in input {
        let Some(digit) = base64_value(c) else {
            return Err(ParseError::InvalidData);
        };

        // The scalar decoder accumulates into a 12-bit value, so keep only
        // the low 12 bits after shifting.
        acc = ((acc << 6) + u32::from(digit)) & 0xFFF;
        acc_len += 6;
        if acc_len >= 8 {
            acc_len -= 8;
            output.push((acc >> acc_len) as u8);
        }
    }

    debug_assert_eq!(size, output.len());
    Ok(output)
}

const fn base64_value(c: u8) -> Option<u8> {
    match c {
        b'A'..=b'Z' => Some(c - b'A'),
        b'a'..=b'z' => Some(c - b'a' + 26),
        b'0'..=b'9' => Some(c - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

/// Represents a possible response to a command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Response {
    pub id: u32,
    pub image_number: u32,
    pub placement_id: u32,
    /// The 1-based animation frame number, echoed as "r=" for the
    /// animation frame actions. This is how clients learn the frame
    /// number assigned to a newly created frame.
    pub frame: u32,
    pub message: &'static str,
}

impl Default for Response {
    fn default() -> Self {
        Self {
            id: 0,
            image_number: 0,
            placement_id: 0,
            frame: 0,
            message: "OK",
        }
    }
}

impl Response {
    /// Encode this response to the wire format.
    pub fn encode<W: fmt::Write>(&self, writer: &mut W) -> fmt::Result {
        // We only encode a result if we have either an id or an image number.
        if self.id == 0 && self.image_number == 0 {
            return Ok(());
        }

        // Used to cheaply keep track if we need to add a comma before
        // the next key-value pair.
        let mut prior = false;

        writer.write_str("\x1b_G")?;
        if self.id > 0 {
            let id = self.id;
            prior = true;
            write!(writer, "i={id}")?;
        }
        if self.image_number > 0 {
            if prior {
                writer.write_char(',')?;
            } else {
                prior = true;
            }
            let image_number = self.image_number;
            write!(writer, "I={image_number}")?;
        }
        if self.placement_id > 0 {
            if prior {
                writer.write_char(',')?;
            } else {
                prior = true;
            }
            let placement_id = self.placement_id;
            write!(writer, "p={placement_id}")?;
        }
        if self.frame > 0 {
            if prior {
                writer.write_char(',')?;
            }
            let frame = self.frame;
            write!(writer, "r={frame}")?;
        }
        writer.write_char(';')?;
        writer.write_str(self.message)?;
        writer.write_str("\x1b\\")
    }

    /// Returns true if this response is not an error.
    pub fn ok(&self) -> bool {
        self.message == "OK"
    }

    /// Empty response.
    pub const fn empty(&self) -> bool {
        self.id == 0 && self.image_number == 0
    }
}

/// A parsed Kitty graphics command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Command {
    pub control: Control,
    pub quiet: Quiet,
    /// The decoded payload data. Empty when the command carried no payload.
    pub data: Vec<u8>,
}

impl Command {
    /// Take ownership over the data in this command. If the returned value
    /// has a length of zero, then the data was empty.
    ///
    /// This is the Rust equivalent of upstream `toOwnedData`; the name avoids
    /// the `to_*` borrowing convention because the payload is moved out.
    pub fn take_data(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.data)
    }

    /// Returns the transmission data if it has any.
    pub const fn transmission(&self) -> Option<Transmission> {
        match &self.control {
            Control::Query(t) | Control::Transmit(t) => Some(*t),
            Control::TransmitAndDisplay { transmission, .. } => Some(*transmission),
            Control::TransmitAnimationFrame(f) => Some(f.transmission),
            _ => None,
        }
    }

    /// Returns the display data if it has any.
    pub const fn display(&self) -> Option<Display> {
        match &self.control {
            Control::Display(d) => Some(*d),
            Control::TransmitAndDisplay { display, .. } => Some(*display),
            _ => None,
        }
    }

    /// The action tag of this command.
    pub const fn action(&self) -> Action {
        match &self.control {
            Control::Query(_) => Action::Query,
            Control::Transmit(_) => Action::Transmit,
            Control::TransmitAndDisplay { .. } => Action::TransmitAndDisplay,
            Control::Display(_) => Action::Display,
            Control::Delete(_) => Action::Delete,
            Control::TransmitAnimationFrame(_) => Action::TransmitAnimationFrame,
            Control::ControlAnimation(_) => Action::ControlAnimation,
            Control::ComposeAnimation(_) => Action::ComposeAnimation,
        }
    }
}

/// The action requested by a command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Query,                  // q
    Transmit,               // t
    TransmitAndDisplay,     // T
    Display,                // p
    Delete,                 // d
    TransmitAnimationFrame, // f
    ControlAnimation,       // a
    ComposeAnimation,       // c
}

/// How much response output the command requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Quiet {
    /// 0
    #[default]
    No,
    /// 1
    Ok,
    /// 2 and above
    Failures,
}

/// The control payload of a command, one variant per action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Control {
    Query(Transmission),
    Transmit(Transmission),
    TransmitAndDisplay {
        transmission: Transmission,
        display: Display,
    },
    Display(Display),
    Delete(Delete),
    TransmitAnimationFrame(AnimationFrameLoading),
    ControlAnimation(AnimationControl),
    ComposeAnimation(AnimationFrameComposition),
}

impl Control {
    /// Returns the image and placement identifiers for any action.
    pub const fn identifiers(&self) -> Identifiers {
        match self {
            Self::Query(t) | Self::Transmit(t) => Identifiers {
                image_id: t.image_id,
                image_number: t.image_number,
                placement_id: t.placement_id,
            },
            Self::TransmitAndDisplay { transmission, .. } => Identifiers {
                image_id: transmission.image_id,
                image_number: transmission.image_number,
                placement_id: transmission.placement_id,
            },
            Self::Display(d) => Identifiers {
                image_id: d.image_id,
                image_number: d.image_number,
                placement_id: d.placement_id,
            },
            Self::Delete(d) => Identifiers {
                image_id: d.image_id,
                image_number: d.image_number,
                placement_id: d.placement_id,
            },
            Self::TransmitAnimationFrame(f) => Identifiers {
                image_id: f.transmission.image_id,
                image_number: f.transmission.image_number,
                placement_id: f.transmission.placement_id,
            },
            Self::ControlAnimation(a) => Identifiers {
                image_id: a.image_id,
                image_number: a.image_number,
                placement_id: a.placement_id,
            },
            Self::ComposeAnimation(c) => Identifiers {
                image_id: c.image_id,
                image_number: c.image_number,
                placement_id: c.placement_id,
            },
        }
    }
}

/// The identifiers shared by every action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Identifiers {
    pub image_id: u32,
    pub image_number: u32,
    pub placement_id: u32,
}

/// Transmission control data.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Transmission {
    /// f
    pub format: Format,
    /// Set when "f" carried a value we don't recognize. Kitty rejects these
    /// while handling the command so the EINVAL response can carry the image
    /// id, so we defer to `LoadingImage.init`. `format` is meaningless when
    /// this is set.
    pub format_unknown: bool,
    /// t
    pub medium: Medium,
    /// s
    pub width: u32,
    /// v
    pub height: u32,
    /// S
    pub size: u32,
    /// O
    pub offset: u32,
    /// i
    pub image_id: u32,
    /// I
    pub image_number: u32,
    /// p
    pub placement_id: u32,
    /// o
    pub compression: Compression,
    /// m
    pub more_chunks: bool,
    /// N
    pub usage: Usage,
}

impl Transmission {
    /// The number of bytes per pixel for a fixed-size pixel format.
    pub fn format_bpp(format: Format) -> u8 {
        match format {
            Format::Gray => 1,
            Format::GrayAlpha => 2,
            Format::Rgb => 3,
            Format::Rgba => 4,
            Format::Png => unreachable!("PNG must be validated before requesting bpp"), // Must be validated before.
        }
    }

    fn parse(kv: &Kv) -> Result<Self, ParseError> {
        let mut result = Self::default();

        if let Some(v) = kv.get(b'f') {
            result.format = match v {
                24 => Format::Rgb,
                0 | 32 => Format::Rgba,
                100 => Format::Png,
                _ => {
                    // Defer returning an error until the image is processed.
                    result.format_unknown = true;
                    Format::Rgba
                }
            };
        }

        if let Some(v) = kv.get(b't') {
            let c = u8::try_from(v).map_err(|_| ParseError::InvalidFormat)?;
            result.medium = match c {
                b'd' => Medium::Direct,
                b'f' => Medium::File,
                b't' => Medium::TemporaryFile,
                b's' => Medium::SharedMemory,
                _ => return Err(ParseError::InvalidFormat),
            };
        }

        if let Some(v) = kv.get(b's') {
            result.width = v;
        }

        if let Some(v) = kv.get(b'v') {
            result.height = v;
        }

        if let Some(v) = kv.get(b'S') {
            result.size = v;
        }

        if let Some(v) = kv.get(b'O') {
            result.offset = v;
        }

        if let Some(v) = kv.get(b'i') {
            result.image_id = v;
        }

        if let Some(v) = kv.get(b'I') {
            result.image_number = v;
        }

        if let Some(v) = kv.get(b'p') {
            result.placement_id = v;
        }

        if let Some(v) = kv.get(b'o') {
            let c = u8::try_from(v).map_err(|_| ParseError::InvalidFormat)?;
            result.compression = match c {
                b'z' => Compression::ZlibDeflate,
                _ => return Err(ParseError::InvalidFormat),
            };
        }

        // If the transmission medium is a local-only medium, ignore the "m"
        // key. The Kitty graphics protocol specification does not explicitly
        // call out this behavior (although the "m" key is only mentioned in
        // connection with remote clients) but that's how it's implemented in
        // Kitty and at least one client (mpv) relies on this behavior when
        // using the shared memory transmission medium.
        //
        // https://sw.kovidgoyal.net/kitty/graphics-protocol/#the-transmission-medium
        // https://github.com/kovidgoyal/kitty/blob/ccc3bee9af794f332b4e9adcd714a649f639c397/kitty/graphics.c#L547-L592
        if result.medium == Medium::Direct
            && let Some(v) = kv.get(b'm')
        {
            result.more_chunks = v > 0;
        }

        if let Some(v) = kv.get(b'N') {
            result.usage = Usage::from_bits(v);
        }

        Ok(result)
    }
}

/// Pixel format of transmitted image data.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Format {
    /// 24
    Rgb,
    /// 0 and 32
    #[default]
    Rgba,
    /// 100
    Png,
    /// Not supported directly via the protocol but a PNG may decode to it.
    GrayAlpha,
    /// Not supported directly via the protocol but a PNG may decode to it.
    Gray,
}

/// Transmission medium.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Medium {
    /// d
    #[default]
    Direct,
    /// f
    File,
    /// t
    TemporaryFile,
    /// s
    SharedMemory,
}

/// Payload compression.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Compression {
    #[default]
    None,
    /// z
    ZlibDeflate,
}

/// Usage hints allow for optimising resource consumption strategies.
///
/// <https://sw.kovidgoyal.net/kitty/graphics-protocol/#usage-hints>
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Usage {
    bits: u32,
}

impl Usage {
    /// The default usage hints.
    pub const DEFAULT: Self = Self { bits: 0 };

    /// Build usage hints from their raw 32-bit value.
    pub const fn from_bits(bits: u32) -> Self {
        Self { bits }
    }

    /// The raw 32-bit value.
    pub const fn bits(self) -> u32 {
        self.bits
    }

    /// Image with this usage hint is assumed to be used for only a short
    /// time, so may be evicted before other images if memory pressure is
    /// encountered.
    pub const fn transient(self) -> bool {
        self.bits & 1 != 0
    }
}

/// Display control data.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Display {
    /// i
    pub image_id: u32,
    /// I
    pub image_number: u32,
    /// p
    pub placement_id: u32,
    /// x
    pub x: u32,
    /// y
    pub y: u32,
    /// w
    pub width: u32,
    /// h
    pub height: u32,
    /// X
    pub x_offset: u32,
    /// Y
    pub y_offset: u32,
    /// c
    pub columns: u32,
    /// r
    pub rows: u32,
    /// C
    pub cursor_movement: CursorMovement,
    /// U
    pub virtual_placement: bool,
    /// P
    pub parent_id: u32,
    /// Q
    pub parent_placement_id: u32,
    /// H
    pub horizontal_offset: i32,
    /// V
    pub vertical_offset: i32,
    /// z
    pub z: i32,
}

impl Display {
    fn parse(kv: &Kv) -> Result<Self, ParseError> {
        let mut result = Self::default();

        if let Some(v) = kv.get(b'i') {
            result.image_id = v;
        }

        if let Some(v) = kv.get(b'I') {
            result.image_number = v;
        }

        if let Some(v) = kv.get(b'p') {
            result.placement_id = v;
        }

        if let Some(v) = kv.get(b'x') {
            result.x = v;
        }

        if let Some(v) = kv.get(b'y') {
            result.y = v;
        }

        if let Some(v) = kv.get(b'w') {
            result.width = v;
        }

        if let Some(v) = kv.get(b'h') {
            result.height = v;
        }

        if let Some(v) = kv.get(b'X') {
            result.x_offset = v;
        }

        if let Some(v) = kv.get(b'Y') {
            result.y_offset = v;
        }

        if let Some(v) = kv.get(b'c') {
            result.columns = v;
        }

        if let Some(v) = kv.get(b'r') {
            result.rows = v;
        }

        if let Some(v) = kv.get(b'C') {
            // Kitty only tests this against 1 so any other value moves the
            // cursor.
            result.cursor_movement = if v == 1 {
                CursorMovement::None
            } else {
                CursorMovement::After
            };
        }

        if let Some(v) = kv.get(b'U') {
            // Kitty stores this in a bool, so any non-zero value is virtual.
            result.virtual_placement = v != 0;
        }

        if let Some(v) = kv.get(b'z') {
            // We can bitcast here because of how we parse it earlier.
            result.z = v as i32;
        }

        if let Some(v) = kv.get(b'P') {
            result.parent_id = v;
        }

        if let Some(v) = kv.get(b'Q') {
            result.parent_placement_id = v;
        }

        if let Some(v) = kv.get(b'H') {
            // We can bitcast here because of how we parse it earlier.
            result.horizontal_offset = v as i32;
        }

        if let Some(v) = kv.get(b'V') {
            // We can bitcast here because of how we parse it earlier.
            result.vertical_offset = v as i32;
        }

        Ok(result)
    }
}

/// Where the cursor moves after a display command.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CursorMovement {
    /// 0
    #[default]
    After,
    /// 1
    None,
}

/// Control data for loading an animation frame (a=f).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AnimationFrameLoading {
    /// Frame data is transmitted exactly like image data, so an a=f
    /// command carries a full set of transmission keys: medium (t),
    /// format (f), the frame rectangle size (s/v), chunking (m), etc.
    /// The image id/number here identify the (existing) image the
    /// frame belongs to.
    pub transmission: Transmission,

    /// The left/top edge (pixels) of the rectangle within the frame
    /// that the transmitted data updates.
    ///
    /// x
    pub x: u32,
    /// y
    pub y: u32,

    /// The 1-based frame number whose pixels serve as the base canvas
    /// for a newly created frame. Zero means no base frame: the
    /// canvas is filled with `background` instead.
    ///
    /// c
    pub create_frame: u32,

    /// The 1-based frame number of an existing frame to edit. Zero
    /// (or any value past the next frame number) creates a new frame.
    ///
    /// r
    pub edit_frame: u32,

    /// The gap in milliseconds before the next frame is shown. For
    /// new frames, zero selects the default gap and a negative value
    /// creates a gapless (never displayed) frame. For edits, zero
    /// leaves the gap unchanged.
    ///
    /// z
    pub gap_ms: i32,

    /// X
    pub composition_mode: CompositionMode,
    /// Y
    pub background: Background,
}

impl AnimationFrameLoading {
    fn parse(kv: &Kv) -> Result<Self, ParseError> {
        let mut result = Self {
            transmission: Transmission::parse(kv)?,
            ..Self::default()
        };

        if let Some(v) = kv.get(b'x') {
            result.x = v;
        }

        if let Some(v) = kv.get(b'y') {
            result.y = v;
        }

        if let Some(v) = kv.get(b'c') {
            result.create_frame = v;
        }

        if let Some(v) = kv.get(b'r') {
            result.edit_frame = v;
        }

        if let Some(v) = kv.get(b'z') {
            // 'z' is one of the keys Parser::finish_value parses as an
            // i32, so the u32 in the KV table is the bit pattern of
            // that i32 and this reconstructs it exactly.
            result.gap_ms = v as i32;
        }

        // Tested only against 1 like Kitty.
        if let Some(v) = kv.get(b'X') {
            result.composition_mode = if v == 1 {
                CompositionMode::Overwrite
            } else {
                CompositionMode::AlphaBlend
            };
        }

        if let Some(v) = kv.get(b'Y') {
            result.background = Background::from_bits(v);
        }

        Ok(result)
    }
}

/// The canvas background color as a 32-bit RGBA value where R is the most
/// significant byte (0xRRGGBBAA), e.g. `Y=4278190335` (0xff0000ff) is opaque
/// red. The fields are laid out in little-endian bit order, so the field order
/// is reversed from the byte order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Background {
    pub a: u8,
    pub b: u8,
    pub g: u8,
    pub r: u8,
}

impl Background {
    /// Reconstruct the background from its raw bit pattern.
    pub const fn from_bits(bits: u32) -> Self {
        Self {
            a: bits as u8,
            b: (bits >> 8) as u8,
            g: (bits >> 16) as u8,
            r: (bits >> 24) as u8,
        }
    }

    /// The raw bit pattern of this background.
    pub const fn to_bits(self) -> u32 {
        (self.a as u32) | ((self.b as u32) << 8) | ((self.g as u32) << 16) | ((self.r as u32) << 24)
    }
}

/// Control data for composing an animation frame (a=c).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AnimationFrameComposition {
    /// i
    pub image_id: u32,
    /// I
    pub image_number: u32,
    /// p
    pub placement_id: u32,

    /// The 1-based frame number being edited (the destination).
    ///
    /// c
    pub dest_frame: u32,

    /// The 1-based frame number whose pixels are composed onto the
    /// destination (the source).
    ///
    /// r
    pub source_frame: u32,

    /// The left/top edge (pixels) of the destination rectangle.
    ///
    /// x
    pub x: u32,
    /// y
    pub y: u32,

    /// The size of the rectangle to compose. Zero selects the full
    /// image width/height.
    ///
    /// w
    pub width: u32,
    /// h
    pub height: u32,

    /// The left/top edge (pixels) of the source rectangle.
    ///
    /// X
    pub left_edge: u32,
    /// Y
    pub top_edge: u32,

    /// C
    pub composition_mode: CompositionMode,
}

impl AnimationFrameComposition {
    /// Cannot fail: every key is stored as parsed, with no range validation
    /// (Kitty range-checks these while handling the command).
    fn parse(kv: &Kv) -> Self {
        let mut result = Self::default();

        if let Some(v) = kv.get(b'i') {
            result.image_id = v;
        }

        if let Some(v) = kv.get(b'I') {
            result.image_number = v;
        }

        if let Some(v) = kv.get(b'p') {
            result.placement_id = v;
        }

        if let Some(v) = kv.get(b'c') {
            result.dest_frame = v;
        }

        if let Some(v) = kv.get(b'r') {
            result.source_frame = v;
        }

        if let Some(v) = kv.get(b'x') {
            result.x = v;
        }

        if let Some(v) = kv.get(b'y') {
            result.y = v;
        }

        if let Some(v) = kv.get(b'w') {
            result.width = v;
        }

        if let Some(v) = kv.get(b'h') {
            result.height = v;
        }

        if let Some(v) = kv.get(b'X') {
            result.left_edge = v;
        }

        if let Some(v) = kv.get(b'Y') {
            result.top_edge = v;
        }

        if let Some(v) = kv.get(b'C') {
            // Kitty tests this against zero for compose so any non-zero
            // overwrites.
            result.composition_mode = if v == 0 {
                CompositionMode::AlphaBlend
            } else {
                CompositionMode::Overwrite
            };
        }

        result
    }
}

/// Control data for an animation control command (a=a).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AnimationControl {
    /// i
    pub image_id: u32,
    /// I
    pub image_number: u32,
    /// p
    pub placement_id: u32,
    /// s
    pub action: AnimationAction,

    /// The 1-based frame number whose gap is set from gap_ms.
    ///
    /// r
    pub frame: u32,

    /// The new gap for `frame` in milliseconds. Zero is ignored and a
    /// negative value makes the frame gapless.
    ///
    /// z
    pub gap_ms: i32,

    /// The 1-based frame number to make current (client-driven
    /// animation). Zero is ignored.
    ///
    /// c
    pub current_frame: u32,

    /// The loop count: zero is ignored, 1 loops forever, and any
    /// larger value plays that many minus one loops.
    ///
    /// v
    pub loops: u32,
}

impl AnimationControl {
    /// Cannot fail: every key is stored as parsed. Out-of-range values
    /// (frame numbers, states) are silently ignored during execution,
    /// matching Kitty.
    fn parse(kv: &Kv) -> Self {
        let mut result = Self::default();

        if let Some(v) = kv.get(b'i') {
            result.image_id = v;
        }

        if let Some(v) = kv.get(b'I') {
            result.image_number = v;
        }

        if let Some(v) = kv.get(b'p') {
            result.placement_id = v;
        }

        if let Some(v) = kv.get(b's') {
            // Kitty ignores values it doesn't know, leaving the animation
            // state untouched, which is what `Invalid` means here.
            result.action = match v {
                1 => AnimationAction::Stop,
                2 => AnimationAction::RunWait,
                3 => AnimationAction::Run,
                _ => AnimationAction::Invalid,
            };
        }

        if let Some(v) = kv.get(b'r') {
            result.frame = v;
        }

        if let Some(v) = kv.get(b'z') {
            // 'z' is one of the keys Parser::finish_value parses as an
            // i32, so the u32 in the KV table is the bit pattern of
            // that i32 and this reconstructs it exactly.
            result.gap_ms = v as i32;
        }

        if let Some(v) = kv.get(b'c') {
            result.current_frame = v;
        }

        if let Some(v) = kv.get(b'v') {
            result.loops = v;
        }

        result
    }
}

/// The action requested by an animation control command.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AnimationAction {
    /// 0
    #[default]
    Invalid,
    /// 1
    Stop,
    /// 2
    RunWait,
    /// 3
    Run,
}

/// Delete control data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Delete {
    /// i
    pub image_id: u32,
    /// I
    pub image_number: u32,
    /// p
    pub placement_id: u32,
    pub action: DeleteAction,
}

impl Delete {
    fn parse(kv: &Kv) -> Result<Self, ParseError> {
        Ok(Self {
            image_id: kv.get(b'i').unwrap_or(0),
            image_number: kv.get(b'I').unwrap_or(0),
            placement_id: kv.get(b'p').unwrap_or(0),
            action: DeleteAction::parse(kv)?,
        })
    }
}

/// The selection strategy for a delete command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeleteAction {
    /// a/A
    All { delete: bool },

    /// i/I
    Id {
        delete: bool,
        image_id: u32,
        placement_id: u32,
    },

    /// n/N
    Newest {
        delete: bool,
        image_number: u32,
        placement_id: u32,
    },

    /// c/C
    IntersectCursor { delete: bool },

    /// f/F
    AnimationFrames(AnimationFrames),

    /// p/P
    IntersectCell { delete: bool, x: u32, y: u32 },

    /// q/Q
    IntersectCellZ {
        delete: bool,
        x: u32,
        y: u32,
        z: i32,
    },

    /// r/R
    Range { delete: bool, first: u32, last: u32 },

    /// x/X
    Column { delete: bool, x: u32 },

    /// y/Y
    Row { delete: bool, y: u32 },

    /// z/Z
    Z { delete: bool, z: i32 },
}

impl DeleteAction {
    fn parse(kv: &Kv) -> Result<Self, ParseError> {
        let what = match kv.get(b'd') {
            Some(value) => u8::try_from(value).map_err(|_| ParseError::InvalidFormat)?,
            None => b'a',
        };

        Ok(match what {
            b'a' | b'A' => Self::All {
                delete: what == b'A',
            },

            b'i' | b'I' => Self::Id {
                delete: what == b'I',
                image_id: kv.get(b'i').unwrap_or(0),
                placement_id: kv.get(b'p').unwrap_or(0),
            },

            b'n' | b'N' => Self::Newest {
                delete: what == b'N',
                image_number: kv.get(b'I').unwrap_or(0),
                placement_id: kv.get(b'p').unwrap_or(0),
            },

            b'c' | b'C' => Self::IntersectCursor {
                delete: what == b'C',
            },

            b'f' | b'F' => Self::AnimationFrames(AnimationFrames {
                delete: what == b'F',
                image_id: kv.get(b'i').unwrap_or(0),
                image_number: kv.get(b'I').unwrap_or(0),
                frame: kv.get(b'r').unwrap_or(0),
            }),

            b'p' | b'P' => Self::IntersectCell {
                delete: what == b'P',
                x: kv.get(b'x').unwrap_or(0),
                y: kv.get(b'y').unwrap_or(0),
            },

            b'q' | b'Q' => Self::IntersectCellZ {
                delete: what == b'Q',
                x: kv.get(b'x').unwrap_or(0),
                y: kv.get(b'y').unwrap_or(0),
                // We can bitcast here because of how we parse it earlier.
                z: kv.get(b'z').unwrap_or(0) as i32,
            },

            // Both bounds default to zero when omitted and no validation is
            // performed; an inverted or zero range simply matches no images.
            b'r' | b'R' => Self::Range {
                delete: what == b'R',
                first: kv.get(b'x').unwrap_or(0),
                last: kv.get(b'y').unwrap_or(0),
            },

            b'x' | b'X' => Self::Column {
                delete: what == b'X',
                x: kv.get(b'x').unwrap_or(0),
            },

            b'y' | b'Y' => Self::Row {
                delete: what == b'Y',
                y: kv.get(b'y').unwrap_or(0),
            },

            b'z' | b'Z' => Self::Z {
                delete: what == b'Z',
                // We can bitcast here because of how we parse it earlier.
                z: kv.get(b'z').unwrap_or(0) as i32,
            },

            _ => return Err(ParseError::InvalidFormat),
        })
    }
}

/// Animation frame deletion selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AnimationFrames {
    pub delete: bool,
    /// i
    pub image_id: u32,
    /// I
    pub image_number: u32,
    /// r
    pub frame: u32,
}

/// How frame pixels are combined.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CompositionMode {
    /// 0
    #[default]
    AlphaBlend,
    /// 1
    Overwrite,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transmission_command() {
        let mut p = Parser::new(1024 * 1024);
        for &c in b"f=24,s=10,v=20" {
            p.feed(c).unwrap();
        }
        let command = p.complete().unwrap();

        let Control::Transmit(v) = &command.control else {
            panic!("expected transmit command");
        };
        assert_eq!(Format::Rgb, v.format);
        assert_eq!(10, v.width);
        assert_eq!(20, v.height);
        assert!(!v.usage.transient());
    }

    #[test]
    fn transmission_command_with_transient_hint() {
        let mut p = Parser::new(1024 * 1024);
        for &c in b"f=24,s=10,v=20,N=1" {
            p.feed(c).unwrap();
        }
        let command = p.complete().unwrap();

        let Control::Transmit(v) = &command.control else {
            panic!("expected transmit command");
        };
        assert_eq!(Format::Rgb, v.format);
        assert_eq!(10, v.width);
        assert_eq!(20, v.height);
        assert!(v.usage.transient());
    }

    #[test]
    fn feed_slice_matches_per_byte_feed() {
        let input = b"f=24,s=10,v=20;aGVsbG8gd29ybGQ=";

        let mut p1 = Parser::new(1024 * 1024);
        for &c in input {
            p1.feed(c).unwrap();
        }
        let c1 = p1.complete().unwrap();

        let mut p2 = Parser::new(1024 * 1024);
        p2.feed_slice(input).unwrap();
        let c2 = p2.complete().unwrap();

        assert!(matches!(&c1.control, Control::Transmit(_)));
        assert!(matches!(&c2.control, Control::Transmit(_)));
        assert_eq!(c1.data, c2.data);
    }

    #[test]
    fn feed_slice_across_slice_boundaries() {
        let mut p = Parser::new(1024 * 1024);

        p.feed_slice(b"f=24,s=10").unwrap();
        p.feed_slice(b",v=20;aGVsbG8g").unwrap();
        p.feed_slice(b"d29ybGQ=").unwrap();
        let command = p.complete().unwrap();

        assert!(matches!(&command.control, Control::Transmit(_)));

        // The payload is base64-decoded on completion.
        assert_eq!(command.data.as_slice(), b"hello world");
    }

    #[test]
    fn feed_slice_respects_max_bytes() {
        let mut p = Parser::new(4);

        p.feed_slice(b"f=24;ab").unwrap();
        assert!(matches!(p.feed_slice(b"cde"), Err(ParseError::OutOfMemory)));
    }

    #[test]
    fn transmission_ignores_m_if_medium_is_not_direct() {
        let mut p = Parser::new(1024 * 1024);
        for &c in b"a=t,t=t,m=1" {
            p.feed(c).unwrap();
        }
        let command = p.complete().unwrap();

        let Control::Transmit(v) = &command.control else {
            panic!("expected transmit command");
        };
        assert_eq!(Medium::TemporaryFile, v.medium);
        assert!(!v.more_chunks);
    }

    #[test]
    fn transmission_respects_m_if_medium_is_direct() {
        let mut p = Parser::new(1024 * 1024);
        for &c in b"a=t,t=d,m=1" {
            p.feed(c).unwrap();
        }
        let command = p.complete().unwrap();

        let Control::Transmit(v) = &command.control else {
            panic!("expected transmit command");
        };
        assert_eq!(Medium::Direct, v.medium);
        assert!(v.more_chunks);
    }

    #[test]
    fn query_command() {
        let mut p = Parser::new(1024 * 1024);
        for &c in b"i=31,s=1,v=1,a=q,t=d,f=24;QUFBQQ" {
            p.feed(c).unwrap();
        }
        let command = p.complete().unwrap();

        let Control::Query(v) = &command.control else {
            panic!("expected query command");
        };
        assert_eq!(Medium::Direct, v.medium);
        assert_eq!(1, v.width);
        assert_eq!(1, v.height);
        assert_eq!(31, v.image_id);
        assert_eq!(command.data.as_slice(), b"AAAA");
    }

    #[test]
    fn display_command() {
        let mut p = Parser::new(1024 * 1024);
        for &c in b"a=p,U=1,i=31,c=80,r=120" {
            p.feed(c).unwrap();
        }
        let command = p.complete().unwrap();

        let Control::Display(v) = &command.control else {
            panic!("expected display command");
        };
        assert_eq!(80, v.columns);
        assert_eq!(120, v.rows);
        assert_eq!(31, v.image_id);
    }

    #[test]
    fn delete_command() {
        let mut p = Parser::new(1024 * 1024);
        for &c in b"a=d,d=p,x=3,y=4" {
            p.feed(c).unwrap();
        }
        let command = p.complete().unwrap();

        let Control::Delete(v) = &command.control else {
            panic!("expected delete command");
        };
        let DeleteAction::IntersectCell { delete, x, y } = v.action else {
            panic!("expected intersect_cell action");
        };
        assert!(!delete);
        assert_eq!(3, x);
        assert_eq!(4, y);
    }

    #[test]
    fn no_control_data() {
        let mut p = Parser::new(1024 * 1024);
        for &c in b";QUFBQQ" {
            p.feed(c).unwrap();
        }
        let command = p.complete().unwrap();

        assert!(matches!(&command.control, Control::Transmit(_)));
        assert_eq!(command.data.as_slice(), b"AAAA");
    }

    #[test]
    fn ignore_unknown_keys_long() {
        let mut p = Parser::new(1024 * 1024);
        for &c in b"f=24,s=10,v=20,hello=world" {
            p.feed(c).unwrap();
        }
        let command = p.complete().unwrap();

        let Control::Transmit(v) = &command.control else {
            panic!("expected transmit command");
        };
        assert_eq!(Format::Rgb, v.format);
        assert_eq!(10, v.width);
        assert_eq!(20, v.height);
    }

    #[test]
    fn ignore_unknown_keys_non_letter() {
        let mut p = Parser::new(1024 * 1024);
        for &c in b"f=24,s=10,v=20,!=1" {
            p.feed(c).unwrap();
        }
        let command = p.complete().unwrap();

        let Control::Transmit(v) = &command.control else {
            panic!("expected transmit command");
        };
        assert_eq!(Format::Rgb, v.format);
        assert_eq!(10, v.width);
        assert_eq!(20, v.height);
    }

    #[test]
    fn ignore_very_long_values() {
        let mut p = Parser::new(1024 * 1024);
        for &c in b"f=24,s=10,v=2000000000000000000000000000000000000000" {
            p.feed(c).unwrap();
        }
        let command = p.complete().unwrap();

        let Control::Transmit(v) = &command.control else {
            panic!("expected transmit command");
        };
        assert_eq!(Format::Rgb, v.format);
        assert_eq!(10, v.width);
        assert_eq!(0, v.height);
    }

    #[test]
    fn ensure_very_large_negative_values_dont_get_skipped() {
        let mut p = Parser::new(1024 * 1024);
        for &c in b"a=p,i=1,z=-2000000000" {
            p.feed(c).unwrap();
        }
        let command = p.complete().unwrap();

        let Control::Display(v) = &command.control else {
            panic!("expected display command");
        };
        assert_eq!(1, v.image_id);
        assert_eq!(-2000000000, v.z);
    }

    #[test]
    fn ensure_proper_overflow_error_for_u32() {
        let mut p = Parser::new(1024 * 1024);
        for &c in b"a=p,i=10000000000" {
            p.feed(c).unwrap();
        }
        assert!(matches!(p.complete(), Err(ParseError::Overflow)));
    }

    #[test]
    fn ensure_proper_overflow_error_for_i32() {
        let mut p = Parser::new(1024 * 1024);
        for &c in b"a=p,i=1,z=-9999999999" {
            p.feed(c).unwrap();
        }
        assert!(matches!(p.complete(), Err(ParseError::Overflow)));
    }

    #[test]
    fn all_i32_values() {
        {
            // 'z' (usually z-axis values)
            let mut p = Parser::new(1024 * 1024);
            for &c in b"a=p,i=1,z=-1" {
                p.feed(c).unwrap();
            }
            let command = p.complete().unwrap();

            let Control::Display(v) = &command.control else {
                panic!("expected display command");
            };
            assert_eq!(1, v.image_id);
            assert_eq!(-1, v.z);
        }

        {
            // 'H' (relative placement, horizontal offset)
            let mut p = Parser::new(1024 * 1024);
            for &c in b"a=p,i=1,H=-1" {
                p.feed(c).unwrap();
            }
            let command = p.complete().unwrap();

            let Control::Display(v) = &command.control else {
                panic!("expected display command");
            };
            assert_eq!(1, v.image_id);
            assert_eq!(-1, v.horizontal_offset);
        }

        {
            // 'V' (relative placement, vertical offset)
            let mut p = Parser::new(1024 * 1024);
            for &c in b"a=p,i=1,V=-1" {
                p.feed(c).unwrap();
            }
            let command = p.complete().unwrap();

            let Control::Display(v) = &command.control else {
                panic!("expected display command");
            };
            assert_eq!(1, v.image_id);
            assert_eq!(-1, v.vertical_offset);
        }
    }

    fn encode_response(response: &Response) -> String {
        let mut out = String::new();
        response.encode(&mut out).unwrap();
        out
    }

    #[test]
    fn response_encode_nothing_without_id_or_image_number() {
        assert_eq!("", encode_response(&Response::default()));
    }

    #[test]
    fn response_encode_with_only_image_id() {
        let r = Response {
            id: 4,
            ..Response::default()
        };
        assert_eq!("\x1b_Gi=4;OK\x1b\\", encode_response(&r));
    }

    #[test]
    fn response_encode_with_only_image_number() {
        let r = Response {
            image_number: 4,
            ..Response::default()
        };
        assert_eq!("\x1b_GI=4;OK\x1b\\", encode_response(&r));
    }

    #[test]
    fn response_encode_with_image_id_and_number() {
        let r = Response {
            id: 12,
            image_number: 4,
            ..Response::default()
        };
        assert_eq!("\x1b_Gi=12,I=4;OK\x1b\\", encode_response(&r));
    }

    #[test]
    fn delete_range_command_1() {
        let mut p = Parser::new(1024 * 1024);
        for &c in b"a=d,d=r,x=3,y=4" {
            p.feed(c).unwrap();
        }
        let command = p.complete().unwrap();

        let Control::Delete(v) = &command.control else {
            panic!("expected delete command");
        };
        let DeleteAction::Range {
            delete,
            first,
            last,
        } = v.action
        else {
            panic!("expected range action");
        };
        assert!(!delete);
        assert_eq!(3, first);
        assert_eq!(4, last);
    }

    #[test]
    fn delete_range_command_2() {
        let mut p = Parser::new(1024 * 1024);
        for &c in b"a=d,d=R,x=5,y=11" {
            p.feed(c).unwrap();
        }
        let command = p.complete().unwrap();

        let Control::Delete(v) = &command.control else {
            panic!("expected delete command");
        };
        let DeleteAction::Range {
            delete,
            first,
            last,
        } = v.action
        else {
            panic!("expected range action");
        };
        assert!(delete);
        assert_eq!(5, first);
        assert_eq!(11, last);
    }

    #[test]
    fn delete_range_command_3() {
        // An inverted range is accepted; it simply matches no images. This
        // matches kitty, which does no validation and filters with
        // `x <= image_id <= y`.
        let mut p = Parser::new(1024 * 1024);
        for &c in b"a=d,d=R,x=5,y=4" {
            p.feed(c).unwrap();
        }
        let command = p.complete().unwrap();

        let Control::Delete(v) = &command.control else {
            panic!("expected delete command");
        };
        let DeleteAction::Range {
            delete,
            first,
            last,
        } = v.action
        else {
            panic!("expected range action");
        };
        assert!(delete);
        assert_eq!(5, first);
        assert_eq!(4, last);
    }

    #[test]
    fn delete_range_command_4() {
        // An omitted upper bound defaults to zero, which matches no images
        // since image IDs are always non-zero.
        let mut p = Parser::new(1024 * 1024);
        for &c in b"a=d,d=R,x=5" {
            p.feed(c).unwrap();
        }
        let command = p.complete().unwrap();

        let Control::Delete(v) = &command.control else {
            panic!("expected delete command");
        };
        let DeleteAction::Range {
            delete,
            first,
            last,
        } = v.action
        else {
            panic!("expected range action");
        };
        assert!(delete);
        assert_eq!(5, first);
        assert_eq!(0, last);
    }

    #[test]
    fn delete_range_command_5() {
        let mut p = Parser::new(1024 * 1024);
        for &c in b"a=d,d=R,y=5" {
            p.feed(c).unwrap();
        }
        let command = p.complete().unwrap();

        let Control::Delete(v) = &command.control else {
            panic!("expected delete command");
        };
        let DeleteAction::Range {
            delete,
            first,
            last,
        } = v.action
        else {
            panic!("expected range action");
        };
        assert!(delete);
        assert_eq!(0, first);
        assert_eq!(5, last);
    }

    #[test]
    fn delete_range_command_6() {
        // Both bounds omitted defaults to the empty range [0, 0].
        let mut p = Parser::new(1024 * 1024);
        for &c in b"a=d,d=r" {
            p.feed(c).unwrap();
        }
        let command = p.complete().unwrap();

        let Control::Delete(v) = &command.control else {
            panic!("expected delete command");
        };
        let DeleteAction::Range {
            delete,
            first,
            last,
        } = v.action
        else {
            panic!("expected range action");
        };
        assert!(!delete);
        assert_eq!(0, first);
        assert_eq!(0, last);
    }

    // Kitty range-checks non-flag keys while handling the command, not while
    // parsing, so a bad value never drops the command (which would make a
    // response impossible even when the client gave an id). The flag keys
    // "a", "d", "t" and "o" are the exception.

    #[test]
    fn unknown_format_value_is_deferred_to_execution() {
        let command = Parser::parse_string(b"a=t,f=42,i=31,s=1,v=1").unwrap();

        let Control::Transmit(v) = &command.control else {
            panic!("expected transmit command");
        };
        assert!(v.format_unknown);
        assert_eq!(31, v.image_id);
    }

    #[test]
    fn zero_format_value_is_rgba() {
        let command = Parser::parse_string(b"a=t,f=0,i=31,s=1,v=1").unwrap();

        let Control::Transmit(v) = &command.control else {
            panic!("expected transmit command");
        };
        assert!(!v.format_unknown);
        assert_eq!(Format::Rgba, v.format);
    }

    #[test]
    fn known_format_values_are_not_unknown() {
        let cases: &[(&[u8], Format)] = &[
            (b"f=24", Format::Rgb),
            (b"f=32", Format::Rgba),
            (b"f=100", Format::Png),
        ];

        for &(input, format) in cases {
            let command = Parser::parse_string(input).unwrap();

            let Control::Transmit(v) = &command.control else {
                panic!("expected transmit command");
            };
            assert!(!v.format_unknown);
            assert_eq!(format, v.format);
        }
    }

    #[test]
    fn quiet_value_above_two_suppresses_all_responses() {
        let command = Parser::parse_string(b"a=t,q=3,i=31,s=1,v=1").unwrap();

        assert_eq!(Quiet::Failures, command.quiet);
    }

    #[test]
    fn cursor_movement_value_above_one_moves_the_cursor() {
        let command = Parser::parse_string(b"a=p,i=31,C=2").unwrap();

        let Control::Display(v) = &command.control else {
            panic!("expected display command");
        };
        assert_eq!(CursorMovement::After, v.cursor_movement);
    }

    #[test]
    fn virtual_placement_value_above_one_is_virtual() {
        let command = Parser::parse_string(b"a=p,i=31,U=2").unwrap();

        let Control::Display(v) = &command.control else {
            panic!("expected display command");
        };
        assert!(v.virtual_placement);
    }

    #[test]
    fn animation_frame_composition_value_above_one_alpha_blends() {
        let command = Parser::parse_string(b"a=f,i=31,X=2").unwrap();

        let Control::TransmitAnimationFrame(v) = &command.control else {
            panic!("expected transmit animation frame command");
        };
        assert_eq!(CompositionMode::AlphaBlend, v.composition_mode);
    }

    #[test]
    fn animation_compose_value_above_one_overwrites() {
        let command = Parser::parse_string(b"a=c,i=31,C=2").unwrap();

        let Control::ComposeAnimation(v) = &command.control else {
            panic!("expected compose animation command");
        };
        assert_eq!(CompositionMode::Overwrite, v.composition_mode);
    }

    #[test]
    fn animation_control_action_above_three_is_ignored() {
        let command = Parser::parse_string(b"a=a,i=31,s=4").unwrap();

        let Control::ControlAnimation(v) = &command.control else {
            panic!("expected control animation command");
        };
        assert_eq!(AnimationAction::Invalid, v.action);
    }

    #[test]
    fn unknown_flag_key_values_still_fail_parsing() {
        // Kitty rejects these while parsing too. See gen/apc_parsers.py.
        let inputs: &[&[u8]] = &[
            b"a=z,i=31",     // action
            b"a=d,d=w,i=31", // delete action
            b"a=t,t=q,i=31", // transmission medium
            b"a=t,o=q,i=31", // compression
        ];

        for &input in inputs {
            assert!(matches!(
                Parser::parse_string(input),
                Err(ParseError::InvalidFormat)
            ));
        }
    }
}
