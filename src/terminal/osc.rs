//! OSC (Operating System Command) related functions and types.
//!
//! OSC is another set of control sequences for terminal programs that start
//! with "ESC ]". Unlike CSI or standard ESC sequences, they may contain
//! strings and other irregular formatting so a dedicated parser is created to
//! handle it.
//!
//! This is a port of `src/terminal/osc.zig`.
//!
//! # Divergence from Ghostty
//!
//! Zig's [`Command`] stores `[:0]const u8` slices that borrow the parser's
//! buffers, which makes the command valid only until the next parser call.
//! Rust cannot express that self-referential borrow, so every command owns its
//! data in a [`Vec<u8>`]. Commands remain valid until they are dropped or the
//! parser is reset, and there is no `deinit` to call.
//!
//! The Zig `alloc` field becomes [`Parser::has_allocator`]. A compiler-provided
//! allocator cannot fail in Rust, so commands that require an allocator only
//! check whether the parser was constructed with [`Parser::with_allocator`].
//! Capture buffer sizing and all protocol limits are preserved.
//!
//! C ABI conversions (`Command.C`, `lib.Enum`, `lib.TaggedUnion`) are out of
//! scope for this port and are not implemented.

pub mod encoding;
pub mod kitty_metadata;
pub mod parsers;

pub use parsers::color;
pub use parsers::hierarchical_context;
pub use parsers::program_status;
pub use parsers::semantic_prompt;

use crate::terminal::kitty::color as kitty_color;
use parsers::kitty_clipboard_protocol;
use parsers::kitty_desktop_notification;
use parsers::kitty_dnd_protocol;
use parsers::kitty_text_sizing;

/// The maximum size of a "normal" OSC.
pub const MAX_BUF: usize = 2048;

/// The maximum size of an OSC that requires dynamically allocated storage.
/// OSC input is untrusted, so these captures must have a finite bound.
pub const MAX_ALLOCATING_BUF: usize = 8 * 1024 * 1024;

/// A command that is the result of parsing an OSC sequence.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Command {
    /// This generally shouldn't ever be set except as an initial zero value.
    /// Ignore it.
    #[default]
    Invalid,

    /// Set the window title of the terminal.
    ChangeWindowTitle { title: Vec<u8> },

    /// Set the icon of the terminal window.
    ChangeWindowIcon { icon: Vec<u8> },

    /// Semantic prompt command: OSC 133.
    SemanticPrompt(semantic_prompt::Command),

    /// Set or get clipboard contents (OSC 52).
    ClipboardContents {
        kind: u8,
        data: Vec<u8>,
        terminator: Terminator,
    },

    /// OSC 7. Reports the current working directory of the shell.
    ReportPwd { value: Vec<u8> },

    /// OSC 22. Set the mouse shape.
    MouseShape { value: Vec<u8> },

    /// OSC 4, 5, 10-19, 104, 105, 110-119 color operations.
    ColorOperation {
        op: color::Operation,
        requests: color::List,
        terminator: Terminator,
    },

    /// Kitty color protocol, OSC 21.
    KittyColorProtocol(kitty_color::OSC),

    /// Show a desktop notification (OSC 9 or OSC 777).
    ShowDesktopNotification { title: Vec<u8>, body: Vec<u8> },

    /// Start a hyperlink (OSC 8).
    HyperlinkStart { id: Option<Vec<u8>>, uri: Vec<u8> },

    /// End a hyperlink (OSC 8).
    HyperlinkEnd,

    /// ConEmu sleep (OSC 9;1).
    ConemuSleep { duration_ms: u16 },

    /// ConEmu show GUI message box (OSC 9;2).
    ConemuShowMessageBox(Vec<u8>),

    /// ConEmu change tab title (OSC 9;3).
    ConemuChangeTabTitle(ConemuChangeTabTitle),

    /// ConEmu progress report (OSC 9;4).
    ConemuProgressReport(ProgressReport),

    /// ConEmu wait input (OSC 9;5).
    ConemuWaitInput,

    /// ConEmu GUI macro (OSC 9;6).
    ConemuGuimacro(Vec<u8>),

    /// ConEmu run process (OSC 9;7).
    ConemuRunProcess(Vec<u8>),

    /// ConEmu output environment variable (OSC 9;8).
    ConemuOutputEnvironmentVariable(Vec<u8>),

    /// ConEmu XTerm keyboard and output emulation (OSC 9;10).
    ConemuXtermEmulation {
        /// `None` => do not change; `false` => turn off; `true` => turn on.
        keyboard: Option<bool>,
        /// `None` => do not change; `false` => turn off; `true` => turn on.
        output: Option<bool>,
    },

    /// ConEmu comment (OSC 9;11).
    ConemuComment(Vec<u8>),

    /// Kitty text sizing protocol (OSC 66).
    KittyTextSizing(kitty_text_sizing::OSC),

    /// Kitty clipboard protocol (OSC 5522).
    KittyClipboardProtocol(kitty_clipboard_protocol::OSC),

    /// Kitty drag and drop protocol (OSC 72).
    KittyDndProtocol(kitty_dnd_protocol::OSC),

    /// OSC 3008. Hierarchical context signalling (UAPI spec).
    HierarchicalContext(hierarchical_context::Command),

    /// Kitty desktop notifications (OSC 99).
    KittyDesktopNotification(kitty_desktop_notification::OSC),

    /// An OSC sequence whose number this parser does not implement. Only
    /// produced when [`Parser::unknown_max_bytes`] is nonzero.
    Unknown(Unknown),

    /// Program status protocol (OSC 7501).
    ProgramStatus(program_status::Command),
}

