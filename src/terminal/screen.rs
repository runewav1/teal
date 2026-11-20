//! Terminal screen state: pages, cursor, printing, scrolling, and resizing.
//!
//! This is a port of `src/terminal/Screen.zig`.
//!
//! # Divergence from Ghostty
//!
//! - The cursor's cached `page_row` and `page_cell` raw pointers are not
//!   stored. The cursor keeps a tracked [`PageList`] pin and row/cell
//!   addresses are derived from it on demand. This keeps every intermediate
//!   state coherent when a page is replaced or a row is moved, at the cost of
//!   some extra page lookups in hot paths.
//! - The allocator and I/O parameters are omitted. Values that Ghostty owns
//!   through an allocator (hyperlinks) are owned Rust values.
//! - `Selection`, selection-string helpers, `StringMap`, `ScreenFormatter`,
//!   `PinMap`, and the C ABI types are not ported. The methods that depend on
//!   them are omitted rather than stubbed.
//! - Kitty graphics image storage is not ported. The `kitty_images` field and
//!   all kitty graphics branches are omitted.
//! - Unicode width and grapheme tables are not ported. [`codepoint_width`]
//!   covers ASCII, common zero-width combining ranges, and the common wide /
//!   CJK / emoji ranges. Grapheme clustering (mode 2027) is not implemented;
//!   zero-width codepoints are attached to the previous cell as grapheme data,
//!   matching Ghostty with clustering disabled.
//! - The fastest scrolling special cases in Ghostty rotate rows in place. The
//!   equivalent row rotations are performed here with safe slice rotations.
//! - `dumpString`/`dumpStringAlloc` are formatter-backed upstream. A small
//!   plain-text serializer is provided for tests and for callers that need the
//!   same output. It is not the `ScreenFormatter`.
//!
//! # Safety
//!
//! Terminal pages expose their cells through raw pointers. Every `unsafe`
//! block in this module documents that the row/cell pointer came from the page
//! that currently owns the referenced row, which is guaranteed because the
//! pointer is obtained from [`PageList::pin_row_and_cell`] immediately before
//! use.

use super::ansi;
use super::charsets;
use super::hyperlink;
use super::kitty;
use super::osc::semantic_prompt;
use super::page::{self, Cell, Page, Row, RowAndCell, Wide};
use super::pagelist::{
    self, CellSubset, Direction, NodeId, PageList, Pin, PinId, Scroll as PageScroll,
};
use super::point::{Coordinate, Point, Tag};
use super::selection::{Bounds, Selection};
use super::size::{self, CellCountInt};
use super::style;

/// The visual cursor style.
pub use super::cursor::Style as CursorStyle;

/// The width of a codepoint in terminal cells.
///
/// This is a deliberately small replacement for Ghostty's generated Unicode
/// table. It covers ASCII, the common combining/zero-width ranges, and the
/// common wide, CJK, and emoji ranges. Codepoints outside those ranges are
/// treated as width one. Tests that require the full Unicode tables are
/// documented as deferred.
pub fn codepoint_width(c: u32) -> usize {
    // ASCII. Controls have no width; printable ASCII is one cell.
    if c < 0x20 || c == 0x7F {
        return 0;
    }
    if c < 0x7F {
        return 1;
    }
    if c < 0xA0 {
        return 0;
    }

    // Zero-width combining and format characters.
    if matches!(
        c,
        0x0300..=0x036F
            | 0x0483..=0x0489
            | 0x0591..=0x05BD
            | 0x05BF
            | 0x05C1..=0x05C2
            | 0x05C4..=0x05C5
            | 0x05C7
            | 0x0610..=0x061A
            | 0x064B..=0x065F
            | 0x0670
            | 0x06D6..=0x06DC
            | 0x06DF..=0x06E4
            | 0x06E7..=0x06E8
            | 0x06EA..=0x06ED
            | 0x0711
            | 0x0730..=0x074A
            | 0x07A6..=0x07B0
            | 0x07EB..=0x07F3
            | 0x0816..=0x0819
            | 0x081B..=0x0823
            | 0x0825..=0x0827
            | 0x0829..=0x082D
            | 0x0859..=0x085B
            | 0x08D3..=0x08E1
            | 0x08E3..=0x0902
            | 0x093A
            | 0x093C
            | 0x0941..=0x0948
            | 0x094D
            | 0x0951..=0x0957
            | 0x0962..=0x0963
            | 0x0981
            | 0x09BC
            | 0x09C1..=0x09C4
            | 0x09CD
            | 0x0A01..=0x0A02
            | 0x0A3C
            | 0x0A41..=0x0A42
            | 0x0A47..=0x0A48
            | 0x0A4B..=0x0A4D
            | 0x0A70..=0x0A71
            | 0x0A81..=0x0A82
            | 0x0ABC
            | 0x0AC1..=0x0AC5
            | 0x0AC7..=0x0AC8
            | 0x0ACD
            | 0x0B01
            | 0x0B3C
            | 0x0B3F
            | 0x0B41..=0x0B44
            | 0x0B4D
            | 0x0E31
            | 0x0E34..=0x0E3A
            | 0x0E47..=0x0E4E
            | 0x1AB0..=0x1AFF
            | 0x1DC0..=0x1DFF
            | 0x20D0..=0x20FF
            | 0xFE00..=0xFE0F
            | 0xFE20..=0xFE2F
            | 0xE0100..=0xE01EF
            | 0x200B..=0x200F
            | 0x202A..=0x202E
            | 0x2060..=0x206F
            | 0xFEFF
    ) {
        return 0;
    }

    // Common wide, CJK, and emoji ranges.
    if matches!(
        c,
        0x1100..=0x115F
            | 0x231A..=0x231B
            | 0x2329..=0x232A
            | 0x23E9..=0x23EC
            | 0x23F0
            | 0x23F3
            | 0x25FD..=0x25FE
            | 0x2614..=0x2615
            | 0x2648..=0x2653
            | 0x267F
            | 0x2693
            | 0x26A1
            | 0x26AA..=0x26AB
            | 0x26BD..=0x26BE
            | 0x26C4..=0x26C5
            | 0x26CE
            | 0x26D4
            | 0x26EA
            | 0x26F2..=0x26F3
            | 0x26F5
            | 0x26FA
            | 0x26FD
            | 0x2705
            | 0x270A..=0x270B
            | 0x2728
            | 0x274C
            | 0x274E
            | 0x2753..=0x2755
            | 0x2757
            | 0x2795..=0x2797
            | 0x27B0
            | 0x27BF
            | 0x2B1B..=0x2B1C
            | 0x2B50
            | 0x2B55
            | 0x2E80..=0x303E
            | 0x3041..=0x33FF
            | 0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xA000..=0xA4CF
            | 0xA960..=0xA97F
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFE10..=0xFE19
            | 0xFE30..=0xFE6F
            | 0xFF00..=0xFF60
            | 0xFFE0..=0xFFE6
            | 0x1F004
            | 0x1F0CF
            | 0x1F18E
            | 0x1F191..=0x1F19A
            | 0x1F200..=0x1F320
            | 0x1F32D..=0x1F335
            | 0x1F337..=0x1F37C
            | 0x1F37E..=0x1F393
            | 0x1F3A0..=0x1F3CA
            | 0x1F3CF..=0x1F3D3
            | 0x1F3E0..=0x1F3F0
            | 0x1F3F4
            | 0x1F3F8..=0x1F43E
            | 0x1F440
            | 0x1F442..=0x1F4FC
            | 0x1F4FF..=0x1F53D
            | 0x1F54B..=0x1F54E
            | 0x1F550..=0x1F567
            | 0x1F57A
            | 0x1F595..=0x1F596
            | 0x1F5A4
            | 0x1F5FB..=0x1F64F
            | 0x1F680..=0x1F6C5
            | 0x1F6CC
            | 0x1F6D0..=0x1F6D2
            | 0x1F6D5..=0x1F6D7
            | 0x1F6EB..=0x1F6EC
            | 0x1F6F4..=0x1F6FC
            | 0x1F7E0..=0x1F7EB
            | 0x1F90C..=0x1F93A
            | 0x1F93C..=0x1F945
            | 0x1F947..=0x1F978
            | 0x1F97A..=0x1F9CB
            | 0x1F9CD..=0x1F9FF
            | 0x1FA70..=0x1FA74
            | 0x1FA78..=0x1FA7A
            | 0x1FA80..=0x1FA86
            | 0x1FA90..=0x1FAA8
            | 0x1FAB0..=0x1FAB6
            | 0x1FAC0..=0x1FAC2
            | 0x1FAD0..=0x1FAD6
            | 0x20000..=0x2FFFD
            | 0x30000..=0x3FFFD
    ) {
        return 2;
    }

    1
}

/// The screen dirty flags used by the renderer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Dirty {
    /// The selection was set or unset, regardless of whether it changed.
    pub selection: bool,

    /// An OSC8 hyperlink is hovered, so links may span lines and the full
    /// screen is dirty.
    pub hyperlink_hover: bool,
}

/// Semantic prompt (OSC 133) screen state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SemanticPrompt {
    /// Whether this screen has ever had prompt or input content.
    pub seen: bool,

    /// The click handling requested by the most recent OSC 133 command.
    pub click: SemanticClick,
}

impl SemanticPrompt {
    /// The disabled state.
    pub const DISABLED: Self = Self {
        seen: false,
        click: SemanticClick::None,
    };
}

impl Default for SemanticPrompt {
    fn default() -> Self {
        Self::DISABLED
    }
}

/// The click handling mode for semantic prompt content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SemanticClick {
    /// No click handling.
    None,
    /// The application handles click events through SGR mouse events.
    ClickEvents(semantic_prompt::ClickEvents),
    /// Click-to-move-cursor is supported with the given kind.
    Cl(semantic_prompt::Click),
}

/// The cursor position and state.
#[derive(Debug, Clone)]
pub struct Cursor {
    /// The x/y position within the active area.
    pub x: CellCountInt,
    pub y: CellCountInt,

    /// The visual style of the cursor.
    pub cursor_style: CursorStyle,

    /// The "last column flag": the next print forces a soft wrap.
    pub pending_wrap: bool,

    /// Whether newly printed characters are protected.
    pub protected: bool,

    /// The active style value.
    pub style: style::Style,

    /// The active style ID on the cursor's page.
    pub style_id: style::Id,

    /// The active hyperlink ID, or zero for none.
    pub hyperlink_id: hyperlink::Id,

    /// The implicit hyperlink ID counter.
    pub hyperlink_implicit_id: size::OffsetInt,

    /// The heap-owned hyperlink state. In Zig this is a pointer because it is
    /// frequently null; here it is an owned optional value.
    pub hyperlink: Option<hyperlink::Hyperlink>,

    /// The semantic content type applied to newly written cells.
    pub semantic_content: page::SemanticContent,
    /// Whether the semantic content is cleared at end of line.
    pub semantic_content_clear_eol: bool,

    /// The tracked pin where the cursor is located.
    pub page_pin: PinId,
}

impl Cursor {
    /// Create a cursor at the given tracked pin with default state.
    pub fn new(page_pin: PinId) -> Self {
        Self {
            x: 0,
            y: 0,
            cursor_style: CursorStyle::Block,
            pending_wrap: false,
            protected: false,
            style: style::Style::DEFAULT,
            style_id: style::DEFAULT_ID,
            hyperlink_id: 0,
            hyperlink_implicit_id: 0,
            hyperlink: None,
            semantic_content: page::SemanticContent::Output,
            semantic_content_clear_eol: false,
            page_pin,
        }
    }
}

/// Saved cursor state (DECSC).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SavedCursor {
    pub x: CellCountInt,
    pub y: CellCountInt,
    pub style: style::Style,
    pub protected: bool,
    pub pending_wrap: bool,
    pub origin: bool,
    pub charset: CharsetState,
}

/// The charset translation state for GL/GR and single shifts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CharsetState {
    /// The graphical charsets by slot.
    pub charsets: CharsetArray,
    /// The slot used for 7-bit printable characters.
    pub gl: charsets::Slots,
    /// The slot used for 8-bit printable characters.
    pub gr: charsets::Slots,
    /// A slot used for exactly one character.
    pub single_shift: Option<charsets::Slots>,
}

impl Default for CharsetState {
    fn default() -> Self {
        Self {
            charsets: CharsetArray::default(),
            gl: charsets::Slots::G0,
            gr: charsets::Slots::G2,
            single_shift: None,
        }
    }
}

/// The four graphical charset slots.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CharsetArray {
    pub g0: charsets::Charset,
    pub g1: charsets::Charset,
    pub g2: charsets::Charset,
    pub g3: charsets::Charset,
}

impl Default for CharsetArray {
    fn default() -> Self {
        Self {
            g0: charsets::Charset::Utf8,
            g1: charsets::Charset::Utf8,
            g2: charsets::Charset::Utf8,
            g3: charsets::Charset::Utf8,
        }
    }
}

impl CharsetArray {
    /// Get the charset for a slot.
    pub fn get(&self, slot: charsets::Slots) -> charsets::Charset {
        match slot {
            charsets::Slots::G0 => self.g0,
            charsets::Slots::G1 => self.g1,
            charsets::Slots::G2 => self.g2,
            charsets::Slots::G3 => self.g3,
        }
    }

    /// Set the charset for a slot.
    pub fn set(&mut self, slot: charsets::Slots, set: charsets::Charset) {
        match slot {
            charsets::Slots::G0 => self.g0 = set,
            charsets::Slots::G1 => self.g1 = set,
            charsets::Slots::G2 => self.g2 = set,
            charsets::Slots::G3 => self.g3 = set,
        }
    }
}

/// Screen creation options.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Options {
    pub cols: CellCountInt,
    pub rows: CellCountInt,

    /// Maximum scrollback bytes. `None` is unlimited, zero disables
    /// scrollback, and other values are clamped by the page list.
    pub max_scrollback_bytes: Option<usize>,

    /// Maximum physical scrollback rows, excluding the active area.
    pub max_scrollback_lines: Option<usize>,
}

impl Options {
    /// A simple 80x24 terminal with no scrollback.
    pub const DEFAULT: Self = Self {
        cols: 80,
        rows: 24,
        max_scrollback_bytes: Some(0),
        max_scrollback_lines: None,
    };
}

impl Default for Options {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Memory usage of a screen.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MemoryUsage {
    /// Page memory.
    pub pages: pagelist::MemoryUsage,
    /// Kitty image bytes. Always zero because image storage is not ported.
    pub image_bytes: usize,
}

/// The screen: pages plus cursor and printing state.
pub struct Screen {
    /// The pages that hold all cell and scrollback data.
    pub pages: PageList,

    /// True when scrollback is disabled entirely.
    pub no_scrollback: bool,

    /// The current cursor.
    pub cursor: Cursor,

    /// The saved cursor, if any.
    pub saved_cursor: Option<SavedCursor>,

    /// The active selection, if any. Use [`Screen::select`] to set it.
    pub selection: Option<Selection>,

    /// The charset state.
    pub charset: CharsetState,

    /// The most recent protected mode.
    pub protected_mode: ansi::ProtectedMode,

    /// The Kitty keyboard protocol stack.
    pub kitty_keyboard: kitty::key::FlagStack,

    /// Semantic prompt state.
    pub semantic_prompt: SemanticPrompt,

    /// Dirty flags for the renderer.
    pub dirty: Dirty,
}

/// Failure to initialize a screen.
pub type InitError = pagelist::PageError;

/// Failure to resize a screen.
pub type ResizeError = pagelist::ResizeError;

impl Screen {
    /// Initialize a screen with the given dimensions and scrollback limits.
    pub fn init(opts: Options) -> Result<Self, InitError> {
        let mut pages = PageList::init(pagelist::Options {
            cols: opts.cols,
            rows: opts.rows,
            max_size: opts.max_scrollback_bytes,
            max_lines: opts.max_scrollback_lines,
        })?;

        let first = pages.first().expect("new page list is empty");
        let cursor_pin = pages.track_pin(Pin::new(first));

        Ok(Self {
            pages,
            no_scrollback: opts.max_scrollback_bytes == Some(0),
            cursor: Cursor::new(cursor_pin),
            saved_cursor: None,
            selection: None,
            charset: CharsetState::default(),
            protected_mode: ansi::ProtectedMode::Off,
            kitty_keyboard: kitty::key::FlagStack::default(),
            semantic_prompt: SemanticPrompt::DISABLED,
            dirty: Dirty::default(),
        })
    }

    /// Release the screen. Owned Rust values are released on drop.
    pub fn deinit(self) {}

    /// Ensure screen-specific state is coherent.
    ///
    /// This intentionally does not walk every page; callers that need that
    /// can call [`PageList::assert_integrity`].
    pub fn assert_integrity(&self) {
        if self.pages.cols == 0 || self.pages.rows == 0 {
            return;
        }
        debug_assert!(self.cursor.x < self.pages.cols);
        debug_assert!(self.cursor.y < self.pages.rows);

        let pin = self.pages.tracked_pin(self.cursor.page_pin);
        if let Some(pt) = self.pages.point_from_pin(Tag::Active, pin) {
            debug_assert_eq!(self.cursor.x, pt.coord().x);
            debug_assert_eq!(u32::from(self.cursor.y), pt.coord().y);
        }
    }

    /// Return the memory held by this screen.
    pub fn memory_usage(&self) -> MemoryUsage {
        MemoryUsage {
            pages: self.pages.memory_usage(),
            image_bytes: 0,
        }
    }

    /// The pin of the current cursor.
    pub fn cursor_pin(&self) -> Pin {
        self.pages.tracked_pin(self.cursor.page_pin)
    }

    /// Overwrite the cursor pin.
    pub fn set_cursor_pin(&mut self, pin: Pin) {
        *self.pages.pin_mut(self.cursor.page_pin) = pin;
    }

    /// The row and cell under the cursor.
    pub fn cursor_row_and_cell(&mut self) -> RowAndCell {
        let pin = self.cursor_pin();
        self.pages.pin_row_and_cell(pin)
    }

    /// Mark the cursor row dirty.
    pub fn cursor_mark_dirty(&mut self) {
        let pin = self.cursor_pin();
        self.pages.pin_mark_dirty(pin);
    }

    /// Reset the screen as a DEC RIS sequence would.
    pub fn reset(&mut self) {
        self.pages.reset();

        let pin = self.pages.tracked_pin(self.cursor.page_pin);
        debug_assert_eq!(Some(pin.node), self.pages.first());
        debug_assert_eq!(pin.x, 0);
        debug_assert_eq!(pin.y, 0);
        *self.pages.pin_mut(self.cursor.page_pin) = Pin::new(pin.node);

        self.cursor = Cursor::new(self.cursor.page_pin);
        self.saved_cursor = None;
        self.charset = CharsetState::default();
        self.kitty_keyboard = kitty::key::FlagStack::default();
        self.protected_mode = ansi::ProtectedMode::Off;
        self.semantic_prompt = SemanticPrompt::DISABLED;
        self.clear_selection();
    }

    /// Clone the screen contents between two points.
    ///
    /// The selection is not cloned because `Selection` is not ported. The
    /// cursor and semantic prompt state are preserved when possible.
    pub fn clone_region(
        &mut self,
        top: Point,
        bot: Option<Point>,
    ) -> Result<Screen, pagelist::PageError> {
        let mut remap = pagelist::TrackedPinsRemap::default();
        let mut pages = self.pages.clone(pagelist::CloneOptions {
            top,
            bot,
            tracked_pins: Some(&mut remap),
        })?;

        let old_pin = self.cursor_pin();
        let (pin, x, y): (Pin, CellCountInt, CellCountInt) =
            if let Some(new_id) = remap.get(&self.cursor.page_pin) {
                let p = pages.tracked_pin(*new_id);
                match pages.point_from_pin(Tag::Active, p) {
                    Some(pt) => (p, pt.coord().x, pt.coord().y as CellCountInt),
                    None => {
                        let first = pages.first().expect("clone has no pages");
                        (Pin::new(first), 0, 0)
                    }
                }
            } else {
                let first = pages.first().expect("clone has no pages");
                (Pin::new(first), 0, 0)
            };

        // Tracked pins in the cloned list are allocated by the clone; adopt
        // the remapped cursor pin as our cursor pin.
        let cursor_pin = match remap.get(&self.cursor.page_pin) {
            Some(id) => *id,
            None => pages.track_pin(pin),
        };

        let mut result = Screen {
            pages,
            no_scrollback: self.no_scrollback,
            cursor: Cursor::new(cursor_pin),
            saved_cursor: None,
            selection: None,
            charset: CharsetState::default(),
            protected_mode: ansi::ProtectedMode::Off,
            kitty_keyboard: kitty::key::FlagStack::default(),
            semantic_prompt: self.semantic_prompt,
            dirty: self.dirty,
        };
        result.cursor.x = x;
        result.cursor.y = y;
        let _ = old_pin;
        Ok(result)
    }

    /// Increase a page's capacity, keeping cursor style/hyperlink references
    /// valid when the cursor page is replaced.
    pub fn increase_capacity(
        &mut self,
        node: NodeId,
        adjustment: Option<pagelist::IncreaseCapacity>,
    ) -> Result<NodeId, pagelist::IncreaseCapacityError> {
        let cursor_node = self.cursor_pin().node;
        if node != cursor_node {
            return self.pages.increase_capacity(node, adjustment);
        }

        let new_node = self.pages.increase_capacity(node, adjustment)?;
        self.cursor_page_replaced();
        Ok(new_node)
    }

    /// Rebuild the cursor's page-local references after its page is replaced.
    pub fn cursor_page_replaced(&mut self) {
        let pin = self.cursor_pin();
        let page = self.pages.page(pin.node);

        if self.cursor.style_id != style::DEFAULT_ID {
            let mem = page.memory;
            match unsafe { page.styles.add(mem, self.cursor.style) } {
                Ok(id) => self.cursor.style_id = id,
                Err(_) => {
                    self.cursor.style = style::Style::DEFAULT;
                    self.cursor.style_id = style::DEFAULT_ID;
                }
            }
        }

        if let Some(link) = self.cursor.hyperlink.take() {
            self.cursor.hyperlink_id = 0;
            let _ = self.reinsert_hyperlink(&link);
        }

        self.cursor_reload();
    }

    /// Re-add an existing hyperlink value to the current cursor page.
    ///
    /// Unlike [`Screen::start_hyperlink`], this preserves an implicit ID
    /// instead of allocating a new one.
    fn reinsert_hyperlink(
        &mut self,
        link: &hyperlink::Hyperlink,
    ) -> Result<(), pagelist::IncreaseCapacityError> {
        loop {
            match self.start_hyperlink_once(link.clone()) {
                Ok(()) => return Ok(()),
                Err(StartHyperlinkError::StringsOutOfMemory) => {
                    self.increase_capacity(
                        self.cursor_pin().node,
                        Some(pagelist::IncreaseCapacity::StringBytes),
                    )?;
                }
                Err(StartHyperlinkError::SetOutOfMemory) => {
                    self.increase_capacity(
                        self.cursor_pin().node,
                        Some(pagelist::IncreaseCapacity::HyperlinkBytes),
                    )?;
                }
                Err(StartHyperlinkError::SetNeedsRehash) => {
                    self.increase_capacity(self.cursor_pin().node, None)?;
                }
            }
        }
    }

    /// Clone a row range from another page, increasing capacity as needed.
    ///
    /// The source must not be on `node`. If capacity cannot be increased this
    /// panics, matching the upstream behavior for a mid-mutation failure.
    ///
    /// # Safety
    ///
    /// `src_row` must point at a row belonging to `src_node`'s page, and
    /// `src_node` must not be `node`.
    pub unsafe fn clone_partial_row_grow_capacity(
        &mut self,
        mut node: NodeId,
        dst_y: usize,
        src_node: NodeId,
        src_row: *const Row,
        x_start: usize,
        x_end: usize,
    ) -> NodeId {
        assert_ne!(src_node, node);
        let src_page = self.pages.page(src_node) as *const Page;

        loop {
            let copy_result = {
                let page = self.pages.page(node);
                let dst_row = page.get_row(dst_y);
                // SAFETY: both rows belong to their respective pages and the
                // source page is not the destination page.
                unsafe { page.clone_partial_row_from(src_page, dst_row, src_row, x_start, x_end) }
            };

            match copy_result {
                Ok(()) => return node,
                Err(err) => {
                    node = self
                        .increase_capacity(node, pagelist::IncreaseCapacity::for_clone_error(err))
                        .expect("increaseCapacity failed while cloning a row");
                }
            }
        }
    }

    // ---------------------------------------------------------------------
    // Cursor movement
    // ---------------------------------------------------------------------

    /// A pointer to the cell `n` columns to the right of the cursor.
    pub fn cursor_cell_right(&mut self, n: CellCountInt) -> *mut Cell {
        let rac = self.cursor_row_and_cell();
        // SAFETY: `rac.cell` points at the cursor cell and the caller
        // guarantees the resulting offset stays in the row.
        unsafe { rac.cell.add(usize::from(n)) }
    }

    /// A pointer to the cell `n` columns to the left of the cursor.
    pub fn cursor_cell_left(&mut self, n: CellCountInt) -> *mut Cell {
        let rac = self.cursor_row_and_cell();
        // SAFETY: `rac.cell` points at the cursor cell and the caller
        // guarantees the resulting offset stays in the row.
        unsafe { rac.cell.sub(usize::from(n)) }
    }

    /// A pointer to the final cell of the previous row.
    pub fn cursor_cell_end_of_prev(&mut self) -> *mut Cell {
        assert!(self.cursor.y > 0);
        let pin = self.cursor_pin();
        let mut prev = self
            .pages
            .pin_up(pin, 1)
            .expect("cursor has no previous row");
        prev.x = (self.pages.node_cols(prev.node) - 1) as CellCountInt;
        self.pages.pin_row_and_cell(prev).cell
    }

    /// Move the cursor right by `n`, which must stay within the row.
    pub fn cursor_right(&mut self, n: CellCountInt) {
        assert!(self.cursor.x + n < self.pages.cols);
        let mut pin = self.cursor_pin();
        pin.x += n;
        self.set_cursor_pin(pin);
        self.cursor.x += n;
        self.assert_integrity();
    }

    /// Move the cursor left by `n`.
    pub fn cursor_left(&mut self, n: CellCountInt) {
        assert!(self.cursor.x >= n);
        let mut pin = self.cursor_pin();
        pin.x -= n;
        self.set_cursor_pin(pin);
        self.cursor.x -= n;
        self.assert_integrity();
    }

    /// Move the cursor up by `n`.
    pub fn cursor_up(&mut self, n: CellCountInt) {
        assert!(self.cursor.y >= n);
        self.cursor.y -= n;
        let pin = self.cursor_pin();
        let new = self
            .pages
            .pin_up(pin, usize::from(n))
            .expect("cursor moved above screen");
        self.cursor_change_pin(new);
        self.assert_integrity();
    }

    /// The row `n` rows above the cursor.
    pub fn cursor_row_up(&mut self, n: CellCountInt) -> *mut Row {
        assert!(self.cursor.y >= n);
        let pin = self.cursor_pin();
        let new = self
            .pages
            .pin_up(pin, usize::from(n))
            .expect("cursor moved above screen");
        self.pages.pin_row_and_cell(new).row
    }

    /// Move the cursor down by `n`.
    pub fn cursor_down(&mut self, n: CellCountInt) {
        assert!(self.cursor.y + n < self.pages.rows);
        self.cursor.y += n;
        let pin = self.cursor_pin();
        let new = self
            .pages
            .pin_down(pin, usize::from(n))
            .expect("cursor moved below screen");
        self.cursor_change_pin(new);
        self.assert_integrity();
    }

    /// Move the cursor to an absolute column.
    pub fn cursor_horizontal_absolute(&mut self, x: CellCountInt) {
        assert!(x < self.pages.cols);
        let mut pin = self.cursor_pin();
        pin.x = x;
        self.set_cursor_pin(pin);
        self.cursor.x = x;
        self.assert_integrity();
    }

