//! Page-list history search.
//!
//! This is a port of `src/terminal/search/pagelist.zig`.
//!
//! # Divergence from Ghostty
//!
//! - The searcher owns its [`SlidingWindow`] and a [`PinId`] into the list's
//!   tracked-pin pool, but it does not store a `*PageList`. The list is passed
//!   to every operation that inspects it (`init`, `feed`, and `deinit`).
//! - `deinitListInvalid` is a consuming method in this port; the list is gone
//!   by the time it runs, so there is no pin to untrack.
//! - Flattened highlights own their chunks, so `next` returns a value that does
//!   not borrow the window.
//! - The search frontier is a tracked pin, as upstream, which keeps the
//!   position valid when scrollback pruning recycles pages or when older pages
//!   are prepended during incremental snapshot restore.

use crate::terminal::highlight::Flattened;
use crate::terminal::pagelist::{NodeId, PageError, PageList, Pin, PinId};

use super::sliding_window::{SearchDirection, SlidingWindow};

/// Searches for a needle through immutable pages of a [`PageList`].
///
/// Pages are searched newest to oldest starting at the given node. The caller
/// must ensure the page list does not change between calls that inspect it.
pub struct PageListSearch {
    /// Sliding window of page contents and metadata.
    window: SlidingWindow,

    /// Tracked pin naming the oldest node loaded so far.
    pin: PinId,
}

impl PageListSearch {
    /// Initialize a reverse search starting at `start`.
    ///
    /// The needle is copied. The page list is read to seed the window with the
    /// starting page and to register the tracked frontier pin.
    pub fn init(needle: &[u8], list: &mut PageList, start: NodeId) -> Result<Self, PageError> {
        // A tracked pin keeps the frontier safe when the page list prunes or
        // recycles pages.
        let pin = list.track_pin(Pin::at(
            start,
            (list.node_cols(start) - 1) as u16,
            (list.node_rows(start) - 1) as u16,
        ));

        let mut window = SlidingWindow::init(SearchDirection::Reverse, needle);
        if let Err(error) = window.append(list, start) {
            list.untrack_pin(pin);
            return Err(error);
        }

        Ok(Self { window, pin })
    }

    /// Release the search and its tracked frontier pin.
    pub fn deinit(self, list: &mut PageList) {
        list.untrack_pin(self.pin);
    }

    /// Release owned search buffers after the list has been destroyed.
    ///
    /// The pin belonged to the list's pool and died with it, so it is not
    /// touched.
    pub fn deinit_list_invalid(self) {}

    /// The tracked frontier pin id.
    pub const fn pin(&self) -> PinId {
        self.pin
    }

    /// Return the next match in the loaded pages.
    ///
    /// This does not inspect the page list.
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Option<Flattened> {
        self.window.next()
    }