impl Command {
    /// The key identifying this command's variant.
    pub const fn key(&self) -> Key {
        match self {
            Self::Invalid => Key::Invalid,
            Self::ChangeWindowTitle { .. } => Key::ChangeWindowTitle,
            Self::ChangeWindowIcon { .. } => Key::ChangeWindowIcon,
            Self::SemanticPrompt(_) => Key::SemanticPrompt,
            Self::ClipboardContents { .. } => Key::ClipboardContents,
            Self::ReportPwd { .. } => Key::ReportPwd,
            Self::MouseShape { .. } => Key::MouseShape,
            Self::ColorOperation { .. } => Key::ColorOperation,
            Self::KittyColorProtocol(_) => Key::KittyColorProtocol,
            Self::ShowDesktopNotification { .. } => Key::ShowDesktopNotification,
            Self::HyperlinkStart { .. } => Key::HyperlinkStart,
            Self::HyperlinkEnd => Key::HyperlinkEnd,
            Self::ConemuSleep { .. } => Key::ConemuSleep,
            Self::ConemuShowMessageBox(_) => Key::ConemuShowMessageBox,
            Self::ConemuChangeTabTitle(_) => Key::ConemuChangeTabTitle,
            Self::ConemuProgressReport(_) => Key::ConemuProgressReport,
            Self::ConemuWaitInput => Key::ConemuWaitInput,
            Self::ConemuGuimacro(_) => Key::ConemuGuimacro,
            Self::ConemuRunProcess(_) => Key::ConemuRunProcess,
            Self::ConemuOutputEnvironmentVariable(_) => Key::ConemuOutputEnvironmentVariable,
            Self::ConemuXtermEmulation { .. } => Key::ConemuXtermEmulation,
            Self::ConemuComment(_) => Key::ConemuComment,
            Self::KittyTextSizing(_) => Key::KittyTextSizing,
            Self::KittyClipboardProtocol(_) => Key::KittyClipboardProtocol,
            Self::KittyDndProtocol(_) => Key::KittyDndProtocol,
            Self::HierarchicalContext(_) => Key::HierarchicalContext,
            Self::KittyDesktopNotification(_) => Key::KittyDesktopNotification,
            Self::Unknown(_) => Key::Unknown,
            Self::ProgramStatus(_) => Key::ProgramStatus,
        }
    }
}

/// The tag of a [`Command`], mirroring Zig's `Command.Key`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Key {
    Invalid,
    ChangeWindowTitle,
    ChangeWindowIcon,
    SemanticPrompt,
    ClipboardContents,
    ReportPwd,
    MouseShape,
    ColorOperation,
    KittyColorProtocol,
    ShowDesktopNotification,
    HyperlinkStart,
    HyperlinkEnd,
    ConemuSleep,
    ConemuShowMessageBox,
    ConemuChangeTabTitle,
    ConemuProgressReport,
    ConemuWaitInput,
    ConemuGuimacro,
    ConemuRunProcess,
    ConemuOutputEnvironmentVariable,
    ConemuXtermEmulation,
    ConemuComment,
    KittyTextSizing,
    KittyClipboardProtocol,
    KittyDndProtocol,
    HierarchicalContext,
    KittyDesktopNotification,
    Unknown,
    ProgramStatus,
}

/// An OSC sequence whose number the parser does not implement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unknown {
    /// Every byte fed to the parser for this sequence, including the number at
    /// the start.
    pub content: Vec<u8>,

    /// True if the sequence was longer than [`Parser::unknown_max_bytes`], or
    /// memory ran out while reading it.
    pub truncated: bool,

    /// How the program ended the sequence.
    pub terminator: Terminator,
}

/// A ConEmu tab title change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConemuChangeTabTitle {
    Reset,
    Value(Vec<u8>),
}

/// The state of a ConEmu progress report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgressState {
    Remove,
    Set,
    Error,
    Indeterminate,
    Pause,
}

/// A ConEmu progress report (OSC 9;4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProgressReport {
    pub state: ProgressState,
    pub progress: Option<u8>,
}

/// The terminator used to end an OSC command. For OSC commands that demand a
/// response, we try to match the terminator used in the request since that is
/// most likely to be accepted by the calling program.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Terminator {
    /// The preferred string terminator is ESC followed by `\`.
    #[default]
    St,

    /// Some applications and terminals use BELL (0x07) as the string
    /// terminator.
    Bel,
}