    /// Move the cursor to an absolute active-area position.
    pub fn cursor_absolute(&mut self, x: CellCountInt, y: CellCountInt) {
        assert!(x < self.pages.cols);
        assert!(y < self.pages.rows);
        self.cursor.x = x;
        self.cursor.y = y;
        let pin = self
            .pages
            .pin(Point::Active(Coordinate { x, y: u32::from(y) }))
            .expect("invalid cursor position");
        self.cursor_change_pin(pin);
        self.assert_integrity();
    }

    /// Recompute cursor x/y and page references from the tracked pin.
    pub fn cursor_reload(&mut self) {
        let pin = self.cursor_pin();
        let pt = match self.pages.point_from_pin(Tag::Active, pin) {
            Some(pt) => pt,
            None => {
                let tl = self
                    .pages
                    .pin(Point::Active(Coordinate::default()))
                    .expect("screen has no active top-left");
                self.cursor.x = 0;
                self.cursor.y = 0;
                self.cursor_change_pin(tl);
                self.pages
                    .point_from_pin(Tag::Active, self.cursor_pin())
                    .expect("new cursor pin is outside the active area")
            }
        };

        self.cursor.x = pt.coord().x;
        self.cursor.y = pt.coord().y as CellCountInt;
        self.assert_integrity();
    }

    /// Always use this to change the cursor pin. It migrates page-local style
    /// and hyperlink references when the pin moves between pages.
    pub fn cursor_change_pin(&mut self, new: Pin) {
        let old = self.cursor_pin();
        if !old.eql(new) {
            self.cursor_mark_dirty();
            self.pages.pin_mark_dirty(new);
        }

        if old.node == new.node {
            self.set_cursor_pin(new);
            return;
        }

        let migrate_style = self.cursor.style_id != style::DEFAULT_ID;
        let old_style = self.cursor.style;

        if migrate_style {
            let page = self.pages.page(old.node);
            let mem = page.memory;
            // SAFETY: the cursor style ID was interned by this page.
            unsafe { page.styles.release(mem, self.cursor.style_id) };
            self.cursor.style = style::Style::DEFAULT;
            self.cursor.style_id = style::DEFAULT_ID;
        }

        if self.cursor.hyperlink.is_some() {
            let page = self.pages.page(old.node);
            let mem = page.memory;
            // SAFETY: the hyperlink ID was interned by this page.
            unsafe { page.hyperlink_set.release(mem, self.cursor.hyperlink_id) };
            self.cursor.hyperlink_id = 0;
        }

        self.set_cursor_pin(new);

        if migrate_style {
            self.cursor.style = old_style;
            if self.manual_style_update().is_err() {
                self.cursor.style = style::Style::DEFAULT;
                self.cursor.style_id = style::DEFAULT_ID;
            }
        }

        if let Some(link) = self.cursor.hyperlink.take() {
            let _ = self.reinsert_hyperlink(&link);
        }
    }

    /// Reset the cursor row's wrap state and the pending wrap flag.
    pub fn cursor_reset_wrap(&mut self) {
        self.cursor.pending_wrap = false;

        let pin = self.cursor_pin();
        let rac = self.pages.pin_row_and_cell(pin);
        // SAFETY: `rac.row` belongs to the cursor page.
        if !unsafe { (*rac.row).wrap() } {
            return;
        }
        // SAFETY: `rac.row` belongs to the cursor page.
        unsafe { (*rac.row).set_wrap(false) };

        if let Some(next) = self.pages.pin_down(pin, 1) {
            let next_rac = self.pages.pin_row_and_cell(next);
            // SAFETY: `next_rac.row` belongs to that page.
            unsafe { (*next_rac.row).set_wrap_continuation(false) };
        }

        let cols = self.pages.node_cols(pin.node);
        let cells = self.pages.pin_cells(pin, CellSubset::All);
        let last_wide = cells[cols - 1].wide();
        if last_wide == Wide::SpacerHead {
            self.clear_cells_at(pin.node, usize::from(pin.y), cols - 1, 1);
        }
    }

    // ---------------------------------------------------------------------
    // Cell writing and printing
    // ---------------------------------------------------------------------

    /// Start a new hyperlink. Future cells will carry it.
    pub fn start_hyperlink(
        &mut self,
        uri: &[u8],
        id: Option<&[u8]>,
    ) -> Result<(), pagelist::IncreaseCapacityError> {
        let link = hyperlink::Hyperlink {
            id: match id {
                Some(id) => hyperlink::HyperlinkId::Explicit(id.to_vec()),
                None => {
                    let counter = self.cursor.hyperlink_implicit_id;
                    self.cursor.hyperlink_implicit_id =
                        self.cursor.hyperlink_implicit_id.overflowing_add(1).0;
                    hyperlink::HyperlinkId::Implicit(counter)
                }
            },
            uri: uri.to_vec(),
        };

        loop {
            match self.start_hyperlink_once(link.clone()) {
                Ok(()) => return Ok(()),
                Err(StartHyperlinkError::StringsOutOfMemory) => {
                    self.increase_capacity(
                        self.cursor_pin().node,
                        Some(pagelist::IncreaseCapacity::StringBytes),
                    )?;
                }
                Err(StartHyperlinkError::SetOutOfMemory) => {
                    self.increase_capacity(
                        self.cursor_pin().node,
                        Some(pagelist::IncreaseCapacity::HyperlinkBytes),
                    )?;
                }
                Err(StartHyperlinkError::SetNeedsRehash) => {
                    self.increase_capacity(self.cursor_pin().node, None)?;
                }
            }
        }
    }

    fn start_hyperlink_once(
        &mut self,
        source: hyperlink::Hyperlink,
    ) -> Result<(), StartHyperlinkError> {
        self.end_hyperlink();

        let pin = self.cursor_pin();
        let page = self.pages.page(pin.node);
        let id = page.insert_hyperlink(&source).map_err(|err| match err {
            page::InsertHyperlinkError::StringsOutOfMemory => {
                StartHyperlinkError::StringsOutOfMemory
            }
            page::InsertHyperlinkError::SetOutOfMemory => StartHyperlinkError::SetOutOfMemory,
            page::InsertHyperlinkError::SetNeedsRehash => StartHyperlinkError::SetNeedsRehash,
        })?;

        self.cursor.hyperlink = Some(source);
        self.cursor.hyperlink_id = id;
        Ok(())
    }

    /// End the current hyperlink, if any.
    pub fn end_hyperlink(&mut self) {
        if self.cursor.hyperlink_id == 0 {
            debug_assert!(self.cursor.hyperlink.is_none());
            return;
        }

        let pin = self.cursor_pin();
        let page = self.pages.page(pin.node);
        let mem = page.memory;
        // SAFETY: the ID was interned by this page and the cursor holds a
        // reference to it.
        unsafe { page.hyperlink_set.release(mem, self.cursor.hyperlink_id) };
        self.cursor.hyperlink_id = 0;
        self.cursor.hyperlink = None;
    }

    /// Set the current hyperlink on the cell under the cursor.
    pub fn cursor_set_hyperlink(&mut self) -> Result<(), pagelist::IncreaseCapacityError> {
        assert_ne!(self.cursor.hyperlink_id, 0);

        loop {
            let pin = self.cursor_pin();
            let rac = self.pages.pin_row_and_cell(pin);
            let id = self.cursor.hyperlink_id;
            let result = {
                let page = self.pages.page(pin.node);
                // SAFETY: `rac` belongs to this page.
                unsafe { page.set_hyperlink(rac.row, rac.cell, id) }
            };

            match result {
                Ok(()) => {
                    let page = self.pages.page(pin.node);
                    let mem = page.memory;
                    // SAFETY: the ID is live in this page's hyperlink set.
                    unsafe { page.hyperlink_set.use_ref(mem, id) };
                    return Ok(());
                }
                Err(_) => {
                    self.increase_capacity(
                        pin.node,
                        Some(pagelist::IncreaseCapacity::HyperlinkCells),
                    )?;
                    if self.cursor.hyperlink_id == 0 {
                        return Ok(());
                    }
                }
            }
        }
    }

    /// Change the cursor's semantic content type.
    pub fn cursor_set_semantic_content(&mut self, content: SemanticContentUpdate) {
        match content {
            SemanticContentUpdate::Output => {
                self.cursor.semantic_content = page::SemanticContent::Output;
                self.cursor.semantic_content_clear_eol = false;
            }
            SemanticContentUpdate::Input(clear) => {
                self.semantic_prompt.seen = true;
                self.cursor.semantic_content = page::SemanticContent::Input;
                self.cursor.semantic_content_clear_eol = matches!(clear, SemanticClear::Eol);
            }
            SemanticContentUpdate::Prompt(kind) => {
                self.semantic_prompt.seen = true;
                self.cursor.semantic_content = page::SemanticContent::Prompt;
                self.cursor.semantic_content_clear_eol = false;
                let prompt = match kind {
                    semantic_prompt::PromptKind::Initial | semantic_prompt::PromptKind::Right => {
                        page::SemanticPrompt::Prompt
                    }
                    semantic_prompt::PromptKind::Continuation
                    | semantic_prompt::PromptKind::Secondary => {
                        page::SemanticPrompt::PromptContinuation
                    }
                };
                let pin = self.cursor_pin();
                let rac = self.pages.pin_row_and_cell(pin);
                // SAFETY: the row belongs to the cursor page.
                unsafe { (*rac.row).set_semantic_prompt(prompt) };
            }
        }
    }

    /// Set a single style attribute on the cursor.
    pub fn set_attribute(
        &mut self,
        attr: super::sgr::Attribute<'_>,
    ) -> Result<(), pagelist::IncreaseCapacityError> {
        let old = self.cursor.style;
        self.cursor.style = self.cursor.style.with_attribute(attr);
        self.commit_style(old)
    }

    /// Apply every attribute of one SGR sequence and intern the result once.
    pub fn set_attributes(
        &mut self,
        parser: super::sgr::Parser<'_>,
    ) -> Result<(), pagelist::IncreaseCapacityError> {
        let old = self.cursor.style;
        for attr in parser {
            self.cursor.style = self.cursor.style.with_attribute(attr);
        }
        self.commit_style(old)
    }

    /// Set the cursor style after one or more attributes changed.
    fn commit_style(
        &mut self,
        old_style: style::Style,
    ) -> Result<(), pagelist::IncreaseCapacityError> {
        if self.cursor.style.eql(old_style) {
            return Ok(());
        }

        match self.manual_style_update() {
            Ok(()) => Ok(()),
            Err(err) => {
                self.cursor.style = old_style;
                match self.manual_style_update() {
                    Ok(()) => Err(err),
                    Err(_) => {
                        self.cursor.style = style::Style::DEFAULT;
                        self.cursor.style_id = style::DEFAULT_ID;
                        Err(err)
                    }
                }
            }
        }
    }

