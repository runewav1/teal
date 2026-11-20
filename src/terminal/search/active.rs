//! Active-area search.
//!
//! This is a port of `src/terminal/search/active.zig`.
//!
//! # Divergence from Ghostty
//!
//! - [`ActiveSearch::init`] copies the needle and does not take an allocator.
//! - [`ActiveSearch::update`] takes `&mut PageList` so compressed pages can be
//!   preserved without changing storage. It returns a [`NodeId`] rather than a
//!   raw node pointer.
//! - The search always runs forward, matching upstream. Active areas are small,
//!   so reversing the work is not worthwhile.

use crate::terminal::highlight::Flattened;
use crate::terminal::pagelist::{NodeId, PageError, PageList};

use super::sliding_window::{SearchDirection, SlidingWindow};

/// Searches only the mutable active area of a [`PageList`].
///
/// The active area is the only part of the terminal that may change while a
/// search is active. This searcher reloads it and re-searches, while returning
/// the first covered history node so a history search can overlap safely.
pub struct ActiveSearch {
    window: SlidingWindow,
}

impl ActiveSearch {
    /// Create a search for the given needle.
    pub fn init(needle: &[u8]) -> Self {
        Self {
            window: SlidingWindow::init(SearchDirection::Forward, needle),
        }
    }

    /// The needle used by this search.
    pub fn needle(&self) -> &[u8] {
        self.window.needle()
    }

    /// Reload the active area from the page list.
    ///
    /// This does not perform the search; it only copies the data needed to
    /// search later, so callers can hold a page-list lock briefly.
    ///
    /// Returns the first page (in reverse order) covered by the search. There
    /// may be duplicates with a history search, and this page may still be
    /// mutable, so history results should prune anything in the active area.
    /// `None` means the active area currently covers the whole page list.
    pub fn update(&mut self, list: &mut PageList) -> Result<Option<NodeId>, PageError> {
        self.window.clear_and_retain_capacity();

        // An empty needle is an inactive search and has no overlap/history.
        if self.window.needle().is_empty() {
            return Ok(None);
        }

        // Add enough pages to cover the active area.
        let mut rem = usize::from(list.rows);
        let mut node = list.last();
        let mut last_node = None;

        while let Some(id) = node {
            self.window.append(list, id)?;
            last_node = Some(id);

            // If this page covers the remaining active rows, the first
            // overlap page is one older.
            let rows = list.node_rows(id);
            if rem <= rows {
                node = list.prev_node(id);
                break;
            }
            rem -= rows;
            node = list.prev_node(id);
        }

        // Add enough overlap for needle.len() - 1 bytes so matches crossing a
        // soft-wrap boundary are still visible.
        let overlap_needed = self.window.needle().len() - 1;
        if overlap_needed > 0 {
            while let Some(id) = node {
                let Some(appended) = self.window.append_if_wrapped(list, id)? else {
                    break;
                };
                if appended.content_len >= overlap_needed {
                    break;
                }
                node = list.prev_node(id);
            }
        }

        Ok(last_node)
    }

    /// Find the next match in the active area.
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Option<Flattened> {
        self.window.next()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::point::{Coordinate, Point, Tag};
    use crate::terminal::terminal::{self, Terminal};

    fn term() -> Terminal {
        Terminal::init(terminal::Options {
            cols: 10,
            rows: 10,
            max_scrollback_bytes: Some(10_000),
            ..Default::default()
        })
        .unwrap()
    }

    fn active(x: u16, y: u32) -> Point {
        Point::Active(Coordinate { x, y })
    }

    #[test]
    fn simple_search() {
        let mut t = term();
        t.print_string(b"Fizz\nBuzz\nFizz\nBang").unwrap();

        let mut search = ActiveSearch::init(b"Fizz");
        search.update(&mut t.screens.active_mut().pages).unwrap();

        {
            let h = search.next().unwrap();
            let sel = h.untracked();
            let pages = &t.screens.active().pages;
            assert_eq!(
                active(0, 0),
                pages.point_from_pin(Tag::Active, sel.start).unwrap()
            );
            assert_eq!(
                active(3, 0),
                pages.point_from_pin(Tag::Active, sel.end).unwrap()
            );
        }
        {
            let h = search.next().unwrap();
            let sel = h.untracked();
            let pages = &t.screens.active().pages;
            assert_eq!(
                active(0, 2),
                pages.point_from_pin(Tag::Active, sel.start).unwrap()
            );
            assert_eq!(
                active(3, 2),
                pages.point_from_pin(Tag::Active, sel.end).unwrap()
            );
        }
        assert!(search.next().is_none());
    }

    #[test]
    fn clear_screen_and_search() {
        let mut t = term();
        t.print_string(b"Fizz\nBuzz\nFizz\nBang").unwrap();

        let mut search = ActiveSearch::init(b"Fizz");
        search.update(&mut t.screens.active_mut().pages).unwrap();

        t.erase_display(crate::terminal::csi::EraseDisplay::Complete, false);
        t.set_cursor_pos(1, 1);
        t.print_string(b"Buzz\nFizz\nBuzz").unwrap();
        search.update(&mut t.screens.active_mut().pages).unwrap();

        {
            let h = search.next().unwrap();
            let sel = h.untracked();
            let pages = &t.screens.active().pages;
            assert_eq!(
                active(0, 1),
                pages.point_from_pin(Tag::Active, sel.start).unwrap()
            );
            assert_eq!(
                active(3, 1),
                pages.point_from_pin(Tag::Active, sel.end).unwrap()
            );
        }
        assert!(search.next().is_none());
    }
}