impl Terminator {
    /// Initialize the terminator based on the last byte seen. If the last byte
    /// is a BEL then we use BEL, otherwise we assume ST.
    pub const fn from_char(ch: Option<u8>) -> Self {
        match ch {
            Some(0x07) => Self::Bel,
            _ => Self::St,
        }
    }

    /// The terminator as a string.
    pub const fn as_bytes(self) -> &'static [u8] {
        match self {
            Self::St => b"\x1b\\",
            Self::Bel => b"\x07",
        }
    }
}

impl std::fmt::Display for Terminator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&String::from_utf8_lossy(self.as_bytes()))
    }
}

/// The backing tier of a capture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureBacking {
    /// A capture backed by the parser's fixed buffer.
    Fixed,
    /// A capture that may grow up to its limit.
    Allocating,
}

/// The error returned when a capture cannot accept more bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CaptureFull;

/// Captured trailing OSC data.
#[derive(Debug)]
pub struct Capture {
    buf: Vec<u8>,
    /// The maximum number of bytes this capture retains.
    pub max_bytes: usize,
    /// The backing tier in use.
    pub backing: CaptureBacking,
}

impl Capture {
    const fn new(backing: CaptureBacking, max_bytes: usize) -> Self {
        Self {
            buf: Vec::new(),
            max_bytes,
            backing,
        }
    }

    /// Return the captured trailing data.
    pub fn trailing(&self) -> &[u8] {
        &self.buf
    }

    /// Return the number of retained bytes.
    pub const fn len(&self) -> usize {
        self.buf.len()
    }

    /// Return true if nothing has been captured.
    pub const fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    /// Append one byte without permitting the capture to grow beyond
    /// `max_bytes`.
    pub fn write_byte(&mut self, byte: u8) -> Result<(), CaptureFull> {
        if self.buf.len() >= self.max_bytes {
            return Err(CaptureFull);
        }
        self.buf.push(byte);
        Ok(())
    }

    /// Append a slice without permitting the capture to grow beyond
    /// `max_bytes`. Bytes are retained up to exactly `max_bytes` and the first
    /// byte that doesn't fit fails the write.
    pub fn write_slice(&mut self, bytes: &[u8]) -> Result<(), CaptureFull> {
        let avail = self.max_bytes - self.buf.len();
        let n = bytes.len().min(avail);
        self.buf.extend_from_slice(&bytes[..n]);
        if n < bytes.len() {
            Err(CaptureFull)
        } else {
            Ok(())
        }
    }
}

/// The current state of the parser.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Start,
    Invalid,

    /// Collecting the bytes of a sequence whose number is not implemented.
    Unknown,
    /// Like `Unknown`, but the byte limit has been reached.
    UnknownTruncated,

    S0,
    S1,
    S2,
    S3,
    S4,
    S5,
    S6,
    S7,
    S8,
    S9,
    S30,
    S300,
    S3008,
    S10,
    S11,
    S12,
    S13,
    S14,
    S15,
    S16,
    S17,
    S18,
    S19,
    S21,
    S22,
    S52,
    S55,
    S66,
    S72,
    S75,
    S750,
    S7501,
    S77,
    S99,
    S104,
    S105,
    S110,
    S111,
    S112,
    S113,
    S114,
    S115,
    S116,
    S117,
    S118,
    S119,
    S133,
    S552,
    S777,
    S1337,
    S5522,
}

