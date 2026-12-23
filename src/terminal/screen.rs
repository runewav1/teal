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
//! - [`Selection`], the selection-string helpers, [`StringMap`], and the
//!   plain-text subset of [`formatter::ScreenFormatter`] are ported. Styled
//!   (`vt`/`html`) formatter output, the `StringMap` regex search iterator,
//!   and the C ABI types are not ported.
//! - Kitty graphics image storage, placement, and placeholder rendering are
//!   ported. Command execution is adapted to explicit `Screen`/cell metrics
//!   because `Terminal` is not ported yet.
//! - Unicode width and grapheme tables are ported from `uucode` in
//!   [`super::unicode`], including Ghostty's `WidthComponent` and the
//!   `src/unicode/grapheme.zig` width-effect API used by mode 2027.
//!   [`Screen::print`] keeps the clustering-disabled path (zero-width
//!   codepoints attach to the previous cell); [`Screen::print_with_options`]
//!   adds the mode 2027 clustering branch. The per-mode state itself is
//!   driven by `Terminal`, which is not ported yet.
//! - The fastest scrolling special cases in Ghostty rotate rows in place. The
//!   equivalent row rotations are performed here with safe slice rotations.
//! - `dumpString`/`dumpStringAlloc` are formatter-backed upstream and use the
//!   same plain-text [`formatter::ScreenFormatter`] here with trimming off.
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
use super::formatter;
use super::hyperlink;
use super::kitty;
use super::kitty::graphics_storage::ImageStorage;
use super::osc::semantic_prompt;
use super::page::{self, Cell, Page, Row, RowAndCell, Wide};
use super::pagelist::{
    self, CellSubset, Direction, NodeId, PageList, Pin, PinId, Scroll as PageScroll,
};
use super::point::{Coordinate, Point, Tag};
use super::selection::{Bounds, Order, Selection};
use super::size::{self, CellCountInt};
use super::string_map::StringMap;
use super::style;
use super::unicode;

/// The visual cursor style.
pub use super::cursor::Style as CursorStyle;

/// The default per-screen Kitty image storage limit in bytes.
pub const DEFAULT_KITTY_IMAGE_STORAGE_LIMIT: usize = 320 * 1000 * 1000;

