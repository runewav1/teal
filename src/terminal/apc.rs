//! APC (Application Program Command) support.
//!
//! This module is a Rust port of the `apc` directory from
//! [ghostty-org/ghostty](https://github.com/ghostty-org/ghostty/tree/main/src/terminal/apc)
//! as of commit `3f2fe1472882349ca140a83deca150573a7018fb`.
//!
//! The Glyph Protocol parser lives in [`glyph`]; the Kitty graphics parser is
//! reused from [`crate::terminal::kitty::graphics_command`].
//!
//! [`Handler`] is the APC command dispatcher. Its start/feed/end methods are
//! meant to be called from a terminal stream's APC start, put, and successful
//! end handling, respectively; use [`Handler::cancel`] when a string is
//! aborted. It recognizes Kitty graphics commands (identified by a leading
//! `G`) and Glyph Protocol commands (identified by `25a1;`), and can
//! optionally retain unrecognized APC payloads.
//!
//! # Divergence from Ghostty
//!
//! * There is no allocator parameter. Parsers and returned commands own their
//!   bytes in [`Vec`]s and release them on drop; `deinit` methods exist for
//!   parity and reset captured state.
//! * Kitty graphics and Glyph Protocol support are always compiled in, so
//!   protocol recognition has no build-option checks.
//!   [`ProtocolSet::default`] enables both protocols.
//! * Parser errors are not logged. The protocol parser is dropped and the
//!   sequence moves to [`State::Ignore`], matching the upstream transitions.
//! * [`UnknownBuilder`] keeps upstream retention and truncation rules, but
//!   cannot model allocation failure because allocation failure panics in
//!   Rust.

use std::mem;

use crate::terminal::kitty::graphics_command::{Command as KittyCommand, Parser as KittyParser};

pub mod glyph;

pub use glyph::{CommandParser, Glossary, Request, Response, execute};

/// APC identifier for the Glyph Protocol.
const GLYPH_IDENTIFIER: &[u8] = glyph::IDENTIFIER.as_bytes();
const GLYPH_IDENTIFIER_LEN: usize = GLYPH_IDENTIFIER.len();

/// APC command handler. This should be hooked into a terminal stream handler.
///
/// [`start`](Self::start), [`feed`](Self::feed), and [`end`](Self::end) are
/// meant to be called from the terminal stream's APC start, put, and end
/// functions, respectively.
#[derive(Debug)]
pub struct Handler {
    /// Current state of the state machine.
    pub state: State,

    /// Maximum content bytes retained for unsupported APC identifiers. Zero
    /// drops and ignores unknown APC values.
    pub unknown_max_bytes: usize,

    /// Maximum bytes each APC protocol can buffer. This prevents malicious
    /// input from causing us to allocate too much memory.
    pub max_bytes: MaxBytes,

    /// Protocols recognized by this APC handler. When a protocol is absent,
    /// matching APC sequences are ignored and are not reported as unknown.
    pub enabled: ProtocolSet,
}

impl Default for Handler {
    fn default() -> Self {
        Self {
            state: State::Inactive,
            unknown_max_bytes: 0,
            max_bytes: MaxBytes::default(),
            enabled: ProtocolSet::default(),
        }
    }
}

impl Handler {
    /// Create an inactive handler with default limits.
    pub fn new() -> Self {
        Self::default()
    }

    /// Release any state held by the handler.
    ///
    /// In Rust the parser allocations are released as the old state is
    /// dropped; this method is retained for parity and leaves the handler
    /// inactive.
    pub fn deinit(&mut self) {
        self.cancel();
    }

    /// Drop the pending APC without finalizing it.
    pub fn cancel(&mut self) {
        self.state.deinit();
    }

    /// Begin a new APC command.
    pub fn start(&mut self) {
        self.state.deinit();
        self.state = State::Identify(Identify::default());
    }

    /// Enable or disable APC protocol recognition for future APC sequences.
    /// This does not affect any APC command already being parsed.
    pub const fn enable(&mut self, protocol: Protocol, enabled: bool) {
        self.enabled.set(protocol, enabled);
    }

