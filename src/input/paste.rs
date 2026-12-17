//! Paste encoding for terminal input.
//!
//! This is a port of `src/input/paste.zig`.
//!
//! # Divergence from Ghostty
//!
//! - Zig's `encode` accepts either a mutable or a const slice through
//!   `anytype` and changes its return type accordingly. Rust has no such
//!   overloading, so there are two APIs: [`encode`] takes a mutable slice,
//!   sanitizes it in place, and cannot fail; [`encode_const`] takes a const
//!   slice and returns [`PasteError::MutableRequired`] when the data would
//!   need to be modified.
//! - [`encode_writer`] writes through any [`std::io::Write`] instead of a
//!   `std::Io.Writer`. `std::io::Write` has no `writableSliceGreedy`, so the
//!   data is staged through a fixed-size buffer. As upstream, every byte is
//!   still copied exactly once into the staging buffer, where it is encoded
//!   in place. A writer with less room than the data needs reports an
//!   [`std::io::Error`] as usual.
//! - The upstream error set `Error` is available both as [`PasteError`] and
//!   as the alias [`Error`]. Its only variant is `MutableRequired`.
//! - [`Options::from_terminal`] reads the ported terminal mode state from
//!   [`crate::terminal::terminal::Terminal`].
//! - The libghostty C ABI is not involved, so no C integer types are used.

use std::io::{self, Write};

use crate::terminal::modes::Mode;
use crate::terminal::terminal::Terminal;

/// The bracketed paste (mode 2004) frame written around the data.
pub const BRACKETED_PREFIX: &[u8] = b"\x1b[200~";
pub const BRACKETED_SUFFIX: &[u8] = b"\x1b[201~";

/// The maximum number of bytes `encode` adds around the data, so callers
/// can size a buffer for the full encoded result.
pub const MAX_FRAME_SIZE: usize = BRACKETED_PREFIX.len() + BRACKETED_SUFFIX.len();

/// The size of the staging buffer used by [`encode_writer`].
///
/// Ghostty borrows the writer's own writable slice, so its chunk size depends
/// on the writer. `std::io::Write` has no equivalent, so a fixed size is used.
const WRITER_CHUNK_SIZE: usize = 4096;

/// The set of byte values that are always replaced by a space (per xterm's
/// behavior) for any text insertion method, e.g. a paste, drag and drop, etc.
/// These are copied directly from xterm's source via `src/input/paste.zig`.
const STRIP: &[u8] = &[
    0x00, // NUL
    0x08, // BS
    0x05, // ENQ
    0x04, // EOT
    0x1B, // ESC
    0x7F, // DEL
    // These can be overridden by the running terminal program via
    // tcsetattr, so they aren't totally safe to hardcode like this. In
    // practice, I haven't seen modern programs change these and it's a much
    // bigger architectural change to pass these through, so for now they're
    // hardcoded.
    0x03, // VINTR (Ctrl+C)
    0x1C, // VQUIT (Ctrl+\)
    0x15, // VKILL (Ctrl+U)
    0x1A, // VSUSP (Ctrl+Z)
    0x11, // VSTART (Ctrl+Q)
    0x13, // VSTOP (Ctrl+S)
    0x17, // VWERASE (Ctrl+W)
    0x16, // VLNEXT (Ctrl+V)
    0x12, // VREPRINT (Ctrl+R)
    0x0F, // VDISCARD (Ctrl+O)
];

// Both transformations are byte-local. Build the two maps once so a paste
// needs one pass regardless of its contents or the number of strip values.
const fn translation(bracketed: bool) -> [u8; 256] {
    let mut map = [0; 256];
    let mut i = 0;
    while i < map.len() {
        map[i] = i as u8;
        i += 1;
    }
    if !bracketed {
        // Like xterm, an existing CRLF becomes two carriage returns.
        map[b'\n' as usize] = b'\r';
    }
    let mut strip = STRIP;
    while let Some((&byte, rest)) = strip.split_first() {
        map[byte as usize] = b' ';
        strip = rest;
    }
    map
}

/// Options controlling how pasted data is encoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Options {
    /// True if bracketed paste mode is on.
    pub bracketed: bool,
}

