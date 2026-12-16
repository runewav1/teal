//! Terminal snapshot binary representation and codecs.
//!
//! This is a port of Ghostty's `src/terminal/snapshot/` package. It provides a
//! documented, binary-compatible representation of a complete terminal state.
//!
//! A snapshot is laid out so a terminal becomes functional as quickly as
//! possible: the active terminal state is sent first, followed by a `READY`
//! marker, and only then the complete scrollback history.
//!
//! ```text
//! +----------------------------------------+
//! | Envelope (`GHOSTSNP`, version 1)       |
//! +----------------------------------------+
//! | TERMINAL                               |
//! +----------------------------------------+
//! | SCREEN * terminal.screen_count         |
//! | PAGE * each screen.page_count          |
//! | KITTY_IMAGE_STORAGE (optional)         |
//! +----------------------------------------+
//! | CONTINUATION                           |
//! +----------------------------------------+
//! | READY                                  |
//! +----------------------------------------+
//! | KITTY_IMAGE_PAYLOAD (optional)         |
//! +----------------------------------------+
//! | HISTORY * terminal.screen_count        |
//! | PAGE * each history.page_count         |
//! | KITTY_IMAGE_PAGE_PLACEMENTS (optional) |
//! +----------------------------------------+
//! | FINISH                                 |
//! +----------------------------------------+
//! ```
//!
//! Records are independently framed with a fixed header carrying a tag, a
//! payload length, and a CRC32C over the tag, length, and payload. Unknown
//! record tags are skipped after their CRC is validated, which is how the
//! format grows without changing its version.
//!
//! # Divergences from Ghostty
//!
//! This port keeps the wire format and the public shape of the upstream
//! modules, but adapts the host-facing parts to Rust:
//!
//! - Encoding writes to a `&mut Vec<u8>` instead of a streaming
//!   `std.Io.Writer`; decoding reads from an in-memory `&[u8]`. A record
//!   payload is validated and sliced before it is decoded. This is the same
//!   wire format, but the encoder's one-payload scratch buffer and the
//!   decoder's borrowed/streaming payload paths are not needed.
//! - `encode` takes `&mut Terminal` because reading a compressed page for
//!   encoding uses the page list's restore-on-access path. Upstream's
//!   `*const Terminal` relies on interior pointers for the same operation.
//! - Pages are addressed with [`NodeId`](super::pagelist::NodeId) and tracked
//!   pins with [`PinId`](super::pagelist::PinId) instead of pointers.
//! - Decoded values own their strings (`Vec<u8>` / `Vec<u32>`) instead of
//!   borrowing an allocator.
//! - `PageList` does not expose its explicit byte/line scrollback limits, so
//!   canonical TERMINAL records always encode "unlimited" limits. This is a
//!   lossy adaptation for terminals created with explicit limits.
//! - The native Kitty keyboard stack has private slots, so only its current
//!   flags round-trip through a snapshot; the stack index and the other seven
//!   entries are not preserved.
//! - `std.testing.FailingAllocator` has no std equivalent, so allocation
//!   failure injection tests are omitted.
//! - Fixtures are parsed at runtime instead of compile time, and a mismatch
//!   reports the first differing byte instead of writing a candidate file.
//!
//! # Omitted upstream tests
//!
//! Six upstream tests are not ported because they depend on host
//! infrastructure this port does not expose:
//!
//! - `snapshot.decode` allocation-failure transactionality and the SCREEN
//!   allocation-failure tests use `std.testing.FailingAllocator`, which has no
//!   std equivalent.
//! - The PAGE test that injects a reader failure needs a custom failing
//!   `std.Io.Reader`.
//! - The hyperlink allocation-failure test uses the same failing allocator.
//! - The compressed-active-suffix SCREEN test mutates a node's private storage
//!   representation to force an unsupported page state.
//! - `decode drops history beyond the declared scrollback limits` requires
//!   reading `PageList`'s private explicit scrollback limits.
//!
//! Every other upstream snapshot test is ported.
//!
//! Unknown semantic values are normalized while decoding; structural fields
//! (dimensions, counts, record framing, CRC, marker positions, and screen
//! routing) remain strict.

use std::fmt;

use super::pagelist::NodeId;

