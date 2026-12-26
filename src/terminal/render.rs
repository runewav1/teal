//! State required to render a terminal screen.
//!
//! This is a port of `src/terminal/render.zig`. The render state captures the
//! viewport (optionally with overscan rows), the cursor, the colors, the active
//! selection, highlights, and Kitty graphics placements, and tracks what
//! changed since the previous update so a renderer can avoid redrawing the
//! whole screen.
//!
//! # Divergence from Ghostty
//!
//! - There is no allocator. Owned data lives in [`Vec`]s, so allocation is
//!   infallible (Rust aborts on allocation failure). [`RenderState::update`],
//!   [`RenderState::begin_update`], and [`RenderState::end_update`] therefore
//!   take no allocator and return `()` instead of `Allocator.Error!void`. The
//!   upstream out-of-memory retry test has no Rust equivalent and is omitted.
//! - [`RenderState::begin_update`] takes `&mut Terminal` rather than
//!   `*Terminal`. The ported [`PageList`] restores compressed pages lazily, so
//!   reading row data and clearing page dirty flags requires mutable access.
//!   This is the only signature change forced by the port; the two-phase
//!   protocol is otherwise unchanged.
//! - [`RenderState::update_highlights_flattened`] takes no allocator, and
//!   [`RenderState::link_cells`] takes `&mut PageList` because hyperlink data
//!   lives in page memory that may need to be restored.
//! - Raw cells, resolved style runs, and grapheme tails are stored separately.
//!   The per-row grapheme arena retains its capacity across rebuilds.
//! - Public types that Ghostty nests under `RenderState` are top-level here
//!   (for example [`RenderRow`] and [`RenderCell`]) because Rust has no
//!   associated structs. Field and method names are otherwise kept in
//!   snake_case, matching the rest of this port.
//! - Kitty placements are stored by tracked [`PinId`] instead of a pointer to
//!   the storage-owned pin. This avoids aliasing the storage while pages are
//!   mutated, and resolves to the same current pin.
//! - `ImagePlacement.protocol` is the [`ImageProtocol`] enum. Match
//!   [`ImageProtocol::Kitty`] to get the [`KittyPlacement`] details.
//! - The [`RenderState`] retains memory between updates, exactly like
//!   upstream. Drop (or call [`RenderState::deinit`]) to release it.

use std::collections::{HashMap, HashSet};

use super::color;
use super::cursor;
use super::highlight;
use super::kitty::graphics_render::Placement as RenderPlacement;
use super::kitty::graphics_storage::{
    CellMetrics, ImageStorage, Location, PlacementIdTag, PlacementKey,
};
use super::kitty::graphics_unicode::{self, IncompletePlacement};
use super::page::{self, Cell as PageCell, Wide};
use super::pagelist::{Direction, NodeId, PageList, Pin, PinId, PinOverflow};
use super::point::{Coordinate, Tag};
use super::screen_set;
use super::selection::Selection;
use super::size::CellCountInt;
use super::style::{self, Style};
use super::terminal::Terminal;

/// The number of rows above and below the viewport. Used both to request
/// overscan (`overscan_request`) and to report what was captured (`overscan`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Overscan {
    /// Rows above the top of the viewport.
    pub above: CellCountInt,

    /// Rows below the bottom of the viewport.
    pub below: CellCountInt,
}

impl Overscan {
    /// True if both overscan values are equal.
    pub const fn eql(self, other: Self) -> bool {
        self.above == other.above && self.below == other.below
    }
}

/// The dirty state of a render state.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Dirty {
    /// Not dirty at all. Rendering can be skipped if the prior state was
    /// already drawn.
    #[default]
    False,

    /// Some rows changed, but no global state such as colors changed.
    Partial,

    /// Global state or dimensions changed. Every row should be redrawn.
    Full,
}

/// The color state for a terminal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderColors {
    /// The effective background color.
    pub background: color::RGB,
    /// The effective foreground color.
    pub foreground: color::RGB,
    /// The cursor color, if one is configured.
    pub cursor: Option<color::RGB>,
    /// Runtime colors and fixed configured colors for selections and cursor text.
    pub selection_background: color::CellColorOverride,
    pub selection_foreground: color::CellColorOverride,
    pub cursor_text: color::CellColorOverride,
    /// The current 256-color palette.
    pub palette: color::Palette,
}

impl Default for RenderColors {
    fn default() -> Self {
        Self {
            background: color::RGB::new(0, 0, 0),
            foreground: color::RGB::new(0xFF, 0xFF, 0xFF),
            cursor: None,
            selection_background: color::CellColorOverride::Default,
            selection_foreground: color::CellColorOverride::Default,
            cursor_text: color::CellColorOverride::Default,
            palette: color::DEFAULT,
        }
    }
}

/// Cursor state captured for rendering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderCursor {
    /// The x/y position of the cursor within the active area.
    pub active: Coordinate,

    /// The x/y position of the cursor within the viewport. `None` if the
    /// cursor is not visible within the viewport.
    pub viewport: Option<CursorViewport>,

    /// Bounds of the visible cells of an OSC 66 character under the cursor,
    /// in viewport coordinates: left, top, right, bottom (exclusive).
    pub text_block: Option<[CellCountInt; 4]>,

    /// The cell at the cursor position. Managed memory must not be read
    /// through this value.
    pub cell: PageCell,

    /// The cursor's active style. Always valid, even when the cell uses the
    /// default style.
    pub style: Style,

    /// The visual style of the cursor itself, such as a block or bar.
    pub visual_style: cursor::Style,

    /// True when the cursor is detected to be at a password input.
    pub password_input: bool,

    /// Cursor visibility as determined by the terminal mode.
    pub visible: bool,

    /// Cursor blink state as determined by the terminal mode.
    pub blinking: bool,

    /// [`Terminal::cursor_positioned_by_client`] at the last update. Not part
    /// of upstream Ghostty; the cursor trail debounces on changes to it.
    pub positioned_by_client: u64,
}

impl Default for RenderCursor {
    fn default() -> Self {
        Self {
            active: Coordinate::default(),
            viewport: None,
            text_block: None,
            cell: PageCell::default(),
            style: Style::DEFAULT,
            visual_style: cursor::Style::Block,
            password_input: false,
            visible: true,
            blinking: false,
            positioned_by_client: 0,
        }
    }
}

/// The cursor position within the viewport.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CursorViewport {
    /// The x position within the viewport.
    pub x: CellCountInt,
    /// The y position within the viewport.
    pub y: CellCountInt,
    /// Whether the cursor is on the tail of a wide character. Some renderers
    /// use this to move the cursor back one cell.
    pub wide_tail: bool,
}

/// A view of one captured cell.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RenderCell<'a> {
    /// Raw copied cell data. Managed memory (hyperlinks, graphemes, and so
    /// on) is not safe to access through this value.
    pub raw: PageCell,

    /// The extra codepoints of a grapheme cluster. Empty unless the raw cell's
    /// content tag is [`page::ContentTag::CodepointGrapheme`].
    pub grapheme: &'a [u32],

    /// The resolved style for the cell. [`Style::DEFAULT`] when the cell has
    /// no style. For background-color cells the color is stored in `raw`;
    /// use [`Style::bg`] to resolve it.
    pub style: Style,
}

#[derive(Debug, Clone, Copy)]
struct GraphemeEntry {
    column: CellCountInt,
    start: u32,
}

/// A contiguous row of a sized character, including the text needed to draw
/// it when the first row of the character is outside the viewport.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderTextBlock {
    /// Columns occupied in this captured row.
    pub columns: std::ops::Range<CellCountInt>,
    /// Column and row of this span's first cell in the complete character.
    pub offset: [CellCountInt; 2],
    /// Dimensions and font scale of the complete character.
    pub layout: super::text_sizing::TextBlock,
    selected: bool,
    raw: PageCell,
    grapheme: Vec<u32>,
}

impl RenderTextBlock {
    pub fn cell(&self, style: Style) -> RenderCell<'_> {
        RenderCell {
            raw: self.raw,
            grapheme: &self.grapheme,
            style,
        }
    }

    fn continues_below(&self, other: &Self) -> bool {
        self.offset[1] + 1 == other.offset[1]
            && self.columns.start < other.columns.end
            && other.columns.start < self.columns.end
            && i32::from(self.columns.start) - i32::from(self.offset[0])
                == i32::from(other.columns.start) - i32::from(other.offset[0])
            && self.layout == other.layout
            && self.raw.codepoint() == other.raw.codepoint()
            && self.grapheme == other.grapheme
    }
}

/// One captured row.
#[derive(Debug, Clone)]
pub struct RenderRow {
    /// The page pin for this row. Copied values may be compared, but the node
    /// must not be dereferenced after the terminal changes.
    pub pin: Pin,

    /// The page generation captured with `pin`.
    pub serial: u64,

    /// The raw page row.
    pub raw: page::Row,

    /// The captured raw cells. Guaranteed to have `cols` entries.
    cells: Vec<PageCell>,
    /// Grapheme entries in column order, pointing into this row's arena.
    graphemes: Vec<GraphemeEntry>,
    codepoints: Vec<u32>,

    /// A dirty flag for the renderer. `begin_update` marks this true whenever
    /// the row changed.
    pub dirty: bool,

    /// The x range of the selection within this row.
    pub selection: Option<[CellCountInt; 2]>,

    /// The highlights within this row.
    pub highlights: Vec<RenderHighlight>,

    /// Kitty graphics placeholder runs in this row, left to right.
    pub placeholders: Vec<RenderPlaceholder>,

    pub text_blocks: Vec<RenderTextBlock>,

    /// The resolved non-default styles, ordered by column.
    applied_styles: Vec<StyleRun>,
}

impl Default for RenderRow {
    fn default() -> Self {
        Self {
            // Placeholder pin. Captured rows are always assigned a real pin
            // before they become readable.
            pin: Pin::new(NodeId(0)),
            serial: 0,
            raw: page::Row::default(),
            cells: Vec::new(),
            graphemes: Vec::new(),
            codepoints: Vec::new(),
            dirty: true,
            selection: None,
            highlights: Vec::new(),
            placeholders: Vec::new(),
            text_blocks: Vec::new(),
            applied_styles: Vec::new(),
        }
    }
}

impl RenderRow {
    pub fn text_block_selected(&self, column: CellCountInt) -> bool {
        let index = self
            .text_blocks
            .partition_point(|block| block.columns.end <= column);
        self.text_blocks
            .get(index)
            .is_some_and(|block| block.selected && block.columns.contains(&column))
    }

    /// Walk the row without searching its style runs or graphemes per cell.
    #[inline]
    pub fn cells(&self) -> impl Iterator<Item = RenderCell<'_>> {
        let mut cells = self.cells.iter().copied().enumerate();
        let mut styles = self.applied_styles.iter();
        let mut style_run = styles.next();
        let mut graphemes = self.graphemes.as_slice();
        std::iter::from_fn(move || {
            let (x, raw) = cells.next()?;
            let style = if raw.style_id() == style::DEFAULT_ID {
                Style::DEFAULT
            } else {
                while style_run.is_some_and(|run| usize::from(run.end) <= x) {
                    style_run = styles.next();
                }
                style_run
                    .filter(|run| usize::from(run.start) <= x)
                    .map_or(Style::DEFAULT, |run| run.style)
            };
            let grapheme = if raw.has_grapheme()
                && graphemes
                    .first()
                    .is_some_and(|entry| usize::from(entry.column) == x)
            {
                let result = self.grapheme_at_entry(graphemes);
                graphemes = &graphemes[1..];
                result
            } else {
                &[]
            };
            Some(RenderCell {
                raw,
                grapheme,
                style,
            })
        })
    }

    /// Read a single captured cell by column.
    pub fn cell(&self, x: usize) -> Option<RenderCell<'_>> {
        let raw = *self.cells.get(x)?;
        let style = if raw.style_id() == style::DEFAULT_ID {
            Style::DEFAULT
        } else {
            let index = self
                .applied_styles
                .partition_point(|run| usize::from(run.end) <= x);
            self.applied_styles
                .get(index)
                .filter(|run| usize::from(run.start) <= x)
                .map_or(Style::DEFAULT, |run| run.style)
        };
        let grapheme = if raw.has_grapheme() {
            self.graphemes
                .binary_search_by_key(&(x as CellCountInt), |entry| entry.column)
                .ok()
                .map_or(&[][..], |index| {
                    self.grapheme_at_entry(&self.graphemes[index..])
                })
        } else {
            &[]
        };
        Some(RenderCell {
            raw,
            grapheme,
            style,
        })
    }

    #[inline]
    fn grapheme_at_entry(&self, entries: &[GraphemeEntry]) -> &[u32] {
        let end = entries
            .get(1)
            .map_or(self.codepoints.len(), |entry| entry.start as usize);
        &self.codepoints[entries[0].start as usize..end]
    }

    /// The identity of this row, stable across updates while it remains the
    /// same terminal row.
    pub const fn id(&self) -> RowId {
        RowId {
            serial: self.serial,
            y: self.pin.y,
        }
    }
}

/// Identifies a row of terminal content across updates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RowId {
    /// The generation of the page holding the row.
    pub serial: u64,
    /// The row index within its page.
    pub y: CellCountInt,
}

impl RowId {
    /// True if both ids identify the same row.
    pub const fn eql(self, other: Self) -> bool {
        self.serial == other.serial && self.y == other.y
    }
}

/// A highlighted x range within a row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RenderHighlight {
    /// A caller-defined tag. The render state treats it as opaque.
    pub tag: u8,
    /// Start (inclusive) and end (inclusive) x coordinates.
    pub range: [CellCountInt; 2],
}

/// Whether a placeholder run has been resolved yet.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PlaceholderState {
    /// The run is new and has not been looked up yet.
    #[default]
    Stale,
    /// There is nothing to draw.
    Hidden,
    /// The run draws part of an image.
    Visible,
}

/// What a visible placeholder run draws.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PlaceholderGeometry {
    /// The generation of the image contents.
    pub image_generation: u64,
    /// The x offset within the first cell, in pixels.
    pub offset_x: u32,
    /// The y offset within the first cell, in pixels.
    pub offset_y: u32,
    /// The width to draw, in pixels.
    pub width: u32,
    /// The height to draw, in pixels.
    pub height: u32,
    /// The source x within the image, in pixels.
    pub source_x: u32,
    /// The source y within the image, in pixels.
    pub source_y: u32,
    /// The source width within the image, in pixels.
    pub source_width: u32,
    /// The source height within the image, in pixels.
    pub source_height: u32,
}

/// A run of neighboring Kitty graphics placeholder cells in one row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RenderPlaceholder {
    /// The column of the first cell.
    pub x: CellCountInt,
    /// The number of cells in the run.
    pub width: CellCountInt,

    /// The image and placement the cells ask for.
    pub image_id: u32,
    pub placement_id: u32,

    /// The row and column in the image grid shown by the first cell.
    pub row: u32,
    pub col: u32,

    /// Whether the run has been looked up, and whether it draws anything.
    pub state: PlaceholderState,

    /// The virtual placement this run shows, if known.
    pub target: Option<PlacementKey>,

    /// What to draw. Only meaningful when `state` is
    /// [`PlaceholderState::Visible`].
    pub geometry: PlaceholderGeometry,
}

impl Default for RenderPlaceholder {
    fn default() -> Self {
        Self {
            x: 0,
            width: 0,
            image_id: 0,
            placement_id: 0,
            row: 0,
            col: 0,
            state: PlaceholderState::Stale,
            target: None,
            geometry: PlaceholderGeometry::default(),
        }
    }
}

/// The image protocols a render state can find placements for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageProtocol {
    /// The Kitty graphics protocol.
    Kitty(KittyPlacement),
}

impl ImageProtocol {
    /// The Kitty placement details.
    pub const fn kitty(self) -> KittyPlacement {
        match self {
            Self::Kitty(placement) => placement,
        }
    }
}

/// Where an image is drawn relative to the terminal text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageLayer {
    /// Below the cell background colors.
    BelowBackground,
    /// Above cell backgrounds and below the text.
    BelowText,
    /// Above the text.
    AboveText,
}

/// Returns the layer an image with the given Kitty z-index is drawn in.
pub const fn image_layer_from_z(z: i32) -> ImageLayer {
    if z < i32::MIN / 2 {
        ImageLayer::BelowBackground
    } else if z < 0 {
        ImageLayer::BelowText
    } else {
        ImageLayer::AboveText
    }
}

/// Information that only applies to Kitty graphics placements.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KittyPlacement {
    /// What kind of Kitty placement this is.
    pub kind: KittyPlacementKind,
    /// The placement ID, or zero when there is not one.
    pub placement_id: u32,
}

/// The kind of a Kitty graphics placement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KittyPlacementKind {
    /// One run of placeholder cells in a single row.
    Virtual,
    /// A placement positioned relative to another placement.
    Relative,
    /// A placement at a cell on the screen.
    Fixed,
}

/// One rectangle of an image to draw.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImagePlacement {
    /// The protocol the image came from.
    pub protocol: ImageProtocol,

    /// The image ID.
    pub image_id: u32,

    /// The generation of the image contents when the placement was found.
    pub image_generation: u64,

    /// The layer and z-index used for draw ordering.
    pub layer: ImageLayer,
    pub z: i32,

    /// The top-left cell. `y` is negative for overscan rows above the
    /// viewport.
    pub x: i32,
    pub y: i32,

    /// The number of columns and rows covered.
    pub cols: u32,
    pub rows: u32,

    /// The offset within the top-left cell, in pixels.
    pub offset_x: u32,
    pub offset_y: u32,

    /// The size to draw, in pixels.
    pub width: u32,
    pub height: u32,

    /// The source rectangle within the image, in pixels.
    pub source_x: u32,
    pub source_y: u32,
    pub source_width: u32,
    pub source_height: u32,
}

/// Decoded pixels of an image generation referenced by the render snapshot.
#[derive(Clone)]
pub struct ImagePixels {
    pub width: u32,
    pub height: u32,
    pub format: super::kitty::graphics_command::Format,
    pub data: bytes::Bytes,
}

/// Iterates over the image placements found by the last update.
///
/// Placeholder runs are returned first, top to bottom, followed by fixed and
/// relative placements. The order is not the draw order; sort by
/// [`ImagePlacement::layer`] and then [`ImagePlacement::z`].
pub struct ImagePlacementIterator<'a> {
    rows: &'a [RenderRow],
    viewport_y_base: isize,
    placed: &'a [ImagePlacement],
    y: usize,
    i: usize,
}

impl Iterator for ImagePlacementIterator<'_> {
    type Item = ImagePlacement;

    fn next(&mut self) -> Option<ImagePlacement> {
        while self.y < self.rows.len() {
            let runs = &self.rows[self.y].placeholders;
            while self.i < runs.len() {
                let run = &runs[self.i];
                self.i += 1;
                if run.state != PlaceholderState::Visible {
                    continue;
                }
                let g = run.geometry;
                return Some(ImagePlacement {
                    protocol: ImageProtocol::Kitty(KittyPlacement {
                        kind: KittyPlacementKind::Virtual,
                        placement_id: run.placement_id,
                    }),
                    image_id: run.image_id,
                    image_generation: g.image_generation,
                    layer: ImageLayer::BelowText,
                    z: -1,
                    x: i32::from(run.x),
                    y: self.viewport_y_base as i32 + self.y as i32,
                    cols: u32::from(run.width),
                    rows: 1,
                    offset_x: g.offset_x,
                    offset_y: g.offset_y,
                    width: g.width,
                    height: g.height,
                    source_x: g.source_x,
                    source_y: g.source_y,
                    source_width: g.source_width,
                    source_height: g.source_height,
                });
            }
            self.y += 1;
            self.i = 0;
        }

        let idx = self.i;
        let placement = self.placed.get(idx)?;
        self.i += 1;
        Some(*placement)
    }
}

/// A run of cells within one row sharing one style.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StyleRun {
    /// The row data index of the row.
    pub y: CellCountInt,
    /// Start (inclusive) x coordinate.
    pub start: CellCountInt,
    /// End (exclusive) x coordinate.
    pub end: CellCountInt,
    /// The style for the cell range.
    pub style: Style,
}

/// A range of row data indices. `start` is inclusive and `end` exclusive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RowDataRange {
    /// First populated index.
    pub start: usize,
    /// One past the last populated index.
    pub end: usize,
}

/// Cached selection derived pins and ordering metadata.
#[derive(Debug, Clone, Copy)]
struct SelectionCache {
    selection: Selection,
    tl_pin: Pin,
    br_pin: Pin,
}

/// A coordinate list produced by [`RenderState::string`] for search mapping.
pub type StringMap = Vec<Coordinate>;

/// A set of cells that belong to the same hyperlink.
pub type CellSet = HashSet<Coordinate>;

/// Contains the state required to render the screen, optimizing repeated
/// render calls and only rebuilding dirty regions.
pub struct RenderState {
    /// The current screen dimensions, in cells. The viewport is exactly this
    /// size and does not include overscan rows.
    pub rows: CellCountInt,
    pub cols: CellCountInt,

    /// The color state for the terminal.
    pub colors: RenderColors,

    /// Cursor state within the viewport.
    pub cursor: RenderCursor,

    /// The captured rows, top to bottom.
    ///
    /// Without overscan this has exactly `rows` entries and the index is the
    /// viewport y. With overscan the viewport starts at [`Self::viewport_start`]
    /// and only the entries in [`Self::row_data_range`] hold data from the last
    /// update.
    pub row_data: Vec<RenderRow>,