impl State {
    /// Every state, used by tests that verify prefix recovery.
    pub const ALL: &'static [Self] = &[
        Self::Start,
        Self::Invalid,
        Self::Unknown,
        Self::UnknownTruncated,
        Self::S0,
        Self::S1,
        Self::S2,
        Self::S3,
        Self::S4,
        Self::S5,
        Self::S6,
        Self::S7,
        Self::S8,
        Self::S9,
        Self::S30,
        Self::S300,
        Self::S3008,
        Self::S10,
        Self::S11,
        Self::S12,
        Self::S13,
        Self::S14,
        Self::S15,
        Self::S16,
        Self::S17,
        Self::S18,
        Self::S19,
        Self::S21,
        Self::S22,
        Self::S52,
        Self::S55,
        Self::S66,
        Self::S72,
        Self::S75,
        Self::S750,
        Self::S7501,
        Self::S77,
        Self::S99,
        Self::S104,
        Self::S105,
        Self::S110,
        Self::S111,
        Self::S112,
        Self::S113,
        Self::S114,
        Self::S115,
        Self::S116,
        Self::S117,
        Self::S118,
        Self::S119,
        Self::S133,
        Self::S552,
        Self::S777,
        Self::S1337,
        Self::S5522,
    ];

    /// The bytes consumed to reach this state, used to recover the identifier
    /// of an unknown sequence. This must match the Zig state names exactly.
    pub const fn prefix_bytes(self) -> &'static [u8] {
        match self {
            Self::Start => b"",
            Self::Invalid | Self::Unknown | Self::UnknownTruncated => b"",
            Self::S0 => b"0",
            Self::S1 => b"1",
            Self::S2 => b"2",
            Self::S3 => b"3",
            Self::S4 => b"4",
            Self::S5 => b"5",
            Self::S6 => b"6",
            Self::S7 => b"7",
            Self::S8 => b"8",
            Self::S9 => b"9",
            Self::S30 => b"30",
            Self::S300 => b"300",
            Self::S3008 => b"3008",
            Self::S10 => b"10",
            Self::S11 => b"11",
            Self::S12 => b"12",
            Self::S13 => b"13",
            Self::S14 => b"14",
            Self::S15 => b"15",
            Self::S16 => b"16",
            Self::S17 => b"17",
            Self::S18 => b"18",
            Self::S19 => b"19",
            Self::S21 => b"21",
            Self::S22 => b"22",
            Self::S52 => b"52",
            Self::S55 => b"55",
            Self::S66 => b"66",
            Self::S72 => b"72",
            Self::S75 => b"75",
            Self::S750 => b"750",
            Self::S7501 => b"7501",
            Self::S77 => b"77",
            Self::S99 => b"99",
            Self::S104 => b"104",
            Self::S105 => b"105",
            Self::S110 => b"110",
            Self::S111 => b"111",
            Self::S112 => b"112",
            Self::S113 => b"113",
            Self::S114 => b"114",
            Self::S115 => b"115",
            Self::S116 => b"116",
            Self::S117 => b"117",
            Self::S118 => b"118",
            Self::S119 => b"119",
            Self::S133 => b"133",
            Self::S552 => b"552",
            Self::S777 => b"777",
            Self::S1337 => b"1337",
            Self::S5522 => b"5522",
        }
    }
}

/// The OSC parser.
#[derive(Debug)]
pub struct Parser {
    /// Whether commands that require an allocator may run.
    pub has_allocator: bool,

    /// Maximum number of bytes retained by an allocating capture.
    pub max_allocating_bytes: usize,

    /// The most bytes to keep from each unknown OSC sequence. Zero, the
    /// default, discards these sequences.
    pub unknown_max_bytes: usize,

    /// Current state of the parser.
    pub state: State,

    /// Capture state. If this is set then we're actively capturing the bytes
    /// coming into the parser.
    pub capture: Option<Capture>,

    /// The command that is the result of parsing.
    pub command: Command,
}

impl Default for Parser {
    fn default() -> Self {
        Self::new()
    }
}

impl Parser {
    /// Maximum size of a "normal" OSC.
    pub const MAX_BUF: usize = MAX_BUF;

    /// Maximum size of an OSC that requires dynamically allocated storage.
    pub const MAX_ALLOCATING_BUF: usize = MAX_ALLOCATING_BUF;

    /// Create a parser without an allocator, equivalent to Zig's `.init(null)`.
    pub const fn new() -> Self {
        Self {
            has_allocator: false,
            max_allocating_bytes: MAX_ALLOCATING_BUF,
            unknown_max_bytes: 0,
            state: State::Start,
            capture: None,
            command: Command::Invalid,
        }
    }

    /// Create a parser with an allocator, equivalent to `.init(alloc)`.
    pub fn with_allocator() -> Self {
        Self {
            has_allocator: true,
            ..Self::new()
        }
    }

    /// This must be called to clean up any allocated memory.
    ///
    /// In Rust, dropping the parser releases its memory; this method is
    /// retained for parity and simply resets the parser.
    pub fn deinit(&mut self) {
        self.reset();
    }

    /// Reset the parser state.
    pub fn reset(&mut self) {
        self.state = State::Start;
        self.capture = None;
        self.command = Command::Invalid;
    }

    /// Make sure that we have an allocator. If we don't, set the state to
    /// invalid so that any additional OSC data is discarded.
    const fn ensure_allocator(&mut self) -> bool {
        if self.has_allocator {
            return true;
        }
        self.state = State::Invalid;
        false
    }

    /// Begin capturing trailing data.
    fn capture_trailing(&mut self, allocating: bool) {
        debug_assert!(self.capture.is_none());
        if allocating && self.has_allocator {
            self.capture = Some(Capture::new(
                CaptureBacking::Allocating,
                self.max_allocating_bytes,
            ));
        } else {
            self.capture = Some(Capture::new(CaptureBacking::Fixed, MAX_BUF));
        }
    }