    /// Re-intern the cursor style on the current page.
    ///
    /// This splits pages and grows style capacity as necessary.
    pub fn manual_style_update(&mut self) -> Result<(), pagelist::IncreaseCapacityError> {
        let pin = self.cursor_pin();

        if self.cursor.style_id != style::DEFAULT_ID {
            let page = self.pages.page(pin.node);
            let mem = page.memory;
            // SAFETY: the cursor style ID belongs to this page.
            unsafe { page.styles.release(mem, self.cursor.style_id) };
        }

        if self.cursor.style.is_default() {
            self.cursor.style_id = style::DEFAULT_ID;
            return Ok(());
        }

        self.cursor.style_id = style::DEFAULT_ID;

        loop {
            let pin = self.cursor_pin();
            let result = {
                let page = self.pages.page(pin.node);
                let mem = page.memory;
                // SAFETY: this is the page that owns the style set.
                unsafe { page.styles.add(mem, self.cursor.style) }
            };

            match result {
                Ok(id) => {
                    self.cursor.style_id = id;
                    return Ok(());
                }
                Err(err) => {
                    let adjustment = match err {
                        super::ref_counted_set::AddError::OutOfMemory => {
                            Some(pagelist::IncreaseCapacity::Styles)
                        }
                        super::ref_counted_set::AddError::NeedsRehash => None,
                    };
                    match self.increase_capacity(pin.node, adjustment) {
                        Ok(_) => {}
                        Err(pagelist::IncreaseCapacityError::OutOfMemory) => {
                            return Err(pagelist::IncreaseCapacityError::OutOfMemory);
                        }
                        Err(pagelist::IncreaseCapacityError::OutOfSpace) => {
                            // Try splitting the page. If that also fails there
                            // is nothing else we can do.
                            match self.split_for_capacity(self.cursor_pin()) {
                                Ok(()) => {}
                                Err(pagelist::SplitError::OutOfMemory) => {
                                    return Err(pagelist::IncreaseCapacityError::OutOfMemory);
                                }
                                Err(pagelist::SplitError::OutOfSpace) => {
                                    return Err(pagelist::IncreaseCapacityError::OutOfSpace);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    /// Split a page so the pinned row lands on the page with more free room.
    fn split_for_capacity(&mut self, pin: Pin) -> Result<(), pagelist::SplitError> {
        let rows_above = usize::from(pin.y) + 1;
        let node_rows = self.pages.node_rows(pin.node);
        let bytes_above = page::Page::layout(unsafe {
            self.pages.page(pin.node).exact_row_capacity(0, rows_above)
        })
        .total_size;
        let bytes_below = page::Page::layout(unsafe {
            self.pages
                .page(pin.node)
                .exact_row_capacity(usize::from(pin.y), node_rows)
        })
        .total_size;

        let old_cursor = self.cursor_pin();
        let split_pin = if bytes_above < bytes_below {
            self.pages.pin_down(pin, 1).unwrap_or(pin)
        } else {
            pin
        };
        self.pages.split(split_pin)?;

        if self.cursor_pin().node == old_cursor.node {
            return Ok(());
        }

        let new_cursor = self.cursor_pin();
        self.set_cursor_pin(old_cursor);
        self.cursor_change_pin(new_cursor);
        Ok(())
    }

    /// The column index of a cell within the cursor row.
    ///
    /// # Safety
    ///
    /// `cell` must point at a cell within the cursor row.
    fn cursor_cell_index(&mut self, cell: *mut Cell) -> usize {
        let rac = self.cursor_row_and_cell();
        let pin = self.cursor_pin();
        let page = self.pages.page(pin.node);
        // SAFETY: the cursor row belongs to the cursor page.
        let base = unsafe { page.get_cells(rac.row) }.as_ptr();
        (cell as usize - base as usize) / std::mem::size_of::<Cell>()
    }

    /// Append a grapheme codepoint to a cell within the cursor row.
    ///
    /// # Safety
    ///
    /// `cell` must point at a cell in the cursor's current row.
    pub unsafe fn append_grapheme(
        &mut self,
        cell: *mut Cell,
        cp: u32,
    ) -> Result<(), pagelist::IncreaseCapacityError> {
        let idx = self.cursor_cell_index(cell);
        let pin = self.cursor_pin();
        let rac = self.pages.pin_row_and_cell(pin);
        let result = {
            let page = self.pages.page(pin.node);
            // SAFETY: `cell` and `rac.row` belong to this page.
            unsafe { page.append_grapheme(rac.row, cell, cp) }
        };

        match result {
            Ok(()) => Ok(()),
            Err(_) => {
                self.increase_capacity(pin.node, Some(pagelist::IncreaseCapacity::GraphemeBytes))?;
                let rac = self.pages.pin_row_and_cell(self.cursor_pin());
                let page = self.pages.page(self.cursor_pin().node);
                // SAFETY: the reloaded row belongs to the reloaded page and
                // `idx` was within its column count.
                let cell = unsafe { page.get_cells(rac.row).as_ptr().add(idx).cast_mut() };
                unsafe { page.append_grapheme(rac.row, cell, cp) }
                    .map_err(|_| pagelist::IncreaseCapacityError::OutOfMemory)
            }
        }
    }

    /// Set the grapheme codepoints of a cell within the cursor row.
    ///
    /// # Safety
    ///
    /// `cell` must point at a cell in the cursor's current row.
    pub unsafe fn set_graphemes(
        &mut self,
        cell: *mut Cell,
        cps: &[u32],
    ) -> Result<(), pagelist::IncreaseCapacityError> {
        let idx = self.cursor_cell_index(cell);
        let pin = self.cursor_pin();
        let rac = self.pages.pin_row_and_cell(pin);
        let result = {
            let page = self.pages.page(pin.node);
            // SAFETY: `cell` and `rac.row` belong to this page.
            unsafe { page.set_graphemes(rac.row, cell, cps) }
        };

        match result {
            Ok(()) => Ok(()),
            Err(_) => {
                self.increase_capacity(pin.node, Some(pagelist::IncreaseCapacity::GraphemeBytes))?;
                let rac = self.pages.pin_row_and_cell(self.cursor_pin());
                let page = self.pages.page(self.cursor_pin().node);
                // SAFETY: the reloaded row belongs to the reloaded page and
                // `idx` was within its column count.
                let cell = unsafe { page.get_cells(rac.row).as_ptr().add(idx).cast_mut() };
                unsafe { page.set_graphemes(rac.row, cell, cps) }
                    .map_err(|_| pagelist::IncreaseCapacityError::OutOfMemory)
            }
        }
    }

    /// Write a cell under the cursor without changing the cursor position.
    fn write_cell(&mut self, cp: u32, wide: Wide) {
        let pin = self.cursor_pin();
        let rac = self.pages.pin_row_and_cell(pin);
        let style_id = self.cursor.style_id;
        let protected = self.cursor.protected;
        let semantic = self.cursor.semantic_content;
        let hyperlink_id = self.cursor.hyperlink_id;

        let mut cell = Cell::init(cp);
        cell.set_style_id(style_id);
        cell.set_wide(wide);
        cell.set_protected(protected);
        cell.set_semantic_content(semantic);

        let page = self.pages.page(pin.node);
        let mem = page.memory;
        // SAFETY: `rac.cell` belongs to this page's row.
        unsafe { *rac.cell = cell };
        // SAFETY: `rac.row` belongs to this page.
        unsafe {
            (*rac.row).mark_written();
            if style_id != style::DEFAULT_ID {
                page.styles.use_ref(mem, style_id);
                (*rac.row).set_styled(true);
            }
        }

        if hyperlink_id > 0 {
            let _ = self.cursor_set_hyperlink();
        }
    }

    /// Write a codepoint at the cursor using an explicit charset.
    ///
    /// This mirrors `Terminal.printCell`: it maps the codepoint through `set`
    /// and writes it as-is, without changing the cursor position. Callers that
    /// implement their own margins and wrapping use this after deciding the
    /// cell shape.
    pub fn print_cell(&mut self, unmapped_c: u32, wide: Wide, set: charsets::Charset) {
        self.write_cell(map_charset(unmapped_c, set), wide);
    }

    /// Print one codepoint at the cursor using the full screen width.
    ///
    /// This is the Screen-level subset of `Terminal.print`. Per-screen margins
    /// and scrolling regions live in `Terminal` and are not part of `Screen`.
    /// Charset translation, pending wrap, wide-cell spacers, and zero-width
    /// grapheme attachment are preserved.
    pub fn print(&mut self, c: u32) -> Result<(), pagelist::IncreaseCapacityError> {
        // A single shift applies to exactly one character.
        let charset = {
            let state = &mut self.charset;
            let key = state.single_shift.take().unwrap_or(state.gl);
            state.charsets.get(key)
        };

        let width = codepoint_width(c);

        if width == 0 {
            if self.cursor.x == 0 && !self.cursor.pending_wrap {
                return Ok(());
            }

            let left = if self.cursor.pending_wrap { 0 } else { 1 };
            let pin = self.cursor_pin();
            let mut prev = if left == 0 {
                pin
            } else {
                self.pages.pin_left_clamp(pin, left)
            };

            if left > 0 {
                let rac = self.pages.pin_row_and_cell(prev);
                // SAFETY: `rac.row`/`rac.cell` belong to the pin's page.
                if unsafe { (*rac.cell).wide() } == Wide::SpacerTail {
                    prev = self.pages.pin_left_clamp(pin, left + 1);
                }
            }

            let rac = self.pages.pin_row_and_cell(prev);
            // SAFETY: `rac.cell` belongs to the pin's page.
            if !unsafe { (*rac.cell).has_text() } {
                return Ok(());
            }
            // SAFETY: `rac.cell` belongs to the pin's page.
            let attached = {
                let page = self.pages.page(prev.node);
                unsafe { page.append_grapheme(rac.row, rac.cell, c) }
            };
            if attached.is_err() {
                let idx = self.cursor.x.saturating_sub(1);
                self.increase_capacity(
                    self.cursor_pin().node,
                    Some(pagelist::IncreaseCapacity::GraphemeBytes),
                )?;
                let pin = self.cursor_pin();
                let target = if left == 0 {
                    pin
                } else {
                    self.pages.pin_left_clamp(pin, left)
                };
                let rac = self.pages.pin_row_and_cell(target);
                let page = self.pages.page(target.node);
                // SAFETY: the reloaded `rac` belongs to the reloaded page.
                unsafe { page.append_grapheme(rac.row, rac.cell, c) }
                    .map_err(|_| pagelist::IncreaseCapacityError::OutOfMemory)?;
                let _ = idx;
            }
            self.cursor_mark_dirty();
            return Ok(());
        }

        let mapped = map_charset(c, charset);

        if self.cursor.pending_wrap {
            let pin = self.cursor_pin();
            let rac = self.pages.pin_row_and_cell(pin);
            // SAFETY: `rac.row` belongs to the cursor page.
            unsafe { (*rac.row).set_wrap(true) };
            self.cursor.pending_wrap = false;
            self.cursor_down_or_scroll()?;
            self.cursor_horizontal_absolute(0);
            let pin = self.cursor_pin();
            let rac = self.pages.pin_row_and_cell(pin);
            // SAFETY: `rac.row` belongs to the cursor page.
            unsafe { (*rac.row).set_wrap_continuation(true) };
            self.apply_wrap_semantic(pin);
        }

        let cols = self.pages.cols;
        match width {
            1 => {
                self.write_cell(mapped, Wide::Narrow);
                if self.cursor.x + 1 < cols {
                    self.cursor_right(1);
                } else {
                    self.cursor.pending_wrap = true;
                }
            }
            2 => {
                if cols <= 1 {
                    self.write_cell(0, Wide::Narrow);
                    if self.cursor.x + 1 < cols {
                        self.cursor_right(1);
                    } else {
                        self.cursor.pending_wrap = true;
                    }
                    return Ok(());
                }

                if self.cursor.x == cols - 1 {
                    let pin = self.cursor_pin();
                    let rac = self.pages.pin_row_and_cell(pin);
                    // SAFETY: `rac.row` belongs to the cursor page.
                    unsafe { (*rac.row).set_wrap(true) };
                    self.write_cell(0, Wide::SpacerHead);
                    self.cursor_down_or_scroll()?;
                    self.cursor_horizontal_absolute(0);
                    let pin = self.cursor_pin();
                    let rac = self.pages.pin_row_and_cell(pin);
                    // SAFETY: `rac.row` belongs to the cursor page.
                    unsafe { (*rac.row).set_wrap_continuation(true) };
                    self.apply_wrap_semantic(pin);
                }

                self.write_cell(mapped, Wide::Wide);
                self.cursor_right(1);
                self.write_cell(0, Wide::SpacerTail);

                if self.cursor.x + 1 < cols {
                    self.cursor_right(1);
                } else {
                    self.cursor.pending_wrap = true;
                }
            }
            _ => unreachable!("codepoint width is at most two"),
        }

        Ok(())
    }

    fn apply_wrap_semantic(&mut self, pin: Pin) {
        match self.cursor.semantic_content {
            page::SemanticContent::Output => {}
            page::SemanticContent::Input | page::SemanticContent::Prompt => {
                let rac = self.pages.pin_row_and_cell(pin);
                // SAFETY: the row belongs to the pin's page.
                unsafe { (*rac.row).set_semantic_prompt(page::SemanticPrompt::PromptContinuation) };
            }
        }
    }

    fn cursor_down_or_scroll(&mut self) -> Result<(), pagelist::IncreaseCapacityError> {
        if self.cursor.y + 1 < self.pages.rows {
            self.cursor_down(1);
            Ok(())
        } else {
            self.cursor_down_scroll()
        }
    }

    /// Print a string using the Screen-level printing semantics.
    ///
    /// Explicit `\n` moves to the next row, scrolling if necessary. This is
    /// the port of `Screen.testWriteString`, with the width helper described
    /// in the module docs.
    pub fn test_write_string(&mut self, text: &str) -> Result<(), pagelist::IncreaseCapacityError> {
        for ch in text.chars() {
            if ch == '\n' {
                self.cursor_down_or_scroll()?;
                self.cursor_horizontal_absolute(0);
                self.cursor.pending_wrap = false;
                if self.cursor.semantic_content_clear_eol {
                    self.cursor_set_semantic_content(SemanticContentUpdate::Output);
                } else if self.cursor.semantic_content != page::SemanticContent::Output {
                    let pin = self.cursor_pin();
                    let rac = self.pages.pin_row_and_cell(pin);
                    // SAFETY: the row belongs to the pin's page.
                    unsafe {
                        (*rac.row).set_semantic_prompt(page::SemanticPrompt::PromptContinuation)
                    };
                }
                continue;
            }

            self.print(ch as u32)?;
        }
        Ok(())
    }

    // ---------------------------------------------------------------------
    // Scrolling
    // ---------------------------------------------------------------------

    /// Scroll the active area and keep the cursor at the bottom.
    pub fn cursor_down_scroll(&mut self) -> Result<(), pagelist::IncreaseCapacityError> {
        assert_eq!(self.cursor.y, self.pages.rows - 1);

        if self.no_scrollback {
            if self.pages.rows == 1 {
                let pin = self.cursor_pin();
                let node_cols = self.pages.node_cols(pin.node);
                self.clear_cells_at(pin.node, usize::from(pin.y), 0, node_cols);
                let rac = self.pages.pin_row_and_cell(pin);
                // SAFETY: the row belongs to the pin's page.
                unsafe { (*rac.row).reset() };
                self.cursor_mark_dirty();
            } else {
                let old_pin = self.cursor_pin();
                self.pages
                    .erase_row(Point::Active(Coordinate::default()))
                    .map_err(|_| pagelist::IncreaseCapacityError::OutOfMemory)?;
                self.set_cursor_pin(old_pin);
            }
        } else {
            let old_node = self.cursor_pin().node;

            self.pages
                .grow()
                .map_err(|_| pagelist::IncreaseCapacityError::OutOfMemory)?;

            let pruned = self.cursor_pin().node != old_node;
            if pruned {
                let mut pin = self.cursor_pin();
                pin.x = self.cursor.x;
                pin.garbage = false;
                self.set_cursor_pin(pin);
                self.cursor_page_replaced();
            } else {
                let pin = self.cursor_pin();
                let new = self
                    .pages
                    .pin_down(pin, 1)
                    .expect("scrolling moved the cursor below the screen");
                self.cursor_change_pin(new);
            }

            let pin = self.cursor_pin();
            let rac = self.pages.pin_row_and_cell(pin);
            // SAFETY: the row belongs to the pin's page.
            unsafe { (*rac.row).mark_cleared() };
        }

        self.cursor_row_fill_background();
        Ok(())
    }

    /// Scroll the active area at and above the cursor.
    pub fn cursor_scroll_above(&mut self) -> Result<(), pagelist::IncreaseCapacityError> {
        self.cursor_mark_dirty();

        if self.cursor.y == self.pages.rows - 1 {
            return self.cursor_down_scroll();
        }

        assert!(self.cursor.y < self.pages.rows - 1);

        let old_pin = self.cursor_pin();
        let grown = self
            .pages
            .grow()
            .map_err(|_| pagelist::IncreaseCapacityError::OutOfMemory)?;

        if grown.is_some() {
            self.cursor_scroll_above_rotate(true)?;
        } else if self.cursor_pin().node == self.pages.last().expect("empty page list") {
            let pin = self.cursor_pin();
            let new = self
                .pages
                .pin_down(pin, 1)
                .expect("cursor moved below the screen");
            self.set_cursor_pin(new);

            let pin = self.cursor_pin();
            self.pages.invalidate_node_layout(pin.node);
            let page = self.pages.page(pin.node);
            let rows = unsafe { page.rows.ptr(page.memory) };
            let count = usize::from(page.size.rows);
            let suffix = unsafe {
                std::slice::from_raw_parts_mut(
                    rows.add(usize::from(pin.y)),
                    count - usize::from(pin.y),
                )
            };
            suffix.rotate_right(1);
            page.dirty = true;
        } else {
            debug_assert_eq!(self.cursor_pin().node, old_pin.node);
            self.cursor_scroll_above_rotate(false)?;
        }

        self.cursor_row_fill_background();
        Ok(())
    }

    fn cursor_scroll_above_rotate(
        &mut self,
        fresh: bool,
    ) -> Result<(), pagelist::IncreaseCapacityError> {
        let pin = self.cursor_pin();
        let down = self
            .pages
            .pin_down(pin, 1)
            .expect("cursor moved below the screen");
        self.cursor_change_pin(down);

        let mut current = self.pages.last().expect("empty page list");
        let mut current_is_fresh = fresh;

        loop {
            let cursor_node = self.cursor_pin().node;
            if current == cursor_node {
                break;
            }
            let prev = self
                .pages
                .node(current)
                .prev()
                .expect("current has no prev");

            if !current_is_fresh {
                self.pages.invalidate_node_layout(current);
            }

            {
                let page = self.pages.page(current);
                let rows = unsafe { page.rows.ptr(page.memory) };
                let rows =
                    unsafe { std::slice::from_raw_parts_mut(rows, usize::from(page.size.rows)) };
                rows.rotate_right(1);
            }

            let src_page = self.pages.page(prev) as *const page::Page;
            let src_rows = unsafe { (*src_page).rows.ptr((*src_page).memory) };
            let src_row = unsafe { src_rows.add(self.pages.node_rows(prev) - 1) };
            current = unsafe {
                self.clone_partial_row_grow_capacity(
                    current,
                    0,
                    prev,
                    src_row,
                    0,
                    usize::from(self.pages.cols),
                )
            };

            self.pages.page(current).dirty = true;

            current = prev;
            current_is_fresh = false;
        }

        let cursor_pin = self.cursor_pin();
        self.pages.invalidate_node_layout(cursor_pin.node);
        {
            let page = self.pages.page(cursor_pin.node);
            let rows = unsafe { page.rows.ptr(page.memory) };
            let count = usize::from(page.size.rows);
            let suffix = unsafe {
                std::slice::from_raw_parts_mut(
                    rows.add(usize::from(cursor_pin.y)),
                    count - usize::from(cursor_pin.y),
                )
            };
            suffix.rotate_right(1);
        }

        let row = {
            let page = self.pages.page(cursor_pin.node);
            page.get_row(usize::from(cursor_pin.y))
        };
        self.clear_cells_at(
            cursor_pin.node,
            usize::from(cursor_pin.y),
            0,
            usize::from(self.pages.cols),
        );
        // SAFETY: the row belongs to the cursor page.
        unsafe { (*row).reset() };
        self.pages.page(cursor_pin.node).dirty = true;
        Ok(())
    }

    /// Scroll a full-width scroll region ending at the cursor up by one row.
    ///
    /// This uses the generic page-list erase machinery for both single-page
    /// and cross-page regions.
    pub fn cursor_scroll_region_up(
        &mut self,
        limit: usize,
    ) -> Result<(), pagelist::IncreaseCapacityError> {
        assert!(limit >= 1);
        assert!(usize::from(self.cursor.y) >= limit);

        let old_pin = self.cursor_pin();
        self.pages
            .erase_row_bounded(
                Point::Active(Coordinate {
                    x: 0,
                    y: u32::from(self.cursor.y) - limit as u32,
                }),
                limit,
            )
            .map_err(|_| pagelist::IncreaseCapacityError::OutOfMemory)?;

        self.set_cursor_pin(old_pin);
        self.cursor_row_fill_background();
        Ok(())
    }

    fn cursor_row_fill_background(&mut self) {
        let blank = self.blank_cell();
        if blank.is_zero() {
            return;
        }
        let pin = self.cursor_pin();
        let node_cols = self.pages.node_cols(pin.node);
        self.clear_cells_at(pin.node, usize::from(pin.y), 0, node_cols);
    }

    /// Scroll the viewport.
    pub fn scroll(&mut self, behavior: ScreenScroll) {
        let behavior = match behavior {
            ScreenScroll::Active => PageScroll::Active,
            ScreenScroll::Top => PageScroll::Top,
            ScreenScroll::Pin(pin) => PageScroll::Pin(pin),
            ScreenScroll::Row(row) => PageScroll::Row(row),
            ScreenScroll::DeltaRow(delta) => PageScroll::DeltaRow(delta),
            ScreenScroll::DeltaPrompt(delta) => PageScroll::DeltaPrompt(delta),
        };
        self.pages.scroll(behavior);
    }

    /// Clear the screen by scrolling its contents into scrollback.
    pub fn scroll_clear(&mut self) -> Result<(), pagelist::IncreaseCapacityError> {
        let old_node = self.cursor_pin().node;
        self.pages
            .scroll_clear()
            .map_err(|_| pagelist::IncreaseCapacityError::OutOfMemory)?;

        if self.cursor_pin().node != old_node {
            let mut pin = self.cursor_pin();
            pin.garbage = false;
            self.set_cursor_pin(pin);
            self.cursor_page_replaced();
        } else {
            self.cursor_reload();
        }
        Ok(())
    }

    /// True if the viewport is at the bottom of the screen.
    pub fn viewport_is_bottom(&self) -> bool {
        self.pages.viewport() == pagelist::Viewport::Active
    }

    /// Erase rows from the top through the given bottom point.
    pub fn erase_history(&mut self, bl: Option<Point>) {
        self.pages.erase_history(bl);
        self.cursor_reload();
    }

    /// Erase active rows from the top through `y` inclusive.
    pub fn erase_active(&mut self, y: CellCountInt) {
        self.pages.erase_active(y);
        self.cursor_reload();
    }

    // ---------------------------------------------------------------------
    // Clearing
    // ---------------------------------------------------------------------

    /// Clear rows from `tl` through `bl` inclusive.
    pub fn clear_rows(&mut self, tl: Point, bl: Option<Point>, protected: bool) {
        let blank_zero = self.blank_cell().is_zero();
        let mut it = self.pages.page_iterator(Direction::RightDown, tl, bl);

        while let Some(chunk) = it.next(&self.pages) {
            for y in usize::from(chunk.start)..usize::from(chunk.end) {
                let row = {
                    let page = self.pages.page(chunk.node);
                    page.get_row(y)
                };
                let cells_offset = unsafe { (*row).cells() };
                // SAFETY: the row belongs to the chunk's page.
                let (blank, dirty) = unsafe { ((*row).blank(), (*row).dirty()) };

                if blank && blank_zero {
                    if !protected {
                        // Reset metadata but keep the blank/dirty state.
                        let mut new_row = Row::default();
                        new_row.set_cells(cells_offset);
                        new_row.set_blank(true);
                        new_row.set_dirty(dirty);
                        // SAFETY: the row belongs to the chunk's page.
                        unsafe { *row = new_row };
                    }
                    continue;
                }

                if protected {
                    self.clear_unprotected_cells_at(chunk.node, y);
                    let page = self.pages.page(chunk.node);
                    // SAFETY: the row belongs to the chunk's page.
                    unsafe {
                        (*row).set_cells(cells_offset);
                        (*row).set_dirty(true);
                    }
                    let _ = page;
                } else {
                    let node_cols = self.pages.node_cols(chunk.node);
                    self.clear_cells_at(chunk.node, y, 0, node_cols);
                    // Reset metadata but keep the blank flag clear_cells set.
                    let blank_after = unsafe { (*row).blank() };
                    let mut new_row = Row::default();
                    new_row.set_cells(cells_offset);
                    new_row.set_blank(blank_after);
                    new_row.set_dirty(true);
                    // SAFETY: the row belongs to the chunk's page.
                    unsafe { *row = new_row };
                }
            }
        }
    }

    /// Clear the given cells using the cursor blank cell.
    ///
    /// # Safety
    ///
    /// `row` must belong to `page` and `cells` must be a contiguous subslice
    /// of that row.
    pub unsafe fn clear_cells(&mut self, page: &mut page::Page, row: *mut Row, cells: &mut [Cell]) {
        if cells.is_empty() {
            return;
        }
        let row_cells = unsafe { page.get_cells(row) };
        let base = row_cells.as_ptr();
        let left = (cells.as_ptr() as usize - base as usize) / std::mem::size_of::<Cell>();
        let blank = self.blank_cell();
        // SAFETY: `row` belongs to `page` and the range is in bounds.
        unsafe { page.clear_cells(row, left, left + cells.len(), blank) };
    }

    /// Clear non-protected cells in the cursor row.
    ///
    /// # Safety
    ///
    /// `row` must belong to `page` and `cells` must be a contiguous subslice
    /// of that row.
    pub unsafe fn clear_unprotected_cells(
        &mut self,
        page: &mut page::Page,
        row: *mut Row,
        cells: &mut [Cell],
    ) {
        let mut x0 = 0usize;
        while x0 < cells.len() {
            while cells[x0].is_protected() {
                x0 += 1;
                if x0 >= cells.len() {
                    return;
                }
            }
            let mut x1 = x0 + 1;
            while x1 < cells.len() && !cells[x1].is_protected() {
                x1 += 1;
            }
            // SAFETY: `row` and `cells` are a contiguous row range.
            unsafe { self.clear_cells(page, row, &mut cells[x0..x1]) };
            x0 = x1;
        }
    }

    fn clear_cells_at(&mut self, node: NodeId, y: usize, left: usize, len: usize) {
        let blank = self.blank_cell();
        let page = self.pages.page(node);
        let row = page.get_row(y);
        // SAFETY: the row belongs to this page and the range is in bounds.
        unsafe { page.clear_cells(row, left, left + len, blank) };
    }

    fn clear_unprotected_cells_at(&mut self, node: NodeId, y: usize) {
        let blank = self.blank_cell();
        let cols = self.pages.node_cols(node);
        let page = self.pages.page(node);
        let row = page.get_row(y);

        let mut ranges: Vec<(usize, usize)> = Vec::new();
        {
            let cells = unsafe { page.get_cells(row) };
            let mut x0 = 0usize;
            while x0 < cols {
                while x0 < cols && cells[x0].is_protected() {
                    x0 += 1;
                }
                let start = x0;
                while x0 < cols && !cells[x0].is_protected() {
                    x0 += 1;
                }
                if start < x0 {
                    ranges.push((start, x0));
                }
            }
        }

        for (start, end) in ranges {
            // SAFETY: the row belongs to this page.
            unsafe { page.clear_cells(row, start, end, blank) };
        }
    }

    /// Split boundary conditions around wide cells near the cursor row.
    pub fn split_cell_boundary(&mut self, x: CellCountInt) {
        let pin = self.cursor_pin();
        let cols = self.pages.node_cols(pin.node) as CellCountInt;
        assert!(x <= cols);

        if x == cols {
            let rac = self.pages.pin_row_and_cell(pin);
            // SAFETY: the row belongs to the pin's page.
            if !unsafe { (*rac.row).wrap() } {
                return;
            }
            let cells = self.pages.pin_cells(pin, CellSubset::All);
            if cells[usize::from(cols - 1)].wide() == Wide::SpacerHead {
                self.clear_cells_at(pin.node, usize::from(pin.y), usize::from(cols - 1), 1);
            }
            return;
        }

        if x == 0 || x == 1 {
            let rac = self.pages.pin_row_and_cell(pin);
            // SAFETY: the row belongs to the pin's page.
            if unsafe { (*rac.row).wrap_continuation() } {
                let cells = self.pages.pin_cells(pin, CellSubset::All);
                if cells[0].wide() == Wide::Wide
                    && let Some(prev) = self.pages.pin_up(pin, 1)
                {
                    let prev_cols = self.pages.node_cols(prev.node);
                    let prev_cells = self.pages.pin_cells(prev, CellSubset::All);
                    if prev_cells[prev_cols - 1].wide() == Wide::SpacerHead {
                        self.clear_cells_at(prev.node, usize::from(prev.y), prev_cols - 1, 1);
                        self.pages.pin_mark_dirty(prev);
                    }
                }
            }
        }

        if x == 0 {
            return;
        }

        assert!(x > 0 && x < cols);
        let cells = self.pages.pin_cells(pin, CellSubset::All);
        match cells[usize::from(x - 1)].wide() {
            Wide::SpacerHead => unreachable!("spacer head in the middle of a row"),
            Wide::Narrow | Wide::SpacerTail => {}
            Wide::Wide => {
                self.clear_cells_at(pin.node, usize::from(pin.y), usize::from(x - 1), 2);
            }
        }
    }

    /// The blank cell used by operations that preserve the background color.
    pub fn blank_cell(&self) -> Cell {
        if self.cursor.style_id == style::DEFAULT_ID {
            return Cell::default();
        }
        self.cursor.style.bg_cell().unwrap_or_default()
    }

    // ---------------------------------------------------------------------
    // Resize
    // ---------------------------------------------------------------------

    /// Resize the screen.
    ///
    /// Row, column, and reflow resizes are handled by
    /// [`PageList::resize`](pagelist::PageList::resize).
    pub fn resize(&mut self, opts: Resize) -> Result<(), ResizeError> {
        // Save the page-local cursor references. Their IDs only make sense on
        // the page that interned them, and resizing can replace that page.
        let cursor_style = self.cursor.style;
        let cursor_style_id = self.cursor.style_id;
        let cursor_hyperlink = self.cursor.hyperlink.clone();
        let cursor_hyperlink_id = self.cursor.hyperlink_id;

        // Temporarily remove them from the current page.
        if cursor_style_id != style::DEFAULT_ID {
            let pin = self.cursor_pin();
            let page = self.pages.page(pin.node);
            let mem = page.memory;
            // SAFETY: the ID belongs to this page.
            unsafe { page.styles.release(mem, cursor_style_id) };
        }
        self.cursor.style = style::Style::DEFAULT;
        self.cursor.style_id = style::DEFAULT_ID;

        if cursor_hyperlink_id != 0 {
            let pin = self.cursor_pin();
            let page = self.pages.page(pin.node);
            let mem = page.memory;
            // SAFETY: the ID belongs to this page.
            unsafe { page.hyperlink_set.release(mem, cursor_hyperlink_id) };
            self.cursor.hyperlink_id = 0;
            self.cursor.hyperlink = None;
        }

        let result = self.pages.resize(pagelist::Resize {
            cols: Some(opts.cols),
            rows: Some(opts.rows),
            reflow: opts.reflow,
            cursor: Some(pagelist::ResizeCursor {
                x: self.cursor.x,
                y: self.cursor.y,
                pin: Some(self.cursor.page_pin),
            }),
            pull_scrollback: opts.pull_scrollback,
            blank: None,
        });

        if let Err(err) = result {
            // Put the cursor references back on the (unchanged) page.
            self.cursor.style = cursor_style;
            self.cursor.style_id = cursor_style_id;
            if cursor_style_id != style::DEFAULT_ID {
                let pin = self.cursor_pin();
                let page = self.pages.page(pin.node);
                let mem = page.memory;
                // SAFETY: the page is unchanged.
                unsafe { page.styles.use_ref(mem, cursor_style_id) };
            }
            if cursor_hyperlink_id != 0 {
                let pin = self.cursor_pin();
                let page = self.pages.page(pin.node);
                let mem = page.memory;
                // SAFETY: the page is unchanged.
                unsafe { page.hyperlink_set.use_ref(mem, cursor_hyperlink_id) };
                self.cursor.hyperlink = cursor_hyperlink;
                self.cursor.hyperlink_id = cursor_hyperlink_id;
            }
            return Err(err);
        }

        if self.no_scrollback {
            self.pages.erase_history(None);
        }

        self.cursor_reload();
        let mut pin = self.cursor_pin();
        pin.garbage = false;
        self.set_cursor_pin(pin);

        if self.cursor.pending_wrap && self.cursor.x != opts.cols - 1 {
            self.cursor.pending_wrap = false;
            self.cursor_right(1);
        }

        // Restore the style by interning it on the (possibly new) cursor page.
        self.cursor.style = cursor_style;
        if self.manual_style_update().is_err() {
            self.cursor.style = style::Style::DEFAULT;
            self.cursor.style_id = style::DEFAULT_ID;
        }

        if let Some(link) = cursor_hyperlink {
            let _ = self.reinsert_hyperlink(&link);
        }

        Ok(())
    }

    // ---------------------------------------------------------------------
    // Cursor save/restore helpers
    // ---------------------------------------------------------------------

    /// Save the cursor state into `saved_cursor`.
    pub fn save_cursor(&mut self, origin: bool) {
        self.saved_cursor = Some(SavedCursor {
            x: self.cursor.x,
            y: self.cursor.y,
            style: self.cursor.style,
            protected: self.cursor.protected,
            pending_wrap: self.cursor.pending_wrap,
            origin,
            charset: self.charset,
        });
    }

    /// Restore cursor state saved by [`save_cursor`].
    pub fn restore_cursor(&mut self) -> bool {
        let Some(saved) = self.saved_cursor else {
            return false;
        };

        self.cursor.x = saved.x.min(self.pages.cols - 1);
        self.cursor.y = saved.y.min(self.pages.rows - 1);
        self.cursor.protected = saved.protected;
        self.cursor.pending_wrap = saved.pending_wrap;
        self.charset = saved.charset;

        let pin = self
            .pages
            .pin(Point::Active(Coordinate {
                x: self.cursor.x,
                y: u32::from(self.cursor.y),
            }))
            .expect("saved cursor position is out of bounds");
        self.cursor_change_pin(pin);

        self.cursor.style = saved.style;
        let _ = self.manual_style_update();
        true
    }

    // ---------------------------------------------------------------------
    // Plain-text serialization (test helper)
    // ---------------------------------------------------------------------

    /// Serialize a region to plain text.
    ///
    /// This is a minimal replacement for `dumpStringAlloc`, which upstream is
    /// implemented with `ScreenFormatter`. Trailing spaces and trailing blank
    /// rows are omitted. When `unwrap` is false every physical row is emitted
    /// on its own line; when true, soft-wrapped rows are joined.
    pub fn dump_string_all(&mut self, location: Tag, unwrap: bool) -> String {
        let tl = self.pages.get_top_left(location);
        let Some(br) = self.pages.get_bottom_right(location) else {
            return String::new();
        };

        let mut rows: Vec<String> = Vec::new();
        let mut current = String::new();
        let mut pending: usize = 0;

        let mut it = self
            .pages
            .pin_row_iterator(tl, Direction::RightDown, Some(br));
        while let Some(pin) = it.next(&self.pages) {
            let rac = self.pages.pin_row_and_cell(pin);
            // SAFETY: the row belongs to the pin's page.
            let (wrap, wrap_cont) = unsafe { ((*rac.row).wrap(), (*rac.row).wrap_continuation()) };
            let cols = self.pages.node_cols(pin.node);
            let cells: Vec<Cell> = self.pages.pin_cells(pin, CellSubset::All).to_vec();

            for (i, cell) in cells.iter().take(cols).enumerate() {
                let cell = *cell;
                match cell.wide() {
                    Wide::SpacerHead | Wide::SpacerTail => continue,
                    Wide::Narrow | Wide::Wide => {}
                }

                if !cell.has_text() {
                    pending += 1;
                    continue;
                }

                if pending > 0 {
                    current.push_str(&" ".repeat(pending));
                    pending = 0;
                }

                if let Some(ch) = char::from_u32(cell.codepoint()) {
                    current.push(ch);
                }
                if cell.has_grapheme()
                    && let Some(cps) = unsafe {
                        // SAFETY: `i < cols` and `rac.cell` is the first cell
                        // of this row.
                        let cell_ptr = rac.cell.add(i);
                        self.pages.page(pin.node).lookup_grapheme(cell_ptr)
                    }
                {
                    for cp in cps {
                        if let Some(ch) = char::from_u32(*cp) {
                            current.push(ch);
                        }
                    }
                }
            }

            let next_line = !unwrap || !wrap;
            if next_line {
                rows.push(std::mem::take(&mut current));
                pending = 0;
            } else {
                // A wrapped row keeps its pending blank count for the next
                // physical row.
            }
            if unwrap && !wrap_cont {
                // Blank cell carry is only relevant for wrapped runs; the
                // pending count above is already correct.
            }
        }

        if !current.is_empty() || pending > 0 {
            rows.push(current);
        }

        while rows.last().is_some_and(|row| row.trim_end().is_empty()) {
            rows.pop();
        }

        rows.iter()
            .map(|row| row.trim_end())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Convenience wrapper matching `dumpStringAlloc` for a point tag.
    pub fn dump_string_alloc(&mut self, location: Tag) -> String {
        self.dump_string_all(location, false)
    }

    /// Convenience wrapper matching `dumpStringAllocUnwrapped`.
    pub fn dump_string_alloc_unwrapped(&mut self, location: Tag) -> String {
        self.dump_string_all(location, true)
    }

    // ---------------------------------------------------------------------

    /// Copy another cursor's position, style, and optionally hyperlink.
    pub fn cursor_copy(
        &mut self,
        other: &Cursor,
        copy_hyperlink: bool,
    ) -> Result<(), pagelist::IncreaseCapacityError> {
        assert!(other.x < self.pages.cols);
        assert!(other.y < self.pages.rows);

        self.end_hyperlink();

        let old_style_id = self.cursor.style_id;
        let old_pin = self.cursor_pin();
        let old_x = self.cursor.x;
        let old_y = self.cursor.y;

        self.cursor.x = other.x;
        self.cursor.y = other.y;
        self.cursor.cursor_style = other.cursor_style;
        self.cursor.pending_wrap = other.pending_wrap;
        self.cursor.protected = other.protected;
        self.cursor.style = other.style;
        self.cursor.style_id = old_style_id;
        self.cursor.semantic_content = other.semantic_content;
        self.cursor.semantic_content_clear_eol = other.semantic_content_clear_eol;
        self.cursor.hyperlink_id = 0;
        self.cursor.hyperlink = None;
        self.set_cursor_pin(old_pin);
        self.cursor.x = old_x;
        self.cursor.y = old_y;

        if self.cursor.semantic_content != page::SemanticContent::Output {
            self.semantic_prompt.seen = true;
        }

        self.manual_style_update()?;
        self.cursor_absolute(other.x, other.y);

        if copy_hyperlink
            && other.hyperlink_id != 0
            && let Some(link) = &other.hyperlink
        {
            self.start_hyperlink(&link.uri, link.explicit_id())?;
        }

        Ok(())
    }
}

/// An update to the cursor's semantic content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SemanticContentUpdate {
    /// The given prompt kind.
    Prompt(semantic_prompt::PromptKind),
    /// Regular output content.
    Output,
    /// User input content.
    Input(SemanticClear),
}

/// How input content is cleared at end of line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SemanticClear {
    /// Explicitly requested by the application.
    Explicit,
    /// Cleared at end of line.
    Eol,
}

/// Screen-level scroll behaviors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScreenScroll {
    Active,
    Top,
    Pin(Pin),
    Row(usize),
    DeltaRow(isize),
    DeltaPrompt(isize),
}

/// Resize options for a screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Resize {
    pub cols: CellCountInt,
    pub rows: CellCountInt,
    /// Whether to reflow soft-wrapped text.
    pub reflow: bool,
    /// Whether the resize may pull rows out of scrollback.
    pub pull_scrollback: bool,
}

impl Resize {
    /// A no-reflow resize to the given dimensions.
    pub const fn new(cols: CellCountInt, rows: CellCountInt) -> Self {
        Self {
            cols,
            rows,
            reflow: false,
            pull_scrollback: true,
        }
    }
}

/// Errors from [`Screen::start_hyperlink`]'s inner operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StartHyperlinkError {
    StringsOutOfMemory,
    SetOutOfMemory,
    SetNeedsRehash,
}

impl hyperlink::Hyperlink {
    /// The explicit ID bytes, if this hyperlink has one.
    fn explicit_id(&self) -> Option<&[u8]> {
        match &self.id {
            hyperlink::HyperlinkId::Explicit(id) => Some(id),
            hyperlink::HyperlinkId::Implicit(_) => None,
        }
    }
}

/// Map a codepoint through a charset table.
fn map_charset(c: u32, set: charsets::Charset) -> u32 {
    if matches!(set, charsets::Charset::Utf8 | charsets::Charset::Ascii) {
        return c;
    }
    if c > u32::from(u8::MAX) {
        return c;
    }
    u32::from(charsets::table(set)[c as usize])
}

// -------------------------------------------------------------------------
// Deferred upstream APIs
// -------------------------------------------------------------------------
//
// The following upstream items are intentionally not present. They must be
// added when their dependencies are ported; none of them is stubbed.
//
// - `selection`, `select`, `clearSelection`, `selectionString`,
//   `selectionStringMap`, `selectionStringImpl`, `selectLine`, `selectAll`,
//   `selectWordBetween`, `selectWord`, `selectOutput`, `lineIterator`
//   (`Selection` and `ScreenFormatter` are not ported).
// - `dumpString` and the formatter-backed `dumpStringAlloc` /
//   `dumpStringAllocUnwrapped` (`ScreenFormatter`, `PinMap`, and `StringMap`
//   are not ported). [`Screen::dump_string_alloc`] and
//   [`Screen::dump_string_alloc_unwrapped`] provide equivalent plain text for
//   core-screen tests, but not styled or VT output.
// - `StringMap` and the selection-string/pin-map helpers.
// - `kitty_images` and every Kitty graphics branch, including image
//   placements during scroll, resize, erase, and reset.
// - The C ABI types and helpers (`Screen.C`, option conversions, etc.).
// - Generated Unicode width and grapheme tables. [`codepoint_width`] covers
//   ASCII, common combining/zero-width ranges, and common wide/CJK/emoji
//   ranges. Grapheme-cluster mode (2027) segmentation is likewise deferred;
//   zero-width codepoints are attached to the previous cell as grapheme data.
//
// `promptClickMove` and `promptClickLine` are ported below because they do
// not need `Selection`.

/// The result of a prompt click-to-move calculation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PromptClickMove {
    pub left: usize,
    pub right: usize,
}

impl PromptClickMove {
    /// No movement.
    pub const ZERO: Self = Self { left: 0, right: 0 };
}

impl Screen {
    /// Calculate the cursor key inputs needed to move to a click location.
    pub fn prompt_click_move(&mut self, click_pin: Pin) -> PromptClickMove {
        let rac = self.pages.pin_row_and_cell(self.cursor_pin());
        // SAFETY: the cell belongs to the cursor page.
        let cell_semantic = unsafe { (*rac.cell).semantic_content() };

        if self.cursor.semantic_content != page::SemanticContent::Input
            && cell_semantic != page::SemanticContent::Input
        {
            return PromptClickMove::ZERO;
        }

        match self.semantic_prompt.click {
            SemanticClick::None | SemanticClick::ClickEvents(_) => PromptClickMove::ZERO,
            SemanticClick::Cl(kind) => match kind {
                semantic_prompt::Click::Line
                | semantic_prompt::Click::Multiple
                | semantic_prompt::Click::ConservativeVertical
                | semantic_prompt::Click::SmartVertical => self.prompt_click_line(click_pin),
            },
        }
    }

    fn prompt_click_line(&mut self, click_pin: Pin) -> PromptClickMove {
        let cursor_pin = self.cursor_pin();
        if cursor_pin.eql(click_pin) {
            return PromptClickMove::ZERO;
        }

        if self.pages.pin_before(cursor_pin, click_pin) {
            let mut count = 0usize;
            let mut row_it =
                self.pages
                    .pin_row_iterator(cursor_pin, Direction::RightDown, Some(click_pin));

            'rows: while let Some(row_pin) = row_it.next(&self.pages) {
                let rac = self.pages.pin_row_and_cell(row_pin);
                // SAFETY: the row belongs to the pin's page.
                let (row_prompt, wrap) =
                    unsafe { ((*rac.row).semantic_prompt(), (*rac.row).wrap()) };
                let cells = self.pages.pin_cells(row_pin, CellSubset::All);
                let is_cursor_row = row_pin.node == cursor_pin.node && row_pin.y == cursor_pin.y;

                if !is_cursor_row && row_prompt != page::SemanticPrompt::PromptContinuation {
                    break;
                }

                let start_x: usize = if is_cursor_row {
                    usize::from(cursor_pin.x) + 1
                } else {
                    match cells
                        .iter()
                        .position(|c| c.semantic_content() == page::SemanticContent::Input)
                    {
                        Some(x) => x,
                        None => cells.len(),
                    }
                };

                for (x, cell) in cells.iter().enumerate().skip(start_x) {
                    if cell.semantic_content() != page::SemanticContent::Input {
                        continue;
                    }
                    count += 1;
                    if row_pin.node == click_pin.node
                        && row_pin.y == click_pin.y
                        && x == usize::from(click_pin.x)
                    {
                        break 'rows;
                    }
                }

                if !wrap {
                    let rac = self.pages.pin_row_and_cell(cursor_pin);
                    // SAFETY: the cell belongs to the cursor page.
                    if unsafe { (*rac.cell).semantic_content() } == page::SemanticContent::Input {
                        count += 1;
                    }
                    break;
                }
            }

            PromptClickMove {
                left: 0,
                right: count,
            }
        } else {
            let mut count = 0usize;
            let mut row_it =
                self.pages
                    .pin_row_iterator(cursor_pin, Direction::LeftUp, Some(click_pin));

            while let Some(row_pin) = row_it.next(&self.pages) {
                let rac = self.pages.pin_row_and_cell(row_pin);
                // SAFETY: the row belongs to the pin's page.
                let wrap_cont = unsafe { (*rac.row).wrap_continuation() };
                let cells = self.pages.pin_cells(row_pin, CellSubset::All);

                let end_len: usize = if row_pin.node == cursor_pin.node && row_pin.y == cursor_pin.y
                {
                    usize::from(cursor_pin.x)
                } else {
                    cells.len()
                };

                for x in (0..end_len).rev() {
                    let cell = cells[x];
                    if cell.semantic_content() != page::SemanticContent::Input {
                        continue;
                    }
                    count += 1;
                    if row_pin.node == click_pin.node
                        && row_pin.y == click_pin.y
                        && x == usize::from(click_pin.x)
                    {
                        return PromptClickMove {
                            left: count,
                            right: 0,
                        };
                    }
                }

                if !wrap_cont {
                    break;
                }
            }

            PromptClickMove {
                left: count,
                right: 0,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::size::CellCountInt;

    fn screen(cols: CellCountInt, rows: CellCountInt, scrollback: Option<usize>) -> Screen {
        Screen::init(Options {
            cols,
            rows,
            max_scrollback_bytes: scrollback,
            max_scrollback_lines: None,
        })
        .unwrap()
    }

    #[test]
    fn read_and_write() {
        let mut s = screen(80, 24, Some(1000));
        assert_eq!(0, s.cursor.style_id);
        s.test_write_string("hello, world").unwrap();
        assert_eq!("hello, world", s.dump_string_alloc(Tag::Screen));
    }

    #[test]
    fn read_and_write_newline() {
        let mut s = screen(80, 24, Some(1000));
        s.test_write_string("hello\nworld").unwrap();
        assert_eq!("hello\nworld", s.dump_string_alloc(Tag::Screen));
    }

    #[test]
    fn read_and_write_scrollback() {
        let mut s = screen(80, 2, Some(1000));
        s.test_write_string("hello\nworld\ntest").unwrap();
        assert_eq!("hello\nworld\ntest", s.dump_string_alloc(Tag::Screen));
        assert_eq!("world\ntest", s.dump_string_alloc(Tag::Active));
    }

    #[test]
    fn read_and_write_no_scrollback_small() {
        let mut s = screen(80, 2, Some(0));
        s.test_write_string("hello\nworld\ntest").unwrap();
        assert_eq!("world\ntest", s.dump_string_alloc(Tag::Screen));
        assert_eq!("world\ntest", s.dump_string_alloc(Tag::Active));
    }

    #[test]
    fn read_and_write_no_scrollback_large() {
        let mut s = screen(80, 2, Some(0));
        for i in 0..1000 {
            s.test_write_string(&format!("{i}\n")).unwrap();
        }
        s.test_write_string("1000").unwrap();
        assert_eq!("999\n1000", s.dump_string_alloc(Tag::Screen));
    }

    #[test]
    fn cursor_copy_xy() {
        let mut s = screen(10, 10, Some(0));
        s.cursor_absolute(2, 3);
        assert_eq!(2, s.cursor.x);
        assert_eq!(3, s.cursor.y);

        let mut s2 = screen(10, 10, Some(0));
        s2.cursor_copy(&s.cursor, true).unwrap();
        assert_eq!(2, s2.cursor.x);
        assert_eq!(3, s2.cursor.y);
    }
}

#[cfg(test)]
mod tests_more {
    use super::*;
    use crate::terminal::size::CellCountInt;

    fn screen(cols: CellCountInt, rows: CellCountInt, scrollback: Option<usize>) -> Screen {
        Screen::init(Options {
            cols,
            rows,
            max_scrollback_bytes: scrollback,
            max_scrollback_lines: None,
        })
        .unwrap()
    }

    #[test]
    fn reset_cursor_pin_is_not_garbage() {
        let mut s = screen(80, 24, Some(1000));
        s.test_write_string("hello, world").unwrap();
        s.reset();
        assert!(!s.cursor_pin().garbage);
    }

    #[test]
    fn resize_erasing_cursor_row_leaves_pin_not_garbage() {
        let mut s = screen(12, 6, Some(0));
        s.cursor_absolute(0, 5);
        s.test_write_string("x").unwrap();
        s.cursor_absolute(0, 0);
        s.resize(Resize::new(12, 3)).unwrap();
        assert!(!s.cursor_pin().garbage);
    }

    #[test]
    fn cursor_copy_writes_at_position() {
        let mut s = screen(10, 10, Some(0));
        s.cursor_absolute(2, 3);
        let cursor = s.cursor.clone();

        let mut s2 = screen(10, 10, Some(0));
        s2.cursor_copy(&cursor, true).unwrap();
        assert_eq!(2, s2.cursor.x);
        assert_eq!(3, s2.cursor.y);
        s2.test_write_string("Hello").unwrap();
        assert_eq!("\n\n\n  Hello", s2.dump_string_alloc(Tag::Screen));
    }

    #[test]
    fn cursor_copy_style_deref() {
        let s = screen(10, 10, Some(0));
        let mut s2 = screen(10, 10, Some(0));
        let page_id = s2.pages.first().unwrap();

        s2.set_attribute(super::super::sgr::Attribute::Bold)
            .unwrap();
        {
            let page = s2.pages.page(page_id);
            assert_eq!(1, page.styles.count());
        }
        assert!(s2.cursor.style.bold());

        s2.cursor_copy(&s.cursor, true).unwrap();
        assert!(!s2.cursor.style.bold());
        let page = s2.pages.page(page_id);
        assert_eq!(0, page.styles.count());
    }

    #[test]
    fn cursor_copy_style_copy() {
        let mut s = screen(10, 10, Some(0));
        s.set_attribute(super::super::sgr::Attribute::Bold).unwrap();
        let cursor = s.cursor.clone();

        let mut s2 = screen(10, 10, Some(0));
        let page_id = s2.pages.first().unwrap();
        s2.cursor_copy(&cursor, true).unwrap();
        assert!(s2.cursor.style.bold());
        let page = s2.pages.page(page_id);
        assert_eq!(1, page.styles.count());
    }

    #[test]
    fn cursor_copy_hyperlink_deref() {
        let s = screen(10, 10, Some(0));
        let mut s2 = screen(10, 10, Some(0));
        let page_id = s2.pages.first().unwrap();

        s2.start_hyperlink(b"https://example.com/", None).unwrap();
        {
            let page = s2.pages.page(page_id);
            assert_eq!(1, page.hyperlink_set.count());
        }
        assert_ne!(0, s2.cursor.hyperlink_id);

        s2.cursor_copy(&s.cursor, true).unwrap();
        let page = s2.pages.page(page_id);
        assert_eq!(0, page.hyperlink_set.count());
        assert_eq!(0, s2.cursor.hyperlink_id);
    }

    #[test]
    fn cursor_copy_hyperlink_copy() {
        let mut s = screen(10, 10, Some(0));
        s.start_hyperlink(b"https://example.com/", None).unwrap();
        let cursor = s.cursor.clone();
        assert_ne!(0, cursor.hyperlink_id);

        let mut s2 = screen(10, 10, Some(0));
        let page_id = s2.pages.first().unwrap();
        assert_eq!(0, s2.cursor.hyperlink_id);

        s2.cursor_copy(&cursor, true).unwrap();
        let page = s2.pages.page(page_id);
        assert_eq!(1, page.hyperlink_set.count());
        assert_ne!(0, s2.cursor.hyperlink_id);
    }

    #[test]
    fn cursor_copy_hyperlink_copy_disabled() {
        let mut s = screen(10, 10, Some(0));
        s.start_hyperlink(b"https://example.com/", None).unwrap();
        let cursor = s.cursor.clone();

        let mut s2 = screen(10, 10, Some(0));
        let page_id = s2.pages.first().unwrap();
        s2.cursor_copy(&cursor, false).unwrap();
        let page = s2.pages.page(page_id);
        assert_eq!(0, page.hyperlink_set.count());
        assert_eq!(0, s2.cursor.hyperlink_id);
    }
}

#[cfg(test)]
mod tests_style_clear {
    use super::*;
    use crate::terminal::parser::SepList;
    use crate::terminal::sgr;
    use crate::terminal::size::CellCountInt;

    fn screen(cols: CellCountInt, rows: CellCountInt, scrollback: Option<usize>) -> Screen {
        Screen::init(Options {
            cols,
            rows,
            max_scrollback_bytes: scrollback,
            max_scrollback_lines: None,
        })
        .unwrap()
    }

    fn params(p: &[u16]) -> sgr::Parser<'_> {
        sgr::Parser {
            params: p,
            params_sep: SepList::EMPTY,
            idx: 0,
        }
    }

    #[test]
    fn style_basics() {
        let mut s = screen(80, 24, Some(1000));
        let page_id = s.pages.first().unwrap();
        {
            let page = s.pages.page(page_id);
            assert_eq!(0, page.styles.count());
        }

        s.set_attribute(sgr::Attribute::Bold).unwrap();
        assert_ne!(0, s.cursor.style_id);
        assert!(s.cursor.style.bold());
        {
            let page = s.pages.page(page_id);
            assert_eq!(1, page.styles.count());
        }

        s.set_attribute(sgr::Attribute::Italic).unwrap();
        assert_ne!(0, s.cursor.style_id);
        assert!(s.cursor.style.italic());
        let page = s.pages.page(page_id);
        assert_eq!(1, page.styles.count());
    }

    #[test]
    fn set_attributes_applies_several_with_one_style() {
        let mut s = screen(80, 24, Some(1000));
        let page_id = s.pages.first().unwrap();

        s.set_attributes(params(&[1, 3, 38, 5, 100])).unwrap();
        assert_ne!(style::DEFAULT_ID, s.cursor.style_id);
        {
            let page = s.pages.page(page_id);
            assert_eq!(1, page.styles.count());
            let page = s.pages.page(page_id);
            let interned = unsafe { *page.styles.get(page.memory, s.cursor.style_id) };
            assert!(interned.eql(s.cursor.style));
            assert!(interned.bold());
            assert!(interned.italic());
            assert_eq!(style::Color::palette(100), interned.fg_color());
        }

        let id = s.cursor.style_id;
        s.set_attributes(params(&[0, 1, 3, 38, 5, 100])).unwrap();
        assert_eq!(id, s.cursor.style_id);
        let page = s.pages.page(page_id);
        assert_eq!(1, page.styles.count());

        s.set_attributes(params(&[1, 0])).unwrap();
        assert_eq!(style::DEFAULT_ID, s.cursor.style_id);
        let page = s.pages.page(page_id);
        assert_eq!(0, page.styles.count());

        s.set_attribute(sgr::Attribute::Bold).unwrap();
        s.set_attributes(params(&[])).unwrap();
        assert_eq!(style::DEFAULT_ID, s.cursor.style_id);
        let page = s.pages.page(page_id);
        assert_eq!(0, page.styles.count());
    }

    #[test]
    fn style_reset_to_default() {
        let mut s = screen(80, 24, Some(1000));
        s.set_attribute(sgr::Attribute::Bold).unwrap();
        assert_ne!(0, s.cursor.style_id);
        s.set_attribute(sgr::Attribute::ResetBold).unwrap();
        assert_eq!(0, s.cursor.style_id);
        let page_id = s.pages.first().unwrap();
        let page = s.pages.page(page_id);
        assert_eq!(0, page.styles.count());
    }

    #[test]
    fn style_reset_with_unset() {
        let mut s = screen(80, 24, Some(1000));
        s.set_attribute(sgr::Attribute::Bold).unwrap();
        assert_ne!(0, s.cursor.style_id);
        s.set_attribute(sgr::Attribute::Unset).unwrap();
        assert_eq!(0, s.cursor.style_id);
        let page_id = s.pages.first().unwrap();
        let page = s.pages.page(page_id);
        assert_eq!(0, page.styles.count());
    }

    #[test]
    fn clear_rows_active_one_line() {
        let mut s = screen(80, 24, Some(1000));
        s.test_write_string("hello, world").unwrap();
        s.clear_rows(Point::Active(Coordinate::default()), None, false);
        assert!(s.pages.is_dirty(Point::Active(Coordinate::default())));
        assert_eq!("", s.dump_string_alloc(Tag::Screen));
    }

    #[test]
    fn clear_rows_active_multi_line() {
        let mut s = screen(80, 24, Some(1000));
        s.test_write_string("hello\nworld").unwrap();
        s.clear_rows(Point::Active(Coordinate::default()), None, false);
        assert!(s.pages.is_dirty(Point::Active(Coordinate::default())));
        assert!(s.pages.is_dirty(Point::Active(Coordinate { x: 0, y: 1 })));
        assert_eq!("", s.dump_string_alloc(Tag::Screen));
    }

    #[test]
    fn clear_rows_active_styled_line() {
        let mut s = screen(80, 24, Some(1000));
        s.set_attribute(sgr::Attribute::Bold).unwrap();
        s.test_write_string("hello world").unwrap();
        s.set_attribute(sgr::Attribute::Unset).unwrap();
        let page_id = s.pages.first().unwrap();
        {
            let page = s.pages.page(page_id);
            assert_eq!(1, page.styles.count());
        }

        s.clear_rows(Point::Active(Coordinate::default()), None, false);
        let page = s.pages.page(page_id);
        assert_eq!(0, page.styles.count());
        assert_eq!("", s.dump_string_alloc(Tag::Screen));
    }

    #[test]
    fn clear_rows_uses_stored_page_width() {
        let mut s = screen(2, 1, Some(0));
        s.test_write_string("AB").unwrap();
        let node = s.pages.first().unwrap();
        s.pages.cols = 4;
        s.clear_rows(Point::Screen(Coordinate::default()), None, false);
        let cols = s.pages.node_cols(node);
        assert_eq!(2, cols);
        let page = s.pages.page(node);
        let row = page.get_row(0);
        let cells = unsafe { page.get_cells(row) };
        assert!(cells.iter().all(|cell| cell.is_empty()));
    }

    #[test]
    fn clear_rows_protected() {
        let mut s = screen(80, 24, Some(1000));
        s.test_write_string("UNPROTECTED").unwrap();
        s.cursor.protected = true;
        s.test_write_string("PROTECTED").unwrap();
        s.cursor.protected = false;
        s.test_write_string("UNPROTECTED").unwrap();
        s.test_write_string("\n").unwrap();
        s.cursor.protected = true;
        s.test_write_string("PROTECTED").unwrap();
        s.cursor.protected = false;
        s.test_write_string("UNPROTECTED").unwrap();
        s.cursor.protected = true;
        s.test_write_string("PROTECTED").unwrap();
        s.cursor.protected = false;

        s.clear_rows(Point::Active(Coordinate::default()), None, true);
        assert_eq!(
            "           PROTECTED\nPROTECTED           PROTECTED",
            s.dump_string_alloc(Tag::Screen)
        );
    }

    #[test]
    fn erase_rows_history() {
        let mut s = screen(5, 5, Some(1000));
        s.test_write_string("1\n2\n3\n4\n5\n6").unwrap();
        assert_eq!("2\n3\n4\n5\n6", s.dump_string_alloc(Tag::Active));
        assert_eq!("1\n2\n3\n4\n5\n6", s.dump_string_alloc(Tag::Screen));

        s.erase_history(None);
        assert_eq!("2\n3\n4\n5\n6", s.dump_string_alloc(Tag::Active));
        assert_eq!("2\n3\n4\n5\n6", s.dump_string_alloc(Tag::Screen));
    }

    #[test]
    fn erase_rows_history_with_more_lines() {
        let mut s = screen(5, 5, Some(1000));
        s.test_write_string("A\nB\nC\n1\n2\n3\n4\n5\n6").unwrap();
        assert_eq!("2\n3\n4\n5\n6", s.dump_string_alloc(Tag::Active));
        assert_eq!(
            "A\nB\nC\n1\n2\n3\n4\n5\n6",
            s.dump_string_alloc(Tag::Screen)
        );

        s.erase_history(None);
        assert_eq!("2\n3\n4\n5\n6", s.dump_string_alloc(Tag::Active));
        assert_eq!("2\n3\n4\n5\n6", s.dump_string_alloc(Tag::Screen));
    }

    #[test]
    fn erase_rows_active_partial() {
        let mut s = screen(5, 5, Some(0));
        s.test_write_string("1\n2\n3").unwrap();
        assert_eq!("1\n2\n3", s.dump_string_alloc(Tag::Active));

        s.erase_active(1);
        assert_eq!("3", s.dump_string_alloc(Tag::Active));
        assert_eq!("3", s.dump_string_alloc(Tag::Screen));
    }
}

#[cfg(test)]
mod tests_scroll {
    use super::*;
    use crate::terminal::color::RGB;
    use crate::terminal::page::ContentTag;
    use crate::terminal::pagelist::Viewport;
    use crate::terminal::sgr;
    use crate::terminal::size::CellCountInt;

    fn screen(cols: CellCountInt, rows: CellCountInt, scrollback: Option<usize>) -> Screen {
        Screen::init(Options {
            cols,
            rows,
            max_scrollback_bytes: scrollback,
            max_scrollback_lines: None,
        })
        .unwrap()
    }

    fn style_bold(s: &mut Screen, page_id: NodeId) -> bool {
        let page = s.pages.page(page_id);
        let val = unsafe { *page.styles.get(page.memory, s.cursor.style_id) };
        val.bold()
    }

    #[test]
    fn cursor_cell_end_of_prev_across_mixed_width_pages() {
        let mut s = screen(4, 2, Some(0));
        s.test_write_string("ABCDE").unwrap();
        let first = s.pages.first().unwrap();
        s.pages.split(Pin::at(first, 0, 1)).unwrap();
        s.cursor_reload();
        let second = s.pages.next_node(first).unwrap();
        s.pages.page(first).size.cols = 2;

        assert_eq!(second, s.cursor_pin().node);
        let expected = {
            let page = s.pages.page(first);
            page.get_row_and_cell(1, 0).cell
        };
        assert_eq!(expected, s.cursor_cell_end_of_prev());
    }

    #[test]
    fn cursor_down_across_pages_preserves_style() {
        let mut s = screen(10, 3, Some(1));
        let start_page = s.pages.last().unwrap();
        let rem = s.pages.node_capacity(start_page).rows;
        s.pages.pause_integrity_checks(true);
        for _ in 0..rem {
            s.cursor_down_or_scroll().unwrap();
        }
        s.pages.pause_integrity_checks(false);

        assert_ne!(start_page, s.cursor_pin().node);
        s.cursor_up(1);
        assert_eq!(start_page, s.cursor_pin().node);

        s.set_attribute(sgr::Attribute::Bold).unwrap();
        let first = s.pages.first().unwrap();
        assert!(style_bold(&mut s, first));

        s.cursor_down(1);
        let page = s.cursor_pin().node;
        assert!(style_bold(&mut s, page));
    }

    #[test]
    fn cursor_up_across_pages_preserves_style() {
        let mut s = screen(10, 3, Some(1));
        let start_page = s.pages.last().unwrap();
        let rem = s.pages.node_capacity(start_page).rows;
        s.pages.pause_integrity_checks(true);
        for _ in 0..rem {
            s.cursor_down_or_scroll().unwrap();
        }
        s.pages.pause_integrity_checks(false);

        assert_ne!(start_page, s.cursor_pin().node);
        s.set_attribute(sgr::Attribute::Bold).unwrap();
        let page = s.cursor_pin().node;
        assert!(style_bold(&mut s, page));

        s.cursor_up(1);
        assert_eq!(start_page, s.cursor_pin().node);
        assert!(style_bold(&mut s, start_page));
    }

    #[test]
    fn cursor_absolute_across_pages_preserves_style() {
        let mut s = screen(10, 3, Some(1));
        let start_page = s.pages.last().unwrap();
        let rem = s.pages.node_capacity(start_page).rows;
        s.pages.pause_integrity_checks(true);
        for _ in 0..rem {
            s.cursor_down_or_scroll().unwrap();
        }
        s.pages.pause_integrity_checks(false);

        s.set_attribute(sgr::Attribute::Bold).unwrap();
        s.cursor_absolute(1, 1);
        assert_eq!(start_page, s.cursor_pin().node);
        assert!(style_bold(&mut s, start_page));
    }

    #[test]
    fn scrolling() {
        let mut s = screen(10, 3, Some(0));
        s.set_attribute(sgr::Attribute::DirectColorBg(RGB { r: 155, g: 0, b: 0 }))
            .unwrap();
        s.test_write_string("1ABCD\n2EFGH\n3IJKL").unwrap();

        s.cursor_down_scroll().unwrap();
        assert_eq!("2EFGH\n3IJKL", s.dump_string_alloc(Tag::Viewport));

        {
            let cell = s
                .pages
                .get_cell(Point::Active(Coordinate { x: 0, y: 2 }))
                .unwrap();
            assert_eq!(ContentTag::BgColorRgb, unsafe {
                (*cell.cell).content_tag()
            });
            assert_eq!(page::CellRgb { r: 155, g: 0, b: 0 }, unsafe {
                (*cell.cell).content_rgb()
            });
        }

        assert!(s.pages.is_dirty(Point::Active(Coordinate { x: 0, y: 0 })));
        assert!(s.pages.is_dirty(Point::Active(Coordinate { x: 0, y: 1 })));
        assert!(s.pages.is_dirty(Point::Active(Coordinate { x: 0, y: 2 })));

        s.scroll(ScreenScroll::Active);
        assert_eq!("2EFGH\n3IJKL", s.dump_string_alloc(Tag::Viewport));
    }

    #[test]
    fn scrolling_single_row_no_scrollback() {
        let mut s = screen(10, 1, Some(0));
        s.test_write_string("1ABCD").unwrap();
        s.cursor_down_scroll().unwrap();
        assert_eq!("", s.dump_string_alloc(Tag::Viewport));
        assert!(s.pages.is_dirty(Point::Active(Coordinate::default())));
    }

    #[test]
    fn scrolling_single_row_with_scrollback() {
        let mut s = screen(10, 1, Some(1));
        s.test_write_string("1ABCD").unwrap();
        s.cursor_down_scroll().unwrap();
        assert_eq!("", s.dump_string_alloc(Tag::Viewport));
        assert!(s.pages.is_dirty(Point::Active(Coordinate::default())));
        assert!(s.pages.is_dirty(Point::Screen(Coordinate::default())));

        s.scroll(ScreenScroll::DeltaRow(-1));
        assert_eq!("1ABCD", s.dump_string_alloc(Tag::Viewport));
    }

    #[test]
    fn scrolling_across_pages_preserves_style() {
        let mut s = screen(10, 3, Some(1));
        s.set_attribute(sgr::Attribute::Bold).unwrap();
        s.test_write_string("1ABCD\n2EFGH\n3IJKL").unwrap();
        let start_page = s.pages.last().unwrap();
        let start_rows = s.pages.node_rows(start_page);
        let rem = usize::from(s.pages.node_capacity(start_page).rows) - start_rows + 1;
        s.pages.pause_integrity_checks(true);
        for _ in 0..rem {
            s.cursor_down_or_scroll().unwrap();
        }
        s.pages.pause_integrity_checks(false);

        let page = s.pages.last().unwrap();
        assert_ne!(start_page, page);
        assert!(style_bold(&mut s, page));
    }

    #[test]
    fn scroll_down_from_zero() {
        let mut s = screen(10, 3, Some(0));
        s.test_write_string("1ABCD\n2EFGH\n3IJKL").unwrap();
        s.scroll(ScreenScroll::DeltaRow(-1));
        assert_eq!(Viewport::Active, s.pages.viewport());
        assert_eq!("1ABCD\n2EFGH\n3IJKL", s.dump_string_alloc(Tag::Viewport));
    }

    #[test]
    fn scrollback_various_cases() {
        let mut s = screen(10, 3, Some(1));
        s.test_write_string("1ABCD\n2EFGH\n3IJKL").unwrap();
        s.cursor_down_scroll().unwrap();
        assert_eq!("2EFGH\n3IJKL", s.dump_string_alloc(Tag::Viewport));

        s.scroll(ScreenScroll::Active);
        assert_eq!("2EFGH\n3IJKL", s.dump_string_alloc(Tag::Viewport));

        s.scroll(ScreenScroll::DeltaRow(-1));
        assert_ne!(Viewport::Active, s.pages.viewport());
        assert_eq!("1ABCD\n2EFGH\n3IJKL", s.dump_string_alloc(Tag::Viewport));

        s.scroll(ScreenScroll::DeltaRow(-1));
        assert_eq!("1ABCD\n2EFGH\n3IJKL", s.dump_string_alloc(Tag::Viewport));

        s.scroll(ScreenScroll::Active);
        assert_eq!("2EFGH\n3IJKL", s.dump_string_alloc(Tag::Viewport));

        s.scroll(ScreenScroll::DeltaRow(1));
        assert_eq!("2EFGH\n3IJKL", s.dump_string_alloc(Tag::Viewport));

        s.scroll(ScreenScroll::Top);
        assert_eq!("1ABCD\n2EFGH\n3IJKL", s.dump_string_alloc(Tag::Viewport));

        s.clear_rows(Point::Active(Coordinate::default()), None, false);
        assert_eq!("1ABCD", s.dump_string_alloc(Tag::Viewport));

        s.scroll(ScreenScroll::Active);
        assert_eq!("", s.dump_string_alloc(Tag::Viewport));
    }

    #[test]
    fn scrollback_with_multi_row_delta() {
        let mut s = screen(10, 3, Some(3));
        s.test_write_string("1ABCD\n2EFGH\n3IJKL\n4ABCD\n5EFGH\n6IJKL")
            .unwrap();

        s.scroll(ScreenScroll::Top);
        assert_eq!("1ABCD\n2EFGH\n3IJKL", s.dump_string_alloc(Tag::Viewport));

        s.scroll(ScreenScroll::DeltaRow(5));
        assert_eq!(Viewport::Active, s.pages.viewport());
        assert_eq!("4ABCD\n5EFGH\n6IJKL", s.dump_string_alloc(Tag::Viewport));
    }

    #[test]
    fn scrollback_empty() {
        let mut s = screen(10, 3, Some(50));
        s.test_write_string("1ABCD\n2EFGH\n3IJKL").unwrap();
        s.scroll(ScreenScroll::DeltaRow(1));
        assert_eq!("1ABCD\n2EFGH\n3IJKL", s.dump_string_alloc(Tag::Viewport));
    }

    #[test]
    fn scrollback_does_not_move_viewport_if_not_at_bottom() {
        let mut s = screen(10, 3, Some(3));
        s.test_write_string("1ABCD\n2EFGH\n3IJKL\n4ABCD\n5EFGH")
            .unwrap();

        s.scroll(ScreenScroll::DeltaRow(-1));
        assert_eq!("2EFGH\n3IJKL\n4ABCD", s.dump_string_alloc(Tag::Viewport));

        s.cursor_down_scroll().unwrap();
        assert_eq!("2EFGH\n3IJKL\n4ABCD", s.dump_string_alloc(Tag::Viewport));

        s.cursor_down_scroll().unwrap();
        assert_eq!("2EFGH\n3IJKL\n4ABCD", s.dump_string_alloc(Tag::Viewport));
    }
}

#[cfg(test)]
mod tests_region_scroll {
    use super::*;
    use crate::terminal::color::RGB;
    use crate::terminal::page::ContentTag;
    use crate::terminal::sgr;
    use crate::terminal::size::CellCountInt;

    fn screen(cols: CellCountInt, rows: CellCountInt, scrollback: Option<usize>) -> Screen {
        Screen::init(Options {
            cols,
            rows,
            max_scrollback_bytes: scrollback,
            max_scrollback_lines: None,
        })
        .unwrap()
    }

    fn fill_to_new_page(s: &mut Screen, keep: usize) {
        let first = s.pages.first().unwrap();
        let rows = usize::from(s.pages.node_capacity(first).rows);
        s.pages.pause_integrity_checks(true);
        for _ in 0..rows.saturating_sub(keep) {
            s.test_write_string("\n").unwrap();
        }
        s.pages.pause_integrity_checks(false);
    }

    #[test]
    fn cursor_scroll_region_up_simple() {
        let mut s = screen(5, 5, Some(0));
        s.test_write_string("1ABCD\n2EFGH\n3IJKL\n4MNOP\n5QRST")
            .unwrap();
        s.cursor_absolute(1, 2);
        s.cursor_scroll_region_up(2).unwrap();
        assert_eq!(1, s.cursor.x);
        assert_eq!(2, s.cursor.y);
        assert_eq!(
            "2EFGH\n3IJKL\n\n4MNOP\n5QRST",
            s.dump_string_alloc(Tag::Screen)
        );
    }

    #[test]
    fn cursor_scroll_region_up_renews_page_generation() {
        let mut s = screen(5, 5, Some(0));
        s.test_write_string("1ABCD\n2EFGH\n3IJKL\n4MNOP\n5QRST")
            .unwrap();
        s.cursor_absolute(0, 2);
        let node = s.cursor_pin().node;
        let serial = s.pages.node(node).serial;
        s.cursor_scroll_region_up(2).unwrap();
        assert!(!s.pages.node_is_valid(node, serial));
    }

    #[test]
    fn cursor_scroll_region_up_region_spans_pages() {
        let mut s = screen(10, 5, Some(10));
        fill_to_new_page(&mut s, 3);
        s.test_write_string("1A\n2B\n3C\n4D\n5E").unwrap();

        s.cursor_absolute(0, 3);
        s.set_attribute(sgr::Attribute::Bold).unwrap();
        let last = s.pages.last().unwrap();
        assert_eq!(last, s.cursor_pin().node);
        assert_eq!(0, s.cursor_pin().y);

        s.cursor_scroll_region_up(2).unwrap();
        assert_eq!(0, s.cursor.x);
        assert_eq!(3, s.cursor.y);
        assert_eq!("1A\n3C\n4D\n\n5E", s.dump_string_alloc(Tag::Viewport));

        s.test_write_string("X").unwrap();
        let page = s.cursor_pin().node;
        let page = s.pages.page(page);
        assert_eq!(1, page.styles.count());
    }

    #[test]
    fn cursor_scroll_region_up_region_spans_pages_with_background() {
        let mut s = screen(10, 5, Some(10));
        fill_to_new_page(&mut s, 3);
        s.test_write_string("1A\n2B\n3C\n4D\n5E").unwrap();

        s.cursor_absolute(0, 3);
        s.set_attribute(sgr::Attribute::DirectColorBg(RGB {
            r: 0xFF,
            g: 0,
            b: 0,
        }))
        .unwrap();

        s.cursor_scroll_region_up(2).unwrap();
        assert_eq!("1A\n3C\n4D\n\n5E", s.dump_string_alloc(Tag::Viewport));

        for x in 0..s.pages.cols {
            let cell = s
                .pages
                .get_cell(Point::Active(Coordinate { x, y: 3 }))
                .unwrap();
            assert_eq!(ContentTag::BgColorRgb, unsafe {
                (*cell.cell).content_tag()
            });
            assert_eq!(
                page::CellRgb {
                    r: 0xFF,
                    g: 0,
                    b: 0
                },
                unsafe { (*cell.cell).content_rgb() }
            );
        }
    }

    #[test]
    fn cursor_scroll_region_up_with_styled_erased_row() {
        let mut s = screen(5, 3, Some(0));
        s.set_attribute(sgr::Attribute::Bold).unwrap();
        s.test_write_string("1ABCD").unwrap();
        s.set_attribute(sgr::Attribute::Unset).unwrap();
        s.test_write_string("\n2EFGH\n3IJKL").unwrap();

        s.cursor_absolute(0, 2);
        s.cursor_scroll_region_up(2).unwrap();
        assert_eq!("2EFGH\n3IJKL", s.dump_string_alloc(Tag::Screen));
        let page = s.cursor_pin().node;
        let page = s.pages.page(page);
        assert_eq!(0, page.styles.count());
    }

    #[test]
    fn scrolling_moves_viewport() {
        let mut s = screen(10, 3, Some(1));
        s.test_write_string("1ABCD\n2EFGH\n3IJKL\n").unwrap();
        s.test_write_string("1ABCD\n2EFGH\n3IJKL").unwrap();
        s.scroll(ScreenScroll::DeltaRow(-2));
        assert_eq!("2EFGH\n3IJKL\n1ABCD", s.dump_string_alloc(Tag::Viewport));

        let tl = s.pages.get_top_left(Tag::Viewport);
        assert_eq!(
            Point::Screen(Coordinate { x: 0, y: 1 }),
            s.pages.point_from_pin(Tag::Screen, tl).unwrap()
        );
    }

    #[test]
    fn scroll_and_clear_full_screen() {
        let mut s = screen(10, 3, Some(5));
        s.test_write_string("1ABCD\n2EFGH\n3IJKL").unwrap();
        assert_eq!("1ABCD\n2EFGH\n3IJKL", s.dump_string_alloc(Tag::Viewport));
        s.scroll_clear().unwrap();
        assert_eq!("", s.dump_string_alloc(Tag::Viewport));
        assert_eq!("1ABCD\n2EFGH\n3IJKL", s.dump_string_alloc(Tag::Screen));
    }

    #[test]
    fn scroll_and_clear_partial_screen() {
        let mut s = screen(10, 3, Some(5));
        s.test_write_string("1ABCD\n2EFGH").unwrap();
        assert_eq!("1ABCD\n2EFGH", s.dump_string_alloc(Tag::Viewport));
        s.scroll_clear().unwrap();
        assert_eq!("", s.dump_string_alloc(Tag::Viewport));
        assert_eq!("1ABCD\n2EFGH", s.dump_string_alloc(Tag::Screen));
    }

    #[test]
    fn scroll_and_clear_empty_screen() {
        let mut s = screen(10, 3, Some(5));
        s.scroll_clear().unwrap();
        assert_eq!("", s.dump_string_alloc(Tag::Viewport));
        assert_eq!("", s.dump_string_alloc(Tag::Screen));
    }

    #[test]
    fn scroll_above_same_page() {
        let mut s = screen(10, 3, Some(10));
        s.set_attribute(sgr::Attribute::DirectColorBg(RGB { r: 155, g: 0, b: 0 }))
            .unwrap();
        s.test_write_string("1ABCD\n2EFGH\n3IJKL").unwrap();
        s.cursor_absolute(0, 1);
        s.pages.clear_dirty();

        let node = s.cursor_pin().node;
        let serial = s.pages.node(node).serial;
        s.cursor_scroll_above().unwrap();
        assert!(!s.pages.node_is_valid(node, serial));

        assert_eq!("2EFGH\n\n3IJKL", s.dump_string_alloc(Tag::Viewport));

        let cell = s
            .pages
            .get_cell(Point::Active(Coordinate { x: 0, y: 1 }))
            .unwrap();
        assert_eq!(ContentTag::BgColorRgb, unsafe {
            (*cell.cell).content_tag()
        });
        assert_eq!(page::CellRgb { r: 155, g: 0, b: 0 }, unsafe {
            (*cell.cell).content_rgb()
        });

        assert!(s.pages.is_dirty(Point::Active(Coordinate { x: 0, y: 0 })));
        assert!(s.pages.is_dirty(Point::Active(Coordinate { x: 0, y: 1 })));
        assert!(s.pages.is_dirty(Point::Active(Coordinate { x: 0, y: 2 })));
    }

    #[test]
    fn scroll_above_no_scrollback_bottom_of_page() {
        let mut s = screen(10, 3, Some(0));
        fill_to_new_page(&mut s, 3);
        s.set_attribute(sgr::Attribute::DirectColorBg(RGB { r: 155, g: 0, b: 0 }))
            .unwrap();
        s.test_write_string("1ABCD\n2EFGH\n3IJKL").unwrap();
        s.cursor_absolute(0, 1);
        s.pages.clear_dirty();

        s.cursor_scroll_above().unwrap();
        assert_eq!("2EFGH\n\n3IJKL", s.dump_string_alloc(Tag::Viewport));

        let cell = s
            .pages
            .get_cell(Point::Active(Coordinate { x: 0, y: 1 }))
            .unwrap();
        assert_eq!(ContentTag::BgColorRgb, unsafe {
            (*cell.cell).content_tag()
        });
        assert_eq!(page::CellRgb { r: 155, g: 0, b: 0 }, unsafe {
            (*cell.cell).content_rgb()
        });

        assert!(s.pages.is_dirty(Point::Active(Coordinate { x: 0, y: 0 })));
        assert!(s.pages.is_dirty(Point::Active(Coordinate { x: 0, y: 1 })));
        assert!(s.pages.is_dirty(Point::Active(Coordinate { x: 0, y: 2 })));
    }
}

#[cfg(test)]
mod tests_resize {
    use super::*;
    use crate::terminal::page::{CellRgb, ContentTag};
    use crate::terminal::pagelist::Viewport;
    use crate::terminal::size::CellCountInt;

    fn screen(cols: CellCountInt, rows: CellCountInt, scrollback: Option<usize>) -> Screen {
        Screen::init(Options {
            cols,
            rows,
            max_scrollback_bytes: scrollback,
            max_scrollback_lines: None,
        })
        .unwrap()
    }

    fn resize(s: &mut Screen, cols: CellCountInt, rows: CellCountInt) {
        s.resize(Resize::new(cols, rows)).unwrap();
    }

    fn paint_bg_rows(s: &mut Screen, from_y: CellCountInt) {
        for y in from_y..s.pages.rows {
            let mut cell = Cell::default();
            cell.set_content_tag(ContentTag::BgColorRgb);
            cell.set_content_rgb(CellRgb {
                r: 0xFF,
                g: 0,
                b: 0,
            });
            let c = s
                .pages
                .get_cell(Point::Active(Coordinate { x: 0, y: y.into() }))
                .unwrap();
            unsafe { *c.cell = cell };
        }
    }

    #[test]
    fn clear_history_with_no_history() {
        let mut s = screen(10, 3, Some(3));
        s.test_write_string("4ABCD\n5EFGH\n6IJKL").unwrap();
        assert_eq!(Viewport::Active, s.pages.viewport());
        s.erase_history(None);
        assert_eq!(Viewport::Active, s.pages.viewport());
        assert_eq!("4ABCD\n5EFGH\n6IJKL", s.dump_string_alloc(Tag::Viewport));
        assert_eq!("4ABCD\n5EFGH\n6IJKL", s.dump_string_alloc(Tag::Screen));
    }

    #[test]
    fn clear_history() {
        let mut s = screen(10, 3, Some(3));
        s.test_write_string("1ABCD\n2EFGH\n3IJKL\n4ABCD\n5EFGH\n6IJKL")
            .unwrap();
        assert_eq!(Viewport::Active, s.pages.viewport());
        s.scroll(ScreenScroll::Top);
        assert_eq!("1ABCD\n2EFGH\n3IJKL", s.dump_string_alloc(Tag::Viewport));

        s.erase_history(None);
        assert_eq!(Viewport::Active, s.pages.viewport());
        assert_eq!("4ABCD\n5EFGH\n6IJKL", s.dump_string_alloc(Tag::Viewport));
        assert_eq!("4ABCD\n5EFGH\n6IJKL", s.dump_string_alloc(Tag::Screen));
    }

    #[test]
    fn clear_above_cursor() {
        let mut s = screen(10, 10, Some(3));
        s.test_write_string("4ABCD\n5EFGH\n6IJKL").unwrap();
        s.clear_rows(
            Point::Active(Coordinate { x: 0, y: 0 }),
            Some(Point::Active(Coordinate {
                x: 0,
                y: u32::from(s.cursor.y) - 1,
            })),
            false,
        );
        assert_eq!("\n\n6IJKL", s.dump_string_alloc(Tag::Viewport));
        assert_eq!("\n\n6IJKL", s.dump_string_alloc(Tag::Screen));
        assert_eq!(5, s.cursor.x);
        assert_eq!(2, s.cursor.y);
    }

    #[test]
    fn clear_above_cursor_with_history() {
        let mut s = screen(10, 3, Some(3));
        s.test_write_string("1ABCD\n2EFGH\n3IJKL\n").unwrap();
        s.test_write_string("4ABCD\n5EFGH\n6IJKL").unwrap();
        s.clear_rows(
            Point::Active(Coordinate { x: 0, y: 0 }),
            Some(Point::Active(Coordinate {
                x: 0,
                y: u32::from(s.cursor.y) - 1,
            })),
            false,
        );
        assert_eq!("\n\n6IJKL", s.dump_string_alloc(Tag::Viewport));
        assert_eq!(
            "1ABCD\n2EFGH\n3IJKL\n\n\n6IJKL",
            s.dump_string_alloc(Tag::Screen)
        );
        assert_eq!(5, s.cursor.x);
        assert_eq!(2, s.cursor.y);
    }

    #[test]
    fn resize_no_reflow_more_rows() {
        let mut s = screen(10, 3, Some(0));
        let text = "1ABCD\n2EFGH\n3IJKL";
        s.test_write_string(text).unwrap();
        resize(&mut s, 10, 10);
        assert_eq!(text, s.dump_string_alloc(Tag::Viewport));
    }

    #[test]
    fn resize_no_reflow_less_rows() {
        let mut s = screen(10, 3, Some(0));
        let text = "1ABCD\n2EFGH\n3IJKL";
        s.test_write_string(text).unwrap();
        assert_eq!(5, s.cursor.x);
        assert_eq!(2, s.cursor.y);
        resize(&mut s, 10, 2);
        assert_eq!(5, s.cursor.x);
        assert_eq!(1, s.cursor.y);
        assert_eq!("2EFGH\n3IJKL", s.dump_string_alloc(Tag::Viewport));
    }

    #[test]
    fn resize_no_reflow_less_rows_trims_blank_lines() {
        let mut s = screen(10, 3, Some(0));
        s.test_write_string("1ABCD").unwrap();
        paint_bg_rows(&mut s, 1);
        let cursor = s.cursor.clone();
        resize(&mut s, 6, 2);
        assert_eq!(cursor.x, s.cursor.x);
        assert_eq!(cursor.y, s.cursor.y);
        assert_eq!("1ABCD", s.dump_string_alloc(Tag::Viewport));
    }

    #[test]
    fn resize_no_reflow_more_rows_trims_blank_lines() {
        let mut s = screen(10, 3, Some(0));
        s.test_write_string("1ABCD").unwrap();
        paint_bg_rows(&mut s, 1);
        let cursor = s.cursor.clone();
        resize(&mut s, 10, 7);
        assert_eq!(cursor.x, s.cursor.x);
        assert_eq!(cursor.y, s.cursor.y);
        assert_eq!("1ABCD", s.dump_string_alloc(Tag::Viewport));
    }

    #[test]
    fn resize_no_reflow_more_cols() {
        let mut s = screen(10, 3, Some(0));
        let text = "1ABCD\n2EFGH\n3IJKL";
        s.test_write_string(text).unwrap();
        resize(&mut s, 20, 3);
        assert_eq!(text, s.dump_string_alloc(Tag::Viewport));
    }

    #[test]
    fn resize_no_reflow_less_cols() {
        let mut s = screen(10, 3, Some(0));
        s.test_write_string("1ABCD\n2EFGH\n3IJKL").unwrap();
        resize(&mut s, 4, 3);
        assert_eq!("1ABC\n2EFG\n3IJK", s.dump_string_alloc(Tag::Viewport));
    }

    #[test]
    fn resize_no_reflow_more_rows_with_scrollback_cursor_end() {
        let mut s = screen(7, 3, Some(2));
        let text = "1ABCD\n2EFGH\n3IJKL\n4ABCD\n5EFGH";
        s.test_write_string(text).unwrap();
        resize(&mut s, 7, 10);
        assert_eq!(text, s.dump_string_alloc(Tag::Viewport));
    }

    #[test]
    fn resize_no_reflow_more_rows_no_scrollback_pull() {
        let mut s = screen(7, 3, Some(2));
        let text = "1ABCD\n2EFGH\n3IJKL\n4ABCD\n5EFGH";
        s.test_write_string(text).unwrap();
        assert_eq!(2, s.cursor.y);
        s.resize(Resize {
            cols: 7,
            rows: 10,
            reflow: false,
            pull_scrollback: false,
        })
        .unwrap();
        assert_eq!(2, s.cursor.y);
        assert_eq!("3IJKL\n4ABCD\n5EFGH", s.dump_string_alloc(Tag::Active));
        assert_eq!(text, s.dump_string_alloc(Tag::Screen));
    }

    #[test]
    fn resize_no_reflow_less_rows_with_scrollback() {
        let mut s = screen(7, 3, Some(2));
        s.test_write_string("1ABCD\n2EFGH\n3IJKL\n4ABCD\n5EFGH")
            .unwrap();
        resize(&mut s, 7, 2);
        assert_eq!("4ABCD\n5EFGH", s.dump_string_alloc(Tag::Viewport));
    }

    #[test]
    fn resize_no_reflow_less_rows_with_empty_trailing() {
        let mut s = screen(5, 3, Some(5));
        s.test_write_string("1\n2\n3\n4\n5\n6\n7\n8").unwrap();
        s.scroll_clear().unwrap();
        s.cursor_absolute(0, 0);
        s.test_write_string("A\nB").unwrap();
        let cursor = s.cursor.clone();
        resize(&mut s, 5, 2);
        assert_eq!(cursor.x, s.cursor.x);
        assert_eq!(cursor.y, s.cursor.y);
        assert_eq!("A\nB", s.dump_string_alloc(Tag::Viewport));
    }

    #[test]
    fn resize_no_reflow_more_rows_with_soft_wrapping() {
        let mut s = screen(2, 3, Some(3));
        s.test_write_string("1A2B\n3C4E\n5F6G").unwrap();

        for y in 0..6u32 {
            let cell = s
                .pages
                .get_cell(Point::Screen(Coordinate { x: 0, y }))
                .unwrap();
            let wrapped = unsafe { (*cell.row).wrap() };
            assert_eq!(y % 2 == 0, wrapped);
        }

        resize(&mut s, 2, 10);
        assert_eq!("1A\n2B\n3C\n4E\n5F\n6G", s.dump_string_alloc(Tag::Viewport));

        for y in 0..6u32 {
            let cell = s
                .pages
                .get_cell(Point::Screen(Coordinate { x: 0, y }))
                .unwrap();
            let wrapped = unsafe { (*cell.row).wrap() };
            assert_eq!(y % 2 == 0, wrapped);
        }
    }

    #[test]
    fn resize_more_rows_no_scrollback() {
        let mut s = screen(5, 3, Some(0));
        let text = "1ABCD\n2EFGH\n3IJKL";
        s.test_write_string(text).unwrap();
        let cursor = s.cursor.clone();
        s.resize(Resize {
            cols: 5,
            rows: 10,
            reflow: true,
            pull_scrollback: true,
        })
        .unwrap();
        assert_eq!(cursor.x, s.cursor.x);
        assert_eq!(cursor.y, s.cursor.y);
        assert_eq!(text, s.dump_string_alloc(Tag::Viewport));
        assert_eq!(text, s.dump_string_alloc(Tag::Screen));
    }

    #[test]
    fn resize_more_rows_with_empty_scrollback() {
        let mut s = screen(5, 3, Some(10));
        let text = "1ABCD\n2EFGH\n3IJKL";
        s.test_write_string(text).unwrap();
        let cursor = s.cursor.clone();
        s.resize(Resize {
            cols: 5,
            rows: 10,
            reflow: true,
            pull_scrollback: true,
        })
        .unwrap();
        assert_eq!(cursor.x, s.cursor.x);
        assert_eq!(cursor.y, s.cursor.y);
        assert_eq!(text, s.dump_string_alloc(Tag::Viewport));
        assert_eq!(text, s.dump_string_alloc(Tag::Screen));
    }

    #[test]
    fn resize_more_rows_with_populated_scrollback() {
        let mut s = screen(5, 3, Some(5));
        s.test_write_string("1ABCD\n2EFGH\n3IJKL\n4ABCD\n5EFGH")
            .unwrap();
        assert_eq!("3IJKL\n4ABCD\n5EFGH", s.dump_string_alloc(Tag::Viewport));

        s.cursor_absolute(0, 1);
        s.cursor.pending_wrap = false;
        {
            let cell = s
                .pages
                .get_cell(Point::Active(Coordinate {
                    x: s.cursor.x,
                    y: s.cursor.y.into(),
                }))
                .unwrap();
            assert_eq!('4' as u32, unsafe { (*cell.cell).codepoint() });
        }

        s.resize(Resize {
            cols: 5,
            rows: 10,
            reflow: true,
            pull_scrollback: true,
        })
        .unwrap();

        {
            let cell = s
                .pages
                .get_cell(Point::Active(Coordinate {
                    x: s.cursor.x,
                    y: s.cursor.y.into(),
                }))
                .unwrap();
            assert_eq!('4' as u32, unsafe { (*cell.cell).codepoint() });
        }
        assert_eq!("3IJKL\n4ABCD\n5EFGH", s.dump_string_alloc(Tag::Viewport));
    }

    #[test]
    fn resize_more_cols_no_reflow_pending_wrap() {
        let mut s = screen(5, 3, Some(0));
        let text = "1ABCD\n2EFGH\n3IJKL";
        s.test_write_string(text).unwrap();
        let cursor = s.cursor.clone();
        s.resize(Resize {
            cols: 10,
            rows: 3,
            reflow: false,
            pull_scrollback: true,
        })
        .unwrap();
        assert!(!s.cursor.pending_wrap);
        assert_eq!(cursor.x + 1, s.cursor.x);
        assert_eq!(cursor.y, s.cursor.y);
        assert_eq!(text, s.dump_string_alloc(Tag::Viewport));
        assert_eq!(text, s.dump_string_alloc(Tag::Screen));
    }
}

#[cfg(test)]
mod tests_hyperlink {
    use super::*;
    use crate::terminal::hyperlink::HyperlinkId;
    use crate::terminal::pagelist::IncreaseCapacity;
    use crate::terminal::sgr;
    use crate::terminal::size::CellCountInt;

    fn screen(cols: CellCountInt, rows: CellCountInt, scrollback: Option<usize>) -> Screen {
        Screen::init(Options {
            cols,
            rows,
            max_scrollback_bytes: scrollback,
            max_scrollback_lines: None,
        })
        .unwrap()
    }

    #[test]
    fn hyperlink_start_end() {
        let mut s = screen(5, 5, Some(0));
        assert_eq!(0, s.cursor.hyperlink_id);
        let page_id = s.pages.first().unwrap();
        {
            let page = s.pages.page(page_id);
            assert_eq!(0, page.hyperlink_set.count());
        }

        s.start_hyperlink(b"http://example.com", None).unwrap();
        assert_ne!(0, s.cursor.hyperlink_id);
        {
            let page = s.pages.page(page_id);
            assert_eq!(1, page.hyperlink_set.count());
        }

        s.end_hyperlink();
        assert_eq!(0, s.cursor.hyperlink_id);
        let page = s.pages.page(page_id);
        assert_eq!(0, page.hyperlink_set.count());
    }

    #[test]
    fn hyperlink_accepts_current_values() {
        let mut s = screen(5, 5, Some(0));
        s.start_hyperlink(b"http://example.com", Some(b"current"))
            .unwrap();
        let (uri, id) = {
            let link = s.cursor.hyperlink.as_ref().unwrap();
            let id = match &link.id {
                HyperlinkId::Explicit(v) => v.clone(),
                HyperlinkId::Implicit(_) => panic!("expected explicit id"),
            };
            (link.uri.clone(), id)
        };
        s.start_hyperlink(&uri, Some(&id)).unwrap();
        let link = s.cursor.hyperlink.as_ref().unwrap();
        assert_eq!(b"http://example.com", link.uri.as_slice());
        match &link.id {
            HyperlinkId::Explicit(v) => assert_eq!(b"current", v.as_slice()),
            HyperlinkId::Implicit(_) => panic!("expected explicit id"),
        }
    }

    #[test]
    fn implicit_hyperlink_id_wraps() {
        let mut s = screen(5, 5, Some(0));
        s.cursor.hyperlink_implicit_id = u32::MAX;
        s.start_hyperlink(b"http://example.com", None).unwrap();
        assert_eq!(0, s.cursor.hyperlink_implicit_id);
        match &s.cursor.hyperlink.as_ref().unwrap().id {
            HyperlinkId::Implicit(v) => assert_eq!(u32::MAX, *v),
            HyperlinkId::Explicit(_) => panic!("expected implicit id"),
        }
    }

    #[test]
    fn hyperlink_reuse() {
        let mut s = screen(5, 5, Some(0));
        assert_eq!(0, s.cursor.hyperlink_id);
        let page_id = s.pages.first().unwrap();

        s.start_hyperlink(b"http://example.com", None).unwrap();
        assert_ne!(0, s.cursor.hyperlink_id);
        let id = s.cursor.hyperlink_id;

        s.start_hyperlink(b"http://example.com", None).unwrap();
        assert_eq!(id, s.cursor.hyperlink_id);
        {
            let page = s.pages.page(page_id);
            assert_eq!(1, page.hyperlink_set.count());
        }

        s.end_hyperlink();
        assert_eq!(0, s.cursor.hyperlink_id);
        let page = s.pages.page(page_id);
        assert_eq!(0, page.hyperlink_set.count());
    }

    #[test]
    fn hyperlink_cursor_state_on_resize() {
        let mut s = screen(5, 10, Some(0));
        s.start_hyperlink(b"http://example.com", None).unwrap();
        assert_ne!(0, s.cursor.hyperlink_id);
        let first = s.pages.first().unwrap();
        {
            let page = s.pages.page(first);
            assert_eq!(1, page.hyperlink_set.count());
        }

        // Upstream resizes with reflow; column growth reallocates a page.
        s.resize(Resize {
            cols: 10,
            rows: 10,
            reflow: true,
            pull_scrollback: true,
        })
        .unwrap();
        assert_ne!(0, s.cursor.hyperlink_id);
        {
            let page_id = s.cursor_pin().node;
            let page = s.pages.page(page_id);
            assert_eq!(1, page.hyperlink_set.count());
        }

        s.end_hyperlink();
        assert_eq!(0, s.cursor.hyperlink_id);
        let page_id = s.cursor_pin().node;
        let page = s.pages.page(page_id);
        assert_eq!(0, page.hyperlink_set.count());
    }

    #[test]
    fn increase_capacity_cursor_style_ref_count_preserved() {
        let mut s = screen(5, 5, Some(0));
        s.set_attribute(sgr::Attribute::Bold).unwrap();
        s.test_write_string("1ABCD").unwrap();

        assert_eq!(s.pages.first(), s.pages.last());
        assert_eq!(Some(s.cursor_pin().node), s.pages.first());

        let old_style = s.cursor.style;
        let page_id = s.pages.last().unwrap();
        {
            let page = s.pages.page(page_id);
            let mem = page.memory;
            assert_eq!(6, unsafe { page.styles.ref_count(mem, s.cursor.style_id) });
        }

        let cursor_node = s.cursor_pin().node;
        let new_node = s
            .increase_capacity(cursor_node, Some(IncreaseCapacity::GraphemeBytes))
            .unwrap();
        assert_eq!(new_node, s.cursor_pin().node);
        assert_eq!(old_style, s.cursor.style);
        assert_ne!(style::DEFAULT_ID, s.cursor.style_id);

        let page = s.pages.page(new_node);
        let mem = page.memory;
        assert_eq!(6, unsafe { page.styles.ref_count(mem, s.cursor.style_id) });
    }

    #[test]
    fn increase_capacity_cursor_hyperlink_ref_count_preserved() {
        let mut s = screen(5, 5, Some(0));
        s.start_hyperlink(b"https://example.com/", None).unwrap();
        s.test_write_string("1ABCD").unwrap();

        assert_eq!(s.pages.first(), s.pages.last());
        let page_id = s.pages.last().unwrap();
        {
            let page = s.pages.page(page_id);
            assert_eq!(1, page.hyperlink_set.count());
        }
        assert_ne!(0, s.cursor.hyperlink_id);
        assert!(s.cursor.hyperlink.is_some());

        let cursor_node = s.cursor_pin().node;
        s.increase_capacity(cursor_node, Some(IncreaseCapacity::GraphemeBytes))
            .unwrap();

        assert!(s.cursor.hyperlink.is_some());
        assert_ne!(0, s.cursor.hyperlink_id);
        assert_eq!(
            b"https://example.com/",
            s.cursor.hyperlink.as_ref().unwrap().uri.as_slice()
        );
        let page_id = s.cursor_pin().node;
        let page = s.pages.page(page_id);
        assert_eq!(1, page.hyperlink_set.count());
    }

    #[test]
    fn increase_capacity_cursor_with_both_preserved() {
        let mut s = screen(5, 5, Some(0));
        s.set_attribute(sgr::Attribute::Bold).unwrap();
        s.start_hyperlink(b"https://example.com/", None).unwrap();
        s.test_write_string("1ABCD").unwrap();

        let old_style = s.cursor.style;
        let page_id = s.pages.last().unwrap();
        {
            let page = s.pages.page(page_id);
            let mem = page.memory;
            assert_eq!(6, unsafe { page.styles.ref_count(mem, s.cursor.style_id) });
            assert_eq!(1, page.hyperlink_set.count());
        }

        let cursor_node = s.cursor_pin().node;
        s.increase_capacity(cursor_node, Some(IncreaseCapacity::GraphemeBytes))
            .unwrap();

        assert_eq!(old_style, s.cursor.style);
        assert_ne!(style::DEFAULT_ID, s.cursor.style_id);
        assert_ne!(0, s.cursor.hyperlink_id);
        assert_eq!(
            b"https://example.com/",
            s.cursor.hyperlink.as_ref().unwrap().uri.as_slice()
        );

        let page_id = s.cursor_pin().node;
        let page = s.pages.page(page_id);
        let mem = page.memory;
        assert_eq!(6, unsafe { page.styles.ref_count(mem, s.cursor.style_id) });
        assert_eq!(1, page.hyperlink_set.count());
    }
}

#[cfg(test)]
mod tests_prompt_click {
    use super::*;
    use crate::terminal::osc::semantic_prompt::{Click, PromptKind};
    use crate::terminal::size::CellCountInt;

    fn screen(cols: CellCountInt, rows: CellCountInt) -> Screen {
        Screen::init(Options {
            cols,
            rows,
            max_scrollback_bytes: Some(0),
            max_scrollback_lines: None,
        })
        .unwrap()
    }

    fn prompt(s: &mut Screen) {
        s.cursor_set_semantic_content(SemanticContentUpdate::Prompt(PromptKind::Initial));
    }

    fn input(s: &mut Screen) {
        s.cursor_set_semantic_content(SemanticContentUpdate::Input(SemanticClear::Explicit));
    }

    fn output(s: &mut Screen) {
        s.cursor_set_semantic_content(SemanticContentUpdate::Output);
    }

    fn click_line(cols: CellCountInt, rows: CellCountInt) -> Screen {
        let mut s = screen(cols, rows);
        s.semantic_prompt.click = SemanticClick::Cl(Click::Line);
        s
    }

    #[test]
    fn line_right_basic() {
        let mut s = click_line(20, 5);
        prompt(&mut s);
        s.test_write_string("> ").unwrap();
        input(&mut s);
        s.test_write_string("hello").unwrap();
        s.cursor_absolute(2, 0);

        let click_pin = s
            .pages
            .pin(Point::Active(Coordinate { x: 4, y: 0 }))
            .unwrap();
        let result = s.prompt_click_move(click_pin);
        assert_eq!(2, result.right);
        assert_eq!(0, result.left);
    }

    #[test]
    fn line_right_cursor_not_on_input() {
        let mut s = click_line(20, 5);
        prompt(&mut s);
        s.test_write_string("> ").unwrap();
        input(&mut s);
        s.test_write_string("hello").unwrap();
        output(&mut s);
        s.cursor_absolute(0, 0);

        let click_pin = s
            .pages
            .pin(Point::Active(Coordinate { x: 4, y: 0 }))
            .unwrap();
        assert_eq!(PromptClickMove::ZERO, s.prompt_click_move(click_pin));
    }

    #[test]
    fn line_right_click_same_position() {
        let mut s = click_line(20, 5);
        prompt(&mut s);
        s.test_write_string("> ").unwrap();
        input(&mut s);
        s.test_write_string("hello").unwrap();
        s.cursor_absolute(4, 0);

        let click_pin = s
            .pages
            .pin(Point::Active(Coordinate { x: 4, y: 0 }))
            .unwrap();
        assert_eq!(PromptClickMove::ZERO, s.prompt_click_move(click_pin));
    }

    #[test]
    fn line_right_skips_non_input_cells() {
        let mut s = click_line(20, 5);
        prompt(&mut s);
        s.test_write_string("> ").unwrap();
        input(&mut s);
        s.test_write_string("h").unwrap();
        output(&mut s);
        s.test_write_string("X").unwrap();
        input(&mut s);
        s.test_write_string("llo").unwrap();
        s.cursor_absolute(2, 0);

        let click_pin = s
            .pages
            .pin(Point::Active(Coordinate { x: 5, y: 0 }))
            .unwrap();
        let result = s.prompt_click_move(click_pin);
        assert_eq!(2, result.right);
        assert_eq!(0, result.left);
    }

    #[test]
    fn line_right_soft_wrapped() {
        let mut s = click_line(10, 5);
        prompt(&mut s);
        s.test_write_string("> ").unwrap();
        input(&mut s);
        s.test_write_string("abcdefgh").unwrap();
        s.test_write_string("ij").unwrap();
        assert_eq!("> abcdefgh\nij", s.dump_string_alloc(Tag::Viewport));

        s.cursor_absolute(2, 0);
        let click_pin = s
            .pages
            .pin(Point::Active(Coordinate { x: 1, y: 1 }))
            .unwrap();
        let result = s.prompt_click_move(click_pin);
        assert_eq!(9, result.right);
        assert_eq!(0, result.left);
    }

    #[test]
    fn disabled_when_click_is_none() {
        let mut s = screen(20, 5);
        assert_eq!(SemanticClick::None, s.semantic_prompt.click);
        prompt(&mut s);
        s.test_write_string("> ").unwrap();
        input(&mut s);
        s.test_write_string("hello").unwrap();
        s.cursor_absolute(2, 0);

        let click_pin = s
            .pages
            .pin(Point::Active(Coordinate { x: 4, y: 0 }))
            .unwrap();
        assert_eq!(PromptClickMove::ZERO, s.prompt_click_move(click_pin));
    }

    #[test]
    fn line_right_stops_at_hard_wrap() {
        let mut s = click_line(20, 5);
        prompt(&mut s);
        s.test_write_string("> ").unwrap();
        input(&mut s);
        s.test_write_string("hello").unwrap();
        s.test_write_string("\n").unwrap();
        s.test_write_string("world").unwrap();
        s.cursor_absolute(2, 0);

        let click_pin = s
            .pages
            .pin(Point::Active(Coordinate { x: 0, y: 1 }))
            .unwrap();
        let result = s.prompt_click_move(click_pin);
        assert_eq!(5, result.right);
        assert_eq!(0, result.left);
    }

    #[test]
    fn line_right_stops_at_non_continuation_row() {
        let mut s = click_line(20, 5);
        prompt(&mut s);
        s.test_write_string("> ").unwrap();
        input(&mut s);
        s.test_write_string("hello\n").unwrap();
        s.cursor_set_semantic_content(SemanticContentUpdate::Prompt(PromptKind::Continuation));
        input(&mut s);
        s.test_write_string("world\n").unwrap();
        prompt(&mut s);
        s.test_write_string("> ").unwrap();
        input(&mut s);
        s.test_write_string("again").unwrap();
        assert_eq!(
            "> hello\nworld\n> again",
            s.dump_string_alloc(Tag::Viewport)
        );

        s.cursor_absolute(0, 1);
        let click_pin = s
            .pages
            .pin(Point::Active(Coordinate { x: 2, y: 2 }))
            .unwrap();
        let result = s.prompt_click_move(click_pin);
        assert_eq!(5, result.right);
        assert_eq!(0, result.left);
    }

    #[test]
    fn line_left_basic() {
        let mut s = click_line(20, 5);
        prompt(&mut s);
        s.test_write_string("> ").unwrap();
        input(&mut s);
        s.test_write_string("hello").unwrap();
        s.cursor_absolute(6, 0);

        let click_pin = s
            .pages
            .pin(Point::Active(Coordinate { x: 2, y: 0 }))
            .unwrap();
        let result = s.prompt_click_move(click_pin);
        assert_eq!(4, result.left);
        assert_eq!(0, result.right);
    }

    #[test]
    fn line_left_skips_non_input_cells() {
        let mut s = click_line(20, 5);
        prompt(&mut s);
        s.test_write_string("> ").unwrap();
        input(&mut s);
        s.test_write_string("h").unwrap();
        output(&mut s);
        s.test_write_string("X").unwrap();
        input(&mut s);
        s.test_write_string("llo").unwrap();
        s.cursor_absolute(6, 0);

        let click_pin = s
            .pages
            .pin(Point::Active(Coordinate { x: 2, y: 0 }))
            .unwrap();
        let result = s.prompt_click_move(click_pin);
        assert_eq!(3, result.left);
        assert_eq!(0, result.right);
    }

    #[test]
    fn line_left_soft_wrapped() {
        let mut s = click_line(10, 5);
        prompt(&mut s);
        s.test_write_string("> ").unwrap();
        input(&mut s);
        s.test_write_string("abcdefgh").unwrap();
        s.test_write_string("ij").unwrap();
        s.cursor_absolute(1, 1);

        let click_pin = s
            .pages
            .pin(Point::Active(Coordinate { x: 2, y: 0 }))
            .unwrap();
        let result = s.prompt_click_move(click_pin);
        assert_eq!(9, result.left);
        assert_eq!(0, result.right);
    }

    #[test]
    fn line_left_stops_at_hard_wrap() {
        let mut s = click_line(20, 5);
        prompt(&mut s);
        s.test_write_string("> ").unwrap();
        input(&mut s);
        s.test_write_string("hello").unwrap();
        s.test_write_string("\n").unwrap();
        s.test_write_string("world").unwrap();
        s.cursor_absolute(4, 1);

        let click_pin = s
            .pages
            .pin(Point::Active(Coordinate { x: 2, y: 0 }))
            .unwrap();
        let result = s.prompt_click_move(click_pin);
        assert_eq!(4, result.left);
        assert_eq!(0, result.right);
    }

    #[test]
    fn click_right_of_input_same_line() {
        let mut s = click_line(20, 5);
        prompt(&mut s);
        s.test_write_string("> ").unwrap();
        input(&mut s);
        s.test_write_string("hello").unwrap();
        s.cursor_absolute(2, 0);

        let click_pin = s
            .pages
            .pin(Point::Active(Coordinate { x: 15, y: 0 }))
            .unwrap();
        let result = s.prompt_click_move(click_pin);
        assert_eq!(5, result.right);
        assert_eq!(0, result.left);
    }

    #[test]
    fn click_right_of_input_cursor_at_end() {
        let mut s = click_line(20, 5);
        prompt(&mut s);
        s.test_write_string("> ").unwrap();
        input(&mut s);
        s.test_write_string("hello").unwrap();

        let click_pin = s
            .pages
            .pin(Point::Active(Coordinate { x: 15, y: 0 }))
            .unwrap();
        let result = s.prompt_click_move(click_pin);
        assert_eq!(0, result.right);
        assert_eq!(0, result.left);
    }

    #[test]
    fn click_right_of_input_lower_line() {
        let mut s = click_line(20, 5);
        prompt(&mut s);
        s.test_write_string("> ").unwrap();
        input(&mut s);
        s.test_write_string("hello").unwrap();
        s.cursor_absolute(2, 0);

        let click_pin = s
            .pages
            .pin(Point::Active(Coordinate { x: 5, y: 1 }))
            .unwrap();
        let result = s.prompt_click_move(click_pin);
        assert_eq!(5, result.right);
        assert_eq!(0, result.left);
    }

    #[test]
    fn click_right_of_input_lower_line_cursor_at_end() {
        let mut s = click_line(20, 5);
        prompt(&mut s);
        s.test_write_string("> ").unwrap();
        input(&mut s);
        s.test_write_string("hello").unwrap();

        let click_pin = s
            .pages
            .pin(Point::Active(Coordinate { x: 5, y: 1 }))
            .unwrap();
        let result = s.prompt_click_move(click_pin);
        assert_eq!(0, result.right);
        assert_eq!(0, result.left);
    }

    #[test]
    fn click_right_of_input_cursor_on_last_char() {
        let mut s = click_line(20, 5);
        prompt(&mut s);
        s.test_write_string("> ").unwrap();
        input(&mut s);
        s.test_write_string("hello").unwrap();
        s.cursor_absolute(6, 0);

        let click_pin = s
            .pages
            .pin(Point::Active(Coordinate { x: 15, y: 0 }))
            .unwrap();
        let result = s.prompt_click_move(click_pin);
        assert_eq!(1, result.right);
        assert_eq!(0, result.left);
    }
}

#[cfg(test)]
mod tests_clone_capacity {
    use super::*;
    use crate::terminal::color::RGB;
    use crate::terminal::sgr;
    use crate::terminal::size::CellCountInt;

    fn screen(cols: CellCountInt, rows: CellCountInt, scrollback: Option<usize>) -> Screen {
        Screen::init(Options {
            cols,
            rows,
            max_scrollback_bytes: scrollback,
            max_scrollback_lines: None,
        })
        .unwrap()
    }

    #[test]
    fn clone_basic() {
        let mut s = screen(10, 3, Some(0));
        s.test_write_string("1ABCD\n2EFGH\n3IJKL").unwrap();

        {
            let mut s2 = s
                .clone_region(
                    Point::Active(Coordinate { x: 0, y: 1 }),
                    Some(Point::Active(Coordinate { x: 0, y: 1 })),
                )
                .unwrap();
            assert_eq!("2EFGH", s2.dump_string_alloc(Tag::Active));
            s2.deinit();
        }

        let mut s2 = s
            .clone_region(
                Point::Active(Coordinate { x: 0, y: 1 }),
                Some(Point::Active(Coordinate { x: 0, y: 2 })),
            )
            .unwrap();
        assert_eq!("2EFGH\n3IJKL", s2.dump_string_alloc(Tag::Active));
        s2.deinit();
    }

    #[test]
    fn clone_empty_viewport() {
        let mut s = screen(10, 3, Some(0));
        let mut s2 = s
            .clone_region(
                Point::Viewport(Coordinate { x: 0, y: 0 }),
                Some(Point::Viewport(Coordinate { x: 0, y: 0 })),
            )
            .unwrap();
        assert_eq!("", s2.dump_string_alloc(Tag::Viewport));
        s2.deinit();
    }

    #[test]
    fn clone_one_line_viewport() {
        let mut s = screen(10, 3, Some(0));
        s.test_write_string("1ABC").unwrap();
        let mut s2 = s
            .clone_region(
                Point::Viewport(Coordinate { x: 0, y: 0 }),
                Some(Point::Viewport(Coordinate { x: 0, y: 0 })),
            )
            .unwrap();
        assert_eq!("1ABC", s2.dump_string_alloc(Tag::Viewport));
        s2.deinit();
    }

    #[test]
    fn clone_empty_active() {
        let mut s = screen(10, 3, Some(0));
        let mut s2 = s
            .clone_region(
                Point::Active(Coordinate { x: 0, y: 0 }),
                Some(Point::Active(Coordinate { x: 0, y: 0 })),
            )
            .unwrap();
        assert_eq!("", s2.dump_string_alloc(Tag::Active));
        s2.deinit();
    }

    #[test]
    fn clone_one_line_active_with_extra_space() {
        let mut s = screen(10, 3, Some(0));
        s.test_write_string("1ABC").unwrap();
        let mut s2 = s
            .clone_region(Point::Active(Coordinate { x: 0, y: 0 }), None)
            .unwrap();
        assert_eq!("1ABC", s2.dump_string_alloc(Tag::Active));
        s2.deinit();
    }

    #[test]
    fn clear_cells_empty_range() {
        let mut s = screen(80, 24, Some(0));
        let pin = s.cursor_pin();
        let rac = s.pages.pin_row_and_cell(pin);
        let page = s.pages.page(pin.node);
        let len = unsafe { page.get_cells(rac.row).len() };
        // SAFETY: the row belongs to the cursor page and the range is empty.
        unsafe { page.clear_cells(rac.row, 0, 0, Cell::default()) };
        assert_eq!(80, len);
    }

    fn unique_style(n: u32) -> style::Style {
        let mut st = style::Style::DEFAULT;
        st.set_bg_color(style::Color::rgb(RGB {
            r: (n & 0xFF) as u8,
            g: ((n >> 8) & 0xFF) as u8,
            b: ((n >> 16) & 0xFF) as u8,
        }));
        st
    }

    #[test]
    fn set_attribute_increases_capacity_when_style_map_full() {
        let mut s = screen(10, 5, Some(10));
        s.test_write_string("line1\nline2\nline3\nline4\nline5")
            .unwrap();

        let page_id = s.cursor_pin().node;
        let original_styles_capacity = s.pages.node_capacity(page_id).styles;
        {
            let page = s.pages.page(page_id);
            let mem = page.memory;
            let mut n: u32 = 1;
            while n < u32::MAX {
                // SAFETY: the style set belongs to this page.
                if unsafe { page.styles.add(mem, unique_style(n)) }.is_err() {
                    break;
                }
                n += 1;
            }
        }

        s.set_attribute(sgr::Attribute::Bold).unwrap();
        assert!(s.cursor.style.bold());
        assert_ne!(style::DEFAULT_ID, s.cursor.style_id);

        let current_page = s.cursor_pin().node;
        let capacity_increased =
            s.pages.node_capacity(current_page).styles > original_styles_capacity;
        let page_changed = current_page != page_id;
        assert!(capacity_increased || page_changed);
    }

    #[test]
    #[ignore = "deferred: page split at max style capacity needs PageList hardening"]
    fn set_attribute_splits_page_on_out_of_space_at_max_styles() {
        let mut s = screen(10, 10, Some(0));
        s.test_write_string("line1\nline2\nline3\nline4\nline5")
            .unwrap();
        let original_node = s.cursor_pin().node;

        let max_styles = u16::MAX;
        while s.pages.node_capacity(s.cursor_pin().node).styles < max_styles {
            let node = s.cursor_pin().node;
            if s.increase_capacity(node, Some(pagelist::IncreaseCapacity::Styles))
                .is_err()
            {
                break;
            }
        }

        let page_id = s.cursor_pin().node;
        assert_eq!(max_styles, s.pages.node_capacity(page_id).styles);
        {
            let page = s.pages.page(page_id);
            let mem = page.memory;
            let mut n: u32 = 1;
            while n < u32::MAX {
                // SAFETY: the style set belongs to this page.
                if unsafe { page.styles.add(mem, unique_style(n)) }.is_err() {
                    break;
                }
                n += 1;
            }
        }

        let node_before_set = s.cursor_pin().node;
        s.set_attribute(sgr::Attribute::Bold).unwrap();
        assert!(s.cursor.style.bold());
        assert_ne!(style::DEFAULT_ID, s.cursor.style_id);

        let node = s.pages.node(node_before_set);
        let split = s.cursor_pin().node != node_before_set
            || node.next().is_some()
            || node.prev().is_some()
            || s.cursor_pin().node != original_node;
        assert!(split, "page was expected to split");
    }
}

#[cfg(test)]
mod tests_scroll_above_cross {
    use super::*;
    use crate::terminal::color::RGB;
    use crate::terminal::page::ContentTag;
    use crate::terminal::sgr;
    use crate::terminal::size::CellCountInt;

    fn screen(cols: CellCountInt, rows: CellCountInt, scrollback: Option<usize>) -> Screen {
        Screen::init(Options {
            cols,
            rows,
            max_scrollback_bytes: scrollback,
            max_scrollback_lines: None,
        })
        .unwrap()
    }

    fn fill_to_new_page(s: &mut Screen, keep: usize) {
        let first = s.pages.first().unwrap();
        let rows = usize::from(s.pages.node_capacity(first).rows);
        s.pages.pause_integrity_checks(true);
        for _ in 0..rows.saturating_sub(keep) {
            s.test_write_string("\n").unwrap();
        }
        s.pages.pause_integrity_checks(false);
    }

    fn assert_bg_cell(s: &mut Screen, y: CellCountInt, rgb: RGB) {
        let cell = s
            .pages
            .get_cell(Point::Active(Coordinate { x: 0, y: y.into() }))
            .unwrap();
        assert_eq!(ContentTag::BgColorRgb, unsafe {
            (*cell.cell).content_tag()
        });
        assert_eq!(
            page::CellRgb {
                r: rgb.r,
                g: rgb.g,
                b: rgb.b
            },
            unsafe { (*cell.cell).content_rgb() }
        );
    }

    #[test]
    fn scroll_above_cursor_on_previous_page() {
        let mut s = screen(10, 5, Some(10));
        fill_to_new_page(&mut s, 3);
        s.set_attribute(sgr::Attribute::DirectColorBg(RGB { r: 155, g: 0, b: 0 }))
            .unwrap();
        s.test_write_string("1A\n2B\n3C\n4D\n5E").unwrap();
        s.cursor_absolute(0, 1);
        s.pages.clear_dirty();

        let first = s.pages.first().unwrap();
        let second = s.pages.next_node(first).unwrap();
        assert_eq!(first, s.cursor_pin().node);
        let first_serial = s.pages.node(first).serial;
        let second_serial = s.pages.node(second).serial;

        s.cursor_scroll_above().unwrap();
        assert!(!s.pages.node_is_valid(first, first_serial));
        assert!(!s.pages.node_is_valid(second, second_serial));

        assert_eq!("2B\n\n3C\n4D\n5E", s.dump_string_alloc(Tag::Viewport));
        assert_bg_cell(&mut s, 1, RGB { r: 155, g: 0, b: 0 });
        for y in 0..5 {
            assert!(s.pages.is_dirty(Point::Active(Coordinate { x: 0, y })));
        }
    }

    #[test]
    fn scroll_above_cursor_on_previous_page_last_row() {
        let mut s = screen(10, 5, Some(10));
        fill_to_new_page(&mut s, 2);
        s.set_attribute(sgr::Attribute::DirectColorBg(RGB { r: 155, g: 0, b: 0 }))
            .unwrap();
        s.test_write_string("1A\n2B\n3C\n4D\n5E").unwrap();
        s.cursor_absolute(0, 1);
        s.pages.clear_dirty();

        let first = s.pages.first().unwrap();
        assert_eq!(first, s.cursor_pin().node);
        assert!(s.pages.next_node(first).is_some());

        s.cursor_scroll_above().unwrap();
        assert_eq!("2B\n\n3C\n4D\n5E", s.dump_string_alloc(Tag::Viewport));
        assert_bg_cell(&mut s, 1, RGB { r: 155, g: 0, b: 0 });
        for y in 0..5 {
            assert!(s.pages.is_dirty(Point::Active(Coordinate { x: 0, y })));
        }

        s.set_attribute(sgr::Attribute::ResetBg).unwrap();
    }

    #[test]
    fn scroll_above_creates_new_page() {
        let mut s = screen(10, 3, Some(10));
        fill_to_new_page(&mut s, 3);
        s.set_attribute(sgr::Attribute::DirectColorBg(RGB { r: 155, g: 0, b: 0 }))
            .unwrap();
        s.test_write_string("1ABCD\n2EFGH\n3IJKL").unwrap();
        s.cursor_absolute(0, 1);
        s.pages.clear_dirty();

        let node = s.pages.first().unwrap();
        assert_eq!(node, s.cursor_pin().node);
        let serial = s.pages.node(node).serial;
        s.cursor_scroll_above().unwrap();
        assert!(!s.pages.node_is_valid(node, serial));

        assert_eq!("2EFGH\n\n3IJKL", s.dump_string_alloc(Tag::Viewport));
        assert_bg_cell(&mut s, 1, RGB { r: 155, g: 0, b: 0 });
        assert!(s.pages.is_dirty(Point::Active(Coordinate { x: 0, y: 0 })));
        assert!(s.pages.is_dirty(Point::Active(Coordinate { x: 0, y: 1 })));
        assert!(s.pages.is_dirty(Point::Active(Coordinate { x: 0, y: 2 })));
    }

    #[test]
    fn scroll_above_cursor_on_non_final_row() {
        let mut s = screen(10, 4, Some(10));
        fill_to_new_page(&mut s, 3);
        s.set_attribute(sgr::Attribute::DirectColorBg(RGB { r: 155, g: 0, b: 0 }))
            .unwrap();
        s.test_write_string("1AB\n2BC\n3DE\n4FG").unwrap();
        s.cursor_absolute(0, 1);
        s.pages.clear_dirty();
        assert_eq!(s.pages.first().unwrap(), s.cursor_pin().node);

        s.cursor_scroll_above().unwrap();
        assert_eq!("2BC\n\n3DE\n4FG", s.dump_string_alloc(Tag::Viewport));
        assert_bg_cell(&mut s, 1, RGB { r: 155, g: 0, b: 0 });
        assert!(s.pages.is_dirty(Point::Active(Coordinate { x: 0, y: 0 })));
        assert!(s.pages.is_dirty(Point::Active(Coordinate { x: 0, y: 1 })));
        assert!(s.pages.is_dirty(Point::Active(Coordinate { x: 0, y: 2 })));
    }

    #[test]
    fn cursor_down_to_page_with_insufficient_capacity() {
        let mut s = screen(10, 3, Some(1));
        let start_page = s.pages.last().unwrap();
        let rem = s.pages.node_capacity(start_page).rows;
        s.pages.pause_integrity_checks(true);
        for _ in 0..rem {
            s.cursor_down_or_scroll().unwrap();
        }
        s.pages.pause_integrity_checks(false);

        let new_page = s.cursor_pin().node;
        assert_ne!(start_page, new_page);

        // Fill the new page's style map.
        {
            let page = s.pages.page(new_page);
            let mem = page.memory;
            let mut n: u32 = 1;
            while n < u32::MAX {
                let mut st = style::Style::DEFAULT;
                st.set_bg_color(style::Color::rgb(RGB {
                    r: (n & 0xFF) as u8,
                    g: ((n >> 8) & 0xFF) as u8,
                    b: ((n >> 16) & 0xFF) as u8,
                }));
                // SAFETY: the set belongs to this page.
                if unsafe { page.styles.add(mem, st) }.is_err() {
                    break;
                }
                n += 1;
            }
        }

        s.cursor_absolute(0, 0);
        s.set_attribute(sgr::Attribute::Bold).unwrap();
        assert!(s.cursor.style.bold());
        assert_ne!(style::DEFAULT_ID, s.cursor.style_id);

        let mut found = false;
        for row in 0..s.pages.rows - 1 {
            s.cursor_absolute(0, row);
            let cur_node = s.cursor_pin().node;
            if let Some(next) = s.pages.pin_down(s.cursor_pin(), 1)
                && next.node != cur_node
            {
                assert_eq!(new_page, next.node);
                s.cursor_down(1);
                assert_eq!(row + 1, s.cursor.y);
                assert!(s.cursor.style.bold());
                found = true;
                break;
            }
        }
        assert!(found, "page boundary not found");
    }
}

#[cfg(test)]
mod tests_clone_region {
    use super::*;
    use crate::terminal::osc::semantic_prompt::{Click, PromptKind};
    use crate::terminal::size::CellCountInt;

    fn screen(cols: CellCountInt, rows: CellCountInt, scrollback: Option<usize>) -> Screen {
        Screen::init(Options {
            cols,
            rows,
            max_scrollback_bytes: scrollback,
            max_scrollback_lines: None,
        })
        .unwrap()
    }

    #[test]
    fn clone_full_screen() {
        let mut s = screen(10, 3, Some(10));
        s.test_write_string("1ABCD\n2EFGH").unwrap();
        assert_eq!("1ABCD\n2EFGH", s.dump_string_alloc(Tag::Active));
        assert_eq!(5, s.cursor.x);
        assert_eq!(1, s.cursor.y);

        let mut s2 = s
            .clone_region(Point::Active(Coordinate::default()), None)
            .unwrap();
        assert_eq!("1ABCD\n2EFGH", s2.dump_string_alloc(Tag::Active));
        assert_eq!(5, s2.cursor.x);
        assert_eq!(1, s2.cursor.y);

        s.test_write_string("\n34567").unwrap();
        assert_eq!("1ABCD\n2EFGH\n34567", s.dump_string_alloc(Tag::Active));
        assert_eq!("1ABCD\n2EFGH", s2.dump_string_alloc(Tag::Active));
        assert_eq!(5, s2.cursor.x);
        assert_eq!(1, s2.cursor.y);
        s2.deinit();
    }

    #[test]
    fn clone_copies_semantic_prompt_state() {
        let mut s = screen(10, 3, Some(0));
        s.cursor_set_semantic_content(SemanticContentUpdate::Prompt(PromptKind::Initial));
        s.semantic_prompt.click = SemanticClick::Cl(Click::Line);

        let s2 = s
            .clone_region(Point::Active(Coordinate::default()), None)
            .unwrap();
        assert!(s2.semantic_prompt.seen);
        assert_eq!(s.semantic_prompt.click, s2.semantic_prompt.click);
        s2.deinit();
    }

    #[test]
    fn clone_partial() {
        let mut s = screen(10, 3, Some(10));
        s.test_write_string("1ABCD\n2EFGH").unwrap();
        assert_eq!(5, s.cursor.x);
        assert_eq!(1, s.cursor.y);

        let mut s2 = s
            .clone_region(Point::Active(Coordinate { x: 0, y: 1 }), None)
            .unwrap();
        assert_eq!("2EFGH", s2.dump_string_alloc(Tag::Active));
        assert_eq!(5, s2.cursor.x);
        assert_eq!(0, s2.cursor.y);
        s2.deinit();
    }

    #[test]
    fn clone_partial_cursor_out_of_bounds() {
        let mut s = screen(10, 3, Some(10));
        s.test_write_string("1ABCD\n2EFGH").unwrap();
        assert_eq!(5, s.cursor.x);
        assert_eq!(1, s.cursor.y);

        let mut s2 = s
            .clone_region(
                Point::Active(Coordinate { x: 0, y: 0 }),
                Some(Point::Active(Coordinate { x: 0, y: 0 })),
            )
            .unwrap();
        assert_eq!("1ABCD", s2.dump_string_alloc(Tag::Active));
        assert_eq!(0, s2.cursor.x);
        assert_eq!(0, s2.cursor.y);
        s2.deinit();
    }
}

#[cfg(test)]
mod tests_resize_cols_scrollback {
    use super::*;
    use crate::terminal::osc::semantic_prompt::PromptKind;
    use crate::terminal::page::SemanticPrompt;
    use crate::terminal::size::CellCountInt;

    fn screen(cols: CellCountInt, rows: CellCountInt, scrollback: Option<usize>) -> Screen {
        Screen::init(Options {
            cols,
            rows,
            max_scrollback_bytes: scrollback,
            max_scrollback_lines: None,
        })
        .unwrap()
    }

    #[test]
    fn resize_no_reflow_more_cols_scrolled_up() {
        let mut s = screen(5, 3, Some(5));
        let text = "1\n2\n3\n4\n5\n6\n7\n8";
        s.test_write_string(text).unwrap();
        assert_eq!(1, s.cursor.x);
        assert_eq!(2, s.cursor.y);

        s.scroll(ScreenScroll::DeltaRow(-4));
        assert_eq!("2\n3\n4", s.dump_string_alloc(Tag::Viewport));

        s.resize(Resize::new(8, 3)).unwrap();
        assert_eq!(text, s.dump_string_alloc(Tag::Screen));
        assert_eq!(1, s.cursor.x);
        assert_eq!(2, s.cursor.y);
    }

    #[test]
    fn resize_no_reflow_less_cols_scrolled_up() {
        let mut s = screen(5, 3, Some(5));
        let text = "1\n2\n3\n4\n5\n6\n7\n8";
        s.test_write_string(text).unwrap();
        assert_eq!(1, s.cursor.x);
        assert_eq!(2, s.cursor.y);

        s.scroll(ScreenScroll::DeltaRow(-4));
        assert_eq!("2\n3\n4", s.dump_string_alloc(Tag::Viewport));

        s.resize(Resize::new(4, 3)).unwrap();
        assert_eq!(text, s.dump_string_alloc(Tag::Screen));
        assert_eq!("6\n7\n8", s.dump_string_alloc(Tag::Active));
        assert_eq!(1, s.cursor.x);
        assert_eq!(2, s.cursor.y);
    }

    #[test]
    fn resize_more_cols_no_reflow_preserves_semantic_prompt() {
        let mut s = screen(5, 3, Some(0));
        s.cursor_set_semantic_content(SemanticContentUpdate::Output);
        s.test_write_string("1ABCD\n").unwrap();
        s.cursor_set_semantic_content(SemanticContentUpdate::Prompt(PromptKind::Initial));
        s.test_write_string("2EFGH").unwrap();
        s.cursor_set_semantic_content(SemanticContentUpdate::Output);
        s.test_write_string("\n3IJKL").unwrap();

        s.resize(Resize::new(10, 3)).unwrap();

        assert_eq!("1ABCD\n2EFGH\n3IJKL", s.dump_string_alloc(Tag::Viewport));
        assert_eq!("1ABCD\n2EFGH\n3IJKL", s.dump_string_alloc(Tag::Screen));

        let cell = s
            .pages
            .get_cell(Point::Active(Coordinate { x: 0, y: 0 }))
            .unwrap();
        assert_eq!(SemanticPrompt::None, unsafe {
            (*cell.row).semantic_prompt()
        });
        let cell = s
            .pages
            .get_cell(Point::Active(Coordinate { x: 0, y: 1 }))
            .unwrap();
        assert_eq!(SemanticPrompt::Prompt, unsafe {
            (*cell.row).semantic_prompt()
        });
        let cell = s
            .pages
            .get_cell(Point::Active(Coordinate { x: 0, y: 2 }))
            .unwrap();
        assert_eq!(SemanticPrompt::None, unsafe {
            (*cell.row).semantic_prompt()
        });
    }
}

#[cfg(test)]
mod tests_metadata {
    use super::*;
    use crate::terminal::page::SemanticPrompt;
    use crate::terminal::sgr;
    use crate::terminal::size::CellCountInt;

    fn screen(cols: CellCountInt, rows: CellCountInt, scrollback: Option<usize>) -> Screen {
        Screen::init(Options {
            cols,
            rows,
            max_scrollback_bytes: scrollback,
            max_scrollback_lines: None,
        })
        .unwrap()
    }

    fn mark_wrapped_prompt(s: &mut Screen, y: u32) {
        let cell = s
            .pages
            .get_cell(Point::Active(Coordinate { x: 0, y }))
            .unwrap();
        unsafe {
            (*cell.row).set_wrap(true);
            (*cell.row).set_wrap_continuation(true);
            (*cell.row).set_semantic_prompt(SemanticPrompt::Prompt);
        }
    }

    fn assert_default_metadata(s: &mut Screen, y: u32) {
        let cell = s
            .pages
            .get_cell(Point::Active(Coordinate { x: 0, y }))
            .unwrap();
        unsafe {
            assert!(!(*cell.row).wrap());
            assert!(!(*cell.row).wrap_continuation());
            assert_eq!(SemanticPrompt::None, (*cell.row).semantic_prompt());
        }
    }

    fn fill_to_new_page(s: &mut Screen, keep: usize) {
        let first = s.pages.first().unwrap();
        let rows = usize::from(s.pages.node_capacity(first).rows);
        s.pages.pause_integrity_checks(true);
        for _ in 0..rows.saturating_sub(keep) {
            s.test_write_string("\n").unwrap();
        }
        s.pages.pause_integrity_checks(false);
    }

    #[test]
    fn cursor_scroll_region_up_recycled_row_has_default_metadata() {
        let mut s = screen(5, 5, Some(0));
        s.test_write_string("1ABCD\n2EFGH\n3IJKL\n4MNOP\n5QRST")
            .unwrap();
        mark_wrapped_prompt(&mut s, 0);

        s.cursor_absolute(1, 2);
        s.cursor_scroll_region_up(2).unwrap();
        assert_default_metadata(&mut s, 2);
        assert_eq!(
            "2EFGH\n3IJKL\n\n4MNOP\n5QRST",
            s.dump_string_alloc(Tag::Screen)
        );
    }

    #[test]
    fn cursor_scroll_region_up_cross_page_recycled_row_has_default_metadata() {
        let mut s = screen(10, 5, Some(10));
        fill_to_new_page(&mut s, 3);
        s.test_write_string("1A\n2B\n3C\n4D\n5E").unwrap();
        mark_wrapped_prompt(&mut s, 3);

        s.cursor_absolute(0, 3);
        s.cursor_scroll_region_up(2).unwrap();
        assert_default_metadata(&mut s, 3);
        assert_eq!("1A\n3C\n4D\n\n5E", s.dump_string_alloc(Tag::Viewport));
    }

    #[test]
    fn cursor_scroll_above_cross_page_recycled_row_has_default_metadata() {
        let mut s = screen(10, 5, Some(10));
        fill_to_new_page(&mut s, 3);
        s.test_write_string("1A\n2B\n3C\n4D\n5E").unwrap();
        s.cursor_absolute(0, 1);
        assert_eq!(s.pages.first().unwrap(), s.cursor_pin().node);
        assert!(s.pages.next_node(s.cursor_pin().node).is_some());
        mark_wrapped_prompt(&mut s, 2);

        s.cursor_scroll_above().unwrap();
        assert_default_metadata(&mut s, 1);
        assert_eq!("2B\n\n3C\n4D\n5E", s.dump_string_alloc(Tag::Viewport));
    }

    #[test]
    fn cursor_down_scroll_no_scrollback_recycled_row_has_default_metadata() {
        let mut s = screen(5, 3, Some(0));
        s.test_write_string("1ABCD\n2EFGH\n3IJKL").unwrap();
        mark_wrapped_prompt(&mut s, 0);
        s.cursor_absolute(0, 2);
        s.cursor_down_scroll().unwrap();
        assert_default_metadata(&mut s, 2);
    }

    #[test]
    fn cursor_down_scroll_single_row_no_scrollback_resets_metadata() {
        let mut s = screen(5, 1, Some(0));
        s.test_write_string("1ABCD").unwrap();
        mark_wrapped_prompt(&mut s, 0);
        s.cursor_down_scroll().unwrap();
        assert_default_metadata(&mut s, 0);
    }

    #[test]
    fn scroll_clear_cursor_page_pruned_keeps_per_page_style_id() {
        let mut s = Screen::init(Options {
            cols: 10,
            rows: 3,
            max_scrollback_bytes: None,
            max_scrollback_lines: Some(0),
        })
        .unwrap();

        let page_rows = usize::from(s.pages.node_capacity(s.pages.first().unwrap()).rows);
        for _ in 0..page_rows + 1 {
            s.test_write_string("x\n").unwrap();
        }
        s.test_write_string("x").unwrap();
        assert_ne!(s.pages.first(), s.pages.last());

        s.cursor_absolute(0, 0);
        let first_node = s.pages.first().unwrap();
        assert_eq!(first_node, s.cursor_pin().node);
        s.set_attribute(sgr::Attribute::Bold).unwrap();
        assert_ne!(style::DEFAULT_ID, s.cursor.style_id);

        s.scroll_clear().unwrap();
        assert_ne!(first_node, s.cursor_pin().node);

        let page_id = s.cursor_pin().node;
        assert_ne!(style::DEFAULT_ID, s.cursor.style_id);
        {
            let page = s.pages.page(page_id);
            let mem = page.memory;
            assert!(unsafe { page.styles.ref_count(mem, s.cursor.style_id) } > 0);
        }
        assert!(!s.cursor_pin().garbage);

        s.test_write_string("y").unwrap();
        let cell = s
            .pages
            .get_cell(Point::Active(Coordinate { x: 0, y: 0 }))
            .unwrap();
        assert!(cell.style(&mut s.pages).bold());
    }

    #[test]
    fn scroll_clear_cursor_page_pruned_keeps_per_page_hyperlink_id() {
        let mut s = Screen::init(Options {
            cols: 10,
            rows: 3,
            max_scrollback_bytes: None,
            max_scrollback_lines: Some(0),
        })
        .unwrap();

        let page_rows = usize::from(s.pages.node_capacity(s.pages.first().unwrap()).rows);
        for _ in 0..page_rows + 1 {
            s.test_write_string("x\n").unwrap();
        }
        s.test_write_string("x").unwrap();
        assert_ne!(s.pages.first(), s.pages.last());

        s.cursor_absolute(0, 0);
        let first_node = s.pages.first().unwrap();
        assert_eq!(first_node, s.cursor_pin().node);
        s.start_hyperlink(b"http://example.com", None).unwrap();
        assert_ne!(0, s.cursor.hyperlink_id);

        s.scroll_clear().unwrap();
        assert_ne!(first_node, s.cursor_pin().node);

        let page_id = s.cursor_pin().node;
        assert_ne!(0, s.cursor.hyperlink_id);
        {
            let page = s.pages.page(page_id);
            let mem = page.memory;
            assert!(unsafe { page.hyperlink_set.ref_count(mem, s.cursor.hyperlink_id) } > 0);
        }
        assert!(!s.cursor_pin().garbage);

        s.test_write_string("y").unwrap();
        let cell = s
            .pages
            .get_cell(Point::Active(Coordinate { x: 0, y: 0 }))
            .unwrap();
        assert!(unsafe { (*cell.cell).is_hyperlink() });
    }
}

#[cfg(test)]
mod tests_hyperlink_dense_scroll {
    use super::*;
    use crate::terminal::size::CellCountInt;

    fn screen(cols: CellCountInt, rows: CellCountInt, scrollback: Option<usize>) -> Screen {
        Screen::init(Options {
            cols,
            rows,
            max_scrollback_bytes: scrollback,
            max_scrollback_lines: None,
        })
        .unwrap()
    }

    fn verify_hyperlinks(s: &mut Screen) {
        for node in s.pages.live_nodes() {
            let rows = s.pages.node_rows(node);
            let page = s.pages.page(node);
            page.verify_integrity().unwrap();
            for y in 0..rows {
                let row = page.get_row(y);
                if !unsafe { (*row).hyperlink() } {
                    continue;
                }
                for cell in unsafe { page.get_cells(row) } {
                    if !cell.is_hyperlink() {
                        continue;
                    }
                    assert!(unsafe { page.lookup_hyperlink(cell) }.is_some());
                }
            }
        }
    }

    #[test]
    fn hyperlink_dense_row_to_fresh_page() {
        let mut s = screen(10, 5, Some(10000));

        let first_page_rows = usize::from(s.pages.node_capacity(s.pages.first().unwrap()).rows);
        s.pages.pause_integrity_checks(true);
        for _ in 0..first_page_rows - 1 {
            s.test_write_string("\n").unwrap();
        }
        s.pages.pause_integrity_checks(false);
        assert_eq!(s.pages.first(), s.pages.last());
        assert_eq!(
            s.pages.node_capacity(s.pages.first().unwrap()).rows,
            s.pages.node_rows(s.pages.first().unwrap()) as CellCountInt
        );
        assert_eq!(s.pages.rows - 1, s.cursor.y);

        for i in 0..s.pages.cols {
            let uri = format!("http://example.com/{i}");
            s.start_hyperlink(uri.as_bytes(), None).unwrap();
            s.test_write_string("A").unwrap();
            s.end_hyperlink();
        }
        {
            let cols = s.pages.cols;
            let node = s.cursor_pin().node;
            let page = s.pages.page(node);
            assert_eq!(usize::from(cols), page.hyperlink_set.count());
        }

        s.cursor_absolute(0, 1);
        s.cursor_scroll_above().unwrap();
        assert_ne!(s.pages.first(), s.pages.last());

        verify_hyperlinks(&mut s);
        {
            let cols = s.pages.cols;
            let last = s.pages.last().unwrap();
            let page = s.pages.page(last);
            assert_eq!(usize::from(cols), page.hyperlink_set.count());
        }

        for x in 0..s.pages.cols {
            let cell = s
                .pages
                .get_cell(Point::Active(Coordinate { x, y: 4 }))
                .unwrap();
            assert!(unsafe { (*cell.cell).is_hyperlink() });
            let page = s.pages.page(cell.node);
            let id = unsafe { page.lookup_hyperlink(cell.cell) }.unwrap();
            let link = unsafe { page.hyperlink_set.get(page.memory, id) };
            let uri = unsafe { link.uri.slice(page.memory) };
            assert_eq!(format!("http://example.com/{x}").as_bytes(), uri);
        }
    }

    #[test]
    fn hyperlink_dense_row_to_existing_page() {
        let mut s = screen(10, 5, Some(10000));

        let first_page_rows = usize::from(s.pages.node_capacity(s.pages.first().unwrap()).rows);
        s.pages.pause_integrity_checks(true);
        for _ in 0..first_page_rows - 1 {
            s.test_write_string("\n").unwrap();
        }
        s.pages.pause_integrity_checks(false);
        assert_eq!(s.pages.rows - 1, s.cursor.y);

        for i in 0..s.pages.cols {
            let uri = format!("http://example.com/{i}");
            s.start_hyperlink(uri.as_bytes(), None).unwrap();
            s.test_write_string("A").unwrap();
            s.end_hyperlink();
        }

        s.test_write_string("\n\n").unwrap();
        assert_ne!(s.pages.first(), s.pages.last());
        assert_eq!(Some(s.cursor_pin().node), s.pages.last());

        s.cursor_absolute(0, 0);
        assert_eq!(Some(s.cursor_pin().node), s.pages.first());
        s.cursor_scroll_above().unwrap();

        verify_hyperlinks(&mut s);
        let cols = s.pages.cols;
        let last = s.pages.last().unwrap();
        let page = s.pages.page(last);
        assert_eq!(usize::from(cols), page.hyperlink_set.count());
    }
}

#[cfg(test)]
mod tests_resize_rows_more {
    use super::*;
    use crate::terminal::pagelist::IncreaseCapacity;
    use crate::terminal::sgr;
    use crate::terminal::size::CellCountInt;

    fn screen(cols: CellCountInt, rows: CellCountInt, scrollback: Option<usize>) -> Screen {
        Screen::init(Options {
            cols,
            rows,
            max_scrollback_bytes: scrollback,
            max_scrollback_lines: None,
        })
        .unwrap()
    }

    #[test]
    fn resize_less_rows_no_scrollback() {
        let mut s = screen(5, 3, Some(0));
        s.test_write_string("1ABCD\n2EFGH\n3IJKL").unwrap();
        s.cursor_absolute(0, 0);
        s.cursor.pending_wrap = false;
        let cursor = s.cursor.clone();
        s.resize(Resize {
            cols: 5,
            rows: 1,
            reflow: true,
            pull_scrollback: true,
        })
        .unwrap();
        assert_eq!(cursor.x, s.cursor.x);
        assert_eq!(cursor.y, s.cursor.y);
        assert_eq!("3IJKL", s.dump_string_alloc(Tag::Viewport));
        assert_eq!("3IJKL", s.dump_string_alloc(Tag::Screen));
    }

    #[test]
    fn resize_less_rows_moving_cursor() {
        let mut s = screen(5, 3, Some(0));
        s.test_write_string("1ABCD\n2EFGH\n3IJKL").unwrap();
        s.cursor_absolute(1, 2);
        s.cursor.pending_wrap = false;

        s.resize(Resize {
            cols: 5,
            rows: 1,
            reflow: true,
            pull_scrollback: true,
        })
        .unwrap();
        assert_eq!("3IJKL", s.dump_string_alloc(Tag::Viewport));
        assert_eq!("3IJKL", s.dump_string_alloc(Tag::Screen));
        assert_eq!(1, s.cursor.x);
        assert_eq!(0, s.cursor.y);
    }

    #[test]
    fn resize_less_rows_with_empty_scrollback() {
        let mut s = screen(5, 3, Some(10));
        let text = "1ABCD\n2EFGH\n3IJKL";
        s.test_write_string(text).unwrap();
        s.resize(Resize {
            cols: 5,
            rows: 1,
            reflow: true,
            pull_scrollback: true,
        })
        .unwrap();
        assert_eq!(text, s.dump_string_alloc(Tag::Screen));
        assert_eq!("3IJKL", s.dump_string_alloc(Tag::Viewport));
    }

    #[test]
    fn resize_less_rows_with_populated_scrollback() {
        let mut s = screen(5, 3, Some(5));
        let text = "1ABCD\n2EFGH\n3IJKL\n4ABCD\n5EFGH";
        s.test_write_string(text).unwrap();
        assert_eq!("3IJKL\n4ABCD\n5EFGH", s.dump_string_alloc(Tag::Viewport));

        s.resize(Resize {
            cols: 5,
            rows: 1,
            reflow: true,
            pull_scrollback: true,
        })
        .unwrap();
        assert_eq!(text, s.dump_string_alloc(Tag::Screen));
        assert_eq!("5EFGH", s.dump_string_alloc(Tag::Viewport));
    }

    #[test]
    fn resize_less_rows_with_full_scrollback() {
        let mut s = screen(5, 3, Some(3));
        let text = "00000\n1ABCD\n2EFGH\n3IJKL\n4ABCD\n5EFGH";
        s.test_write_string(text).unwrap();
        assert_eq!("3IJKL\n4ABCD\n5EFGH", s.dump_string_alloc(Tag::Viewport));
        assert_eq!(4, s.cursor.x);
        assert_eq!(2, s.cursor.y);

        s.resize(Resize {
            cols: 5,
            rows: 2,
            reflow: true,
            pull_scrollback: true,
        })
        .unwrap();
        assert_eq!(4, s.cursor.x);
        assert_eq!(1, s.cursor.y);
        assert_eq!(text, s.dump_string_alloc(Tag::Screen));
        assert_eq!("4ABCD\n5EFGH", s.dump_string_alloc(Tag::Viewport));
    }

    #[test]
    fn increase_capacity_non_cursor_page_returns_early() {
        let mut s = screen(80, 24, Some(10000));
        s.set_attribute(sgr::Attribute::Bold).unwrap();
        s.start_hyperlink(b"https://example.com/", None).unwrap();
        s.test_write_string("Hello").unwrap();

        let old_style = s.cursor.style;
        let old_style_id = s.cursor.style_id;
        let old_hyperlink_id = s.cursor.hyperlink_id;
        let old_hyperlink_uri = s.cursor.hyperlink.as_ref().unwrap().uri.clone();

        assert_eq!(s.pages.first(), s.pages.last());
        let first = s.pages.first().unwrap();
        assert_eq!(first, s.cursor_pin().node);

        let first_rows = s.pages.node_rows(first);
        let first_cap_rows = usize::from(s.pages.node_capacity(first).rows);
        s.pages.pause_integrity_checks(true);
        for _ in first_rows..first_cap_rows {
            s.pages.grow().unwrap();
        }
        s.pages.pause_integrity_checks(false);
        s.pages.grow().unwrap();

        assert_ne!(s.pages.first(), s.pages.last());
        let second = s.pages.last().unwrap();
        assert_eq!(first, s.cursor_pin().node);
        assert_ne!(second, s.cursor_pin().node);

        let second_styles_cap = s.pages.node_capacity(second).styles;
        let cursor_styles_cap = s.pages.node_capacity(first).styles;
        let new_second = s
            .increase_capacity(second, Some(IncreaseCapacity::Styles))
            .unwrap();
        assert_eq!(
            second_styles_cap * 2,
            s.pages.node_capacity(new_second).styles
        );
        assert_eq!(cursor_styles_cap, s.pages.node_capacity(first).styles);

        assert_eq!(old_style, s.cursor.style);
        assert_eq!(old_style_id, s.cursor.style_id);
        assert_eq!(old_hyperlink_id, s.cursor.hyperlink_id);
        assert_eq!(old_hyperlink_uri, s.cursor.hyperlink.as_ref().unwrap().uri);
    }
}

#[cfg(test)]
mod tests_regrow {
    use super::*;
    use crate::terminal::sgr;

    #[test]
    fn write_regrows_compacted_page_capacity() {
        let mut s = Screen::init(Options {
            cols: 80,
            rows: 24,
            max_scrollback_bytes: Some(0),
            max_scrollback_lines: None,
        })
        .unwrap();

        {
            let cursor_node = s.cursor_pin().node;
            let node = s.pages.compact(cursor_node).unwrap().unwrap();
            let cap = s.pages.node_capacity(node);
            assert_eq!(0, cap.styles);
            assert_eq!(0, cap.grapheme_bytes);
            assert_eq!(0, cap.string_bytes);
            assert_eq!(0, cap.hyperlink_bytes);
            s.cursor_reload();
        }

        s.set_attribute(sgr::Attribute::Bold).unwrap();
        s.test_write_string("A").unwrap();

        s.test_write_string("a").unwrap();
        let left = s.cursor_cell_left(1);
        // SAFETY: the cell is in the cursor row.
        unsafe { s.append_grapheme(left, 0x0301) }.unwrap();

        s.start_hyperlink(b"https://example.com/", None).unwrap();
        s.test_write_string("B").unwrap();
        s.end_hyperlink();

        let node = s.cursor_pin().node;
        let page = s.pages.page(node);
        assert!(page.styles.count() >= 1);
        assert!(page.hyperlink_set.count() >= 1);
        assert!(page.grapheme_count() >= 1);
    }
}

#[cfg(test)]
mod tests_resize_refs {
    use super::*;
    use crate::terminal::sgr;

    #[test]
    fn resize_cursor_references_when_node_survives() {
        let mut s = Screen::init(Options {
            cols: 5,
            rows: 3,
            max_scrollback_bytes: Some(1000),
            max_scrollback_lines: None,
        })
        .unwrap();

        s.set_attribute(sgr::Attribute::Bold).unwrap();
        s.start_hyperlink(b"https://example.com/", Some(b"resize"))
            .unwrap();
        s.test_write_string("abc").unwrap();

        let original_node = s.cursor_pin().node;
        let original_serial = s.pages.node(original_node).serial;
        {
            let page = s.pages.page(original_node);
            let mem = page.memory;
            assert_eq!(4, unsafe { page.styles.ref_count(mem, s.cursor.style_id) });
            assert_eq!(4, unsafe {
                page.hyperlink_set.ref_count(mem, s.cursor.hyperlink_id)
            });
        }

        s.resize(Resize {
            cols: 5,
            rows: 4,
            reflow: true,
            pull_scrollback: true,
        })
        .unwrap();

        assert_eq!(original_node, s.cursor_pin().node);
        assert_eq!(original_serial, s.pages.node(s.cursor_pin().node).serial);
        let page = s.pages.page(s.cursor_pin().node);
        let mem = page.memory;
        assert_eq!(4, unsafe { page.styles.ref_count(mem, s.cursor.style_id) });
        assert_eq!(4, unsafe {
            page.hyperlink_set.ref_count(mem, s.cursor.hyperlink_id)
        });
    }
}

impl Screen {
    // ---------------------------------------------------------------------
    // Selection
    // ---------------------------------------------------------------------

    /// Set or clear the active selection.
    ///
    /// Untracked selections are converted to tracked selections owned by the
    /// page list. Any previous selection is released, except for tracked pins
    /// that are reused by the replacement.
    pub fn select(&mut self, selection: Option<Selection>) {
        let Some(selection) = selection else {
            self.clear_selection();
            return;
        };

        let tracked = if selection.tracked() {
            selection
        } else {
            selection.track(&mut self.pages)
        };
        let new_bounds = match tracked.bounds {
            Bounds::Tracked { start, end } => (start, end),
            Bounds::Untracked { .. } => unreachable!("tracked selection is untracked"),
        };

        if let Some(old) = self.selection {
            match old.bounds {
                Bounds::Untracked { .. } => old.deinit(&mut self.pages),
                Bounds::Tracked { start, end } => {
                    if start != new_bounds.0 && start != new_bounds.1 {
                        self.pages.untrack_pin(start);
                    }
                    if end != new_bounds.0 && end != new_bounds.1 {
                        self.pages.untrack_pin(end);
                    }
                }
            }
        }

        self.selection = Some(tracked);
        self.dirty.selection = true;
    }

    /// Clear the active selection without failing.
    pub fn clear_selection(&mut self) {
        if let Some(selection) = self.selection {
            selection.deinit(&mut self.pages);
            self.dirty.selection = true;
        }
        self.selection = None;
    }

    /// Select all written text on the screen, trimming surrounding whitespace.
    pub fn select_all(&mut self) -> Option<Selection> {
        let whitespace = [0u32, u32::from(b' '), u32::from(b'\t')];

        let start = {
            let mut it = self.pages.cell_iterator(
                Direction::RightDown,
                Point::Screen(Coordinate::default()),
                None,
            );
            loop {
                let pin = it.next(&self.pages)?;
                let cell = unsafe { *self.pages.pin_row_and_cell(pin).cell };
                if !cell.has_text() {
                    continue;
                }
                if whitespace.contains(&cell.codepoint()) {
                    continue;
                }
                break pin;
            }
        };

        let end = {
            let mut it = self.pages.cell_iterator(
                Direction::LeftUp,
                Point::Screen(Coordinate::default()),
                None,
            );
            loop {
                let pin = it.next(&self.pages)?;
                let cell = unsafe { *self.pages.pin_row_and_cell(pin).cell };
                if !cell.has_text() {
                    continue;
                }
                if whitespace.contains(&cell.codepoint()) {
                    continue;
                }
                break pin;
            }
        };

        Some(Selection::init(start, end, false))
    }

    /// Select the word under `pin`.
    ///
    /// `boundary_codepoints` are the codepoints that separate words. A word
    /// can span soft-wrapped rows.
    pub fn select_word(&mut self, pin: Pin, boundary_codepoints: &[u32]) -> Option<Selection> {
        let start_codepoint = self.select_word_codepoint(pin)?;
        let expect_boundary = boundary_codepoints.contains(&start_codepoint);

        let end = {
            let mut it = self
                .pages
                .pin_cell_iterator(pin, Direction::RightDown, None);
            let mut prev = it.next(&self.pages)?;
            loop {
                let Some(p) = it.next(&self.pages) else {
                    break prev;
                };

                let row = unsafe { *self.pages.pin_row_and_cell(prev).row };
                if prev.x == self.pages.node_cols(prev.node) as u16 - 1 && !row.wrap() {
                    break prev;
                }

                let Some(codepoint) = self.select_word_codepoint(p) else {
                    break prev;
                };
                if boundary_codepoints.contains(&codepoint) != expect_boundary {
                    break prev;
                }
                prev = p;
            }
        };

        let start = {
            let mut it = self.pages.pin_cell_iterator(pin, Direction::LeftUp, None);
            let mut prev = it.next(&self.pages)?;
            loop {
                let Some(p) = it.next(&self.pages) else {
                    break prev;
                };

                let row = unsafe { *self.pages.pin_row_and_cell(p).row };
                if p.x == self.pages.node_cols(p.node) as u16 - 1 && !row.wrap() {
                    break prev;
                }

                let Some(codepoint) = self.select_word_codepoint(p) else {
                    break prev;
                };
                if boundary_codepoints.contains(&codepoint) != expect_boundary {
                    break prev;
                }
                prev = p;
            }
        };

        Some(Selection::init(start, end, false))
    }

    /// Select the nearest word between `start` and `end`, inclusive.
    pub fn select_word_between(
        &mut self,
        start: Pin,
        end: Pin,
        boundary_codepoints: &[u32],
    ) -> Option<Selection> {
        let dir = if self.pages.pin_before(start, end) {
            Direction::RightDown
        } else {
            Direction::LeftUp
        };
        let mut it = self.pages.pin_cell_iterator(start, dir, Some(end));
        while let Some(pin) = it.next(&self.pages) {
            match dir {
                Direction::RightDown => {
                    if self.pages.pin_before(end, pin) {
                        return None;
                    }
                }
                Direction::LeftUp => {
                    if self.pages.pin_before(pin, end) {
                        return None;
                    }
                }
            }
            if let Some(sel) = self.select_word(pin, boundary_codepoints) {
                return Some(sel);
            }
        }
        None
    }

    /// Select the command output under `pin`, using semantic prompt marks.
    pub fn select_output(&mut self, pin: Pin) -> Option<Selection> {
        let cell = unsafe { *self.pages.pin_row_and_cell(pin).cell };
        if cell.semantic_content() != page::SemanticContent::Output {
            return None;
        }

        let prompt_pin = {
            let mut it = self.pages.pin_prompt_iterator(pin, Direction::LeftUp, None);
            if let Some(p) = it.next(&self.pages) {
                p
            } else {
                let mut it = self
                    .pages
                    .pin_prompt_iterator(pin, Direction::RightDown, None);
                let next = it.next(&self.pages)?;

                let start = self.pages.get_top_left(Tag::Screen);
                let mut end = self.pages.pin_up(next, 1)?;
                end.x = self.pages.node_cols(end.node) as u16 - 1;

                let mut it = self
                    .pages
                    .pin_cell_iterator(end, Direction::LeftUp, Some(start));
                while let Some(p) = it.next(&self.pages) {
                    end = p;
                    let cell = unsafe { *self.pages.pin_row_and_cell(p).cell };
                    if cell.has_text() {
                        break;
                    }
                }

                return Some(Selection::init(start, end, false));
            }
        };

        let mut hl = self
            .pages
            .highlight_semantic_content(prompt_pin, page::SemanticContent::Output)?;

        let mut it = self
            .pages
            .pin_cell_iterator(hl.end, Direction::LeftUp, Some(hl.start));
        while let Some(p) = it.next(&self.pages) {
            hl.end = p;
            let cell = unsafe { *self.pages.pin_row_and_cell(p).cell };
            if cell.has_text() {
                break;
            }
        }

        Some(Selection::init(hl.start, hl.end, false))
    }

    fn select_word_codepoint(&mut self, pin: Pin) -> Option<u32> {
        let cell = unsafe { *self.pages.pin_row_and_cell(pin).cell };
        let cell = match cell.wide() {
            Wide::Narrow | Wide::Wide => cell,
            Wide::SpacerTail => {
                let pin = self.pages.pin_left_clamp(pin, 1);
                unsafe { *self.pages.pin_row_and_cell(pin).cell }
            }
            Wide::SpacerHead => {
                let next = self.pages.pin_down(pin, 1)?;
                let cells = self.pages.pin_cells(next, CellSubset::All);
                if cells[0].wide() != Wide::Wide {
                    return None;
                }
                cells[0]
            }
        };

        if cell.has_text() {
            Some(cell.codepoint())
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests_selection {
    use super::*;

    fn screen(cols: CellCountInt, rows: CellCountInt, scrollback: usize) -> Screen {
        Screen::init(Options {
            cols,
            rows,
            max_scrollback_bytes: Some(scrollback),
            max_scrollback_lines: None,
        })
        .unwrap()
    }

    #[test]
    fn scrolling_moves_selection() {
        let mut s = screen(5, 3, 1);
        s.test_write_string("1ABCD\n2EFGH\n3IJKL").unwrap();

        s.select(Some(Selection::init(
            s.pages.pin(Point::Active(Coordinate::new(0, 1))).unwrap(),
            s.pages
                .pin(Point::Active(Coordinate::new(s.pages.cols - 1, 1)))
                .unwrap(),
            false,
        )));

        s.cursor_down_scroll().unwrap();

        {
            let sel = s.selection.unwrap();
            assert_eq!(
                Point::Active(Coordinate::new(0, 0)),
                s.pages
                    .point_from_pin(Tag::Active, sel.start(&s.pages))
                    .unwrap()
            );
            assert_eq!(
                Point::Active(Coordinate::new(s.pages.cols - 1, 0)),
                s.pages
                    .point_from_pin(Tag::Active, sel.end(&s.pages))
                    .unwrap()
            );
        }
        assert_eq!("2EFGH\n3IJKL", s.dump_string_alloc(Tag::Viewport));

        s.scroll(ScreenScroll::Active);
        {
            let sel = s.selection.unwrap();
            assert_eq!(
                Point::Active(Coordinate::new(0, 0)),
                s.pages
                    .point_from_pin(Tag::Active, sel.start(&s.pages))
                    .unwrap()
            );
        }
        assert_eq!("2EFGH\n3IJKL", s.dump_string_alloc(Tag::Viewport));

        s.cursor_down_scroll().unwrap();
        assert_eq!("3IJKL", s.dump_string_alloc(Tag::Viewport));
        let sel = s.selection.unwrap();
        assert!(
            s.pages
                .point_from_pin(Tag::Active, sel.start(&s.pages))
                .is_none()
        );
        assert!(
            s.pages
                .point_from_pin(Tag::Active, sel.end(&s.pages))
                .is_none()
        );
    }
}

/// Options for selecting a logical line.
pub struct SelectLine<'a> {
    /// A pin on the line to select.
    pub pin: Pin,
    /// Codepoints trimmed from the ends. `None` keeps the untrimmed range.
    pub whitespace: Option<&'a [u32]>,
    /// Whether semantic prompt state changes are selection boundaries.
    pub semantic_prompt_boundary: bool,
}

impl<'a> SelectLine<'a> {
    /// Select the line under `pin` with the default boundary behavior.
    pub fn new(pin: Pin) -> Self {
        Self {
            pin,
            whitespace: Some(&crate::terminal::selection_codepoints::DEFAULT_LINE_WHITESPACE),
            semantic_prompt_boundary: true,
        }
    }
}

impl Screen {
    /// Select the logical line under `opts.pin`, across soft wraps.
    pub fn select_line(&mut self, opts: SelectLine<'_>) -> Option<Selection> {
        let semantic_state = if opts.semantic_prompt_boundary {
            let cell = unsafe { *self.pages.pin_row_and_cell(opts.pin).cell };
            Some(cell.semantic_content())
        } else {
            None
        };

        // Find the first row of the soft-wrapped line.
        let start_pin = 'start: {
            let mut it = self
                .pages
                .pin_row_iterator(opts.pin, Direction::LeftUp, None);
            let mut it_prev = it.next(&self.pages)?;

            if let Some(v) = semantic_state {
                let mismatch = {
                    let cells = self.pages.pin_cells(it_prev, CellSubset::All);
                    let mut result = None;
                    for i in 0..=usize::from(opts.pin.x) {
                        let x_rev = usize::from(opts.pin.x) - i;
                        if cells[x_rev].semantic_content() != v {
                            result = Some(x_rev + 1);
                            break;
                        }
                    }
                    result
                };
                if let Some(x) = mismatch {
                    let mut copy = it_prev;
                    copy.x = x as CellCountInt;
                    break 'start copy;
                }
            }

            while let Some(p) = it.next(&self.pages) {
                let wrap = {
                    let row = unsafe { *self.pages.pin_row_and_cell(p).row };
                    row.wrap()
                };

                if !wrap {
                    let mut copy = it_prev;
                    copy.x = 0;
                    break 'start copy;
                }

                if let Some(v) = semantic_state {
                    let boundary = {
                        let cells = self.pages.pin_cells(p, CellSubset::All);
                        let mut boundary = false;
                        for x in 0..cells.len() {
                            let x_rev = cells.len() - 1 - x;
                            if cells[x_rev].semantic_content() != v {
                                boundary = true;
                                break;
                            }
                            it_prev = p;
                            it_prev.x = x_rev as CellCountInt;
                        }
                        boundary
                    };
                    if boundary {
                        break 'start it_prev;
                    }
                    continue;
                }

                it_prev = p;
            }

            let mut copy = it_prev;
            copy.x = 0;
            break 'start copy;
        };

        // Find the last row of the soft-wrapped line.
        let end_pin = 'end: {
            let mut it = self
                .pages
                .pin_row_iterator(opts.pin, Direction::RightDown, None);
            while let Some(p) = it.next(&self.pages) {
                let wrap = {
                    let row = unsafe { *self.pages.pin_row_and_cell(p).row };
                    row.wrap()
                };

                if let Some(v) = semantic_state {
                    let start_offset = if p.node == opts.pin.node && p.y == opts.pin.y {
                        usize::from(opts.pin.x)
                    } else {
                        0
                    };

                    let first_mismatch = {
                        let cells = self.pages.pin_cells(p, CellSubset::All);
                        start_offset == 0 && cells[0].semantic_content() != v
                    };
                    if first_mismatch {
                        let mut prev = self.pages.pin_up(p, 1)?;
                        prev.x = self.pages.node_cols(prev.node) as CellCountInt - 1;
                        break 'end prev;
                    }

                    let mismatch = {
                        let cells = self.pages.pin_cells(p, CellSubset::All);
                        let mut result = None;
                        for (x, cell) in cells.iter().enumerate().skip(start_offset) {
                            if cell.semantic_content() != v {
                                result = Some(x);
                                break;
                            }
                        }
                        result
                    };
                    if let Some(x) = mismatch {
                        let mut copy = p;
                        copy.x = (x - 1) as CellCountInt;
                        break 'end copy;
                    }
                }

                if !wrap {
                    let mut copy = p;
                    copy.x = self.pages.node_cols(p.node) as CellCountInt - 1;
                    break 'end copy;
                }
            }
            return None;
        };

        // Trim leading whitespace.
        let start = 'trim_start: {
            let Some(whitespace) = opts.whitespace else {
                break 'trim_start start_pin;
            };
            let mut it =
                self.pages
                    .pin_cell_iterator(start_pin, Direction::RightDown, Some(end_pin));
            while let Some(p) = it.next(&self.pages) {
                if self.pages.pin_before(end_pin, p) {
                    return None;
                }
                let cell = unsafe { *self.pages.pin_row_and_cell(p).cell };
                if !cell.has_text() || whitespace.contains(&cell.codepoint()) {
                    continue;
                }
                break 'trim_start p;
            }
            return None;
        };

        // Trim trailing whitespace.
        let end = 'trim_end: {
            let Some(whitespace) = opts.whitespace else {
                break 'trim_end end_pin;
            };
            let mut it = self
                .pages
                .pin_cell_iterator(end_pin, Direction::LeftUp, Some(start_pin));
            while let Some(p) = it.next(&self.pages) {
                let cell = unsafe { *self.pages.pin_row_and_cell(p).cell };
                if !cell.has_text() || whitespace.contains(&cell.codepoint()) {
                    continue;
                }
                break 'trim_end p;
            }
            return None;
        };

        Some(Selection::init(start, end, false))
    }

    /// Iterate over logical lines starting at `start`.
    pub fn line_iterator(&mut self, start: Pin) -> LineIterator<'_> {
        LineIterator {
            screen: self,
            current: Some(start),
        }
    }
}

/// Iterator over logical lines. See [`Screen::line_iterator`].
pub struct LineIterator<'a> {
    screen: &'a mut Screen,
    current: Option<Pin>,
}

impl Iterator for LineIterator<'_> {
    type Item = Selection;