    /// The dirty state set by the update. The renderer should reset this when
    /// it has handled it.
    pub dirty: Dirty,

    /// Visible cells underlined by the host's current link hover.
    pub(crate) link_highlight: CellSet,
    /// Presentation phase shared by SGR 5 text and blinking cursors. Captured
    /// styles remain unchanged.
    pub(crate) blink_hidden: bool,

    /// The screen this state represents.
    pub screen: screen_set::Key,

    /// The last viewport pin used to build this state. This is not tracked and
    /// should only be compared by value.
    pub viewport_pin: Option<Pin>,

    /// Rows to capture above and below the viewport.
    pub overscan_request: Overscan,

    /// Rows above and below the viewport actually captured by the last update.
    pub overscan: Overscan,

    /// Cached selection information.
    selection_cache: Option<SelectionCache>,

    /// Pending style runs awaiting [`Self::end_update`].
    pending_styles: Vec<StyleRun>,

    /// Internal Kitty graphics state.
    kitty: Kitty,
}

impl Default for RenderState {
    fn default() -> Self {
        Self::new()
    }
}

impl RenderState {
    /// Create an empty render state.
    pub fn new() -> Self {
        Self {
            rows: 0,
            cols: 0,
            colors: RenderColors::default(),
            cursor: RenderCursor::default(),
            row_data: Vec::new(),
            dirty: Dirty::False,
            link_highlight: CellSet::new(),
            blink_hidden: false,
            screen: screen_set::Key::Primary,
            viewport_pin: None,
            overscan_request: Overscan::default(),
            overscan: Overscan::default(),
            selection_cache: None,
            pending_styles: Vec::new(),
            kitty: Kitty::default(),
        }
    }

    /// An alias for [`RenderState::new`], matching upstream `RenderState.empty`.
    pub fn empty() -> Self {
        Self::new()
    }

    /// Release the data retained by this render state.
    pub fn deinit(&mut self) {
        self.row_data.clear();
        self.pending_styles.clear();
        self.kitty.deinit();
        self.selection_cache = None;
        self.viewport_pin = None;
        self.rows = 0;
        self.cols = 0;
    }

    /// Update the render state to the latest terminal state.
    ///
    /// This performs both phases of an update. Callers that hold a lock over
    /// the terminal should call [`Self::begin_update`] and
    /// [`Self::end_update`] separately. This resets the terminal and screen
    /// dirty flags.
    pub fn update(&mut self, t: &mut Terminal) {
        self.begin_update(t);
        self.end_update();
    }

    /// Begin an update. Must be completed with [`Self::end_update`] before the
    /// render state is read.
    ///
    /// This resets the terminal and screen dirty flags because this update
    /// consumes them.
    pub fn begin_update(&mut self, t: &mut Terminal) {
        let active_key = t.screens.active_key();
        let viewport_pin = t.screens.active().pages.get_top_left(Tag::Viewport);

        let above_req = usize::from(self.overscan_request.above);
        let below_req = usize::from(self.overscan_request.below);

        let (top_pin, top_above, below) = {
            let pages = &t.screens.active().pages;
            let row_data_len = above_req + usize::from(pages.rows) + below_req;

            let (top_pin, top_above) = if above_req == 0 {
                (viewport_pin, 0)
            } else {
                match pages.pin_up_overflow(viewport_pin, above_req) {
                    PinOverflow::Offset(pin) => (pin, above_req),
                    PinOverflow::Overflow { end, remaining } => (end, above_req - remaining),
                }
            };

            let below = if below_req == 0 || t.screens.active().viewport_is_bottom() {
                0
            } else {
                let bottom = pages
                    .pin_down(viewport_pin, usize::from(pages.rows) - 1)
                    .expect("viewport bottom is outside the page list");
                match pages.pin_down_overflow(bottom, below_req) {
                    PinOverflow::Offset(_) => below_req,
                    PinOverflow::Overflow { remaining, .. } => below_req - remaining,
                }
            };

            (top_pin, top_above, (row_data_len, below))
        };
        let (row_data_len, below) = below;
        let first = above_req - top_above;

        let redraw = active_key != self.screen
            || t.flags.dirty != super::terminal::Dirty::default()
            || t.screens.active().dirty != super::screen::Dirty::default()
            || self.rows != t.screens.active().pages.rows
            || self.cols != t.screens.active().pages.cols
            || self.row_data.len() != row_data_len
            || self.overscan.above != top_above as CellCountInt
            || self.overscan.below != below as CellCountInt
            || self.viewport_pin.is_some_and(|old| !old.eql(viewport_pin));

        let s = t.screens.active();
        self.rows = s.pages.rows;
        self.cols = s.pages.cols;
        self.viewport_pin = Some(viewport_pin);
        self.cursor.active = Coordinate {
            x: s.cursor.x,
            y: u32::from(s.cursor.y),
        };
        self.cursor.style = s.cursor.style;
        self.cursor.visual_style = s.cursor.cursor_style;
        self.cursor.password_input = t.flags.password_input;
        self.cursor.visible = t.modes.get(super::modes::Mode::CursorVisible);
        self.cursor.blinking = t.modes.get(super::modes::Mode::CursorBlinking);
        self.cursor.positioned_by_client = t.cursor_positioned_by_client;
        self.cursor.viewport = None;
        self.cursor.text_block = None;

        // Colors.
        self.colors.cursor = t.colors.cursor.get();
        self.colors.cursor_text = t.colors.cursor_text.render_override();
        let selection_background = t.colors.selection_background.render_override();
        let selection_foreground = t.colors.selection_foreground.render_override();
        let selection_colors_changed = self.colors.selection_background != selection_background
            || self.colors.selection_foreground != selection_foreground;
        self.colors.selection_background = selection_background;
        self.colors.selection_foreground = selection_foreground;
        if redraw {
            self.colors.palette = t.colors.palette.current;
        }
        if let (Some(bg), Some(fg)) = (t.colors.background.get(), t.colors.foreground.get()) {
            if t.modes.get(super::modes::Mode::ReverseColors) {
                self.colors.background = fg;
                self.colors.foreground = bg;
            } else {
                self.colors.background = bg;
                self.colors.foreground = fg;
            }
        }

        // Ensure row data has exactly the requested layout.
        if self.row_data.len() != row_data_len {
            self.row_data.resize_with(row_data_len, RenderRow::default);
        }

        if redraw {
            self.pending_styles.clear();
        }

        let s = t.screens.active_mut();

        // Copy the cursor cell now that mutable page access is available.
        {
            let pin = s.pages.pin_get(s.cursor.page_pin);
            let page = s.pages.page(pin.node);
            let rac = page.get_row_and_cell(usize::from(pin.x), usize::from(pin.y));
            // SAFETY: `rac.cell` belongs to the cursor page.
            self.cursor.cell = unsafe { *rac.cell };
        }

        let cursor_pin = s.pages.pin_get(s.cursor.page_pin);

        let row_data_end = first + top_above + usize::from(self.rows) + below;
        let mut y = first;
        let mut any_dirty = false;
        let mut text_block_rows = Vec::new();
        let mut page_it = s
            .pages
            .pin_page_iterator(top_pin, Direction::RightDown, None);

        while y < row_data_end {
            let Some(chunk) = page_it.next(&s.pages) else {
                break;
            };
            let node = chunk.node;
            let node_serial = s.pages.node(node).serial;
            let take = usize::from(chunk.end - chunk.start).min(row_data_end - y);

            // Locate the cursor, even when this chunk's rows are clean.
            if self.cursor.viewport.is_none() && node == cursor_pin.node {
                let cy = cursor_pin.y;
                if cy >= chunk.start && cy < chunk.start + take as CellCountInt {
                    let idx = y + usize::from(cy - chunk.start);
                    let vp_start = self.viewport_start();
                    if idx >= vp_start && idx < vp_start + usize::from(self.rows) {
                        let wide_tail = s.cursor.x > 0 && {
                            // SAFETY: `x > 0`, so the previous cell exists.
                            let cell = s.cursor_cell_left(1);
                            unsafe { (*cell).wide() == Wide::Wide }
                        };
                        self.cursor.viewport = Some(CursorViewport {
                            x: s.cursor.x,
                            y: (idx - vp_start) as CellCountInt,
                            wide_tail,
                        });
                    }
                }
            }

            let page = s.pages.page(node);
            let rebuild = redraw || page.dirty;
            page.dirty = false;

            for i in 0..take {
                let row = &mut self.row_data[y + i];
                row.pin = Pin::at(node, 0, chunk.start + i as CellCountInt);
                row.serial = node_serial;
            }

            const GROUP: usize = 8;
            const DIRTY: page::Mask<page::Row, GROUP> = page::Mask::new(page::Row::MASK_DIRTY);
            for i in (0..take).step_by(GROUP) {
                let len = GROUP.min(take - i);
                let start = usize::from(chunk.start) + i;
                if !rebuild && len == GROUP && DIRTY.matches(page.rows_at(start, len), 0) {
                    continue;
                }
                for j in 0..len {
                    let py = start + j;
                    let raw = page.rows_at(py, 1)[0];
                    if rebuild || raw.dirty() {
                        let index = y + i + j;
                        build_row(self, page, raw, py, index);
                        let row = &mut self.row_data[index];
                        row.text_blocks.clear();
                        let mask = page::Mask::<PageCell, 8>::new(PageCell::MASK_TEXT_BLOCK);
                        let column = mask.eql_end(&row.cells, 0, 0);
                        if column < row.cells.len() {
                            text_block_rows.push((index, column));
                        }
                        page.clear_row_dirty(py);
                        any_dirty = true;
                    }
                }
            }

            y += take;
        }
        assert_eq!(y, row_data_end);
        for (index, column) in text_block_rows {
            capture_text_blocks(&mut s.pages, &mut self.row_data[index], column);
        }

        self.overscan = Overscan {
            above: top_above as CellCountInt,
            below: below as CellCountInt,
        };
        s.pages
            .set_compression_overscan(self.overscan.above, self.overscan.below);
        if self.cursor.cell.is_text_block() {
            self.cursor.text_block = self.text_block_cursor();
        }

        // Drop the screen borrow before kitty update, which takes the terminal
        // again.
        // (The borrow checker sees `s` end here.)

        kitty_update(self, t, redraw, any_dirty);

        {
            let s = t.screens.active_mut();
            if let Some(sel) = s.selection {
                any_dirty = self.mark_selection(&mut s.pages, sel, redraw, any_dirty);
            }
            s.dirty = super::screen::Dirty::default();
        }
        if selection_colors_changed && !redraw {
            let range = self.row_data_range();
            for row in &mut self.row_data[range.start..range.end] {
                if row.selection.is_some() || row.text_blocks.iter().any(|block| block.selected) {
                    row.dirty = true;
                    any_dirty = true;
                }
            }
        }
        t.flags.dirty = super::terminal::Dirty::default();

        if redraw {
            self.screen = active_key;
            self.dirty = Dirty::Full;
        } else if any_dirty && self.dirty == Dirty::False {
            self.dirty = Dirty::Partial;
        }
    }

    fn text_block_cursor(&self) -> Option<[CellCountInt; 4]> {
        let CursorViewport { x, y, .. } = self.cursor.viewport?;
        let rows = &self.row_data[self.viewport_start()..][..usize::from(self.rows)];
        let span_at = |row: CellCountInt| {
            rows[usize::from(row)]
                .text_blocks
                .iter()
                .find(|span| span.columns.contains(&x))
        };
        let span = span_at(y)?;
        let mut top = y;
        let mut upper = span;
        while let Some(next) = top.checked_sub(1).and_then(span_at) {
            if !next.continues_below(upper) {
                break;
            }
            top -= 1;
            upper = next;
        }
        let mut bottom = y + 1;
        let mut lower = span;
        while bottom < self.rows {
            let Some(next) = span_at(bottom).filter(|next| lower.continues_below(next)) else {
                break;
            };
            bottom += 1;
            lower = next;
        }
        // Like Kitty, only the first visible cell of the character draws a
        // large cursor. Other cells use an ordinary cursor.
        (x == span.columns.start && y == top).then_some([
            span.columns.start,
            top,
            span.columns.end,
            bottom,
        ])
    }

    /// Mark all captured rows covered by `sel`. Returns the updated dirty
    /// flag.
    fn mark_selection(
        &mut self,
        pages: &mut PageList,
        sel: Selection,
        redraw: bool,
        mut any_dirty: bool,
    ) -> bool {
        let mut use_cached = false;
        let mut cache = None;
        if let Some(existing) = self.selection_cache
            && !redraw
            && existing.selection.eql(sel, pages)
        {
            use_cached = true;
            if any_dirty {
                cache = Some(existing);
            }
        }

        if !use_cached {
            let tl_pin = sel.top_left(pages);
            let br_pin = sel.bottom_right(pages);
            let created = SelectionCache {
                selection: Selection::init(tl_pin, br_pin, sel.rectangle),
                tl_pin,
                br_pin,
            };
            self.selection_cache = Some(created);
            cache = Some(created);
        }

        let Some(cache) = cache else {
            return any_dirty;
        };

        let range = self.row_data_range();
        let Some(tl_point) = pages.point_from_pin(Tag::Screen, cache.tl_pin) else {
            return any_dirty;
        };
        let tl = tl_point.coord();
        let br_pin = if !cache.selection.rectangle {
            let rac = pages.pin_row_and_cell(cache.br_pin);
            // SAFETY: `rac.cell` belongs to the selection's bottom-right page.
            if unsafe { (*rac.cell).wide() } == Wide::SpacerHead {
                pages
                    .pin_right_wrap(cache.br_pin, 1)
                    .unwrap_or(cache.br_pin)
            } else {
                cache.br_pin
            }
        } else {
            cache.br_pin
        };
        let Some(br_point) = pages.point_from_pin(Tag::Screen, br_pin) else {
            return any_dirty;
        };
        let br = br_point.coord();

        let rows = &mut self.row_data[range.start..range.end];
        for row in rows.iter_mut() {
            let pin = row.pin;
            let Some(p) = pages.point_from_pin(Tag::Screen, pin) else {
                continue;
            };
            let p = p.coord();
            let row_sel = sel.contained_row_cached(pages, cache.tl_pin, br_pin, pin, tl, br, p);
            match row_sel {
                None => {
                    if row.selection.is_some() {
                        row.selection = None;
                        row.dirty = true;
                        any_dirty = true;
                    }
                }
                Some(row_sel) => {
                    let start = row_sel.start(pages);
                    let end = row_sel.end(pages);
                    debug_assert!(start.x <= end.x);
                    debug_assert_eq!(start.y, end.y);
                    let start_x = if start.x > 0 {
                        let rac = pages.pin_row_and_cell(start);
                        // SAFETY: `rac.cell` belongs to the selection start
                        // page.
                        if unsafe { (*rac.cell).wide() } == Wide::SpacerTail {
                            start.x - 1
                        } else {
                            start.x
                        }
                    } else {
                        start.x
                    };
                    row.selection = Some([start_x, end.x]);
                }
            }
        }
        mark_text_block_selection(rows) || any_dirty
    }

    /// Complete a prior [`Self::begin_update`] by installing pending style runs.
    ///
    /// This only touches render-state memory, so it can run after the terminal
    /// lock is released.
    pub fn end_update(&mut self) {
        if self.pending_styles.is_empty() {
            return;
        }

        let mut rest = 0;
        while rest < self.pending_styles.len() {
            let y = self.pending_styles[rest].y;
            let mut n = 1;
            while rest + n < self.pending_styles.len() && self.pending_styles[rest + n].y == y {
                n += 1;
            }
            let segment = &self.pending_styles[rest..rest + n];
            rest += n;

            let index = usize::from(y);
            if index >= self.row_data.len() {
                continue;
            }
            let styles = &mut self.row_data[index].applied_styles;
            if styles != segment {
                styles.clear();
                styles.extend_from_slice(segment);
            }
        }
        self.pending_styles.clear();
    }

    /// Update the presentation blink phase. Only rows with blinking ink are
    /// invalidated when the phase changes. `cursor_focused` is true when the
    /// visible cursor is in the focused pane and may blink. Returns whether
    /// visible text or the cursor still needs a blink timer.
    pub(crate) fn update_blink(&mut self, hidden: bool, cursor_focused: bool) -> bool {
        let start = self.viewport_start();
        let rows = usize::from(self.rows) + usize::from(self.overscan.below);
        let phase_changed = self.blink_hidden != hidden;
        let mut text_active = false;
        for row in self.row_data.iter_mut().skip(start).take(rows) {
            if row
                .applied_styles
                .iter()
                .any(|run| run.style.blink() && !run.style.invisible())
            {
                text_active = true;
                if !phase_changed {
                    break;
                }
                row.dirty = true;
                if self.dirty == Dirty::False {
                    self.dirty = Dirty::Partial;
                }
            }
        }
        let cursor_active = cursor_focused
            && self.cursor.blinking
            && self.cursor.visible
            && self.cursor.viewport.is_some();
        let active = text_active || cursor_active;
        self.blink_hidden = active && hidden;
        active
    }

    /// Mark every piece of state as consumed by the renderer.
    pub fn clean(&mut self) {
        self.dirty = Dirty::False;
        for row in &mut self.row_data {
            row.dirty = false;
        }
    }

    /// The row data index of the top row of the viewport.
    pub fn viewport_start(&self) -> usize {
        usize::from(self.overscan_request.above)
    }

    /// Convert a row data index to a y position relative to the viewport top.
    pub fn viewport_y(&self, index: usize) -> isize {
        index as isize - self.viewport_start() as isize
    }

    /// The range of row data populated by the last update.
    pub fn row_data_range(&self) -> RowDataRange {
        let vp = self.viewport_start();
        RowDataRange {
            start: vp - usize::from(self.overscan.above),
            end: vp + usize::from(self.rows) + usize::from(self.overscan.below),
        }
    }

    /// Topmost decoded image at a grid-relative pixel, including scroll offset.
    pub fn image_at(&self, point: [u32; 2], cell: [u32; 2]) -> Option<(u64, &ImagePixels)> {
        if self.kitty.pixels.is_empty() {
            return None;
        }
        self.image_placement_iterator()
            .filter(|p| {
                let x = i64::from(point[0])
                    - i64::from(p.x) * i64::from(cell[0])
                    - i64::from(p.offset_x);
                let y = i64::from(point[1])
                    - i64::from(p.y) * i64::from(cell[1])
                    - i64::from(p.offset_y);
                (0..i64::from(p.width)).contains(&x) && (0..i64::from(p.height)).contains(&y)
            })
            .filter_map(|p| Some((p, self.kitty.pixels.get(&p.image_generation)?)))
            .max_by_key(|(p, _)| (p.z, p.image_id, p.protocol.kitty().placement_id))
            .map(|(p, pixels)| (p.image_generation, pixels))
    }