    /// Called when the sequence's number turns out not to be one this parser
    /// implements, either at byte `c` or at the end of the sequence (`c` is
    /// `None`). Supported OSCs never reach this.
    pub(crate) fn unknown_or_invalid(&mut self, c: Option<u8>) {
        let max_bytes = self.unknown_max_bytes;
        if max_bytes == 0 {
            self.state = State::Invalid;
            return;
        }

        debug_assert!(self.capture.is_none());
        let prefix = self.state.prefix_bytes();
        self.state = State::Unknown;

        // Limits past the fixed buffer need an allocation. Without an
        // allocator, the fixed buffer is used and longer sequences are
        // reported as truncated.
        let allocating = max_bytes > MAX_BUF && self.has_allocator;
        self.capture = Some(if allocating {
            Capture::new(CaptureBacking::Allocating, max_bytes)
        } else {
            Capture::new(CaptureBacking::Fixed, max_bytes.min(MAX_BUF))
        });

        let failed = {
            let cap = self.capture.as_mut().expect("capture was just initialized");
            if cap.write_slice(prefix).is_err() {
                true
            } else if let Some(byte) = c {
                cap.write_byte(byte).is_err()
            } else {
                false
            }
        };
        if failed {
            self.capture_failed();
        }
    }

    /// Handle a failed capture write, either from reaching the capture's limit
    /// or from an allocation failure.
    const fn capture_failed(&mut self) {
        match self.state {
            State::Unknown => {
                // Pin the limit to what was retained so every later write
                // fails at the first bounds check.
                let cap = self.capture.as_mut().expect("unknown capture exists");
                cap.max_bytes = cap.len();
                self.state = State::UnknownTruncated;
            }
            State::UnknownTruncated => {}
            _ => self.state = State::Invalid,
        }
    }

    /// Consume a slice of bytes, advancing the parser state. This is
    /// equivalent to calling [`Parser::next`] for each byte in order, but is
    /// faster once a data capture is active.
    pub fn next_slice(&mut self, input: &[u8]) {
        if self.state == State::Invalid {
            return;
        }

        // Run the state machine byte-at-a-time until a capture begins.
        let mut offset = 0;
        while self.capture.is_none() {
            if offset >= input.len() {
                return;
            }
            self.next(input[offset]);
            offset += 1;
            if self.state == State::Invalid {
                return;
            }
        }

        let rem = &input[offset..];
        if rem.is_empty() {
            return;
        }
        if self
            .capture
            .as_mut()
            .expect("capture exists")
            .write_slice(rem)
            .is_err()
        {
            self.capture_failed();
        }
    }