    /// Feed a single byte to the handler.
    pub fn feed(&mut self, byte: u8) {
        // Identification consumes at most a few bytes, but calling back into
        // `feed_identify` keeps the borrow of `self.state` short.
        if matches!(self.state, State::Identify(_)) {
            self.feed_identify(byte);
            return;
        }

        match &mut self.state {
            State::Inactive => unreachable!(),

            // We're ignoring this APC command, likely because we don't
            // recognize it so there is no need to store the data in memory.
            State::Ignore => {}

            // Unsupported APC content is retained only when enabled.
            State::Unknown(unknown) => unknown.append(&[byte]),

            State::Identify(_) => unreachable!(),

            State::Kitty(parser) => {
                let failed = parser.feed(byte).is_err();
                if failed {
                    // Dropping the parser releases its allocations.
                    self.state = State::Ignore;
                }
            }

            State::Glyph(parser) => {
                let failed = parser.feed(byte).is_err();
                if failed {
                    // Dropping the parser releases its allocations.
                    self.state = State::Ignore;
                }
            }
        }
    }

    /// Identify the APC protocol from the buffered identifier.
    fn feed_identify(&mut self, byte: u8) {
        /// Result of examining one identification byte.
        enum Next {
            /// Keep identifying.
            None,

            /// Start the Kitty graphics protocol.
            Kitty,

            /// Start the Glyph Protocol.
            Glyph,

            /// Move to bounded unknown capture with this prefix and optional
            /// suffix byte.
            Unknown {
                prefix: [u8; GLYPH_IDENTIFIER_LEN],
                len: usize,
                suffix: Option<u8>,
            },
        }

        let unknown_max_bytes = self.unknown_max_bytes;
        let next = {
            let State::Identify(identify) = &mut self.state else {
                unreachable!()
            };

            // Kitty graphics is detected immediately on the `G` byte, since
            // commands begin immediately after with no termination character
            // after the 'G'.
            if identify.len == 0 && byte == b'G' {
                Next::Kitty
            } else if byte == b';' {
                let len = usize::from(identify.len);
                let prefix = identify.buf;
                if &prefix[..len] == GLYPH_IDENTIFIER {
                    Next::Glyph
                } else {
                    Next::Unknown {
                        prefix,
                        len,
                        suffix: Some(byte),
                    }
                }
            } else if usize::from(identify.len) >= GLYPH_IDENTIFIER_LEN {
                // We're out of identification space, so the identifier is
                // unsupported.
                Next::Unknown {
                    prefix: identify.buf,
                    len: GLYPH_IDENTIFIER_LEN,
                    suffix: Some(byte),
                }
            } else {
                let expected_idx = usize::from(identify.len);
                identify.buf[expected_idx] = byte;
                identify.len += 1;

                // Once the buffered input is no longer a prefix of a known
                // protocol, it is an unsupported identifier.
                if unknown_max_bytes > 0 && byte != GLYPH_IDENTIFIER[expected_idx] {
                    Next::Unknown {
                        prefix: identify.buf,
                        len: expected_idx + 1,
                        suffix: None,
                    }
                } else {
                    Next::None
                }
            }
        };

        match next {
            Next::None => {}

            Next::Kitty => {
                self.state = if self.enabled.contains(Protocol::Kitty) {
                    // Box the parser to keep `State` (and therefore `Handler`)
                    // small; its control table alone is larger than every other
                    // state variant.
                    State::Kitty(Box::new(KittyParser::new(
                        self.max_bytes.get(Protocol::Kitty),
                    )))
                } else {
                    State::Ignore
                };
            }

            Next::Glyph => {
                self.state = if self.enabled.contains(Protocol::Glyph) {
                    State::Glyph(glyph::CommandParser::new(
                        self.max_bytes.get(Protocol::Glyph),
                    ))
                } else {
                    State::Ignore
                };
            }

            Next::Unknown {
                prefix,
                len,
                suffix,
            } => match suffix {
                Some(byte) => self.begin_unknown(&prefix[..len], &[byte]),
                None => self.begin_unknown(&prefix[..len], &[]),
            },
        }
    }

    /// Transition from protocol identification to bounded unknown capture.
    fn begin_unknown(&mut self, prefix: &[u8], suffix: &[u8]) {
        if self.unknown_max_bytes == 0 {
            self.state = State::Ignore;
            return;
        }

        // Build the replacement before overwriting identify because the
        // prefix describes that state.
        let mut unknown = UnknownBuilder::new(self.unknown_max_bytes);
        unknown.append(prefix);
        unknown.append(suffix);
        self.state = State::Unknown(unknown);
    }

