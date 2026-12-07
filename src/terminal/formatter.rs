//! Screen, page list, and page formatters.
//!
//! This is a port of `src/terminal/formatter.zig`.
//!
//! # Divergence from Ghostty
//!
//! Ghostty's formatter supports three output formats (`plain`, `vt`, and
//! `html`) with per-cell styling, hyperlink, and grapheme emission. This port
//! currently implements the plain-text path only, which is what selection
//! strings require. The [`Format`] variants and [`Options`] fields for the
//! styled formats are present so the API can grow without churn, but styled
//! emission is deferred.
//!
//! Ghostty writes to a fallible `std.Io.Writer`; this port appends to an
//! owned [`String`], so the formatting methods are infallible.
//!
//! The codepoint replacement table uses owned replacements rather than
//! borrowed slices, matching the rest of the port.

use super::page::{Cell, Page, Row, Wide};
use super::pagelist::{NodeId, PageList, Pin};
use super::point::Coordinate;
use super::selection::Selection;
use super::size::CellCountInt;

/// The output formats supported by the formatter.
///
/// Only [`Format::Plain`] is currently implemented; see the module docs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Format {
    /// Plain text.
    #[default]
    Plain,

    /// VT escape sequences preserving colors, styles, and URLs.
    Vt,

    /// HTML output.
    Html,
}

impl Format {
    /// The default options for this format.
    pub fn options(self) -> Options {
        Options {
            emit: self,
            ..Options::default()
        }
    }
}

/// Returns true if the format emits styled output (not plain text).
pub const fn format_styled(fmt: Format) -> bool {
    !matches!(fmt, Format::Plain)
}

/// A codepoint range replacement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodepointMap {
    /// The inclusive codepoint range to replace.
    pub range: [u32; 2],

    /// The replacement value.
    pub replacement: Replacement,
}

/// A replacement for a codepoint range.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Replacement {
    /// A single replacement codepoint.
    Codepoint(u32),

    /// A UTF-8 string replacement.
    String(String),
}

/// Common encoding options regardless of the exact formatter.
#[derive(Debug, Clone)]
pub struct Options {
    /// The format to emit.
    pub emit: Format,

    /// Whether to unwrap soft-wrapped lines.
    pub unwrap: bool,

    /// Whether to trim trailing whitespace on lines with other text.
    pub trim: bool,

    /// Codepoint replacements, applied in reverse order (last match wins).
    pub codepoint_map: Vec<CodepointMap>,
}

impl Options {
    /// Plain-text options with trimming enabled.
    pub const PLAIN: Self = Self {
        emit: Format::Plain,
        unwrap: false,
        trim: true,
        codepoint_map: Vec::new(),
    };

    /// VT options with trimming enabled.
    pub const VT: Self = Self {
        emit: Format::Vt,
        unwrap: false,
        trim: true,
        codepoint_map: Vec::new(),
    };

    /// HTML options with trimming enabled.
    pub const HTML: Self = Self {
        emit: Format::Html,
        unwrap: false,
        trim: true,
        codepoint_map: Vec::new(),
    };
}

impl Default for Options {
    fn default() -> Self {
        Self {
            emit: Format::Plain,
            unwrap: false,
            trim: true,
            codepoint_map: Vec::new(),
        }
    }
}

/// A page node covering output bytes starting at `offset` (inclusive) until
/// the next entry's offset, or the end of the output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NodeRun {
    /// The first output byte covered by this node.
    pub offset: usize,
    /// The node covering the run.
    pub node: NodeId,
}

/// Maps byte positions in formatted output to page list pins.
///
/// The mapping is stored as a per-byte x/y coordinate plus a small table of
/// page nodes covering output byte ranges.
#[derive(Debug, Clone, Default)]
pub struct PinMap {
    /// The x/y coordinate within its page for every output byte.
    pub points: Vec<Coordinate>,

    /// The page node for ranges of output bytes, ordered by offset.
    pub nodes: Vec<NodeRun>,
}