    /// Return the next logical line selection.
    fn next(&mut self) -> Option<Selection> {
        let current = self.current?;
        let result = self.screen.select_line(SelectLine {
            pin: current,
            whitespace: None,
            semantic_prompt_boundary: false,
        })?;
        self.current = self
            .screen
            .pages
            .pin_down(result.end(&self.screen.pages), 1);
        Some(result)
    }
}

#[cfg(test)]
mod tests_selection_api {
    use super::*;

    fn screen(cols: CellCountInt, rows: CellCountInt, scrollback: usize) -> Screen {
        Screen::init(Options {
            cols,
            rows,
            max_scrollback_bytes: Some(scrollback),
            max_scrollback_lines: None,
        })
        .unwrap()
    }

    fn active(s: &Screen, x: CellCountInt, y: u32) -> Pin {
        s.pages.pin(Point::Active(Coordinate::new(x, y))).unwrap()
    }

    #[test]
    fn select_untracked() {
        let mut s = screen(10, 10, 0);
        s.test_write_string("ABC  DEF\n 123\n456").unwrap();

        assert!(s.selection.is_none());
        let tracked = s.pages.count_tracked_pins();
        s.select(Some(Selection::init(
            active(&s, 0, 0),
            active(&s, 3, 0),
            false,
        )));
        assert_eq!(tracked + 2, s.pages.count_tracked_pins());
        s.select(None);
        assert_eq!(tracked, s.pages.count_tracked_pins());
    }