    /// Feed a slice of bytes to the handler.
    ///
    /// This is equivalent to calling [`feed`](Self::feed) for each byte in
    /// order, but protocol payload bytes are passed through in bulk so large
    /// payloads (for example Kitty graphics images) avoid per-byte dispatch
    /// overhead.
    pub fn feed_slice(&mut self, bytes: &[u8]) {
        let mut rem = bytes;
        while !rem.is_empty() {
            // Identification consumes at most a few bytes; step through them
            // one at a time until the state changes.
            if matches!(self.state, State::Identify(_)) {
                self.feed(rem[0]);
                rem = &rem[1..];
                continue;
            }

            match &mut self.state {
                State::Inactive => unreachable!(),

                // We're ignoring this APC command; drop the whole slice.
                State::Ignore => return,

                // We're capturing an unknown APC command, so store it.
                State::Unknown(unknown) => {
                    unknown.append(rem);
                    return;
                }

                State::Identify(_) => unreachable!(),

                State::Kitty(parser) => {
                    let failed = parser.feed_slice(rem).is_err();
                    if failed {
                        self.state = State::Ignore;
                    }
                    return;
                }

                State::Glyph(parser) => {
                    let failed = parser.feed_slice(rem).is_err();
                    if failed {
                        self.state = State::Ignore;
                    }
                    return;
                }
            }
        }
    }

    /// Complete the current APC after a successful terminator.
    ///
    /// Returns the parsed command, the retained unknown payload, or `None` for
    /// ignored and malformed sequences. The handler is left inactive. Use
    /// [`Handler::cancel`] instead when the string was aborted.
    pub fn end(&mut self) -> Option<Command> {
        let state = mem::replace(&mut self.state, State::Inactive);
        match state {
            State::Inactive => unreachable!(),
            State::Ignore | State::Identify(_) => None,
            State::Unknown(unknown) => Some(Command::Unknown(unknown.into_unknown())),
            State::Kitty(mut parser) => parser.complete().ok().map(Command::Kitty),
            State::Glyph(mut parser) => parser.complete().ok().map(Command::Glyph),
        }
    }
}

/// The APC handler state machine.
#[derive(Debug)]
pub enum State {
    /// We're not in the middle of an APC command yet.
    Inactive,

    /// We got an unrecognized APC sequence or the APC sequence we recognized
    /// became invalid. We're just dropping bytes.
    Ignore,

    /// We're waiting to identify the APC sequence.
    ///
    /// The rule is:
    ///
    /// * `G` - immediate transition to the Kitty graphics protocol.
    /// * Buffer up to `;`; the bytes before it dictate the protocol. If we
    ///   overflow then we're immediately invalid because we don't support
    ///   anything longer than this.
    Identify(Identify),

    /// Kitty graphics protocol.
    ///
    /// Boxed so the control-table-heavy parser does not enlarge every handler
    /// state.
    Kitty(Box<KittyParser>),

    /// Glyph Protocol.
    Glyph(glyph::CommandParser),

    /// An unsupported APC retained for the optional unknown callback.
    Unknown(UnknownBuilder),
}

impl State {
    /// Release any state held by the state machine.
    ///
    /// In Rust the parser allocations are released when the old state is
    /// dropped; this method is retained for parity.
    pub fn deinit(&mut self) {
        *self = Self::Inactive;
    }
}

/// Identification buffer for an APC protocol name.
#[derive(Debug, Clone, Copy, Default)]
pub struct Identify {
    /// Number of valid bytes in [`buf`](Self::buf).
    pub len: u8,

    /// Buffered identifier bytes. Bytes past `len` are unused.
    pub buf: [u8; GLYPH_IDENTIFIER_LEN],
}

/// Builder that accumulates bytes for an unidentified APC command when
/// unknown capture is enabled.
#[derive(Debug)]
pub struct UnknownBuilder {
    data: Vec<u8>,
    max_bytes: usize,
    truncated: bool,
}

impl UnknownBuilder {
    const fn new(max_bytes: usize) -> Self {
        Self {
            data: Vec::new(),
            max_bytes,
            truncated: false,
        }
    }

    /// Append bytes to the unknown capture.
    ///
    /// Bytes past the configured limit are dropped and flag the capture as
    /// truncated. This cannot fail; allocation failure panics in Rust, while
    /// upstream flags the capture as truncated.
    fn append(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }

