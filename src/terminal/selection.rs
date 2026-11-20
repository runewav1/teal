//! Represents a single selection within the terminal (i.e. a highlight region).
//!
//! This is a port of `src/terminal/Selection.zig`.
//!
//! # Divergence from Ghostty
//!
//! - `Screen` is not ported yet. Every upstream `s: *const Screen` / `s: *Screen`
//!   parameter becomes `pages: &PageList` / `pages: &mut PageList`, and the
//!   [`PageList`] methods are called directly instead of going through
//!   `screen.pages`.
//! - Tracked [`Bounds`] store [`PinId`] slot identities instead of `*Pin`
//!   pointers. Upstream's pin pointer accessors (`startPtr`/`endPtr`) are
//!   therefore replaced by [`Selection::set_start`] and [`Selection::set_end`],
//!   which need the owning page list to resolve a tracked pin.
//! - Methods that read pins ([`Selection::start`], [`Selection::end`],
//!   [`Selection::eql`], [`Selection::order`], ...) take a `&PageList` so that
//!   tracked bounds can be resolved. Upstream dereferences the live `*Pin`
//!   value directly.
//! - [`Selection::contained_row_cached`] takes a `&PageList` even though
//!   upstream ignores its `Screen`: a plain [`Pin`] carries no page width, so
//!   the node's column count must come from the list.
//! - [`Selection::track`] is infallible because [`PageList::track_pin`] has no
//!   allocator error to propagate. The upstream `errdefer` cleanup is gone.
//! - [`Order`] and [`Adjustment`] are plain Rust enums. C ABI types (`C`,
//!   `cval`) are out of scope.
//! - [`Selection`] does not implement `PartialEq` because equality needs a
//!   [`PageList`] to resolve tracked pins; use [`Selection::eql`] instead.
//!   [`Bounds`]'s derived equality compares tracked [`PinId`] identities.
//! - Upstream's `Screen`-based tests are deferred until `Screen` is ported.
//!
//! # Implementation note
//!
//! The ordering operations use [`PageList::point_from_pin`], which traverses
//! pages and can be slow on large scrollback. This mirrors upstream, which
//! notes the same concern.

use super::page::Cell;
use super::pagelist::{CellSubset, Direction, PageList, Pin, PinId};
use super::point::{Coordinate, Point, Tag};
use super::size::CellCountInt;

/// The bounds of the selection.
///
/// A selection bounds can be either tracked or untracked. Untracked bounds are
/// unsafe beyond the point the terminal screen may be modified, since they may
/// point to invalid memory. Tracked bounds are always valid and will be updated
/// as the screen changes, but are more expensive to exist.
///
/// In all cases, start and end can be in any order. There is no guarantee that
/// start is before end or vice versa. If a user selects backwards, start will
/// be after end, and vice versa. Use the [`Selection`] functions to not have to
/// worry about this.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Bounds {
    /// Pins that are not updated as the page list changes.
    Untracked {
        /// The starting pin of the selection. This is NOT ordered.
        start: Pin,
        /// The ending pin of the selection. This is NOT ordered.
        end: Pin,
    },

    /// Tracked pin identities that are kept valid by the page list.
    Tracked {
        /// The tracked starting pin of the selection. This is NOT ordered.
        start: PinId,
        /// The tracked ending pin of the selection. This is NOT ordered.
        end: PinId,
    },
}

/// A single selection within the terminal.
#[derive(Debug, Clone, Copy)]
pub struct Selection {
    /// The bounds of the selection.
    pub bounds: Bounds,

    /// Whether or not this selection refers to a rectangle, rather than whole
    /// lines of a buffer. In this mode, start and end refer to the top left and
    /// bottom right of the rectangle, or vice versa if the selection is
    /// backwards.
    pub rectangle: bool,
}

impl Selection {
    /// Initialize a new selection with the given start and end pins on the
    /// screen.
    pub fn init(start: Pin, end: Pin, rectangle: bool) -> Selection {
        Selection {
            bounds: Bounds::Untracked { start, end },
            rectangle,
        }
    }

    /// Release any tracked pins back to the page list.
    pub fn deinit(self, pages: &mut PageList) {
        if let Bounds::Tracked { start, end } = self.bounds {
            pages.untrack_pin(start);
            pages.untrack_pin(end);
        }
    }

    /// Returns true if this selection is equal to another selection.
    pub fn eql(self, other: Selection, pages: &PageList) -> bool {
        self.start(pages).eql(other.start(pages))
            && self.end(pages).eql(other.end(pages))
            && self.rectangle == other.rectangle
    }

    /// The starting pin of the selection. This is NOT ordered.
    pub fn start(self, pages: &PageList) -> Pin {
        match self.bounds {
            Bounds::Untracked { start, .. } => start,
            Bounds::Tracked { start, .. } => pages.tracked_pin(start),
        }
    }