impl PinMap {
    /// An empty map.
    pub const EMPTY: Self = Self {
        points: Vec::new(),
        nodes: Vec::new(),
    };

    /// Release the map.
    pub fn deinit(self) {}

    /// Clear the map while retaining allocation capacity.
    pub fn clear_retaining_capacity(&mut self) {
        self.points.clear();
        self.nodes.clear();
    }

    /// The total number of bytes mapped.
    pub const fn count(&self) -> usize {
        self.points.len()
    }

    /// Set the page node for all bytes appended from here on, until the next
    /// call. This is a no-op if the node is unchanged.
    pub fn set_node(&mut self, node: NodeId) {
        if let Some(last) = self.nodes.last()
            && last.node == node
        {
            return;
        }

        self.nodes.push(NodeRun {
            offset: self.points.len(),
            node,
        });
    }

    /// Append `n` bytes that map to `pin`.
    pub fn append(&mut self, pin: Pin, n: usize) {
        if n == 0 {
            return;
        }
        self.set_node(pin.node);
        self.append_coordinate(
            Coordinate {
                x: pin.x,
                y: u32::from(pin.y),
            },
            n,
        );
    }

    /// Append `n` coordinate entries directly.
    pub fn append_coordinate(&mut self, coord: Coordinate, n: usize) {
        self.points.extend(std::iter::repeat_n(coord, n));
    }

    /// Returns the pin that the byte at `offset` maps to, or `None` if the
    /// offset is out of range.
    pub fn get(&self, offset: usize) -> Option<Pin> {
        let coord = *self.points.get(offset)?;
        let node = find_node(&self.nodes, offset)?;
        Some(Pin::at(node, coord.x, coord.y as CellCountInt))
    }

    /// Returns the last pin in the map, if any.
    pub fn get_last_or_null(&self) -> Option<Pin> {
        let len = self.points.len();
        if len == 0 {
            return None;
        }
        self.get(len - 1)
    }
}

/// Binary search for the node covering `offset` in runs sorted by offset.
pub fn find_node(runs: &[NodeRun], offset: usize) -> Option<NodeId> {
    let first = runs.first()?;
    if offset < first.offset {
        return None;
    }

    let mut lo = 0;
    let mut hi = runs.len();
    while lo + 1 < hi {
        let mid = lo + (hi - lo) / 2;
        if runs[mid].offset <= offset {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    Some(runs[lo].node)
}

/// One-shot formatter over a screen.
pub struct ScreenFormatter<'a> {
    /// The screen's page list to format.
    pub screen: &'a mut PageList,

    /// The common formatting options.
    pub opts: Options,

    /// The content to emit.
    pub content: Content,

    /// If set, every emitted byte is mapped to its source pin.
    pub pin_map: Option<&'a mut PinMap>,
}

/// The content a [`ScreenFormatter`] emits.
#[derive(Debug, Clone, Copy, Default)]
pub enum Content {
    /// Emit no content.
    #[default]
    None,

    /// Emit the content specified by the selection. `None` means all content.
    Selection(Option<Selection>),
}

impl<'a> ScreenFormatter<'a> {
    /// Initialize a formatter for the given screen.
    pub const fn new(screen: &'a mut PageList, opts: Options) -> Self {
        Self {
            screen,
            opts,
            content: Content::None,
            pin_map: None,
        }
    }

    /// Emit the selected content into `out`.
    pub fn format(&mut self, out: &mut String) {
        match self.content {
            Content::None => {}

            Content::Selection(selection) => {
                let (top_left, bottom_right, rectangle) = match selection {
                    Some(sel) => (
                        Some(sel.top_left(self.screen)),
                        Some(sel.bottom_right(self.screen)),
                        sel.rectangle,
                    ),
                    None => (None, None, false),
                };

                let mut list = PageListFormatter::new(&mut *self.screen, self.opts.clone());
                list.top_left = top_left;
                list.bottom_right = bottom_right;
                list.rectangle = rectangle;
                list.pin_map = self.pin_map.as_deref_mut();
                list.format(out);
            }
        }

        // Styled state emission is deferred along with styled formatting.
    }
}

/// Formats multiple pages from a [`PageList`].
pub struct PageListFormatter<'a> {
    /// The page list to format.
    pub list: &'a mut PageList,

    /// The common formatting options.
    pub opts: Options,

    /// The top-left bound. Defaults to the screen top-left.
    pub top_left: Option<Pin>,

    /// The bottom-right bound. Defaults to the screen bottom-right.
    pub bottom_right: Option<Pin>,

    /// Whether the bounds define a rectangle selection.
    pub rectangle: bool,

    /// If set, every emitted byte is mapped to its source pin.
    pub pin_map: Option<&'a mut PinMap>,
}

