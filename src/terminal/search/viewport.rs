//! Viewport search.
//!
//! This is a port of `src/terminal/search/viewport.zig`.
//!
//! # Divergence from Ghostty
//!
//! - The sliding window and fingerprint own their allocations, so `init` does
//!   not take an allocator and `update` is infallible apart from page-list
//!   errors.
//! - The fingerprint stores [`NodeId`] plus serial instead of raw node
//!   pointers. Serial equality is what detects page replacement.
//! - The viewport covers whole pages, so results may include matches just
//!   outside the visible rows when they share a page, exactly as upstream.

use crate::terminal::highlight::Flattened;
use crate::terminal::pagelist::{Direction, NodeId, PageError, PageList};
use crate::terminal::point::{Coordinate, Point, Tag};

use super::sliding_window::{AppendResult, SearchDirection, SlidingWindow};

/// Searches the pages covering a page list's visible viewport.
pub struct ViewportSearch {
    window: SlidingWindow,
    fingerprint: Fingerprint,

    /// Active-area dirty tracking.
    ///
    /// `None` disables tracking, so a viewport overlapping the active area is
    /// always re-searched. `Some(false)` means it is clean; `Some(true)` means
    /// the caller marked it dirty.
    pub active_dirty: Option<bool>,
}

impl ViewportSearch {
    /// Create a viewport search for the given needle.
    pub fn init(needle: &[u8]) -> Self {
        Self {
            window: SlidingWindow::init(SearchDirection::Forward, needle),
            fingerprint: Fingerprint::default(),
            active_dirty: None,
        }
    }

    /// Reset the fingerprint and results so the next update re-searches.
    pub fn reset(&mut self) {
        self.fingerprint.clear_and_retain_capacity();
        self.window.clear_and_retain_capacity();
    }

    /// The needle used by this search.
    pub fn needle(&self) -> &[u8] {
        assert_eq!(SearchDirection::Forward, self.window.direction());
        self.window.needle()
    }

    /// Update the sliding window to the current viewport.
    ///
    /// Returns `true` when the viewport changed and a re-search is needed,
    /// `false` when nothing affecting the viewport changed.
    pub fn update(&mut self, list: &mut PageList) -> Result<bool, PageError> {
        let mut changed = self.fingerprint.update(list);

        if !changed {
            // Decide whether the active area matters. Dirty tracking, when
            // enabled, is consumed here even if the viewport is unchanged.
            let check_active = match self.active_dirty {
                None => true,
                Some(false) => false,
                Some(true) => {
                    self.active_dirty = Some(false);
                    true
                }
            };

            if check_active {
                // The viewport is always at least as large as the active area.
                // If it contains either boundary of the active area, it
                // overlaps it and must be re-searched because the active area
                // is mutable.
                let active_tl = list.get_top_left(Tag::Active);
                let active_br = list.get_bottom_right(Tag::Active).unwrap();
                changed = self
                    .fingerprint
                    .entries
                    .iter()
                    .any(|entry| entry.node == active_tl.node || entry.node == active_br.node);
            }
        }

        if !changed {
            return Ok(false);
        }

        if let Some(dirty) = self.active_dirty.as_mut() {
            *dirty = false;
        }

        self.window.clear_and_retain_capacity();

        // Only soft-wrapped prior pages can contribute a cross-page match.
        let overlap_len = self.window.needle().len().saturating_sub(1);
        if overlap_len > 0
            && let Some(first_entry) = self.fingerprint.entries.first()
        {
            let mut node = list.prev_node(first_entry.node);
            let mut added = 0usize;
            while let Some(id) = node {
                let Some(appended) = self.window.append_if_wrapped(list, id)? else {
                    break;
                };
                added += appended.content_len;
                if added >= overlap_len {
                    break;
                }
                node = list.prev_node(id);
            }
        }

        // Reuse the fingerprint nodes to seed the window. The last append's
        // wrap state decides whether trailing pages can join a match.
        let mut end_append: Option<AppendResult> = None;
        for entry in &self.fingerprint.entries {
            end_append = Some(self.window.append(list, entry.node)?);
        }

        if let (Some(end_append), Some(last_entry)) = (end_append, self.fingerprint.entries.last())
            && end_append.last_row_wrapped
        {
            let mut node = list.next_node(last_entry.node);
            let mut added = 0usize;
            while let Some(id) = node {
                let appended = self.window.append(list, id)?;
                added += appended.content_len;
                if added >= overlap_len {
                    break;
                }
                if !appended.last_row_wrapped {
                    break;
                }
                node = list.next_node(id);
            }
        }

        Ok(true)
    }