        let current = self.data.len();
        let retained = bytes.len().min(self.max_bytes.saturating_sub(current));
        if retained < bytes.len() {
            self.truncated = true;
        }
        self.data.extend_from_slice(&bytes[..retained]);
    }

    /// Convert the current capture state to an [`Unknown`], moving ownership
    /// of the accumulated bytes.
    fn into_unknown(mut self) -> Unknown {
        Unknown {
            content: mem::take(&mut self.data),
            truncated: self.truncated,
        }
    }
}

/// An unsupported APC returned by [`Handler::end`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Unknown {
    /// Retained APC bytes, including the identifier and any `;` separator.
    pub content: Vec<u8>,

    /// True if the sequence exceeded the configured limit or memory was
    /// unavailable while reading it.
    pub truncated: bool,
}

impl Unknown {
    /// Release the retained content.
    ///
    /// Rust releases this on drop; this method is retained for parity.
    pub fn deinit(&mut self) {
        self.content = Vec::new();
        self.truncated = false;
    }
}

/// Possible APC command protocols.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Protocol {
    /// Kitty graphics protocol.
    Kitty,

    /// Glyph Protocol.
    Glyph,
}

impl Protocol {
    /// Returns the default maximum bytes for the given protocol.
    pub const fn default_max_bytes(self) -> usize {
        match self {
            // Kitty graphics payloads can be very large (for example full
            // images encoded as base64), so the default is set to 65 MiB.
            Self::Kitty => 65 * 1024 * 1024,

            // Glyph Protocol messages carry single glyf outlines which are
            // small, but base64 encoding inflates them. 1 MiB is generous for
            // any single simple-glyph record.
            Self::Glyph => 1024 * 1024,
        }
    }

    /// Return the largest default buffer limit across every APC protocol.
    ///
    /// Consumers that must retain any unfinished APC can derive their limit
    /// here instead of duplicating a particular protocol's current default.
    pub const fn max_default_bytes() -> usize {
        let kitty = Self::Kitty.default_max_bytes();
        let glyph = Self::Glyph.default_max_bytes();
        if glyph > kitty { glyph } else { kitty }
    }

    const fn bit(self) -> u8 {
        match self {
            Self::Kitty => 1,
            Self::Glyph => 1 << 1,
        }
    }
}

/// Per-protocol maximum buffered byte limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MaxBytes {
    kitty: usize,
    glyph: usize,
}

impl Default for MaxBytes {
    fn default() -> Self {
        Self::new()
    }
}

impl MaxBytes {
    /// Create limits using each protocol's default maximum.
    pub const fn new() -> Self {
        Self {
            kitty: Protocol::Kitty.default_max_bytes(),
            glyph: Protocol::Glyph.default_max_bytes(),
        }
    }

    /// Return the limit for one protocol.
    pub const fn get(self, protocol: Protocol) -> usize {
        match protocol {
            Protocol::Kitty => self.kitty,
            Protocol::Glyph => self.glyph,
        }
    }

    /// Set the limit for one protocol.
    pub const fn set(&mut self, protocol: Protocol, max_bytes: usize) {
        match protocol {
            Protocol::Kitty => self.kitty = max_bytes,
            Protocol::Glyph => self.glyph = max_bytes,
        }
    }

    /// Return these limits with one protocol's limit replaced.
    pub const fn with(mut self, protocol: Protocol, max_bytes: usize) -> Self {
        match protocol {
            Protocol::Kitty => self.kitty = max_bytes,
            Protocol::Glyph => self.glyph = max_bytes,
        }
        self
    }
}

/// A set of enabled APC protocols.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProtocolSet {
    bits: u8,
}

impl ProtocolSet {
    /// No protocols enabled.
    pub const NONE: Self = Self { bits: 0 };

    /// Every protocol enabled, matching upstream's default.
    pub const ALL: Self = Self {
        bits: Protocol::Kitty.bit() | Protocol::Glyph.bit(),
    };

    /// Return whether a protocol is enabled.
    pub const fn contains(self, protocol: Protocol) -> bool {
        self.bits & protocol.bit() != 0
    }

    /// Enable a protocol.
    pub const fn insert(&mut self, protocol: Protocol) {
        self.bits |= protocol.bit();
    }

    /// Disable a protocol.
    pub const fn remove(&mut self, protocol: Protocol) {
        self.bits &= !protocol.bit();
    }

    /// Enable or disable a protocol.
    pub const fn set(&mut self, protocol: Protocol, enabled: bool) {
        if enabled {
            self.insert(protocol);
        } else {
            self.remove(protocol);
        }
    }
}