pub mod checkpoint;
pub mod continuation;
pub mod envelope;
/// Test-only golden fixture support. The module is not part of the public
/// production surface.
#[cfg(test)]
pub mod fixture;
pub mod grid;
pub mod history;
pub mod hyperlink;
pub mod io;
pub mod kitty;
pub mod page;
pub mod record;
pub mod screen;
pub mod style;
pub mod terminal;

mod codec;

pub(crate) use codec::HistoryStreamDecoder;
pub use codec::{
    Continuation, DecodeExactError, DecodeOptions, Decoded, Decoder, EncodeOptions, Progress,
    decode, decode_exact, decode_history, encode, encode_split, encode_split_with,
};
pub(crate) use record::HistoryReader;
pub use record::Tag;

/// Every structural or semantic error a snapshot codec can return.
///
/// Upstream models these as narrow Zig error sets per codec. Rust uses one
/// error type so callers can propagate errors without a combinatorial set of
/// conversions; the variant names match the upstream error names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// The envelope magic is not `GHOSTSNP`.
    InvalidMagic,
    /// The envelope version is not supported by this build.
    UnsupportedVersion,
    /// The input ended before the declared bytes were available.
    EndOfStream,
    /// A record's CRC32C does not match its contents.
    InvalidChecksum,
    /// A decoder did not consume exactly the declared payload.
    PayloadNotExhausted,
    /// The record tag is not the kind the decoder expected.
    UnexpectedRecordTag,
    /// The payload length cannot be represented by a record's `u32` length.
    PayloadTooLarge,
    /// A continuation byte sequence is not canonical replay state.
    NoPendingState,
    /// Replaying the continuation would repeat a committed effect.
    ReplayWouldCommit,
    /// A continuation has bytes before the start of its unfinished state.
    NonCanonicalContinuation,
    /// The continuation payload exceeds the caller's limit.
    ContinuationLimitExceeded,
    /// A style color kind is not defined by version 1.
    InvalidColorKind,
    /// Bytes unused by a style color kind are not zero.
    InvalidColor,
    /// A style underline kind is not defined by version 1.
    InvalidUnderline,
    /// One or more reserved style flag bits are set.
    InvalidFlags,
    /// A style's trailing reserved field is not zero.
    InvalidReserved,
    /// A hyperlink kind is not defined by version 1.
    InvalidKind,
    /// A hyperlink URI must contain at least one byte.
    InvalidUri,
    /// An explicit hyperlink ID must contain at least one byte.
    InvalidExplicitId,
    /// A string does not fit the version 1 length field.
    StringTooLong,
    /// Wide and spacer cells do not form a valid row.
    InvalidWideCell,
    /// One cell's grapheme suffix exceeds the entry's codepoint count.
    TooManyGraphemes,
    /// A row declares more encoded cells than the grid has columns.
    InvalidRowCellCount,
    /// Terminal or page dimensions are zero.
    InvalidDimensions,
    /// A decoded page capacity exceeds the maximum page size.
    PageTooLarge,
    /// A caller-provided page has a different capacity than advertised.
    InvalidDestinationCapacity,
    /// A HISTORY screen key is not defined by version 1.
    InvalidKey,
    /// A sequence has more pages than its header can declare.
    PageCountOverflow,
    /// A HISTORY record names a different screen than expected.
    UnexpectedScreenKey,
    /// A screen already has complete pages before its active area.
    ExistingHistory,
    /// Cursor flags contain reserved bits.
    InvalidCursorFlags,
    /// A charset state cannot be represented on the wire.
    InvalidCharsetState,
    /// The Kitty keyboard stack index is out of range.
    InvalidKittyKeyboardIndex,
    /// Kitty keyboard flags contain reserved bits.
    InvalidKittyKeyboardFlags,
    /// Saved cursor flags contain reserved bits.
    InvalidSavedCursorFlags,
    /// A SCREEN must declare at least one PAGE.
    InvalidPageCount,
    /// A scrolled region is outside the terminal dimensions.
    InvalidScrollingRegion,
    /// The screen count is not one or two.
    InvalidScreenCount,
    /// The active screen key is not among the declared screens.
    InvalidActiveScreenKey,
    /// The previous codepoint is not a Unicode scalar value.
    InvalidPreviousCodepoint,
    /// A scrollback limit cannot be encoded.
    InvalidScrollbackLimit,
    /// A native scrollback limit overflows the wire field.
    ScrollbackLimitOverflow,
    /// Tab stops do not match the terminal width.
    InvalidTabStops,
    /// The palette overrides are inconsistent with the current palette.
    InvalidPalette,
    /// More than one SCREEN names the same key.
    DuplicateScreen,
    /// `next` was called before `ready` completed successfully.
    DecoderNotReady,
    /// A prior `next` call failed and invalidated the stream position.
    DecoderFailed,
    /// A HISTORY names a key not declared by TERMINAL.
    UnexpectedHistoryKey,
    /// More than one HISTORY names the same key.
    DuplicateHistory,
    /// A history page cannot join a native page list.
    InvalidPageDimensions,
    /// The total row count overflowed.
    RowCountOverflow,
    /// The total page byte count overflowed.
    PageSizeOverflow,
    /// The page would exceed the scrollback byte limit.
    MaxSizeExceeded,
    /// The page would exceed the scrollback line limit.
    MaxLinesExceeded,
    /// A page-list or allocation operation ran out of memory.
    OutOfMemory,
    /// A page-list operation ran out of address space.
    OutOfSpace,
    /// A builder finished without any pages.
    NoPages,
    /// A builder finished with fewer rows than the active area needs.
    InsufficientRows,
    /// FINISH was followed by additional bytes.
    TrailingData,
    /// A Kitty record names an unknown or unexpected screen.
    UnexpectedKittyKey,
    /// A native page failed its integrity check.
    InvalidPage,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for Error {}