impl Options {
    fn translation(self) -> &'static [u8; 256] {
        static BRACKETED: [u8; 256] = translation(true);
        static UNBRACKETED: [u8; 256] = translation(false);
        if self.bracketed {
            &BRACKETED
        } else {
            &UNBRACKETED
        }
    }

    fn frame(self, data: &[u8]) -> [&[u8]; 3] {
        if self.bracketed {
            [BRACKETED_PREFIX, data, BRACKETED_SUFFIX]
        } else {
            [b"", data, b""]
        }
    }

    /// Return the encoding options based on the current terminal state.
    pub const fn from_terminal(terminal: &Terminal) -> Self {
        Self {
            bracketed: terminal.modes.get(Mode::BracketedPaste),
        }
    }
}

/// Encode the given mutable data for pasting. The resulting value can be
/// written to the pty to perform a paste of the input data.
///
/// Unsafe bytes and, for an unbracketed paste, newlines are replaced in
/// place, so this function cannot fail. If the caller only has const data,
/// use [`encode_const`] instead.
///
/// The data is returned as a set of slices to limit allocations. The caller
/// can combine the slices into a single buffer if desired.
///
/// WARNING: The input data is not checked for safety. See [`is_safe`] and
/// [`is_safe_with`] to check if the data is safe to paste.
// The explicit lifetime documents that the returned slices borrow from
// `data`; clippy would otherwise suggest eliding it.
#[allow(clippy::needless_lifetimes)]
pub fn encode<'a>(data: &'a mut [u8], opts: Options) -> [&'a [u8]; 3] {
    let map = opts.translation();
    for byte in data.iter_mut() {
        *byte = map[usize::from(*byte)];
    }

    opts.frame(data)
}

/// Encode the given const data for pasting, or return an error if encoding
/// requires a mutable copy of the data.
///
/// This is the const counterpart of [`encode`]. It never allocates and never
/// modifies the input; callers that see [`PasteError::MutableRequired`] can
/// make a mutable copy and pass it to [`encode`].
///
/// The data is returned as a set of slices to limit allocations. The caller
/// can combine the slices into a single buffer if desired.
///
/// WARNING: The input data is not checked for safety. See [`is_safe`] and
/// [`is_safe_with`] to check if the data is safe to paste.
// The explicit lifetime documents that the returned slices borrow from
// `data`; clippy would otherwise suggest eliding it.
#[allow(clippy::needless_lifetimes)]
pub fn encode_const<'a>(data: &'a [u8], opts: Options) -> Result<[&'a [u8]; 3], PasteError> {
    let map = opts.translation();
    if data.iter().any(|&byte| map[usize::from(byte)] != byte) {
        return Err(PasteError::MutableRequired);
    }

    Ok(opts.frame(data))
}

/// Why a paste could not be encoded from const data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PasteError {
    /// Returned if encoding requires a mutable copy of the data. This can
    /// only be returned if the input data type is const.
    MutableRequired,
}

/// The upstream name for [`PasteError`].
pub type Error = PasteError;

impl std::fmt::Display for PasteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MutableRequired => {
                f.write_str("paste encoding requires a mutable copy of the data")
            }
        }
    }
}

impl std::error::Error for PasteError {}

/// Encode the given data for pasting directly into a writer. This is the same
/// transformation as [`encode`] (unsafe bytes replaced, bracketed frame or
/// newline conversion per `opts`) but the data is copied exactly once: into
/// the staging buffer, where it is modified in place. This is the form to use
/// when the data is const and the result is being assembled into a single
/// buffer anyway.
///
/// The data is copied in chunks sized to [`WRITER_CHUNK_SIZE`], so any writer
/// works; a writer with less total capacity than it needs to hold at once
/// reports an [`std::io::Error`] as usual.
///
/// WARNING: The input data is not checked for safety. See [`is_safe`] and
/// [`is_safe_with`] to check if the data is safe to paste.
pub fn encode_writer<W: Write + ?Sized>(
    writer: &mut W,
    data: &[u8],
    opts: Options,
) -> io::Result<()> {
    if opts.bracketed {
        writer.write_all(BRACKETED_PREFIX)?;
    }

    // The byte transformations are position-independent, so the data can be
    // copied and encoded chunk by chunk. The frame returned by `encode` is
    // ignored since it's written around the whole data here.
    let mut staging = [0u8; WRITER_CHUNK_SIZE];
    let mut remaining = data;
    while !remaining.is_empty() {
        let n = remaining.len().min(staging.len());
        staging[..n].copy_from_slice(&remaining[..n]);
        let _ = encode(&mut staging[..n], opts);
        writer.write_all(&staging[..n])?;
        remaining = &remaining[n..];
    }

    if opts.bracketed {
        writer.write_all(BRACKETED_SUFFIX)?;
    }

    Ok(())
}