    /// The ending pin of the selection. This is NOT ordered.
    pub fn end(self, pages: &PageList) -> Pin {
        match self.bounds {
            Bounds::Untracked { end, .. } => end,
            Bounds::Tracked { end, .. } => pages.tracked_pin(end),
        }
    }

    /// Set the starting pin.
    ///
    /// This replaces upstream's `startPtr`, which cannot return a single
    /// mutable reference to either the untracked pin or a tracked pin slot.
    pub fn set_start(&mut self, pages: &mut PageList, pin: Pin) {
        match &mut self.bounds {
            Bounds::Untracked { start, .. } => *start = pin,
            Bounds::Tracked { start, .. } => *pages.pin_mut(*start) = pin,
        }
    }

    /// Set the ending pin.
    ///
    /// This replaces upstream's `endPtr`, which cannot return a single mutable
    /// reference to either the untracked pin or a tracked pin slot.
    pub fn set_end(&mut self, pages: &mut PageList, pin: Pin) {
        match &mut self.bounds {
            Bounds::Untracked { end, .. } => *end = pin,
            Bounds::Tracked { end, .. } => *pages.pin_mut(*end) = pin,
        }
    }

    /// Returns true if this is a tracked selection.
    pub fn tracked(self) -> bool {
        matches!(self.bounds, Bounds::Tracked { .. })
    }

    /// Convert this selection to a tracked selection. It is asserted this is an
    /// untracked selection.
    pub fn track(self, pages: &mut PageList) -> Selection {
        let Bounds::Untracked { start, end } = self.bounds else {
            panic!("cannot track an already tracked selection");
        };

        let start = pages.track_pin(start);
        let end = pages.track_pin(end);

        Selection {
            bounds: Bounds::Tracked { start, end },
            rectangle: self.rectangle,
        }
    }

    /// Returns the top left point of the selection.
    pub fn top_left(self, pages: &PageList) -> Pin {
        match self.order(pages) {
            Order::Forward => self.start(pages),
            Order::Reverse => self.end(pages),
            Order::MirroredForward => {
                let mut p = self.start(pages);
                p.x = self
                    .end(pages)
                    .x
                    .min((pages.node_cols(p.node) - 1) as CellCountInt);
                p
            }
            Order::MirroredReverse => {
                let mut p = self.end(pages);
                p.x = self
                    .start(pages)
                    .x
                    .min((pages.node_cols(p.node) - 1) as CellCountInt);
                p
            }
        }
    }

    /// Returns the bottom right point of the selection.
    pub fn bottom_right(self, pages: &PageList) -> Pin {
        match self.order(pages) {
            Order::Forward => self.end(pages),
            Order::Reverse => self.start(pages),
            Order::MirroredForward => {
                let mut p = self.end(pages);
                p.x = self
                    .start(pages)
                    .x
                    .min((pages.node_cols(p.node) - 1) as CellCountInt);
                p
            }
            Order::MirroredReverse => {
                let mut p = self.start(pages);
                p.x = self
                    .end(pages)
                    .x
                    .min((pages.node_cols(p.node) - 1) as CellCountInt);
                p
            }
        }
    }

    /// The order of the selection:
    ///
    ///  * forward: start(x, y) is before end(x, y) (top-left to bottom-right).
    ///  * reverse: end(x, y) is before start(x, y) (bottom-right to top-left).
    ///  * mirrored_[forward|reverse]: special, rectangle selections only (see
    ///    below).
    ///
    /// For regular selections, the above also holds for top-right to
    /// bottom-left (forward) and bottom-left to top-right (reverse). However,
    /// for rectangle selections, both of these selections are *mirrored* as
    /// orientation operations only flip the x or y axis, not both. Depending on
    /// the y axis direction, this is either mirrored_forward or
    /// mirrored_reverse.
    pub fn order(self, pages: &PageList) -> Order {
        let start_pt = pages
            .point_from_pin(Tag::Screen, self.start(pages))
            .expect("selection start pin is not in the screen")
            .coord();
        let end_pt = pages
            .point_from_pin(Tag::Screen, self.end(pages))
            .expect("selection end pin is not in the screen")
            .coord();

        if self.rectangle {
            // Reverse (also handles single-column)
            if start_pt.y > end_pt.y && start_pt.x >= end_pt.x {
                return Order::Reverse;
            }
            if start_pt.y >= end_pt.y && start_pt.x > end_pt.x {
                return Order::Reverse;
            }

            // Mirror, bottom-left to top-right
            if start_pt.y > end_pt.y && start_pt.x < end_pt.x {
                return Order::MirroredReverse;
            }

            // Mirror, top-right to bottom-left
            if start_pt.y < end_pt.y && start_pt.x > end_pt.x {
                return Order::MirroredForward;
            }

            // Forward
            return Order::Forward;
        }

        if start_pt.y < end_pt.y {
            return Order::Forward;
        }
        if start_pt.y > end_pt.y {
            return Order::Reverse;
        }
        if start_pt.x <= end_pt.x {
            return Order::Forward;
        }
        Order::Reverse
    }