impl<'a> PageListFormatter<'a> {
    /// Initialize a formatter over a page list.
    pub const fn new(list: &'a mut PageList, opts: Options) -> Self {
        Self {
            list,
            opts,
            top_left: None,
            bottom_right: None,
            rectangle: false,
            pin_map: None,
        }
    }

    /// Emit the formatted content into `out`.
    pub fn format(&mut self, out: &mut String) {
        let tl = self
            .top_left
            .unwrap_or_else(|| self.list.get_top_left(super::point::Tag::Screen));
        let Some(mut br) = self
            .bottom_right
            .or_else(|| self.list.get_bottom_right(super::point::Tag::Screen))
        else {
            return;
        };

        // If the end is a spacer head, move it onto the wrapped wide char,
        // which may be on another page.
        if self.opts.unwrap && !self.rectangle {
            let rac = self
                .list
                .page(br.node)
                .get_row_and_cell(usize::from(br.x), usize::from(br.y));
            let cell = unsafe { *rac.cell };
            if cell.wide() == Wide::SpacerHead {
                br = self.list.pin_right_wrap(br, 1).unwrap_or(br);
            }
        }

        let mut page_state: Option<TrailingState> = None;
        let mut iter =
            self.list
                .pin_page_iterator(tl, super::pagelist::Direction::RightDown, Some(br));
        while let Some(chunk) = iter.next(self.list) {
            assert!(chunk.start < chunk.end);
            assert!(chunk.end > 0);

            let page: &Page = self.list.page(chunk.node);
            let mut formatter = PageFormatter::new(page, self.opts.clone());
            formatter.start_y = chunk.start;
            formatter.end_y = Some(chunk.end - 1);
            formatter.trailing_state = page_state;
            formatter.rectangle = self.rectangle;

            if self.rectangle {
                formatter.start_x = tl.x;
                formatter.end_x = Some(br.x);
            } else {
                if chunk.node == tl.node {
                    formatter.start_x = tl.x;
                }
                if chunk.node == br.node {
                    formatter.end_x = Some(br.x);
                }
            }

            if let Some(map) = self.pin_map.as_deref_mut() {
                map.set_node(chunk.node);
                let base = map.points.len();
                formatter.point_map = Some(PointMap { map, base });
            }

            page_state = Some(formatter.format_with_state(out));
        }

        // Styled trailing-row emission is deferred with styled formats.
        let _ = page_state;
    }
}

/// A page formatter.
pub struct PageFormatter<'a> {
    /// The page to format.
    pub page: &'a Page,

    /// The common formatting options.
    pub opts: Options,

    /// The inclusive starting column.
    pub start_x: CellCountInt,
    /// The inclusive starting row.
    pub start_y: CellCountInt,
    /// The inclusive ending column.
    pub end_x: Option<CellCountInt>,
    /// The inclusive ending row.
    pub end_y: Option<CellCountInt>,

    /// If true, the start/end coordinates define a rectangle.
    pub rectangle: bool,

    /// If set, every emitted byte is mapped to its page coordinate.
    pub point_map: Option<PointMap<'a>>,

    /// The trailing state carried over from the previous page.
    pub trailing_state: Option<TrailingState>,
}

/// A per-byte coordinate map used while formatting a page.
pub struct PointMap<'a> {
    /// The map receiving coordinates.
    pub map: &'a mut PinMap,

    /// The index at which this formatter's output begins.
    pub base: usize,
}