    /// Find the next match in the viewport.
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Option<Flattened> {
        self.window.next()
    }
}

/// The nodes and generations making up the viewport.
#[derive(Default)]
struct Fingerprint {
    entries: Vec<Entry>,
}

#[derive(Clone, Copy)]
struct Entry {
    node: NodeId,
    serial: u64,
}

impl Fingerprint {
    fn clear_and_retain_capacity(&mut self) {
        self.entries.clear();
    }

    /// Update the fingerprint to match the current viewport.
    ///
    /// Returns true if it changed. The viewport can have at most one entry per
    /// visible row; the buffer is reused and only shrunk when it got shorter.
    fn update(&mut self, pages: &mut PageList) -> bool {
        let target_capacity = usize::from(pages.rows);
        if self.entries.capacity() < target_capacity {
            self.entries.reserve(target_capacity - self.entries.len());
        }

        let old_len = self.entries.len();
        let mut changed = false;
        let mut i = 0usize;

        let mut it = pages.page_iterator(
            Direction::RightDown,
            Point::Viewport(Coordinate { x: 0, y: 0 }),
            None,
        );
        while let Some(chunk) = it.next(pages) {
            let entry = Entry {
                node: chunk.node,
                serial: pages.node(chunk.node).serial,
            };

            if !changed {
                changed = i >= old_len
                    || self.entries[i].node != entry.node
                    || self.entries[i].serial != entry.serial;
            }

            if i < self.entries.len() {
                self.entries[i] = entry;
            } else {
                self.entries.push(entry);
            }
            i += 1;
        }

        self.entries.truncate(i);
        changed || i != old_len
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::point::{Coordinate, Point, Tag};
    use crate::terminal::terminal::{self, Terminal};

    fn term(cols: u16, rows: u16, scrollback: Option<usize>) -> Terminal {
        Terminal::init(terminal::Options {
            cols,
            rows,
            max_scrollback_bytes: scrollback,
            ..Default::default()
        })
        .unwrap()
    }

    fn active(x: u16, y: u32) -> Point {
        Point::Active(Coordinate { x, y })
    }

    fn screen(x: u16, y: u32) -> Point {
        Point::Screen(Coordinate { x, y })
    }

    #[test]
    fn simple_search() {
        let mut t = term(10, 10, Some(10_000));
        t.print_string(b"Fizz\nBuzz\nFizz\nBang").unwrap();

        let mut search = ViewportSearch::init(b"Fizz");
        assert!(search.update(&mut t.screens.active_mut().pages).unwrap());

        // The viewport contains the active area, so this always re-searches
        // with dirty tracking disabled.
        assert!(search.update(&mut t.screens.active_mut().pages).unwrap());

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
    fn fingerprint_detects_node_generation_changes() {
        let mut t = term(10, 10, Some(10_000));
        let mut search = ViewportSearch::init(b"needle");
        search.active_dirty = Some(false);

        assert!(search.update(&mut t.screens.active_mut().pages).unwrap());
        assert!(!search.update(&mut t.screens.active_mut().pages).unwrap());

        let old_entry = search.fingerprint.entries[0];
        let node = t.screens.active().pages.first().unwrap();
        assert_eq!(node, old_entry.node);
        let original_serial = t.screens.active().pages.node(node).serial;
        t.screens.active_mut().pages.node_mut(node).serial += 1;

        // The same node but a different generation must rebuild the cache.
        assert!(search.update(&mut t.screens.active_mut().pages).unwrap());
        let new_entry = search.fingerprint.entries[0];
        assert_eq!(old_entry.node, new_entry.node);
        assert_ne!(old_entry.serial, new_entry.serial);

        t.screens.active_mut().pages.node_mut(node).serial = original_serial;
    }

    #[test]
    fn fingerprint_only_allocates_on_changes() {
        let mut t = term(10, 10, Some(10_000));
        let mut search = ViewportSearch::init(b"needle");
        search.active_dirty = Some(false);

        assert!(search.update(&mut t.screens.active_mut().pages).unwrap());
        let capacity = search.fingerprint.entries.capacity();

        // An unchanged viewport reuses the fingerprint capacity and does not
        // report a change. Upstream proves this with a failing allocator; an
        // infallible `Vec` reallocation would be the observable equivalent.
        assert!(!search.update(&mut t.screens.active_mut().pages).unwrap());
        assert_eq!(capacity, search.fingerprint.entries.capacity());
    }

    #[test]
    fn clear_screen_and_search() {
        let mut t = term(10, 10, Some(10_000));
        t.print_string(b"Fizz\nBuzz\nFizz\nBang").unwrap();

        let mut search = ViewportSearch::init(b"Fizz");
        assert!(search.update(&mut t.screens.active_mut().pages).unwrap());

        t.erase_display(crate::terminal::csi::EraseDisplay::Complete, false);
        t.set_cursor_pos(1, 1);
        t.print_string(b"Buzz\nFizz\nBuzz").unwrap();
        assert!(search.update(&mut t.screens.active_mut().pages).unwrap());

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

    #[test]
    fn clear_screen_and_search_dirty_tracking() {
        let mut t = term(10, 10, Some(10_000));
        t.print_string(b"Fizz\nBuzz\nFizz\nBang").unwrap();

        let mut search = ViewportSearch::init(b"Fizz");
        search.active_dirty = Some(false);

        assert!(search.update(&mut t.screens.active_mut().pages).unwrap());
        assert!(!search.update(&mut t.screens.active_mut().pages).unwrap());

        t.erase_display(crate::terminal::csi::EraseDisplay::Complete, false);
        t.set_cursor_pos(1, 1);
        t.print_string(b"Buzz\nFizz\nBuzz").unwrap();

        assert!(!search.update(&mut t.screens.active_mut().pages).unwrap());

        search.active_dirty = Some(true);
        assert!(search.update(&mut t.screens.active_mut().pages).unwrap());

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

    #[test]
    fn history_search_no_active_area() {
        let mut t = term(10, 2, Some(10_000));
        let first_page_rows = {
            let pages = &mut t.screens.active_mut().pages;
            let first = pages.first().unwrap();
            pages.node(first).capacity().rows
        };

        t.print_string(b"Fizz\n").unwrap();
        for _ in 1..first_page_rows - 1 {
            t.print_string(b"\n").unwrap();
        }
        assert_eq!(
            t.screens.active().pages.first(),
            t.screens.active().pages.last()
        );

        t.print_string(b"\n").unwrap();
        assert_ne!(
            t.screens.active().pages.first(),
            t.screens.active().pages.last()
        );
        t.print_string(b"Buzz\nFizz").unwrap();
        t.scroll_viewport(terminal::ScrollViewport::Top);

        let mut search = ViewportSearch::init(b"Fizz");
        assert!(search.update(&mut t.screens.active_mut().pages).unwrap());

        {
            let h = search.next().unwrap();
            let sel = h.untracked();
            let pages = &t.screens.active().pages;
            assert_eq!(
                screen(0, 0),
                pages.point_from_pin(Tag::Screen, sel.start).unwrap()
            );
            assert_eq!(
                screen(3, 0),
                pages.point_from_pin(Tag::Screen, sel.end).unwrap()
            );
        }
        assert!(search.next().is_none());

        assert!(!search.update(&mut t.screens.active_mut().pages).unwrap());
        assert!(search.next().is_none());
    }
}