    #[test]
    fn select_replaces_existing_pins() {
        let mut s = screen(10, 10, 0);
        s.test_write_string("ABC  DEF\n 123\n456").unwrap();

        let tracked = s.pages.count_tracked_pins();
        s.select(Some(Selection::init(
            active(&s, 0, 0),
            active(&s, 3, 0),
            false,
        )));
        assert_eq!(tracked + 2, s.pages.count_tracked_pins());

        s.select(Some(Selection::init(
            active(&s, 0, 1),
            active(&s, 2, 1),
            false,
        )));
        assert_eq!(tracked + 2, s.pages.count_tracked_pins());
    }

    #[test]
    fn reselecting_tracked_selection_preserves_its_pins() {
        let mut s = screen(10, 2, 0);
        s.select(Some(Selection::init(
            active(&s, 1, 0),
            active(&s, 3, 0),
            false,
        )));

        let selection = s.selection.unwrap();
        s.select(Some(selection));
        assert_eq!(
            super::super::selection::Order::Forward,
            s.selection.unwrap().order(&s.pages)
        );
    }

    #[test]
    fn select_all_test() {
        let mut s = screen(10, 10, 0);

        s.test_write_string("ABC  DEF\n 123\n456").unwrap();
        let sel = s.select_all().unwrap();
        assert_eq!(
            Point::Screen(Coordinate::new(0, 0)),
            s.pages
                .point_from_pin(Tag::Screen, sel.start(&s.pages))
                .unwrap()
        );
        assert_eq!(
            Point::Screen(Coordinate::new(2, 2)),
            s.pages
                .point_from_pin(Tag::Screen, sel.end(&s.pages))
                .unwrap()
        );

        s.test_write_string("\nFOO\n BAR\n BAZ\n QWERTY\n 12345678")
            .unwrap();
        let sel = s.select_all().unwrap();
        assert_eq!(
            Point::Screen(Coordinate::new(0, 0)),
            s.pages
                .point_from_pin(Tag::Screen, sel.start(&s.pages))
                .unwrap()
        );
        assert_eq!(
            Point::Screen(Coordinate::new(8, 7)),
            s.pages
                .point_from_pin(Tag::Screen, sel.end(&s.pages))
                .unwrap()
        );
    }
}