/// Returns true if the data looks safe to paste. Data is considered unsafe if
/// it contains any of the following:
///
/// - `\n` or `\r`: Line terminators can be used to inject commands. A
///   carriage return is what the Enter key sends, and an unbracketed paste
///   converts newlines to carriage returns anyway, so the two are equivalent
///   on the input stream. Other terminals that warn on multi-line pastes
///   (iTerm2, Windows Terminal, kitty) treat both bytes as line terminators
///   as well.
/// - `\x1b[201~`: This is the end of a bracketed paste. This can be used to
///   exit a bracketed paste and inject commands.
///
/// We consider any scenario unsafe regardless of current terminal state. For
/// example, even if bracketed paste mode is not active, we still consider
/// `\x1b[201~` unsafe. The existence of these types of bytes should raise
/// suspicion that the producer of the paste data is acting strangely.
pub fn is_safe(data: &[u8]) -> bool {
    !data.contains(&b'\r') && !data.contains(&b'\n') && !contains_bracketed_suffix(data)
}

/// Returns true if the data looks safe to paste given how it will be encoded.
/// This is the terminal-state-aware counterpart of [`is_safe`]:
///
/// - Bracketed (mode 2004 on): the program receives the data as one framed
///   unit, so line terminators are fine. The data is unsafe only if it
///   contains the end of the frame (`\x1b[201~`), which would let the rest of
///   the data escape the frame and inject commands.
/// - Unbracketed: the same rule as [`is_safe`].
///
/// Callers wanting the conservative rule regardless of terminal state should
/// use [`is_safe`] instead.
pub fn is_safe_with(data: &[u8], opts: Options) -> bool {
    if opts.bracketed {
        return !contains_bracketed_suffix(data);
    }
    is_safe(data)
}

/// Returns true if `data` contains the bracketed paste terminator.
fn contains_bracketed_suffix(data: &[u8]) -> bool {
    data.contains(&BRACKETED_SUFFIX[0])
        && data
            .windows(BRACKETED_SUFFIX.len())
            .any(|window| window == BRACKETED_SUFFIX)
}

/// An action may return plain text, indentation, and line endings. Other
/// control characters could act as keypresses or escape a paste frame.
pub(crate) fn is_action_paste_text(text: &str) -> bool {
    text.chars()
        .all(|ch| !ch.is_control() || matches!(ch, '\t' | '\n' | '\r'))
}