    /// Consume the next character and advance the parser state.
    pub fn next(&mut self, c: u8) {
        // If the state becomes invalid for any reason, just discard any
        // further input.
        if self.state == State::Invalid {
            return;
        }

        // If a capture is active, accumulate the rest of the OSC sequence and
        // skip the state machine.
        if let Some(cap) = self.capture.as_mut() {
            if cap.write_byte(c).is_err() {
                self.capture_failed();
            }
            return;
        }

        match self.state {
            // Handled above, so should never be here.
            State::Invalid => unreachable!(),

            // Unknown states always have an active capture.
            State::Unknown | State::UnknownTruncated => unreachable!(),

            State::Start => match c {
                b'0' => self.state = State::S0,
                b'1' => self.state = State::S1,
                b'2' => self.state = State::S2,
                b'3' => self.state = State::S3,
                b'4' => self.state = State::S4,
                b'5' => self.state = State::S5,
                b'6' => self.state = State::S6,
                b'7' => self.state = State::S7,
                b'8' => self.state = State::S8,
                b'9' => self.state = State::S9,
                _ => self.unknown_or_invalid(Some(c)),
            },

            State::S3 => match c {
                b'0' => self.state = State::S30,
                _ => self.unknown_or_invalid(Some(c)),
            },

            State::S30 => match c {
                b'0' => self.state = State::S300,
                _ => self.unknown_or_invalid(Some(c)),
            },

            State::S300 => match c {
                b'8' => self.state = State::S3008,
                _ => self.unknown_or_invalid(Some(c)),
            },

            State::S3008 => match c {
                b';' => self.capture_trailing(false),
                _ => self.unknown_or_invalid(Some(c)),
            },

            State::S1 => match c {
                b';' => self.capture_trailing(false),
                b'0' => self.state = State::S10,
                b'1' => self.state = State::S11,
                b'2' => self.state = State::S12,
                b'3' => self.state = State::S13,
                b'4' => self.state = State::S14,
                b'5' => self.state = State::S15,
                b'6' => self.state = State::S16,
                b'7' => self.state = State::S17,
                b'8' => self.state = State::S18,
                b'9' => self.state = State::S19,
                _ => self.unknown_or_invalid(Some(c)),
            },

            State::S10 => match c {
                b';' => {
                    if self.ensure_allocator() {
                        self.capture_trailing(false);
                    }
                }
                b'4' => self.state = State::S104,
                b'5' => self.state = State::S105,
                _ => self.unknown_or_invalid(Some(c)),
            },

            State::S11 => match c {
                b';' => {
                    if self.ensure_allocator() {
                        self.capture_trailing(false);
                    }
                }
                b'0' => self.state = State::S110,
                b'1' => self.state = State::S111,
                b'2' => self.state = State::S112,
                b'3' => self.state = State::S113,
                b'4' => self.state = State::S114,
                b'5' => self.state = State::S115,
                b'6' => self.state = State::S116,
                b'7' => self.state = State::S117,
                b'8' => self.state = State::S118,
                b'9' => self.state = State::S119,
                _ => self.unknown_or_invalid(Some(c)),
            },

            State::S4
            | State::S12
            | State::S14
            | State::S15
            | State::S16
            | State::S17
            | State::S18
            | State::S19
            | State::S21
            | State::S104
            | State::S105
            | State::S110
            | State::S111
            | State::S112
            | State::S113
            | State::S114
            | State::S115
            | State::S116
            | State::S117
            | State::S118
            | State::S119 => match c {
                b';' => {
                    if self.ensure_allocator() {
                        self.capture_trailing(false);
                    }
                }
                _ => self.unknown_or_invalid(Some(c)),
            },

            State::S13 => match c {
                b';' => {
                    if self.ensure_allocator() {
                        self.capture_trailing(false);
                    }
                }
                b'3' => self.state = State::S133,
                _ => self.unknown_or_invalid(Some(c)),
            },

            State::S2 => match c {
                b';' => self.capture_trailing(false),
                b'1' => self.state = State::S21,
                b'2' => self.state = State::S22,
                _ => self.unknown_or_invalid(Some(c)),
            },

            State::S5 => match c {
                b';' => {
                    if self.ensure_allocator() {
                        self.capture_trailing(false);
                    }
                }
                b'2' => self.state = State::S52,
                b'5' => self.state = State::S55,
                _ => self.unknown_or_invalid(Some(c)),
            },

            State::S6 => match c {
                b'6' => self.state = State::S66,
                _ => self.unknown_or_invalid(Some(c)),
            },

            State::S52 | State::S66 => match c {
                b';' => self.capture_trailing(true),
                _ => self.unknown_or_invalid(Some(c)),
            },

            State::S55 => match c {
                b'2' => self.state = State::S552,
                _ => self.unknown_or_invalid(Some(c)),
            },

            State::S7 => match c {
                b';' => self.capture_trailing(false),
                b'2' => self.state = State::S72,
                b'5' => self.state = State::S75,
                b'7' => self.state = State::S77,
                _ => self.unknown_or_invalid(Some(c)),
            },

            State::S75 => match c {
                b'0' => self.state = State::S750,
                _ => self.unknown_or_invalid(Some(c)),
            },

            State::S750 => match c {
                b'1' => self.state = State::S7501,
                _ => self.unknown_or_invalid(Some(c)),
            },

            State::S7501 => match c {
                b';' => self.capture_trailing(true),
                _ => self.unknown_or_invalid(Some(c)),
            },

            State::S72 => match c {
                b';' => self.capture_trailing(true),
                _ => self.unknown_or_invalid(Some(c)),
            },

            State::S77 => match c {
                b'7' => self.state = State::S777,
                _ => self.unknown_or_invalid(Some(c)),
            },

            State::S133 => match c {
                b';' => self.capture_trailing(false),
                b'7' => self.state = State::S1337,
                _ => self.unknown_or_invalid(Some(c)),
            },

            State::S552 => match c {
                b'2' => self.state = State::S5522,
                _ => self.unknown_or_invalid(Some(c)),
            },

            State::S1337 => match c {
                b';' => self.capture_trailing(false),
                _ => self.unknown_or_invalid(Some(c)),
            },

            State::S5522 => match c {
                b';' => self.capture_trailing(true),
                _ => self.unknown_or_invalid(Some(c)),
            },

            State::S9 => match c {
                b';' => self.capture_trailing(false),
                b'9' => self.state = State::S99,
                _ => self.unknown_or_invalid(Some(c)),
            },

            State::S99 => match c {
                // OSC 99 encoded payloads can exceed the fixed buffer.
                b';' => self.capture_trailing(true),
                _ => self.unknown_or_invalid(Some(c)),
            },

            State::S0 | State::S22 | State::S777 | State::S8 => match c {
                b';' => self.capture_trailing(false),
                _ => self.unknown_or_invalid(Some(c)),
            },
        }
    }

