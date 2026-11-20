//! Sliding-window page search.
//!
//! This is a port of `src/terminal/search/sliding_window.zig`.
//!
//! # Divergence from Ghostty
//!
//! - The window owns its data in [`CircBuf`] values (a [`std::collections::VecDeque`]
//!   wrapper) instead of taking Ghostty's allocator.
//! - Page nodes are referenced by [`NodeId`] and appended with an explicit
//!   `&mut PageList`, because [`PageList::page_preserving_state`] needs mutable
//!   access to decode compressed pages without changing their storage state.
//! - [`Flattened`] owns its chunks, so [`SlidingWindow::next`] returns an
//!   independent value instead of a view into `chunk_buf`. The chunk buffer is
//!   still retained as scratch capacity across searches.
//! - The overlap search uses the same ASCII case-insensitive matching as
//!   upstream (`std.ascii.findIgnoreCase`).
//! - Reversing a page for reverse searches reverses the formatted UTF-8 bytes
//!   exactly as upstream does, even though the result is no longer valid UTF-8;
//!   the bytes are only ever compared against the reversed needle.

use std::collections::VecDeque;

use crate::terminal::formatter::{self, PageFormatter, PinMap, PointMap};
use crate::terminal::highlight::{Chunk, Flattened};
use crate::terminal::pagelist::{NodeId, PageError, PageList, PreservedPage};
use crate::terminal::point::Coordinate;
use crate::terminal::size::CellCountInt;

/// A circular buffer of `T`.
///
/// This mirrors the small subset of Ghostty's `CircBuf` used by the sliding
/// window: appending at the back, deleting from the front, and exposing the
/// two physical slices that cover a logical range. `VecDeque` keeps a head
/// offset across `drain`, so deleting old bytes and appending new ones produces
/// the same wrapped layout the upstream circular-buffer tests assert on.
#[derive(Debug)]
pub struct CircBuf<T> {
    buf: VecDeque<T>,
}

impl<T> Default for CircBuf<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> CircBuf<T> {
    /// Create an empty buffer.
    pub fn new() -> Self {
        Self {
            buf: VecDeque::new(),
        }
    }

    /// The number of elements.
    pub fn len(&self) -> usize {
        self.buf.len()
    }

    /// True if the buffer has no elements.
    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    /// The current allocated capacity in elements.
    pub fn capacity(&self) -> usize {
        self.buf.capacity()
    }

    /// Clear all elements while retaining capacity.
    pub fn clear(&mut self) {
        self.buf.clear();
    }

    /// Ensure room for `additional` more elements.
    pub fn ensure_unused_capacity(&mut self, additional: usize) {
        self.buf.reserve(additional);
    }

    /// Append one element.
    pub fn push_back(&mut self, value: T) {
        self.buf.push_back(value);
    }

    /// Append a slice of elements.
    fn append_slice(&mut self, values: &[T])
    where
        T: Clone,
    {
        self.buf.extend(values.iter().cloned());
    }

    /// Remove the oldest `n` elements.
    pub fn delete_oldest(&mut self, n: usize) {
        // `drain` keeps the deque's head offset, which is what makes a
        // subsequent `push_back` wrap into the freed front region.
        drop(self.buf.drain(..n));
    }

    /// Get an element by logical index.
    pub fn get(&self, index: usize) -> Option<&T> {
        self.buf.get(index)
    }

    /// Iterate over all elements from oldest to newest.
    pub fn iter(&self) -> impl Iterator<Item = &T> {
        self.buf.iter()
    }

    /// The two physical slices covering `len` elements starting at `offset`.
    ///
    /// Mirrors `CircBuf.getPtrSlice`. An empty range returns two empty slices.
    pub fn ptr_slices(&self, offset: usize, len: usize) -> (&[T], &[T]) {
        assert!(offset <= self.buf.len(), "offset out of bounds");
        assert!(len <= self.buf.len() - offset, "range out of bounds");

        let (first, second) = self.buf.as_slices();
        let end = offset + len;

        if offset < first.len() {
            let first_end = end.min(first.len());
            let head = &first[offset..first_end];
            let tail = if end > first.len() {
                &second[..end - first.len()]
            } else {
                &[]
            };
            (head, tail)
        } else {
            let start = offset - first.len();
            (&[], &second[start..start + len])
        }
    }
}

/// The search direction.
///
/// Pages must be appended in the corresponding order: forward for a forward
/// search, and from newest to oldest for a reverse search.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchDirection {
    /// Search oldest to newest.
    Forward,
    /// Search newest to oldest.
    Reverse,
}

/// Information copied from a page while appending it to the window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AppendResult {
    /// Number of content bytes added to the window.
    pub content_len: usize,
    /// Whether the page's final row was soft-wrapped.
    pub last_row_wrapped: bool,
}

struct Meta {
    node: NodeId,
    serial: u64,
    rows: CellCountInt,
    cell_map: Vec<Coordinate>,
}

