//! Highlights are any contiguous sequences of cells that should be called out
//! in some way, most commonly for text selection but also search results or
//! any other purpose.
//!
//! Within the terminal package, a highlight is a generic concept that
//! represents a range of cells.
//!
//! This is a port of `src/terminal/highlight.zig`.
//!
//! # Divergence from Ghostty
//!
//! - `Screen` is not ported, so tracked highlights operate directly on a
//!   [`PageList`]: [`Tracked::init`], [`Tracked::deinit`], and
//!   [`Untracked::track`] take `&mut PageList` instead of `*Screen`.
//! - Tracked pins are stored as [`PinId`] slot identities rather than `*Pin`
//!   pointers. [`Tracked::init_assume`] therefore accepts ids, and callers are
//!   still responsible for not deinitializing assumed highlights.
//! - Tracking cannot fail (there is no allocator error to propagate), so the
//!   `errdefer` cleanup from upstream is unnecessary.
//! - [`Flattened`] owns a `Vec<Chunk>` instead of a `std.MultiArrayList`, so no
//!   allocator parameter is taken and cloning is the derived [`Clone`]
//!   implementation. [`Flattened::deinit`] remains available for symmetry with
//!   upstream, but [`Drop`] already releases the chunks.
//! - [`Chunk::node`] is a [`NodeId`] instead of a page node pointer.
//! - Upstream's `Flattened.init` stores the end column in a misspelled `end_x`
//!   field; this port assigns the documented `bot_x` field instead.

use super::pagelist::{Direction, NodeId, PageList, Pin, PinId};
use super::size::CellCountInt;

// NOTE: The plan is for highlights to ultimately replace Selection
// completely. Selection is deeply tied to various parts of the Ghostty
// internals so this may take some time.

/// An untracked highlight is a highlight that stores its highlighted area as a
/// top-left and bottom-right screen pin.
///
/// Since it is untracked, the pins are only valid for the current terminal
/// state and may not be safe to use after any terminal modifications.
///
/// For rectangle highlights/selections, the downstream consumer of this code
/// is expected to interpret the pins in whatever shape they want. For example,
/// a rectangular selection would interpret the pins as setting the x bounds
/// for each row between `start.y` and `end.y`.
///
/// To simplify all operations, `start` must be before or equal to `end`.
#[derive(Debug, Clone, Copy)]
pub struct Untracked {
    /// Top-left corner of the highlighted area.
    pub start: Pin,
    /// Bottom-right corner of the highlighted area.
    pub end: Pin,
}

impl Untracked {
    /// Convert this highlight into a tracked highlight.
    pub fn track(&self, pages: &mut PageList) -> Tracked {
        Tracked::init(pages, self.start, self.end)
    }

    /// True if both highlights cover the same pins.
    ///
    /// The pin's `garbage` flag is ignored, matching [`Pin::eql`].
    pub fn eql(self, other: Untracked) -> bool {
        self.start.eql(other.start) && self.end.eql(other.end)
    }
}

impl PartialEq for Untracked {
    fn eq(&self, other: &Self) -> bool {
        self.start.eql(other.start) && self.end.eql(other.end)
    }
}

impl Eq for Untracked {}

/// A tracked highlight is a highlight that stores its highlighted area as
/// tracked pins within a page list.
///
/// A tracked highlight ensures that the pins remain valid even as the terminal
/// state changes. Because of this, tracked highlights have more operations
/// available to them.
///
/// There is more overhead to creating and maintaining tracked highlights. If
/// you're manipulating highlights that are untracked and you're sure that the
/// terminal state won't change, you can use [`Tracked::init_assume`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tracked {
    /// Tracked identity of the start pin.
    pub start: PinId,
    /// Tracked identity of the end pin.
    pub end: PinId,
}

impl Tracked {
    /// Create a tracked highlight from untracked pins.
    ///
    /// Both pins are registered with the page list and will be kept valid
    /// until [`Tracked::deinit`] is called.
    pub fn init(pages: &mut PageList, start: Pin, end: Pin) -> Tracked {
        let start = pages.track_pin(start);
        let end = pages.track_pin(end);
        Tracked { start, end }
    }