    /// Returns the selection in the given order.
    ///
    /// The returned selection is always a new untracked selection.
    ///
    /// Note that only forward and reverse are useful desired orders for this
    /// function. All other orders act as if forward order was desired.
    pub fn ordered(self, pages: &PageList, desired: Order) -> Selection {
        if self.order(pages) == desired {
            return Selection::init(self.start(pages), self.end(pages), self.rectangle);
        }

        let tl = self.top_left(pages);
        let br = self.bottom_right(pages);
        match desired {
            Order::Forward => Selection::init(tl, br, self.rectangle),
            Order::Reverse => Selection::init(br, tl, self.rectangle),
            Order::MirroredForward | Order::MirroredReverse => {
                Selection::init(tl, br, self.rectangle)
            }
        }
    }

    /// Returns true if the selection contains the given point.
    ///
    /// This recalculates top left and bottom right each call. If you have many
    /// points to check, it is cheaper to do the containment logic yourself and
    /// cache the topleft/bottomright.
    pub fn contains(self, pages: &PageList, pin: Pin) -> bool {
        let tl_pin = self.top_left(pages);
        let br_pin = self.bottom_right(pages);

        // This is definitely not very efficient. Low-hanging fruit to improve
        // this.
        let tl = pages
            .point_from_pin(Tag::Screen, tl_pin)
            .expect("selection top-left pin is not in the screen")
            .coord();
        let br = pages
            .point_from_pin(Tag::Screen, br_pin)
            .expect("selection bottom-right pin is not in the screen")
            .coord();
        let p = pages
            .point_from_pin(Tag::Screen, pin)
            .expect("point pin is not in the screen")
            .coord();

        // If we're in rectangle select, we can short-circuit with an easy check
        // here.
        if self.rectangle {
            return p.y >= tl.y && p.y <= br.y && p.x >= tl.x && p.x <= br.x;
        }

        // If tl/br are same line
        if tl.y == br.y {
            return p.y == tl.y && p.x >= tl.x && p.x <= br.x;
        }

        // If on top line, just has to be left of X
        if p.y == tl.y {
            return p.x >= tl.x;
        }

        // If on bottom line, just has to be right of X
        if p.y == br.y {
            return p.x <= br.x;
        }

        // If between the top/bottom, always good.
        p.y > tl.y && p.y < br.y
    }

    /// Get a selection for a single row in the screen. This will return null if
    /// the row is not included in the selection.
    ///
    /// This is a very expensive operation. It has to traverse the linked list
    /// of pages for the top-left, bottom-right, and the given pin to find the
    /// coordinates. If you are calling this repeatedly, prefer
    /// [`Selection::contained_row_cached`].
    pub fn contained_row(self, pages: &PageList, pin: Pin) -> Option<Selection> {
        let tl_pin = self.top_left(pages);
        let br_pin = self.bottom_right(pages);

        // This is definitely not very efficient. Low-hanging fruit to improve
        // this. Callers should prefer `contained_row_cached` if they can swing
        // it.
        let tl = pages
            .point_from_pin(Tag::Screen, tl_pin)
            .expect("selection top-left pin is not in the screen")
            .coord();
        let br = pages
            .point_from_pin(Tag::Screen, br_pin)
            .expect("selection bottom-right pin is not in the screen")
            .coord();
        let p = pages
            .point_from_pin(Tag::Screen, pin)
            .expect("row pin is not in the screen")
            .coord();

        self.contained_row_cached(pages, tl_pin, br_pin, pin, tl, br, p)
    }