/// Encode an action's validated result without sending Enter or Tab as keys.
/// With no bracketed paste, only a single line of printable text can be sent.
pub(crate) fn encode_action_paste(text: String, opts: Options) -> Option<Vec<u8>> {
    if !opts.bracketed {
        return (!text.contains(['\r', '\n', '\t'])).then(|| text.into_bytes());
    }
    // Keep line boundaries, but never send a physical Enter (CR) within the
    // frame. In particular, don't expand Windows CRLF into two line breaks.
    let mut data = if text.contains('\r') {
        text.replace("\r\n", "\n").replace('\r', "\n").into_bytes()
    } else {
        text.into_bytes()
    };
    Some(encode(&mut data, opts).concat())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn action_paste_keeps_indented_lines_in_one_bracketed_frame() {
        let text = "first\r\n\tsecond\n\nlast\r".to_owned();
        assert!(is_action_paste_text(&text));
        assert_eq!(
            encode_action_paste(text, Options { bracketed: true }).unwrap(),
            b"\x1b[200~first\n\tsecond\n\nlast\n\x1b[201~",
        );
    }

    #[test]
    fn action_paste_rejects_control_keys_and_unsafe_unbracketed_input() {
        for text in ["\x1b[201~text", "word\x03", "word\x7f", "text\u{9b}201~"] {
            assert!(!is_action_paste_text(text));
        }
        for text in ["first\nsecond", "first\rsecond", "\tfirst"] {
            assert!(encode_action_paste(text.to_owned(), Options::default()).is_none());
        }
        assert_eq!(
            encode_action_paste("curl --head example.com".to_owned(), Options::default()).unwrap(),
            b"curl --head example.com",
        );
    }

    #[test]
    fn paste_encoders_agree_for_every_byte() {
        for bracketed in [false, true] {
            let opts = Options { bracketed };
            for byte in 0..=u8::MAX {
                let expected = if STRIP.contains(&byte) {
                    b' '
                } else if !bracketed && byte == b'\n' {
                    b'\r'
                } else {
                    byte
                };
                assert_eq!(encode(&mut [byte], opts)[1], &[expected]);
                assert_eq!(encode_const(&[byte], opts).is_ok(), byte == expected);
            }
        }
    }

    #[test]
    fn is_safe_data() {
        assert!(is_safe(b"hello"));
        assert!(is_safe(b"hello\tworld"));
        assert!(!is_safe(b"hello\n"));
        assert!(!is_safe(b"hello\nworld"));
        assert!(!is_safe(b"he\x1b[201~llo"));

        // A carriage return is the Enter key on the input stream, so it can
        // execute a command exactly like a newline.
        assert!(!is_safe(b"hello\r"));
        assert!(!is_safe(b"hello\rworld"));
        assert!(!is_safe(b"hello\r\nworld"));
        assert!(!is_safe(b"\r"));
    }

    #[test]
    fn is_safe_with_data() {
        // Bracketed: line terminators are fine, the frame terminator is not.
        assert!(is_safe_with(b"hello", Options { bracketed: true }));
        assert!(is_safe_with(b"hello\nworld", Options { bracketed: true }));
        assert!(is_safe_with(b"hello\rworld", Options { bracketed: true }));
        assert!(is_safe_with(b"hello\r\nworld", Options { bracketed: true }));
        assert!(!is_safe_with(
            b"he\x1b[201~llo",
            Options { bracketed: true }
        ));
        assert!(!is_safe_with(
            b"hello\n\x1b[201~",
            Options { bracketed: true }
        ));

        // Unbracketed: the conservative rule.
        assert!(is_safe_with(b"hello", Options { bracketed: false }));
        assert!(!is_safe_with(b"hello\nworld", Options { bracketed: false }));
        assert!(!is_safe_with(b"hello\rworld", Options { bracketed: false }));
        assert!(!is_safe_with(b"hello\r", Options { bracketed: false }));
        assert!(!is_safe_with(
            b"he\x1b[201~llo",
            Options { bracketed: false }
        ));
    }

    #[test]
    fn encode_writer_bracketed() {
        let mut out = Vec::new();
        encode_writer(&mut out, b"hel\x1blo\nworld", Options { bracketed: true }).unwrap();
        assert_eq!(b"\x1b[200~hel lo\nworld\x1b[201~", out.as_slice());
    }

    #[test]
    fn encode_writer_unbracketed() {
        let mut out = Vec::new();
        encode_writer(
            &mut out,
            b"hel\x00lo\r\nworld",
            Options { bracketed: false },
        )
        .unwrap();
        assert_eq!(b"hel lo\r\rworld", out.as_slice());
    }

    #[test]
    fn encode_writer_empty() {
        let mut out = Vec::new();
        encode_writer(&mut out, b"", Options { bracketed: true }).unwrap();
        assert_eq!(b"\x1b[200~\x1b[201~", out.as_slice());

        out.clear();
        encode_writer(&mut out, b"", Options { bracketed: false }).unwrap();
        assert_eq!(b"", out.as_slice());
    }

    #[test]
    fn encode_writer_chunks_through_a_small_staging_buffer() {
        // Exceed the staging buffer and put a byte to be transformed on a
        // chunk boundary so the per-chunk encoding is exercised.
        let mut data = vec![b'a'; WRITER_CHUNK_SIZE + 4];
        data[WRITER_CHUNK_SIZE - 1] = b'\n';
        data[WRITER_CHUNK_SIZE] = 0x1b;

        let mut out = Vec::new();
        encode_writer(&mut out, &data, Options { bracketed: true }).unwrap();

        let mut expected = Vec::new();
        expected.extend_from_slice(BRACKETED_PREFIX);
        expected.extend_from_slice(&data[..WRITER_CHUNK_SIZE - 1]);
        expected.push(b'\n');
        expected.push(b' ');
        expected.extend_from_slice(&data[WRITER_CHUNK_SIZE + 1..]);
        expected.extend_from_slice(BRACKETED_SUFFIX);
        assert_eq!(expected, out);
    }

    #[test]
    fn encode_writer_too_small() {
        /// A writer that only has a few bytes of total capacity.
        struct LimitedWriter {
            remaining: usize,
        }

        impl Write for LimitedWriter {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                if self.remaining < buf.len() {
                    return Err(io::Error::from(io::ErrorKind::WriteZero));
                }
                self.remaining -= buf.len();
                Ok(buf.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let mut writer = LimitedWriter { remaining: 4 };
        assert!(encode_writer(&mut writer, b"hello", Options { bracketed: true },).is_err());
    }

    #[test]
    fn max_frame_size() {
        let result = encode_const(b"", Options { bracketed: true }).unwrap();
        assert_eq!(MAX_FRAME_SIZE, result[0].len() + result[2].len());
    }

    #[test]
    fn encode_bracketed() {
        let mut data = *b"hello";
        let result = encode(&mut data, Options { bracketed: true });
        assert_eq!(b"\x1b[200~", result[0]);
        assert_eq!(b"hello", result[1]);
        assert_eq!(b"\x1b[201~", result[2]);
    }

    #[test]
    fn encode_unbracketed_no_newlines() {
        let mut data = *b"hello";
        let result = encode(&mut data, Options { bracketed: false });
        assert_eq!(b"", result[0]);
        assert_eq!(b"hello", result[1]);
        assert_eq!(b"", result[2]);
    }

    #[test]
    fn encode_unbracketed_newlines_const() {
        assert_eq!(
            Err(PasteError::MutableRequired),
            encode_const(b"hello\nworld", Options { bracketed: false })
        );
    }

    #[test]
    fn encode_unbracketed_newlines() {
        let mut data = *b"hello\nworld";
        let result = encode(&mut data, Options { bracketed: false });
        assert_eq!(b"", result[0]);
        assert_eq!(b"hello\rworld", result[1]);
        assert_eq!(b"", result[2]);
    }

    #[test]
    fn encode_unbracketed_windows_style_newline() {
        let mut data = *b"hello\r\nworld";
        let result = encode(&mut data, Options { bracketed: false });
        assert_eq!(b"", result[0]);
        assert_eq!(b"hello\r\rworld", result[1]);
        assert_eq!(b"", result[2]);
    }

    #[test]
    fn encode_strip_unsafe_bytes_const() {
        assert_eq!(
            Err(PasteError::MutableRequired),
            encode_const(b"hello\x00world", Options { bracketed: true })
        );
    }

    #[test]
    fn encode_strip_unsafe_bytes_mutable_bracketed() {
        let mut data = *b"hel\x1blo\x00world";
        let result = encode(&mut data, Options { bracketed: true });
        assert_eq!(b"\x1b[200~", result[0]);
        assert_eq!(b"hel lo world", result[1]);
        assert_eq!(b"\x1b[201~", result[2]);
    }

    #[test]
    fn encode_strip_unsafe_bytes_mutable_unbracketed() {
        let mut data = *b"hel\x03lo";
        let result = encode(&mut data, Options { bracketed: false });
        assert_eq!(b"", result[0]);
        assert_eq!(b"hel lo", result[1]);
        assert_eq!(b"", result[2]);
    }

    #[test]
    fn encode_strip_multiple_unsafe_bytes() {
        let mut data = [0x00, 0x08, 0x7F];
        let result = encode(&mut data, Options { bracketed: true });
        assert_eq!(b"   ", result[1]);
    }
}