    /// Initialize a tracked highlight from pins that are already tracked.
    ///
    /// This allows callers to perform tracked operations without the overhead
    /// of tracking the pins, if the caller can guarantee that the pins are
    /// already tracked or that the terminal state will not change.
    ///
    /// Do not call [`Tracked::deinit`] on highlights created with this
    /// function.
    pub fn init_assume(start: PinId, end: PinId) -> Tracked {
        Tracked { start, end }
    }

    /// Release the tracked pins back to the page list.
    ///
    /// Do not call this for highlights created with [`Tracked::init_assume`].
    pub fn deinit(self, pages: &mut PageList) {
        pages.untrack_pin(self.end);
        pages.untrack_pin(self.start);
    }
}

/// A flattened highlight is a highlight that stores its highlighted area as a
/// list of page chunks.
///
/// This representation allows for traversing the entire highlighted area
/// without needing to read any terminal state or dereference any page nodes
/// (which may have been pruned).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Flattened {
    /// The page chunks that make up this highlight.
    ///
    /// This handles the y bounds since `chunks[0].start` is the first
    /// highlighted row and `chunks[len - 1].end` is the last highlighted row
    /// (exclusive).
    pub chunks: Vec<Chunk>,

    /// The x bound of the highlight on its first row.
    ///
    /// `bot_x` may be less than `top_x` for typical left-to-right highlights:
    /// the selection can start to the right of where it ends on a lower row.
    pub top_x: CellCountInt,

    /// The x bound of the highlight on its last row.
    pub bot_x: CellCountInt,
}

/// A flattened chunk is almost identical to a [`super::pagelist::Chunk`], but
/// the node's serial number is copied in too.
///
/// This lets the flattened highlight stay robust for comparisons and validity
/// checks against the [`PageList`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Chunk {
    /// The page containing these rows.
    pub node: NodeId,
    /// The page's serial at the time the highlight was flattened.
    pub serial: u64,
    /// Start row index (inclusive) within the page.
    pub start: CellCountInt,
    /// End row index (exclusive) within the page.
    pub end: CellCountInt,
}

impl Flattened {
    /// A flattened highlight with no chunks and zero x bounds.
    pub const EMPTY: Self = Self {
        chunks: Vec::new(),
        top_x: 0,
        bot_x: 0,
    };

    /// Flatten the range between two pins into page chunks.
    pub fn init(pages: &PageList, start: Pin, end: Pin) -> Flattened {
        let mut chunks = Vec::new();
        let mut it = pages.pin_page_iterator(start, Direction::RightDown, Some(end));
        while let Some(chunk) = it.next(pages) {
            chunks.push(Chunk {
                node: chunk.node,
                serial: pages.node(chunk.node).serial,
                start: chunk.start,
                end: chunk.end,
            });
        }
        Flattened {
            chunks,
            top_x: start.x,
            bot_x: end.x,
        }
    }

    /// Release the owned chunks.
    ///
    /// The chunks are also released by [`Drop`]; this method exists to make
    /// the release explicit at call sites, mirroring upstream's `deinit`.
    pub fn deinit(self) {}

    /// The start pin of the highlighted area.
    ///
    /// # Panics
    ///
    /// Panics if the highlight has no chunks.
    pub fn start_pin(&self) -> Pin {
        let chunk = self.chunks.first().expect("flattened highlight is empty");
        Pin::at(chunk.node, self.top_x, chunk.start)
    }

    /// The end pin of the highlighted area.
    ///
    /// # Panics
    ///
    /// Panics if the highlight has no chunks.
    pub fn end_pin(&self) -> Pin {
        let chunk = self.chunks.last().expect("flattened highlight is empty");
        Pin::at(chunk.node, self.bot_x, chunk.end - 1)
    }

    /// Convert to an untracked highlight.
    pub fn untracked(&self) -> Untracked {
        // Reuse the first and last chunk directly, as upstream does, to avoid
        // two separate lookups.
        let first = self.chunks.first().expect("flattened highlight is empty");
        let last = self.chunks.last().expect("flattened highlight is empty");
        Untracked {
            start: Pin::at(first.node, self.top_x, first.start),
            end: Pin::at(last.node, self.bot_x, last.end - 1),
        }
    }
}