#[cfg(test)]
mod tests_selection_lines {
    use super::*;

    fn screen(cols: CellCountInt, rows: CellCountInt) -> Screen {
        Screen::init(Options {
            cols,
            rows,
            max_scrollback_bytes: Some(0),
            max_scrollback_lines: None,
        })
        .unwrap()
    }

    fn active(s: &Screen, x: CellCountInt, y: u32) -> Pin {
        s.pages.pin(Point::Active(Coordinate::new(x, y))).unwrap()
    }

    fn bounds(s: &Screen, sel: Selection) -> ((u16, u32), (u16, u32)) {
        let p = |pin| match s.pages.point_from_pin(Tag::Screen, pin).unwrap() {
            Point::Screen(c) => (c.x, c.y),
            _ => panic!("screen point"),
        };
        (p(sel.start(&s.pages)), p(sel.end(&s.pages)))
    }

    #[test]
    fn select_line() {
        let mut s = screen(10, 10);
        s.test_write_string("ABC  DEF\n 123\n456").unwrap();

        for x in [0, 7, 3, 9] {
            let sel = s.select_line(SelectLine::new(active(&s, x, 0))).unwrap();
            assert_eq!(((0, 0), (7, 0)), bounds(&s, sel), "x={x}");
        }
    }

    #[test]
    fn select_line_across_soft_wrap() {
        let mut s = screen(5, 10);
        s.test_write_string(" 12 34012   \n 123").unwrap();

        let sel = s.select_line(SelectLine::new(active(&s, 1, 0))).unwrap();
        assert_eq!(((1, 0), (3, 1)), bounds(&s, sel));
    }