    /// Returns an iterator over the image placements found by the last update.
    pub fn image_placement_iterator(&self) -> ImagePlacementIterator<'_> {
        let range = self.row_data_range();
        ImagePlacementIterator {
            rows: &self.row_data[range.start..range.end],
            viewport_y_base: self.viewport_y(range.start),
            placed: &self.kitty.placed,
            y: 0,
            i: 0,
        }
    }

    /// A value that changes whenever an update changes the placements returned
    /// by [`Self::image_placement_iterator`].
    ///
    /// Only compare the value for equality; it wraps around. The port has no
    /// compile-time Kitty graphics switch, so the value is simply zero until
    /// the first update that captures an image placement.
    pub const fn image_placements_generation(&self) -> u64 {
        self.kitty.placements_generation
    }

    /// Decoded pixels from the same snapshot as the placements. The keys are
    /// the globally unique image generations carried by `ImagePlacement`.
    pub const fn image_pixels(&self) -> &HashMap<u64, ImagePixels> {
        &self.kitty.pixels
    }

    /// Update highlights from flattened highlights.
    ///
    /// This does not clear previous highlights; callers must clear them first
    /// if desired.
    pub fn update_highlights_flattened(&mut self, tag: u8, hls: &[highlight::Flattened]) {
        if hls.is_empty() {
            return;
        }

        let mut any_dirty = false;
        let range = self.row_data_range();
        for index in range.start..range.end {
            let row = &mut self.row_data[index];
            for hl in hls {
                for chunk in &hl.chunks {
                    if chunk.node != row.pin.node
                        || chunk.serial != row.serial
                        || row.pin.y < chunk.start
                        || row.pin.y >= chunk.end
                    {
                        continue;
                    }

                    let start = if row.pin.y == chunk.start {
                        hl.top_x
                    } else {
                        0
                    };
                    let end = if row.pin.y + 1 == chunk.end {
                        hl.bot_x
                    } else {
                        self.cols - 1
                    };
                    row.highlights.push(RenderHighlight {
                        tag,
                        range: [start, end],
                    });
                    row.dirty = true;
                    any_dirty = true;
                }
            }
        }

        if any_dirty && self.dirty == Dirty::False {
            self.dirty = Dirty::Partial;
        }
    }

    /// Write the viewport to `writer` as a UTF-8 string, unwrapping soft-wrapped
    /// rows. Empty cells are written as NUL bytes.
    ///
    /// Only viewport rows are included, never overscan rows. When `map` is
    /// given, it receives one entry per output byte (and one per newline) with
    /// the viewport coordinate that byte came from.
    pub fn string<W: std::fmt::Write>(
        &self,
        writer: &mut W,
        mut map: Option<&mut StringMap>,
    ) -> std::fmt::Result {
        let vp_start = self.viewport_start();
        let rows = self.rows as usize;
        let start = vp_start.min(self.row_data.len());
        let end = (vp_start + rows).min(self.row_data.len());

        for (y, row) in self.row_data.iter().enumerate().take(end).skip(start) {
            for (x, cell) in row.cells().enumerate() {
                let cp = cell.raw.codepoint();
                let ch = char::from_u32(cp).ok_or(std::fmt::Error)?;
                writer.write_char(ch)?;
                let mut len = ch.len_utf8();
                for &extra in cell.grapheme {
                    let ch = char::from_u32(extra).ok_or(std::fmt::Error)?;
                    writer.write_char(ch)?;
                    len += ch.len_utf8();
                }
                if let Some(map) = map.as_deref_mut() {
                    map.extend((0..len).map(|_| Coordinate {
                        x: x as CellCountInt,
                        y: (y - vp_start) as u32,
                    }));
                }
            }

            if !row.raw.wrap() {
                writer.write_char('\n')?;
                if let Some(map) = map.as_deref_mut() {
                    map.push(Coordinate {
                        x: row.cells.len() as CellCountInt,
                        y: (y - vp_start) as u32,
                    });
                }
            }
        }

        Ok(())
    }

    /// Return the cells that share the OSC8 hyperlink at `viewport_point`.
    ///
    /// Only viewport rows are searched, never overscan rows. The terminal must
    /// not have changed since the last update.
    pub fn link_cells(&self, pages: &mut PageList, viewport_point: Coordinate) -> CellSet {
        self.osc8_link(pages, viewport_point, u32::from(self.rows))
            .map_or_else(CellSet::new, |(_, cells)| cells)
    }

    pub(crate) fn osc8_link(
        &self,
        pages: &mut PageList,
        viewport_point: Coordinate,
        visible_rows: u32,
    ) -> Option<(String, CellSet)> {
        let mut result = CellSet::new();
        let vp_start = self.viewport_start();
        let y = viewport_point.y as usize;
        let visible_rows =
            (visible_rows as usize).min(usize::from(self.rows) + usize::from(self.overscan.below));
        if viewport_point.x >= self.cols || y >= visible_rows {
            return None;
        }
        let index = vp_start + y;
        let row = self.row_data.get(index)?;
        let mut x = usize::from(viewport_point.x);
        if row.cells.get(x)?.wide() == page::Wide::SpacerTail {
            x = x.checked_sub(1)?;
        }
        if !row.cells.get(x)?.is_hyperlink() {
            return None;
        }

        let link_pin = row.pin;
        let (link, link_memory, uri) = {
            let page = pages.page(link_pin.node);
            let (entry, uri) = page.hyperlink_at(x, usize::from(link_pin.y))?;
            (entry, page.memory, uri.to_owned())
        };

        for (row_index, row) in self.row_data[vp_start..]
            .iter()
            .take(visible_rows)
            .enumerate()
        {
            for (x, cell) in row.cells.iter().enumerate() {
                if !cell.is_hyperlink() {
                    continue;
                }
                let page = pages.page(row.pin.node);
                let rac = page.get_row_and_cell(x, usize::from(row.pin.y));
                // SAFETY: `rac.cell` belongs to this page.
                let Some(id) = (unsafe { page.lookup_hyperlink(rac.cell) }) else {
                    continue;
                };
                // SAFETY: the id was interned by this page.
                let other = unsafe { *page.hyperlink_set.get(page.memory, id) };
                // SAFETY: both entries reference their own page memories.
                if unsafe { link.eql(link_memory, &other, page.memory) } {
                    result.insert(Coordinate {
                        x: x as CellCountInt,
                        y: row_index as u32,
                    });
                    if cell.wide() == page::Wide::Wide && x + 1 < usize::from(self.cols) {
                        result.insert(Coordinate {
                            x: (x + 1) as CellCountInt,
                            y: row_index as u32,
                        });
                    }
                }
            }
        }

        Some((uri, result))
    }

    /// Mark only the rows affected by a link hover change.
    pub(crate) fn set_link_highlight(&mut self, cells: CellSet) -> bool {
        if cells == self.link_highlight {
            return false;
        }
        let start = self.viewport_start();
        for point in self.link_highlight.symmetric_difference(&cells) {
            if let Some(row) = self.row_data.get_mut(start + point.y as usize) {
                row.dirty = true;
            }
        }
        self.link_highlight = cells;
        if self.dirty == Dirty::False {
            self.dirty = Dirty::Partial;
        }
        true
    }
}

fn capture_text_blocks(pages: &mut PageList, row: &mut RenderRow, mut column: usize) {
    while column < row.cells.len() {
        if !row.cells[column].is_text_block() {
            column += 1;
            continue;
        }
        let Some(span) = pages.text_block_span(row.pin, column as CellCountInt) else {
            column += 1;
            continue;
        };
        column = usize::from(span.columns.end);
        row.text_blocks.push(RenderTextBlock {
            columns: span.columns,
            offset: [span.offset.0, span.offset.1],
            layout: span.layout,
            selected: false,
            raw: span.raw_anchor,
            grapheme: span.grapheme,
        });
    }
}

/// A selection covers all connected pieces of a character, including pieces
/// drawn by separate OSC 66 commands.
fn mark_text_block_selection(rows: &mut [RenderRow]) -> bool {
    let mut dirty = false;
    let mut queue = Vec::new();
    for (y, row) in rows.iter_mut().enumerate() {
        for (index, block) in row.text_blocks.iter_mut().enumerate() {
            let selected = row.selection.is_some_and(|[left, right]| {
                block.columns.start <= right && block.columns.end > left
            });
            if block.selected != selected {
                block.selected = selected;
                row.dirty = true;
                dirty = true;
            }
            if selected {
                queue.push((y, index));
            }
        }
    }
    while let Some((y, index)) = queue.pop() {
        let (above, current) = rows.split_at_mut(y);
        let (row, below) = current.split_first_mut().expect("queued row");
        let source = &row.text_blocks[index];
        for (neighbor_y, neighbor) in [
            (y.saturating_sub(1), above.last_mut()),
            (y + 1, below.first_mut()),
        ] {
            let Some(neighbor) = neighbor else { continue };
            let start = neighbor
                .text_blocks
                .partition_point(|block| block.columns.end <= source.columns.start);
            for (index, block) in neighbor.text_blocks.iter_mut().enumerate().skip(start) {
                if block.columns.start >= source.columns.end {
                    break;
                }
                let continues = if neighbor_y < y {
                    block.continues_below(source)
                } else {
                    source.continues_below(block)
                };
                if !block.selected && continues {
                    block.selected = true;
                    neighbor.dirty = true;
                    dirty = true;
                    queue.push((neighbor_y, index));
                }
            }
        }
    }
    dirty
}

/// Build one render row from a page row.
fn build_row(
    state: &mut RenderState,
    page: &page::Page,
    page_row: page::Row,
    py: usize,
    vy: usize,
) {
    let prev_populated = !state.row_data[vy].cells.is_empty();

    if prev_populated
        && state.row_data[vy].raw.kitty_virtual_placeholder()
        && !state.row_data[vy].placeholders.is_empty()
    {
        state.kitty.stale = true;
    }

    let cols = usize::from(state.cols);
    let row = &mut state.row_data[vy];

    if prev_populated {
        row.selection = None;
        row.highlights.clear();
        row.placeholders.clear();
    }
    row.dirty = true;

    let placeholder_row = page_row.kitty_virtual_placeholder();
    let grapheme_row = page_row.grapheme();

    // Copy raw row data. The terminal row stays dirty until the page-level
    // clear after this call, but the snapshot always reflects the new data.
    row.raw = page_row;
    row.raw.set_dirty(false);

    if row.cells.len() != cols {
        // Existing style runs describe the row at its previous width.
        row.applied_styles.clear();
        row.cells.resize(cols, PageCell::default());
    }
    row.graphemes.clear();
    row.codepoints.clear();

    {
        let page_cells = page.get_cells_at(py);
        let page_cells = &page_cells[..page_cells.len().min(cols)];
        let n = page_cells.len();
        row.cells[..n].copy_from_slice(page_cells);
        row.cells[n..].fill(PageCell::default());

        if !page_row.managed_memory() && !placeholder_row {
            row.applied_styles.clear();
            return;
        }

        let runs_before = state.pending_styles.len();
        let mut stale = false;
        let mut decoder = PlaceholderDecoder::default();
        let mask = page::Mask::<PageCell, 8>::new(
            PageCell::MASK_STYLE_ID
                | if grapheme_row || placeholder_row {
                    PageCell::MASK_CONTENT_TAG
                } else {
                    0
                },
        );
        let mut x = 0;
        while x < n {
            let raw = page_cells[x];
            if !placeholder_row && mask.match_scalar(raw) {
                x = mask.eql_end(page_cells, x, 0);
                continue;
            }
            let start = x;
            x = mask.eql_end(page_cells, x + 1, mask.pattern(raw));
            let style_val = if raw.style_id() != style::DEFAULT_ID {
                // SAFETY: the style id came from this page's style set.
                let style_val = unsafe { *page.styles.get(page.memory, raw.style_id()) };
                state.pending_styles.push(StyleRun {
                    y: vy as CellCountInt,
                    start: start as CellCountInt,
                    end: x as CellCountInt,
                    style: style_val,
                });
                style_val
            } else {
                Style::DEFAULT
            };
            if (grapheme_row && raw.has_grapheme()) || placeholder_row {
                for (cx, cell) in page_cells.iter().enumerate().take(x).skip(start) {
                    let cps = if grapheme_row && cell.has_grapheme() {
                        // SAFETY: this cell was borrowed from the owning page.
                        unsafe { page.lookup_grapheme(cell) }.unwrap_or(&[])
                    } else {
                        &[]
                    };
                    if !cps.is_empty() {
                        row.graphemes.push(GraphemeEntry {
                            column: cx as CellCountInt,
                            // One row can only contain graphemes from its one
                            // page, whose total size in bytes fits in a u32.
                            start: row.codepoints.len() as u32,
                        });
                        row.codepoints.extend_from_slice(cps);
                    }
                    if placeholder_row && cell.codepoint() == graphics_unicode::PLACEHOLDER {
                        decoder.feed(cx, style_val, cps, &mut row.placeholders);
                    }
                }
            }
        }

        decoder.flush(&mut row.placeholders, &mut stale);
        if stale {
            state.kitty.stale = true;
        }

        // `end_update` only visits rows with style runs, so a row that no
        // longer has any must drop its previously applied styles here.
        if state.pending_styles.len() == runs_before {
            row.applied_styles.clear();
        }
    }
}

/// Groups Kitty placeholder cells into runs as a row is scanned.
#[derive(Debug, Default)]
struct PlaceholderDecoder {
    run: Option<IncompletePlacement>,
    start: usize,
    end: usize,
}

impl PlaceholderDecoder {
    fn feed(&mut self, x: usize, style: Style, cps: &[u32], list: &mut Vec<RenderPlaceholder>) {
        let curr = IncompletePlacement::new(&style, cps);
        if let Some(prev) = self.run.as_mut() {
            if x == self.end && prev.append(&curr) {
                self.end += 1;
                return;
            }
            self.flush(list, &mut false);
        }
        self.run = Some(curr.start());
        self.start = x;
        self.end = x + 1;
    }

    fn flush(&mut self, list: &mut Vec<RenderPlaceholder>, stale: &mut bool) {
        let Some(run) = self.run.take() else {
            return;
        };
        *stale = true;
        list.push(RenderPlaceholder {
            x: self.start as CellCountInt,
            width: run.width as CellCountInt,
            image_id: run.image_id(),
            placement_id: run.placement_id.unwrap_or(0),
            row: run.row.unwrap_or(0),
            col: run.col.unwrap_or(0),
            ..RenderPlaceholder::default()
        });
    }
}

/// Internal Kitty graphics state for the render state.
#[derive(Default)]
struct Kitty {
    generation: u64,
    width_px: u32,
    height_px: u32,
    rows: CellCountInt,
    cols: CellCountInt,
    dirty: u64,
    stale: bool,
    roots: Vec<KittyRoot>,
    virtual_anchors: u32,
    chunks: Vec<KittyChunk>,
    placed: Vec<ImagePlacement>,
    placed_prev: Vec<ImagePlacement>,
    placements_generation: u64,
    pixels: HashMap<u64, ImagePixels>,
}

impl Kitty {
    fn deinit(&mut self) {
        self.roots.clear();
        self.chunks.clear();
        self.placed.clear();
        self.placed_prev.clear();
        self.placements_generation = 0;
        self.pixels.clear();
        self.stale = false;
    }

    /// Upstream exposes this as `Kitty.rowIndexOfPin`; keep the same shape for
    /// callers that need to reason about placement positions.
    #[cfg(test)]
    fn row_index_of_pin(
        chunks: &[KittyChunk],
        pages: &PageList,
        pin: Pin,
        captured_len: isize,
        rows: u32,
        vertical_offset: i32,
    ) -> Option<isize> {
        row_index_of_pin(chunks, pages, pin, captured_len, rows, vertical_offset)
    }
}

/// A placement that is not a placeholder run, with everything but its
/// position worked out.
#[derive(Debug, Clone, Copy)]
struct KittyRoot {
    anchor: KittyAnchor,
    horizontal_offset: i32,
    vertical_offset: i32,
    placement: ImagePlacement,
}

/// What a root is positioned from.
#[derive(Debug, Clone, Copy)]
enum KittyAnchor {
    /// The placeholder cells of a virtual placement.
    Virtual(PlacementKey),
    /// The tracked pin of a fixed placement.
    Pin(PinId),
}

/// Neighboring captured rows that are on the same page.
#[derive(Debug, Clone, Copy)]
struct KittyChunk {
    node: NodeId,
    start: CellCountInt,
    index: isize,
}

/// Update the Kitty placement data of `state`.
fn kitty_update(state: &mut RenderState, t: &mut Terminal, redraw: bool, any_dirty: bool) {
    let storage = &t.screens.active().kitty_images;
    let roots_stale = state.kitty.generation != storage.generation
        || state.kitty.width_px != t.width_px
        || state.kitty.height_px != t.height_px
        || (redraw && (state.kitty.rows != state.rows || state.kitty.cols != state.cols));

    if !roots_stale && !state.kitty.stale {
        if state.kitty.roots.is_empty() {
            return;
        }
        if !redraw
            && state.kitty.dirty == storage.dirty
            && !(any_dirty && state.kitty.virtual_anchors > 0)
        {
            return;
        }
    }

    update_slow(state, t, roots_stale);
}

/// The slow path of [`kitty_update`].
fn update_slow(state: &mut RenderState, t: &mut Terminal, roots_stale: bool) {
    if roots_stale {
        let storage = &t.screens.active().kitty_images;
        state.kitty.generation = storage.generation;
        state.kitty.width_px = t.width_px;
        state.kitty.height_px = t.height_px;
        state.kitty.rows = state.rows;
        state.kitty.cols = state.cols;
        rebuild_roots(state, storage);
    }

    let mut runs_changed = state.kitty.stale;
    if roots_stale || state.kitty.stale {
        state.kitty.stale = false;
        let cols = u32::from(state.cols);
        let rows = u32::from(state.rows);
        let cell_width = t.width_px.checked_div(cols).unwrap_or(0);
        let cell_height = t.height_px.checked_div(rows).unwrap_or(0);
        let storage = &t.screens.active().kitty_images;
        let range = state.row_data_range();
        for row in &mut state.row_data[range.start..range.end] {
            let pin = row.pin;
            let runs = &mut row.placeholders;
            for run in runs {
                if !roots_stale && run.state != PlaceholderState::Stale {
                    continue;
                }
                runs_changed = true;
                resolve_placeholder(storage, pin, run, cell_width, cell_height);
            }
        }
    }

    {
        let pages = &mut t.screens.active_mut().pages;
        place_roots(state, pages);
    }
    state.kitty.dirty = t.screens.active().kitty_images.dirty;

    if runs_changed || !placed_eql(&state.kitty.placed, &state.kitty.placed_prev) {
        state.kitty.placements_generation = state.kitty.placements_generation.wrapping_add(1);
        capture_image_pixels(state, &t.screens.active().kitty_images);
    }
}

fn capture_image_pixels(state: &mut RenderState, storage: &ImageStorage) {
    let mut pixels = std::mem::take(&mut state.kitty.pixels);
    let mut visible = HashSet::new();
    for placement in state.image_placement_iterator() {
        let generation = placement.image_generation;
        if !visible.insert(generation) || pixels.contains_key(&generation) {
            continue;
        }
        let Some(image) = storage.image_by_id(placement.image_id) else {
            continue;
        };
        let data = image.render_data();
        if let Some(bytes) = data.bytes() {
            pixels.insert(
                generation,
                ImagePixels {
                    width: image.width,
                    height: image.height,
                    format: image.format,
                    data: bytes::Bytes::copy_from_slice(bytes),
                },
            );
        }
    }
    pixels.retain(|generation, _| visible.contains(generation));
    state.kitty.pixels = pixels;
}

/// True if two placement lists are identical in order and content.
fn placed_eql(a: &[ImagePlacement], b: &[ImagePlacement]) -> bool {
    a == b
}

/// Build `state.kitty.placed` from `state.kitty.roots`.
fn place_roots(state: &mut RenderState, pages: &PageList) {
    std::mem::swap(&mut state.kitty.placed, &mut state.kitty.placed_prev);
    state.kitty.placed.clear();
    if state.kitty.roots.is_empty() {
        return;
    }

    let range = state.row_data_range();
    let captured_len = (range.end - range.start) as isize;
    let viewport_y_base = state.viewport_y(range.start);

    state.kitty.chunks.clear();
    if (state.kitty.virtual_anchors as usize) < state.kitty.roots.len() {
        state
            .kitty
            .chunks
            .reserve(range.end.saturating_sub(range.start));
        let mut previous: Option<NodeId> = None;
        for (i, row) in state.row_data[range.start..range.end].iter().enumerate() {
            if previous == Some(row.pin.node) {
                continue;
            }
            previous = Some(row.pin.node);
            state.kitty.chunks.push(KittyChunk {
                node: row.pin.node,
                start: row.pin.y,
                index: i as isize,
            });
        }
    }

    for ri in 0..state.kitty.roots.len() {
        let root = state.kitty.roots[ri];
        let p = root.placement;

        let origin = match root.anchor {
            KittyAnchor::Virtual(key) => {
                let mut origin: Option<(i64, i64)> = None;
                for (y, row) in state.row_data[range.start..range.end].iter().enumerate() {
                    for run in &row.placeholders {
                        let Some(target) = run.target else {
                            continue;
                        };
                        if target != key {
                            continue;
                        }
                        let x = i64::from(run.x);
                        let y = y as i64;
                        match &mut origin {
                            Some((ox, oy)) => {
                                *ox = (*ox).min(x);
                                *oy = (*oy).min(y);
                            }
                            None => origin = Some((x, y)),
                        }
                    }
                }
                let Some(origin) = origin else {
                    continue;
                };
                origin
            }
            KittyAnchor::Pin(id) => {
                let pin = pages.pin_get(id);
                if pin.garbage {
                    continue;
                }
                let Some(y) = row_index_of_pin(
                    &state.kitty.chunks,
                    pages,
                    pin,
                    captured_len,
                    p.rows,
                    root.vertical_offset,
                ) else {
                    continue;
                };
                (i64::from(pin.x), y as i64)
            }
        };

        let x = origin.0 + i64::from(root.horizontal_offset);
        let y = origin.1 + i64::from(root.vertical_offset);
        if y + i64::from(p.rows) - 1 < 0 || y >= captured_len as i64 {
            continue;
        }
        if x + i64::from(p.cols) - 1 < 0 || x >= i64::from(state.cols) {
            continue;
        }

        let mut positioned = p;
        let Ok(px) = i32::try_from(x) else {
            continue;
        };
        let Ok(py) = i32::try_from(viewport_y_base + y as isize) else {
            continue;
        };
        positioned.x = px;
        positioned.y = py;
        state.kitty.placed.push(positioned);
    }
}

/// The row of a pin, counted in captured rows. Negative values are above the
/// captured rows; `captured_len` or greater is below them.
fn row_index_of_pin(
    chunks: &[KittyChunk],
    pages: &PageList,
    pin: Pin,
    captured_len: isize,
    rows: u32,
    vertical_offset: i32,
) -> Option<isize> {
    if chunks.is_empty() {
        return None;
    }

    for chunk in chunks {
        if chunk.node != pin.node {
            continue;
        }
        return Some(chunk.index + pin.y as isize - chunk.start as isize);
    }

    let reach = rows as isize - 1 + vertical_offset.max(0) as isize;
    let first = chunks[0];
    let mut bottom = first.index - first.start as isize - 1;
    let mut node = pages.node(first.node).prev();
    while let Some(n) = node {
        if bottom < -reach {
            break;
        }
        let top = bottom - (pages.node_rows(n) as isize - 1);
        if n == pin.node {
            return Some(top + pin.y as isize);
        }
        bottom = top - 1;
        node = pages.node(n).prev();
    }

    if vertical_offset >= 0 {
        return None;
    }
    let last = chunks[chunks.len() - 1];
    let mut top = last.index - last.start as isize + pages.node_rows(last.node) as isize;
    node = pages.node(last.node).next();
    while let Some(n) = node {
        if top + vertical_offset as isize >= captured_len {
            break;
        }
        if n == pin.node {
            return Some(top + pin.y as isize);
        }
        top += pages.node_rows(n) as isize;
        node = pages.node(n).next();
    }

    None
}