    /// Same as [`Selection::contained_row`] but useful if you are calling it
    /// repeatedly so that the pins can be cached across calls. Advanced.
    // Upstream takes the same seven values. Keeping the flat signature makes
    // call sites direct ports; Rust's implicit `self` pushes the count to eight.
    #[allow(clippy::too_many_arguments)]
    pub fn contained_row_cached(
        self,
        pages: &PageList,
        tl_pin: Pin,
        br_pin: Pin,
        pin: Pin,
        tl: Coordinate,
        br: Coordinate,
        p: Coordinate,
    ) -> Option<Selection> {
        if p.y < tl.y || p.y > br.y {
            return None;
        }

        // Rectangle case: we can return early as the x range will always be the
        // same. We've already validated that the row is in the selection.
        if self.rectangle {
            let max_x = (pages.node_cols(pin.node) - 1) as CellCountInt;
            let mut start = pin;
            start.x = tl.x.min(max_x);
            let mut end = pin;
            end.x = br.x.min(max_x);
            return Some(Selection::init(start, end, true));
        }

        if p.y == tl.y {
            // If the selection is JUST this line, return it as-is.
            if p.y == br.y {
                return Some(Selection::init(tl_pin, br_pin, false));
            }

            // Selection top-left line matches only.
            let mut end = pin;
            end.x = (pages.node_cols(pin.node) - 1) as CellCountInt;
            return Some(Selection::init(tl_pin, end, false));
        }

        // Row is our bottom selection, so we return the selection from the
        // beginning of the line to the br. We know our selection is more than
        // one line (due to conditionals above).
        if p.y == br.y {
            debug_assert!(p.y != tl.y);
            let mut start = pin;
            start.x = 0;
            return Some(Selection::init(start, br_pin, false));
        }

        // Row is somewhere between our selection lines so we return the full
        // line.
        let mut start = pin;
        start.x = 0;
        let mut end = pin;
        end.x = (pages.node_cols(pin.node) - 1) as CellCountInt;
        Some(Selection::init(start, end, false))
    }

    /// Possible adjustments to the selection.
    pub fn adjust(&mut self, pages: &mut PageList, adjustment: Adjustment) {
        // Note that we always adjust "end" because end always represents the
        // last point of the selection by mouse, not necessarily the top/bottom
        // visually. So this results in the correct behavior whether the user
        // drags up or down.
        let end = self.end(pages);
        match adjustment {
            Adjustment::Up => {
                if let Some(new_end) = pages.pin_up(end, 1) {
                    self.set_end(pages, new_end);
                } else {
                    self.adjust(pages, Adjustment::BeginningOfLine);
                }
            }

            Adjustment::Down => {
                // Find the next non-blank row.
                let mut current = end;
                let mut found = false;
                while let Some(next) = pages.pin_down(current, 1) {
                    current = next;
                    if Cell::has_text_any(pages.pin_cells(next, CellSubset::All)) {
                        self.set_end(pages, next);
                        found = true;
                        break;
                    }
                }

                // If we're at the bottom, just go to the end of the line.
                if !found {
                    self.adjust(pages, Adjustment::EndOfLine);
                }
            }

            Adjustment::Left => {
                let mut it = pages.pin_cell_iterator(end, Direction::LeftUp, None);
                let _ = it.next(pages);
                while let Some(next) = it.next(pages) {
                    let rac = pages.pin_row_and_cell(next);
                    // SAFETY: `pin_row_and_cell` returns a cell pointer within
                    // this pin's row.
                    if unsafe { (*rac.cell).has_text() } {
                        self.set_end(pages, next);
                        break;
                    }
                }
            }

            Adjustment::Right => {
                // Step right, wrapping to the next row down at the start of
                // each new line, until we find a non-empty cell.
                let mut it = pages.pin_cell_iterator(end, Direction::RightDown, None);
                let _ = it.next(pages);
                while let Some(next) = it.next(pages) {
                    let rac = pages.pin_row_and_cell(next);
                    // SAFETY: `pin_row_and_cell` returns a cell pointer within
                    // this pin's row.
                    if unsafe { (*rac.cell).has_text() } {
                        self.set_end(pages, next);
                        break;
                    }
                }
            }

            Adjustment::PageUp => {
                if let Some(new_end) = pages.pin_up(end, usize::from(pages.rows)) {
                    self.set_end(pages, new_end);
                } else {
                    self.adjust(pages, Adjustment::Home);
                }
            }

            Adjustment::PageDown => {
                if let Some(new_end) = pages.pin_down(end, usize::from(pages.rows)) {
                    self.set_end(pages, new_end);
                } else {
                    self.adjust(pages, Adjustment::End);
                }
            }

            Adjustment::Home => {
                let pin = pages
                    .pin(Point::Screen(Coordinate::default()))
                    .expect("home pin is not in the screen");
                self.set_end(pages, pin);
            }

            Adjustment::End => {
                let mut it = pages.row_iterator(
                    Direction::LeftUp,
                    Point::Screen(Coordinate::default()),
                    None,
                );
                while let Some(next) = it.next(pages) {
                    if Cell::has_text_any(pages.pin_cells(next, CellSubset::All)) {
                        let mut end = next;
                        end.x = (pages.node_cols(next.node) - 1) as CellCountInt;
                        self.set_end(pages, end);
                        break;
                    }
                }
            }

            Adjustment::BeginningOfLine => {
                self.set_end(pages, Pin { x: 0, ..end });
            }

            Adjustment::EndOfLine => {
                self.set_end(
                    pages,
                    Pin {
                        x: (pages.node_cols(end.node) - 1) as CellCountInt,
                        ..end
                    },
                );
            }
        }
    }
}