/// Searches page nodes via a sliding window.
///
/// The window retains enough bytes for a cross-page match until the match is
/// consumed or the remaining data is proven too small. Callers append pages in
/// search order and call [`SlidingWindow::next`] until it returns `None` before
/// appending more.
pub struct SlidingWindow {
    data: CircBuf<u8>,
    meta: CircBuf<Meta>,
    /// Scratch buffer used to build one flattened highlight's chunks.
    chunk_buf: Vec<Chunk>,
    /// Logical offset into `data` for the next search.
    data_offset: usize,
    /// Owned needle. Reversed for reverse searches.
    needle: Vec<u8>,
    /// Search direction.
    direction: SearchDirection,
    /// Reusable buffer for cross-page overlap matching.
    overlap_buf: Vec<u8>,
}

impl SlidingWindow {
    /// Create an empty window for the given needle.
    pub fn init(direction: SearchDirection, needle_unowned: &[u8]) -> Self {
        let mut needle = needle_unowned.to_vec();
        if direction == SearchDirection::Reverse {
            needle.reverse();
        }

        Self {
            data: CircBuf::new(),
            meta: CircBuf::new(),
            chunk_buf: Vec::new(),
            data_offset: 0,
            overlap_buf: vec![0; needle.len() * 2],
            needle,
            direction,
        }
    }

    /// The needle used by this window, in search order.
    pub fn needle(&self) -> &[u8] {
        &self.needle
    }

    /// The search direction.
    pub fn direction(&self) -> SearchDirection {
        self.direction
    }

    /// Clear all data while retaining allocated capacity.
    pub fn clear_and_retain_capacity(&mut self) {
        self.meta.clear();
        self.data.clear();
        self.data_offset = 0;
    }

    /// Search the window for the next occurrence of the needle.
    ///
    /// Returns `None` when the remaining data cannot contain a match. The
    /// window may prune bytes that can no longer participate in one.
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Option<Flattened> {
        // An empty needle represents an inactive search and has no match.
        if self.needle.is_empty() {
            return None;
        }

        let data_len = self.data.len();
        if data_len < self.needle.len() {
            return None;
        }

        let found: Option<usize> = {
            let (first, second) = self
                .data
                .ptr_slices(self.data_offset, data_len - self.data_offset);

            if let Some(idx) = find_ignore_case(first, &self.needle) {
                Some(idx)
            } else if !first.is_empty() && !second.is_empty() {
                // Get up to needle.len() - 1 bytes from each side and search
                // the combined overlap.
                let prefix_len = first.len().min(self.needle.len() - 1);
                let suffix_len = second.len().min(self.needle.len() - 1);
                let overlap_len = prefix_len + suffix_len;

                self.overlap_buf[..prefix_len].copy_from_slice(&first[first.len() - prefix_len..]);
                self.overlap_buf[prefix_len..overlap_len].copy_from_slice(&second[..suffix_len]);

                find_ignore_case(&self.overlap_buf[..overlap_len], &self.needle)
                    .map(|idx| first.len() - prefix_len + idx)
                    .or_else(|| find_ignore_case(second, &self.needle).map(|idx| first.len() + idx))
            } else {
                find_ignore_case(second, &self.needle).map(|idx| first.len() + idx)
            }
        };

        if let Some(start) = found {
            return Some(self.highlight(start, self.needle.len()));
        }

        // A one-byte needle cannot match across a page boundary, so no data
        // needs to be retained.
        if self.needle.len() == 1 {
            self.clear_and_retain_capacity();
            self.assert_integrity();
            return None;
        }

        // Keep needle.len() - 1 bytes for a future overlap. Find the newest
        // metadata block that can supply them.
        let mut prune_meta: Option<usize> = None;
        let mut saved = 0usize;
        for index in (0..self.meta.len()).rev() {
            let needed = self.needle.len() - 1 - saved;
            let len = self
                .meta
                .get(index)
                .expect("meta index in range")
                .cell_map
                .len();
            if len >= needed {
                prune_meta = Some(index);
                break;
            }
            saved += len;
        }

        if let Some(index) = prune_meta
            && index > 0
        {
            let mut prune_data_len = 0usize;
            for old in 0..index {
                prune_data_len += self
                    .meta
                    .get(old)
                    .expect("meta index in range")
                    .cell_map
                    .len();
            }
            self.meta.delete_oldest(index);
            self.data.delete_oldest(prune_data_len);
        }

        // Move the offset to needle.len() - 1 from the end so the retained
        // bytes can participate in an overlap on the next call.
        self.data_offset = self.data.len() - self.needle.len() + 1;
        self.assert_integrity();
        None
    }