/// Trailing state carried across pages.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TrailingState {
    /// The number of pending blank rows.
    pub rows: usize,
    /// The number of pending blank cells.
    pub cells: usize,
}

impl TrailingState {
    /// An empty trailing state.
    pub const EMPTY: Self = Self { rows: 0, cells: 0 };
}

impl<'a> PageFormatter<'a> {
    /// Initialize a page formatter.
    pub const fn new(page: &'a Page, opts: Options) -> Self {
        Self {
            page,
            opts,
            start_x: 0,
            start_y: 0,
            end_x: None,
            end_y: None,
            rectangle: false,
            point_map: None,
            trailing_state: None,
        }
    }

    /// Emit the page into `out`.
    pub fn format(&mut self, out: &mut String) {
        self.format_with_state(out);
    }

    /// Emit the page and return the trailing state.
    pub fn format_with_state(&mut self, out: &mut String) -> TrailingState {
        // Only plain output is implemented. Styled output is deferred.
        self.format_plain(out)
    }

    fn format_plain(&mut self, out: &mut String) -> TrailingState {
        let (mut blank_rows, mut blank_cells) = if let Some(state) = self.trailing_state
            && self.start_y == 0
            && self.start_x == 0
        {
            (state.rows, state.cells)
        } else {
            (0, 0)
        };

        let cols = self.page.size.cols;
        let rows = self.page.size.rows;

        let start_x = self.start_x;
        if start_x >= cols {
            return TrailingState {
                rows: blank_rows,
                cells: blank_cells,
            };
        }
        let end_x_unclamped = self.end_x.unwrap_or(cols - 1);
        let end_x = end_x_unclamped.min(cols - 1);

        let start_y = self.start_y;
        if start_y >= rows {
            return TrailingState {
                rows: blank_rows,
                cells: blank_cells,
            };
        }
        let end_y_unclamped = self.end_y.unwrap_or(rows - 1);
        if start_y > end_y_unclamped {
            return TrailingState {
                rows: blank_rows,
                cells: blank_cells,
            };
        }
        let end_y = end_y_unclamped.min(rows - 1);

        if start_y == end_y && start_x > end_x {
            return TrailingState {
                rows: blank_rows,
                cells: blank_cells,
            };
        }

        let mut y = start_y;
        while y <= end_y {
            let row: &Row = unsafe { &*self.page.get_row(usize::from(y)) };
            let cells = unsafe { self.page.get_cells(row) };

            // Determine the x range for this row.
            let (row_start_x, row_end_x): (CellCountInt, CellCountInt) = {
                let row_end_x = if self.rectangle || y == end_y {
                    end_x + 1
                } else {
                    cols
                };

                let row_start_x = if start_x > 0 && (self.rectangle || y == start_y) {
                    let first = cells[usize::from(start_x)];
                    match first.wide() {
                        Wide::SpacerTail => start_x - 1,
                        Wide::SpacerHead => {
                            y += 1;
                            continue;
                        }
                        Wide::Narrow | Wide::Wide => match first.text_block_offset() {
                            Some((dx, 0)) => start_x.saturating_sub(dx),
                            _ => start_x,
                        },
                    }
                } else {
                    0
                };

                (row_start_x, row_end_x)
            };

            let subset = &cells[usize::from(row_start_x)..usize::from(row_end_x)];

            if !Cell::has_text_any(subset) {
                blank_rows += 1;
                y += 1;
                continue;
            }

            if blank_rows > 0 {
                for _ in 0..blank_rows {
                    out.push('\n');
                }

                if let Some(map) = self.point_map.as_mut() {
                    let start = if map.map.points.len() > map.base {
                        map.map.points[map.map.points.len() - 1]
                    } else {
                        Coordinate { x: 0, y: 0 }
                    };

                    map.map.append_coordinate(start, 1);
                    for y_offset in 1..blank_rows {
                        map.map.append_coordinate(
                            Coordinate {
                                x: 0,
                                y: start.y + y_offset as u32,
                            },
                            1,
                        );
                    }
                }

                blank_rows = 0;
            }

            // If we're not wrapped, we always add a newline after the row.
            if !row.wrap() || !self.opts.unwrap {
                blank_rows += 1;
            }

            // If the row doesn't continue a wrap then reset the blank cells.
            if !row.wrap_continuation() || !self.opts.unwrap {
                blank_cells = 0;
            }

            let mut cell_i = 0usize;
            while cell_i < subset.len() {
                let cell = &subset[cell_i];
                let x: CellCountInt = row_start_x + cell_i as CellCountInt;

                // Skip spacers. These happen naturally when wide characters
                // are printed again on the screen.
                if matches!(cell.text_block_offset(), Some((_, 0))) {
                    cell_i += 1;
                    continue;
                }
                match cell.wide() {
                    Wide::Narrow | Wide::Wide => {}
                    Wide::SpacerHead | Wide::SpacerTail => {
                        cell_i += 1;
                        continue;
                    }
                }

                // Blank cell accounting.
                if !cell.has_text() {
                    blank_cells += 1;
                    cell_i += 1;
                    continue;
                }
                if cell.codepoint() == u32::from(b' ') && self.opts.trim {
                    blank_cells += 1;
                    cell_i += 1;
                    continue;
                }

                // This cell is not blank. Materialize accumulated blanks.
                if blank_cells > 0 {
                    for _ in 0..blank_cells {
                        out.push(' ');
                    }

                    if let Some(map) = self.point_map.as_mut() {
                        append_blank_points(map, blank_cells, x, y, cols);
                    }

                    blank_cells = 0;
                }

                // Emit the cell's codepoints.
                let start_len = out.len();
                if cell.has_text() {
                    self.write_codepoint_with_replacement(out, cell.codepoint());
                    if cell.has_grapheme()
                        && let Some(graphemes) = unsafe { self.page.lookup_grapheme(cell) }
                    {
                        for &cp in graphemes {
                            self.write_codepoint_with_replacement(out, cp);
                        }
                    }
                } else {
                    out.push(' ');
                }

                if let Some(map) = self.point_map.as_mut() {
                    map.map.append_coordinate(
                        Coordinate { x, y: u32::from(y) },
                        out.len() - start_len,
                    );
                }

                cell_i += 1;
            }

            y += 1;
        }

        TrailingState {
            rows: blank_rows,
            cells: blank_cells,
        }
    }

