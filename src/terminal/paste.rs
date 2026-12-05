//! Pasting into a terminal.
//!
//! This is the single place that turns "the user pasted" into bytes for the
//! pty, applying the terminal's current state:
//!
//! * Mode 5522 (Kitty clipboard protocol paste events) set, a user-initiated
//!   clipboard paste, and the embedder able to serve the program's follow-up
//!   clipboard read: send a paste event listing the clipboard's MIME types
//!   with a fresh one-time password and record a one-time read grant for it.
//!   No data is read.
//! * Otherwise: write the first text representation, with unsafe bytes
//!   replaced (xterm behavior), framed per mode 2004 (bracketed paste) or with
//!   newlines converted to carriage returns if not.
//!
//! The precedence (5522 event, else 2004 framing, else plain) and the safety
//! rule live only here so every embedder of the terminal shares one
//! implementation.
//!
//! This is a port of `src/terminal/paste.zig`.
//!
//! # Divergence from Ghostty
//!
//! - Ghostty writes through a buffered `std.Io.Writer`; this port appends to a
//!   [`Vec<u8>`] because pasted text is binary-safe and writing to a `Vec`
//!   cannot fail. The caller still flushes its own sink once `paste` returns,
//!   and this module never flushes anything itself.
//! - The allocator is gone: [`super::kitty::clipboard_grants::Grants`] and the
//!   transient read buffer own their memory. The one-time password is still
//!   generated through [`super::sys::random_secure`] via a [`RandomIo`].
//! - [`Context::kitty_clipboard`] borrows a `dyn RandomIo` instead of taking a
//!   `std.Io` value. A small private adapter lets it call the ported
//!   [`generate_otp`] API.
//! - `src/input/paste.zig` is not ported as a module. Its safety rule and byte
//!   replacements are implemented privately in this file, unchanged: the
//!   strip list and its exact byte values, the bracketed frame, the
//!   newline-to-carriage-return conversion, and the terminal-state-aware
//!   safety rule. A separate input paste module can reuse these rules when
//!   another caller needs them.
//! - A paste event is encoded into the infallible writer after its grant is
//!   recorded, so there is no write failure that could leave an unused grant.
//!   The grant is still one-time and is consumed by the program's read.
//! - Like upstream, this module has no direct tests. The behavior is exercised
//!   end to end through the terminal stream handler.

use super::clipboard::{self, Content, Location, MimeReader, MimeReaderError};
use super::kitty::clipboard::{MAX_LISTING_MIMES, PasteEvent, Terminator};
use super::kitty::clipboard_grants::{Direction, Grants, OTP_LEN, generate_otp};
use super::modes::Mode;
use super::sys::{RandomIo, RandomSecureError};
use super::terminal::Terminal;

/// The bracketed paste (mode 2004) frame written around the data.
pub const BRACKETED_PREFIX: &[u8] = b"\x1b[200~";
pub const BRACKETED_SUFFIX: &[u8] = b"\x1b[201~";

/// The maximum number of bytes the encoding adds around the data.
pub const MAX_FRAME_SIZE: usize = BRACKETED_PREFIX.len() + BRACKETED_SUFFIX.len();

/// Why a paste happened.
///
/// Only clipboard pastes may become paste events, which is why only they carry
/// a location: it is meaningless for text insertion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// The user pasted from a clipboard: keybind, menu, middle click. The
    /// payload is the clipboard the contents came from.
    Clipboard(Location),

    /// Text inserted some other way: IME commit, drag and drop, scripted
    /// input.
    Text,
}

impl Default for Source {
    fn default() -> Self {
        Self::Clipboard(Location::Standard)
    }
}

/// A paste of clipboard contents into the terminal. What actually gets
/// written depends on terminal state; see [`paste`].
pub struct Request<'a> {
    /// Why this paste happened, and for a clipboard paste, from which
    /// clipboard. Only a user-initiated clipboard paste may become a paste
    /// event; text insertion always writes text.
    pub source: Source,

    /// The representations available. Borrowed only for the duration of the
    /// paste function call.
    pub contents: Contents<'a>,

    /// Write data that could inject commands (see [`paste`]). The usual flow
    /// is to call with `false`, confirm with the user on [`Error::UnsafePaste`],
    /// and call again with `true`.
    pub allow_unsafe: bool,
}

/// The representations available for a paste, in the embedder's preferred
/// order.
pub enum Contents<'a> {
    /// Every representation already in memory. For text the embedder holds
    /// anyway (an IME commit, dropped text) or small clipboards.
    Memory(&'a [Content<'a>]),

    /// Representations read on demand, so nothing is loaded that is not
    /// pasted. This is the form for a real clipboard, whose non-text items may
    /// be huge.
    Reader(Reader<'a>),
}