    #[test]
    fn select_line_across_full_soft_wrap() {
        let mut s = screen(5, 5);
        s.test_write_string("1ABCD2EFGH\n3IJKL").unwrap();

        let sel = s.select_line(SelectLine::new(active(&s, 2, 1))).unwrap();
        assert_eq!(((0, 0), (4, 1)), bounds(&s, sel));
    }
}

#[cfg(test)]
mod tests_selection_words {
    use super::*;
    use crate::terminal::selection_codepoints::DEFAULT_WORD_BOUNDARIES;

    fn screen(cols: CellCountInt, rows: CellCountInt) -> Screen {
        Screen::init(Options {
            cols,
            rows,
            max_scrollback_bytes: Some(0),
            max_scrollback_lines: None,
        })
        .unwrap()
    }

    fn active(s: &Screen, x: CellCountInt, y: u32) -> Pin {
        s.pages.pin(Point::Active(Coordinate::new(x, y))).unwrap()
    }

    fn bounds(s: &Screen, sel: Selection) -> ((u16, u32), (u16, u32)) {
        let p = |pin| match s.pages.point_from_pin(Tag::Screen, pin).unwrap() {
            Point::Screen(c) => (c.x, c.y),
            _ => panic!("screen point"),
        };
        (p(sel.start(&s.pages)), p(sel.end(&s.pages)))
    }