    /// Build a flattened highlight for a match starting at `start_offset`
    /// (relative to the current data offset) with `len` bytes.
    fn highlight(&mut self, start_offset: usize, len: usize) -> Flattened {
        let start = start_offset + self.data_offset;
        let end = start + len - 1;
        assert!(start < self.data.len());
        assert!(start + len <= self.data.len());

        self.chunk_buf.clear();
        self.chunk_buf.reserve(self.meta.capacity());

        let mut result = Flattened::EMPTY;

        // For a reverse cross-page match, the row count of the last meta in
        // search order is needed after the chunks are reversed.
        let mut cross_page_end_rows: Option<CellCountInt> = None;

        // Find the meta containing the start, and possibly the end.
        let mut prune_meta = 0usize;
        let mut prune_data = 0usize;
        let mut bottom_right: Option<(usize, usize)> = None;

        let mut meta_consumed = 0usize;
        let mut found_start = false;
        for index in 0..self.meta.len() {
            let meta = self.meta.get(index).expect("meta index in range");
            let prior_meta_consumed = meta_consumed;
            meta_consumed += meta.cell_map.len();

            let meta_i = start - prior_meta_consumed;
            if meta_i >= meta.cell_map.len() {
                continue;
            }

            found_start = true;
            let end_i = end - prior_meta_consumed;
            if end_i < meta.cell_map.len() {
                let start_map = meta.cell_map[meta_i];
                let end_map = meta.cell_map[end_i];
                result.top_x = start_map.x;
                result.bot_x = end_map.x;
                self.chunk_buf.push(Chunk {
                    node: meta.node,
                    serial: meta.serial,
                    start: start_map.y as CellCountInt,
                    end: end_map.y as CellCountInt + 1,
                });
                prune_meta = index;
                prune_data = prior_meta_consumed;
                break;
            } else {
                // The match starts in this page and continues into the next.
                let map = meta.cell_map[meta_i];
                result.top_x = map.x;
                self.chunk_buf.push(Chunk {
                    node: meta.node,
                    serial: meta.serial,
                    start: map.y as CellCountInt,
                    end: meta.rows,
                });
                prune_meta = index;
                prune_data = prior_meta_consumed;
                bottom_right = Some((index + 1, meta_consumed));
                break;
            }
        }
        assert!(found_start, "match start not found in window data");

        // Find the meta containing the end, adding full pages in between.
        if let Some((start_index, mut meta_consumed)) = bottom_right {
            let mut found_end = false;
            for index in start_index..self.meta.len() {
                let meta = self.meta.get(index).expect("meta index in range");
                let meta_i = end - meta_consumed;
                if meta_i >= meta.cell_map.len() {
                    self.chunk_buf.push(Chunk {
                        node: meta.node,
                        serial: meta.serial,
                        start: 0,
                        end: meta.rows,
                    });
                    meta_consumed += meta.cell_map.len();
                    continue;
                }

                let map = meta.cell_map[meta_i];
                result.bot_x = map.x;
                cross_page_end_rows = Some(meta.rows);
                self.chunk_buf.push(Chunk {
                    node: meta.node,
                    serial: meta.serial,
                    start: 0,
                    end: map.y as CellCountInt + 1,
                });
                found_end = true;
                break;
            }
            assert!(found_end, "match end not found in window data");
        }

        // Move past the match so it is not returned twice.
        self.data_offset = start - prune_data + 1;

        // Drop metadata and data entirely before the match.
        if prune_meta > 0 {
            let mut data_len = 0usize;
            for index in 0..prune_meta {
                data_len += self
                    .meta
                    .get(index)
                    .expect("meta index in range")
                    .cell_map
                    .len();
            }
            self.meta.delete_oldest(prune_meta);
            assert!(data_len > 0);
            self.data.delete_oldest(data_len);
        }

        let mut chunks = self.chunk_buf.clone();
        if self.direction == SearchDirection::Reverse {
            if chunks.len() > 1 {
                chunks.reverse();

                // Normally a forward traversal uses the suffix of the first
                // page and the prefix of the last. Reverse traversal inverts
                // that, so fix up the two boundary chunks. Middle chunks always
                // cover a full page.
                let last = chunks.len() - 1;
                let first_end = chunks[0].end;
                let last_start = chunks[last].start;
                chunks[0].start = first_end - 1;
                chunks[0].end = cross_page_end_rows.expect("cross-page end rows");
                chunks[last].end = last_start + 1;
                chunks[last].start = 0;
            } else {
                // A single chunk has its rows in reverse order. Swap them.
                let start_y = chunks[0].start;
                chunks[0].start = chunks[0].end - 1;
                chunks[0].end = start_y + 1;
            }

            std::mem::swap(&mut result.top_x, &mut result.bot_x);
        }

        result.chunks = chunks;
        result
    }

    /// Append a node to the window.
    ///
    /// This always grows the window; data is only pruned by [`Self::next`].
    pub fn append(&mut self, list: &mut PageList, node: NodeId) -> Result<AppendResult, PageError> {
        let preserved = list.page_preserving_state(node)?;
        self.append_preserved(list, node, &preserved)
    }

    /// Append a node only when its final row is soft-wrapped.
    ///
    /// This acquires one preserved page for both the wrap check and the
    /// formatting, so a compressed page is decoded at most once.
    pub fn append_if_wrapped(
        &mut self,
        list: &mut PageList,
        node: NodeId,
    ) -> Result<Option<AppendResult>, PageError> {
        let preserved = list.page_preserving_state(node)?;
        let last_row_wrapped = {
            let page = preserved.page(list);
            let rows = page.size.rows;
            unsafe { (*page.get_row(usize::from(rows) - 1)).wrap() }
        };
        if !last_row_wrapped {
            return Ok(None);
        }
        self.append_preserved(list, node, &preserved).map(Some)
    }