/// Build `state.kitty.roots` from the image storage.
fn rebuild_roots(state: &mut RenderState, storage: &ImageStorage) {
    state.kitty.roots.clear();
    state.kitty.virtual_anchors = 0;

    for (key, p) in &storage.placements {
        let root = match p.location {
            Location::Pin(id) => KittyRoot {
                anchor: KittyAnchor::Pin(id),
                horizontal_offset: 0,
                vertical_offset: 0,
                placement: match template(state, storage, *key, p, KittyPlacementKind::Fixed) {
                    Some(placement) => placement,
                    None => continue,
                },
            },

            Location::Virtual => continue,

            Location::Relative(rel) => {
                let Some(chain) = storage.resolve_chain(rel) else {
                    continue;
                };
                let anchor = match chain.root.location {
                    Location::Virtual => KittyAnchor::Virtual(chain.root_key),
                    Location::Pin(id) => KittyAnchor::Pin(id),
                    // `resolve_chain` roots are never relative.
                    Location::Relative(_) => unreachable!(),
                };
                KittyRoot {
                    anchor,
                    horizontal_offset: chain.horizontal_offset,
                    vertical_offset: chain.vertical_offset,
                    placement: match template(state, storage, *key, p, KittyPlacementKind::Relative)
                    {
                        Some(placement) => placement,
                        None => continue,
                    },
                }
            }
        };

        if matches!(root.anchor, KittyAnchor::Virtual(_)) {
            state.kitty.virtual_anchors += 1;
        }
        state.kitty.roots.push(root);
    }
}

/// Build the placement template for a storage placement.
fn template(
    state: &RenderState,
    storage: &ImageStorage,
    key: PlacementKey,
    p: &super::kitty::graphics_storage::Placement,
    kind: KittyPlacementKind,
) -> Option<ImagePlacement> {
    let image = storage.image_by_id(key.image_id)?;
    if image.render_data().is_pending() {
        return None;
    }

    let metrics = CellMetrics::new(
        state.cols,
        state.rows,
        state.kitty.width_px,
        state.kitty.height_px,
    );
    let grid = p.grid_size(image, &metrics);
    if grid.cols == 0 || grid.rows == 0 {
        return None;
    }
    let (width, height) = p.pixel_size(image, &metrics);
    if width == 0 || height == 0 {
        return None;
    }
    let (offset_x, offset_y) = p.cell_offset(&metrics);
    let source = p.source_rect(image);

    Some(ImagePlacement {
        protocol: ImageProtocol::Kitty(KittyPlacement {
            kind,
            placement_id: match key.placement_id.tag {
                PlacementIdTag::External => key.placement_id.id,
                PlacementIdTag::Internal => 0,
            },
        }),
        image_id: key.image_id,
        image_generation: image.generation,
        layer: image_layer_from_z(p.z),
        z: p.z,
        x: 0,
        y: 0,
        cols: grid.cols,
        rows: grid.rows,
        offset_x,
        offset_y,
        width,
        height,
        source_x: source.x,
        source_y: source.y,
        source_width: source.width,
        source_height: source.height,
    })
}

/// Look up what one placeholder run draws and store it in the run.
fn resolve_placeholder(
    storage: &ImageStorage,
    row_pin: Pin,
    run: &mut RenderPlaceholder,
    cell_width: u32,
    cell_height: u32,
) {
    run.state = PlaceholderState::Hidden;
    run.target = None;

    let Some(target) = storage.placeholder_target(run.image_id, run.placement_id) else {
        return;
    };
    run.target = Some(target.key);

    let Some(image) = storage.image_by_id(run.image_id) else {
        return;
    };
    if image.render_data().is_pending() {
        return;
    }
    if cell_width == 0 || cell_height == 0 {
        return;
    }

    let mut pin = row_pin;
    pin.x = run.x;
    let vp = graphics_unicode::Placement {
        pin,
        image_id: run.image_id,
        placement_id: run.placement_id,
        col: run.col,
        row: run.row,
        width: u32::from(run.width),
        height: 1,
    };
    let rp: RenderPlacement =
        match vp.render_placement(&target.placement, image, cell_width, cell_height) {
            Ok(placement) => placement,
            Err(_) => return,
        };
    if rp.dest_width == 0 || rp.dest_height == 0 {
        return;
    }

    run.geometry = PlaceholderGeometry {
        image_generation: image.generation,
        offset_x: rp.offset_x,
        offset_y: rp.offset_y,
        width: rp.dest_width,
        height: rp.dest_height,
        source_x: rp.source_x,
        source_y: rp.source_y,
        source_width: rp.source_width,
        source_height: rp.source_height,
    };
    run.state = PlaceholderState::Visible;
}

#[cfg(test)]
mod tests {
    //! Ports of the tests in upstream `render.zig`.
    //!
    //! The upstream tests feed input through `vtStream`, which is not ported
    //! yet (`stream_terminal.rs` is a stub). The tests below call the same
    //! `Terminal` methods that the stream handler calls, keeping the terminal
    //! state and expected render output identical. The upstream failing
    //! allocator test is omitted because Rust allocation is infallible here.

    use super::*;
    use crate::terminal::color::{self, RGB};
    use crate::terminal::csi::{EraseDisplay, EraseLine};
    use crate::terminal::highlight;
    use crate::terminal::kitty::graphics_command::{DeleteAction, Format};
    use crate::terminal::kitty::graphics_image::{Data, Image};
    use crate::terminal::kitty::graphics_storage::{
        Placement, PlacementId, PlacementKey, Relative,
    };
    use crate::terminal::modes::Mode;
    use crate::terminal::page::{self, ContentTag};
    use crate::terminal::point::Point;
    use crate::terminal::sgr::{Attribute, Underline};
    use crate::terminal::terminal::{Options, ScrollViewport, SwitchScreenMode};

    fn options(cols: CellCountInt, rows: CellCountInt) -> Options {
        Options {
            cols,
            rows,
            ..Options::default()
        }
    }

    fn terminal(cols: CellCountInt, rows: CellCountInt) -> Terminal {
        Terminal::init(options(cols, rows)).unwrap()
    }

    #[test]
    fn selecting_a_text_block_tail_marks_the_whole_character() {
        let mut t = terminal(8, 4);
        // SAFETY: the stream uses the supplied terminal borrow on every feed.
        let mut stream = unsafe { t.vt_stream() };
        stream.next_slice_with(b"\x1b]66;s=2;A\x07\x1b]66;s=2;B\x07", &mut t);
        let screen = t.screens.active_mut();
        let tail = screen
            .pages
            .pin(Point::Active(Coordinate { x: 1, y: 1 }))
            .unwrap();
        screen.select(Some(Selection::init(tail, tail, true)));

        let mut render = RenderState::new();
        render.update(&mut t);
        for row in &render.row_data[..2] {
            assert!(row.text_block_selected(0));
            assert!(row.text_block_selected(1));
            assert!(!row.text_block_selected(2));
        }
        render.clean();
        t.screens.active_mut().select(None);
        render.update(&mut t);
        assert!(!render.row_data[0].text_block_selected(0));
    }

    fn print(t: &mut Terminal, text: &str) {
        t.print_string(text.as_bytes()).unwrap();
    }

    fn attr(t: &mut Terminal, value: Attribute<'_>) {
        t.set_attribute(value).unwrap();
    }

    #[test]
    fn styled() {
        let mut t = terminal(80, 24);
        t.decaln().unwrap();

        let mut state = RenderState::empty();
        state.update(&mut t);
    }

    #[test]
    fn basic_text() {
        let mut t = terminal(10, 3);
        print(&mut t, "ABCD");

        let mut state = RenderState::empty();
        state.update(&mut t);

        assert_eq!(3, state.row_data.len());
        for row in &state.row_data {
            assert_eq!(10, row.cells.len());
        }
        assert_eq!('A' as u32, state.row_data[0].cells[0].codepoint());
        assert_eq!('B' as u32, state.row_data[0].cells[1].codepoint());
        assert_eq!('C' as u32, state.row_data[0].cells[2].codepoint());
        assert_eq!('D' as u32, state.row_data[0].cells[3].codepoint());
        assert_eq!(0, state.row_data[0].cells[4].codepoint());
    }

    #[test]
    fn blinking_dirties_only_affected_rows_without_changing_the_style() {
        let mut t = terminal(10, 3);
        attr(&mut t, Attribute::Blink);
        print(&mut t, "B");
        let mut state = RenderState::empty();
        state.update(&mut t);
        state.clean();
        assert!(state.update_blink(true, false));
        assert_eq!(state.dirty, Dirty::Partial);
        assert!(state.row_data[0].dirty);
        assert!(!state.row_data[1].dirty);
        assert!(state.row_data[0].cell(0).unwrap().style.blink());
        state.clean();
        assert!(state.update_blink(true, false));
        assert_eq!(state.dirty, Dirty::False);
        assert!(state.update_blink(false, false));
        assert!(state.row_data[0].dirty);
    }

    #[test]
    fn cursor_blink_activates_presentation_without_dirtying_rows() {
        let mut t = terminal(10, 3);
        t.set_cursor_style(crate::terminal::ansi::CursorStyle::BlinkingBlock);
        let mut state = RenderState::empty();
        state.update(&mut t);
        state.clean();
        assert!(state.cursor.blinking);
        assert!(state.update_blink(true, true));
        assert!(state.blink_hidden);
        assert_eq!(state.dirty, Dirty::False);
        assert!(state.update_blink(false, true));
        assert!(!state.blink_hidden);
        assert!(!state.update_blink(false, false));
        assert!(!state.blink_hidden);
    }

    #[test]
    fn styled_text() {
        let mut t = terminal(10, 3);
        attr(&mut t, Attribute::Bold);
        print(&mut t, "A");
        attr(&mut t, Attribute::Unset);
        attr(&mut t, Attribute::Italic);
        print(&mut t, "B");
        attr(&mut t, Attribute::Unset);
        attr(&mut t, Attribute::Underline(Underline::Single));
        print(&mut t, "C");

        let mut state = RenderState::empty();
        state.update(&mut t);

        assert_eq!(3, state.row_data.len());
        for row in &state.row_data {
            assert_eq!(10, row.cells.len());
        }
        let cell = state.row_data[0].cell(0).unwrap();
        assert_eq!('A' as u32, cell.raw.codepoint());
        assert!(cell.style.bold());
        let cell = state.row_data[0].cell(1).unwrap();
        assert_eq!('B' as u32, cell.raw.codepoint());
        assert!(!cell.style.bold());
        assert!(cell.style.italic());
        assert_eq!('C' as u32, state.row_data[0].cells[2].codepoint());
        assert_eq!(0, state.row_data[0].cells[3].codepoint());
    }

    /// Verifies that an incrementally updated render state has the same
    /// visible contents as a from-scratch rebuild.
    fn compare_states(incremental: &RenderState, fresh: &RenderState) {
        assert_eq!(fresh.rows, incremental.rows);
        assert_eq!(fresh.cols, incremental.cols);
        assert_eq!(fresh.cursor.active, incremental.cursor.active);
        assert_eq!(fresh.cursor.viewport, incremental.cursor.viewport);
        assert_eq!(fresh.cursor.cell.bits(), incremental.cursor.cell.bits());
        assert_eq!(fresh.overscan, incremental.overscan);
        assert_eq!(fresh.row_data_range(), incremental.row_data_range());

        // Non-visual row metadata that may legitimately be stale.
        let stale_mask: u64 = (1 << 32) | (1 << 33) | (0b11 << 37) | (1 << 40);

        let range = fresh.row_data_range();
        assert_eq!(fresh.row_data.len(), incremental.row_data.len());
        for y in range.start..range.end {
            let inc = &incremental.row_data[y];
            let new = &fresh.row_data[y];
            assert_eq!(new.pin.node, inc.pin.node, "mismatch on row y={y}");
            assert_eq!(new.pin.y, inc.pin.y, "mismatch on row y={y}");
            assert_eq!(
                new.raw.bits() & !stale_mask,
                inc.raw.bits() & !stale_mask,
                "mismatch on row y={y}"
            );
            assert_eq!(new.cells.len(), inc.cells.len());
            for (x, (new_cell, inc_cell)) in new.cells().zip(inc.cells()).enumerate() {
                assert_eq!(new_cell, inc_cell, "mismatch on cell x={x}");
                assert_eq!(Some(inc_cell), inc.cell(x), "indexed cell x={x}");
            }
        }
    }

    /// A small deterministic PRNG so the differential test is reproducible.
    struct Rand(u64);

    impl Rand {
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            self.0 = x;
            x.wrapping_mul(0x2545_F491_4F6C_DD1D)
        }

        fn range(&mut self, lo: usize, hi: usize) -> usize {
            lo + (self.next() as usize % (hi - lo + 1))
        }