/// The result type shared by all snapshot codecs.
pub type Result<T> = std::result::Result<T, Error>;

impl From<io::Error> for Error {
    fn from(_: io::Error) -> Self {
        Self::EndOfStream
    }
}

impl From<super::pagelist::PageError> for Error {
    fn from(value: super::pagelist::PageError) -> Self {
        match value {
            super::pagelist::PageError::OutOfMemory => Self::OutOfMemory,
            super::pagelist::PageError::OutOfSize | super::pagelist::PageError::OutOfSpace => {
                Self::OutOfSpace
            }
        }
    }
}

impl From<super::pagelist::BuilderError> for Error {
    fn from(value: super::pagelist::BuilderError) -> Self {
        use super::pagelist::BuilderError;
        match value {
            BuilderError::OutOfMemory => Self::OutOfMemory,
            BuilderError::InvalidDimensions | BuilderError::InvalidPageDimensions => {
                Self::InvalidPageDimensions
            }
            BuilderError::NoPages => Self::NoPages,
            BuilderError::InsufficientRows => Self::InsufficientRows,
        }
    }
}

impl From<super::pagelist::FinalizeError> for Error {
    fn from(value: super::pagelist::FinalizeError) -> Self {
        use super::pagelist::FinalizeError;
        match value {
            FinalizeError::InvalidPageDimensions => Self::InvalidPageDimensions,
            FinalizeError::RowCountOverflow => Self::RowCountOverflow,
            FinalizeError::PageSizeOverflow => Self::PageSizeOverflow,
            FinalizeError::MaxSizeExceeded => Self::MaxSizeExceeded,
            FinalizeError::MaxLinesExceeded => Self::MaxLinesExceeded,
        }
    }
}

/// A screen key used by the record codecs.
///
/// This re-exports the terminal's screen key so record codecs and callers use
/// the same type and do not need to convert.
pub type ScreenKey = super::screen_set::Key;

/// Identity of one page in a page list, used by Kitty placement pins.
pub type PageNode = NodeId;

pub(crate) const fn screen_key_code(key: ScreenKey) -> u16 {
    match key {
        ScreenKey::Primary => 0,
        ScreenKey::Alternate => 1,
    }
}

pub(crate) const fn screen_key_from_code(raw: u16) -> Option<ScreenKey> {
    match raw {
        0 => Some(ScreenKey::Primary),
        1 => Some(ScreenKey::Alternate),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn ref_all_decls() {
        let _ = super::encode;
        let _ = super::decode;
        let _ = super::decode_exact;
        let _ = super::envelope::encode;
        let _ = super::record::Reader::next_header;
        let _ = super::checkpoint::Kind::Ready;
        let _ = super::continuation::Value::Ground;
        let _ = super::style::LEN;
        let _ = super::hyperlink::encode;
        let _ = super::grid::StyleRemap::empty;
        let _ = super::page::Header::LEN;
        let _ = super::history::Header::LEN;
        let _ = super::screen::Header::LEN;
        let _ = super::terminal::Header::LEN;
        let _ = super::kitty::Counts::default();
        let _ = super::fixture::parse("");
    }
}