    fn append_preserved(
        &mut self,
        list: &mut PageList,
        node: NodeId,
        preserved: &PreservedPage,
    ) -> Result<AppendResult, PageError> {
        let serial = list.node(node).serial;
        let page = preserved.page(list);
        let rows = page.size.rows;
        let last_row_wrapped = unsafe { (*page.get_row(usize::from(rows) - 1)).wrap() };

        let mut meta = Meta {
            node,
            serial,
            rows,
            cell_map: Vec::new(),
        };

        // Format the page into owned text plus a per-byte coordinate map.
        let mut encoded = String::new();
        let mut pin_map = PinMap::EMPTY;
        {
            let formatter_opts = formatter::Options {
                emit: formatter::Format::Plain,
                unwrap: true,
                trim: true,
                codepoint_map: Vec::new(),
            };
            let mut page_formatter = PageFormatter::new(page, formatter_opts);
            page_formatter.point_map = Some(PointMap {
                map: &mut pin_map,
                base: 0,
            });
            page_formatter.format(&mut encoded);
        }
        meta.cell_map = std::mem::take(&mut pin_map.points);
        assert_eq!(meta.cell_map.len(), encoded.len());

        // A non-wrapped final row gets a synthetic newline.
        if !last_row_wrapped {
            encoded.push('\n');
            let last = meta
                .cell_map
                .last()
                .copied()
                .unwrap_or(Coordinate { x: 0, y: 0 });
            meta.cell_map.push(last);
        }

        if encoded.is_empty() {
            self.assert_integrity();
            return Ok(AppendResult {
                content_len: 0,
                last_row_wrapped,
            });
        }

        let mut encoded = encoded.into_bytes();
        if self.direction == SearchDirection::Reverse {
            encoded.reverse();
            meta.cell_map.reverse();
        }

        self.data.ensure_unused_capacity(encoded.len());
        self.meta.ensure_unused_capacity(1);
        self.chunk_buf.reserve(self.meta.capacity());

        self.data.append_slice(&encoded);
        self.meta.push_back(meta);

        self.assert_integrity();
        Ok(AppendResult {
            content_len: encoded.len(),
            last_row_wrapped,
        })
    }

    /// Only for tests: replace the needle with one of the same length.
    ///
    /// The caller must supply the needle in search order (reversed for a
    /// reverse search), matching upstream's `testChangeNeedle`.
    #[cfg(test)]
    fn test_change_needle(&mut self, new: &[u8]) {
        assert_eq!(new.len(), self.needle.len());
        self.needle.clear();
        self.needle.extend_from_slice(new);
    }

    fn assert_integrity(&self) {
        let mut data_len = 0usize;
        for meta in self.meta.iter() {
            data_len += meta.cell_map.len();
        }
        assert_eq!(data_len, self.data.len());
        assert!(self.data.is_empty() || self.data_offset < self.data.len());
    }
}