/// The on-demand form: the MIME types available plus the reader that produces
/// the data of any one of them.
pub struct Reader<'a> {
    /// The MIME types available, in preferred order.
    pub mimes: &'a [&'a str],

    /// Produces the data of any entry of `mimes`, which is passed through to
    /// it as is. A paste reads at most once: the text representation being
    /// pasted, never anything else and never anything for a paste event. There
    /// is no requirement across paste calls, so a source that changes between
    /// an unsafe refusal and the embedder's confirmed retry simply pastes its
    /// current contents.
    pub read: &'a mut dyn MimeReader,
}

impl<'a> Contents<'a> {
    /// The number of representations.
    pub const fn len(&self) -> usize {
        match self {
            Self::Memory(value) => value.len(),
            Self::Reader(value) => value.mimes.len(),
        }
    }

    /// True if there are no representations.
    pub const fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The MIME type of representation `index`.
    pub const fn mime(&self, index: usize) -> &'a str {
        match self {
            Self::Memory(value) => value[index].mime,
            Self::Reader(value) => value.mimes[index],
        }
    }
}

/// What a caller supplies to [`paste`]: the terminal state the decision
/// depends on, the session state an event records into, and the sink.
pub struct Context<'a> {
    /// The terminal whose modes decide the encoding.
    pub terminal: &'a Terminal,

    /// Receives the encoded text or event. Writing to a [`Vec<u8>`] cannot
    /// fail, and `paste` never flushes an external sink; the caller does that
    /// once it returns.
    pub writer: &'a mut Vec<u8>,

    /// Kitty clipboard protocol session state, or [`None`] if the embedder
    /// does not serve Kitty clipboard reads (`clipboard.Read`). A paste event
    /// is that protocol: it is only useful if the program's follow-up read can
    /// be answered, since otherwise the read would be refused and the user's
    /// paste would vanish. With [`None`], `paste` always writes text.
    pub kitty_clipboard: Option<KittyClipboard<'a>>,
}

/// Kitty clipboard protocol state used by a paste event.
pub struct KittyClipboard<'a> {
    /// Session grants. A paste event records its one-time password here so the
    /// program's follow-up read is served without a prompt.
    pub grants: &'a mut Grants,

    /// Secure entropy for one-time passwords. There is no fallback when this
    /// has none: a weak password would let a program read the clipboard
    /// without a prompt.
    pub io: &'a dyn RandomIo,
}

/// The error from a paste.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// Secure entropy for a paste event's one-time password was unavailable.
    RandomSecure(RandomSecureError),

    /// Reading a representation from the clipboard failed.
    Read(MimeReaderError),

    /// The data could inject commands and `allow_unsafe` was false.
    UnsafePaste,
}

impl From<RandomSecureError> for Error {
    fn from(value: RandomSecureError) -> Self {
        Self::RandomSecure(value)
    }
}

impl From<MimeReaderError> for Error {
    fn from(value: MimeReaderError) -> Self {
        Self::Read(value)
    }
}

/// Paste into the terminal, applying the terminal's current state as described
/// in the module docs.
///
/// Returns `true` if anything was written to [`Context::writer`]: the encoded
/// text or a paste event. `false` means there was nothing to paste (no
/// non-empty text representation).
///
/// The safety rule for a text paste is the one from Ghostty's
/// `src/input/paste.zig`: a bracketed paste is unsafe only if it contains the
/// bracket terminator ([`BRACKETED_SUFFIX`]); an unbracketed paste is unsafe
/// if it contains a line terminator (newline or carriage return) or the
/// bracket terminator. Embedders wanting a stricter rule check for all of
/// those regardless of mode themselves before calling. A paste event never
/// puts the data on the input stream, so the rule does not apply to it.
///
/// The contents are read at most once per call and buffered whole, so the
/// source needs no stability across reads. Nothing reaches the writer until
/// the read completed and the text passed the rule: every error writes
/// nothing, and a failed event records no grant.
pub fn paste(ctx: Context<'_>, req: Request<'_>) -> Result<bool, Error> {
    Ok(paste_with_token(ctx, req)?.0)
}

pub(crate) fn paste_with_token(
    ctx: Context<'_>,
    req: Request<'_>,
) -> Result<(bool, Option<[u8; OTP_LEN]>), Error> {
    // If the source is a clipboard and mode 5522 is enabled and the caller can
    // handle kitty events, then do a kitty event.
    if matches!(req.source, Source::Clipboard(_))
        && ctx.terminal.modes.get(Mode::KittyPasteEvents)
        && let Some(kitty) = ctx.kitty_clipboard
    {
        return Ok((true, Some(paste_kitty_event(ctx.writer, kitty, &req)?)));
    }

    // For non-Kitty paste events we can only accept text content.
    let Some(index) =
        (0..req.contents.len()).find(|&i| clipboard::is_text_mime(req.contents.mime(i)))
    else {
        return Ok((false, None));
    };

    let bracketed = ctx.terminal.modes.get(Mode::BracketedPaste);

    // In-memory contents are used directly to avoid a double copy, but
    // reader-based contents are read into memory so we can do the unsafe scan.
    let mut buffered = Vec::new();
    let text: &[u8] = match req.contents {
        Contents::Memory(value) => value[index].data,
        Contents::Reader(value) => {
            value.read.read(value.mimes[index], &mut buffered)?;
            &buffered
        }
    };

    if text.is_empty() {
        return Ok((false, None));
    }

    if !req.allow_unsafe && !is_safe_with(text, bracketed) {
        return Err(Error::UnsafePaste);
    }

    encode_writer(ctx.writer, text, bracketed);
    Ok((true, None))
}