        fn boolean(&mut self) -> bool {
            self.next() & 1 != 0
        }
    }

    fn incremental_matches_fresh(request: Overscan) {
        let mut rand = Rand(0xB0BA_CAFE);
        let mut t = Terminal::init(Options {
            cols: 20,
            rows: 8,
            max_scrollback_bytes: Some(500),
            ..Options::default()
        })
        .unwrap();

        let mut inc = RenderState::empty();
        inc.overscan_request = request;

        for _ in 0..300 {
            for _ in 0..rand.range(1, 6) {
                match rand.range(0, 18) {
                    0..=2 => {
                        for _ in 0..rand.range(1, 30) {
                            let c = b'A' + rand.range(0, 25) as u8;
                            t.print(u32::from(c)).unwrap();
                        }
                    }
                    3 | 4 => {
                        for _ in 0..rand.range(1, 10) {
                            let _ = t.linefeed();
                            t.carriage_return();
                        }
                    }
                    5 => t.set_cursor_pos(rand.range(1, 8), rand.range(1, 20)),
                    6 => match rand.range(0, 3) {
                        0 => attr(&mut t, Attribute::Bold),
                        1 => attr(&mut t, Attribute::DirectColorBg(RGB::new(30, 60, 90))),
                        2 => attr(&mut t, Attribute::Fg256(120)),
                        _ => attr(&mut t, Attribute::Unset),
                    },
                    7 => match rand.range(0, 4) {
                        0 => t.erase_line(EraseLine::Right, false),
                        1 => t.erase_line(EraseLine::Left, false),
                        2 => t.erase_display(EraseDisplay::Below, false),
                        3 => t.erase_display(EraseDisplay::Complete, false),
                        _ => t.erase_display(EraseDisplay::Scrollback, false),
                    },
                    8 => t.insert_lines(rand.range(1, 4)),
                    9 => t.delete_lines(rand.range(1, 4)),
                    10 => t.scroll_up(rand.range(1, 4)).unwrap(),
                    11 => t.scroll_down(rand.range(1, 4)),
                    12 => {
                        let top = rand.range(1, 4);
                        let bot = rand.range(top + 1, 8);
                        t.set_top_and_bottom_margin(top, bot);
                    }
                    13 => t.insert_blanks(rand.range(1, 5)),
                    14 => t.delete_chars(rand.range(1, 5)),
                    15 => t.reverse_index(),
                    16 => print(&mut t, "字👨‍👩‍👧"),
                    17 => {
                        let enabled = rand.boolean();
                        t.switch_screen_mode(SwitchScreenMode::Mode1049, enabled)
                            .unwrap();
                    }
                    _ => t.decaln().unwrap(),
                }
            }

            match rand.range(0, 9) {
                0 => t.scroll_viewport(ScrollViewport::Delta(-3)),
                1 => t.scroll_viewport(ScrollViewport::Delta(2)),
                2 => t.scroll_viewport(ScrollViewport::Bottom),
                3 => t.scroll_viewport(ScrollViewport::Top),
                _ => {}
            }

            inc.update(&mut t);
            let mut fresh = RenderState::empty();
            fresh.overscan_request = request;
            fresh.update(&mut t);
            compare_states(&inc, &fresh);
        }
    }

    #[test]
    fn incremental_updates_match_full_rebuild() {
        incremental_matches_fresh(Overscan::default());
    }

    #[test]
    fn incremental_updates_match_full_rebuild_with_overscan() {
        incremental_matches_fresh(Overscan { above: 2, below: 1 });
    }

    #[test]
    fn begin_and_end_update() {
        let mut t = terminal(10, 3);
        attr(&mut t, Attribute::Bold);
        print(&mut t, "AB");
        attr(&mut t, Attribute::Unset);
        attr(&mut t, Attribute::Italic);
        print(&mut t, "C");

        let mut state = RenderState::empty();
        state.begin_update(&mut t);

        {
            let runs = &state.pending_styles;
            assert_eq!(2, runs.len());
            assert_eq!(0, runs[0].y);
            assert_eq!(0, runs[0].start);
            assert_eq!(2, runs[0].end);
            assert!(runs[0].style.bold());
            assert_eq!(0, runs[1].y);
            assert_eq!(2, runs[1].start);
            assert_eq!(3, runs[1].end);
            assert!(runs[1].style.italic());
        }

        state.end_update();
        assert!(state.pending_styles.is_empty());
        assert!(state.row_data[0].cell(0).unwrap().style.bold());
        assert!(state.row_data[0].cell(1).unwrap().style.bold());
        assert!(state.row_data[0].cell(2).unwrap().style.italic());
    }

    #[test]
    fn end_update_skips_unchanged_style_runs() {
        let mut t = terminal(10, 3);
        attr(&mut t, Attribute::Bold);
        print(&mut t, "AB");

        let mut state = RenderState::empty();
        state.update(&mut t);

        {
            let applied = &state.row_data[0].applied_styles;
            assert_eq!(1, applied.len());
            assert!(applied[0].style.bold());
            assert!(state.row_data[0].cell(0).unwrap().style.bold());
        }

        t.set_cursor_pos(1, 1);
        attr(&mut t, Attribute::Bold);
        print(&mut t, "XY");
        state.update(&mut t);
        {
            let row = &state.row_data[0];
            assert_eq!('X' as u32, row.cells[0].codepoint());
            assert!(row.cell(0).unwrap().style.bold());
            assert!(row.cell(1).unwrap().style.bold());
        }

        t.set_cursor_pos(1, 1);
        attr(&mut t, Attribute::Unset);
        attr(&mut t, Attribute::Italic);
        print(&mut t, "ZW");
        state.update(&mut t);
        {
            let cell = state.row_data[0].cell(0).unwrap();
            assert_eq!('Z' as u32, cell.raw.codepoint());
            assert!(!cell.style.bold());
            assert!(cell.style.italic());
            let applied = &state.row_data[0].applied_styles;
            assert_eq!(1, applied.len());
            assert!(applied[0].style.italic());
        }
    }

    #[test]
    fn bg_color_cells() {
        let mut t = terminal(10, 3);

        attr(&mut t, Attribute::Bold);
        print(&mut t, "A");
        attr(&mut t, Attribute::Bg256(1));
        t.erase_line(EraseLine::Right, false);

        let mut state = RenderState::empty();
        state.update(&mut t);

        {
            let cell = state.row_data[0].cell(0).unwrap();
            assert_eq!('A' as u32, cell.raw.codepoint());
            assert!(cell.style.bold());
        }
        for cell in &state.row_data[0].cells[1..10] {
            assert_eq!(ContentTag::BgColorPalette, cell.content_tag());
            assert_eq!(
                t.colors.palette.current[1],
                Style::DEFAULT.bg(cell, &t.colors.palette.current).unwrap()
            );
        }

        let applied = &state.row_data[0].applied_styles;
        assert_eq!(1, applied.len());
        assert_eq!(0, applied[0].start);
        assert_eq!(1, applied[0].end);
    }

    #[test]
    fn grapheme() {
        let mut t = terminal(10, 3);
        t.modes.set(Mode::GraphemeCluster, true);
        print(&mut t, "A");
        print(&mut t, "👨‍");

        let mut state = RenderState::empty();
        state.update(&mut t);

        assert_eq!(3, state.row_data.len());
        for row in &state.row_data {
            assert_eq!(10, row.cells.len());
        }
        assert_eq!('A' as u32, state.row_data[0].cells[0].codepoint());
        {
            let cell = state.row_data[0].cell(1).unwrap();
            assert_eq!(0x1F468, cell.raw.codepoint());
            assert_eq!(Wide::Wide, cell.raw.wide());
            assert_eq!(&[0x200D], cell.grapheme);
        }
        {
            let cell = state.row_data[0].cell(2).unwrap();
            assert_eq!(0, cell.raw.codepoint());
            assert_eq!(Wide::SpacerTail, cell.raw.wide());
        }
    }

    #[test]
    fn grapheme_runs() {
        let mut t = terminal(10, 2);
        t.modes.set(Mode::GraphemeCluster, true);

        print(&mut t, "e\u{301}o\u{308}");
        attr(&mut t, Attribute::Bold);
        print(&mut t, "Xa\u{300}u\u{302}Y");
        attr(&mut t, Attribute::Unset);
        attr(&mut t, Attribute::Bg8(color::Name::RED));
        t.erase_line(EraseLine::Right, false);

        let mut state = RenderState::empty();
        state.update(&mut t);

        let row = &state.row_data[0];
        struct Expect {
            cp: u32,
            grapheme: Option<u32>,
            bold: bool,
        }
        let expected = [
            Expect {
                cp: 'e' as u32,
                grapheme: Some(0x301),
                bold: false,
            },
            Expect {
                cp: 'o' as u32,
                grapheme: Some(0x308),
                bold: false,
            },
            Expect {
                cp: 'X' as u32,
                grapheme: None,
                bold: true,
            },
            Expect {
                cp: 'a' as u32,
                grapheme: Some(0x300),
                bold: true,
            },
            Expect {
                cp: 'u' as u32,
                grapheme: Some(0x302),
                bold: true,
            },
            Expect {
                cp: 'Y' as u32,
                grapheme: None,
                bold: true,
            },
        ];
        for (x, e) in expected.iter().enumerate() {
            let cell = row.cell(x).unwrap();
            assert_eq!(e.cp, cell.raw.codepoint(), "mismatch on cell x={x}");
            assert_eq!(e.grapheme.is_some(), cell.raw.has_grapheme());
            if let Some(g) = e.grapheme {
                assert_eq!(&[g], cell.grapheme);
            }
            assert_eq!(e.bold, cell.raw.style_id() != style::DEFAULT_ID);
            if e.bold {
                assert!(cell.style.bold());
            }
        }
        assert_eq!(row.cell(4), row.cells().nth(4));
        for cell in row.cells().skip(expected.len()) {
            assert_eq!(ContentTag::BgColorPalette, cell.raw.content_tag());
            assert_eq!(1, cell.raw.content_palette());
        }
    }

    #[test]
    fn cursor_state_in_viewport() {
        let mut t = terminal(10, 5);
        print(&mut t, "A");
        t.set_cursor_pos(1, 1);

        let mut state = RenderState::empty();
        state.update(&mut t);
        assert_eq!(0, state.cursor.active.x);
        assert_eq!(0, state.cursor.active.y);
        let viewport = state.cursor.viewport.unwrap();
        assert_eq!(0, viewport.x);
        assert_eq!(0, viewport.y);
        assert_eq!('A' as u32, state.cursor.cell.codepoint());
        assert!(state.cursor.style.is_default());

        attr(&mut t, Attribute::Bold);
        state.update(&mut t);
        assert!(!state.cursor.style.is_default());
        assert!(state.cursor.style.bold());
        attr(&mut t, Attribute::Unset);

        t.set_cursor_pos(2, 3);
        state.update(&mut t);
        assert_eq!(2, state.cursor.active.x);
        assert_eq!(1, state.cursor.active.y);
        let viewport = state.cursor.viewport.unwrap();
        assert_eq!(2, viewport.x);
        assert_eq!(1, viewport.y);
    }

    #[test]
    fn cursor_state_out_of_viewport() {
        let mut t = terminal(10, 2);
        print(&mut t, "A\nB\nC\nD\n");

        let mut state = RenderState::empty();
        state.update(&mut t);
        assert_eq!(0, state.cursor.active.x);
        assert_eq!(1, state.cursor.active.y);
        let viewport = state.cursor.viewport.unwrap();
        assert_eq!(0, viewport.x);
        assert_eq!(1, viewport.y);

        t.scroll_viewport(ScrollViewport::Top);
        state.update(&mut t);
        assert_eq!(0, state.cursor.active.x);
        assert_eq!(1, state.cursor.active.y);
        assert!(state.cursor.viewport.is_none());
    }

    #[test]
    fn dirty_state() {
        let mut t = terminal(10, 5);

        let mut state = RenderState::empty();
        state.update(&mut t);
        assert_eq!(Dirty::Full, state.dirty);

        state.dirty = Dirty::False;
        for row in &mut state.row_data {
            row.dirty = false;
        }

        state.update(&mut t);
        assert_eq!(Dirty::False, state.dirty);
        assert!(state.row_data.iter().all(|row| !row.dirty));

        print(&mut t, "A");
        state.update(&mut t);
        assert_eq!(Dirty::Partial, state.dirty);
        assert!(state.row_data[0].dirty);
        assert!(!state.row_data[1].dirty);
    }

    #[test]
    fn dirty_row_groups_skip_clean_rows_and_visit_the_tail() {
        let mut t = terminal(33, 19);
        t.set_cursor_pos(19, 32);
        let mut state = RenderState::empty();
        state.update(&mut t);
        state.clean();

        for y in [2, 19] {
            t.set_cursor_pos(y, 32);
            print(&mut t, "X");
        }
        state.update(&mut t);
        assert_eq!(state.dirty, Dirty::Partial);
        for (y, row) in state.row_data.iter().enumerate() {
            assert_eq!(row.dirty, matches!(y, 1 | 18), "row {y}");
        }
        state.clean();
        state.update(&mut t);
        assert_eq!(state.dirty, Dirty::False);
    }

    #[test]
    fn colors() {
        let mut t = terminal(10, 5);

        let mut state = RenderState::empty();
        state.update(&mut t);

        t.colors.cursor.set(RGB::new(0xFF, 0, 0));
        state.update(&mut t);
        let c = state.colors.cursor.unwrap();
        assert_eq!(0xFF, c.r);
        assert_eq!(0, c.g);
        assert_eq!(0, c.b);

        t.colors.palette.set(0, RGB::new(0xFF, 0xFF, 0xFF));
        t.flags.dirty.palette = true;
        state.update(&mut t);
        let p0 = state.colors.palette[0];
        assert_eq!(0xFF, p0.r);
        assert_eq!(0xFF, p0.g);
        assert_eq!(0xFF, p0.b);
    }

    fn select(
        t: &mut Terminal,
        start: (CellCountInt, CellCountInt),
        end: (CellCountInt, CellCountInt),
        rectangle: bool,
    ) {
        let s = t.screens.active_mut();
        let start = s
            .pages
            .pin(Point::Active(Coordinate {
                x: start.0,
                y: u32::from(start.1),
            }))
            .unwrap();
        let end = s
            .pages
            .pin(Point::Active(Coordinate {
                x: end.0,
                y: u32::from(end.1),
            }))
            .unwrap();
        s.select(Some(Selection::init(start, end, rectangle)));
    }

    #[test]
    fn selection_single_line() {
        let mut t = terminal(10, 3);
        select(&mut t, (0, 1), (2, 1), false);

        let mut state = RenderState::empty();
        state.update(&mut t);
        assert_eq!(None, state.row_data[0].selection);
        assert_eq!(Some([0, 2]), state.row_data[1].selection);
        assert_eq!(None, state.row_data[2].selection);

        t.screens.active_mut().select(None);
        state.update(&mut t);
        assert_eq!(None, state.row_data[0].selection);
        assert_eq!(None, state.row_data[1].selection);
        assert_eq!(None, state.row_data[2].selection);
    }

    #[test]
    fn selection_multiple_lines() {
        let mut t = terminal(10, 3);
        select(&mut t, (0, 1), (2, 2), false);

        let mut state = RenderState::empty();
        state.update(&mut t);
        assert_eq!(None, state.row_data[0].selection);
        assert_eq!(Some([0, 9]), state.row_data[1].selection);
        assert_eq!(Some([0, 2]), state.row_data[2].selection);
    }

    #[test]
    fn selection_starting_on_wide_char_spacer_tail() {
        let mut t = terminal(10, 3);
        print(&mut t, "a宽b");

        select(&mut t, (3, 0), (2, 0), false);

        let mut state = RenderState::empty();
        state.update(&mut t);
        assert_eq!(Some([1, 3]), state.row_data[0].selection);
        assert_eq!(None, state.row_data[1].selection);
    }

    #[test]
    fn selection_ending_on_wide_char_spacer_head() {
        let mut t = terminal(10, 3);
        print(&mut t, "abcdefghi宽");
        t.set_cursor_pos(1, 10);

        let (sel_start, sel_end) = {
            let pages = &t.screens.active().pages;
            (
                pages.pin(Point::Active(Coordinate { x: 7, y: 0 })).unwrap(),
                pages.pin(Point::Active(Coordinate { x: 9, y: 0 })).unwrap(),
            )
        };
        let sel = Selection::init(sel_start, sel_end, false);

        // A rectangle selection doesn't unwrap so it doesn't extend.
        t.screens
            .active_mut()
            .select(Some(Selection::init(sel_start, sel_end, true)));
        let mut state = RenderState::empty();
        state.update(&mut t);
        assert_eq!(Some([7, 9]), state.row_data[0].selection);
        assert_eq!(None, state.row_data[1].selection);

        // A normal selection includes the wrapped wide char.
        t.screens.active_mut().select(Some(sel));
        state.update(&mut t);
        assert_eq!(Some([7, 9]), state.row_data[0].selection);
        assert_eq!(Some([0, 0]), state.row_data[1].selection);
        assert_eq!(None, state.row_data[2].selection);

        // Removing the spacer head must unselect and redraw the following
        // row.
        state.clean();
        print(&mut t, "Z");
        state.update(&mut t);
        assert_eq!(None, state.row_data[1].selection);
        assert!(state.row_data[1].dirty);
        assert!(!state.row_data[2].dirty);
    }

    #[test]
    fn link_cells() {
        let mut t = terminal(10, 5);

        t.screens
            .active_mut()
            .start_hyperlink(b"http://example.com", None)
            .unwrap();
        print(&mut t, "LINK");
        t.screens.active_mut().end_hyperlink();

        let mut state = RenderState::empty();
        state.update(&mut t);

        let cells = {
            let pages = &mut t.screens.active_mut().pages;
            state.link_cells(pages, Coordinate { x: 0, y: 0 })
        };
        assert_eq!(4, cells.len());
        assert!(cells.contains(&Coordinate { x: 0, y: 0 }));
        assert!(cells.contains(&Coordinate { x: 1, y: 0 }));
        assert!(cells.contains(&Coordinate { x: 2, y: 0 }));
        assert!(cells.contains(&Coordinate { x: 3, y: 0 }));

        let cells2 = {
            let pages = &mut t.screens.active_mut().pages;
            state.link_cells(pages, Coordinate { x: 4, y: 0 })
        };
        assert!(cells2.is_empty());
    }

    #[test]
    fn osc8_wide_tail_resolves_destination_and_only_dirties_link_rows() {
        let mut t = terminal(10, 5);
        let url = "https://example.org/target";
        t.screens
            .active_mut()
            .start_hyperlink(url.as_bytes(), None)
            .unwrap();
        print(&mut t, "界");
        t.screens.active_mut().end_hyperlink();
        t.set_cursor_pos(3, 1);
        t.screens
            .active_mut()
            .start_hyperlink(url.as_bytes(), None)
            .unwrap();
        print(&mut t, "separate");
        t.screens.active_mut().end_hyperlink();

        let mut state = RenderState::empty();
        state.update(&mut t);
        state.clean();
        let point = Coordinate { x: 1, y: 0 };
        let (target, cells) = state
            .osc8_link(
                &mut t.screens.active_mut().pages,
                point,
                u32::from(state.rows),
            )
            .unwrap();
        assert_eq!(target, url);
        assert_eq!(cells, CellSet::from([Coordinate { x: 0, y: 0 }, point]));
        assert!(state.set_link_highlight(cells));
        assert!(state.row_data[0].dirty);
        assert!(!state.row_data[2].dirty);
        state.clean();
        assert!(state.set_link_highlight(CellSet::new()));
        assert!(state.row_data[0].dirty);
        assert!(!state.row_data[2].dirty);
    }

    #[test]
    fn string() {
        let mut t = terminal(5, 2);
        print(&mut t, "AB");

        let mut state = RenderState::empty();
        state.update(&mut t);

        let mut result = String::new();
        state.string(&mut result, None).unwrap();
        assert_eq!("AB\0\0\0\n\0\0\0\0\0\n", result);
    }

    #[test]
    fn link_cells_with_scrollback_spanning_pages() {
        let viewport_rows: CellCountInt = 10;
        let tail_rows: CellCountInt = 5;

        let mut t = Terminal::init(Options {
            cols: page::STD_CAPACITY.cols,
            rows: viewport_rows,
            max_scrollback_bytes: Some(10_000),
            ..Options::default()
        })
        .unwrap();

        let first_page_cap = {
            let pages = &t.screens.active().pages;
            let first = pages.first().unwrap();
            pages.node_capacity(first).rows
        };

        for _ in 0..first_page_cap - 1 {
            print(&mut t, "\n");
        }

        print(&mut t, "\n");
        t.screens
            .active_mut()
            .start_hyperlink(b"http://example.com", None)
            .unwrap();
        print(&mut t, "LINK");
        t.screens.active_mut().end_hyperlink();
        for _ in 0..tail_rows - 1 {
            print(&mut t, "\n");
        }

        let mut state = RenderState::empty();
        state.update(&mut t);

        let expected_viewport_y = viewport_rows - tail_rows;
        let cells = {
            let pages = &mut t.screens.active_mut().pages;
            state.link_cells(
                pages,
                Coordinate {
                    x: 0,
                    y: u32::from(expected_viewport_y),
                },
            )
        };
        assert_eq!(4, cells.len());
    }

    #[test]
    fn link_cells_with_invalid_viewport_point() {
        let mut t = terminal(10, 5);
        let mut state = RenderState::empty();
        state.update(&mut t);

        for point in [Coordinate { x: 0, y: 15 }, Coordinate { x: 20, y: 0 }] {
            let cells = {
                let pages = &mut t.screens.active_mut().pages;
                state.link_cells(pages, point)
            };
            assert!(cells.is_empty());
        }
    }

    #[test]
    fn flattened_highlights_require_matching_page_serial() {
        let mut t = terminal(10, 3);

        let (live_pin, live_serial) = {
            let pages = &t.screens.active().pages;
            let pin = pages.get_top_left(Tag::Viewport);
            (pin, pages.node(pin.node).serial)
        };

        let mut state = RenderState::empty();
        state.update(&mut t);

        let pin = {
            for row in &mut state.row_data {
                row.dirty = false;
            }
            state.dirty = Dirty::False;
            state.row_data[0].pin
        };
        assert_eq!(live_pin.node, pin.node);
        assert_eq!(live_serial, state.row_data[0].serial);

        let mut hl = highlight::Flattened {
            chunks: vec![highlight::Chunk {
                node: pin.node,
                serial: live_serial ^ 1,
                start: pin.y,
                end: pin.y + 1,
            }],
            top_x: 2,
            bot_x: 4,
        };

        state.update_highlights_flattened(42, &[hl.clone()]);
        assert!(state.row_data[0].highlights.is_empty());
        assert!(!state.row_data[0].dirty);
        assert_eq!(Dirty::False, state.dirty);

        hl.chunks[0].serial = live_serial;
        state.update_highlights_flattened(42, &[hl]);
        let highlights = &state.row_data[0].highlights;
        assert_eq!(1, highlights.len());
        assert_eq!(42, highlights[0].tag);
        assert_eq!([2, 4], highlights[0].range);
        assert!(state.row_data[0].dirty);
        assert_eq!(Dirty::Partial, state.dirty);
    }

    #[test]
    fn dirty_row_resets_highlights() {
        let mut t = terminal(10, 3);
        print(&mut t, "ABC");

        let mut state = RenderState::empty();
        state.update(&mut t);

        state.dirty = Dirty::False;
        for row in &mut state.row_data {
            row.dirty = false;
        }

        state.row_data[0].highlights.push(RenderHighlight {
            tag: 1,
            range: [0, 2],
        });
        assert_eq!(1, state.row_data[0].highlights.len());

        t.set_cursor_pos(1, 1);
        print(&mut t, "X");
        state.update(&mut t);
        assert!(state.row_data[0].highlights.is_empty());
    }

    fn write_numbered_lines(t: &mut Terminal, n: usize) {
        for i in 0..n {
            print(t, &format!("{i}\n"));
        }
    }

    fn row_number(state: &RenderState, index: usize) -> Option<usize> {
        let mut result = None;
        for cell in &state.row_data[index].cells {
            let cp = cell.codepoint();
            if !(u32::from(b'0')..=u32::from(b'9')).contains(&cp) {
                break;
            }
            result = Some(result.unwrap_or(0) * 10 + (cp - u32::from(b'0')) as usize);
        }
        result
    }

    fn cold_history() -> (Terminal, usize) {
        use crate::terminal::pagelist::CompressionMode;

        let mut t = Terminal::init(Options {
            max_scrollback_bytes: None,
            ..options(80, 24)
        })
        .unwrap();
        let pages = &t.screens.active().pages;
        let boundary = usize::from(pages.node_capacity(pages.first().unwrap()).rows);
        t.set_cursor_pos(24, 1);
        for _ in 0..3 * boundary {
            t.index().unwrap();
        }
        let pages = &mut t.screens.active_mut().pages;
        pages.compress(CompressionMode::Full);
        assert_eq!(pages.memory_stats().compressed_pages, 3);
        (t, boundary)
    }

    #[test]
    fn compression_tracks_captured_rows_across_page_boundaries() {
        use crate::terminal::pagelist::CompressionMode;

        let (mut t, boundary) = cold_history();
        let mut state = RenderState::empty();
        let first = t.screens.active().pages.first().unwrap();
        let second = t.screens.active().pages.next_node(first).unwrap();
        let third = t.screens.active().pages.next_node(second).unwrap();
        for (row, overscan, extra) in [
            (boundary - 24, Overscan { above: 0, below: 1 }, second),
            (boundary, Overscan { above: 1, below: 0 }, first),
        ] {
            t.scroll_viewport(ScrollViewport::Row(row));
            state.overscan_request = overscan;
            state.update(&mut t);
            assert_eq!(state.overscan, overscan);
            let pages = &mut t.screens.active_mut().pages;
            pages.compress(CompressionMode::Drain);
            assert!(!pages.node(first).is_compressed());
            assert!(!pages.node(second).is_compressed());
            assert!(pages.node(third).is_compressed());
            let activity = pages.compression_activity();

            // Disabling overscan without moving must schedule reclamation.
            state.overscan_request = Overscan::default();
            state.update(&mut t);
            let pages = &mut t.screens.active_mut().pages;
            assert_ne!(pages.compression_activity(), activity);
            pages.compress(CompressionMode::Drain);
            assert!(pages.node(extra).is_compressed());
        }
    }

    #[test]
    #[ignore = "release scrollback boundary benchmark"]
    fn benchmark_scroll_at_page_boundary() {
        use crate::terminal::pagelist::CompressionMode;
        use std::time::Instant;

        let (mut t, boundary) = cold_history();
        let mut state = RenderState::empty();
        state.overscan_request.below = 1;
        for bottom in [boundary / 2, boundary] {
            let mut samples = Vec::new();
            for _ in 0..11 {
                let start = Instant::now();
                for i in 0..100 {
                    t.scroll_viewport(ScrollViewport::Row(bottom - 24 + i % 2));
                    state.update(&mut t);
                    t.screens
                        .active_mut()
                        .pages
                        .compress(CompressionMode::Drain);
                }
                samples.push(start.elapsed() / 100);
            }
            samples.sort_unstable();
            eprintln!("bottom={bottom} median={:?}", samples[5]);
        }
    }

    #[test]
    fn overscan_zero_request_unchanged() {
        let mut t = Terminal::init(Options {
            cols: 10,
            rows: 10,
            max_scrollback_bytes: Some(1_000_000),
            ..Options::default()
        })
        .unwrap();
        write_numbered_lines(&mut t, 50);

        let mut state = RenderState::empty();
        for scrolled in [false, true] {
            if scrolled {
                t.scroll_viewport(ScrollViewport::Delta(-5));
            }
            state.update(&mut t);
            assert_eq!(10, state.row_data.len());
            assert_eq!(0, state.row_data_range().start);
            assert_eq!(10, state.row_data_range().end);
            assert!(state.overscan.eql(Overscan::default()));
            assert_eq!(0, state.viewport_start());
        }
        assert_eq!(36, row_number(&state, 0).unwrap());
    }

    #[test]
    fn overscan_row_data_layout() {
        let mut t = Terminal::init(Options {
            cols: 10,
            rows: 10,
            max_scrollback_bytes: Some(1_000_000),
            ..Options::default()
        })
        .unwrap();
        write_numbered_lines(&mut t, 50);

        let mut state = RenderState::empty();
        state.overscan_request = Overscan { above: 3, below: 2 };

        {
            state.update(&mut t);
            assert!(state.overscan.eql(Overscan { above: 3, below: 0 }));
            assert_eq!(15, state.row_data.len());
            assert_eq!(0, state.row_data_range().start);
            assert_eq!(13, state.row_data_range().end);
            assert_eq!(3, state.viewport_start());
            assert_eq!(-3, state.viewport_y(0));
            assert_eq!(0, state.viewport_y(3));

            let mut plain = RenderState::empty();
            plain.update(&mut t);
            let vp = state.viewport_start();
            for y in 0..usize::from(state.rows) {
                let a = &state.row_data[vp + y];
                let b = &plain.row_data[y];
                assert_eq!(b.pin.node, a.pin.node);
                assert_eq!(b.pin.y, a.pin.y);
                assert_eq!(b.raw.bits(), a.raw.bits());
                for (bc, ac) in b.cells.iter().zip(a.cells.iter()) {
                    assert_eq!(bc.bits(), ac.bits());
                }
            }
            assert_eq!(41, row_number(&state, vp).unwrap());
            assert_eq!(38, row_number(&state, 0).unwrap());
            assert_eq!(40, row_number(&state, vp - 1).unwrap());
        }

        {
            t.scroll_viewport(ScrollViewport::Delta(-5));
            state.update(&mut t);
            assert!(state.overscan.eql(Overscan { above: 3, below: 2 }));
            assert_eq!(15, state.row_data.len());
            assert_eq!(0, state.row_data_range().start);
            assert_eq!(15, state.row_data_range().end);

            let vp = state.viewport_start();
            assert_eq!(36, row_number(&state, vp).unwrap());
            assert_eq!(35, row_number(&state, vp - 1).unwrap());
            assert_eq!(
                46,
                row_number(&state, vp + usize::from(state.rows)).unwrap()
            );
            assert_eq!(
                47,
                row_number(&state, vp + usize::from(state.rows) + 1).unwrap()
            );
        }

        {
            t.scroll_viewport(ScrollViewport::Top);
            state.update(&mut t);
            assert_eq!(0, state.overscan.above);
            assert_eq!(2, state.overscan.below);
            assert_eq!(state.viewport_start(), state.row_data_range().start);
            assert_eq!(15, state.row_data.len());
            assert_eq!(0, row_number(&state, state.viewport_start()).unwrap());

            t.scroll_viewport(ScrollViewport::Row(1));
            state.update(&mut t);
            assert_eq!(1, state.overscan.above);
            assert_eq!(2, state.row_data_range().start);
            assert_eq!(15, state.row_data.len());
            assert_eq!(0, row_number(&state, 2).unwrap());
            assert_eq!(1, row_number(&state, 3).unwrap());
        }

        {
            t.scroll_viewport(ScrollViewport::Bottom);
            t.scroll_viewport(ScrollViewport::Delta(-1));
            state.update(&mut t);
            assert!(state.overscan.eql(Overscan { above: 3, below: 1 }));
            assert_eq!(14, state.row_data_range().end);
            assert_eq!(15, state.row_data.len());
        }
    }

    #[test]
    fn overscan_request_change_forces_redraw() {
        let mut t = Terminal::init(Options {
            cols: 10,
            rows: 10,
            max_scrollback_bytes: Some(1_000_000),
            ..Options::default()
        })
        .unwrap();
        write_numbered_lines(&mut t, 50);

        let mut state = RenderState::empty();
        state.update(&mut t);
        state.clean();

        state.update(&mut t);
        assert_eq!(Dirty::False, state.dirty);

        state.overscan_request = Overscan { above: 4, below: 1 };
        state.update(&mut t);
        assert_eq!(Dirty::Full, state.dirty);
        assert_eq!(15, state.row_data.len());
        assert_eq!(4, state.viewport_start());
        assert_eq!(41, row_number(&state, 4).unwrap());

        state.clean();
        state.overscan_request = Overscan::default();
        state.update(&mut t);
        assert_eq!(Dirty::Full, state.dirty);
        assert_eq!(10, state.row_data.len());
        assert_eq!(41, row_number(&state, 0).unwrap());
    }

    #[test]
    fn overscan_row_ids_stable() {
        let mut t = Terminal::init(Options {
            cols: 10,
            rows: 10,
            max_scrollback_bytes: Some(1_000_000),
            ..Options::default()
        })
        .unwrap();
        write_numbered_lines(&mut t, 50);

        let mut state = RenderState::empty();
        state.overscan_request = Overscan { above: 3, below: 2 };
        state.update(&mut t);

        let range = state.row_data_range();
        assert_eq!(0, range.start);
        assert_eq!(13, range.end);
        let mut ids = Vec::new();
        ids.extend(
            state.row_data[range.start..range.end]
                .iter()
                .map(|row| row.id()),
        );

        for i in 0..ids.len() {
            for j in i + 1..ids.len() {
                assert!(!ids[i].eql(ids[j]));
            }
        }

        write_numbered_lines(&mut t, 1);
        state.update(&mut t);
        assert_eq!(13, state.row_data_range().end);
        for (i, id) in ids[1..].iter().enumerate() {
            assert!(id.eql(state.row_data[i].id()));
        }

        t.scroll_viewport(ScrollViewport::Delta(-1));
        state.update(&mut t);
        assert_eq!(14, state.row_data_range().end);
        for (i, id) in ids.iter().enumerate() {
            assert!(id.eql(state.row_data[i].id()));
        }
    }

    #[test]
    fn overscan_row_ids_and_dirty_on_in_place_rewrite() {
        let mut t = terminal(10, 5);

        t.switch_screen_mode(SwitchScreenMode::Mode1049, true)
            .unwrap();
        print(&mut t, "0\n1\n2\n3\n4");
        t.set_top_and_bottom_margin(2, 5);
        t.set_cursor_pos(5, 2);

        let mut state = RenderState::empty();
        state.overscan_request = Overscan { above: 2, below: 2 };
        state.update(&mut t);
        assert!(state.overscan.eql(Overscan::default()));

        let vp = state.viewport_start();
        let mut ids = Vec::new();
        let mut nums = Vec::new();
        for i in vp..vp + 5 {
            ids.push(state.row_data[i].id());
            nums.push(row_number(&state, i));
        }
        state.clean();

        print(&mut t, "\n5");
        state.update(&mut t);
        assert_ne!(Dirty::False, state.dirty);

        for (i, (id, num)) in ids.iter().zip(nums.iter()).enumerate() {
            let index = vp + i;
            let row = &state.row_data[index];
            let new_num = row_number(&state, index);
            let expected = if index == vp { 0 } else { index - vp + 1 };
            assert_eq!(Some(expected), new_num);
            if id.eql(row.id()) && !row.dirty {
                assert_eq!(num, &new_num);
            }
            if num != &new_num {
                assert!(row.dirty);
            }
        }

        for (i, id) in ids.iter().enumerate() {
            assert!(!id.eql(state.row_data[vp + i].id()));
        }
    }

    #[test]
    fn overscan_cursor_in_overscan_row() {
        let mut t = Terminal::init(Options {
            cols: 10,
            rows: 10,
            max_scrollback_bytes: Some(1_000_000),
            ..Options::default()
        })
        .unwrap();
        write_numbered_lines(&mut t, 50);

        let mut state = RenderState::empty();
        state.overscan_request = Overscan { above: 0, below: 2 };

        t.scroll_viewport(ScrollViewport::Delta(-1));
        state.update(&mut t);
        assert_eq!(1, state.overscan.below);
        assert!(state.cursor.viewport.is_none());

        t.scroll_viewport(ScrollViewport::Bottom);
        state.update(&mut t);
        let viewport = state.cursor.viewport.unwrap();
        assert_eq!(state.rows - 1, viewport.y);
        assert_eq!(0, viewport.x);
    }

    #[test]
    fn overscan_selection_on_overscan_rows() {
        let mut t = Terminal::init(Options {
            cols: 10,
            rows: 10,
            max_scrollback_bytes: Some(1_000_000),
            ..Options::default()
        })
        .unwrap();
        write_numbered_lines(&mut t, 50);

        select(&mut t, (0, 8), (2, 9), false);

        let mut state = RenderState::empty();
        state.overscan_request = Overscan { above: 0, below: 2 };

        t.scroll_viewport(ScrollViewport::Delta(-1));
        state.update(&mut t);
        assert_eq!(1, state.overscan.below);

        let vp = state.viewport_start();
        assert_eq!(
            Some([0, 9]),
            state.row_data[vp + usize::from(state.rows) - 1].selection
        );
        assert_eq!(
            Some([0, 2]),
            state.row_data[vp + usize::from(state.rows)].selection
        );
        assert_eq!(
            None,
            state.row_data[vp + usize::from(state.rows) - 2].selection
        );
    }

    fn fixed_image(t: &mut Terminal, image_id: u32) {
        let image = Image {
            id: image_id,
            width: 1,
            height: 1,
            format: Format::Rgb,
            data: Data::Complete(vec![0, 0, 0]),
            ..Image::default()
        };
        let s = t.screens.active_mut();
        s.kitty_images.add_image(&mut s.pages, image).unwrap();
    }

    fn fixed_placement(
        t: &mut Terminal,
        placement_id: u32,
        x: CellCountInt,
        y: CellCountInt,
        columns: u32,
        rows: u32,
    ) {
        let s = t.screens.active_mut();
        let pin = s
            .pages
            .pin(Point::Active(Coordinate { x, y: u32::from(y) }))
            .unwrap();
        let pin = s.pages.track_pin(pin);
        s.kitty_images
            .add_placement(
                &mut s.pages,
                1,
                placement_id,
                Placement {
                    location: Location::Pin(pin),
                    columns,
                    rows,
                    ..Placement::default()
                },
            )
            .unwrap();
    }

    fn relative_placement(
        t: &mut Terminal,
        placement_id: u32,
        parent_id: u32,
        horizontal_offset: i32,
        vertical_offset: i32,
        columns: u32,
        rows: u32,
    ) {
        let s = t.screens.active_mut();
        let parent = PlacementKey {
            image_id: 1,
            placement_id: PlacementId::external(parent_id),
        };
        s.kitty_images
            .add_placement(
                &mut s.pages,
                1,
                placement_id,
                Placement {
                    location: Location::Relative(Relative {
                        parent,
                        horizontal_offset,
                        vertical_offset,
                    }),
                    columns,
                    rows,
                    ..Placement::default()
                },
            )
            .unwrap();
    }

    fn only_placement(state: &RenderState) -> ImagePlacement {
        let mut it = state.image_placement_iterator();
        let p = it.next().expect("expected one placement");
        assert!(it.next().is_none(), "expected only one placement");
        p
    }

    fn placement_by_id(state: &RenderState, id: u32) -> ImagePlacement {
        let mut result = None;
        for p in state.image_placement_iterator() {
            if p.protocol.kitty().placement_id != id {
                continue;
            }
            assert!(result.is_none(), "unexpected duplicate placement");
            result = Some(p);
        }
        result.expect("expected placement")
    }

    #[derive(Clone, Copy)]
    struct Run {
        y: usize,
        x: CellCountInt,
        width: CellCountInt,
        image_id: u32,
        placement_id: u32,
        row: u32,
        col: u32,
    }

    impl Run {
        const fn new(x: CellCountInt, width: CellCountInt) -> Self {
            Self {
                y: 0,
                x,
                width,
                image_id: 0,
                placement_id: 0,
                row: 0,
                col: 0,
            }
        }
    }

    fn case_plain(t: &mut Terminal) {
        print(t, "hello\nworld\n1\n2");
    }

    fn case_single(t: &mut Terminal) {
        print(t, "\u{10EEEE}\u{0305}\u{0305}");
    }

    fn case_column_jump(t: &mut Terminal) {
        print(t, "\u{10EEEE}\u{0305}\u{0305}\u{10EEEE}\u{0305}\u{030E}");
    }

    fn case_explicit_row_col(t: &mut Terminal) {
        print(
            t,
            "\u{10EEEE}\u{0305}\u{0305}\u{10EEEE}\u{0305}\u{030D}\u{10EEEE}\u{0305}\u{030E}",
        );
    }

    fn case_missing_column(t: &mut Terminal) {
        print(
            t,
            "\u{10EEEE}\u{0305}\u{0305}\u{10EEEE}\u{0305}\u{10EEEE}\u{0305}",
        );
    }

    fn case_plain_cells(t: &mut Terminal) {
        print(t, "\u{10EEEE}\u{10EEEE}\u{10EEEE}");
    }

    fn case_styled(t: &mut Terminal) {
        attr(t, Attribute::Fg256(42));
        print(
            t,
            "A\u{10EEEE}\u{0305}\u{030D}\u{10EEEE}\u{10EEEE}B\u{10EEEE}\u{10EEEE}",
        );
    }

    fn case_break_on_text(t: &mut Terminal) {
        print(t, "\u{10EEEE}\u{0305}\u{0305}\u{10EEEE}\u{0305}\u{030D}ABC");
    }

    fn case_start_middle(t: &mut Terminal) {
        print(t, "ABC\u{10EEEE}\u{0305}\u{0305}\u{10EEEE}\u{0305}\u{030D}");
    }

    fn case_image_id_palette(t: &mut Terminal) {
        attr(t, Attribute::Fg256(42));
        print(t, "\u{10EEEE}\u{0305}\u{0305}");
    }

    fn case_image_id_high(t: &mut Terminal) {
        attr(t, Attribute::Fg256(42));
        print(
            t,
            "\u{10EEEE}\u{0305}\u{0305}\u{030E}\u{10EEEE}\u{0305}\u{10EEEE}\u{0305}\u{030E}\u{0305}",
        );
    }

    fn case_placement_id(t: &mut Terminal) {
        attr(t, Attribute::Fg256(42));
        attr(t, Attribute::UnderlineColor256(21));
        print(t, "\u{10EEEE}\u{0305}\u{0305}\u{10EEEE}");
        attr(t, Attribute::UnderlineColor256(22));
        print(t, "\u{10EEEE}");
    }

    fn case_rgb(t: &mut Terminal) {
        attr(t, Attribute::DirectColorFg(RGB::new(1, 2, 3)));
        attr(t, Attribute::UnderlineColor(RGB::new(0, 0, 7)));
        print(
            t,
            "\u{10EEEE}\u{0305}\u{0305}\u{10EEEE}\nx\n\u{10EEEE}\u{030D}\u{0305}\u{10EEEE}\u{10EEEE}",
        );
    }

    #[test]
    fn placeholders_runs() {
        struct Case {
            setup: fn(&mut Terminal),
            runs: Vec<Run>,
        }

        let cases = vec![
            Case {
                setup: case_plain,
                runs: vec![],
            },
            Case {
                setup: case_single,
                runs: vec![Run::new(0, 1)],
            },
            Case {
                setup: case_column_jump,
                runs: vec![
                    Run::new(0, 1),
                    Run {
                        col: 2,
                        ..Run::new(1, 1)
                    },
                ],
            },
            Case {
                setup: case_explicit_row_col,
                runs: vec![Run::new(0, 3)],
            },
            Case {
                setup: case_missing_column,
                runs: vec![Run::new(0, 3)],
            },
            Case {
                setup: case_plain_cells,
                runs: vec![Run::new(0, 3)],
            },
            Case {
                setup: case_styled,
                runs: vec![
                    Run {
                        image_id: 42,
                        col: 1,
                        ..Run::new(1, 3)
                    },
                    Run {
                        image_id: 42,
                        ..Run::new(5, 2)
                    },
                ],
            },
            Case {
                setup: case_break_on_text,
                runs: vec![Run::new(0, 2)],
            },
            Case {
                setup: case_start_middle,
                runs: vec![Run::new(3, 2)],
            },
            Case {
                setup: case_image_id_palette,
                runs: vec![Run {
                    image_id: 42,
                    ..Run::new(0, 1)
                }],
            },
            Case {
                setup: case_image_id_high,
                runs: vec![
                    Run {
                        image_id: 42 | (2 << 24),
                        ..Run::new(0, 2)
                    },
                    Run {
                        image_id: 42,
                        col: 2,
                        ..Run::new(2, 1)
                    },
                ],
            },
            Case {
                setup: case_placement_id,
                runs: vec![
                    Run {
                        image_id: 42,
                        placement_id: 21,
                        ..Run::new(0, 2)
                    },
                    Run {
                        image_id: 42,
                        placement_id: 22,
                        ..Run::new(2, 1)
                    },
                ],
            },
            Case {
                setup: case_rgb,
                runs: vec![
                    Run {
                        y: 0,
                        x: 0,
                        width: 2,
                        image_id: 0x010203,
                        placement_id: 7,
                        row: 0,
                        col: 0,
                    },
                    Run {
                        y: 2,
                        x: 0,
                        width: 3,
                        image_id: 0x010203,
                        placement_id: 7,
                        row: 1,
                        col: 0,
                    },
                ],
            },
        ];

        for case in cases {
            let mut t = terminal(10, 5);
            t.modes.set(Mode::GraphemeCluster, true);
            (case.setup)(&mut t);

            let mut state = RenderState::empty();
            state.update(&mut t);

            let mut actual = Vec::new();
            for (y, row) in state.row_data.iter().enumerate() {
                for run in &row.placeholders {
                    actual.push(Run {
                        y,
                        x: run.x,
                        width: run.width,
                        image_id: run.image_id,
                        placement_id: run.placement_id,
                        row: run.row,
                        col: run.col,
                    });
                }
            }
            assert_eq!(case.runs.len(), actual.len());
            for (expected, found) in case.runs.iter().zip(actual.iter()) {
                assert_eq!(expected.y, found.y);
                assert_eq!(expected.x, found.x);
                assert_eq!(expected.width, found.width);
                assert_eq!(expected.image_id, found.image_id);
                assert_eq!(expected.placement_id, found.placement_id);
                assert_eq!(expected.row, found.row);
                assert_eq!(expected.col, found.col);
            }

            let mut it = state.image_placement_iterator();
            assert!(it.next().is_none());
        }
    }

    fn virtual_image(t: &mut Terminal, width: u32, height: u32) {
        let image = Image {
            id: 1,
            width,
            height,
            format: Format::Rgb,
            data: Data::Complete(vec![0; (width * height * 3) as usize]),
            ..Image::default()
        };
        let s = t.screens.active_mut();
        s.kitty_images.add_image(&mut s.pages, image).unwrap();
    }

    fn virtual_placement(t: &mut Terminal, placement_id: u32, columns: u32, rows: u32) {
        let s = t.screens.active_mut();
        s.kitty_images
            .add_placement(
                &mut s.pages,
                1,
                placement_id,
                Placement {
                    location: Location::Virtual,
                    columns,
                    rows,
                    ..Placement::default()
                },
            )
            .unwrap();
    }

    #[test]
    fn placeholders_resolved_virtual_placements() {
        let mut t = terminal(10, 5);
        t.width_px = 100;
        t.height_px = 50;
        t.modes.set(Mode::GraphemeCluster, true);

        virtual_image(&mut t, 10, 10);
        virtual_placement(&mut t, 1, 2, 2);
        attr(&mut t, Attribute::Fg256(1));
        attr(&mut t, Attribute::UnderlineColor256(1));
        t.screens.active_mut().cursor_absolute(3, 1);
        print(&mut t, "\u{10EEEE}\u{0305}\u{0305}\u{10EEEE}");
        t.screens.active_mut().cursor_absolute(3, 2);
        print(&mut t, "\u{10EEEE}\u{030D}\u{0305}\u{10EEEE}");

        let mut state = RenderState::empty();
        state.update(&mut t);

        let mut it = state.image_placement_iterator();
        for y in 0..2 {
            let p = it.next().unwrap();
            assert_eq!(KittyPlacementKind::Virtual, p.protocol.kitty().kind);
            assert_eq!(1, p.image_id);
            assert_eq!(1, p.protocol.kitty().placement_id);
            assert_eq!(3, p.x);
            assert_eq!(y + 1, p.y);
            assert_eq!(2, p.cols);
            assert_eq!(1, p.rows);
            assert_eq!(20, p.width);
            assert_eq!(10, p.height);
            assert_eq!(0, p.source_x);
            assert_eq!((y as u32) * 5, p.source_y);
            assert_eq!(10, p.source_width);
            assert_eq!(5, p.source_height);
            assert_eq!(-1, p.z);
            assert_eq!(ImageLayer::BelowText, p.layer);
            let generation = t
                .screens
                .active()
                .kitty_images
                .image_by_id(1)
                .unwrap()
                .generation;
            assert_eq!(generation, p.image_generation);
        }
        assert!(it.next().is_none());
    }

    #[test]
    fn placeholders_only_dirty_rows_are_resolved_again() {
        let mut t = terminal(10, 5);
        t.width_px = 100;
        t.height_px = 50;
        t.modes.set(Mode::GraphemeCluster, true);

        virtual_image(&mut t, 10, 10);
        virtual_placement(&mut t, 1, 2, 2);
        attr(&mut t, Attribute::Fg256(1));
        attr(&mut t, Attribute::UnderlineColor256(1));
        print(&mut t, "\u{10EEEE}\u{0305}\u{0305}\u{10EEEE}\n");
        print(&mut t, "\u{10EEEE}\u{030D}\u{0305}\u{10EEEE}");

        let mut state = RenderState::empty();
        state.update(&mut t);

        let poison = 12345;
        for row in &mut state.row_data[0..2] {
            assert_eq!(1, row.placeholders.len());
            assert_eq!(PlaceholderState::Visible, row.placeholders[0].state);
            row.placeholders[0].geometry.width = poison;
        }

        state.update(&mut t);
        assert_eq!(poison, state.row_data[0].placeholders[0].geometry.width);
        assert_eq!(poison, state.row_data[1].placeholders[0].geometry.width);

        let pin = {
            let pages = &mut t.screens.active_mut().pages;
            pages.pin(Point::Active(Coordinate { x: 0, y: 1 })).unwrap()
        };
        t.screens.active_mut().pages.pin_mark_dirty(pin);
        state.update(&mut t);
        assert_eq!(poison, state.row_data[0].placeholders[0].geometry.width);
        assert_eq!(20, state.row_data[1].placeholders[0].geometry.width);

        t.screens.active_mut().kitty_images.mark_mutated();
        state.update(&mut t);
        assert_eq!(20, state.row_data[0].placeholders[0].geometry.width);

        state.row_data[0].placeholders[0].geometry.width = poison;
        t.width_px = 200;
        state.update(&mut t);
        assert_eq!(20, state.row_data[0].placeholders[0].geometry.width);
        assert_eq!(10, state.row_data[0].placeholders[0].geometry.offset_x);
    }

    #[test]
    fn placeholders_relative_placement_rooted_at_virtual_placement() {
        let mut t = terminal(10, 5);
        t.width_px = 100;
        t.height_px = 50;
        t.modes.set(Mode::GraphemeCluster, true);

        virtual_image(&mut t, 10, 10);
        virtual_placement(&mut t, 1, 2, 2);
        attr(&mut t, Attribute::Fg256(1));
        attr(&mut t, Attribute::UnderlineColor256(1));

        t.screens.active_mut().cursor_absolute(3, 1);
        print(&mut t, "\u{10EEEE}\u{0305}\u{0305}");
        t.screens.active_mut().cursor_absolute(1, 2);
        print(&mut t, "\u{10EEEE}\u{030D}\u{0305}");

        {
            let s = t.screens.active_mut();
            let parent = PlacementKey {
                image_id: 1,
                placement_id: PlacementId::external(1),
            };
            s.kitty_images
                .add_placement(
                    &mut s.pages,
                    1,
                    2,
                    Placement {
                        location: Location::Relative(Relative {
                            parent,
                            horizontal_offset: 1,
                            vertical_offset: 2,
                        }),
                        columns: 1,
                        rows: 1,
                        z: 5,
                        ..Placement::default()
                    },
                )
                .unwrap();
        }

        let mut state = RenderState::empty();
        state.update(&mut t);

        let mut it = state.image_placement_iterator();
        assert_eq!(
            KittyPlacementKind::Virtual,
            it.next().unwrap().protocol.kitty().kind
        );
        assert_eq!(
            KittyPlacementKind::Virtual,
            it.next().unwrap().protocol.kitty().kind
        );
        let child = it.next().unwrap();
        assert_eq!(KittyPlacementKind::Relative, child.protocol.kitty().kind);
        assert_eq!(1, child.image_id);
        assert_eq!(2, child.protocol.kitty().placement_id);
        assert_eq!(ImageLayer::AboveText, child.layer);
        assert_eq!(2, child.x);
        assert_eq!(3, child.y);
        assert_eq!(1, child.cols);
        assert_eq!(1, child.rows);
        assert_eq!(10, child.width);
        assert_eq!(10, child.height);
        assert_eq!(5, child.z);
        assert!(it.next().is_none());

        t.screens.active_mut().cursor_absolute(0, 3);
        print(&mut t, "\u{10EEEE}\u{0305}\u{0305}");
        state.update(&mut t);
        let mut it = state.image_placement_iterator();
        for _ in 0..3 {
            assert_eq!(
                KittyPlacementKind::Virtual,
                it.next().unwrap().protocol.kitty().kind
            );
        }
        let moved = it.next().unwrap();
        assert_eq!(1, moved.x);
        assert_eq!(3, moved.y);
        assert!(it.next().is_none());

        t.erase_display(EraseDisplay::Complete, false);
        state.update(&mut t);
        let mut it = state.image_placement_iterator();
        assert!(it.next().is_none());
    }

    fn setup_kitty(t: &mut Terminal) {
        t.width_px = 100;
        t.height_px = 50;
    }

    #[test]
    fn kitty_streamed_image_disappears_after_complete_erase() {
        let mut t = terminal(10, 5);
        setup_kitty(&mut t);
        // SAFETY: `t` lives until the stream is dropped at the end of the test.
        let mut stream = unsafe { t.vt_stream() };
        stream.next_slice(b"\x1b_Ga=T,t=d,f=24,s=1,v=1,i=1,c=2,r=2,C=1,q=2;/wAA\x1b\\");

        let mut state = RenderState::empty();
        state.update(&mut t);
        assert_eq!(1, only_placement(&state).image_id);
        assert_eq!(1, state.image_pixels().len());

        stream.next_slice(b"\x1b[H\x1b[2J");
        state.update(&mut t);
        assert!(state.image_placement_iterator().next().is_none());
        assert!(state.image_pixels().is_empty());

        stream.next_slice(b"\x1b[?1049h");
        state.update(&mut t);
        stream.next_slice(b"\x1b[?1049l");
        state.update(&mut t);
        assert!(state.image_placement_iterator().next().is_none());
    }

    #[test]
    fn kitty_scroll_clear_preserves_images_wholly_in_history() {
        let mut t = terminal(10, 5);
        setup_kitty(&mut t);
        // SAFETY: `t` lives until the stream is dropped at the end of the test.
        let mut stream = unsafe { t.vt_stream() };
        // Only the first row has text. Both images start there, but the
        // second extends below it and would still be visible after scrolling.
        stream.next_slice(b"output\r");
        stream.next_slice(b"\x1b_Ga=T,t=d,f=24,s=1,v=1,i=1,c=1,r=1,C=1,q=2;/wAA\x1b\\");
        stream.next_slice(b"\x1b[3G\x1b_Ga=T,t=d,f=24,s=1,v=1,i=2,c=1,r=2,C=1,q=2;AP8A\x1b\\");

        let mut state = RenderState::empty();
        state.update(&mut t);
        assert_eq!(2, state.image_placement_iterator().count());

        stream.next_slice(b"\x1b[22J");
        state.update(&mut t);
        assert!(state.image_placement_iterator().next().is_none());

        t.scroll_viewport(ScrollViewport::Top);
        state.update(&mut t);
        assert_eq!(1, only_placement(&state).image_id);
    }

    #[test]
    fn fixed_pin_placement_in_viewport() {
        let mut t = terminal(10, 10);
        t.width_px = 100;
        t.height_px = 100;

        fixed_image(&mut t, 1);
        {
            let s = t.screens.active_mut();
            let pin = s
                .pages
                .pin(Point::Active(Coordinate { x: 2, y: 1 }))
                .unwrap();
            let pin = s.pages.track_pin(pin);
            s.kitty_images
                .add_placement(
                    &mut s.pages,
                    1,
                    7,
                    Placement {
                        location: Location::Pin(pin),
                        columns: 3,
                        rows: 2,
                        x_offset: 4,
                        y_offset: 3,
                        z: -5,
                        ..Placement::default()
                    },
                )
                .unwrap();
        }

        let mut state = RenderState::empty();
        state.update(&mut t);

        let p = only_placement(&state);
        let storage = &t.screens.active().kitty_images;
        let image = storage.image_by_id(1).unwrap();
        let key = PlacementKey {
            image_id: 1,
            placement_id: PlacementId::external(7),
        };
        let sp = storage.placements.get(&key).unwrap();
        let metrics = CellMetrics::new(t.cols, t.rows, t.width_px, t.height_px);
        let grid = sp.grid_size(image, &metrics);
        let (dest_width, dest_height) = sp.pixel_size(image, &metrics);
        let (offset_x, offset_y) = sp.cell_offset(&metrics);
        let source = sp.source_rect(image);
        assert_eq!(KittyPlacementKind::Fixed, p.protocol.kitty().kind);
        assert_eq!(7, p.protocol.kitty().placement_id);
        assert_eq!(1, p.image_id);
        assert_eq!(image.generation, p.image_generation);
        assert_eq!(2, p.x);
        assert_eq!(1, p.y);
        assert_eq!(3, p.cols);
        assert_eq!(2, p.rows);
        assert_eq!(grid.cols, p.cols);
        assert_eq!(grid.rows, p.rows);
        assert_eq!(4, p.offset_x);
        assert_eq!(3, p.offset_y);
        assert_eq!(offset_x, p.offset_x);
        assert_eq!(offset_y, p.offset_y);
        assert_eq!(dest_width, p.width);
        assert_eq!(dest_height, p.height);
        assert_eq!(source.x, p.source_x);
        assert_eq!(source.y, p.source_y);
        assert_eq!(source.width, p.source_width);
        assert_eq!(source.height, p.source_height);
        assert_eq!(-5, p.z);
        assert_eq!(ImageLayer::BelowText, p.layer);
    }

    #[test]
    fn fixed_scrolled_partially_above_the_viewport() {
        let mut t = Terminal::init(Options {
            cols: 10,
            rows: 5,
            max_scrollback_bytes: None,
            ..Options::default()
        })
        .unwrap();
        setup_kitty(&mut t);

        fixed_image(&mut t, 1);
        fixed_placement(&mut t, 1, 1, 0, 2, 3);

        let mut state = RenderState::empty();
        state.overscan_request = Overscan { above: 1, below: 0 };
        state.update(&mut t);
        {
            let p = only_placement(&state);
            assert_eq!(1, p.x);
            assert_eq!(0, p.y);
        }

        t.set_cursor_pos(5, 1);
        t.index().unwrap();
        t.index().unwrap();
        state.update(&mut t);
        assert_eq!(1, state.overscan.above);
        {
            let p = only_placement(&state);
            assert_eq!(1, p.x);
            assert_eq!(-2, p.y);
            assert_eq!(2, p.cols);
            assert_eq!(3, p.rows);
            assert_eq!(20, p.width);
            assert_eq!(30, p.height);
        }

        t.scroll_viewport(ScrollViewport::Delta(-1));
        state.update(&mut t);
        {
            let p = only_placement(&state);
            assert_eq!(-1, p.y);
            assert_eq!(30, p.height);
        }

        t.scroll_viewport(ScrollViewport::Bottom);
        t.index().unwrap();
        state.update(&mut t);
        assert_eq!(-3, only_placement(&state).y);

        t.index().unwrap();
        state.update(&mut t);
        let mut it = state.image_placement_iterator();
        assert!(it.next().is_none());
    }

    #[test]
    fn fixed_pin_on_a_page_above_the_captured_rows() {
        let mut t = Terminal::init(Options {
            cols: 10,
            rows: 5,
            max_scrollback_bytes: None,
            ..Options::default()
        })
        .unwrap();
        setup_kitty(&mut t);
        let first = t.screens.active().pages.first().unwrap();
        let page_rows = {
            let pages = &t.screens.active().pages;
            pages.node_capacity(first).rows
        };

        fixed_image(&mut t, 1);
        let distance = page_rows + 6;
        t.set_cursor_pos(5, 1);
        for _ in 0..distance {
            t.index().unwrap();
        }
        assert_eq!(
            t.screens.active().pages.next_node(first).unwrap(),
            t.screens.active().pages.get_top_left(Tag::Viewport).node
        );

        {
            let s = t.screens.active_mut();
            let top = Pin::at(first, 1, 0);
            let pin = s.pages.track_pin(top);
            s.kitty_images
                .add_placement(
                    &mut s.pages,
                    1,
                    1,
                    Placement {
                        location: Location::Pin(pin),
                        columns: 1,
                        rows: (distance + 2) as u32,
                        ..Placement::default()
                    },
                )
                .unwrap();
            let pin = s.pages.track_pin(top);
            s.kitty_images
                .add_placement(
                    &mut s.pages,
                    1,
                    2,
                    Placement {
                        location: Location::Pin(pin),
                        columns: 1,
                        rows: distance as u32,
                        ..Placement::default()
                    },
                )
                .unwrap();
        }

        let mut state = RenderState::empty();
        state.update(&mut t);

        assert_eq!(1, state.kitty.chunks.len());
        assert_ne!(first, state.kitty.chunks[0].node);

        let p = only_placement(&state);
        assert_eq!(1, p.protocol.kitty().placement_id);
        assert_eq!(1, p.x);
        assert_eq!(-(distance as i32), p.y);
        assert_eq!((distance + 2) as u32, p.rows);
    }

    #[test]
    fn fixed_row_index_of_pin_walks_pages_above_and_below() {
        let mut t = Terminal::init(Options {
            cols: 10,
            rows: 5,
            max_scrollback_bytes: None,
            ..Options::default()
        })
        .unwrap();
        setup_kitty(&mut t);
        let first = t.screens.active().pages.first().unwrap();
        let page_rows = t.screens.active().pages.node_capacity(first).rows as isize;

        fixed_image(&mut t, 1);
        fixed_placement(&mut t, 1, 0, 0, 1, 1);
        t.set_cursor_pos(5, 1);
        for _ in 0..(2 * page_rows + 10) {
            t.index().unwrap();
        }
        let middle = t.screens.active().pages.next_node(first).unwrap();
        let last = t.screens.active().pages.next_node(middle).unwrap();
        t.scroll_viewport(ScrollViewport::Top);
        t.scroll_viewport(ScrollViewport::Delta(page_rows + 3));
        assert_eq!(
            middle,
            t.screens.active().pages.get_top_left(Tag::Viewport).node
        );

        let mut state = RenderState::empty();
        state.update(&mut t);
        let chunks = &state.kitty.chunks;
        assert_eq!(1, chunks.len());
        assert_eq!(middle, chunks[0].node);
        assert_eq!(0, chunks[0].index);
        assert_eq!(3, chunks[0].start);
        let captured = 5;

        let pages = &t.screens.active().pages;
        assert_eq!(
            Some(0),
            Kitty::row_index_of_pin(chunks, pages, Pin::at(middle, 0, 3), captured, 1, 0)
        );
        assert_eq!(
            Some(-3),
            Kitty::row_index_of_pin(chunks, pages, Pin::at(middle, 0, 0), captured, 1, 0)
        );
        assert_eq!(
            Some(7),
            Kitty::row_index_of_pin(chunks, pages, Pin::at(middle, 0, 10), captured, 1, 0)
        );

        let above = Pin::at(first, 0, (page_rows - 1) as CellCountInt);
        assert_eq!(
            Some(-4),
            Kitty::row_index_of_pin(chunks, pages, above, captured, 5, 0)
        );
        assert_eq!(
            Some(-4),
            Kitty::row_index_of_pin(chunks, pages, above, captured, 1, 4)
        );
        assert_eq!(
            None,
            Kitty::row_index_of_pin(chunks, pages, above, captured, 4, 0)
        );
        assert_eq!(
            None,
            Kitty::row_index_of_pin(chunks, pages, above, captured, 4, -2)
        );
        let first_top = Pin::at(first, 0, 0);
        assert_eq!(
            Some(-3 - page_rows),
            Kitty::row_index_of_pin(
                chunks,
                pages,
                first_top,
                captured,
                (page_rows + 4) as u32,
                0
            )
        );

        let below_index = -3 + t.screens.active().pages.node_rows(middle) as isize;
        let below = Pin::at(last, 0, 0);
        assert_eq!(
            None,
            Kitty::row_index_of_pin(chunks, pages, below, captured, 100, 0)
        );
        assert_eq!(
            Some(below_index),
            Kitty::row_index_of_pin(
                chunks,
                pages,
                below,
                captured,
                1,
                (captured - 1 - below_index) as i32
            )
        );
        assert_eq!(
            None,
            Kitty::row_index_of_pin(
                chunks,
                pages,
                below,
                captured,
                1,
                (captured - below_index) as i32
            )
        );
        let below2 = Pin::at(last, 0, 2);
        assert_eq!(
            Some(below_index + 2),
            Kitty::row_index_of_pin(
                chunks,
                pages,
                below2,
                captured,
                1,
                -(below_index + 2) as i32
            )
        );
    }

    #[test]
    fn fixed_region_scroll_moves_the_placement_without_a_generation_change() {
        let mut t = terminal(10, 6);
        t.width_px = 100;
        t.height_px = 60;
        t.switch_screen_mode(SwitchScreenMode::Mode1049, true)
            .unwrap();

        fixed_image(&mut t, 1);
        fixed_placement(&mut t, 1, 2, 3, 1, 1);

        let mut state = RenderState::empty();
        state.update(&mut t);
        assert_eq!(3, only_placement(&state).y);

        let poison = 12345;
        state.kitty.roots[0].placement.width = poison;

        let generation = t.screens.active().kitty_images.generation;
        t.set_top_and_bottom_margin(2, 5);
        t.set_cursor_pos(5, 1);
        t.index().unwrap();
        assert_eq!(generation, t.screens.active().kitty_images.generation);
        state.update(&mut t);
        {
            let p = only_placement(&state);
            assert_eq!(2, p.x);
            assert_eq!(2, p.y);
            assert_eq!(poison, p.width);
        }

        t.screens.active_mut().kitty_images.mark_mutated();
        state.update(&mut t);
        assert_eq!(10, only_placement(&state).width);
    }

    #[test]
    fn fixed_viewport_scroll_does_not_rebuild_roots() {
        let mut t = Terminal::init(Options {
            cols: 10,
            rows: 5,
            max_scrollback_bytes: None,
            ..Options::default()
        })
        .unwrap();
        setup_kitty(&mut t);

        fixed_image(&mut t, 1);
        fixed_placement(&mut t, 1, 0, 2, 1, 2);
        t.set_cursor_pos(5, 1);
        for _ in 0..3 {
            t.index().unwrap();
        }

        let mut state = RenderState::empty();
        state.update(&mut t);
        assert_eq!(-1, only_placement(&state).y);
        let poison = 12345;
        state.kitty.roots[0].placement.width = poison;

        t.scroll_viewport(ScrollViewport::Delta(-2));
        state.update(&mut t);
        let p = only_placement(&state);
        assert_eq!(1, p.y);
        assert_eq!(poison, p.width);
    }

    #[test]
    fn fixed_dirty_row_with_only_fixed_placements_skips_the_slow_path() {
        let mut t = terminal(10, 5);
        setup_kitty(&mut t);

        fixed_image(&mut t, 1);
        fixed_placement(&mut t, 1, 0, 1, 1, 1);

        let mut state = RenderState::empty();
        state.update(&mut t);
        let poison = 12345;
        state.kitty.placed[0].width = poison;

        for row in &mut state.row_data {
            row.dirty = false;
        }
        let pin = {
            let pages = &mut t.screens.active_mut().pages;
            pages.pin(Point::Active(Coordinate { x: 0, y: 3 })).unwrap()
        };
        t.screens.active_mut().pages.pin_mark_dirty(pin);
        state.update(&mut t);
        assert!(state.row_data[3].dirty);
        assert_eq!(poison, only_placement(&state).width);
    }

    #[test]
    fn fixed_garbage_pin_is_skipped() {
        let mut t = Terminal::init(Options {
            cols: 10,
            rows: 5,
            max_scrollback_bytes: None,
            ..Options::default()
        })
        .unwrap();
        setup_kitty(&mut t);

        let page_rows = {
            let pages = &t.screens.active().pages;
            let first = pages.first().unwrap();
            pages.node_capacity(first).rows
        };
        let distance = page_rows + 6;
        fixed_image(&mut t, 1);
        fixed_placement(&mut t, 1, 0, 0, 1, (distance + 2) as u32);
        t.set_cursor_pos(5, 1);
        for _ in 0..distance {
            t.index().unwrap();
        }

        let mut state = RenderState::empty();
        state.update(&mut t);
        assert_eq!(-(distance as i32), only_placement(&state).y);

        let generation = t.screens.active().kitty_images.generation;
        t.set_scrollback_max_lines(Some(1));
        assert_eq!(generation, t.screens.active().kitty_images.generation);
        assert_eq!(1, t.screens.active().kitty_images.placements.len());
        let key = PlacementKey {
            image_id: 1,
            placement_id: PlacementId::external(1),
        };
        let pin_id = match t
            .screens
            .active()
            .kitty_images
            .placements
            .get(&key)
            .unwrap()
            .location
        {
            Location::Pin(id) => id,
            _ => panic!("expected pin placement"),
        };
        assert!(t.screens.active().pages.pin_get(pin_id).garbage);

        state.update(&mut t);
        let mut it = state.image_placement_iterator();
        assert!(it.next().is_none());
    }

    #[test]
    fn fixed_screen_switch_rebuilds_roots() {
        let mut t = terminal(10, 5);
        setup_kitty(&mut t);

        fixed_image(&mut t, 1);
        fixed_placement(&mut t, 1, 3, 2, 1, 1);

        let mut state = RenderState::empty();
        state.update(&mut t);
        assert_eq!(3, only_placement(&state).x);

        t.switch_screen_mode(SwitchScreenMode::Mode1049, true)
            .unwrap();
        state.update(&mut t);
        let mut it = state.image_placement_iterator();
        assert!(it.next().is_none());

        t.switch_screen_mode(SwitchScreenMode::Mode1049, false)
            .unwrap();
        state.update(&mut t);
        let p = only_placement(&state);
        assert_eq!(3, p.x);
        assert_eq!(2, p.y);
    }

    #[test]
    fn fixed_relative_child_at_parent_plus_positive_offsets() {
        let mut t = terminal(10, 10);
        t.width_px = 100;
        t.height_px = 100;

        fixed_image(&mut t, 1);
        fixed_placement(&mut t, 1, 2, 1, 1, 1);
        relative_placement(&mut t, 2, 1, 3, 2, 2, 3);

        let mut state = RenderState::empty();
        state.update(&mut t);

        let parent = placement_by_id(&state, 1);
        assert_eq!(KittyPlacementKind::Fixed, parent.protocol.kitty().kind);
        assert_eq!(2, parent.x);
        assert_eq!(1, parent.y);

        let child = placement_by_id(&state, 2);
        assert_eq!(KittyPlacementKind::Relative, child.protocol.kitty().kind);
        assert_eq!(1, child.image_id);
        assert_eq!(5, child.x);
        assert_eq!(3, child.y);
        assert_eq!(2, child.cols);
        assert_eq!(3, child.rows);
        assert_eq!(20, child.width);
        assert_eq!(30, child.height);
    }

    #[test]
    fn fixed_relative_child_with_negative_offsets() {
        let mut t = terminal(10, 10);
        t.width_px = 100;
        t.height_px = 100;

        fixed_image(&mut t, 1);
        fixed_placement(&mut t, 1, 0, 0, 1, 1);
        relative_placement(&mut t, 2, 1, -1, -1, 2, 2);

        let mut state = RenderState::empty();
        state.update(&mut t);

        let child = placement_by_id(&state, 2);
        assert_eq!(KittyPlacementKind::Relative, child.protocol.kitty().kind);
        assert_eq!(-1, child.x);
        assert_eq!(-1, child.y);
        assert_eq!(2, child.cols);
        assert_eq!(2, child.rows);
    }

    #[test]
    fn fixed_relative_chain_two_levels_deep() {
        let mut t = terminal(10, 10);
        t.width_px = 100;
        t.height_px = 100;

        fixed_image(&mut t, 1);
        fixed_placement(&mut t, 1, 1, 1, 1, 1);
        relative_placement(&mut t, 2, 1, 1, 1, 1, 1);
        relative_placement(&mut t, 3, 2, 2, 1, 1, 1);

        let mut state = RenderState::empty();
        state.update(&mut t);

        let child = placement_by_id(&state, 2);
        assert_eq!(2, child.x);
        assert_eq!(2, child.y);
        let grandchild = placement_by_id(&state, 3);
        assert_eq!(
            KittyPlacementKind::Relative,
            grandchild.protocol.kitty().kind
        );
        assert_eq!(4, grandchild.x);
        assert_eq!(3, grandchild.y);
    }

    #[test]
    fn fixed_relative_to_a_parent_above_the_captured_rows() {
        let mut t = Terminal::init(Options {
            cols: 10,
            rows: 5,
            max_scrollback_bytes: None,
            ..Options::default()
        })
        .unwrap();
        setup_kitty(&mut t);
        let first = t.screens.active().pages.first().unwrap();
        let page_rows = {
            let pages = &t.screens.active().pages;
            pages.node_capacity(first).rows
        };

        let distance = page_rows + 6;
        fixed_image(&mut t, 1);
        fixed_placement(&mut t, 1, 1, 0, 1, 1);
        relative_placement(&mut t, 2, 1, 2, (distance + 1) as i32, 1, 1);
        t.set_cursor_pos(5, 1);
        for _ in 0..distance {
            t.index().unwrap();
        }
        assert_eq!(
            t.screens.active().pages.next_node(first).unwrap(),
            t.screens.active().pages.get_top_left(Tag::Viewport).node
        );

        let mut state = RenderState::empty();
        state.update(&mut t);

        assert_eq!(1, state.kitty.chunks.len());
        assert_ne!(first, state.kitty.chunks[0].node);
        let p = only_placement(&state);
        assert_eq!(KittyPlacementKind::Relative, p.protocol.kitty().kind);
        assert_eq!(2, p.protocol.kitty().placement_id);
        assert_eq!(3, p.x);
        assert_eq!(1, p.y);
    }

    #[test]
    fn fixed_relative_to_a_parent_below_the_captured_rows() {
        let mut t = Terminal::init(Options {
            cols: 10,
            rows: 5,
            max_scrollback_bytes: None,
            ..Options::default()
        })
        .unwrap();
        setup_kitty(&mut t);
        let first = t.screens.active().pages.first().unwrap();
        let page_rows = {
            let pages = &t.screens.active().pages;
            pages.node_capacity(first).rows
        };

        t.set_cursor_pos(5, 1);
        for _ in 0..(page_rows + 10) {
            t.index().unwrap();
        }
        fixed_image(&mut t, 1);
        fixed_placement(&mut t, 1, 1, 0, 1, 1);
        let parent_y = {
            let pages = &t.screens.active().pages;
            let pin = pages.pin(Point::Active(Coordinate { x: 1, y: 0 })).unwrap();
            assert_ne!(first, pin.node);
            pages.point_from_pin(Tag::Screen, pin).unwrap().coord().y as i32
        };

        relative_placement(&mut t, 2, 1, 1, 1 - parent_y, 1, 1);
        t.scroll_viewport(ScrollViewport::Top);

        let mut state = RenderState::empty();
        state.update(&mut t);

        assert_eq!(1, state.kitty.chunks.len());
        assert_eq!(first, state.kitty.chunks[0].node);
        let p = only_placement(&state);
        assert_eq!(KittyPlacementKind::Relative, p.protocol.kitty().kind);
        assert_eq!(2, p.x);
        assert_eq!(1, p.y);
    }

    #[test]
    fn fixed_relative_with_a_broken_chain_is_not_drawn() {
        let mut t = terminal(10, 5);
        setup_kitty(&mut t);

        fixed_image(&mut t, 1);
        fixed_placement(&mut t, 1, 1, 1, 1, 1);
        relative_placement(&mut t, 2, 99, 1, 1, 1, 1);

        let mut state = RenderState::empty();
        state.update(&mut t);

        let p = only_placement(&state);
        assert_eq!(1, p.protocol.kitty().placement_id);
        assert_eq!(1, state.kitty.roots.len());
    }

    #[test]
    fn fixed_relative_to_a_parent_with_a_garbage_pin_is_not_drawn() {
        let mut t = Terminal::init(Options {
            cols: 10,
            rows: 5,
            max_scrollback_bytes: None,
            ..Options::default()
        })
        .unwrap();
        setup_kitty(&mut t);

        let page_rows = {
            let pages = &t.screens.active().pages;
            let first = pages.first().unwrap();
            pages.node_capacity(first).rows
        };
        let distance = page_rows + 6;
        fixed_image(&mut t, 1);
        fixed_placement(&mut t, 1, 0, 0, 1, 1);
        relative_placement(&mut t, 2, 1, 0, (distance + 1) as i32, 1, 1);
        t.set_cursor_pos(5, 1);
        for _ in 0..distance {
            t.index().unwrap();
        }

        let mut state = RenderState::empty();
        state.update(&mut t);
        assert_eq!(2, only_placement(&state).protocol.kitty().placement_id);

        let generation = t.screens.active().kitty_images.generation;
        t.set_scrollback_max_lines(Some(1));
        assert_eq!(generation, t.screens.active().kitty_images.generation);
        let key = PlacementKey {
            image_id: 1,
            placement_id: PlacementId::external(1),
        };
        let pin_id = match t
            .screens
            .active()
            .kitty_images
            .placements
            .get(&key)
            .unwrap()
            .location
        {
            Location::Pin(id) => id,
            _ => panic!("expected pin placement"),
        };
        assert!(t.screens.active().pages.pin_get(pin_id).garbage);
        state.update(&mut t);
        let mut it = state.image_placement_iterator();
        assert!(it.next().is_none());
    }

    #[test]
    fn fixed_relative_moves_with_its_parent_on_a_region_scroll() {
        let mut t = terminal(10, 6);
        t.width_px = 100;
        t.height_px = 60;
        t.switch_screen_mode(SwitchScreenMode::Mode1049, true)
            .unwrap();

        fixed_image(&mut t, 1);
        fixed_placement(&mut t, 1, 2, 3, 1, 1);
        relative_placement(&mut t, 2, 1, 1, 1, 1, 1);

        let mut state = RenderState::empty();
        state.update(&mut t);
        assert_eq!(3, placement_by_id(&state, 1).y);
        assert_eq!(4, placement_by_id(&state, 2).y);
        let placements_generation = state.image_placements_generation();

        let generation = t.screens.active().kitty_images.generation;
        t.set_top_and_bottom_margin(2, 5);
        t.set_cursor_pos(5, 1);
        t.index().unwrap();
        assert_eq!(generation, t.screens.active().kitty_images.generation);
        state.update(&mut t);
        {
            let parent = placement_by_id(&state, 1);
            assert_eq!(2, parent.x);
            assert_eq!(2, parent.y);
            let child = placement_by_id(&state, 2);
            assert_eq!(3, child.x);
            assert_eq!(3, child.y);
        }
        assert_ne!(placements_generation, state.image_placements_generation());
    }

    #[test]
    fn placeholders_relative_rooted_at_virtual_placement_in_an_overscan_row() {
        let mut t = Terminal::init(Options {
            cols: 10,
            rows: 5,
            max_scrollback_bytes: None,
            ..Options::default()
        })
        .unwrap();
        setup_kitty(&mut t);
        t.modes.set(Mode::GraphemeCluster, true);

        fixed_image(&mut t, 1);
        virtual_placement(&mut t, 1, 1, 1);
        {
            let s = t.screens.active_mut();
            let parent = PlacementKey {
                image_id: 1,
                placement_id: PlacementId::external(1),
            };
            s.kitty_images
                .add_placement(
                    &mut s.pages,
                    1,
                    2,
                    Placement {
                        location: Location::Relative(Relative {
                            parent,
                            horizontal_offset: 1,
                            vertical_offset: 2,
                        }),
                        columns: 1,
                        rows: 1,
                        ..Placement::default()
                    },
                )
                .unwrap();
        }

        attr(&mut t, Attribute::Fg256(1));
        attr(&mut t, Attribute::UnderlineColor256(1));
        t.screens.active_mut().cursor_absolute(3, 0);
        print(&mut t, "\u{10EEEE}\u{0305}\u{0305}");
        attr(&mut t, Attribute::Unset);
        t.set_cursor_pos(5, 1);
        t.index().unwrap();

        let mut state = RenderState::empty();
        state.overscan_request = Overscan { above: 1, below: 0 };
        state.update(&mut t);
        assert_eq!(1, state.overscan.above);

        let mut it = state.image_placement_iterator();
        let parent = it.next().unwrap();
        assert_eq!(KittyPlacementKind::Virtual, parent.protocol.kitty().kind);
        assert_eq!(-1, parent.y);
        let child = it.next().unwrap();
        assert_eq!(KittyPlacementKind::Relative, child.protocol.kitty().kind);
        assert_eq!(4, child.x);
        assert_eq!(1, child.y);
        assert!(it.next().is_none());
    }

    fn images_generation_scene(t: &mut Terminal) {
        t.width_px = 100;
        t.height_px = 50;
        t.modes.set(Mode::GraphemeCluster, true);

        fixed_image(t, 1);
        fixed_placement(t, 1, 0, 4, 1, 1);
        virtual_placement(t, 2, 1, 1);
        attr(t, Attribute::Fg256(1));
        attr(t, Attribute::UnderlineColor256(2));
        t.screens.active_mut().cursor_absolute(3, 1);
        print(t, "\u{10EEEE}\u{0305}\u{0305}");
        attr(t, Attribute::Unset);
    }

    fn placement_count(state: &RenderState) -> usize {
        let mut it = state.image_placement_iterator();
        let mut count = 0;
        while it.next().is_some() {
            count += 1;
        }
        count
    }

    #[test]
    fn placements_generation_zero_without_images() {
        let mut t = terminal(10, 5);
        print(&mut t, "hello");

        let mut state = RenderState::empty();
        state.update(&mut t);
        assert_eq!(0, state.image_placements_generation());
        print(&mut t, "world");
        state.update(&mut t);
        assert_eq!(0, state.image_placements_generation());
    }

    #[test]
    fn image_snapshot_tracks_pending_pixels_replacement_and_eviction() {
        let mut t = terminal(10, 5);
        t.width_px = 100;
        t.height_px = 50;
        let s = t.screens.active_mut();
        let pending = s
            .kitty_images
            .add_pending_image(
                &mut s.pages,
                Image {
                    id: 1,
                    width: 1,
                    height: 1,
                    format: Format::Rgb,
                    data: Data::Pending(3),
                    ..Image::default()
                },
            )
            .unwrap();
        fixed_placement(&mut t, 1, 0, 0, 1, 1);
        fixed_placement(&mut t, 2, 1, 0, 1, 1);

        let mut state = RenderState::empty();
        state.update(&mut t);
        assert!(state.image_pixels().is_empty());

        pending
            .complete(&mut t.screens.active_mut().kitty_images, vec![255, 0, 0])
            .unwrap();
        state.update(&mut t);
        let generation = state
            .image_placement_iterator()
            .next()
            .unwrap()
            .image_generation;
        assert_eq!(2, placement_count(&state));
        assert_eq!(1, state.image_pixels().len());
        let (hit, pixels) = state.image_at([0, 0], [10, 20]).unwrap();
        assert_eq!(hit, generation);
        let retained = pixels.clone();
        assert_eq!([255, 0, 0], state.image_pixels()[&generation].data.as_ref());

        fixed_image(&mut t, 1);
        fixed_placement(&mut t, 1, 0, 0, 1, 1);
        assert_eq!([255, 0, 0], state.image_pixels()[&generation].data.as_ref());
        state.update(&mut t);
        let replacement = state
            .image_placement_iterator()
            .next()
            .unwrap()
            .image_generation;
        assert!(!state.image_pixels().contains_key(&generation));
        assert_eq!(retained.data.as_ref(), &[255, 0, 0]);
        assert_eq!([0, 0, 0], state.image_pixels()[&replacement].data.as_ref());

        let s = t.screens.active_mut();
        s.kitty_images.set_limit(&mut s.pages, 0);
        state.update(&mut t);
        assert!(state.image_pixels().is_empty());
    }

    #[test]
    fn image_hits_follow_draw_order_and_pixel_bounds() {
        let mut t = terminal(10, 5);
        t.width_px = 100;
        t.height_px = 50;
        fixed_image(&mut t, 1);
        fixed_placement(&mut t, 1, 0, 0, 1, 1);
        let mut state = RenderState::new();
        state.update(&mut t);
        let base = state.kitty.placed[0];
        let top = ImagePlacement {
            image_generation: base.image_generation + 1,
            z: base.z + 1,
            offset_x: 3,
            y: -1,
            offset_y: 8,
            ..base
        };
        let pixels = state.kitty.pixels[&base.image_generation].clone();
        state.kitty.pixels.insert(top.image_generation, pixels);
        state.kitty.placed.insert(0, top);
        let hit = |x, y| state.image_at([x, y], [10, 10]).map(|(id, _)| id);
        assert_eq!(hit(2, 0), Some(base.image_generation));
        assert_eq!(hit(3, 0), Some(top.image_generation));
        assert_eq!(hit(12, 7), Some(top.image_generation));
        assert_eq!(hit(13, 7), None);
        assert_eq!(hit(9, 8), Some(base.image_generation));
        assert_eq!(hit(9, 10), None);
    }

    #[test]
    fn placements_generation_stable_on_a_quiet_update() {
        let mut t = terminal(10, 5);
        images_generation_scene(&mut t);

        let mut state = RenderState::empty();
        state.update(&mut t);
        assert_eq!(2, placement_count(&state));
        let generation = state.image_placements_generation();
        assert_ne!(0, generation);

        state.update(&mut t);
        assert_eq!(generation, state.image_placements_generation());
    }

    #[test]
    fn placements_generation_stable_across_a_dirty_row_with_only_fixed_placements() {
        let mut t = terminal(10, 5);
        setup_kitty(&mut t);
        fixed_image(&mut t, 1);
        fixed_placement(&mut t, 1, 0, 1, 1, 1);

        let mut state = RenderState::empty();
        state.update(&mut t);
        let generation = state.image_placements_generation();

        let poison = 12345;
        state.kitty.placed[0].width = poison;

        let pin = {
            let pages = &mut t.screens.active_mut().pages;
            pages.pin(Point::Active(Coordinate { x: 0, y: 3 })).unwrap()
        };
        t.screens.active_mut().pages.pin_mark_dirty(pin);
        state.update(&mut t);
        assert_eq!(generation, state.image_placements_generation());
        assert_eq!(poison, only_placement(&state).width);
    }

    #[test]
    fn placements_generation_stable_across_a_dirty_row_without_placeholders() {
        let mut t = terminal(10, 5);
        images_generation_scene(&mut t);

        {
            let s = t.screens.active_mut();
            let parent = PlacementKey {
                image_id: 1,
                placement_id: PlacementId::external(2),
            };
            s.kitty_images
                .add_placement(
                    &mut s.pages,
                    1,
                    3,
                    Placement {
                        location: Location::Relative(Relative {
                            parent,
                            horizontal_offset: 1,
                            vertical_offset: 1,
                        }),
                        columns: 1,
                        rows: 1,
                        ..Placement::default()
                    },
                )
                .unwrap();
        }

        let mut state = RenderState::empty();
        state.update(&mut t);
        assert_eq!(3, placement_count(&state));
        assert!(state.kitty.virtual_anchors > 0);
        let generation = state.image_placements_generation();

        for row in &mut state.row_data {
            row.dirty = false;
        }
        let pin = {
            let pages = &mut t.screens.active_mut().pages;
            pages.pin(Point::Active(Coordinate { x: 0, y: 3 })).unwrap()
        };
        t.screens.active_mut().pages.pin_mark_dirty(pin);
        state.update(&mut t);
        assert!(state.row_data[3].dirty);
        assert!(!state.row_data[1].dirty);
        assert_eq!(generation, state.image_placements_generation());
        assert_eq!(3, placement_count(&state));
    }

    #[test]
    fn placements_generation_changes_when_placeholder_row_is_overwritten() {
        let mut t = terminal(10, 5);
        images_generation_scene(&mut t);

        let mut state = RenderState::empty();
        state.update(&mut t);
        assert_eq!(2, placement_count(&state));
        let generation = state.image_placements_generation();

        t.screens.active_mut().cursor_absolute(3, 1);
        print(&mut t, "x");
        state.update(&mut t);
        assert_ne!(generation, state.image_placements_generation());

        let p = only_placement(&state);
        assert_eq!(KittyPlacementKind::Fixed, p.protocol.kitty().kind);
    }

    #[test]
    fn placements_generation_changes_when_placeholder_run_is_added() {
        let mut t = terminal(10, 5);
        images_generation_scene(&mut t);

        let mut state = RenderState::empty();
        state.update(&mut t);
        let generation = state.image_placements_generation();

        attr(&mut t, Attribute::Fg256(1));
        attr(&mut t, Attribute::UnderlineColor256(2));
        t.screens.active_mut().cursor_absolute(5, 2);
        print(&mut t, "\u{10EEEE}\u{0305}\u{0305}");
        state.update(&mut t);
        assert_ne!(generation, state.image_placements_generation());
        assert_eq!(3, placement_count(&state));
    }

    #[test]
    fn placements_generation_changes_on_viewport_scroll_with_a_fixed_placement() {
        let mut t = Terminal::init(Options {
            cols: 10,
            rows: 5,
            max_scrollback_bytes: None,
            ..Options::default()
        })
        .unwrap();
        setup_kitty(&mut t);

        fixed_image(&mut t, 1);
        fixed_placement(&mut t, 1, 0, 2, 1, 2);
        t.set_cursor_pos(5, 1);
        for _ in 0..3 {
            t.index().unwrap();
        }

        let mut state = RenderState::empty();
        state.update(&mut t);
        assert_eq!(-1, only_placement(&state).y);
        let generation = state.image_placements_generation();

        t.scroll_viewport(ScrollViewport::Delta(-2));
        state.update(&mut t);
        assert_eq!(1, only_placement(&state).y);
        let scrolled = state.image_placements_generation();
        assert_ne!(generation, scrolled);

        state.update(&mut t);
        assert_eq!(scrolled, state.image_placements_generation());
    }

    #[test]
    fn placements_generation_changes_on_a_storage_mutation() {
        let mut t = terminal(10, 5);
        images_generation_scene(&mut t);

        let mut state = RenderState::empty();
        state.update(&mut t);
        let mut generation = state.image_placements_generation();

        fixed_placement(&mut t, 4, 5, 0, 1, 1);
        state.update(&mut t);
        assert_ne!(generation, state.image_placements_generation());
        assert_eq!(3, placement_count(&state));
        generation = state.image_placements_generation();

        {
            let metrics = CellMetrics::new(t.cols, t.rows, t.width_px, t.height_px);
            let s = t.screens.active_mut();
            s.kitty_images.delete(
                &mut s.pages,
                &metrics,
                Point::Active(Coordinate::default()),
                DeleteAction::Id {
                    delete: false,
                    image_id: 1,
                    placement_id: 4,
                },
            );
        }
        state.update(&mut t);
        assert_ne!(generation, state.image_placements_generation());
        assert_eq!(2, placement_count(&state));
        generation = state.image_placements_generation();

        t.screens.active_mut().kitty_images.mark_mutated();
        state.update(&mut t);
        assert_ne!(generation, state.image_placements_generation());
    }

    #[test]
    fn placements_generation_changes_on_a_region_scroll_that_moves_a_fixed_placement() {
        let mut t = terminal(10, 6);
        t.width_px = 100;
        t.height_px = 60;
        t.switch_screen_mode(SwitchScreenMode::Mode1049, true)
            .unwrap();

        fixed_image(&mut t, 1);
        fixed_placement(&mut t, 1, 2, 3, 1, 1);

        let mut state = RenderState::empty();
        state.update(&mut t);
        assert_eq!(3, only_placement(&state).y);
        let generation = state.image_placements_generation();

        let storage_generation = t.screens.active().kitty_images.generation;
        t.set_top_and_bottom_margin(2, 5);
        t.set_cursor_pos(5, 1);
        t.index().unwrap();
        assert_eq!(
            storage_generation,
            t.screens.active().kitty_images.generation
        );
        state.update(&mut t);
        assert_eq!(2, only_placement(&state).y);
        assert_ne!(generation, state.image_placements_generation());
    }

    // `render update retries rows after OOM` from upstream is omitted: the
    // Rust port has no failing allocator, so an allocation cannot fail midway
    // through a row build.
}