/// ASCII case-insensitive substring search, matching `std.ascii.findIgnoreCase`.
fn find_ignore_case(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    haystack
        .windows(needle.len())
        .position(|window| window.eq_ignore_ascii_case(needle))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::point::{Coordinate, Point, Tag};
    use crate::terminal::screen::{self, Screen};
    use crate::terminal::terminal::{self, Terminal};

    fn screen(cols: CellCountInt, rows: CellCountInt, scrollback: Option<usize>) -> Screen {
        Screen::init(screen::Options {
            cols,
            rows,
            max_scrollback_bytes: scrollback,
            max_scrollback_lines: None,
        })
        .unwrap()
    }

    fn term(cols: CellCountInt, rows: CellCountInt, scrollback: Option<usize>) -> Terminal {
        Terminal::init(terminal::Options {
            cols,
            rows,
            max_scrollback_bytes: scrollback,
            ..Default::default()
        })
        .unwrap()
    }

    fn points(list: &PageList, hl: &Flattened) -> (Point, Point) {
        let sel = hl.untracked();
        (
            list.point_from_pin(Tag::Active, sel.start).unwrap(),
            list.point_from_pin(Tag::Active, sel.end).unwrap(),
        )
    }

    fn active(x: CellCountInt, y: u32) -> Point {
        Point::Active(Coordinate { x, y })
    }

    #[test]
    fn empty_on_init() {
        let w = SlidingWindow::init(SearchDirection::Forward, b"boo!");
        assert_eq!(0, w.data.len());
        assert_eq!(0, w.meta.len());
    }

    #[test]
    fn empty_needle_has_no_matches() {
        let mut w = SlidingWindow::init(SearchDirection::Forward, b"");
        let mut s = screen(80, 24, Some(0));
        s.test_write_string("hello").unwrap();

        let node = s.pages.first().unwrap();
        w.append(&mut s.pages, node).unwrap();
        assert!(w.next().is_none());
    }

    #[test]
    fn single_append() {
        let mut w = SlidingWindow::init(SearchDirection::Forward, b"boo!");
        let mut s = screen(80, 24, Some(0));
        s.test_write_string("hello. boo! hello. boo!").unwrap();

        assert_eq!(s.pages.first(), s.pages.last());
        let node = s.pages.first().unwrap();
        w.append(&mut s.pages, node).unwrap();

        {
            let h = w.next().unwrap();
            assert_eq!((active(7, 0), active(10, 0)), points(&s.pages, &h));
        }
        {
            let h = w.next().unwrap();
            assert_eq!((active(19, 0), active(22, 0)), points(&s.pages, &h));
        }
        assert!(w.next().is_none());
        assert!(w.next().is_none());
    }

    #[test]
    fn single_append_case_insensitive_ascii() {
        let mut w = SlidingWindow::init(SearchDirection::Forward, b"Boo!");
        let mut s = screen(80, 24, Some(0));
        s.test_write_string("hello. boo! hello. boo!").unwrap();

        assert_eq!(s.pages.first(), s.pages.last());
        let node = s.pages.first().unwrap();
        w.append(&mut s.pages, node).unwrap();

        {
            let h = w.next().unwrap();
            assert_eq!((active(7, 0), active(10, 0)), points(&s.pages, &h));
        }
        {
            let h = w.next().unwrap();
            assert_eq!((active(19, 0), active(22, 0)), points(&s.pages, &h));
        }
        assert!(w.next().is_none());
        assert!(w.next().is_none());
    }

    #[test]
    fn single_append_single_char() {
        let mut w = SlidingWindow::init(SearchDirection::Forward, b"b");
        let mut s = screen(80, 24, Some(0));
        s.test_write_string("hello. boo! hello. boo!").unwrap();

        assert_eq!(s.pages.first(), s.pages.last());
        let node = s.pages.first().unwrap();
        w.append(&mut s.pages, node).unwrap();

        {
            let h = w.next().unwrap();
            assert_eq!((active(7, 0), active(7, 0)), points(&s.pages, &h));
        }
        {
            let h = w.next().unwrap();
            assert_eq!((active(19, 0), active(19, 0)), points(&s.pages, &h));
        }
        assert!(w.next().is_none());
        assert!(w.next().is_none());
    }

    #[test]
    fn single_append_no_match() {
        let mut w = SlidingWindow::init(SearchDirection::Forward, b"nope!");
        let mut s = screen(80, 24, Some(0));
        s.test_write_string("hello. boo! hello. boo!").unwrap();

        assert_eq!(s.pages.first(), s.pages.last());
        let node = s.pages.first().unwrap();
        w.append(&mut s.pages, node).unwrap();

        assert!(w.next().is_none());
        assert!(w.next().is_none());
        assert_eq!(1, w.meta.len());
    }

    fn two_page_screen() -> Screen {
        let mut s = screen(80, 24, Some(1000));

        let first = s.pages.first().unwrap();
        let first_page_rows = s.pages.node(first).capacity().rows;
        for _ in 0..first_page_rows - 1 {
            s.test_write_string("\n").unwrap();
        }
        for _ in 0..s.pages.cols - 4 {
            s.test_write_string("x").unwrap();
        }
        s.test_write_string("boo!").unwrap();
        assert_eq!(s.pages.first(), s.pages.last());
        s.test_write_string("\n").unwrap();
        assert_ne!(s.pages.first(), s.pages.last());
        s.test_write_string("hello. boo!").unwrap();
        s
    }

    #[test]
    fn two_pages() {
        let mut w = SlidingWindow::init(SearchDirection::Forward, b"boo!");
        let mut s = two_page_screen();

        let node = s.pages.first().unwrap();
        w.append(&mut s.pages, node).unwrap();
        let next = s.pages.next_node(node).unwrap();
        w.append(&mut s.pages, next).unwrap();

        {
            let h = w.next().unwrap();
            assert_eq!((active(76, 22), active(79, 22)), points(&s.pages, &h));
        }
        {
            let h = w.next().unwrap();
            assert_eq!((active(7, 23), active(10, 23)), points(&s.pages, &h));
        }
        assert!(w.next().is_none());
        assert!(w.next().is_none());
    }

    #[test]
    fn two_pages_single_char() {
        let mut w = SlidingWindow::init(SearchDirection::Forward, b"b");
        let mut s = two_page_screen();

        let node = s.pages.first().unwrap();
        w.append(&mut s.pages, node).unwrap();
        let next = s.pages.next_node(node).unwrap();
        w.append(&mut s.pages, next).unwrap();

        {
            let h = w.next().unwrap();
            assert_eq!((active(76, 22), active(76, 22)), points(&s.pages, &h));
        }
        {
            let h = w.next().unwrap();
            assert_eq!((active(7, 23), active(7, 23)), points(&s.pages, &h));
        }
        assert!(w.next().is_none());
        assert!(w.next().is_none());
    }

    fn boundary_screen(text: &str) -> Screen {
        let mut s = screen(80, 24, Some(1000));
        let first = s.pages.first().unwrap();
        let first_page_rows = s.pages.node(first).capacity().rows;
        for _ in 0..first_page_rows - 1 {
            s.test_write_string("\n").unwrap();
        }
        for _ in 0..s.pages.cols - 4 {
            s.test_write_string("x").unwrap();
        }
        s.test_write_string(text).unwrap();
        assert_eq!(s.pages.first(), s.pages.last());
        s
    }

    #[test]
    fn two_pages_match_across_boundary() {
        let mut w = SlidingWindow::init(SearchDirection::Forward, b"hello, world");
        let mut s = boundary_screen("hell");
        s.test_write_string("o, world!").unwrap();
        assert_ne!(s.pages.first(), s.pages.last());

        let node = s.pages.first().unwrap();
        w.append(&mut s.pages, node).unwrap();
        let next = s.pages.next_node(node).unwrap();
        w.append(&mut s.pages, next).unwrap();

        {
            let h = w.next().unwrap();
            assert_eq!((active(76, 22), active(7, 23)), points(&s.pages, &h));
        }
        assert!(w.next().is_none());
        assert!(w.next().is_none());
        assert_eq!(2, w.meta.len());
    }

    #[test]
    fn two_pages_no_match_across_boundary_with_newline() {
        let mut w = SlidingWindow::init(SearchDirection::Forward, b"hello, world");
        let mut s = boundary_screen("hell");
        s.test_write_string("\no, world!").unwrap();
        assert_ne!(s.pages.first(), s.pages.last());

        let node = s.pages.first().unwrap();
        w.append(&mut s.pages, node).unwrap();
        let next = s.pages.next_node(node).unwrap();
        w.append(&mut s.pages, next).unwrap();

        assert!(w.next().is_none());
        assert!(w.next().is_none());
        assert_eq!(2, w.meta.len());
    }

    #[test]
    fn two_pages_no_match_across_boundary_with_newline_reverse() {
        let mut w = SlidingWindow::init(SearchDirection::Reverse, b"hello, world");
        let mut s = boundary_screen("hell");
        s.test_write_string("\no, world!").unwrap();
        assert_ne!(s.pages.first(), s.pages.last());

        let node = s.pages.first().unwrap();
        let next = s.pages.next_node(node).unwrap();
        w.append(&mut s.pages, next).unwrap();
        w.append(&mut s.pages, node).unwrap();

        assert!(w.next().is_none());
        assert!(w.next().is_none());
    }

    #[test]
    fn two_pages_no_match_prunes_first_page() {
        let mut w = SlidingWindow::init(SearchDirection::Forward, b"nope!");
        let mut s = two_page_screen();

        let node = s.pages.first().unwrap();
        w.append(&mut s.pages, node).unwrap();
        let next = s.pages.next_node(node).unwrap();
        w.append(&mut s.pages, next).unwrap();

        assert!(w.next().is_none());
        assert!(w.next().is_none());
        assert_eq!(1, w.meta.len());
    }

    #[test]
    fn two_pages_no_match_keeps_both_pages() {
        let mut s = two_page_screen();
        let first = s.pages.first().unwrap();
        let first_page_rows = s.pages.node(first).capacity().rows;
        let needle = vec![b'x'; usize::from(first_page_rows) * usize::from(s.pages.cols)];

        let mut w = SlidingWindow::init(SearchDirection::Forward, &needle);
        w.append(&mut s.pages, first).unwrap();
        let next = s.pages.next_node(first).unwrap();
        w.append(&mut s.pages, next).unwrap();

        assert!(w.next().is_none());
        assert!(w.next().is_none());
        assert_eq!(2, w.meta.len());
    }

    #[test]
    fn single_append_across_circular_buffer_boundary() {
        let mut w = SlidingWindow::init(SearchDirection::Forward, b"abc");
        let mut s = screen(80, 24, Some(0));
        s.test_write_string("XXXXXXXXXXXXXXXXXXXboo!XXXXX").unwrap();

        assert_eq!(s.pages.first(), s.pages.last());
        let node = s.pages.first().unwrap();
        w.append(&mut s.pages, node).unwrap();
        w.append(&mut s.pages, node).unwrap();
        {
            let (a, b) = w.data.ptr_slices(0, w.data.len());
            assert!(!a.is_empty());
            assert!(b.is_empty());
        }

        assert!(w.next().is_none());
        assert_eq!(1, w.meta.len());

        w.test_change_needle(b"boo");

        w.append(&mut s.pages, node).unwrap();
        {
            let (a, b) = w.data.ptr_slices(0, w.data.len());
            assert!(!a.is_empty());
            assert!(!b.is_empty());
        }
        {
            let h = w.next().unwrap();
            assert_eq!((active(19, 0), active(21, 0)), points(&s.pages, &h));
        }
        assert!(w.next().is_none());
    }

    #[test]
    fn single_append_match_on_boundary() {
        let mut w = SlidingWindow::init(SearchDirection::Forward, b"abcd");
        let mut s = screen(80, 24, Some(0));
        s.test_write_string("o!XXXXXXXXXXXXXXXXXXXbo").unwrap();

        assert_eq!(s.pages.first(), s.pages.last());
        let node = s.pages.first().unwrap();
        let rows = s.pages.node_rows(node);
        unsafe {
            (*s.pages.page(node).get_row(rows - 1)).set_wrap(true);
        }

        w.append(&mut s.pages, node).unwrap();
        w.append(&mut s.pages, node).unwrap();
        {
            let (a, b) = w.data.ptr_slices(0, w.data.len());
            assert!(!a.is_empty());
            assert!(b.is_empty());
        }

        assert!(w.next().is_none());
        assert_eq!(1, w.meta.len());

        w.test_change_needle(b"boo!");

        w.append(&mut s.pages, node).unwrap();
        {
            let (a, b) = w.data.ptr_slices(0, w.data.len());
            assert!(!a.is_empty());
            assert!(!b.is_empty());
        }
        {
            let h = w.next().unwrap();
            assert_eq!((active(21, 0), active(1, 0)), points(&s.pages, &h));
        }
        assert!(w.next().is_none());
    }

    #[test]
    fn single_append_reversed() {
        let mut w = SlidingWindow::init(SearchDirection::Reverse, b"boo!");
        let mut s = screen(80, 24, Some(0));
        s.test_write_string("hello. boo! hello. boo!").unwrap();

        assert_eq!(s.pages.first(), s.pages.last());
        let node = s.pages.first().unwrap();
        w.append(&mut s.pages, node).unwrap();

        {
            let h = w.next().unwrap();
            assert_eq!((active(19, 0), active(22, 0)), points(&s.pages, &h));
        }
        {
            let h = w.next().unwrap();
            assert_eq!((active(7, 0), active(10, 0)), points(&s.pages, &h));
        }
        assert!(w.next().is_none());
        assert!(w.next().is_none());
    }

    #[test]
    fn single_append_no_match_reversed() {
        let mut w = SlidingWindow::init(SearchDirection::Reverse, b"nope!");
        let mut s = screen(80, 24, Some(0));
        s.test_write_string("hello. boo! hello. boo!").unwrap();

        assert_eq!(s.pages.first(), s.pages.last());
        let node = s.pages.first().unwrap();
        w.append(&mut s.pages, node).unwrap();

        assert!(w.next().is_none());
        assert!(w.next().is_none());
        assert_eq!(1, w.meta.len());
    }

    #[test]
    fn two_pages_reversed() {
        let mut w = SlidingWindow::init(SearchDirection::Reverse, b"boo!");
        let mut s = two_page_screen();

        let node = s.pages.first().unwrap();
        let next = s.pages.next_node(node).unwrap();
        w.append(&mut s.pages, next).unwrap();
        w.append(&mut s.pages, node).unwrap();

        {
            let h = w.next().unwrap();
            assert_eq!((active(7, 23), active(10, 23)), points(&s.pages, &h));
        }
        {
            let h = w.next().unwrap();
            assert_eq!((active(76, 22), active(79, 22)), points(&s.pages, &h));
        }
        assert!(w.next().is_none());
        assert!(w.next().is_none());
    }

    #[test]
    fn two_pages_match_across_boundary_reversed() {
        let mut w = SlidingWindow::init(SearchDirection::Reverse, b"hello, world");
        let mut s = boundary_screen("hell");
        s.test_write_string("o, world!").unwrap();
        assert_ne!(s.pages.first(), s.pages.last());

        let node = s.pages.first().unwrap();
        let next = s.pages.next_node(node).unwrap();
        w.append(&mut s.pages, next).unwrap();
        w.append(&mut s.pages, node).unwrap();

        {
            let h = w.next().unwrap();
            assert_eq!(2, h.chunks.len());
            assert_eq!(node, h.chunks[0].node);
            assert_eq!(s.pages.node(node).serial, h.chunks[0].serial);
            assert_eq!(next, h.chunks[1].node);
            assert_eq!(s.pages.node(next).serial, h.chunks[1].serial);
            assert_eq!((active(76, 22), active(7, 23)), points(&s.pages, &h));
        }
        assert!(w.next().is_none());
        assert!(w.next().is_none());
        assert_eq!(1, w.meta.len());
    }

    #[test]
    fn two_pages_no_match_prunes_first_page_reversed() {
        let mut w = SlidingWindow::init(SearchDirection::Reverse, b"nope!");
        let mut s = two_page_screen();

        let node = s.pages.first().unwrap();
        let next = s.pages.next_node(node).unwrap();
        w.append(&mut s.pages, next).unwrap();
        w.append(&mut s.pages, node).unwrap();

        assert!(w.next().is_none());
        assert!(w.next().is_none());
        assert_eq!(1, w.meta.len());
    }

    #[test]
    fn two_pages_no_match_keeps_both_pages_reversed() {
        let mut s = two_page_screen();
        let first = s.pages.first().unwrap();
        let first_page_rows = s.pages.node(first).capacity().rows;
        let needle = vec![b'x'; usize::from(first_page_rows) * usize::from(s.pages.cols)];

        let mut w = SlidingWindow::init(SearchDirection::Reverse, &needle);
        let next = s.pages.next_node(first).unwrap();
        w.append(&mut s.pages, next).unwrap();
        w.append(&mut s.pages, first).unwrap();

        assert!(w.next().is_none());
        assert!(w.next().is_none());
        assert_eq!(2, w.meta.len());
    }

    #[test]
    fn single_append_across_circular_buffer_boundary_reversed() {
        let mut w = SlidingWindow::init(SearchDirection::Reverse, b"abc");
        let mut s = screen(80, 24, Some(0));
        s.test_write_string("XXXXXXXXXXXXXXXXXXXboo!XXXXX").unwrap();

        assert_eq!(s.pages.first(), s.pages.last());
        let node = s.pages.first().unwrap();
        w.append(&mut s.pages, node).unwrap();
        w.append(&mut s.pages, node).unwrap();
        {
            let (a, b) = w.data.ptr_slices(0, w.data.len());
            assert!(!a.is_empty());
            assert!(b.is_empty());
        }

        assert!(w.next().is_none());
        assert_eq!(1, w.meta.len());
        w.test_change_needle(b"oob");

        w.append(&mut s.pages, node).unwrap();
        {
            let (a, b) = w.data.ptr_slices(0, w.data.len());
            assert!(!a.is_empty());
            assert!(!b.is_empty());
        }
        {
            let h = w.next().unwrap();
            assert_eq!((active(19, 0), active(21, 0)), points(&s.pages, &h));
        }
        assert!(w.next().is_none());
    }

    #[test]
    fn single_append_match_on_boundary_reversed() {
        let mut w = SlidingWindow::init(SearchDirection::Reverse, b"abcd");
        let mut s = screen(80, 24, Some(0));
        s.test_write_string("o!XXXXXXXXXXXXXXXXXXXbo").unwrap();

        assert_eq!(s.pages.first(), s.pages.last());
        let node = s.pages.first().unwrap();
        let rows = s.pages.node_rows(node);
        unsafe {
            (*s.pages.page(node).get_row(rows - 1)).set_wrap(true);
        }

        w.append(&mut s.pages, node).unwrap();
        w.append(&mut s.pages, node).unwrap();
        {
            let (a, b) = w.data.ptr_slices(0, w.data.len());
            assert!(!a.is_empty());
            assert!(b.is_empty());
        }

        assert!(w.next().is_none());
        assert_eq!(1, w.meta.len());
        w.test_change_needle(b"!oob");

        w.append(&mut s.pages, node).unwrap();
        {
            let (a, b) = w.data.ptr_slices(0, w.data.len());
            assert!(!a.is_empty());
            assert!(!b.is_empty());
        }
        {
            let h = w.next().unwrap();
            assert_eq!((active(21, 0), active(1, 0)), points(&s.pages, &h));
        }
        assert!(w.next().is_none());
    }

    #[test]
    fn single_append_soft_wrapped() {
        let mut w = SlidingWindow::init(SearchDirection::Forward, b"boo!");
        let mut t = term(4, 5, None);
        t.print_string(b"A\nxxboo!\nC").unwrap();

        let s = t.screens.active();
        assert_eq!(s.pages.first(), s.pages.last());
        let node = s.pages.first().unwrap();
        w.append(&mut t.screens.active_mut().pages, node).unwrap();

        {
            let h = w.next().unwrap();
            let sel = h.untracked();
            let pages = &t.screens.active().pages;
            assert_eq!(
                Point::Active(Coordinate { x: 2, y: 1 }),
                pages.point_from_pin(Tag::Active, sel.start).unwrap()
            );
            assert_eq!(
                Point::Active(Coordinate { x: 1, y: 2 }),
                pages.point_from_pin(Tag::Active, sel.end).unwrap()
            );
        }
        assert!(w.next().is_none());
        assert!(w.next().is_none());
    }

    #[test]
    fn single_append_reversed_soft_wrapped() {
        let mut w = SlidingWindow::init(SearchDirection::Reverse, b"boo!");
        let mut t = term(4, 5, None);
        t.print_string(b"A\nxxboo!\nC").unwrap();

        let s = t.screens.active();
        assert_eq!(s.pages.first(), s.pages.last());
        let node = s.pages.first().unwrap();
        w.append(&mut t.screens.active_mut().pages, node).unwrap();

        {
            let h = w.next().unwrap();
            let sel = h.untracked();
            let pages = &t.screens.active().pages;
            assert_eq!(
                Point::Active(Coordinate { x: 2, y: 1 }),
                pages.point_from_pin(Tag::Active, sel.start).unwrap()
            );
            assert_eq!(
                Point::Active(Coordinate { x: 1, y: 2 }),
                pages.point_from_pin(Tag::Active, sel.end).unwrap()
            );
        }
        assert!(w.next().is_none());
        assert!(w.next().is_none());
    }

    #[test]
    fn append_whitespace_only_node() {
        let mut w = SlidingWindow::init(SearchDirection::Forward, b"x");
        let mut s = screen(80, 24, Some(0));

        let node = s.pages.first().unwrap();
        let rows = s.pages.node_rows(node);
        unsafe {
            (*s.pages.page(node).get_row(rows - 1)).set_wrap(true);
        }

        assert_eq!(s.pages.first(), s.pages.last());
        w.append(&mut s.pages, node).unwrap();
        assert!(w.next().is_none());
    }
}