    /// Feed enough additional pages to cover at least one needle length.
    ///
    /// Returns `false` when no more pages can be fed, which means the search
    /// has reached the oldest page or the frontier pin was invalidated by
    /// pruning.
    pub fn feed(&mut self, list: &mut PageList) -> Result<bool, PageError> {
        let frontier = list.pin_get(self.pin);

        // A garbage pin means our position was recycled and our progress can
        // no longer be interpreted. This is equivalent to reaching the end.
        if frontier.garbage {
            return Ok(false);
        }

        let mut rem = self.window.needle().len();
        let mut node = list.prev_node(frontier.node);

        while let Some(id) = node {
            let appended = self.window.append(list, id)?;
            rem = rem.saturating_sub(appended.content_len);

            let rows = list.node_rows(id);
            let cols = list.node_cols(id);
            let pin = list.pin_mut(self.pin);
            pin.node = id;
            pin.y = (rows - 1) as u16;
            pin.x = (cols - 1) as u16;
            pin.garbage = false;

            if rem == 0 {
                break;
            }
            node = list.prev_node(id);
        }

        Ok(rem < self.window.needle().len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::page::Capacity;
    use crate::terminal::page::Cell;
    use crate::terminal::pagelist::{
        AllocationLocation, CompressionMode, FinalizeOptions, Options, Storage,
    };
    use crate::terminal::point::{Coordinate, Tag};
    use crate::terminal::size::CellCountInt;
    use crate::terminal::terminal::{self, Terminal};

    fn term(cols: CellCountInt, rows: CellCountInt, scrollback: usize) -> Terminal {
        Terminal::init(terminal::Options {
            cols,
            rows,
            max_scrollback_bytes: Some(scrollback),
            ..Default::default()
        })
        .unwrap()
    }

    fn write(t: &mut Terminal, text: &str) {
        t.print_string(text.as_bytes()).unwrap();
    }

    #[test]
    fn simple_search() {
        let mut t = term(10, 10, 10_000);
        write(&mut t, "Fizz\nBuzz\nFizz\nBang");

        let pages = &mut t.screens.active_mut().pages;
        let last = pages.last().unwrap();
        let mut search = PageListSearch::init(b"Fizz", pages, last).unwrap();

        {
            let h = search.next().unwrap();
            let sel = h.untracked();
            let pages = &t.screens.active().pages;
            assert_eq!(
                crate::terminal::point::Point::Active(Coordinate { x: 0, y: 2 }),
                pages.point_from_pin(Tag::Active, sel.start).unwrap()
            );
            assert_eq!(
                crate::terminal::point::Point::Active(Coordinate { x: 3, y: 2 }),
                pages.point_from_pin(Tag::Active, sel.end).unwrap()
            );
        }
        {
            let h = search.next().unwrap();
            let sel = h.untracked();
            let pages = &t.screens.active().pages;
            assert_eq!(
                crate::terminal::point::Point::Active(Coordinate { x: 0, y: 0 }),
                pages.point_from_pin(Tag::Active, sel.start).unwrap()
            );
            assert_eq!(
                crate::terminal::point::Point::Active(Coordinate { x: 3, y: 0 }),
                pages.point_from_pin(Tag::Active, sel.end).unwrap()
            );
        }
        assert!(search.next().is_none());
        assert!(!search.feed(&mut t.screens.active_mut().pages).unwrap());
        search.deinit(&mut t.screens.active_mut().pages);
    }

    #[test]
    fn feed_multiple_pages_with_matches() {
        let mut t = term(10, 10, 10_000);
        let first_page_rows = {
            let pages = &mut t.screens.active_mut().pages;
            let first = pages.first().unwrap();
            pages.node(first).capacity().rows
        };
        for _ in 0..first_page_rows - 1 {
            write(&mut t, "\n");
        }
        write(&mut t, "Fizz");
        assert_eq!(
            t.screens.active().pages.first(),
            t.screens.active().pages.last()
        );

        write(&mut t, "\n");
        assert_ne!(
            t.screens.active().pages.first(),
            t.screens.active().pages.last()
        );
        write(&mut t, "Buzz\nFizz");

        let pages = &mut t.screens.active_mut().pages;
        let last = pages.last().unwrap();
        let mut search = PageListSearch::init(b"Fizz", pages, last).unwrap();

        assert!(search.next().is_some());
        assert!(search.next().is_none());
        assert!(search.feed(&mut t.screens.active_mut().pages).unwrap());
        assert!(search.next().is_some());
        assert!(search.next().is_none());
        assert!(!search.feed(&mut t.screens.active_mut().pages).unwrap());
        search.deinit(&mut t.screens.active_mut().pages);
    }

    #[test]
    fn feed_multiple_pages_no_matches() {
        let mut t = term(10, 10, 10_000);
        let first_page_rows = {
            let pages = &mut t.screens.active_mut().pages;
            let first = pages.first().unwrap();
            pages.node(first).capacity().rows
        };
        for _ in 0..first_page_rows - 1 {
            write(&mut t, "\n");
        }
        write(&mut t, "Hello");
        write(&mut t, "\n");
        assert_ne!(
            t.screens.active().pages.first(),
            t.screens.active().pages.last()
        );
        write(&mut t, "World");

        let pages = &mut t.screens.active_mut().pages;
        let last = pages.last().unwrap();
        let mut search = PageListSearch::init(b"Nope", pages, last).unwrap();

        assert!(search.next().is_none());
        assert!(search.feed(&mut t.screens.active_mut().pages).unwrap());
        assert!(search.next().is_none());
        assert!(!search.feed(&mut t.screens.active_mut().pages).unwrap());
        search.deinit(&mut t.screens.active_mut().pages);
    }

    #[test]
    fn feed_iteratively_through_multiple_matches() {
        let mut t = term(80, 24, 10_000);
        let first_page_rows = {
            let pages = &mut t.screens.active_mut().pages;
            let first = pages.first().unwrap();
            pages.node(first).capacity().rows
        };
        for _ in 0..first_page_rows - 1 {
            write(&mut t, "\n");
        }
        write(&mut t, "Page1Test");
        assert_eq!(
            t.screens.active().pages.first(),
            t.screens.active().pages.last()
        );

        write(&mut t, "\n");
        assert_ne!(
            t.screens.active().pages.first(),
            t.screens.active().pages.last()
        );
        write(&mut t, "Page2Test");

        let pages = &mut t.screens.active_mut().pages;
        let last = pages.last().unwrap();
        let mut search = PageListSearch::init(b"Test", pages, last).unwrap();

        assert!(search.next().is_some());
        assert!(search.next().is_none());
        assert!(search.feed(&mut t.screens.active_mut().pages).unwrap());
        assert!(search.next().is_some());
        assert!(search.next().is_none());
        assert!(!search.feed(&mut t.screens.active_mut().pages).unwrap());
        search.deinit(&mut t.screens.active_mut().pages);
    }

    fn selected_text(pages: &mut PageList, h: &Flattened) -> String {
        let sel = h.untracked();
        let opts = crate::terminal::formatter::Options {
            emit: crate::terminal::formatter::Format::Plain,
            unwrap: true,
            trim: true,
            codepoint_map: Vec::new(),
        };
        let mut formatter = crate::terminal::formatter::PageListFormatter::new(pages, opts);
        formatter.top_left = Some(sel.start);
        formatter.bottom_right = Some(sel.end);
        let mut out = String::new();
        formatter.format(&mut out);
        out
    }

    #[test]
    fn feed_with_match_spanning_page_boundary() {
        let mut t = term(80, 24, 10_000);
        let first_page_rows = {
            let pages = &mut t.screens.active_mut().pages;
            let first = pages.first().unwrap();
            pages.node(first).capacity().rows
        };

        for _ in 0..first_page_rows - 1 {
            write(&mut t, "\n");
        }
        let cols = t.screens.active().pages.cols;
        for _ in 0..cols - 2 {
            write(&mut t, "x");
        }
        write(&mut t, "Te");
        assert_eq!(
            t.screens.active().pages.first(),
            t.screens.active().pages.last()
        );

        write(&mut t, "st");
        assert_ne!(
            t.screens.active().pages.first(),
            t.screens.active().pages.last()
        );

        let pages = &mut t.screens.active_mut().pages;
        let last = pages.last().unwrap();
        let mut search = PageListSearch::init(b"Test", pages, last).unwrap();

        assert!(search.next().is_none());
        assert!(search.feed(&mut t.screens.active_mut().pages).unwrap());

        let h = search.next().unwrap();
        let sel = h.untracked();
        assert_ne!(sel.start.node, sel.end.node);
        assert_eq!("Test", selected_text(&mut t.screens.active_mut().pages, &h));

        assert!(search.next().is_none());
        assert!(!search.feed(&mut t.screens.active_mut().pages).unwrap());
        search.deinit(&mut t.screens.active_mut().pages);
    }

    #[test]
    fn compressed_history_match_spanning_page_boundary_remains_compressed() {
        let mut t = term(80, 24, 10 * 1024 * 1024);
        let first = t.screens.active().pages.first().unwrap();
        let first_page_rows = t.screens.active().pages.node(first).capacity().rows;

        for _ in 0..first_page_rows - 1 {
            t.print_string(b"\n").unwrap();
        }
        let cols = t.screens.active().pages.cols;
        for _ in 0..cols - 2 {
            t.print_string(b"x").unwrap();
        }
        t.print_string(b"Test").unwrap();

        let second = t.screens.active().pages.next_node(first).unwrap();
        assert_eq!(Some(second), t.screens.active().pages.last());

        while t.screens.active().pages.last() == Some(second) {
            t.print_string(b"\n").unwrap();
        }
        let rows = t.screens.active().pages.rows;
        for _ in 0..rows {
            t.print_string(b"\n").unwrap();
        }
        assert_ne!(
            t.screens.active().pages.get_top_left(Tag::Active).node,
            second
        );

        let compressed = {
            let pages = &mut t.screens.active_mut().pages;
            pages.compress(CompressionMode::Full);
            assert_eq!(Storage::Compressed, pages.node(first).storage());
            assert_eq!(Storage::Compressed, pages.node(second).storage());
            let compressed = pages.memory_stats();
            assert!(compressed.compressed_pages >= 2);
            compressed
        };

        let total_pages = t.screens.active().pages.total_pages();
        let last = t.screens.active().pages.last().unwrap();
        let mut search =
            PageListSearch::init(b"Test", &mut t.screens.active_mut().pages, last).unwrap();

        let mut found: Option<Flattened> = None;
        for _ in 0..total_pages + 1 {
            if let Some(m) = search.next() {
                found = Some(m);
                break;
            }
            if !search.feed(&mut t.screens.active_mut().pages).unwrap() {
                break;
            }
        }
        assert!(found.is_some());

        let matched = found.unwrap().untracked();
        assert_eq!(first, matched.start.node);
        assert_eq!(second, matched.end.node);
        assert_eq!(cols - 2, matched.start.x);
        assert_eq!(1, matched.end.x);

        let pages = &mut t.screens.active_mut().pages;
        assert_eq!(compressed, pages.memory_stats());
        assert_eq!(Storage::Compressed, pages.node(first).storage());
        assert_eq!(Storage::Compressed, pages.node(second).storage());
        search.deinit(pages);
    }

    #[test]
    fn feed_with_match_spanning_page_boundary_with_newline() {
        let mut t = term(80, 24, 10_000);
        let first_page_rows = {
            let pages = &mut t.screens.active_mut().pages;
            let first = pages.first().unwrap();
            pages.node(first).capacity().rows
        };
        for _ in 0..first_page_rows - 1 {
            write(&mut t, "\n");
        }
        let cols = t.screens.active().pages.cols;
        for _ in 0..cols - 2 {
            write(&mut t, "x");
        }
        write(&mut t, "Te");
        assert_eq!(
            t.screens.active().pages.first(),
            t.screens.active().pages.last()
        );

        write(&mut t, "\n");
        assert_ne!(
            t.screens.active().pages.first(),
            t.screens.active().pages.last()
        );
        write(&mut t, "st");

        let pages = &mut t.screens.active_mut().pages;
        let last = pages.last().unwrap();
        let mut search = PageListSearch::init(b"Test", pages, last).unwrap();

        assert!(search.next().is_none());
        assert!(search.feed(&mut t.screens.active_mut().pages).unwrap());
        assert!(search.next().is_none());
        assert!(!search.feed(&mut t.screens.active_mut().pages).unwrap());
        search.deinit(&mut t.screens.active_mut().pages);
    }

    #[test]
    fn feed_with_pruned_page() {
        let mut p = PageList::init(Options {
            cols: 80,
            rows: 24,
            max_size: Some(0),
            max_lines: None,
        })
        .unwrap();

        let page1 = p.last().unwrap();
        while (p.node(page1).rows() as u16) < p.node(page1).capacity().rows {
            assert!(p.grow().unwrap().is_none());
        }

        let page2 = p.grow().unwrap().unwrap();
        while (p.node(page2).rows() as u16) < p.node(page2).capacity().rows {
            assert!(p.grow().unwrap().is_none());
        }

        let last = p.last().unwrap();
        let mut search = PageListSearch::init(b"Test", &mut p, last).unwrap();
        assert!(search.feed(&mut p).unwrap());
        assert!(!search.feed(&mut p).unwrap());

        let new = p.grow().unwrap().unwrap();
        assert_eq!(Some(new), p.last());
        assert_eq!(Some(page2), p.first());
        assert_eq!(Some(page1), p.last());

        assert!(!search.feed(&mut p).unwrap());
        search.deinit(&mut p);
    }

    #[test]
    fn feed_keeps_its_tracked_pin_within_a_shorter_page() {
        let mut pages = PageList::init(Options {
            cols: 10,
            rows: 2,
            max_size: None,
            max_lines: None,
        })
        .unwrap();

        let first = pages.first().unwrap();
        while pages.node(first).rows() < usize::from(pages.node(first).capacity().rows) {
            pages.grow().unwrap();
        }

        let second = pages.grow().unwrap().unwrap();
        while pages.node(second).rows() < usize::from(pages.node(second).capacity().rows) {
            pages.grow().unwrap();
        }

        pages.split(Pin::at(first, 0, 1)).unwrap();
        let shorter = pages.next_node(first).unwrap();
        assert!(pages.node(shorter).rows() < pages.node(second).rows());

        let mut search = PageListSearch::init(b"x", &mut pages, second).unwrap();
        assert!(search.feed(&mut pages).unwrap());
        assert_eq!(shorter, pages.pin_get(search.pin()).node);
        assert!(pages.pin_is_valid(pages.pin_get(search.pin())));
        search.deinit(&mut pages);
    }

    #[test]
    fn feed_discovers_pages_prepended_after_exhaustion() {
        let mut t = term(10, 10, usize::MAX);
        write(&mut t, "Fizz");

        let pages = &mut t.screens.active_mut().pages;
        let last = pages.last().unwrap();
        let mut search = PageListSearch::init(b"Fizz", pages, last).unwrap();
        assert!(search.next().is_some());
        assert!(search.next().is_none());
        assert!(!search.feed(&mut t.screens.active_mut().pages).unwrap());

        let pages = &mut t.screens.active_mut().pages;
        let old_first = pages.first().unwrap();
        {
            let mut allocation = pages
                .allocate_page(Capacity {
                    cols: 10,
                    rows: 2,
                    ..Default::default()
                })
                .unwrap();
            {
                let page = allocation.page();
                page.size.rows = 2;
                for (x, c) in b"Fizz".iter().enumerate() {
                    let rac = page.get_row_and_cell(x, 1);
                    unsafe { *rac.cell = Cell::init(u32::from(*c)) };
                }
            }
            allocation
                .finalize(AllocationLocation::Prepend, FinalizeOptions::default())
                .unwrap();
        }
        let prepended = pages.first().unwrap();
        assert_ne!(prepended, old_first);
        assert_eq!(old_first, pages.pin_get(search.pin()).node);

        assert!(search.feed(pages).unwrap());
        assert_eq!(prepended, pages.pin_get(search.pin()).node);
        let h = search.next().unwrap();
        let sel = h.untracked();
        assert_eq!(prepended, sel.start.node);
        assert_eq!(prepended, sel.end.node);
        assert_eq!(1, sel.start.y);
        assert_eq!(0, sel.start.x);
        assert_eq!(3, sel.end.x);
        assert!(search.next().is_none());
        assert!(!search.feed(pages).unwrap());
        search.deinit(pages);
    }
}