/// The width of a codepoint in terminal cells.
///
/// This delegates to [`super::unicode::width`], which applies Ghostty's
/// terminal `WidthComponent` rules over the generated Unicode tables.
pub fn codepoint_width(c: u32) -> usize {
    super::unicode::width(c)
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
    pub const fn new(page_pin: PinId) -> Self {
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
    pub const fn get(&self, slot: charsets::Slots) -> charsets::Charset {
        match slot {
            charsets::Slots::G0 => self.g0,
            charsets::Slots::G1 => self.g1,
            charsets::Slots::G2 => self.g2,
            charsets::Slots::G3 => self.g3,
        }
    }

    /// Set the charset for a slot.
    pub const fn set(&mut self, slot: charsets::Slots, set: charsets::Charset) {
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

/// Mode state that affects a single [`Screen::print_with_options`] call.
///
/// These are the per-print terminal modes that upstream `Terminal.print`
/// reads. They live outside `Screen` because the modes are owned by
/// `Terminal`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PrintOptions {
    /// Cluster codepoints into extended grapheme clusters (DEC mode 2027).
    pub grapheme_cluster: bool,

    /// Wrap at the right edge (DECAWM). When false, a pending wrap is
    /// consumed without moving the cursor and a wide character that cannot
    /// fit is not printed, matching xterm.
    pub wraparound: bool,
}

impl Default for PrintOptions {
    fn default() -> Self {
        Self {
            grapheme_cluster: false,
            wraparound: true,
        }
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
    /// Changes when history captured by an attachment is no longer valid.
    pub(crate) history_revision: u64,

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

    /// Kitty graphics protocol state.
    pub kitty_images: ImageStorage,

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

        let mut kitty_images = ImageStorage::default();
        kitty_images.set_limit(&mut pages, DEFAULT_KITTY_IMAGE_STORAGE_LIMIT);

        Ok(Self {
            pages,
            history_revision: 0,
            no_scrollback: opts.max_scrollback_bytes == Some(0),
            cursor: Cursor::new(cursor_pin),
            saved_cursor: None,
            selection: None,
            charset: CharsetState::default(),
            protected_mode: ansi::ProtectedMode::Off,
            kitty_keyboard: kitty::key::FlagStack::default(),
            kitty_images,
            semantic_prompt: SemanticPrompt::DISABLED,
            dirty: Dirty::default(),
        })
    }

    /// Release the screen. Owned Rust values are released on drop.
    pub fn deinit(mut self) {
        self.kitty_images.deinit(&mut self.pages);
    }

    /// Set the total byte limit for Kitty image storage.
    ///
    /// A zero limit disables the protocol and clears all stored images.
    pub fn set_kitty_image_limit(&mut self, limit: usize) {
        self.kitty_images.set_limit(&mut self.pages, limit);
    }

    /// Execute a Kitty graphics command against this screen.
    ///
    /// The caller supplies the current cell metrics and scrolling region,
    /// which would otherwise come from `Terminal`.
    pub fn execute_kitty_graphics(
        &mut self,
        metrics: &super::kitty::graphics_storage::CellMetrics,
        scroll_region: super::kitty::graphics_storage::ScrollRegion,
        cmd: &super::kitty::graphics_command::Command,
    ) -> Option<super::kitty::graphics_command::Response> {
        super::kitty::graphics_exec::execute(self, metrics, scroll_region, cmd)
    }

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
            image_bytes: self.kitty_images.total_bytes,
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
        self.history_revision = self.history_revision.wrapping_add(1);
        self.pages.reset();

        let pin = self.pages.tracked_pin(self.cursor.page_pin);
        debug_assert_eq!(Some(pin.node), self.pages.first());
        debug_assert_eq!(pin.x, 0);
        debug_assert_eq!(pin.y, 0);
        *self.pages.pin_mut(self.cursor.page_pin) = Pin::new(pin.node);

        self.cursor = Cursor::new(self.cursor.page_pin);

        // Reset Kitty graphics storage, carrying the limit and dirty counter
        // over so consumers can observe the reset.
        let image_limits = self.kitty_images.image_limits.clone();
        let total_limit = self.kitty_images.total_limit;
        let dirty = self.kitty_images.dirty;
        self.kitty_images.deinit(&mut self.pages);
        self.kitty_images = ImageStorage {
            dirty,
            image_limits,
            total_limit,
            ..ImageStorage::default()
        };
        self.kitty_images.mark_dirty();

        self.saved_cursor = None;
        self.charset = CharsetState::default();
        self.kitty_keyboard = kitty::key::FlagStack::default();
        self.protected_mode = ansi::ProtectedMode::Off;
        self.semantic_prompt = SemanticPrompt::DISABLED;
        self.clear_selection();
    }

    /// Clone the screen contents between two points.
    ///
    /// The cursor and selection are preserved when possible, and the
    /// semantic prompt state is copied.
    pub fn clone_region(
        &mut self,
        top: Point,
        bot: Option<Point>,
    ) -> Result<Self, pagelist::PageError> {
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

        // Preserve the selection if we have one. The selection is always
        // tracked while owned by a screen.
        let selection = match self.selection {
            None => None,
            Some(sel) => {
                debug_assert!(sel.tracked());
                let (start_id, end_id) = match sel.bounds {
                    Bounds::Tracked { start, end } => (start, end),
                    Bounds::Untracked { .. } => unreachable!("screen selection is tracked"),
                };
                let start_pin = self.pages.tracked_pin(start_id);
                let end_pin = self.pages.tracked_pin(end_id);

                let (tl_id, tl_pin, br_id, br_pin) = match sel.order(&self.pages) {
                    Order::Forward | Order::MirroredForward => {
                        (start_id, start_pin, end_id, end_pin)
                    }
                    Order::Reverse | Order::MirroredReverse => {
                        (end_id, end_pin, start_id, start_pin)
                    }
                };

                let new_start_id = match remap.get(&tl_id) {
                    Some(id) => *id,
                    None => {
                        // No start means it is outside the cloned area. If
                        // neither pin is inside either the whole selection is
                        // outside the clone or the clone is inside the
                        // selection; decide which by comparing rows.
                        if !remap.contains_key(&br_id) {
                            let Some(clone_top) = self.pages.pin(top) else {
                                return Ok(Self::from_clone(
                                    pages,
                                    self.no_scrollback,
                                    cursor_pin,
                                    x,
                                    y,
                                    self.semantic_prompt,
                                    self.dirty,
                                    None,
                                ));
                            };
                            let clone_top_y = self
                                .pages
                                .point_from_pin(Tag::Screen, clone_top)
                                .expect("clone top is in the screen")
                                .coord()
                                .y;
                            let br_y = self
                                .pages
                                .point_from_pin(Tag::Screen, br_pin)
                                .expect("selection end is in the screen")
                                .coord()
                                .y;
                            if br_y < clone_top_y {
                                return Ok(Self::from_clone(
                                    pages,
                                    self.no_scrollback,
                                    cursor_pin,
                                    x,
                                    y,
                                    self.semantic_prompt,
                                    self.dirty,
                                    None,
                                ));
                            }
                            let tl_y = self
                                .pages
                                .point_from_pin(Tag::Screen, tl_pin)
                                .expect("selection start is in the screen")
                                .coord()
                                .y;
                            if tl_y > clone_top_y {
                                return Ok(Self::from_clone(
                                    pages,
                                    self.no_scrollback,
                                    cursor_pin,
                                    x,
                                    y,
                                    self.semantic_prompt,
                                    self.dirty,
                                    None,
                                ));
                            }
                        }

                        // Move the top pin back in bounds to the top row.
                        let node = pages.first().expect("clone has no pages");
                        let cols = pages.node_cols(node);
                        let x = if sel.rectangle {
                            tl_pin.x.min(cols as CellCountInt - 1)
                        } else {
                            0
                        };
                        pages.track_pin(Pin::at(node, x, 0))
                    }
                };

                let new_end_id = match remap.get(&br_id) {
                    Some(id) => *id,
                    None => {
                        // Move the bottom-right pin back in bounds.
                        let node = pages.last().expect("clone has no pages");
                        let cols = pages.node_cols(node);
                        let rows = pages.node_rows(node);
                        let x = if sel.rectangle {
                            br_pin.x.min(cols as CellCountInt - 1)
                        } else {
                            cols as CellCountInt - 1
                        };
                        pages.track_pin(Pin::at(node, x, rows as CellCountInt - 1))
                    }
                };

                Some(Selection {
                    bounds: Bounds::Tracked {
                        start: new_start_id,
                        end: new_end_id,
                    },
                    rectangle: sel.rectangle,
                })
            }
        };

        let mut result = Self {
            pages,
            history_revision: self.history_revision,
            no_scrollback: self.no_scrollback,
            cursor: Cursor::new(cursor_pin),
            saved_cursor: None,
            selection,
            charset: CharsetState::default(),
            protected_mode: ansi::ProtectedMode::Off,
            kitty_keyboard: kitty::key::FlagStack::default(),
            kitty_images: ImageStorage::default(),
            semantic_prompt: self.semantic_prompt,
            dirty: self.dirty,
        };
        result.cursor.x = x;
        result.cursor.y = y;
        let _ = old_pin;
        Ok(result)
    }

    /// Build a cloned screen result.
    #[allow(clippy::too_many_arguments)]
    fn from_clone(
        pages: PageList,
        no_scrollback: bool,
        cursor_pin: PinId,
        x: CellCountInt,
        y: CellCountInt,
        semantic_prompt: SemanticPrompt,
        dirty: Dirty,
        selection: Option<Selection>,
    ) -> Self {
        let mut result = Self {
            pages,
            history_revision: 0,
            no_scrollback,
            cursor: Cursor::new(cursor_pin),
            saved_cursor: None,
            selection,
            charset: CharsetState::default(),
            protected_mode: ansi::ProtectedMode::Off,
            kitty_keyboard: kitty::key::FlagStack::default(),
            kitty_images: ImageStorage::default(),
            semantic_prompt,
            dirty,
        };
        result.cursor.x = x;
        result.cursor.y = y;
        result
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
    pub fn clone_partial_row_grow_capacity(
        &mut self,
        mut node: NodeId,
        dst_y: usize,
        src_node: NodeId,
        src_row: usize,
        x_start: usize,
        x_end: usize,
    ) -> NodeId {
        assert_ne!(src_node, node);

        loop {
            let copy_result = {
                let (src_page, page) = self.pages.pages_mut(src_node, node);
                page.clone_partial_row_from(src_page, dst_y, src_row, x_start, x_end)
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

    /// A read-only pointer to the cell `n` columns to the left of the cursor.
    pub fn cursor_cell_left(&mut self, n: CellCountInt) -> *const Cell {
        let rac = self.cursor_row_and_cell();
        // SAFETY: `rac.cell` points at the cursor cell and the caller
        // guarantees the resulting offset stays in the row.
        unsafe { rac.cell.sub(usize::from(n)) }.cast_const()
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
        let pin = self.cursor_pin();
        self.cursor_reset_wrap_at(pin);
    }

    /// Reset the wrap state at a known cursor pin.
    pub(crate) fn cursor_reset_wrap_at(&mut self, pin: Pin) {
        self.cursor.pending_wrap = false;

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

    /// Replace the current rendition and update its page-local style ID.
    pub(super) fn set_style(
        &mut self,
        style: style::Style,
    ) -> Result<(), pagelist::IncreaseCapacityError> {
        let old = std::mem::replace(&mut self.cursor.style, style);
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

    /// Append a grapheme codepoint `left` columns before the cursor.
    fn append_grapheme_left(
        &mut self,
        left: CellCountInt,
        cp: u32,
    ) -> Result<(), pagelist::IncreaseCapacityError> {
        let pin = self.cursor_pin();
        let x = usize::from(pin.x.checked_sub(left).expect("cell left of row"));
        if self
            .pages
            .page(pin.node)
            .append_grapheme_at(x, usize::from(pin.y), cp)
            .is_ok()
        {
            return Ok(());
        }
        self.increase_capacity(pin.node, Some(pagelist::IncreaseCapacity::GraphemeBytes))?;
        let pin = self.cursor_pin();
        self.pages
            .page(pin.node)
            .append_grapheme_at(x, usize::from(pin.y), cp)
            .map_err(|_| pagelist::IncreaseCapacityError::OutOfMemory)
    }

    /// Set the grapheme codepoints `left` columns before the cursor.
    pub(crate) fn set_graphemes_left(
        &mut self,
        left: CellCountInt,
        cps: &[u32],
    ) -> Result<(), pagelist::IncreaseCapacityError> {
        let pin = self.cursor_pin();
        let x = usize::from(pin.x.checked_sub(left).expect("cell left of row"));
        if self
            .pages
            .page(pin.node)
            .set_graphemes_at(x, usize::from(pin.y), cps)
            .is_ok()
        {
            return Ok(());
        }
        self.increase_capacity(pin.node, Some(pagelist::IncreaseCapacity::GraphemeBytes))?;
        let pin = self.cursor_pin();
        self.pages
            .page(pin.node)
            .set_graphemes_at(x, usize::from(pin.y), cps)
            .map_err(|_| pagelist::IncreaseCapacityError::OutOfMemory)
    }

    /// Set the grapheme tail and sparse text-block metadata on the cursor
    /// cell. Unlike [`Self::set_graphemes_left`] this preserves metadata when
    /// the page has to grow.
    pub(crate) fn set_text_block_graphemes_left(
        &mut self,
        tail: &[u32],
        meta: Option<crate::terminal::text_sizing::BlockCellMeta>,
    ) -> Result<(), pagelist::IncreaseCapacityError> {
        for _ in 0..8 {
            let pin = self.cursor_pin();
            let x = usize::from(pin.x);
            let y = usize::from(pin.y);
            if self
                .pages
                .page(pin.node)
                .set_text_block_graphemes_at(x, y, tail, meta)
                .is_ok()
            {
                return Ok(());
            }
            self.increase_capacity(pin.node, Some(pagelist::IncreaseCapacity::GraphemeBytes))?;
        }
        Err(pagelist::IncreaseCapacityError::OutOfMemory)
    }

    /// Install the inline layout on the cursor cell.
    pub(crate) fn set_text_block_layout(&mut self, block: crate::terminal::text_sizing::TextBlock) {
        let pin = self.cursor_pin();
        let rac = self.pages.pin_row_and_cell(pin);
        // SAFETY: `rac.cell` belongs to the cursor page.
        unsafe { (*rac.cell).set_text_block(block) };
    }

    /// Mark the cursor cell as row `dy` and column `dx` of the drawn piece.
    pub(crate) fn set_text_block_cell_offset(&mut self, dx: u16, dy: u16) {
        let pin = self.cursor_pin();
        let rac = self.pages.pin_row_and_cell(pin);
        // SAFETY: `rac.cell` belongs to the cursor page.
        unsafe { (*rac.cell).set_text_block_offset(dx, dy) };
    }

    /// Whether the block cell at `pin` holds exactly the given character.
    pub(super) fn text_block_cell_matches(
        &mut self,
        pin: Pin,
        layout: crate::terminal::text_sizing::TextBlock,
        x: u16,
        y: u16,
        _part: Option<crate::terminal::text_sizing::BlockPart>,
        cps: &[u32],
    ) -> bool {
        let Some(info) = self.pages.text_block_cell_info(pin) else {
            return false;
        };
        // The part rectangle is not part of a cell's identity: the same cells
        // of the same character match whether they were drawn complete or as
        // parts, which is what lets rows be redrawn individually.
        info.layout.same_cell_params(layout)
            && info.x == x
            && info.y == y
            && self.text_block_text(pin, &info) == (cps[0], cps[1..].to_vec())
    }

    /// The user-visible text (first codepoint and tail) of a block cell.
    pub(super) fn text_block_text(
        &mut self,
        _pin: Pin,
        info: &pagelist::TextBlockCellInfo,
    ) -> (u32, Vec<u32>) {
        // The text payload lives at the storage anchor, which may be on a
        // different row from a continuation or part cell.
        let anchor = info.anchor;
        let cell = {
            let page = self.pages.page(anchor.node);
            page.get_cells_at(usize::from(anchor.y))[usize::from(anchor.x)]
        };
        let mut tail = Vec::new();
        if cell.has_grapheme() {
            let page = self.pages.page(anchor.node);
            let ptr = page
                .get_row_and_cell(usize::from(anchor.x), usize::from(anchor.y))
                .cell;
            // SAFETY: the pointer belongs to this page.
            if let Some(cps) = unsafe { page.lookup_grapheme(ptr) } {
                tail.extend_from_slice(cps);
            }
        }
        (cell.codepoint(), tail)
    }

    /// Remove the whole OSC 66 character that has a cell at `x` in `pin`'s row.
    ///
    /// All visible parts of the character are removed, including contiguous
    /// pieces drawn by separate escape codes. Cells are replaced with spaces
    /// when `replace_spaces` is set, matching Kitty's overwrite rules.
    pub(super) fn nuke_text_block_at(
        &mut self,
        pin: Pin,
        x: usize,
        replace_spaces: bool,
        protected: bool,
    ) {
        let mut target = pin;
        target.x = x as CellCountInt;
        let Some(info) = self.pages.text_block_cell_info(target) else {
            return;
        };
        let reference = self.text_block_text(target, &info);
        let cols = self.pages.node_cols(pin.node);
        if x >= cols {
            return;
        }
        let layout = info.layout;
        let width = usize::from(layout.columns());
        let height = usize::from(layout.scale);
        let click_x = usize::from(info.x);
        let click_y = usize::from(info.y);
        let blank = if replace_spaces {
            Cell::init(u32::from(' '))
        } else {
            self.blank_cell()
        };

        // Resolve every cell before clearing anything: continuation cells
        // need their storage anchor to still exist.
        let mut targets = Vec::new();
        for by in 0..height {
            let row_pin = if by >= click_y {
                self.pages.pin_down(pin, by - click_y)
            } else {
                self.pages.pin_up(pin, click_y - by)
            };
            let Some(row_pin) = row_pin else {
                continue;
            };
            for bx in 0..width {
                let column = (usize::from(pin.x) + bx) as isize - click_x as isize;
                if column < 0 {
                    continue;
                }
                let mut cell_pin = row_pin;
                cell_pin.x = column as CellCountInt;
                if usize::from(cell_pin.x) >= self.pages.node_cols(cell_pin.node) {
                    continue;
                }
                let cell = {
                    let page = self.pages.page(cell_pin.node);
                    page.get_cells_at(usize::from(cell_pin.y))[usize::from(cell_pin.x)]
                };
                if !cell.is_text_block() || (protected && cell.is_protected()) {
                    continue;
                }
                let Some(other) = self.pages.text_block_cell_info(cell_pin) else {
                    continue;
                };
                if !other.layout.same_cell_params(layout)
                    || other.x != bx as u16
                    || other.y != by as u16
                {
                    continue;
                }
                let matches = if other.anchor.eql(info.anchor) {
                    true
                } else {
                    self.text_block_text(cell_pin, &other) == reference
                };
                if matches {
                    targets.push(cell_pin);
                }
            }
        }

        for cell_pin in targets {
            let page = self.pages.page(cell_pin.node);
            let row = page.get_row(usize::from(cell_pin.y));
            // SAFETY: the cell is inside the pinned row.
            unsafe {
                page.clear_cells(
                    row,
                    usize::from(cell_pin.x),
                    usize::from(cell_pin.x) + 1,
                    blank,
                )
            };
            self.pages.pin_mark_dirty(cell_pin);
        }
    }

    pub(super) fn clear_text_blocks(
        &mut self,
        mut pin: Pin,
        start: usize,
        end: usize,
        protected: bool,
    ) {
        let cols = self.pages.node_cols(pin.node);
        let end = end.min(cols);
        if start >= end {
            return;
        }
        let page = self.pages.page(pin.node);
        let row = page.get_row(usize::from(pin.y));
        // SAFETY: `row` belongs to this page and `start..end` is within its
        // columns.
        unsafe {
            if (*row).blank() {
                return;
            }
            let cells = page.get_cells(row);
            // A fixed reduction lets LLVM vectorize the flag test.
            let bits = cells[start..end]
                .iter()
                .fold(0, |bits, cell| bits | cell.bits());
            if bits & Cell::MASK_TEXT_BLOCK == 0 {
                return;
            }
        }
        for x in start..end {
            pin.x = x as CellCountInt;
            let cell = self.pages.pin_cells(pin, CellSubset::All)[x];
            if !cell.is_text_block() || (protected && cell.is_protected()) {
                continue;
            }
            self.nuke_text_block_at(pin, x, false, protected);
        }
    }

    /// Remove multiline text blocks intersecting a span of one row.
    pub(super) fn nuke_multiline_text_blocks_in_span(
        &mut self,
        pin: Pin,
        start: usize,
        end: usize,
        protected: bool,
    ) {
        let end = end.min(self.pages.node_cols(pin.node));
        let mut x = start;
        while x < end {
            let mut target = pin;
            target.x = x as CellCountInt;
            let Some(info) = self.pages.text_block_cell_info(target) else {
                x += 1;
                continue;
            };
            if info.layout.scale > 1 {
                self.nuke_text_block_at(target, x, false, protected);
            }
            x += 1;
        }
    }

    /// Remove a single-line block split by an edit at a column boundary.
    ///
    /// `left` selects the boundary before the edited span, otherwise the
    /// boundary after it.
    pub(super) fn nuke_split_text_block_at(
        &mut self,
        pin: Pin,
        x: usize,
        left: bool,
        protected: bool,
    ) {
        let mut target = pin;
        target.x = x as CellCountInt;
        let Some(info) = self.pages.text_block_cell_info(target) else {
            return;
        };
        if info.layout.scale != 1 {
            return;
        }
        let split = if left {
            info.x != 0
        } else {
            info.x + 1 < info.layout.columns()
        };
        if split {
            self.nuke_text_block_at(target, x, false, protected);
        }
    }

    /// Remove single-line blocks that no longer fit in a row after an edit.
    pub(super) fn nuke_incomplete_text_blocks(
        &mut self,
        pin: Pin,
        start: usize,
        end: usize,
        protected: bool,
    ) {
        let end = end.min(self.pages.node_cols(pin.node));
        let mut x = start;
        while x < end {
            let mut target = pin;
            target.x = x as CellCountInt;
            let Some(info) = self.pages.text_block_cell_info(target) else {
                x += 1;
                continue;
            };
            if info.layout.scale == 1 {
                let origin = x.saturating_sub(usize::from(info.x));
                let block_end = origin + usize::from(info.layout.columns());
                let out_of_range = origin < start || block_end > end;
                // A cell whose first columns are missing is a fragment, but a
                // continuation of the character anchored just to its left is
                // not.
                let orphan = info.x != 0
                    && (x == 0
                        || !self
                            .pages
                            .text_block_cell_info(Pin {
                                x: (x - 1) as CellCountInt,
                                ..target
                            })
                            .is_some_and(|prev| {
                                prev.layout.same_cell_params(info.layout)
                                    && prev.x + 1 == info.x
                                    && prev.y == info.y
                            }));
                if out_of_range || orphan {
                    self.nuke_text_block_at(target, x, false, protected);
                }
            }
            x += 1;
        }
    }

    /// Right edge of lower block rows that intersect the proposed write.
    pub(super) fn text_block_skip(&mut self, pin: Pin, width: usize) -> Option<CellCountInt> {
        let start = usize::from(pin.x);
        let end = (start + width).min(self.pages.node_cols(pin.node));
        for x in start..end {
            let mut target = pin;
            target.x = x as CellCountInt;
            let Some(info) = self.pages.text_block_cell_info(target) else {
                continue;
            };
            if info.y > 0 {
                let span = self.pages.text_block_span(pin, x as CellCountInt)?;
                return Some(span.columns.end);
            }
        }
        None
    }

    /// Clear a block spanning a horizontal row-movement boundary.
    pub(super) fn split_text_block_rows(&mut self, mut lower: Pin) {
        let cols = self.pages.node_cols(lower.node);
        let mut x = 0usize;
        while x < cols {
            lower.x = x as CellCountInt;
            let Some(info) = self.pages.text_block_cell_info(lower) else {
                x += 1;
                continue;
            };
            if info.y > 0 {
                let mut above = lower;
                above.y -= 1;
                let continues = self.pages.text_block_cell_info(above).is_some_and(|other| {
                    other.y + 1 == info.y
                        && other.x == info.x
                        && other.layout.same_cell_params(info.layout)
                        && (other.anchor.eql(info.anchor)
                            || self.text_block_text(above, &other)
                                == self.text_block_text(lower, &info))
                });
                if continues {
                    self.nuke_text_block_at(lower, x, false, false);
                    x += 1;
                    continue;
                }
            }
            x += 1;
        }
    }

    /// Write a cell under the cursor without changing the cursor position.
    ///
    /// This mirrors `Terminal.printCell`: the overwritten cell's wide pair,
    /// grapheme, style reference, and hyperlink are released before the new
    /// value is written, keeping the page-local side tables in sync.
    fn write_cell(&mut self, cp: u32, wide: Wide) {
        self.write_cell_impl(cp, wide, true);
    }

    /// Write a codepoint while optionally preserving the other cells of a text
    /// block that already occupies this cell (redrawing the same part).
    pub(crate) fn write_text_block_cell(&mut self, cp: u32, preserve_block: bool) {
        self.write_cell_impl(cp, Wide::Narrow, !preserve_block);
    }

    fn write_cell_impl(&mut self, cp: u32, wide: Wide, clear_block: bool) {
        let pin = self.cursor_pin();
        let cols = self.pages.node_cols(pin.node);
        let x = usize::from(pin.x);
        let y = usize::from(pin.y);

        let rac = self.pages.pin_row_and_cell(pin);
        // SAFETY: `rac.cell` belongs to the cursor page.
        let mut old = unsafe { *rac.cell };
        if clear_block && old.is_text_block() {
            self.clear_text_blocks(pin, x, x + 1, false);
            // Clearing released the block's managed memory; reload the now
            // empty cell so the cleanup below does not release it again.
            // SAFETY: `rac.cell` still points at the same live cursor cell.
            old = unsafe { *rac.cell };
        }
        let old_wide = old.wide();
        if old_wide != wide {
            match old_wide {
                Wide::Narrow | Wide::SpacerHead => {}
                Wide::Wide => {
                    if x + 1 < cols {
                        self.clear_cells_at(pin.node, y, x + 1, 1);
                        if self.cursor.y > 0 && self.cursor.x <= 1 {
                            let head = self.cursor_cell_end_of_prev();
                            // SAFETY: `head` is the last cell of the previous row.
                            unsafe { (*head).set_wide(Wide::Narrow) };
                        }
                    }
                }
                Wide::SpacerTail => {
                    assert!(x > 0);
                    // SAFETY: `rac.cell` belongs to the cursor page. Narrow it
                    // first so clearing its head does not see an orphan tail.
                    unsafe { (*rac.cell).set_wide(Wide::Narrow) };
                    self.clear_cells_at(pin.node, y, x - 1, 1);
                    if self.cursor.y > 0 && self.cursor.x <= 1 {
                        let head = self.cursor_cell_end_of_prev();
                        // SAFETY: `head` is the last cell of the previous row.
                        unsafe { (*head).set_wide(Wide::Narrow) };
                    }
                }
            }
        }

        let style_id = self.cursor.style_id;
        let hyperlink_id = self.cursor.hyperlink_id;

        let mut cell = Cell::init(cp);
        cell.set_style_id(style_id);
        cell.set_wide(wide);
        cell.set_protected(self.cursor.protected);
        cell.set_semantic_content(self.cursor.semantic_content);

        let rac = self.pages.pin_row_and_cell(pin);
        let page = self.pages.page(pin.node);
        let mem = page.memory;
        // SAFETY: `rac.cell` and `rac.row` belong to this page.
        let old = unsafe { *rac.cell };
        unsafe {
            if old.has_grapheme() {
                page.clear_grapheme(rac.cell);
                page.update_row_grapheme_flag(rac.row);
            }

            let style_changed = old.style_id() != style_id;
            if style_changed && old.style_id() != style::DEFAULT_ID {
                page.styles.release(mem, old.style_id());
            }

            *rac.cell = cell;
            (*rac.row).mark_written();

            if style_changed && style_id != style::DEFAULT_ID {
                page.styles.use_ref(mem, style_id);
            }
            if style_id != style::DEFAULT_ID {
                (*rac.row).set_styled(true);
            }
        }

        if hyperlink_id > 0 {
            let _ = self.cursor_set_hyperlink();
        } else if old.is_hyperlink() {
            let page = self.pages.page(pin.node);
            // SAFETY: the cell and row belong to this page; the map entry is
            // keyed by the cell offset, which the overwrite did not change.
            unsafe {
                page.clear_hyperlink(rac.cell);
                page.update_row_hyperlink_flag(rac.row);
            }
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

    /// Write a run of narrow codepoints starting at the cursor.
    ///
    /// The batched printer fast path computes the row and
    /// cell pointer once, writes the cells in a tight loop, and updates the
    /// row flags and refcounts once per run. The cursor does not move: the
    /// caller advances it after the whole row chunk, exactly like `print`.
    ///
    /// The run stops before the first cell that needs `write_cell`'s cleanup:
    /// a wide base, spacer, or a cell with grapheme data or an existing
    /// hyperlink. The caller then prints the next codepoint through the
    /// scalar path. It also stops when the page's hyperlink map is full, so
    /// the scalar path can grow the page.
    ///
    /// Returns the number of cells written.
    pub fn write_narrow_run<C>(&mut self, cps: &[C], count: usize) -> usize
    where
        C: Copy + Into<u32>,
    {
        let count = count.min(cps.len());
        if count == 0 {
            return 0;
        }

        let pin = self.cursor_pin();
        // Clamp to the row in release builds too: this is a safe `pub fn`, so a
        // caller whose count differs from the page width must not be able to
        // walk past the row. The debug assertion this replaces only caught the
        // error in debug builds.
        let cols_left = self
            .pages
            .node_cols(pin.node)
            .saturating_sub(usize::from(pin.x));
        let count = count.min(cols_left);
        if count == 0 {
            return 0;
        }

        // The style and hyperlink IDs are page-local. A wrap can move the
        // cursor to another page that re-interns both, so the caller reads
        // them per row by calling this per row.
        let style_id = self.cursor.style_id;
        let linked = self.cursor.hyperlink_id != 0;
        let link_id = self.cursor.hyperlink_id;

        let mut template = Cell::init(0);
        template.set_style_id(style_id);
        template.set_wide(Wide::Narrow);
        template.set_protected(self.cursor.protected);
        template.set_semantic_content(self.cursor.semantic_content);
        template.set_hyperlink(linked);
        // The codepoint payload is installed per cell, so strip it once.
        let template_bits = template.bits() & !Cell::MASK_CODEPOINT;

        let rac = self.pages.pin_row_and_cell(pin);
        let page = self.pages.page(pin.node);

        // Every linked cell needs a map entry. When the map is full the
        // scalar path grows the page for us, so write what fits and stop.
        let count = if linked {
            count.min(page.hyperlink_cells_free())
        } else {
            count
        };
        if count == 0 {
            return 0;
        }

        let row = rac.row;
        let cells = rac.cell;
        const BLOCK: usize = 8;
        // Check a full block before touching it. The fixed-size reduction
        // lets LLVM vectorize the flag checks. Background-only cells stay on
        // the scalar path even when their style matches.
        let expected = template_bits & Cell::MASK_STYLE_ID;
        // SAFETY: `count` is clamped to both the input and the page row.
        let (cell_blocks, _) =
            unsafe { std::slice::from_raw_parts_mut(cells, count) }.as_chunks_mut::<BLOCK>();
        let (input_blocks, _) = cps[..count].as_chunks::<BLOCK>();
        let mut written = 0;
        for (block, input) in cell_blocks.iter_mut().zip(input_blocks) {
            let differences = block
                .iter()
                .fold(0, |bits, cell| bits | (cell.bits() ^ expected));
            if differences & RUN_CHECK_MASK != 0 {
                break;
            }
            for (cell, &cp) in block.iter_mut().zip(input) {
                *cell = Cell::from_bits(template_bits | Cell::init(cp.into()).bits());
            }
            written += BLOCK;
        }

        // Finish the tail or the matching prefix of a rejected block,
        // without moving any style references.
        while written < count {
            // SAFETY: `cells` points at the cursor cell in this page's row and
            // `written < count` is within the columns left in the row.
            let old = unsafe { *cells.add(written) };
            if !is_plain_cell(old) || old.style_id() != style_id {
                break;
            }

            let bits = template_bits | Cell::init(cps[written].into()).bits();
            // SAFETY: as above.
            unsafe { *cells.add(written) = Cell::from_bits(bits) };
            written += 1;
        }

        // Slower continuation for cells whose style changes. A contiguous run
        // of cells with the same old style moves its references in one update
        // when the run ends or the style changes.
        if written < count {
            let mut style_run: Option<(style::Id, CellCountInt)> = None;
            while written < count {
                // SAFETY: as above.
                let old = unsafe { *cells.add(written) };
                if !is_plain_cell(old) {
                    break;
                }

                track_style_change(page, old.style_id(), style_id, &mut style_run);

                let bits = template_bits | Cell::init(cps[written].into()).bits();
                // SAFETY: as above.
                unsafe { *cells.add(written) = Cell::from_bits(bits) };
                written += 1;
            }
            if let Some((run_style, run_len)) = style_run.take() {
                move_style_refs(page, run_style, style_id, run_len);
            }
        }

        if written > 0 {
            // SAFETY: `row` and `cells` belong to this page. The run starts at
            // the cursor and `written` cells were replaced above.
            unsafe {
                (*row).mark_written();
                if style_id != style::DEFAULT_ID {
                    (*row).set_styled(true);
                }
                if linked {
                    page.set_hyperlink_run(row, cells, written, link_id);
                }
            }
        }

        written
    }

    /// Write a run of wide codepoints starting at the cursor.
    ///
    /// Each codepoint occupies a wide base cell followed by a spacer tail.
    /// Like [`Screen::write_narrow_run`], the caller advances the cursor after
    /// the whole row chunk. The run stops before the first pair that needs
    /// `write_cell`'s cleanup: an old wide base or spacer, grapheme data, or
    /// an existing hyperlink. It also stops when the page's hyperlink map
    /// cannot hold a full pair, so the scalar path can grow the page.
    ///
    /// Returns the number of wide codepoints written.
    pub fn write_wide_run<C>(&mut self, cps: &[C], count: usize) -> usize
    where
        C: Copy + Into<u32>,
    {
        let count = count.min(cps.len());
        if count == 0 {
            return 0;
        }

        let pin = self.cursor_pin();
        let cols_left = self
            .pages
            .node_cols(pin.node)
            .saturating_sub(usize::from(pin.x));
        // Each codepoint needs a base and a tail in this row.
        let count = count.min(cols_left / 2);
        if count == 0 {
            return 0;
        }

        // The style and hyperlink IDs are page-local. A wrap can move the
        // cursor to another page that re-interns both, so the caller reads
        // them per row by calling this per row.
        let style_id = self.cursor.style_id;
        let linked = self.cursor.hyperlink_id != 0;
        let link_id = self.cursor.hyperlink_id;

        let mut base = Cell::init(0);
        base.set_style_id(style_id);
        base.set_wide(Wide::Wide);
        base.set_protected(self.cursor.protected);
        base.set_semantic_content(self.cursor.semantic_content);
        base.set_hyperlink(linked);
        let base_bits = base.bits() & !Cell::MASK_CODEPOINT;

        let mut tail = Cell::init(0);
        tail.set_style_id(style_id);
        tail.set_wide(Wide::SpacerTail);
        tail.set_protected(self.cursor.protected);
        tail.set_semantic_content(self.cursor.semantic_content);
        tail.set_hyperlink(linked);
        let tail_bits = tail.bits();

        let rac = self.pages.pin_row_and_cell(pin);
        let page = self.pages.page(pin.node);

        // Both the base and its spacer tail need a hyperlink map entry.
        let count = if linked {
            count.min(page.hyperlink_cells_free() / 2)
        } else {
            count
        };
        if count == 0 {
            return 0;
        }

        let row = rac.row;
        let cells = rac.cell;
        const PAIRS_PER_BLOCK: usize = 4;
        const CELLS_PER_BLOCK: usize = PAIRS_PER_BLOCK * 2;
        let expected = base_bits & Cell::MASK_STYLE_ID;
        // SAFETY: `count` is clamped to the input and to complete pairs left
        // in the page row.
        let (cell_blocks, _) = unsafe { std::slice::from_raw_parts_mut(cells, count * 2) }
            .as_chunks_mut::<CELLS_PER_BLOCK>();
        let (input_blocks, _) = cps[..count].as_chunks::<PAIRS_PER_BLOCK>();
        let mut written = 0;
        for (block, input) in cell_blocks.iter_mut().zip(input_blocks) {
            let differences = block
                .iter()
                .fold(0, |bits, cell| bits | (cell.bits() ^ expected));
            if differences & RUN_CHECK_MASK != 0 {
                break;
            }
            for (pair, &cp) in input.iter().enumerate() {
                block[pair * 2] = Cell::from_bits(base_bits | Cell::init(cp.into()).bits());
                block[pair * 2 + 1] = Cell::from_bits(tail_bits);
            }
            written += PAIRS_PER_BLOCK;
        }

        // Finish the tail or the matching prefix of a rejected block when the
        // old cells already use the current style.
        while written < count {
            let index = written * 2;
            // SAFETY: `cells` starts at the cursor and `written < count` keeps
            // both cells within the columns left in the row.
            let (old_base, old_tail) = unsafe { (*cells.add(index), *cells.add(index + 1)) };
            if !is_plain_cell(old_base)
                || old_base.style_id() != style_id
                || !is_plain_cell(old_tail)
                || old_tail.style_id() != style_id
            {
                break;
            }

            let bits = base_bits | Cell::init(cps[written].into()).bits();
            // SAFETY: as above.
            unsafe {
                *cells.add(index) = Cell::from_bits(bits);
                *cells.add(index + 1) = Cell::from_bits(tail_bits);
            }
            written += 1;
        }

        // Slower continuation for pairs whose style changes. Old styles move
        // their references in runs, matching the narrow-cell writer.
        if written < count {
            let mut style_run: Option<(style::Id, CellCountInt)> = None;
            while written < count {
                let index = written * 2;
                // SAFETY: as above.
                let (old_base, old_tail) = unsafe { (*cells.add(index), *cells.add(index + 1)) };
                if !is_plain_cell(old_base) || !is_plain_cell(old_tail) {
                    break;
                }

                track_style_change(page, old_base.style_id(), style_id, &mut style_run);
                track_style_change(page, old_tail.style_id(), style_id, &mut style_run);

                let bits = base_bits | Cell::init(cps[written].into()).bits();
                // SAFETY: as above.
                unsafe {
                    *cells.add(index) = Cell::from_bits(bits);
                    *cells.add(index + 1) = Cell::from_bits(tail_bits);
                }
                written += 1;
            }
            if let Some((run_style, run_len)) = style_run.take() {
                move_style_refs(page, run_style, style_id, run_len);
            }
        }

        if written > 0 {
            // SAFETY: `row` and `cells` belong to this page. The run starts
            // at the cursor and `written * 2` cells were replaced above.
            unsafe {
                (*row).mark_written();
                if style_id != style::DEFAULT_ID {
                    (*row).set_styled(true);
                }
                if linked {
                    page.set_hyperlink_run(row, cells, written * 2, link_id);
                }
            }
        }

        written
    }

    /// Print one codepoint at the cursor using the full screen width.
    ///
    /// This is the Screen-level subset of `Terminal.print` with the default
    /// mode state: grapheme clustering disabled and wraparound enabled.
    /// Per-screen margins and scrolling regions live in `Terminal` and are
    /// not part of `Screen`.
    pub fn print(&mut self, c: u32) -> Result<(), pagelist::IncreaseCapacityError> {
        self.print_with_options(c, PrintOptions::default())
    }

    /// Print one codepoint at the cursor with explicit mode state.
    ///
    /// This is the `Screen`-level subset of `Terminal.print`. Per-screen
    /// margins and scrolling regions live in `Terminal` and are not part of
    /// `Screen`, so the right limit is always the last column.
    ///
    /// Charset translation, pending wrap, wide-cell spacers, zero-width
    /// grapheme attachment, and the DEC mode 2027 clustering branch are
    /// preserved.
    pub fn print_with_options(
        &mut self,
        c: u32,
        opts: PrintOptions,
    ) -> Result<(), pagelist::IncreaseCapacityError> {
        // A single shift applies to exactly one character. It is consumed
        // whether this codepoint starts a cell or attaches to the previous
        // one, matching xterm.
        let charset = {
            let state = &mut self.charset;
            let key = state.single_shift.take().unwrap_or(state.gl);
            state.charsets.get(key)
        };

        let cols = self.pages.cols;
        // `Screen` has no margins, so printing always extends to the screen
        // edge. This mirrors `right_limit` in `Terminal.print`.
        let right_limit = cols;

        // Perform grapheme clustering if the mode is enabled. The conditions
        // are ordered least-likely first, matching upstream.
        if c > 255 && opts.grapheme_cluster && self.cursor.x > 0 {
            // The previous cell is where a continuation would attach. With
            // wraparound it is the cell before the cursor unless a wrap is
            // pending, in which case the previous content is still under the
            // cursor. Without wraparound the right edge is special: attach to
            // the previous column, or to the current cell when it is empty.
            let left: CellCountInt = if opts.wraparound {
                if self.cursor.pending_wrap { 0 } else { 1 }
            } else if self.cursor.x != right_limit - 1 {
                1
            } else {
                let pin = self.cursor_pin();
                let rac = self.pages.pin_row_and_cell(pin);
                // SAFETY: `rac.cell` belongs to the cursor page.
                if unsafe { (*rac.cell).codepoint() } == 0 {
                    1
                } else {
                    0
                }
            };

            // A wide spacer tail has no content of its own, so step one more
            // cell left to the wide base that holds the grapheme.
            let pin = self.cursor_pin();
            let mut prev_left = left;
            let immediate = self.pages.pin_left_clamp(pin, prev_left);
            let rac = self.pages.pin_row_and_cell(immediate);
            // SAFETY: `rac.cell` belongs to the pin's page.
            let cell = unsafe { *rac.cell };
            if cell.wide() == Wide::SpacerTail {
                prev_left += 1;
            } else if let Some((dx, 0)) = cell.text_block_offset() {
                prev_left += dx.min(immediate.x);
            }

            let prev_pin = self.pages.pin_left_clamp(pin, prev_left);
            let prev_rac = self.pages.pin_row_and_cell(prev_pin);
            // SAFETY: `prev_rac.cell` belongs to the pin's page.
            let prev_cell = prev_rac.cell;

            // A cell with no content starts a new grapheme, so this is
            // necessarily a break: fall through to the normal print path.
            // SAFETY: `prev_cell` belongs to `prev_pin`'s page.
            if unsafe { (*prev_cell).codepoint() } != 0 {
                // SAFETY: `prev_cell` belongs to `prev_pin`'s page.
                let mut previous_codepoint = unsafe { (*prev_cell).codepoint() };
                let grapheme_break = {
                    let mut state = unicode::BreakState::default();

                    // With mode 2027 disabled, zero-width codepoints are
                    // attached without applying grapheme boundary rules. If
                    // the mode is enabled later, an existing cell can
                    // therefore contain one or more breaks. Feed those
                    // through the state machine so it can reset its context
                    // and determine the boundary for the new codepoint.
                    // SAFETY: `prev_cell` belongs to `prev_pin`'s page.
                    if unsafe { (*prev_cell).has_grapheme() } {
                        let page = self.pages.page(prev_pin.node);
                        // SAFETY: the cell belongs to this page and has a
                        // grapheme entry.
                        let cps = unsafe { page.lookup_grapheme(prev_cell) }
                            .expect("cell has grapheme but no entry");
                        for &cp2 in cps {
                            let _ = unicode::grapheme_break_no_control(
                                unicode::properties(previous_codepoint).grapheme_break,
                                unicode::properties(cp2).grapheme_break,
                                &mut state,
                            );
                            previous_codepoint = cp2;
                        }
                    }

                    unicode::grapheme_break_no_control(
                        unicode::properties(previous_codepoint).grapheme_break,
                        unicode::properties(c).grapheme_break,
                        &mut state,
                    )
                };

                // If there is no break, `c` is part of the grapheme in the
                // previous cell.
                if !grapheme_break {
                    if unsafe { (*prev_cell).is_text_block() } {
                        self.append_grapheme_left(prev_left, c)?;
                        self.cursor_mark_dirty();
                        return Ok(());
                    }
                    match unicode::grapheme_width_effect(previous_codepoint, c) {
                        unicode::GraphemeWidthEffect::Ignore => return Ok(()),
                        unicode::GraphemeWidthEffect::Wide => {
                            // SAFETY: `prev_cell` belongs to `prev_pin`'s page.
                            if unsafe { (*prev_cell).wide() } != Wide::Wide {
                                // Move the cursor to the previous cell. All
                                // cursor moves below keep `prev_left` as the
                                // distance from the cursor to the wide base.
                                self.cursor_left(prev_left);

                                // If there is no room for the spacer tail,
                                // write a spacer head at the edge, wrap, and
                                // re-write the glyph on the next row.
                                if self.cursor.x == right_limit - 1 {
                                    if !opts.wraparound {
                                        return Ok(());
                                    }

                                    let pin = self.cursor_pin();
                                    let rac = self.pages.pin_row_and_cell(pin);
                                    // Mark the wrap before writing the spacer
                                    // head so intermediate state stays valid.
                                    // SAFETY: `rac.row` belongs to the cursor
                                    // page.
                                    unsafe { (*rac.row).set_wrap(true) };

                                    // Capture the codepoint and cluster
                                    // before overwriting the cell; `write_cell`
                                    // replaces its contents and `set_graphemes`
                                    // needs the original codepoints.
                                    // SAFETY: `prev_cell` belongs to the
                                    // cursor page and is non-empty.
                                    let prev_cp = unsafe { (*prev_cell).codepoint() };
                                    let mut prev_grapheme_buf = [0u32; page::GRAPHEME_MAX_LEN];
                                    let prev_grapheme_len =
                                        // SAFETY: `prev_cell` belongs to the
                                        // cursor page.
                                        if unsafe { (*prev_cell).has_grapheme() } {
                                            let page = self.pages.page(pin.node);
                                            // SAFETY: the cell belongs to this
                                            // page and has a grapheme entry.
                                            let cps =
                                                unsafe { page.lookup_grapheme(prev_cell) }
                                                    .expect("cell has grapheme but no entry");
                                            let len =
                                                cps.len().min(page::GRAPHEME_MAX_LEN);
                                            prev_grapheme_buf[..len]
                                                .copy_from_slice(&cps[..len]);
                                            len
                                        } else {
                                            0
                                        };

                                    self.clear_cursor_grapheme();
                                    self.write_cell(0, Wide::SpacerHead);
                                    self.print_wrap()?;
                                    // Skip lower rows of multiline characters
                                    // on the new line before re-writing the
                                    // widened glyph.
                                    while let Some(next) =
                                        self.text_block_skip(self.cursor_pin(), 2)
                                    {
                                        if usize::from(next) + 2 <= usize::from(right_limit) {
                                            self.cursor_horizontal_absolute(next);
                                        } else {
                                            self.print_wrap()?;
                                        }
                                    }

                                    // Re-derive the destination from the
                                    // cursor: the wrap may have replaced a
                                    // page.
                                    self.clear_cursor_grapheme();
                                    self.write_cell(prev_cp, Wide::Wide);
                                    if prev_grapheme_len > 0 {
                                        self.set_graphemes_left(
                                            0,
                                            &prev_grapheme_buf[..prev_grapheme_len],
                                        )?;
                                    }
                                } else {
                                    // SAFETY: `prev_cell` belongs to
                                    // `prev_pin`'s page.
                                    unsafe { (*prev_cell).set_wide(Wide::Wide) };
                                }

                                // Write the spacer tail. The cursor is one
                                // cell right of the wide base, including after
                                // a wrap.
                                self.cursor_right(1);
                                prev_left = 1;
                                self.clear_cursor_grapheme();
                                self.write_cell(0, Wide::SpacerTail);

                                // `write_cell` can grow and replace the cursor
                                // page. `prev_left` tracks the base relative
                                // to the cursor, so it stays valid and is
                                // re-derived before appending below.
                                if self.cursor.x == right_limit - 1 {
                                    self.cursor.pending_wrap = true;
                                } else {
                                    self.cursor_right(1);
                                    prev_left = 2;
                                }
                            }
                        }
                        unicode::GraphemeWidthEffect::Narrow => {
                            // SAFETY: `prev_cell` belongs to `prev_pin`'s page.
                            if unsafe { (*prev_cell).wide() } == Wide::Wide {
                                // The base is no longer wide.
                                // SAFETY: `prev_cell` belongs to `prev_pin`'s
                                // page.
                                unsafe { (*prev_cell).set_wide(Wide::Narrow) };

                                // Remove the wide spacer tail. The base may be
                                // under the cursor, so locate the tail from the
                                // base column rather than by subtracting from
                                // the cursor distance.
                                let prev_x = self.cursor.x - prev_left;
                                if prev_x < cols - 1 {
                                    let mut tail_pin = prev_pin;
                                    tail_pin.x = prev_x + 1;
                                    let tail_rac = self.pages.pin_row_and_cell(tail_pin);
                                    // SAFETY: the tail is the next cell in the
                                    // same row and `prev_x < cols - 1`.
                                    unsafe { (*tail_rac.cell).set_wide(Wide::Narrow) };
                                }

                                // Place the cursor one cell after the
                                // now-narrow base, clamped to the right edge.
                                self.cursor.pending_wrap = false;
                                let new_x = (prev_x + 1).min(right_limit - 1);
                                self.cursor_horizontal_absolute(new_x);
                                prev_left = new_x - prev_x;
                            }
                        }
                        unicode::GraphemeWidthEffect::NoChange => {}
                    }

                    self.cursor_mark_dirty();

                    // Resolve against the current page: a write above may
                    // have replaced the page while making the base wide.
                    self.append_grapheme_left(prev_left, c)?;
                    return Ok(());
                }
            }
        }

        let width = codepoint_width(c);

        if width == 0 {
            // With grapheme clustering enabled, a zero-width codepoint that
            // reaches this point has no previous cell to join, so it is
            // ignored instead of blindly attached.
            if opts.grapheme_cluster {
                return Ok(());
            }

            // The cell to attach to is under the cursor only for a pending
            // wrap with wraparound enabled. Otherwise it is the cell left of
            // the cursor.
            let left: CellCountInt = if opts.wraparound && self.cursor.pending_wrap {
                0
            } else {
                1
            };

            // At cell zero there is no prior character to attach to.
            if self.cursor.x == 0 && left == 1 {
                return Ok(());
            }

            let pin = self.cursor_pin();
            let mut prev = if left == 0 {
                pin
            } else {
                self.pages.pin_left_clamp(pin, left)
            };

            let page = self.pages.page(prev.node);
            let cell = page.get_cells_at(usize::from(prev.y))[usize::from(prev.x)];
            if cell.wide() == Wide::SpacerTail {
                prev = self.pages.pin_left_clamp(pin, left + 1);
            } else if let Some((dx, 0)) = cell.text_block_offset() {
                prev.x = prev.x.saturating_sub(dx);
            }

            let page = self.pages.page(prev.node);
            if !page.get_cells_at(usize::from(prev.y))[usize::from(prev.x)].has_text() {
                return Ok(());
            }
            self.append_grapheme_left(pin.x - prev.x, c)?;
            self.cursor_mark_dirty();
            return Ok(());
        }

        let mapped = map_charset(c, charset);

        if self.cursor.pending_wrap {
            if opts.wraparound {
                self.print_wrap()?;
            } else {
                // Match xterm's consumption of a pending wrap.
                self.cursor.pending_wrap = false;
            }
        }

        while let Some(next) = self.text_block_skip(self.cursor_pin(), width) {
            if usize::from(next) + width <= usize::from(cols) {
                self.cursor_horizontal_absolute(next);
            } else {
                self.print_wrap()?;
            }
        }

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

                if self.cursor.x == right_limit - 1 {
                    // xterm does not print a wide character that cannot fit
                    // when wraparound is disabled.
                    if !opts.wraparound {
                        return Ok(());
                    }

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
                    // The new line can contain lower rows of multiline
                    // characters. Move past them (possibly wrapping again)
                    // before placing the wide glyph, as Kitty does.
                    while let Some(next) = self.text_block_skip(self.cursor_pin(), 2) {
                        if usize::from(next) + 2 <= usize::from(right_limit) {
                            self.cursor_horizontal_absolute(next);
                        } else {
                            self.print_wrap()?;
                        }
                    }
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

    /// Wrap the cursor to the start of the next line.
    ///
    /// This is the `Screen` subset of `Terminal.printWrap`. The row is marked
    /// soft-wrapped only at the real screen edge; because `Screen` has no
    /// margins, that is when the cursor is in the last column.
    fn print_wrap(&mut self) -> Result<(), pagelist::IncreaseCapacityError> {
        let mark_wrap = self.cursor.x == self.pages.cols - 1;
        if mark_wrap {
            let pin = self.cursor_pin();
            let rac = self.pages.pin_row_and_cell(pin);
            // SAFETY: `rac.row` belongs to the cursor page.
            unsafe { (*rac.row).set_wrap(true) };
        }

        self.cursor.pending_wrap = false;
        self.cursor_down_or_scroll()?;
        self.cursor_horizontal_absolute(0);

        let pin = self.cursor_pin();
        self.apply_wrap_semantic(pin);

        if mark_wrap {
            let rac = self.pages.pin_row_and_cell(pin);
            // SAFETY: `rac.row` belongs to the cursor page.
            unsafe { (*rac.row).set_wrap_continuation(true) };
        }

        Ok(())
    }

    /// Release any grapheme data on the cell under the cursor.
    ///
    /// [`Screen::write_cell`] replaces a cell without touching the page's
    /// grapheme map, while upstream `writeCell` releases existing graphemes
    /// first. The clustering branch clears explicitly so `set_graphemes`
    /// starts from a cell that has no graphemes.
    fn clear_cursor_grapheme(&mut self) {
        let pin = self.cursor_pin();
        let rac = self.pages.pin_row_and_cell(pin);
        // SAFETY: `rac.cell` belongs to the cursor page.
        if !unsafe { (*rac.cell).has_grapheme() } {
            return;
        }

        let page = self.pages.page(pin.node);
        // SAFETY: the cell belongs to this page and has graphemes.
        unsafe {
            page.clear_grapheme(rac.cell);
            page.update_row_grapheme_flag(rac.row);
        }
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

        // Scrolling moves image placements.
        self.kitty_images.mark_dirty();
        let old_pin = self.cursor_pin();
        self.pages.pin_mark_dirty(old_pin);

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
                let top = self
                    .pages
                    .pin(Point::Active(Coordinate::default()))
                    .expect("active top");
                self.clear_text_blocks(top, 0, usize::from(self.pages.cols), false);
                self.pages
                    .erase_row(Point::Active(Coordinate::default()))
                    .map_err(|_| pagelist::IncreaseCapacityError::OutOfMemory)?;
                self.set_cursor_pin(old_pin);
            }
        } else {
            self.pages
                .grow()
                .map_err(|_| pagelist::IncreaseCapacityError::OutOfMemory)?;

            let pin = self.cursor_pin();
            let pruned = pin.node != old_pin.node;
            if pruned {
                let mut pin = pin;
                pin.x = self.cursor.x;
                pin.garbage = false;
                self.set_cursor_pin(pin);
                self.cursor_page_replaced();
            } else {
                let new = self
                    .pages
                    .pin_down(pin, 1)
                    .expect("scrolling moved the cursor below the screen");
                if pin.node == new.node {
                    // The old row is already marked dirty and the new row is
                    // marked cleared below, so no page-local cursor state
                    // needs migration here.
                    self.set_cursor_pin(new);
                } else {
                    self.cursor_change_pin(new);
                }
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
        if self.cursor.y == self.pages.rows - 1 {
            return self.cursor_down_scroll();
        }
        self.cursor_mark_dirty();

        assert!(self.cursor.y < self.pages.rows - 1);

        let old_pin = self.cursor_pin();
        if let Some(after) = self.pages.pin_down(old_pin, 1) {
            self.split_text_block_rows(after);
        }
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

            // Mark dirty before the copy: if the copy splits the page, the
            // split passes the flag on to the new page.
            self.pages.page(current).dirty = true;

            let src_row = self.pages.node_rows(prev) - 1;
            let _ = self.clone_partial_row_grow_capacity(
                current,
                0,
                prev,
                src_row,
                0,
                usize::from(self.pages.cols),
            );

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

        // Scrolling moves image placements.
        self.kitty_images.mark_dirty();

        let old_pin = self.cursor_pin();
        let top = self
            .pages
            .pin_up(old_pin, limit)
            .expect("scroll region top");
        let cols = self.pages.node_cols(top.node);
        self.clear_text_blocks(top, 0, cols, false);
        if let Some(after) = self.pages.pin_down(old_pin, 1) {
            self.split_text_block_rows(after);
        }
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
        // Scrolling can move image placements.
        self.kitty_images.mark_dirty();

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
        // Scrolling moves image placements.
        self.kitty_images.mark_dirty();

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
        self.history_revision = self.history_revision.wrapping_add(1);
        // Placements anchored in the erased rows are removed first, while
        // their pins still identify those rows.
        self.kitty_images.erase_history(&mut self.pages, bl);

        match bl {
            Some(_) => self.pages.erase_history(bl),
            None => self.pages.clear_history(),
        }
        self.cursor_reload();

        // Erasing rows shifts the placements below them.
        self.kitty_images.mark_dirty();
    }

    /// Erase active rows from the top through `y` inclusive.
    pub fn erase_active(&mut self, y: CellCountInt) {
        self.pages.erase_active(y);
        self.cursor_reload();

        // Erasing rows shifts or removes placements.
        self.kitty_images.mark_dirty();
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
                    let pin = Pin {
                        y: y as CellCountInt,
                        ..Pin::new(chunk.node)
                    };
                    self.clear_text_blocks(pin, 0, self.pages.node_cols(chunk.node), true);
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
                    let pin = Pin {
                        y: y as CellCountInt,
                        ..Pin::new(chunk.node)
                    };
                    self.clear_text_blocks(pin, 0, node_cols, false);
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
        if opts.cols < self.pages.cols || opts.rows < self.pages.rows {
            self.clear_text_blocks_before_shrink(opts);
        }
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

        // Resizing moves image placements.
        self.kitty_images.mark_dirty();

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

    fn clear_text_blocks_before_shrink(&mut self, opts: Resize) {
        let top = self.pages.get_top_left(Tag::Screen);
        let mut rows = self.pages.pin_row_iterator(top, Direction::RightDown, None);
        while let Some(pin) = rows.next(&self.pages) {
            let width = self.pages.node_cols(pin.node);
            if !self
                .pages
                .pin_cells(pin, CellSubset::All)
                .iter()
                .any(|cell| cell.text_block().is_some())
            {
                continue;
            }
            for x in 0..width {
                let Some(block) = self.pages.pin_cells(pin, CellSubset::All)[x].text_block() else {
                    continue;
                };
                // Reflow can move a block that still fits to another row. A
                // non-reflow shrink that cuts the block horizontally discards
                // it, as does any block larger than the new screen.
                let cut_by_shrink =
                    !opts.reflow && x + usize::from(block.columns()) > usize::from(opts.cols);
                if cut_by_shrink
                    || usize::from(block.columns()) > usize::from(opts.cols)
                    || u16::from(block.scale) > opts.rows
                {
                    self.clear_text_blocks(pin, x, x + 1, false);
                }
            }
        }
    }

    // ---------------------------------------------------------------------
    // Cursor save/restore helpers
    // ---------------------------------------------------------------------

    /// Save the cursor state into `saved_cursor`.
    pub const fn save_cursor(&mut self, origin: bool) {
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
    /// This mirrors upstream `dumpStringAlloc` by formatting a non-rectangle
    /// selection over the region with trimming disabled, so trailing spaces on
    /// rows with text are preserved while trailing blank rows are omitted.
    /// When `unwrap` is false every physical row is emitted on its own line;
    /// when true, soft-wrapped rows are joined.
    pub fn dump_string_all(&mut self, location: Tag, unwrap: bool) -> String {
        let tl = self.pages.get_top_left(location);
        let Some(br) = self.pages.get_bottom_right(location) else {
            return String::new();
        };
        self.dump_range(tl, br, unwrap)
    }

    pub(crate) fn dump_range(&mut self, tl: Pin, br: Pin, unwrap: bool) -> String {
        self.format_selection(Selection::init(tl, br, false), false, unwrap)
    }

    pub(crate) fn format_selection(&mut self, sel: Selection, trim: bool, unwrap: bool) -> String {
        let mut out = String::new();
        let mut formatter = formatter::ScreenFormatter::new(
            &mut self.pages,
            formatter::Options {
                emit: formatter::Format::Plain,
                unwrap,
                trim,
                codepoint_map: Vec::new(),
            },
        );
        formatter.content = formatter::Content::Selection(Some(sel));
        formatter.format(&mut out);
        out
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

/// True when a run writer can replace a cell in place: narrow text without
/// grapheme data, hyperlink state, or text-block metadata.
fn is_plain_cell(cell: Cell) -> bool {
    cell.wide() == Wide::Narrow
        && !cell.is_text_block()
        && !cell.has_grapheme()
        && !cell.is_hyperlink()
}

/// Bits that must match for a run writer to replace a cell without scalar
/// cleanup: the old cell must be plain, narrow, unlinked, and in the target
/// style. The target style's bits come from the writer's template.
const RUN_CHECK_MASK: u64 = Cell::MASK_CONTENT_TAG
    | Cell::MASK_WIDE
    | Cell::MASK_HYPERLINK
    | Cell::MASK_STYLE_ID
    | Cell::MASK_TEXT_BLOCK;

/// Account for one cell whose style changes from `old` to `new`.
///
/// Adjacent cells with the same old style accumulate in `run`, so their
/// references move in one update when the run ends or the style changes.
fn track_style_change(
    page: &mut Page,
    old: style::Id,
    new: style::Id,
    run: &mut Option<(style::Id, CellCountInt)>,
) {
    if old == new {
        if let Some((run_style, run_len)) = run.take() {
            move_style_refs(page, run_style, new, run_len);
        }
        return;
    }
    match *run {
        Some((run_style, run_len)) if run_style == old => {
            *run = Some((run_style, run_len + 1));
        }
        Some((run_style, run_len)) => {
            move_style_refs(page, run_style, new, run_len);
            *run = Some((old, 1));
        }
        None => *run = Some((old, 1)),
    }
}

/// Move a run's style references from `old` to `new` in one update.
///
/// `n` is the number of cells that each held one reference to `old` and now
/// hold one to `new`. The default style holds no reference, matching
/// [`Screen::write_cell`].
fn move_style_refs(page: &mut Page, old: style::Id, new: style::Id, n: CellCountInt) {
    debug_assert!(n > 0);
    let mem = page.memory;
    // SAFETY: both IDs are interned by this page and every cell in the run
    // held one reference to `old`.
    unsafe {
        if old != style::DEFAULT_ID {
            page.styles.release_multiple(mem, old, n);
        }
        if new != style::DEFAULT_ID {
            page.styles.use_multiple(mem, new, n);
        }
    }
}

// -------------------------------------------------------------------------
// Deferred upstream APIs
// -------------------------------------------------------------------------
//
// The following upstream items are intentionally not present. They must be
// added when their dependencies are ported; none of them is stubbed.
//
// - `dumpString` (the writer-based entry point) and the styled formatter
//   output (`vt`/`html`), plus the `StringMap` regex search iterator, which
//   needs a regex engine. [`Screen::dump_string_alloc`] and
//   [`Screen::dump_string_alloc_unwrapped`] use the plain formatter path.
// - `kitty_images` command execution through `Terminal` (the adapted
//   `graphics_exec` API exists; the remaining wiring belongs to `Terminal`).
// - The C ABI types and helpers (`Screen.C`, option conversions, etc.).
// - Generated Unicode width and grapheme tables. [`codepoint_width`] covers
//   ASCII, common combining/zero-width ranges, and common wide/CJK/emoji
//   ranges. Grapheme-cluster mode (2027) segmentation is likewise deferred;
//   zero-width codepoints are attached to the previous cell as grapheme data.
//
// `SelectionGesture` is deferred because it depends on `Terminal` and
// `ScreenSet`, which are not ported yet.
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

        let mut count = 0usize;
        if self.pages.pin_before(cursor_pin, click_pin) {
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
    fn resize_reflow_col_round_trip_restores_screen() {
        let mut s = screen(136, 42, Some(10_000_000));
        let mut text = String::new();
        for i in 1..=100 {
            text.push_str(&format!("L{i:02}-{}\n", "x".repeat(100)));
        }
        s.test_write_string(&text).unwrap();
        let before = s.dump_string_alloc(Tag::Screen);
        s.resize(Resize {
            cols: 68,
            rows: 42,
            reflow: true,
            pull_scrollback: true,
        })
        .unwrap();
        let narrow = s.dump_string_alloc(Tag::Screen);
        assert!(narrow.contains("L60-"));
        assert!(narrow.contains("L100-"));
        s.resize(Resize {
            cols: 136,
            rows: 42,
            reflow: true,
            pull_scrollback: true,
        })
        .unwrap();
        let after = s.dump_string_alloc(Tag::Screen);
        assert_eq!(before, after);
    }

    #[test]
    fn resize_reflow_without_scrollback_pull_keeps_history_out_of_viewport() {
        let mut s = screen(136, 42, Some(10_000_000));
        let mut text = String::new();
        for i in 1..=100 {
            text.push_str(&format!("L{i:02}-{}\n", "x".repeat(100)));
        }
        s.test_write_string(&text).unwrap();
        let before = s.dump_string_alloc(Tag::Screen);
        s.resize(Resize {
            cols: 68,
            rows: 42,
            reflow: true,
            pull_scrollback: false,
        })
        .unwrap();
        s.resize(Resize {
            cols: 136,
            rows: 42,
            reflow: true,
            pull_scrollback: false,
        })
        .unwrap();

        let viewport = s.dump_string_alloc(Tag::Viewport);
        assert!(viewport.starts_with("L80-"));
        assert!(!viewport.contains("L60-"));
        // The older rows remain available in scrollback.
        let screen = s.dump_string_alloc(Tag::Screen);
        assert!(screen.contains("L60-"));
        assert!(screen.contains("L100-"));
        assert_ne!(before, s.dump_string_alloc(Tag::Viewport));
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
        s.append_grapheme_left(1, 0x0301).unwrap();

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

    /// Returns the raw text associated with a selection.
    ///
    /// Soft-wrapped edges are unwrapped. Styles are not emitted; use a
    /// [`formatter::ScreenFormatter`] directly for styled output.
    pub fn selection_string(&mut self, opts: SelectionString) -> String {
        self.format_selection(opts.sel, opts.trim, true)
    }

    /// Returns a [`StringMap`] for a selection.
    ///
    /// The map contains the selection's raw text and a mapping from each byte
    /// to its screen location.
    pub fn selection_string_map(&mut self, opts: SelectionString) -> StringMap {
        let mut map = formatter::PinMap::default();
        let string = {
            let mut formatter = formatter::ScreenFormatter::new(
                &mut self.pages,
                formatter::Options {
                    emit: formatter::Format::Plain,
                    unwrap: true,
                    trim: opts.trim,
                    codepoint_map: Vec::new(),
                },
            );
            formatter.content = formatter::Content::Selection(Some(opts.sel));
            formatter.pin_map = Some(&mut map);
            let mut out = String::new();
            formatter.format(&mut out);
            out
        };

        StringMap { string, map }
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

/// Options for converting a selection into a string.
#[derive(Debug, Clone, Copy)]
pub struct SelectionString {
    /// The selection to convert.
    pub sel: Selection,
    /// If true, trim whitespace around the selection.
    pub trim: bool,
}

impl SelectionString {
    /// Convert `sel` with trimming enabled.
    pub const fn new(sel: Selection) -> Self {
        Self { sel, trim: true }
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
    pub const fn new(pin: Pin) -> Self {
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
        self.select_line_bounded(opts, usize::MAX)
    }

    /// Reject logical lines longer than the caller's row budget.
    pub(crate) fn select_line_bounded(
        &mut self,
        opts: SelectLine<'_>,
        max_rows: usize,
    ) -> Option<Selection> {
        let mut remaining = max_rows.checked_sub(1)?;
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
                remaining = remaining.checked_sub(1)?;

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
                remaining = remaining.checked_sub(1)?;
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
    pub const fn line_iterator(&mut self, start: Pin) -> LineIterator<'_> {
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
            crate::terminal::selection::Order::Forward,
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

#[cfg(test)]
mod tests_selection_string {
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

    fn screen_pin(s: &Screen, x: CellCountInt, y: u32) -> Pin {
        s.pages.pin(Point::Screen(Coordinate::new(x, y))).unwrap()
    }

    fn active_pin(s: &Screen, x: CellCountInt, y: u32) -> Pin {
        s.pages.pin(Point::Active(Coordinate::new(x, y))).unwrap()
    }

    fn selection(
        s: &Screen,
        start: (CellCountInt, u32),
        end: (CellCountInt, u32),
        rectangle: bool,
    ) -> Selection {
        Selection::init(
            screen_pin(s, start.0, start.1),
            screen_pin(s, end.0, end.1),
            rectangle,
        )
    }

    fn string(s: &mut Screen, sel: Selection, trim: bool) -> String {
        s.selection_string(SelectionString { sel, trim })
    }

    #[test]
    fn basic() {
        let mut s = screen(5, 3, 0);
        s.test_write_string("1ABCD\n2EFGH\n3IJKL").unwrap();

        let sel = selection(&s, (0, 1), (2, 2), false);
        assert_eq!("2EFGH\n3IJ", string(&mut s, sel, true));
    }

    #[test]
    fn start_outside_of_written_area() {
        let mut s = screen(5, 10, 0);
        s.test_write_string("1ABCD\n2EFGH\n3IJKL").unwrap();

        let sel = selection(&s, (0, 5), (2, 6), false);
        assert_eq!("", string(&mut s, sel, true));
    }

    #[test]
    fn end_outside_of_written_area() {
        let mut s = screen(5, 10, 0);
        s.test_write_string("1ABCD\n2EFGH\n3IJKL").unwrap();

        let sel = selection(&s, (0, 2), (2, 6), false);
        assert_eq!("3IJKL", string(&mut s, sel, true));
    }

    #[test]
    fn trim_space() {
        let mut s = screen(5, 3, 0);
        s.test_write_string("1AB  \n2EFGH\n3IJKL").unwrap();

        let sel = selection(&s, (0, 0), (2, 1), false);
        assert_eq!("1AB\n2EF", string(&mut s, sel, true));
        assert_eq!("1AB  \n2EF", string(&mut s, sel, false));
    }

    #[test]
    fn trim_empty_line() {
        let mut s = screen(5, 5, 0);
        s.test_write_string("1AB  \n\n2EFGH\n3IJKL").unwrap();

        let sel = selection(&s, (0, 0), (2, 2), false);
        assert_eq!("1AB\n\n2EF", string(&mut s, sel, true));
        assert_eq!("1AB  \n\n2EF", string(&mut s, sel, false));
    }

    #[test]
    fn soft_wrap() {
        let mut s = screen(5, 3, 0);
        s.test_write_string("1ABCD2EFGH3IJKL").unwrap();

        let sel = selection(&s, (0, 1), (2, 2), false);
        assert_eq!("2EFGH3IJ", string(&mut s, sel, true));
    }

    #[test]
    fn wide_char() {
        let mut s = screen(5, 3, 0);
        let text = "1A\u{26A1}";
        s.test_write_string(text).unwrap();

        let sel = selection(&s, (0, 0), (3, 0), false);
        assert_eq!(text, string(&mut s, sel, true));

        let sel = selection(&s, (0, 0), (2, 0), false);
        assert_eq!(text, string(&mut s, sel, true));

        let sel = selection(&s, (3, 0), (3, 0), false);
        assert_eq!("\u{26A1}", string(&mut s, sel, true));
    }

    #[test]
    fn wide_char_with_header() {
        let mut s = screen(5, 3, 0);
        let text = "1ABC\u{26A1}";
        s.test_write_string(text).unwrap();

        let sel = selection(&s, (0, 0), (4, 0), false);
        assert_eq!(text, string(&mut s, sel, true));
    }

    // https://github.com/mitchellh/ghostty/issues/289
    #[test]
    fn empty_with_soft_wrap() {
        let mut s = screen(5, 2, 0);

        s.test_write_string("\u{1F468}").unwrap();
        s.test_write_string("      ").unwrap();

        let sel = selection(&s, (1, 0), (2, 0), false);
        assert_eq!("\u{1F468}", string(&mut s, sel, true));
    }

    #[test]
    fn with_zero_width_joiner() {
        let mut s = screen(10, 1, 0);
        let text = "\u{1F468}\u{200D}";
        s.test_write_string(text).unwrap();

        // Integrity check.
        {
            let pin = screen_pin(&s, 0, 0);
            let rac = s.pages.pin_row_and_cell(pin);
            let cell = unsafe { &*rac.cell };
            assert_eq!(0x1F468, cell.codepoint());
            assert_eq!(page::Wide::Wide, cell.wide());
            let cps = unsafe { s.pages.page(pin.node).lookup_grapheme(cell) }.unwrap();
            assert_eq!(1, cps.len());
        }

        let sel = selection(&s, (0, 0), (1, 0), false);
        assert_eq!(text, string(&mut s, sel, true));
    }

    #[test]
    fn rectangle_basic() {
        let mut s = screen(30, 5, 0);
        let text = "Lorem ipsum dolor\nsit amet, consectetur\nadipiscing elit, sed do\neiusmod tempor incididunt\nut labore et dolore";
        s.test_write_string(text).unwrap();

        let sel = selection(&s, (2, 1), (6, 3), true);
        let expected = "t ame\nipisc\nusmod";
        assert_eq!(expected, string(&mut s, sel, true));
    }

    #[test]
    fn rectangle_with_eol() {
        let mut s = screen(30, 5, 0);
        let text = "Lorem ipsum dolor\nsit amet, consectetur\nadipiscing elit, sed do\neiusmod tempor incididunt\nut labore et dolore";
        s.test_write_string(text).unwrap();

        let sel = selection(&s, (12, 0), (26, 4), true);
        let expected = "dolor\nnsectetur\nlit, sed do\nor incididunt\n dolore";
        assert_eq!(expected, string(&mut s, sel, true));
    }

    #[test]
    fn rectangle_more_complex_with_breaks() {
        let mut s = screen(30, 8, 0);
        let text = "Lorem ipsum dolor\nsit amet, consectetur\nadipiscing elit, sed do\neiusmod tempor incididunt\nut labore et dolore\n\nmagna aliqua. Ut enim\nad minim veniam, quis";
        s.test_write_string(text).unwrap();

        let sel = selection(&s, (11, 2), (26, 7), true);
        let expected = "elit, sed do\npor incididunt\nt dolore\n\na. Ut enim\nniam, quis";
        assert_eq!(expected, string(&mut s, sel, true));
    }

    #[test]
    fn multi_page() {
        let mut s = screen(10, 3, 2048);

        let first_page_size = s.pages.node_rows(s.pages.first().unwrap());
        for _ in 0..first_page_size - 1 {
            s.test_write_string("\n").unwrap();
        }
        s.test_write_string("123456789\n!@#$%^&*(\n123456789")
            .unwrap();

        let sel = Selection::init(active_pin(&s, 0, 0), active_pin(&s, 2, 2), false);
        assert_eq!("123456789\n!@#$%^&*(\n123", string(&mut s, sel, true));
    }

    #[test]
    fn line_iterator() {
        let mut s = screen(5, 5, 0);
        s.test_write_string("1ABCD\n2EFGH").unwrap();

        let start = s.pages.pin(Point::Viewport(Coordinate::default())).unwrap();
        let (first, second) = {
            let mut iter = s.line_iterator(start);
            (iter.next().unwrap(), iter.next().unwrap())
        };
        assert_eq!("1ABCD", string(&mut s, first, false));
        assert_eq!("2EFGH", string(&mut s, second, false));
    }

    #[test]
    fn line_iterator_soft_wrap() {
        let mut s = screen(5, 5, 0);
        s.test_write_string("1ABCD2EFGH\n3ABCD").unwrap();

        let start = s.pages.pin(Point::Viewport(Coordinate::default())).unwrap();
        let (first, second) = {
            let mut iter = s.line_iterator(start);
            (iter.next().unwrap(), iter.next().unwrap())
        };
        assert_eq!("1ABCD2EFGH", string(&mut s, first, false));
        assert_eq!("3ABCD", string(&mut s, second, false));
    }
}

#[cfg(test)]
mod tests_clone_selection {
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

    fn bounds(s: &Screen, sel: Selection) -> ((CellCountInt, u32), (CellCountInt, u32)) {
        let p = |pin| match s.pages.point_from_pin(Tag::Active, pin).unwrap() {
            Point::Active(c) => (c.x, c.y),
            _ => panic!("active point"),
        };
        (p(sel.start(&s.pages)), p(sel.end(&s.pages)))
    }

    #[test]
    fn clone_contains_full_selection() {
        let mut s = screen(5, 3, 1);
        s.test_write_string("1ABCD\n2EFGH\n3IJKL").unwrap();

        s.select(Some(Selection::init(
            active(&s, 0, 1),
            active(&s, s.pages.cols - 1, 1),
            false,
        )));

        let s2 = s
            .clone_region(Point::Active(Coordinate::default()), None)
            .unwrap();

        let sel = s2.selection.expect("selection preserved");
        assert_eq!(((0, 1), (s2.pages.cols - 1, 1)), bounds(&s2, sel));
    }

    #[test]
    fn clone_contains_none_of_selection() {
        let mut s = screen(5, 3, 1);
        s.test_write_string("1ABCD\n2EFGH\n3IJKL").unwrap();

        s.select(Some(Selection::init(
            active(&s, 0, 0),
            active(&s, s.pages.cols - 1, 0),
            false,
        )));

        let s2 = s
            .clone_region(Point::Active(Coordinate::new(0, 1)), None)
            .unwrap();
        assert!(s2.selection.is_none());
    }

    #[test]
    fn clone_contains_selection_start_cutoff() {
        let mut s = screen(5, 3, 1);
        s.test_write_string("1ABCD\n2EFGH\n3IJKL").unwrap();

        s.select(Some(Selection::init(
            active(&s, 0, 0),
            active(&s, s.pages.cols - 1, 1),
            false,
        )));

        let s2 = s
            .clone_region(Point::Active(Coordinate::new(0, 1)), None)
            .unwrap();

        let sel = s2.selection.expect("selection preserved");
        assert_eq!(((0, 0), (s2.pages.cols - 1, 0)), bounds(&s2, sel));
    }

    #[test]
    fn clone_contains_selection_end_cutoff() {
        let mut s = screen(5, 3, 1);
        s.test_write_string("1ABCD\n2EFGH\n3IJKL").unwrap();

        s.select(Some(Selection::init(
            active(&s, 0, 1),
            active(&s, 2, 2),
            false,
        )));

        let s2 = s
            .clone_region(
                Point::Active(Coordinate::default()),
                Some(Point::Active(Coordinate::new(0, 1))),
            )
            .unwrap();

        let sel = s2.selection.expect("selection preserved");
        assert_eq!(((0, 1), (s2.pages.cols - 1, 2)), bounds(&s2, sel));
    }

    #[test]
    fn clone_contains_selection_end_cutoff_reversed() {
        let mut s = screen(5, 3, 1);
        s.test_write_string("1ABCD\n2EFGH\n3IJKL").unwrap();

        s.select(Some(Selection::init(
            active(&s, 2, 2),
            active(&s, 0, 1),
            false,
        )));

        let s2 = s
            .clone_region(
                Point::Active(Coordinate::default()),
                Some(Point::Active(Coordinate::new(0, 1))),
            )
            .unwrap();

        let sel = s2.selection.expect("selection preserved");
        assert_eq!(((0, 1), (s2.pages.cols - 1, 2)), bounds(&s2, sel));
    }

    #[test]
    fn clone_contains_subset_of_selection() {
        let mut s = screen(5, 4, 1);
        s.test_write_string("1ABCD\n2EFGH\n3IJKL\n4ABCD").unwrap();

        s.select(Some(Selection::init(
            active(&s, 0, 0),
            active(&s, 0, 3),
            false,
        )));

        let s2 = s
            .clone_region(
                Point::Active(Coordinate::new(0, 1)),
                Some(Point::Active(Coordinate::new(0, 2))),
            )
            .unwrap();

        let sel = s2.selection.expect("selection preserved");
        assert_eq!(((0, 0), (s2.pages.cols - 1, 3)), bounds(&s2, sel));
    }

    #[test]
    fn clone_clamps_clipped_selections_to_mixed_width_pages() {
        let mut s = screen(4, 3, 0);

        let first = s.pages.first().unwrap();
        s.pages.split(Pin::at(first, 0, 2)).unwrap();
        s.pages.split(Pin::at(first, 0, 1)).unwrap();
        let middle = s.pages.node(first).next().unwrap();
        let last = s.pages.node(middle).next().unwrap();
        s.pages.page(middle).size.cols = 2;

        s.select(Some(Selection::init(
            Pin::at(first, 0, 0),
            Pin::at(last, 3, 0),
            false,
        )));
        let linear = s
            .clone_region(
                Point::Screen(Coordinate::default()),
                Some(Point::Screen(Coordinate::new(0, 1))),
            )
            .unwrap();
        assert_eq!(
            1,
            linear
                .selection
                .expect("linear selection")
                .end(&linear.pages)
                .x
        );

        s.select(Some(Selection::init(
            Pin::at(first, 3, 0),
            Pin::at(last, 3, 0),
            true,
        )));
        let rectangle = s
            .clone_region(Point::Screen(Coordinate::new(0, 1)), None)
            .unwrap();
        assert_eq!(
            1,
            rectangle
                .selection
                .expect("rectangle selection")
                .start(&rectangle.pages)
                .x
        );
    }

    #[test]
    fn clone_contains_subset_of_rectangle_selection() {
        let mut s = screen(5, 4, 1);
        s.test_write_string("1ABCD\n2EFGH\n3IJKL\n4ABCD").unwrap();

        s.select(Some(Selection::init(
            active(&s, 1, 0),
            active(&s, 3, 3),
            true,
        )));

        let s2 = s
            .clone_region(
                Point::Active(Coordinate::new(0, 1)),
                Some(Point::Active(Coordinate::new(0, 2))),
            )
            .unwrap();

        let sel = s2.selection.expect("selection preserved");
        assert_eq!(((1, 0), (3, 3)), bounds(&s2, sel));
    }
}

#[cfg(test)]
mod tests_selection_lines_semantic {
    use super::*;
    use crate::terminal::osc::semantic_prompt::PromptKind;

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

    fn bounds(s: &Screen, sel: Selection) -> ((CellCountInt, u32), (CellCountInt, u32)) {
        let p = |pin| match s.pages.point_from_pin(Tag::Screen, pin).unwrap() {
            Point::Screen(c) => (c.x, c.y),
            _ => panic!("screen point"),
        };
        (p(sel.start(&s.pages)), p(sel.end(&s.pages)))
    }

    fn active_bounds(s: &Screen, sel: Selection) -> ((CellCountInt, u32), (CellCountInt, u32)) {
        let p = |pin| match s.pages.point_from_pin(Tag::Active, pin).unwrap() {
            Point::Active(c) => (c.x, c.y),
            _ => panic!("active point"),
        };
        (p(sel.start(&s.pages)), p(sel.end(&s.pages)))
    }

    fn prompt(s: &mut Screen) {
        s.cursor_set_semantic_content(SemanticContentUpdate::Prompt(PromptKind::Initial));
    }

    fn output(s: &mut Screen) {
        s.cursor_set_semantic_content(SemanticContentUpdate::Output);
    }

    fn input(s: &mut Screen) {
        s.cursor_set_semantic_content(SemanticContentUpdate::Input(SemanticClear::Explicit));
    }

    #[test]
    fn select_line_across_soft_wrap_ignores_blank_lines() {
        let mut s = screen(5, 10, 0);
        s.test_write_string(" 12 34012             \n 123").unwrap();

        for (x, y) in [(1, 0), (1, 1), (3, 0)] {
            let sel = s.select_line(SelectLine::new(active(&s, x, y))).unwrap();
            assert_eq!(((1, 0), (3, 1)), bounds(&s, sel), "x={x} y={y}");
        }
    }

    #[test]
    fn select_line_disabled_whitespace_trimming() {
        let mut s = screen(5, 10, 0);
        s.test_write_string(" 12 34012   \n 123").unwrap();

        let sel = s
            .select_line(SelectLine {
                pin: active(&s, 1, 0),
                whitespace: None,
                semantic_prompt_boundary: true,
            })
            .unwrap();
        assert_eq!(((0, 0), (4, 2)), bounds(&s, sel));

        let sel = s
            .select_line(SelectLine {
                pin: active(&s, 1, 3),
                whitespace: None,
                semantic_prompt_boundary: true,
            })
            .unwrap();
        assert_eq!(((0, 3), (4, 3)), bounds(&s, sel));
    }

    #[test]
    fn select_line_with_scrollback() {
        let mut s = screen(2, 3, 5);
        s.test_write_string("1A\n2B\n3C\n4D\n5E").unwrap();

        let sel = s.select_line(SelectLine::new(active(&s, 0, 0))).unwrap();
        assert_eq!(((0, 0), (1, 0)), active_bounds(&s, sel));

        let sel = s.select_line(SelectLine::new(active(&s, 0, 2))).unwrap();
        assert_eq!(((0, 2), (1, 2)), active_bounds(&s, sel));
    }

    // https://github.com/mitchellh/ghostty/issues/1329
    #[test]
    fn select_line_semantic_prompt_boundary() {
        let mut s = screen(5, 10, 0);
        s.test_write_string("ABCDE\n").unwrap();
        prompt(&mut s);
        s.test_write_string("A    ").unwrap();
        output(&mut s);
        s.test_write_string("> ").unwrap();

        assert_eq!("ABCDE\nA    \n> ", s.dump_string_alloc(Tag::Screen));

        let sel = s.select_line(SelectLine::new(active(&s, 1, 1))).unwrap();
        assert_eq!(
            "A",
            s.selection_string(SelectionString { sel, trim: false })
        );

        let sel = s.select_line(SelectLine::new(active(&s, 1, 2))).unwrap();
        assert_eq!(((0, 2), (0, 2)), active_bounds(&s, sel));
    }

    #[test]
    fn select_line_semantic_boundary_around_unwritten_cells() {
        let mut s = screen(5, 1, 0);

        prompt(&mut s);
        s.test_write_string("x").unwrap();
        s.cursor_right(2);
        s.test_write_string("m").unwrap();

        for x in 1..3 {
            let pin = active(&s, x, 0);
            assert!(s.select_line(SelectLine::new(pin)).is_none(), "x={x}");
        }
    }

    #[test]
    fn select_line_semantic_prompt_to_input_boundary() {
        let mut s = screen(10, 5, 0);

        prompt(&mut s);
        s.test_write_string("$>").unwrap();
        input(&mut s);
        s.test_write_string("command").unwrap();

        let sel = s.select_line(SelectLine::new(active(&s, 0, 0))).unwrap();
        assert_eq!(((0, 0), (1, 0)), active_bounds(&s, sel));

        let sel = s.select_line(SelectLine::new(active(&s, 5, 0))).unwrap();
        assert_eq!(((2, 0), (8, 0)), active_bounds(&s, sel));
    }

    #[test]
    fn select_line_semantic_input_to_output_boundary() {
        let mut s = screen(10, 5, 0);

        input(&mut s);
        s.test_write_string("ls -la\n").unwrap();
        output(&mut s);
        s.test_write_string("file.txt").unwrap();

        let sel = s.select_line(SelectLine::new(active(&s, 2, 0))).unwrap();
        assert_eq!(
            "ls -la",
            s.selection_string(SelectionString { sel, trim: false })
        );

        let sel = s.select_line(SelectLine::new(active(&s, 2, 1))).unwrap();
        assert_eq!(
            "file.txt",
            s.selection_string(SelectionString { sel, trim: false })
        );
    }

    #[test]
    fn select_line_semantic_mid_row_boundary() {
        let mut s = screen(10, 5, 0);

        output(&mut s);
        s.test_write_string("out").unwrap();
        prompt(&mut s);
        s.test_write_string("$>").unwrap();
        input(&mut s);
        s.test_write_string("cmd").unwrap();

        let sel = s.select_line(SelectLine::new(active(&s, 1, 0))).unwrap();
        assert_eq!(((0, 0), (2, 0)), active_bounds(&s, sel));

        let sel = s.select_line(SelectLine::new(active(&s, 3, 0))).unwrap();
        assert_eq!(((3, 0), (4, 0)), active_bounds(&s, sel));

        let sel = s.select_line(SelectLine::new(active(&s, 6, 0))).unwrap();
        assert_eq!(((5, 0), (7, 0)), active_bounds(&s, sel));
    }

    #[test]
    fn select_line_semantic_boundary_soft_wrap_with_mid_row_transition() {
        let mut s = screen(5, 5, 0);

        prompt(&mut s);
        s.test_write_string("$ ").unwrap();
        input(&mut s);
        s.test_write_string("cmd12").unwrap();
        output(&mut s);
        s.test_write_string("out").unwrap();

        assert_eq!("$ cmd\n12out", s.dump_string_alloc(Tag::Screen));

        let sel = s.select_line(SelectLine::new(active(&s, 3, 0))).unwrap();
        assert_eq!(
            "cmd12",
            s.selection_string(SelectionString { sel, trim: false })
        );

        let sel = s.select_line(SelectLine::new(active(&s, 0, 1))).unwrap();
        assert_eq!(
            "cmd12",
            s.selection_string(SelectionString { sel, trim: false })
        );

        let sel = s.select_line(SelectLine::new(active(&s, 3, 1))).unwrap();
        assert_eq!(
            "out",
            s.selection_string(SelectionString { sel, trim: false })
        );
    }

    #[test]
    fn select_line_semantic_boundary_disabled() {
        let mut s = screen(10, 5, 0);

        prompt(&mut s);
        s.test_write_string("$ ").unwrap();
        input(&mut s);
        s.test_write_string("command").unwrap();

        let sel = s
            .select_line(SelectLine {
                pin: active(&s, 0, 0),
                whitespace: Some(&crate::terminal::selection_codepoints::DEFAULT_LINE_WHITESPACE),
                semantic_prompt_boundary: false,
            })
            .unwrap();
        assert_eq!(
            "$ command",
            s.selection_string(SelectionString { sel, trim: false })
        );
    }

    #[test]
    fn select_line_semantic_boundary_first_cell_of_row() {
        let mut s = screen(5, 5, 0);

        input(&mut s);
        s.test_write_string("12345").unwrap();
        output(&mut s);
        s.test_write_string("ABCDE").unwrap();

        {
            let pin = active(&s, 0, 0);
            let rac = s.pages.pin_row_and_cell(pin);
            assert!(unsafe { (*rac.row).wrap() });
        }

        let sel = s.select_line(SelectLine::new(active(&s, 2, 0))).unwrap();
        assert_eq!(((0, 0), (4, 0)), active_bounds(&s, sel));

        let sel = s.select_line(SelectLine::new(active(&s, 2, 1))).unwrap();
        assert_eq!(((0, 1), (4, 1)), active_bounds(&s, sel));
    }

    #[test]
    fn select_line_semantic_boundary_across_mixed_width_pages() {
        let mut s = screen(4, 2, 0);

        input(&mut s);
        s.test_write_string("ABCD").unwrap();
        output(&mut s);
        s.test_write_string("E").unwrap();

        let first = s.pages.first().unwrap();
        s.pages.split(Pin::at(first, 0, 1)).unwrap();
        let second = s.pages.node(first).next().unwrap();
        s.pages.page(first).size.cols = 2;
        s.pages.pause_integrity_checks(true);

        assert_eq!(2, s.pages.node_cols(first));
        assert_eq!(4, s.pages.node_cols(second));

        let sel = s
            .select_line(SelectLine::new(Pin::at(first, 1, 0)))
            .unwrap();
        assert!(Pin::at(first, 0, 0).eql(sel.start(&s.pages)));
        assert!(Pin::at(first, 1, 0).eql(sel.end(&s.pages)));

        s.pages.pause_integrity_checks(false);
    }

    #[test]
    fn select_line_semantic_all_same_content() {
        let mut s = screen(5, 5, 0);

        prompt(&mut s);
        s.test_write_string("prompt text").unwrap();

        assert_eq!("promp\nt tex\nt", s.dump_string_alloc(Tag::Screen));

        let sel = s.select_line(SelectLine::new(active(&s, 2, 1))).unwrap();
        assert_eq!(
            "prompt text",
            s.selection_string(SelectionString { sel, trim: false })
        );
    }
}

#[cfg(test)]
mod tests_selection_scroll_region {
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

    #[test]
    fn cursor_scroll_region_up_moves_selection() {
        let mut s = screen(5, 5);
        s.test_write_string("1ABCD\n2EFGH\n3IJKL\n4MNOP\n5QRST")
            .unwrap();

        s.select(Some(Selection::init(
            active(&s, 0, 1),
            active(&s, s.pages.cols - 1, 1),
            false,
        )));

        s.cursor_absolute(0, 2);
        s.cursor_scroll_region_up(2).unwrap();

        {
            let sel = s.selection.expect("selection preserved");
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

        assert_eq!(
            "2EFGH\n3IJKL\n\n4MNOP\n5QRST",
            s.dump_string_alloc(Tag::Viewport)
        );
    }
}

#[cfg(test)]
mod tests_selection_words_more {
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

    fn bounds(s: &Screen, sel: Selection) -> ((CellCountInt, u32), (CellCountInt, u32)) {
        let p = |pin| match s.pages.point_from_pin(Tag::Screen, pin).unwrap() {
            Point::Screen(c) => (c.x, c.y),
            _ => panic!("screen point"),
        };
        (p(sel.start(&s.pages)), p(sel.end(&s.pages)))
    }

    #[test]
    fn select_word_at_hard_line_breaks() {
        let cases: [(CellCountInt, &str); 4] = [
            (5, "abcde\nfghij"),
            (5, "     \n     "),
            (1, "a\nb"),
            (1, " \n "),
        ];
        let boundaries = [0u32, u32::from(b' ')];

        for (cols, text) in cases {
            let mut s = screen(cols, 2);
            s.test_write_string(text).unwrap();

            for y in 0..2u32 {
                for x in 0..cols {
                    let sel = s.select_word(active(&s, x, y), &boundaries).unwrap();
                    assert_eq!(
                        ((0, y), (cols - 1, y)),
                        bounds(&s, sel),
                        "cols={cols} x={x} y={y}"
                    );
                }
            }
        }
    }

    #[test]
    fn select_word_across_soft_wrap_at_right_edge() {
        let mut s = screen(5, 3);
        s.test_write_string("abcdefghij\nklmno").unwrap();

        for y in 0..2u32 {
            for x in 0..5 {
                let sel = s
                    .select_word(active(&s, x, y), &[0, u32::from(b' ')])
                    .unwrap();
                assert_eq!(((0, 0), (4, 1)), bounds(&s, sel), "x={x} y={y}");
            }
        }
    }

    #[test]
    fn select_word_wide_characters() {
        struct Case {
            text: &'static str,
            cols: CellCountInt,
            boundary: &'static [u32],
            start: usize,
            end: usize,
            expected: &'static str,
        }

        const DEFAULT_BOUNDARY: &[u32] = &[0u32, b' ' as u32];
        const SPACE_BOUNDARY: &[u32] = &[b' ' as u32];
        const CHAR_BOUNDARY: &[u32] = &[0u32, '語' as u32];
        let default_boundary = DEFAULT_BOUNDARY;
        let char_boundary = CHAR_BOUNDARY;
        let cases = [
            Case {
                text: "日本語",
                cols: 10,
                boundary: default_boundary,
                start: 0,
                end: 5,
                expected: "日本語",
            },
            Case {
                text: "日本語",
                cols: 10,
                boundary: SPACE_BOUNDARY,
                start: 0,
                end: 5,
                expected: "日本語",
            },
            Case {
                text: "a日b語c",
                cols: 10,
                boundary: default_boundary,
                start: 0,
                end: 6,
                expected: "a日b語c",
            },
            Case {
                text: " 日本語 ",
                cols: 10,
                boundary: default_boundary,
                start: 1,
                end: 6,
                expected: "日本語",
            },
            Case {
                text: "日本語",
                cols: 4,
                boundary: default_boundary,
                start: 0,
                end: 5,
                expected: "日本語",
            },
            Case {
                text: "日本語",
                cols: 5,
                boundary: default_boundary,
                start: 0,
                end: 6,
                expected: "日本語",
            },
            Case {
                text: "日本\n語文",
                cols: 4,
                boundary: default_boundary,
                start: 0,
                end: 3,
                expected: "日本",
            },
            Case {
                text: "日本\n語文",
                cols: 4,
                boundary: default_boundary,
                start: 4,
                end: 7,
                expected: "語文",
            },
            Case {
                text: "a語b",
                cols: 10,
                boundary: char_boundary,
                start: 0,
                end: 0,
                expected: "a",
            },
            Case {
                text: "a語b",
                cols: 10,
                boundary: char_boundary,
                start: 1,
                end: 2,
                expected: "語",
            },
            Case {
                text: "a語b",
                cols: 10,
                boundary: char_boundary,
                start: 3,
                end: 3,
                expected: "b",
            },
            Case {
                text: "abcd語ef",
                cols: 5,
                boundary: char_boundary,
                start: 0,
                end: 3,
                expected: "abcd",
            },
            Case {
                text: "abcd語ef",
                cols: 5,
                boundary: char_boundary,
                start: 4,
                end: 6,
                expected: "語",
            },
            Case {
                text: "abcd語ef",
                cols: 5,
                boundary: char_boundary,
                start: 7,
                end: 8,
                expected: "ef",
            },
        ];

        for case in cases {
            let mut s = screen(case.cols, 4);
            s.test_write_string(case.text).unwrap();

            for offset in case.start..=case.end {
                let x = (offset % usize::from(case.cols)) as CellCountInt;
                let y = (offset / usize::from(case.cols)) as u32;
                let sel = s
                    .select_word(active(&s, x, y), case.boundary)
                    .unwrap_or_else(|| panic!("no selection for {} offset {offset}", case.text));
                let start_x = (case.start % usize::from(case.cols)) as CellCountInt;
                let start_y = (case.start / usize::from(case.cols)) as u32;
                let end_x = (case.end % usize::from(case.cols)) as CellCountInt;
                let end_y = (case.end / usize::from(case.cols)) as u32;
                assert_eq!(
                    ((start_x, start_y), (end_x, end_y)),
                    bounds(&s, sel),
                    "text={} offset={offset}",
                    case.text
                );
                assert_eq!(
                    case.expected,
                    s.selection_string(SelectionString::new(sel)),
                    "text={} offset={offset}",
                    case.text
                );
            }
        }
    }

    #[test]
    fn select_word_across_soft_wrap() {
        let mut s = screen(5, 10);
        s.test_write_string(" 1234012\n 123").unwrap();

        assert_eq!(" 1234\n012\n 123", s.dump_string_alloc(Tag::Screen));

        for (x, y) in [(1, 0), (1, 1), (3, 0)] {
            let sel = s
                .select_word(active(&s, x, y), &DEFAULT_WORD_BOUNDARIES)
                .unwrap();
            assert_eq!(((1, 0), (2, 1)), bounds(&s, sel), "x={x} y={y}");
        }
    }

    #[test]
    fn select_word_whitespace_across_soft_wrap() {
        let mut s = screen(5, 10);
        s.test_write_string("1       1\n 123").unwrap();

        for (x, y) in [(1, 0), (1, 1), (3, 0)] {
            let sel = s
                .select_word(active(&s, x, y), &DEFAULT_WORD_BOUNDARIES)
                .unwrap();
            assert_eq!(((1, 0), (2, 1)), bounds(&s, sel), "x={x} y={y}");
        }
    }

    #[test]
    fn select_word_with_character_boundary() {
        let boundaries: &[(char, char)] = &[
            ('\'', '\''),
            ('"', '"'),
            ('│', '│'),
            ('`', '`'),
            ('|', '|'),
            (':', ':'),
            (';', ';'),
            (',', ','),
            ('(', '('),
            (')', ')'),
            ('[', '['),
            (']', ']'),
            ('{', '{'),
            ('}', '}'),
            ('<', '<'),
            ('>', '>'),
            ('$', '$'),
        ];

        for (left, right) in boundaries {
            let mut s = screen(20, 10);
            let text = format!(" {left}abc{right} \n123");
            s.test_write_string(&text).unwrap();

            for (x, expected) in [
                (2, ((2, 0), (4, 0))),
                (4, ((2, 0), (4, 0))),
                (3, ((2, 0), (4, 0))),
                (1, ((0, 0), (1, 0))),
            ] {
                let sel = s
                    .select_word(active(&s, x, 0), &DEFAULT_WORD_BOUNDARIES)
                    .unwrap();
                assert_eq!(expected, bounds(&s, sel), "text={text:?} x={x}");
            }
        }
    }

    #[test]
    fn select_line_does_not_join_lines_across_a_recycled_row() {
        let mut s = screen(6, 5);
        s.test_write_string("AAAAAAA").unwrap();

        s.cursor_absolute(0, 2);
        s.cursor_scroll_region_up(2).unwrap();

        s.cursor_absolute(0, 2);
        s.test_write_string("world").unwrap();
        s.cursor_absolute(0, 3);
        s.test_write_string("hello").unwrap();

        let sel = s.select_line(SelectLine::new(active(&s, 0, 2))).unwrap();
        assert_eq!(
            "world",
            s.selection_string(SelectionString { sel, trim: false })
        );
    }
}