    #[test]
    fn select_word() {
        let mut s = screen(10, 10);
        s.test_write_string("ABC  DEF\n 123\n456").unwrap();
        let b = &DEFAULT_WORD_BOUNDARIES;

        let cases = [
            (0, 0, (0, 0), (2, 0)),
            (2, 0, (0, 0), (2, 0)),
            (1, 0, (0, 0), (2, 0)),
            (3, 0, (3, 0), (4, 0)),
            (0, 1, (0, 1), (0, 1)),
            (1, 2, (0, 2), (2, 2)),
        ];
        for (x, y, start, end) in cases {
            let sel = s.select_word(active(&s, x, y), b).unwrap();
            assert_eq!((start, end), bounds(&s, sel), "x={x} y={y}");
        }
    }
}

#[cfg(test)]
mod tests_selection_output {
    use super::*;

    fn screen(cols: CellCountInt, rows: CellCountInt) -> Screen {
        Screen::init(Options {
            cols,
            rows,
            max_scrollback_bytes: Some(0),
            max_scrollback_lines: None,
        })
        .unwrap()
    }

    fn active(s: &Screen, x: CellCountInt, y: u32) -> Pin {
        s.pages.pin(Point::Active(Coordinate::new(x, y))).unwrap()
    }

    fn bounds(s: &Screen, sel: Selection) -> ((u16, u32), (u16, u32)) {
        let p = |pin| match s.pages.point_from_pin(Tag::Active, pin).unwrap() {
            Point::Active(c) => (c.x, c.y),
            _ => panic!("active point"),
        };
        (p(sel.start(&s.pages)), p(sel.end(&s.pages)))
    }

    #[test]
    fn select_output_semantic_regions() {
        let mut s = screen(10, 15);

        s.cursor_set_semantic_content(SemanticContentUpdate::Output);
        s.test_write_string("output1\n").unwrap();
        s.test_write_string("output1\n").unwrap();
        s.cursor_set_semantic_content(SemanticContentUpdate::Prompt(
            semantic_prompt::PromptKind::Initial,
        ));
        s.test_write_string("prompt2\n").unwrap();
        s.cursor_set_semantic_content(SemanticContentUpdate::Input(SemanticClear::Explicit));
        s.test_write_string("input2\n").unwrap();
        s.cursor_set_semantic_content(SemanticContentUpdate::Output);
        s.test_write_string("output2output2output2output2\n")
            .unwrap();
        s.test_write_string("output2\n").unwrap();
        s.cursor_set_semantic_content(SemanticContentUpdate::Prompt(
            semantic_prompt::PromptKind::Initial,
        ));
        s.test_write_string("$ ").unwrap();
        s.cursor_set_semantic_content(SemanticContentUpdate::Input(SemanticClear::Explicit));
        s.test_write_string("input3\n").unwrap();
        s.cursor_set_semantic_content(SemanticContentUpdate::Output);
        s.test_write_string("output3\n").unwrap();
        s.test_write_string("output3\n").unwrap();
        s.test_write_string("output3").unwrap();

        let sel = s
            .select_output(active(&s, 2, 10))
            .expect("third output region");
        assert_eq!(((0, 9), (6, 11)), bounds(&s, sel));

        assert!(s.select_output(active(&s, 1, 8)).is_none());
        assert!(s.select_output(active(&s, 5, 8)).is_none());
    }
}