    /// End the sequence and return the command it contains, or `None` if it
    /// isn't a valid command.
    ///
    /// `terminator_ch` is the byte that ended the sequence. Commands that reply
    /// to the program end their reply the same way: BEL (0x07) gets a BEL
    /// reply, and any other byte, or `None`, gets an ST reply.
    ///
    /// A program can also cancel a sequence partway through by sending CAN or
    /// SUB instead of a terminator. The sequence is then discarded and this
    /// returns `None`, whatever command it contained. This matches xterm.
    pub fn end(&mut self, terminator_ch: Option<u8>) -> Option<&Command> {
        if matches!(terminator_ch, Some(0x18) | Some(0x1A)) {
            return None;
        }

        let parsed = match self.state {
            State::Start => None,
            State::Invalid => None,

            State::Unknown | State::UnknownTruncated => {
                parsers::unknown::parse(self, terminator_ch)
            }

            // These states only lead to longer numbers (3 leads to 3008) and
            // are not OSCs themselves, so ending on one is unknown.
            State::S3
            | State::S30
            | State::S300
            | State::S55
            | State::S552
            | State::S6
            | State::S75
            | State::S750
            | State::S77 => {
                self.unknown_or_invalid(None);
                if self.state == State::Invalid {
                    None
                } else {
                    parsers::unknown::parse(self, terminator_ch)
                }
            }

            State::S0 | State::S2 => parsers::change_window_title::parse(self),

            State::S1 => parsers::change_window_icon::parse(self),

            State::S4
            | State::S5
            | State::S10
            | State::S11
            | State::S12
            | State::S13
            | State::S14
            | State::S15
            | State::S16
            | State::S17
            | State::S18
            | State::S19
            | State::S104
            | State::S105
            | State::S110
            | State::S111
            | State::S112
            | State::S113
            | State::S114
            | State::S115
            | State::S116
            | State::S117
            | State::S118
            | State::S119 => parsers::color::parse(self, terminator_ch),

            State::S7 => parsers::report_pwd::parse(self),

            State::S8 => parsers::hyperlink::parse(self),

            State::S9 => parsers::osc9::parse(self),

            State::S21 => parsers::kitty_color::parse(self, terminator_ch),

            State::S22 => parsers::mouse_shape::parse(self),

            State::S52 => parsers::clipboard_operation::parse(self, terminator_ch),

            State::S3008 => parsers::hierarchical_context::parse(self),

            State::S66 => parsers::kitty_text_sizing::parse(self),

            State::S72 => parsers::kitty_dnd_protocol::parse(self, terminator_ch),

            State::S99 => parsers::kitty_desktop_notification::parse(self, terminator_ch),

            State::S7501 => parsers::program_status::parse(self, terminator_ch),

            State::S133 => parsers::semantic_prompt::parse(self),

            State::S777 => parsers::rxvt_extension::parse(self),

            State::S1337 => parsers::iterm2::parse(self),

            State::S5522 => parsers::kitty_clipboard_protocol::parse(self, terminator_ch),
        };

        parsed?;
        Some(&self.command)
    }

    /// Transfer the finished command to the stream and release the capture,
    /// including on cancellation or a malformed payload.
    pub(super) fn finish(&mut self, terminator: u8) -> Option<Command> {
        let valid = self.end(Some(terminator)).is_some();
        let command = std::mem::replace(&mut self.command, Command::Invalid);
        self.reset();
        valid.then_some(command)
    }
}

/// Parse ASCII digits in the given base, rejecting digit separators and signs.
///
/// Terminal protocol parameters use a stricter grammar than general-purpose
/// integer parsers.
pub fn parse_uint(value: &[u8], base: u32) -> Option<u64> {
    if value.is_empty() || !(2..=36).contains(&base) {
        return None;
    }
    let base = u64::from(base);
    let mut accumulate: u64 = 0;
    for &c in value {
        let digit = char_to_digit(c, base as u32)?;
        accumulate = accumulate.checked_mul(base)?;
        accumulate = accumulate.checked_add(u64::from(digit))?;
    }
    Some(accumulate)
}

/// Parse a signed integer in the given base, allowing a leading sign but
/// rejecting digit separators.
pub fn parse_int(value: &[u8], base: u32) -> Option<i64> {
    if value.is_empty() {
        return None;
    }
    let (negative, rest) = match value[0] {
        b'-' => (true, &value[1..]),
        b'+' => (false, &value[1..]),
        _ => (false, value),
    };
    if rest.is_empty() {
        return None;
    }
    let accumulate = parse_uint(rest, base)?;
    if negative {
        if accumulate > i64::MAX as u64 + 1 {
            return None;
        }
        if accumulate == i64::MAX as u64 + 1 {
            return Some(i64::MIN);
        }
        Some(-(accumulate as i64))
    } else {
        i64::try_from(accumulate).ok()
    }
}