    fn write_codepoint_with_replacement(&self, out: &mut String, codepoint: u32) {
        let replacement = self.opts.codepoint_map.iter().rev().find_map(|entry| {
            if entry.range[0] <= codepoint && codepoint <= entry.range[1] {
                Some(&entry.replacement)
            } else {
                None
            }
        });

        match replacement {
            None => push_codepoint(out, codepoint),
            Some(Replacement::Codepoint(cp)) => push_codepoint(out, *cp),
            Some(Replacement::String(s)) => out.push_str(s),
        }
    }
}

/// Append the point map entries for a run of blank cells materialized as
/// spaces just before the cell at `(x, y)`.
fn append_blank_points(
    map: &mut PointMap<'_>,
    count: usize,
    x: CellCountInt,
    y: CellCountInt,
    cols: CellCountInt,
) {
    let mut remaining = count;
    let mut blank_x = x;
    let mut blank_y = y;
    while remaining > 0 {
        if blank_x > 0 {
            blank_x -= 1;
        } else if blank_y > 0 {
            blank_y -= 1;
            blank_x = cols - 1;
        } else {
            blank_x = 0;
            blank_y = 0;
        }

        map.map.append_coordinate(
            Coordinate {
                x: blank_x,
                y: u32::from(blank_y),
            },
            1,
        );
        remaining -= 1;
    }
}

/// Push a Unicode codepoint, replacing invalid values with U+FFFD.
fn push_codepoint(out: &mut String, codepoint: u32) {
    match char::from_u32(codepoint) {
        Some(c) => out.push(c),
        None => out.push('\u{FFFD}'),
    }
}