fn paste_kitty_event(
    writer: &mut Vec<u8>,
    kitty: KittyClipboard<'_>,
    req: &Request<'_>,
) -> Result<[u8; OTP_LEN], Error> {
    // The adapter lets the ported `generate_otp`, which takes `&impl
    // RandomIo`, use the context's `dyn RandomIo`.
    struct IoRef<'a>(&'a dyn RandomIo);
    impl RandomIo for IoRef<'_> {
        fn random_secure(&self, buffer: &mut [u8]) -> Result<(), RandomSecureError> {
            self.0.random_secure(buffer)
        }
    }

    let otp = generate_otp(&IoRef(kitty.io))?;

    // Every representation is listed, never read. The listing is bounded; a
    // clipboard with more types than that is not a thing.
    let mut mimes = [""; MAX_LISTING_MIMES];
    let mimes_len = req.contents.len().min(mimes.len());
    for (slot, i) in mimes.iter_mut().take(mimes_len).zip(0..mimes_len) {
        *slot = req.contents.mime(i);
    }

    // The grant is recorded before the event can reach the program. Writing
    // into the `Vec` is infallible, so no failure below can leave a grant for
    // an event that was never sent. Using the one-time grant consumes it,
    // which is the revocation.
    kitty.grants.grant(otp.as_slice(), Direction::Read, true);

    // The protocol only distinguishes the clipboard from the primary
    // selection, so both non-standard locations report as primary. Only a
    // clipboard paste gets here; see `paste`.
    let primary =
        matches!(req.source, Source::Clipboard(location) if location != Location::Standard);
    let pw = std::str::from_utf8(&otp).expect("OTP alphabet is ASCII");

    PasteEvent {
        primary,
        pw,
        available: &mimes[..mimes_len],
        terminator: Terminator::St,
    }
    .encode(writer);

    Ok(otp)
}

/// Returns true if the data is safe for an unbracketed paste.
fn is_safe(data: &[u8]) -> bool {
    !data.contains(&b'\r')
        && !data.contains(&b'\n')
        && !data.windows(6).any(|w| w == BRACKETED_SUFFIX)
}

/// Returns true if the data is safe to paste given how it will be encoded.
fn is_safe_with(data: &[u8], bracketed: bool) -> bool {
    if bracketed {
        !data.windows(6).any(|w| w == BRACKETED_SUFFIX)
    } else {
        is_safe(data)
    }
}

/// Append `data`, stripped and framed as required, to `out`.
fn encode_writer(out: &mut Vec<u8>, data: &[u8], bracketed: bool) {
    out.reserve(data.len() + usize::from(bracketed) * MAX_FRAME_SIZE);

    if bracketed {
        out.extend_from_slice(BRACKETED_PREFIX);
    }

    for &byte in data {
        // Strip bytes that could inject commands, per xterm. This applies
        // regardless of bracketed paste mode.
        let byte = if is_stripped(byte) { b' ' } else { byte };

        // Unbracketed pastes convert newlines to carriage returns, matching
        // xterm. For `\r\n` this results in `\r\r`, which also matches xterm.
        let byte = if !bracketed && byte == b'\n' {
            b'\r'
        } else {
            byte
        };

        out.push(byte);
    }

    if bracketed {
        out.extend_from_slice(BRACKETED_SUFFIX);
    }
}

/// Bytes that are always replaced by a space for any text insertion method,
/// copied directly from xterm's source via `src/input/paste.zig`.
const fn is_stripped(byte: u8) -> bool {
    matches!(
        byte,
        0x00 // NUL
            | 0x08 // BS
            | 0x05 // ENQ
            | 0x04 // EOT
            | 0x1b // ESC
            | 0x7f // DEL
            | 0x03 // VINTR (Ctrl+C)
            | 0x1c // VQUIT (Ctrl+\)
            | 0x15 // VKILL (Ctrl+U)
            | 0x1a // VSUSP (Ctrl+Z)
            | 0x11 // VSTART (Ctrl+Q)
            | 0x13 // VSTOP (Ctrl+S)
            | 0x17 // VWERASE (Ctrl+W)
            | 0x16 // VLNEXT (Ctrl+V)
            | 0x12 // VREPRINT (Ctrl+R)
            | 0x0f // VDISCARD (Ctrl+O)
    )
}