/// The order of a selection.
///
/// See [`Selection::order`] for the meaning of each variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Order {
    /// Top-left to bottom-right.
    Forward,
    /// Bottom-right to top-left.
    Reverse,
    /// Rectangle selection from top-right to bottom-left.
    MirroredForward,
    /// Rectangle selection from bottom-left to top-right.
    MirroredReverse,
}

/// Possible adjustments to the selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Adjustment {
    /// Move the end left by one cell, skipping blanks.
    Left,
    /// Move the end right by one cell, skipping blanks.
    Right,
    /// Move the end up by one row.
    Up,
    /// Move the end down to the next non-blank row.
    Down,
    /// Move the end to the home position.
    Home,
    /// Move the end to the final cell with text.
    End,
    /// Move the end up by one page.
    PageUp,
    /// Move the end down by one page.
    PageDown,
    /// Move the end to the beginning of its line.
    BeginningOfLine,
    /// Move the end to the end of its line.
    EndOfLine,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::screen::{Options, Screen};
    use crate::terminal::size::CellCountInt;

    fn screen(cols: CellCountInt, rows: CellCountInt, scrollback: usize) -> Screen {
        Screen::init(Options {
            cols,
            rows,
            max_scrollback_bytes: Some(scrollback),
            max_scrollback_lines: None,
        })
        .unwrap()
    }

    fn pin(s: &Screen, x: CellCountInt, y: u32) -> Pin {
        s.pages
            .pin(Point::Screen(Coordinate::new(x, y)))
            .expect("point is in bounds")
    }

    fn point(s: &Screen, p: Pin) -> (CellCountInt, u32) {
        match s.pages.point_from_pin(Tag::Screen, p).unwrap() {
            Point::Screen(c) => (c.x, c.y),
            _ => panic!("expected a screen point"),
        }
    }

    fn selection(s: &Screen, start: (u16, u32), end: (u16, u32), rect: bool) -> Selection {
        Selection::init(pin(s, start.0, start.1), pin(s, end.0, end.1), rect)
    }

    fn assert_bounds(s: &Screen, sel: &Selection, start: (u16, u32), end: (u16, u32)) {
        assert_eq!(start, point(s, sel.start(&s.pages)));
        assert_eq!(end, point(s, sel.end(&s.pages)));
    }

    #[test]
    fn adjust_right() {
        let mut s = screen(10, 10, 0);
        s.test_write_string("A1234\nB5678\nC1234\nD5678").unwrap();

        let mut sel = selection(&s, (5, 1), (3, 3), false);
        sel.adjust(&mut s.pages, Adjustment::Right);
        assert_bounds(&s, &sel, (5, 1), (4, 3));
        sel.deinit(&mut s.pages);

        let mut sel = selection(&s, (4, 1), (4, 2), false);
        sel.adjust(&mut s.pages, Adjustment::Right);
        assert_bounds(&s, &sel, (4, 1), (0, 3));
        sel.deinit(&mut s.pages);

        let mut sel = selection(&s, (5, 1), (4, 3), false);
        sel.adjust(&mut s.pages, Adjustment::Right);
        assert_bounds(&s, &sel, (5, 1), (4, 3));
        sel.deinit(&mut s.pages);
    }

    #[test]
    fn adjust_left() {
        let mut s = screen(10, 10, 0);
        s.test_write_string("A1234\nB5678\nC1234\nD5678").unwrap();

        let mut sel = selection(&s, (5, 1), (3, 3), false);
        sel.adjust(&mut s.pages, Adjustment::Left);
        assert_bounds(&s, &sel, (5, 1), (2, 3));
        sel.deinit(&mut s.pages);

        let mut sel = selection(&s, (5, 1), (0, 3), false);
        sel.adjust(&mut s.pages, Adjustment::Left);
        assert_bounds(&s, &sel, (5, 1), (4, 2));
        sel.deinit(&mut s.pages);
    }

    #[test]
    fn adjust_left_skips_blanks() {
        let mut s = screen(10, 10, 0);
        s.test_write_string("A1234\nB5678\nC12\nD56").unwrap();

        let mut sel = selection(&s, (5, 1), (5, 3), false);
        sel.adjust(&mut s.pages, Adjustment::Left);
        assert_bounds(&s, &sel, (5, 1), (2, 3));
        sel.deinit(&mut s.pages);

        let mut sel = selection(&s, (5, 1), (0, 3), false);
        sel.adjust(&mut s.pages, Adjustment::Left);
        assert_bounds(&s, &sel, (5, 1), (2, 2));
        sel.deinit(&mut s.pages);
    }

    #[test]
    fn adjust_up() {
        let mut s = screen(10, 10, 0);
        s.test_write_string("A\nB\nC\nD\nE").unwrap();

        let mut sel = selection(&s, (5, 1), (3, 3), false);
        sel.adjust(&mut s.pages, Adjustment::Up);
        assert_bounds(&s, &sel, (5, 1), (3, 2));
        sel.deinit(&mut s.pages);

        let mut sel = selection(&s, (5, 1), (3, 0), false);
        sel.adjust(&mut s.pages, Adjustment::Up);
        assert_bounds(&s, &sel, (5, 1), (0, 0));
        sel.deinit(&mut s.pages);
    }

    #[test]
    fn adjust_down() {
        let mut s = screen(10, 10, 0);
        s.test_write_string("A\nB\nC\nD\nE").unwrap();

        let mut sel = selection(&s, (5, 1), (3, 3), false);
        sel.adjust(&mut s.pages, Adjustment::Down);
        assert_bounds(&s, &sel, (5, 1), (3, 4));
        sel.deinit(&mut s.pages);

        let mut sel = selection(&s, (4, 1), (3, 4), false);
        sel.adjust(&mut s.pages, Adjustment::Down);
        assert_bounds(&s, &sel, (4, 1), (9, 4));
        sel.deinit(&mut s.pages);
    }

    #[test]
    fn adjust_down_with_not_full_screen() {
        let mut s = screen(10, 10, 0);
        s.test_write_string("A\nB\nC").unwrap();

        let mut sel = selection(&s, (4, 1), (3, 2), false);
        sel.adjust(&mut s.pages, Adjustment::Down);
        assert_bounds(&s, &sel, (4, 1), (9, 2));
        sel.deinit(&mut s.pages);
    }

    #[test]
    fn adjust_home() {
        let mut s = screen(10, 10, 0);
        s.test_write_string("A\nB\nC").unwrap();

        let mut sel = selection(&s, (4, 1), (1, 2), false);
        sel.adjust(&mut s.pages, Adjustment::Home);
        assert_bounds(&s, &sel, (4, 1), (0, 0));
        sel.deinit(&mut s.pages);
    }

    #[test]
    fn adjust_end_with_not_full_screen() {
        let mut s = screen(10, 10, 0);
        s.test_write_string("A\nB\nC").unwrap();

        let mut sel = selection(&s, (4, 0), (1, 1), false);
        sel.adjust(&mut s.pages, Adjustment::End);
        assert_bounds(&s, &sel, (4, 0), (9, 2));
        sel.deinit(&mut s.pages);
    }

    #[test]
    fn adjust_beginning_of_line() {
        let mut s = screen(8, 10, 0);
        s.test_write_string("A12 B34\nC12 D34").unwrap();

        let mut sel = selection(&s, (5, 1), (5, 1), false);
        sel.adjust(&mut s.pages, Adjustment::BeginningOfLine);
        assert_bounds(&s, &sel, (5, 1), (0, 1));
        sel.deinit(&mut s.pages);

        let mut sel = selection(&s, (5, 1), (0, 1), false);
        sel.adjust(&mut s.pages, Adjustment::BeginningOfLine);
        assert_bounds(&s, &sel, (5, 1), (0, 1));
        sel.deinit(&mut s.pages);

        let mut sel = selection(&s, (0, 1), (5, 1), false);
        sel.adjust(&mut s.pages, Adjustment::BeginningOfLine);
        assert_bounds(&s, &sel, (0, 1), (0, 1));
        sel.deinit(&mut s.pages);
    }

    #[test]
    fn adjust_end_of_line() {
        let mut s = screen(8, 10, 0);
        s.test_write_string("A12 B34\nC12 D34").unwrap();

        let mut sel = selection(&s, (1, 0), (1, 0), false);
        sel.adjust(&mut s.pages, Adjustment::EndOfLine);
        assert_bounds(&s, &sel, (1, 0), (7, 0));
        sel.deinit(&mut s.pages);

        let mut sel = selection(&s, (1, 0), (7, 0), false);
        sel.adjust(&mut s.pages, Adjustment::EndOfLine);
        assert_bounds(&s, &sel, (1, 0), (7, 0));
        sel.deinit(&mut s.pages);

        let mut sel = selection(&s, (7, 0), (1, 0), false);
        sel.adjust(&mut s.pages, Adjustment::EndOfLine);
        assert_bounds(&s, &sel, (7, 0), (7, 0));
        sel.deinit(&mut s.pages);
    }

    #[test]
    fn order_standard() {
        let s = screen(100, 100, 1);
        let cases = [
            ((2, 1), (2, 2), false, Order::Forward),
            ((2, 2), (2, 1), false, Order::Reverse),
            ((2, 1), (3, 1), false, Order::Forward),
            ((2, 1), (2, 1), false, Order::Forward),
            ((2, 1), (1, 1), false, Order::Reverse),
        ];
        for (start, end, rect, expected) in cases {
            let sel = selection(&s, start, end, rect);
            assert_eq!(expected, sel.order(&s.pages));
        }
    }

    #[test]
    fn rectangle_corners_clamp_across_mixed_width_pages() {
        let mut s = screen(4, 2, 0);
        let first = s.pages.first().unwrap();
        s.pages.split(Pin::at(first, 0, 1)).unwrap();
        let second = s.pages.node(first).next().unwrap();
        s.pages.page(second).size.cols = 2;

        let sel = Selection::init(Pin::at(first, 3, 0), Pin::at(second, 1, 0), true);
        assert_eq!(Order::MirroredForward, sel.order(&s.pages));
        let bottom_right = sel.bottom_right(&s.pages);
        assert!(Pin::at(second, 1, 0).eql(bottom_right));
    }

    #[test]
    fn order_rectangle() {
        let s = screen(100, 100, 1);
        let cases = [
            ((1, 1), (2, 2), Order::Forward),
            ((2, 2), (1, 1), Order::Reverse),
            ((3, 1), (1, 3), Order::MirroredForward),
            ((1, 3), (3, 1), Order::MirroredReverse),
            ((1, 1), (3, 1), Order::Forward),
            ((3, 1), (1, 1), Order::Reverse),
            ((2, 1), (2, 3), Order::Forward),
            ((2, 3), (2, 1), Order::Reverse),
            ((1, 1), (1, 1), Order::Forward),
        ];
        for (start, end, expected) in cases {
            let sel = selection(&s, start, end, true);
            assert_eq!(expected, sel.order(&s.pages));
        }
    }

    #[test]
    fn top_left_test() {
        let s = screen(10, 10, 0);
        let cases = [
            ((1, 1), (3, 1), true, (1, 1)),
            ((3, 1), (1, 1), true, (1, 1)),
            ((3, 1), (1, 3), true, (1, 1)),
            ((1, 3), (3, 1), true, (1, 1)),
        ];
        for (start, end, rect, expected) in cases {
            let sel = selection(&s, start, end, rect);
            assert_eq!(expected, point(&s, sel.top_left(&s.pages)));
        }
    }

    #[test]
    fn bottom_right_test() {
        let s = screen(10, 10, 0);
        let cases = [
            ((1, 1), (3, 1), false, (3, 1)),
            ((3, 1), (1, 1), false, (3, 1)),
            ((3, 1), (1, 3), true, (3, 3)),
            ((1, 3), (3, 1), true, (3, 3)),
        ];
        for (start, end, rect, expected) in cases {
            let sel = selection(&s, start, end, rect);
            assert_eq!(expected, point(&s, sel.bottom_right(&s.pages)));
        }
    }

    #[test]
    fn ordered_test() {
        let s = screen(10, 10, 0);

        let sel = selection(&s, (1, 1), (3, 1), false);
        let rev = selection(&s, (3, 1), (1, 1), false);
        assert!(sel.ordered(&s.pages, Order::Forward).eql(sel, &s.pages));
        assert!(sel.ordered(&s.pages, Order::Reverse).eql(rev, &s.pages));
        assert!(
            sel.ordered(&s.pages, Order::MirroredForward)
                .eql(sel, &s.pages)
        );

        let sel = selection(&s, (3, 1), (1, 1), false);
        let fwd = selection(&s, (1, 1), (3, 1), false);
        assert!(sel.ordered(&s.pages, Order::Forward).eql(fwd, &s.pages));
        assert!(sel.ordered(&s.pages, Order::Reverse).eql(sel, &s.pages));
        assert!(
            sel.ordered(&s.pages, Order::MirroredForward)
                .eql(fwd, &s.pages)
        );

        let sel = selection(&s, (3, 1), (1, 3), true);
        let fwd = selection(&s, (1, 1), (3, 3), true);
        let rev = selection(&s, (3, 3), (1, 1), true);
        assert!(sel.ordered(&s.pages, Order::Forward).eql(fwd, &s.pages));
        assert!(sel.ordered(&s.pages, Order::Reverse).eql(rev, &s.pages));
        assert!(
            sel.ordered(&s.pages, Order::MirroredReverse)
                .eql(fwd, &s.pages)
        );

        let sel = selection(&s, (1, 3), (3, 1), true);
        assert!(sel.ordered(&s.pages, Order::Forward).eql(fwd, &s.pages));
        assert!(sel.ordered(&s.pages, Order::Reverse).eql(rev, &s.pages));
        assert!(
            sel.ordered(&s.pages, Order::MirroredForward)
                .eql(fwd, &s.pages)
        );
    }

    #[test]
    fn contains_test() {
        let s = screen(10, 10, 0);

        for (start, end) in [((5, 1), (3, 2)), ((3, 2), (5, 1))] {
            let sel = selection(&s, start, end, false);
            assert!(sel.contains(&s.pages, pin(&s, 6, 1)));
            assert!(sel.contains(&s.pages, pin(&s, 1, 2)));
            assert!(!sel.contains(&s.pages, pin(&s, 1, 1)));
            assert!(!sel.contains(&s.pages, pin(&s, 5, 2)));
        }

        let sel = selection(&s, (5, 1), (8, 1), false);
        assert!(sel.contains(&s.pages, pin(&s, 6, 1)));
        assert!(!sel.contains(&s.pages, pin(&s, 2, 1)));
        assert!(!sel.contains(&s.pages, pin(&s, 9, 1)));
    }

    #[test]
    fn contains_rectangle() {
        let s = screen(15, 15, 0);

        for (start, end) in [((3, 3), (7, 9)), ((7, 9), (3, 3))] {
            let sel = selection(&s, start, end, true);
            for (x, y, expected) in [
                (5, 6, true),
                (3, 6, true),
                (7, 6, true),
                (5, 3, true),
                (5, 9, true),
                (5, 2, false),
                (5, 10, false),
                (2, 6, false),
                (8, 6, false),
                (8, 3, false),
                (2, 9, false),
            ] {
                assert_eq!(
                    expected,
                    sel.contains(&s.pages, pin(&s, x, y)),
                    "x={x} y={y}"
                );
            }
        }

        let sel = selection(&s, (5, 1), (10, 1), true);
        assert!(sel.contains(&s.pages, pin(&s, 6, 1)));
        assert!(!sel.contains(&s.pages, pin(&s, 2, 1)));
        assert!(!sel.contains(&s.pages, pin(&s, 12, 1)));
    }

    #[test]
    fn contained_row_test() {
        let s = screen(10, 5, 0);

        let sel = selection(&s, (5, 1), (3, 3), false);
        assert!(sel.contained_row(&s.pages, pin(&s, 1, 4)).is_none());

        let expected = Selection::init(sel.start(&s.pages), pin(&s, s.pages.cols - 1, 1), false);
        assert!(
            sel.contained_row(&s.pages, pin(&s, 1, 1))
                .unwrap()
                .eql(expected, &s.pages)
        );

        let expected = Selection::init(pin(&s, 0, 3), sel.end(&s.pages), false);
        assert!(
            sel.contained_row(&s.pages, pin(&s, 2, 3))
                .unwrap()
                .eql(expected, &s.pages)
        );

        let expected = Selection::init(pin(&s, 0, 2), pin(&s, s.pages.cols - 1, 2), false);
        assert!(
            sel.contained_row(&s.pages, pin(&s, 2, 2))
                .unwrap()
                .eql(expected, &s.pages)
        );

        let sel = selection(&s, (3, 1), (6, 3), true);
        assert!(sel.contained_row(&s.pages, pin(&s, 1, 4)).is_none());
        for (row, expected_start, expected_end) in [
            (1, (3, 1), (6, 1)),
            (3, (3, 3), (6, 3)),
            (2, (3, 2), (6, 2)),
        ] {
            let expected = selection(&s, expected_start, expected_end, true);
            assert!(
                sel.contained_row(&s.pages, pin(&s, 2, row))
                    .unwrap()
                    .eql(expected, &s.pages)
            );
        }

        let sel = selection(&s, (2, 1), (6, 1), false);
        assert!(sel.contained_row(&s.pages, pin(&s, 1, 0)).is_none());
        assert!(sel.contained_row(&s.pages, pin(&s, 1, 2)).is_none());
        assert!(
            sel.contained_row(&s.pages, pin(&s, 1, 1))
                .unwrap()
                .eql(sel, &s.pages)
        );
    }

    #[test]
    fn contained_row_clamps_mixed_width_pages() {
        let mut s = screen(4, 3, 0);

        let first = s.pages.first().unwrap();
        s.pages.split(Pin::at(first, 0, 2)).unwrap();
        s.pages.split(Pin::at(first, 0, 1)).unwrap();
        let middle = s.pages.node(first).next().unwrap();
        let last = s.pages.node(middle).next().unwrap();
        s.pages.page(middle).size.cols = 2;

        let linear = Selection::init(Pin::at(first, 1, 0), Pin::at(last, 1, 0), false);
        let linear_row = linear
            .contained_row(&s.pages, Pin::at(middle, 0, 0))
            .unwrap();
        assert!(Pin::at(middle, 0, 0).eql(linear_row.start(&s.pages)));
        assert!(Pin::at(middle, 1, 0).eql(linear_row.end(&s.pages)));

        let rectangle = Selection::init(Pin::at(first, 1, 0), Pin::at(last, 3, 0), true);
        let rectangle_row = rectangle
            .contained_row(&s.pages, Pin::at(middle, 0, 0))
            .unwrap();
        assert!(Pin::at(middle, 1, 0).eql(rectangle_row.start(&s.pages)));
        assert!(Pin::at(middle, 1, 0).eql(rectangle_row.end(&s.pages)));
    }
}