impl Default for ProtocolSet {
    fn default() -> Self {
        Self::ALL
    }
}

/// A recognized or unsupported APC command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// Kitty graphics command.
    Kitty(KittyCommand),

    /// Glyph Protocol request.
    Glyph(glyph::Request),

    /// An unsupported APC.
    Unknown(Unknown),
}

impl Command {
    /// Release allocations owned by this command.
    ///
    /// Rust releases these on drop; this method is retained for parity and
    /// clears retained unknown content.
    pub fn deinit(&mut self) {
        if let Self::Unknown(unknown) = self {
            unknown.deinit();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_apc_command() {
        let mut h = Handler::default();
        h.start();
        for &c in b"Xabcdef1234" {
            h.feed(c);
        }
        assert!(h.end().is_none());
    }

    #[test]
    fn capture_unknown_apc_command() {
        let mut h = Handler {
            unknown_max_bytes: 5,
            ..Handler::default()
        };
        h.start();
        h.feed_slice(b"abcd;payload");

        let mut result = h.end().expect("expected unknown command");
        let Command::Unknown(unknown) = &result else {
            panic!("expected unknown command");
        };
        assert_eq!(unknown.content.as_slice(), &b"abcd;"[..]);
        assert!(unknown.truncated);

        result.deinit();
        h.deinit();
    }

    #[test]
    fn capture_short_unknown_apc_command() {
        let mut h = Handler {
            unknown_max_bytes: 16,
            ..Handler::default()
        };
        h.start();
        h.feed(b'X');

        let mut result = h.end().expect("expected unknown command");
        {
            let Command::Unknown(unknown) = &result else {
                panic!("expected unknown command");
            };
            assert_eq!(unknown.content.as_slice(), &b"X"[..]);
            assert!(!unknown.truncated);
        }
        result.deinit();

        h.unknown_max_bytes = 1;
        h.start();
        h.feed_slice(b"XYZ");
        let mut result = h.end().expect("expected unknown command");
        {
            let Command::Unknown(unknown) = &result else {
                panic!("expected unknown command");
            };
            assert_eq!(unknown.content.as_slice(), &b"X"[..]);
            assert!(unknown.truncated);
        }
        result.deinit();
        h.deinit();
    }

    #[test]
    fn disabled_known_apc_protocol_is_not_unknown() {
        let mut h = Handler {
            unknown_max_bytes: 64,
            ..Handler::default()
        };
        h.enable(Protocol::Glyph, false);
        h.start();
        h.feed_slice(b"25a1;q;cp=E0A0");
        assert!(h.end().is_none());

        // An incomplete known protocol identifier is malformed, not unknown.
        h.start();
        h.feed_slice(b"25a");
        assert!(h.end().is_none());
        h.deinit();
    }

    #[test]
    fn garbage_kitty_command() {
        let mut h = Handler::default();
        h.start();
        for &c in b"Gabcdef1234" {
            h.feed(c);
        }
        assert!(h.end().is_none());
    }

    #[test]
    fn kitty_command_with_overflow_u32() {
        let mut h = Handler::default();
        h.start();
        for &c in b"Ga=p,i=10000000000" {
            h.feed(c);
        }
        assert!(h.end().is_none());
    }

    #[test]
    fn kitty_command_with_overflow_i32() {
        let mut h = Handler::default();
        h.start();
        for &c in b"Ga=p,i=1,z=-9999999999" {
            h.feed(c);
        }
        assert!(h.end().is_none());
    }

    #[test]
    fn kitty_feed_error_deinits_parser() {
        // Feed a valid kitty command start to allocate parser state, then
        // trigger an error during feed via an integer overflow.
        let mut h = Handler::default();
        h.start();
        for &c in b"Ga=p,i=10000000000;" {
            h.feed(c);
        }
        assert!(matches!(h.state, State::Ignore));
        h.deinit();
    }

    #[test]
    fn kitty_max_bytes_exceeded() {
        let mut h = Handler {
            max_bytes: MaxBytes::default().with(Protocol::Kitty, 4),
            ..Handler::default()
        };
        h.start();
        // 'G' identifies kitty, 'a=t;' moves to data state, then feed exceeds
        // max_bytes.
        for &c in b"Ga=t;" {
            h.feed(c);
        }
        assert!(!matches!(h.state, State::Ignore));
        for &c in b"abcd" {
            h.feed(c);
        }
        assert!(!matches!(h.state, State::Ignore));
        // The 5th data byte exceeds the 4-byte limit.
        h.feed(b'e');
        assert!(matches!(h.state, State::Ignore));
        h.deinit();
    }

    #[test]
    fn valid_kitty_command() {
        let mut h = Handler::default();
        h.start();
        for &c in b"Gf=24,s=10,v=20,hello=world" {
            h.feed(c);
        }

        let mut result = h.end().expect("expected kitty command");
        assert!(matches!(&result, Command::Kitty(_)));
        result.deinit();
    }

    #[test]
    fn identify_with_unrecognized_command() {
        let mut h = Handler::default();
        h.start();
        for &c in b"abcd;payload" {
            h.feed(c);
        }
        assert!(h.end().is_none());
    }

    #[test]
    fn identify_buffer_overflow() {
        let mut h = Handler::default();
        h.start();
        for &c in b"abcde;payload" {
            h.feed(c);
        }
        assert!(h.end().is_none());
    }

    #[test]
    fn identify_with_no_input() {
        let mut h = Handler::default();
        h.start();
        assert!(h.end().is_none());
    }

    #[test]
    fn identify_with_unknown_partial_input() {
        let mut h = Handler::default();
        h.start();
        for &c in b"25a" {
            h.feed(c);
        }
        assert!(h.end().is_none());
    }

    #[test]
    fn garbage_glyph_command() {
        let mut h = Handler::default();
        h.start();
        for &c in b"25a1;X" {
            h.feed(c);
        }

        assert!(h.end().is_none());
    }

    #[test]
    fn valid_glyph_command() {
        let mut h = Handler::default();
        h.start();
        for &c in b"25a1;q;cp=E0A0" {
            h.feed(c);
        }

        let mut result = h.end().expect("expected glyph command");
        assert!(matches!(&result, Command::Glyph(glyph::Request::Query(_))));
        result.deinit();
    }

    #[test]
    fn feed_slice_valid_kitty_command() {
        let mut h = Handler::default();
        h.start();
        h.feed_slice(b"Gf=24,s=10,v=20;aGVsbG8=");

        let mut result = h.end().expect("expected kitty command");
        let Command::Kitty(command) = &result else {
            panic!("expected kitty command");
        };

        // The payload is base64-decoded by the parser on completion.
        assert_eq!(command.data.as_slice(), &b"hello"[..]);

        result.deinit();
    }

    #[test]
    fn feed_slice_identify_split_across_slices() {
        let mut h = Handler::default();
        h.start();
        h.feed_slice(b"G");
        h.feed_slice(b"f=24,s=10,");
        h.feed_slice(b"v=20;aGVsbG8=");

        let mut result = h.end().expect("expected kitty command");
        let Command::Kitty(command) = &result else {
            panic!("expected kitty command");
        };

        // The payload is base64-decoded by the parser on completion.
        assert_eq!(command.data.as_slice(), &b"hello"[..]);

        result.deinit();
    }

    #[test]
    fn feed_slice_unknown_apc_command_is_ignored() {
        let mut h = Handler::default();
        h.start();
        h.feed_slice(b"Xabcdef1234");
        assert!(matches!(h.state, State::Ignore));
        h.feed_slice(b"more data that is dropped");
        assert!(h.end().is_none());
    }

    #[test]
    fn feed_slice_valid_glyph_command() {
        let mut h = Handler::default();
        h.start();
        h.feed_slice(b"25a1;q;cp=E0A0");

        let mut result = h.end().expect("expected glyph command");
        assert!(matches!(&result, Command::Glyph(glyph::Request::Query(_))));
        result.deinit();
    }

    #[test]
    fn feed_slice_kitty_max_bytes_exceeded() {
        let mut h = Handler {
            max_bytes: MaxBytes::default().with(Protocol::Kitty, 4),
            ..Handler::default()
        };
        h.start();
        h.feed_slice(b"Ga=t;abcd");
        assert!(!matches!(h.state, State::Ignore));
        h.feed_slice(b"e");
        assert!(matches!(h.state, State::Ignore));
        h.deinit();
    }

    #[test]
    fn disabled_glyph_command_is_ignored() {
        let mut h = Handler::default();
        h.enable(Protocol::Glyph, false);
        h.start();
        for &c in b"25a1;q;cp=e0a0" {
            h.feed(c);
        }
        assert!(h.end().is_none());
    }
}