fn char_to_digit(c: u8, base: u32) -> Option<u32> {
    let digit = match c {
        b'0'..=b'9' => u32::from(c - b'0'),
        b'a'..=b'z' => u32::from(c - b'a') + 10,
        b'A'..=b'Z' => u32::from(c - b'A') + 10,
        _ => return None,
    };
    (digit < base).then_some(digit)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn end_with_can_or_sub_cancels_the_command() {
        let mut p = Parser::with_allocator();

        // A fixed capture (OSC 2) cancelled by CAN.
        for &ch in b"2;title" {
            p.next(ch);
        }
        assert!(p.end(Some(0x18)).is_none());

        // An allocating capture (OSC 52) cancelled by SUB.
        p.reset();
        for &ch in b"52;c;Zm9v" {
            p.next(ch);
        }
        assert!(p.end(Some(0x1A)).is_none());

        // The parser still works normally after a cancel.
        p.reset();
        for &ch in b"2;title" {
            p.next(ch);
        }
        match p.end(Some(0x07)).unwrap() {
            Command::ChangeWindowTitle { title } => assert_eq!(title, b"title"),
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn allocating_captures_have_a_hard_limit() {
        let prefixes: [&[u8]; 5] = [b"52;", b"66;", b"72;", b"99;", b"5522;"];
        let limit = MAX_BUF + 1;

        for prefix in prefixes {
            let mut p = Parser::with_allocator();
            p.max_allocating_bytes = limit;

            for &ch in prefix {
                p.next(ch);
            }
            for _ in 0..limit {
                p.next(b'a');
            }

            {
                let cap = p.capture.as_ref().unwrap();
                assert_eq!(cap.trailing().len(), limit);
                assert_eq!(cap.len(), limit);
            }

            p.next(b'a');
            assert_eq!(p.state, State::Invalid);
            let cap = p.capture.as_ref().unwrap();
            assert_eq!(cap.trailing().len(), limit);
            assert_eq!(cap.len(), limit);
        }
    }

    #[test]
    fn next_slice_allocating_captures_have_a_hard_limit() {
        let limit = MAX_BUF + 1;

        let mut p = Parser::with_allocator();
        p.max_allocating_bytes = limit;

        let data = vec![b'a'; limit];

        // Exactly at the limit stays valid and bounded.
        p.next_slice(b"52;");
        p.next_slice(&data);
        assert_ne!(p.state, State::Invalid);
        {
            let cap = p.capture.as_ref().unwrap();
            assert_eq!(cap.trailing().len(), limit);
            assert_eq!(cap.len(), limit);
        }

        // One more byte overflows: the state becomes invalid and the retained
        // bytes stay bounded.
        p.next_slice(b"a");
        assert_eq!(p.state, State::Invalid);
        let cap = p.capture.as_ref().unwrap();
        assert_eq!(cap.trailing().len(), limit);
        assert_eq!(cap.len(), limit);
        assert!(p.end(None).is_none());
    }

    #[test]
    fn next_slice_overflowing_slice_is_truncated_at_the_limit() {
        let mut p = Parser::with_allocator();
        p.max_allocating_bytes = 4;

        p.next_slice(b"52;abcdef");
        assert_eq!(p.state, State::Invalid);
        assert!(p.end(None).is_none());

        let cap = p.capture.as_ref().unwrap();
        assert_eq!(cap.trailing(), b"abcd");
        assert_eq!(cap.len(), 4);
    }

    #[test]
    fn next_slice_matches_per_byte_parsing() {
        let input = b"52;c;aGVsbG8=";

        // Every two-way split of the input must parse identically to the
        // byte-at-a-time path.
        for split in 0..=input.len() {
            let mut p = Parser::with_allocator();
            p.next_slice(&input[..split]);
            p.next_slice(&input[split..]);

            match p.end(None).unwrap() {
                Command::ClipboardContents { kind, data, .. } => {
                    assert_eq!(*kind, b'c');
                    assert_eq!(data, b"aGVsbG8=");
                }
                other => panic!("unexpected command: {other:?}"),
            }
        }
    }

    #[test]
    fn allocating_capture_limit_includes_parser_added_bytes() {
        let mut p = Parser::with_allocator();
        p.max_allocating_bytes = 4;

        for &ch in b"52;abcd" {
            p.next(ch);
        }
        assert!(p.end(None).is_none());
        assert_eq!(p.state, State::Invalid);

        let cap = p.capture.as_ref().unwrap();
        assert_eq!(cap.trailing().len(), 4);
        assert_eq!(cap.len(), 4);
    }

    #[test]
    fn parse_uint_matches_protocol_rules() {
        assert_eq!(parse_uint(b"042", 10), Some(42));
        assert_eq!(parse_uint(b"fF", 16), Some(255));
        for value in [
            b"".as_slice(),
            b"4_2",
            b"4__2",
            b"_42",
            b"42_",
            b" 42",
            b"42 ",
            b"+42",
            b"-42",
            b"0x2a",
            b"4.2",
            b"4e2",
            b"\xff",
        ] {
            assert_eq!(parse_uint(value, 10), None, "value: {value:?}");
        }
        assert_eq!(parse_uint(b"256", 10), Some(256));
        assert_eq!(parse_int(b"+42", 10), Some(42));
        assert_eq!(parse_int(b"-42", 10), Some(-42));
        assert_eq!(parse_int(b"-2147483648", 10), Some(-2_147_483_648));
        assert_eq!(parse_int(b"2147483648", 10), Some(2_147_483_648));
        assert_eq!(parse_int(b"", 10), None);
        assert_eq!(parse_int(b"+", 10), None);
        assert_eq!(parse_int(b"-", 10), None);
    }
}
