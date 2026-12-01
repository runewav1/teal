//! Screen-wide search with cached results and selection tracking.
//!
//! This is a port of `src/terminal/search/screen.zig`.
//!
//! # Divergence from Ghostty
//!
//! - The searcher does not store a `*Screen`. Every operation that inspects
//!   the screen takes `&mut Screen`, which makes the page-list aliasing
//!   explicit and lets compressed pages be preserved without changing storage.
//! - Results own their flattened chunks instead of borrowing window memory.
//! - `tick` still reports `FeedRequired` and `SearchComplete` distinctly, but
//!   allocation failures are only produced by the test-only fault injection
//!   used to mirror Ghostty's allocator-tripwire cleanup tests.
//! - `HistorySearch` caches its frontier [`NodeId`] next to the tracked pin so
//!   `tick` can skip active-area overlaps without touching the screen.
//! - Selection tracking continues to use tracked pins, so results survive page
//!   pruning, compaction, splits, and resize/reflow as upstream.

use crate::terminal::highlight::{Flattened, Tracked};
use crate::terminal::pagelist::{NodeId, PageError, PageList, Pin, PinId};
use crate::terminal::point::Tag;
use crate::terminal::screen::Screen;
use crate::terminal::size::CellCountInt;

use super::active::ActiveSearch;
use super::pagelist::PageListSearch;
use super::sliding_window::{SearchDirection, SlidingWindow};

/// An error from incrementally advancing a screen search.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TickError {
    /// The page list could not be inspected or an allocation failed.
    Page(PageError),
    /// More data must be fed before progress is possible.
    FeedRequired,
    /// The search is caught up with the terminal as of the last feed.
    SearchComplete,
}

impl From<PageError> for TickError {
    fn from(value: PageError) -> Self {
        Self::Page(value)
    }
}

/// The currently selected match.
#[derive(Debug, Clone, Copy)]
pub struct SelectedMatch {
    /// Index from the end of the match list (0 = most recent match).
    pub idx: usize,
    /// Tracked highlight, used to detect movement and pruning.
    pub highlight: Tracked,
}

impl SelectedMatch {
    fn deinit(self, pages: &mut PageList) {
        self.highlight.deinit(pages);
    }
}

struct HistorySearch {
    searcher: PageListSearch,
    /// Tracked pin naming the oldest node the searcher reached.
    start_pin: PinId,
    /// Cached node for the pin, so `tick` needs no screen access.
    start_node: NodeId,
}

impl HistorySearch {
    fn deinit(self, pages: &mut PageList) {
        self.searcher.deinit(pages);
        pages.untrack_pin(self.start_pin);
    }

    fn deinit_list_invalid(self) {
        self.searcher.deinit_list_invalid();
    }
}

/// The search state machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// Searching the active area.
    Active,
    /// Searching history.
    History,
    /// History is waiting for more data.
    HistoryFeed,
    /// Caught up with the terminal as of the last feed.
    Complete,
}

impl State {
    /// True only for [`State::Complete`].
    pub fn is_complete(self) -> bool {
        self == Self::Complete
    }

    /// True when a feed can make progress.
    pub const fn needs_feed(self) -> bool {
        matches!(self, Self::HistoryFeed | Self::Complete)
    }
}

/// Which result to select.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Select {
    /// Next selection, newest to oldest, wrapping.
    Next,
    /// Previous selection, oldest to newest, wrapping.
    Prev,
}

/// Searches a screen and caches everything found so far.
///
/// Inactive screens can keep searching in the background, and callers can
/// re-read cached results without re-scanning the whole screen after a screen
/// switch. Resize/reflow resets the search because reflow may replace every
/// page node.
pub struct ScreenSearch {
    /// Active-area search state.
    active: ActiveSearch,

    /// History search state, absent when there is no history.
    history: Option<HistorySearch>,

    /// Current state of the search.
    state: State,

    /// Currently selected match, if any.
    selected: Option<SelectedMatch>,

    /// Results found in history, newest to oldest.
    history_results: Vec<Flattened>,

    /// Results found in the active area, in forward search order.
    active_results: Vec<Flattened>,

    /// Screen dimensions captured when this search was created.
    rows: CellCountInt,
    cols: CellCountInt,

    /// Test-only injection mirroring Ghostty's tripwire allocation failures.
    #[cfg(test)]
    fail_history_append: Option<usize>,
    #[cfg(test)]
    fail_history_append_existing: bool,
}

impl ScreenSearch {
    /// Create a search for one screen.
    pub fn init(screen: &mut Screen, needle: &[u8]) -> Result<Self, PageError> {
        let mut result = Self {
            rows: screen.pages.rows,
            cols: screen.pages.cols,
            active: ActiveSearch::init(needle),
            history: None,
            state: State::Active,
            selected: None,
            history_results: Vec::new(),
            active_results: Vec::new(),
            #[cfg(test)]
            fail_history_append: None,
            #[cfg(test)]
            fail_history_append_existing: false,
        };
        result.reload_active(screen)?;
        Ok(result)
    }

    /// Release all state, including tracked pins in a live screen.
    pub fn deinit(mut self, screen: &mut Screen) {
        self.release(Some(screen));
    }

    /// Release owned search state after the screen has been destroyed.
    ///
    /// Tracked pins belonged to the screen's page-list pool, so they are not
    /// touched.
    pub fn deinit_screen_invalid(mut self) {
        self.release(None);
    }

    fn release(&mut self, screen: Option<&mut Screen>) {
        match screen {
            Some(screen) => {
                if let Some(history) = self.history.take() {
                    history.deinit(&mut screen.pages);
                }
                if let Some(selected) = self.selected.take() {
                    selected.deinit(&mut screen.pages);
                }
            }
            None => {
                if let Some(history) = self.history.take() {
                    history.deinit_list_invalid();
                }
                self.selected = None;
            }
        }

        self.active_results.clear();
        self.history_results.clear();
    }

    /// The needle this search uses.
    pub fn needle(&self) -> &[u8] {
        self.active.needle()
    }

    /// The current search state.
    pub const fn state(&self) -> State {
        self.state
    }

    /// Total number of matches found so far.
    pub const fn matches_len(&self) -> usize {
        self.active_results.len() + self.history_results.len()
    }

    /// Return all matches, most recent to oldest.
    ///
    /// The returned values own their chunks.
    pub fn matches(&self) -> Vec<Flattened> {
        let mut result = Vec::with_capacity(self.matches_len());
        result.extend(self.active_results.iter().rev().cloned());
        result.extend(self.history_results.iter().cloned());
        result
    }

    /// Search the entire screen, blocking until complete.
    pub fn search_all(&mut self, screen: &mut Screen) -> Result<(), TickError> {
        loop {
            match self.tick() {
                Ok(()) => {}
                Err(TickError::FeedRequired) => self.feed(screen)?,
                Err(TickError::SearchComplete) => return Ok(()),
                Err(error) => return Err(error),
            }
        }
    }

    /// Make progress without touching screen state.
    pub fn tick(&mut self) -> Result<(), TickError> {
        match self.state {
            State::Active => self.tick_active().map_err(TickError::Page),
            State::History => self.tick_history().map_err(TickError::Page),
            State::HistoryFeed => Err(TickError::FeedRequired),
            State::Complete => Err(TickError::SearchComplete),
        }
    }

    /// Feed more screen data to the searcher.
    ///
    /// On a complete search this also prunes stale history results and picks
    /// up pages prepended since the last feed (incremental snapshot restore).
    pub fn feed(&mut self, screen: &mut Screen) -> Result<(), PageError> {
        let _ = self.reset_if_dimensions_changed(screen)?;

        if self.history.is_none() {
            self.state = State::Complete;
            return Ok(());
        }

        let fed = self
            .history
            .as_mut()
            .expect("history search exists")
            .searcher
            .feed(&mut screen.pages)?;

        if !fed {
            self.state = State::Complete;
            self.prune_history(screen);
            return Ok(());
        }

        match self.state {
            State::Active | State::History => {}
            State::HistoryFeed | State::Complete => self.state = State::History,
        }
        Ok(())
    }

    fn reset_if_dimensions_changed(&mut self, screen: &mut Screen) -> Result<bool, PageError> {
        if screen.pages.rows == self.rows && screen.pages.cols == self.cols {
            return Ok(false);
        }

        let needle = self.needle().to_vec();
        let new = Self::init(screen, &needle)?;
        self.release(Some(screen));
        *self = new;
        Ok(true)
    }

    /// Reload the active area after it changed.
    ///
    /// This also re-runs the active-area search, since it is cheap and avoids
    /// state-machine complexity.
    pub fn reload_active(&mut self, screen: &mut Screen) -> Result<(), PageError> {
        // Must run before inspecting any cached highlight: column reflow can
        // free every node those highlights reference.
        if self.reset_if_dimensions_changed(screen)? {
            return Ok(());
        }

        self.validate_selected_history(screen);

        let mut select_prev = false;
        if let Some(selected) = self.selected {
            let start = screen.pages.pin_get(selected.highlight.start);
            let end = screen.pages.pin_get(selected.highlight.end);
            if start.garbage || end.garbage {
                selected.deinit(&mut screen.pages);
                self.selected = None;
                select_prev = true;
            }
        }

        let history_node = self.active.update(&mut screen.pages)?;
        match history_node {
            Some(history_node) => {
                if !screen.no_scrollback {
                    self.reload_history(screen, history_node)?;
                }
            }
            None => {
                if let Some(history) = self.history.take() {
                    history.deinit(&mut screen.pages);
                    self.history_results.clear();
                }

                if let Some(selected) = self.selected {
                    let active_len = self.active_results.len();
                    if selected.idx >= active_len {
                        selected.deinit(&mut screen.pages);
                        self.selected = None;
                        let _ = self.select(screen, Select::Prev);
                    }
                }
            }
        }

        let old_active_len = self.active_results.len();
        let old_selection_idx = self.selected.map(|selected| selected.idx);

        // Re-search the active area.
        self.active_results.clear();
        match self.state {
            State::Active => self.tick_active()?,
            _ => {
                let old_state = self.state;
                self.tick_active()?;
                self.state = old_state;
            }
        }

        // With no scrollback, active-area pages are the only valid results.
        // With scrollback we keep page-level results because active search
        // overlaps by whole pages.
        if screen.no_scrollback && !self.active_results.is_empty() {
            let top_left = screen.pages.get_top_left(Tag::Active);
            let mut keep = None;
            for (i, highlight) in self.active_results.iter().enumerate() {
                if screen.pages.pin_before(top_left, highlight.end_pin()) {
                    keep = Some(i);
                    break;
                }
            }

            match keep {
                Some(i) => {
                    self.active_results.drain(..i);
                }
                None => self.active_results.clear(),
            }
        }

        // Fix up a selection that lived in the active area.
        if let (Some(old_idx), Some(mut selected)) = (old_selection_idx, self.selected) {
            if old_idx >= old_active_len {
                selected.idx -= old_active_len;
                selected.idx += self.active_results.len();
                self.selected = Some(selected);
            } else {
                let mut found = false;
                for (i, highlight) in self.active_results.iter().enumerate() {
                    let untracked = highlight.untracked();
                    let start = screen.pages.pin_get(selected.highlight.start);
                    let end = screen.pages.pin_get(selected.highlight.end);
                    if Pin::eql(start, untracked.start) && Pin::eql(end, untracked.end) {
                        selected.idx = self.active_results.len() - 1 - i;
                        self.selected = Some(selected);
                        found = true;
                        break;
                    }
                }

                if !found {
                    selected.deinit(&mut screen.pages);
                    self.selected = None;
                    let _ = self.select(screen, Select::Next);
                }
            }
        }

        if select_prev {
            let _ = self.select(screen, Select::Prev);
        }

        Ok(())
    }

    fn reload_history(
        &mut self,
        screen: &mut Screen,
        history_node: NodeId,
    ) -> Result<(), PageError> {
        let needle = self.needle().to_vec();

        if let Some(history) = self.history.as_ref()
            && screen.pages.pin_get(history.start_pin).garbage
        {
            let history = self.history.take().expect("history search exists");
            history.deinit(&mut screen.pages);
            self.history_results.clear();
        }

        let Some(history) = self.history.as_ref() else {
            let searcher = PageListSearch::init(&needle, &mut screen.pages, history_node)?;
            let start_pin = screen.pages.track_pin(Pin::new(history_node));
            self.history = Some(HistorySearch {
                searcher,
                start_pin,
                start_node: history_node,
            });
            return Ok(());
        };

        if history.start_node == history_node {
            return Ok(());
        }

        // Search forward from the old frontier to the new history boundary.
        let start_pin = history.start_pin;
        let mut window = SlidingWindow::init(SearchDirection::Forward, &needle);
        loop {
            let node = screen.pages.pin_get(start_pin).node;
            window.append(&mut screen.pages, node)?;
            if node == history_node {
                break;
            }
            let Some(next) = screen.pages.next_node(node) else {
                break;
            };
            screen.pages.pin_mut(start_pin).node = next;
            if let Some(history) = self.history.as_mut() {
                history.start_node = next;
            }
        }
        debug_assert_eq!(screen.pages.pin_get(start_pin).node, history_node);

        let mut results: Vec<Flattened> = Vec::with_capacity(self.history_results.len());
        while let Some(highlight) = window.next() {
            if highlight.chunks.first().map(|chunk| chunk.node) == Some(history_node) {
                continue;
            }

            #[cfg(test)]
            if let Some(remaining) = self.fail_history_append {
                if remaining == 0 {
                    return Err(PageError::OutOfMemory);
                }
                self.fail_history_append = Some(remaining - 1);
            }

            results.push(highlight);
        }

        if results.is_empty() {
            return Ok(());
        }

        let added_len = results.len();
        results.reverse();

        #[cfg(test)]
        if self.fail_history_append_existing {
            return Err(PageError::OutOfMemory);
        }

        results.extend(self.history_results.iter().cloned());
        self.history_results = results;

        if let Some(selected) = self.selected.as_mut() {
            let active_len = self.active_results.len();
            if selected.idx >= active_len {
                selected.idx += added_len;
            }
        }

        Ok(())
    }

    fn history_result_is_valid(&self, screen: &Screen, highlight: &Flattened) -> bool {
        highlight
            .chunks
            .iter()
            .all(|chunk| screen.pages.node_is_valid(chunk.node, chunk.serial))
    }

    fn validate_selected_history(&mut self, screen: &mut Screen) {
        let Some(selected) = self.selected else {
            return;
        };
        let active_len = self.active_results.len();
        if selected.idx < active_len {
            return;
        }

        let history_idx = selected.idx - active_len;
        if history_idx < self.history_results.len()
            && self.history_result_is_valid(screen, &self.history_results[history_idx])
        {
            return;
        }

        selected.deinit(&mut screen.pages);
        self.selected = None;
    }

    fn prune_history(&mut self, screen: &mut Screen) {
        let epoch = screen.pages.page_serial_epoch();
        let active_len = self.active_results.len();

        let mut i = 0usize;
        while i < self.history_results.len() {
            let first_serial = self.history_results[i]
                .chunks
                .first()
                .map(|chunk| chunk.serial)
                .unwrap_or(0);

            if first_serial < epoch {
                // A whole-list reset advances the epoch. History results are
                // newest to oldest, so this result and the whole suffix
                // predate the reset.
                if let Some(selected) = self.selected
                    && selected.idx >= active_len + i
                {
                    selected.deinit(&mut screen.pages);
                    self.selected = None;
                }
                self.history_results.truncate(i);
                return;
            }

            if self.history_result_is_valid(screen, &self.history_results[i]) {
                i += 1;
                continue;
            }

            let result_idx = active_len + i;
            if let Some(mut selected) = self.selected {
                if selected.idx == result_idx {
                    selected.deinit(&mut screen.pages);
                    self.selected = None;
                } else if selected.idx > result_idx {
                    selected.idx -= 1;
                    self.selected = Some(selected);
                }
            }
            self.history_results.remove(i);
        }
    }

    fn tick_active(&mut self) -> Result<(), PageError> {
        while let Some(highlight) = self.active.next() {
            self.active_results.push(highlight);
        }
        self.state = State::History;
        Ok(())
    }

    fn tick_history(&mut self) -> Result<(), PageError> {
        let Some(history) = self.history.as_mut() else {
            self.state = State::Complete;
            return Ok(());
        };

        let start_node = history.start_node;
        while let Some(highlight) = history.searcher.next() {
            // Results in the starting node are covered by the active search.
            if highlight.chunks.first().map(|chunk| chunk.node) == Some(start_node) {
                continue;
            }
            self.history_results.push(highlight);
        }

        self.state = State::HistoryFeed;
        Ok(())
    }

    /// The match at `idx` in newest-to-oldest order.
    pub fn match_at(&self, idx: usize) -> Option<&Flattened> {
        let active_len = self.active_results.len();
        if idx < active_len {
            return self.active_results.get(active_len - 1 - idx);
        }

        self.history_results.get(idx - active_len)
    }

    /// The currently selected match.
    pub fn selected_match(&self) -> Option<&Flattened> {
        self.match_at(self.selected?.idx)
    }

    /// Select the next or previous result, wrapping at the ends.
    pub fn select(&mut self, screen: &mut Screen, to: Select) -> Result<bool, TickError> {
        // A resize can replace every node, including those in flattened
        // history results. Reset before reloadActive or tracking any result.
        let _ = self.reset_if_dimensions_changed(screen)?;

        self.reload_active(screen)?;
        self.prune_history(screen);

        match to {
            Select::Next => self.select_next(screen),
            Select::Prev => self.select_prev(screen),
        }
    }

    fn select_next(&mut self, screen: &mut Screen) -> Result<bool, TickError> {
        let Some(previous) = self.selected else {
            let highlight = if let Some(highlight) = self.active_results.last() {
                highlight.clone()
            } else if let Some(highlight) = self.history_results.first() {
                highlight.clone()
            } else {
                return Ok(false);
            };

            let tracked = highlight.untracked().track(&mut screen.pages);
            self.selected = Some(SelectedMatch {
                idx: 0,
                highlight: tracked,
            });
            return Ok(true);
        };

        let active_len = self.active_results.len();
        let total = active_len + self.history_results.len();
        let next_idx = if previous.idx + 1 >= total {
            0
        } else {
            previous.idx + 1
        };

        let highlight = if next_idx < active_len {
            self.active_results[active_len - 1 - next_idx].clone()
        } else {
            self.history_results[next_idx - active_len].clone()
        };

        let tracked = highlight.untracked().track(&mut screen.pages);
        previous.deinit(&mut screen.pages);
        self.selected = Some(SelectedMatch {
            idx: next_idx,
            highlight: tracked,
        });
        Ok(true)
    }

    fn select_prev(&mut self, screen: &mut Screen) -> Result<bool, TickError> {
        let Some(previous) = self.selected else {
            let total = self.active_results.len() + self.history_results.len();
            let highlight = if let Some(highlight) = self.history_results.last() {
                highlight.clone()
            } else if let Some(highlight) = self.active_results.first() {
                highlight.clone()
            } else {
                return Ok(false);
            };

            let tracked = highlight.untracked().track(&mut screen.pages);
            self.selected = Some(SelectedMatch {
                idx: total - 1,
                highlight: tracked,
            });
            return Ok(true);
        };

        let active_len = self.active_results.len();
        let total = active_len + self.history_results.len();
        let next_idx = if previous.idx != 0 {
            previous.idx - 1
        } else {
            total - 1
        };

        let highlight = if next_idx < active_len {
            self.active_results[active_len - 1 - next_idx].clone()
        } else {
            self.history_results[next_idx - active_len].clone()
        };

        let tracked = highlight.untracked().track(&mut screen.pages);
        previous.deinit(&mut screen.pages);
        self.selected = Some(SelectedMatch {
            idx: next_idx,
            highlight: tracked,
        });
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::csi;
    use crate::terminal::page::Capacity;
    use crate::terminal::page::Cell;
    use crate::terminal::pagelist::{AllocationLocation, FinalizeOptions, Resize};
    use crate::terminal::point::{Coordinate, Point, Tag};
    use crate::terminal::screen_set::Key;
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

    fn active(x: CellCountInt, y: u32) -> Point {
        Point::Active(Coordinate { x, y })
    }

    fn screen(x: CellCountInt, y: u32) -> Point {
        Point::Screen(Coordinate { x, y })
    }

    fn point_of(t: &Terminal, tag: Tag, pin: Pin) -> Point {
        t.screens.active().pages.point_from_pin(tag, pin).unwrap()
    }

    #[test]
    fn simple_search() {
        let mut t = term(10, 2, 10_000);
        write(&mut t, "Fizz\nBuzz\nFizz\nBang");

        let mut search = ScreenSearch::init(t.screens.active_mut(), b"Fizz").unwrap();
        search.search_all(t.screens.active_mut()).unwrap();
        assert_eq!(2, search.active_results.len());

        let matches = search.matches();
        assert_eq!(2, matches.len());

        {
            let sel = matches[0].untracked();
            assert_eq!(screen(0, 2), point_of(&t, Tag::Screen, sel.start));
            assert_eq!(screen(3, 2), point_of(&t, Tag::Screen, sel.end));
        }
        {
            let sel = matches[1].untracked();
            assert_eq!(screen(0, 0), point_of(&t, Tag::Screen, sel.start));
            assert_eq!(screen(3, 0), point_of(&t, Tag::Screen, sel.end));
        }
        search.deinit(t.screens.active_mut());
    }

    #[test]
    fn simple_search_with_history() {
        let mut t = term(10, 2, usize::MAX);
        write(&mut t, "Fizz\n");
        while t.screens.active().pages.total_pages() < 3 {
            write(&mut t, "\n");
        }
        for _ in 0..t.screens.active().pages.rows {
            write(&mut t, "\n");
        }
        write(&mut t, "hello.");

        let mut search = ScreenSearch::init(t.screens.active_mut(), b"Fizz").unwrap();
        search.search_all(t.screens.active_mut()).unwrap();
        assert_eq!(0, search.active_results.len());

        let matches = search.matches();
        assert_eq!(1, matches.len());
        let sel = matches[0].untracked();
        assert_eq!(screen(0, 0), point_of(&t, Tag::Screen, sel.start));
        assert_eq!(screen(3, 0), point_of(&t, Tag::Screen, sel.end));
        search.deinit(t.screens.active_mut());
    }

    #[test]
    fn reload_active_with_history_change() {
        let mut t = term(10, 2, usize::MAX);
        write(&mut t, "Fizz\n");

        let mut search = ScreenSearch::init(t.screens.active_mut(), b"Fizz").unwrap();
        search.search_all(t.screens.active_mut()).unwrap();
        assert_eq!(1, search.matches().len());

        while t.screens.active().pages.total_pages() < 2 {
            write(&mut t, "\n");
        }
        for _ in 0..t.screens.active().pages.rows {
            write(&mut t, "\n");
        }
        write(&mut t, "2Fizz");

        search.reload_active(t.screens.active_mut()).unwrap();
        search.search_all(t.screens.active_mut()).unwrap();

        {
            let matches = search.matches();
            assert_eq!(2, matches.len());
            {
                let sel = matches[1].untracked();
                assert_eq!(screen(0, 0), point_of(&t, Tag::Screen, sel.start));
                assert_eq!(screen(3, 0), point_of(&t, Tag::Screen, sel.end));
            }
            {
                let sel = matches[0].untracked();
                assert_eq!(active(1, 1), point_of(&t, Tag::Active, sel.start));
                assert_eq!(active(4, 1), point_of(&t, Tag::Active, sel.end));
            }
        }

        t.full_reset();
        write(&mut t, "WeFizzing");
        search.reload_active(t.screens.active_mut()).unwrap();
        search.search_all(t.screens.active_mut()).unwrap();

        {
            let matches = search.matches();
            assert_eq!(1, matches.len());
            let sel = matches[0].untracked();
            assert_eq!(active(2, 0), point_of(&t, Tag::Active, sel.start));
            assert_eq!(active(5, 0), point_of(&t, Tag::Active, sel.end));
        }
        search.deinit(t.screens.active_mut());
    }

    #[test]
    fn active_change_contents() {
        let mut t = term(10, 5, 10_000);
        write(&mut t, "Fuzz\nBuzz\nFizz\nBang");

        let mut search = ScreenSearch::init(t.screens.active_mut(), b"Fizz").unwrap();
        search.search_all(t.screens.active_mut()).unwrap();
        assert_eq!(1, search.active_results.len());

        t.erase_display(csi::EraseDisplay::Complete, false);
        t.set_cursor_pos(1, 1);
        write(&mut t, "Bang\nFizz\nHello!");

        search.reload_active(t.screens.active_mut()).unwrap();
        search.search_all(t.screens.active_mut()).unwrap();
        assert_eq!(1, search.active_results.len());

        let matches = search.matches();
        assert_eq!(1, matches.len());
        let sel = matches[0].untracked();
        assert_eq!(screen(0, 1), point_of(&t, Tag::Screen, sel.start));
        assert_eq!(screen(3, 1), point_of(&t, Tag::Screen, sel.end));
        search.deinit(t.screens.active_mut());
    }

    #[test]
    fn select_next() {
        let mut t = term(10, 2, 10_000);
        write(&mut t, "Fizz\nBuzz\nFizz\nBang");

        let mut search = ScreenSearch::init(t.screens.active_mut(), b"Fizz").unwrap();
        assert!(search.selected_match().is_none());

        search.search_all(t.screens.active_mut()).unwrap();
        assert!(search.select(t.screens.active_mut(), Select::Next).unwrap());
        {
            let sel = search.selected_match().unwrap().untracked();
            assert_eq!(screen(0, 2), point_of(&t, Tag::Screen, sel.start));
            assert_eq!(screen(3, 2), point_of(&t, Tag::Screen, sel.end));
        }

        assert!(search.select(t.screens.active_mut(), Select::Next).unwrap());
        {
            let sel = search.selected_match().unwrap().untracked();
            assert_eq!(screen(0, 0), point_of(&t, Tag::Screen, sel.start));
            assert_eq!(screen(3, 0), point_of(&t, Tag::Screen, sel.end));
        }

        assert!(search.select(t.screens.active_mut(), Select::Next).unwrap());
        {
            let sel = search.selected_match().unwrap().untracked();
            assert_eq!(screen(0, 2), point_of(&t, Tag::Screen, sel.start));
            assert_eq!(screen(3, 2), point_of(&t, Tag::Screen, sel.end));
        }
        search.deinit(t.screens.active_mut());
    }

    #[test]
    fn select_after_resize_resets_stale_flattened_results() {
        let mut t = term(10, 3, usize::MAX);
        write(&mut t, "Fizz\nBuzz");

        let mut search = ScreenSearch::init(t.screens.active_mut(), b"Fizz").unwrap();
        search.search_all(t.screens.active_mut()).unwrap();
        assert!(search.select(t.screens.active_mut(), Select::Next).unwrap());
        assert!(search.selected_match().is_some());
        assert_eq!(10, search.cols);

        t.screens
            .active_mut()
            .pages
            .resize(Resize {
                cols: Some(5),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(10, search.cols);

        assert!(search.select(t.screens.active_mut(), Select::Next).unwrap());
        assert_eq!(5, search.cols);

        let selected = search.selected_match().unwrap().untracked();
        let pages = &t.screens.active().pages;
        assert_eq!(5, pages.node(selected.start.node).cols());
        assert_eq!(5, pages.node(selected.end.node).cols());
        search.deinit(t.screens.active_mut());
    }

    #[test]
    fn select_in_active_changes_contents_completely() {
        let mut t = term(10, 5, 10_000);
        write(&mut t, "Fizz\nBuzz\nFizz\nBang");

        let mut search = ScreenSearch::init(t.screens.active_mut(), b"Fizz").unwrap();
        search.search_all(t.screens.active_mut()).unwrap();
        assert!(search.select(t.screens.active_mut(), Select::Next).unwrap());
        assert!(search.select(t.screens.active_mut(), Select::Next).unwrap());
        {
            let sel = search.selected_match().unwrap().untracked();
            assert_eq!(screen(0, 0), point_of(&t, Tag::Screen, sel.start));
            assert_eq!(screen(3, 0), point_of(&t, Tag::Screen, sel.end));
        }

        t.erase_display(csi::EraseDisplay::Complete, false);
        t.set_cursor_pos(1, 1);
        write(&mut t, "Fuzz\nFizz\nHello!");

        search.reload_active(t.screens.active_mut()).unwrap();
        {
            let sel = search.selected_match().unwrap().untracked();
            assert_eq!(screen(0, 1), point_of(&t, Tag::Screen, sel.start));
            assert_eq!(screen(3, 1), point_of(&t, Tag::Screen, sel.end));
        }

        t.erase_display(csi::EraseDisplay::Complete, false);
        t.set_cursor_pos(1, 1);
        write(&mut t, "Fuzz\nFizz\nFizz");

        search.reload_active(t.screens.active_mut()).unwrap();
        {
            let sel = search.selected_match().unwrap().untracked();
            assert_eq!(screen(0, 1), point_of(&t, Tag::Screen, sel.start));
            assert_eq!(screen(3, 1), point_of(&t, Tag::Screen, sel.end));
        }
        search.deinit(t.screens.active_mut());
    }

    fn history_setup(t: &mut Terminal, text: &str) {
        write(t, text);
        while t.screens.active().pages.total_pages() < 3 {
            write(t, "\n");
        }
        for _ in 0..t.screens.active().pages.rows {
            write(t, "\n");
        }
    }

    #[test]
    fn select_into_history() {
        let mut t = term(10, 2, usize::MAX);
        history_setup(&mut t, "Fizz\n");
        write(&mut t, "hello.");

        let mut search = ScreenSearch::init(t.screens.active_mut(), b"Fizz").unwrap();
        search.search_all(t.screens.active_mut()).unwrap();

        assert!(search.select(t.screens.active_mut(), Select::Next).unwrap());
        {
            let sel = search.selected_match().unwrap().untracked();
            assert_eq!(screen(0, 0), point_of(&t, Tag::Screen, sel.start));
            assert_eq!(screen(3, 0), point_of(&t, Tag::Screen, sel.end));
        }

        t.erase_display(csi::EraseDisplay::Complete, false);
        t.set_cursor_pos(1, 1);
        write(&mut t, "yo yo");

        search.reload_active(t.screens.active_mut()).unwrap();
        {
            let sel = search.selected_match().unwrap().untracked();
            assert_eq!(screen(0, 0), point_of(&t, Tag::Screen, sel.start));
            assert_eq!(screen(3, 0), point_of(&t, Tag::Screen, sel.end));
        }

        write(&mut t, "\nfizz\nfizz\nfizz");
        search.reload_active(t.screens.active_mut()).unwrap();
        {
            let sel = search.selected_match().unwrap().untracked();
            assert_eq!(screen(0, 0), point_of(&t, Tag::Screen, sel.start));
            assert_eq!(screen(3, 0), point_of(&t, Tag::Screen, sel.end));
        }
        search.deinit(t.screens.active_mut());
    }

    #[test]
    fn select_prev() {
        let mut t = term(10, 2, 10_000);
        write(&mut t, "Fizz\nBuzz\nFizz\nBang");

        let mut search = ScreenSearch::init(t.screens.active_mut(), b"Fizz").unwrap();
        assert!(search.selected_match().is_none());

        search.search_all(t.screens.active_mut()).unwrap();
        assert!(search.select(t.screens.active_mut(), Select::Prev).unwrap());
        {
            let sel = search.selected_match().unwrap().untracked();
            assert_eq!(screen(0, 0), point_of(&t, Tag::Screen, sel.start));
            assert_eq!(screen(3, 0), point_of(&t, Tag::Screen, sel.end));
        }

        assert!(search.select(t.screens.active_mut(), Select::Prev).unwrap());
        {
            let sel = search.selected_match().unwrap().untracked();
            assert_eq!(screen(0, 2), point_of(&t, Tag::Screen, sel.start));
            assert_eq!(screen(3, 2), point_of(&t, Tag::Screen, sel.end));
        }

        assert!(search.select(t.screens.active_mut(), Select::Prev).unwrap());
        {
            let sel = search.selected_match().unwrap().untracked();
            assert_eq!(screen(0, 0), point_of(&t, Tag::Screen, sel.start));
            assert_eq!(screen(3, 0), point_of(&t, Tag::Screen, sel.end));
        }
        search.deinit(t.screens.active_mut());
    }

    #[test]
    fn select_prev_then_next() {
        let mut t = term(10, 2, 10_000);
        write(&mut t, "Fizz\nBuzz\nFizz\nBang");

        let mut search = ScreenSearch::init(t.screens.active_mut(), b"Fizz").unwrap();
        search.search_all(t.screens.active_mut()).unwrap();

        assert!(search.select(t.screens.active_mut(), Select::Next).unwrap());
        assert_eq!(
            screen(0, 2),
            point_of(
                &t,
                Tag::Screen,
                search.selected_match().unwrap().untracked().start
            )
        );

        assert!(search.select(t.screens.active_mut(), Select::Next).unwrap());
        assert_eq!(
            screen(0, 0),
            point_of(
                &t,
                Tag::Screen,
                search.selected_match().unwrap().untracked().start
            )
        );

        assert!(search.select(t.screens.active_mut(), Select::Prev).unwrap());
        assert_eq!(
            screen(0, 2),
            point_of(
                &t,
                Tag::Screen,
                search.selected_match().unwrap().untracked().start
            )
        );
        search.deinit(t.screens.active_mut());
    }

    #[test]
    fn select_prev_with_history() {
        let mut t = term(10, 2, usize::MAX);
        history_setup(&mut t, "Fizz\n");
        write(&mut t, "Fizz.");

        let mut search = ScreenSearch::init(t.screens.active_mut(), b"Fizz").unwrap();
        search.search_all(t.screens.active_mut()).unwrap();

        assert!(search.select(t.screens.active_mut(), Select::Prev).unwrap());
        {
            let sel = search.selected_match().unwrap().untracked();
            assert_eq!(screen(0, 0), point_of(&t, Tag::Screen, sel.start));
            assert_eq!(screen(3, 0), point_of(&t, Tag::Screen, sel.end));
        }

        assert!(search.select(t.screens.active_mut(), Select::Prev).unwrap());
        {
            let sel = search.selected_match().unwrap().untracked();
            assert_eq!(active(0, 1), point_of(&t, Tag::Active, sel.start));
            assert_eq!(active(3, 1), point_of(&t, Tag::Active, sel.end));
        }
        search.deinit(t.screens.active_mut());
    }

    #[test]
    fn select_prev_wraps_when_all_matches_are_in_history() {
        let mut t = term(10, 2, usize::MAX);
        write(&mut t, "Fizz\n");
        while t.screens.active().pages.total_pages() < 3 {
            write(&mut t, "\n");
        }
        for _ in 0..t.screens.active().pages.rows {
            write(&mut t, "\n");
        }

        let mut search = ScreenSearch::init(t.screens.active_mut(), b"Fizz").unwrap();
        search.search_all(t.screens.active_mut()).unwrap();
        assert_eq!(0, search.active_results.len());

        assert!(search.select(t.screens.active_mut(), Select::Next).unwrap());
        assert!(search.select(t.screens.active_mut(), Select::Prev).unwrap());
        assert!(search.selected_match().is_some());
        search.deinit(t.screens.active_mut());
    }

    #[test]
    fn select_after_all_matches_disappear_drops_the_selection() {
        let mut t = term(10, 2, 10_000);
        write(&mut t, "Fizz");

        let mut search = ScreenSearch::init(t.screens.active_mut(), b"Fizz").unwrap();
        search.search_all(t.screens.active_mut()).unwrap();
        assert_eq!(1, search.active_results.len());

        assert!(search.select(t.screens.active_mut(), Select::Next).unwrap());
        assert!(search.selected_match().is_some());
        t.set_cursor_pos(1, 1);
        write(&mut t, "    ");

        // Must not underflow; the selection is dropped and nothing is
        // selected. Upstream discards the boolean result here.
        assert!(!search.select(t.screens.active_mut(), Select::Prev).unwrap());
        assert!(search.selected_match().is_none());
        assert_eq!(0, search.active_results.len());
        assert_eq!(0, search.history_results.len());
        search.deinit(t.screens.active_mut());
    }

    #[test]
    fn select_after_partial_history_erase_drops_a_pruned_selection() {
        let mut t = term(10, 2, usize::MAX);
        write(&mut t, "error\n");
        let first = t.screens.active().pages.first().unwrap();
        while t.screens.active().pages.total_pages() < 3 {
            write(&mut t, "\n");
        }
        let first_rows = t.screens.active().pages.node(first).rows();

        let mut search = ScreenSearch::init(t.screens.active_mut(), b"error").unwrap();
        search.search_all(t.screens.active_mut()).unwrap();
        assert_eq!(0, search.active_results.len());
        assert_eq!(1, search.history_results.len());
        assert!(search.select(t.screens.active_mut(), Select::Next).unwrap());

        let pages = &mut t.screens.active_mut().pages;
        pages.erase_history(Some(Point::History(Coordinate {
            x: 0,
            y: (first_rows - 1) as u32,
        })));
        assert!(
            pages
                .pin_get(search.selected.unwrap().highlight.start)
                .garbage
        );

        assert!(!search.select(t.screens.active_mut(), Select::Next).unwrap());
        assert!(search.selected.is_none());
        search.deinit(t.screens.active_mut());
    }

    #[test]
    fn select_after_history_compaction_ignores_replaced_results() {
        let mut t = term(10, 2, usize::MAX);
        write(&mut t, "error\n");
        let first = t.screens.active().pages.first().unwrap();
        while t.screens.active().pages.total_pages() < 3 {
            write(&mut t, "\n");
        }
        let split_rows = (t.screens.active().pages.node(first).rows() / 2) as u16;
        t.screens
            .active_mut()
            .pages
            .split(Pin::at(first, 0, split_rows))
            .unwrap();

        let mut search = ScreenSearch::init(t.screens.active_mut(), b"error").unwrap();
        search.search_all(t.screens.active_mut()).unwrap();
        assert_eq!(1, search.history_results.len());

        let replacement = t
            .screens
            .active_mut()
            .pages
            .compact(first)
            .unwrap()
            .unwrap();
        assert_ne!(replacement, first);

        assert!(!search.select(t.screens.active_mut(), Select::Next).unwrap());
        assert!(search.selected.is_none());
        search.deinit(t.screens.active_mut());
    }

    #[test]
    fn select_after_partial_history_page_erase_ignores_shifted_results() {
        let mut t = term(10, 2, usize::MAX);
        let first = t.screens.active().pages.first().unwrap();
        while t.screens.active().pages.node(first).rows()
            < usize::from(t.screens.active().pages.node(first).capacity().rows)
        {
            write(&mut t, "\n");
        }
        write(&mut t, "error");
        for _ in 0..t.screens.active().pages.rows + 1 {
            write(&mut t, "\n");
        }
        assert_ne!(first, t.screens.active().pages.last().unwrap());

        let mut search = ScreenSearch::init(t.screens.active_mut(), b"error").unwrap();
        search.search_all(t.screens.active_mut()).unwrap();
        assert_eq!(0, search.active_results.len());
        assert_eq!(1, search.history_results.len());

        let old_rows = t.screens.active().pages.node(first).rows();
        t.screens
            .active_mut()
            .pages
            .erase_history(Some(Point::History(Coordinate { x: 0, y: 0 })));
        assert_eq!(old_rows - 1, t.screens.active().pages.node(first).rows());

        assert!(!search.select(t.screens.active_mut(), Select::Next).unwrap());
        assert!(search.selected.is_none());
        search.deinit(t.screens.active_mut());
    }

    #[test]
    fn reload_defers_pruning_unselected_history_results() {
        let mut t = term(10, 2, usize::MAX);
        let first = t.screens.active().pages.first().unwrap();
        while t.screens.active().pages.node(first).rows()
            < usize::from(t.screens.active().pages.node(first).capacity().rows)
        {
            write(&mut t, "\n");
        }
        write(&mut t, "error");
        for _ in 0..t.screens.active().pages.rows + 1 {
            write(&mut t, "\n");
        }

        let mut search = ScreenSearch::init(t.screens.active_mut(), b"error").unwrap();
        search.search_all(t.screens.active_mut()).unwrap();
        assert_eq!(1, search.history_results.len());

        t.screens
            .active_mut()
            .pages
            .erase_history(Some(Point::History(Coordinate { x: 0, y: 0 })));

        search.reload_active(t.screens.active_mut()).unwrap();
        assert_eq!(1, search.history_results.len());

        assert!(!search.select(t.screens.active_mut(), Select::Next).unwrap());
        assert_eq!(0, search.history_results.len());
        search.deinit(t.screens.active_mut());
    }

    #[test]
    fn reload_after_partial_history_page_erase_drops_shifted_selection_first() {
        let mut t = term(10, 2, usize::MAX);
        let first = t.screens.active().pages.first().unwrap();
        while t.screens.active().pages.node(first).rows()
            < usize::from(t.screens.active().pages.node(first).capacity().rows)
        {
            write(&mut t, "\n");
        }
        write(&mut t, "error");
        for _ in 0..t.screens.active().pages.rows + 1 {
            write(&mut t, "\n");
        }

        let mut search = ScreenSearch::init(t.screens.active_mut(), b"error").unwrap();
        search.search_all(t.screens.active_mut()).unwrap();
        assert!(search.select(t.screens.active_mut(), Select::Next).unwrap());
        assert!(search.selected.is_some());

        t.screens
            .active_mut()
            .pages
            .erase_history(Some(Point::History(Coordinate { x: 0, y: 0 })));

        let active_node = t.screens.active().pages.get_top_left(Tag::Active).node;
        while t.screens.active().pages.get_top_left(Tag::Active).node == active_node {
            write(&mut t, "error\n");
        }

        search.reload_active(t.screens.active_mut()).unwrap();
        assert!(search.selected.is_none());
        search.deinit(t.screens.active_mut());
    }

    #[test]
    fn select_after_history_page_split_ignores_moved_results() {
        let mut t = term(10, 2, usize::MAX);
        let first = t.screens.active().pages.first().unwrap();
        while t.screens.active().pages.node(first).rows()
            < usize::from(t.screens.active().pages.node(first).capacity().rows)
        {
            write(&mut t, "\n");
        }
        write(&mut t, "error");
        for _ in 0..t.screens.active().pages.rows + 1 {
            write(&mut t, "\n");
        }

        let mut search = ScreenSearch::init(t.screens.active_mut(), b"error").unwrap();
        search.search_all(t.screens.active_mut()).unwrap();
        assert_eq!(1, search.history_results.len());

        let rows = t.screens.active().pages.node(first).rows();
        t.screens
            .active_mut()
            .pages
            .split(Pin::at(first, 0, (rows / 2) as u16))
            .unwrap();

        assert!(!search.select(t.screens.active_mut(), Select::Next).unwrap());
        assert!(search.selected.is_none());
        search.deinit(t.screens.active_mut());
    }

    #[test]
    fn screen_search_no_scrollback_has_no_history() {
        let mut t = term(10, 2, 0);
        assert!(t.switch_screen(Key::Alternate));

        write(&mut t, "Fizz\n");
        t.erase_display(csi::EraseDisplay::ScrollComplete, false);
        write(&mut t, "hello.");

        let mut search = ScreenSearch::init(t.screens.active_mut(), b"Fizz").unwrap();
        search.search_all(t.screens.active_mut()).unwrap();
        assert_eq!(0, search.active_results.len());
        assert_eq!(0, search.matches().len());
        search.deinit(t.screens.active_mut());
    }

    #[test]
    fn reload_active_partial_history_cleanup_on_append_slice_error() {
        let mut t = term(10, 2, usize::MAX);
        write(&mut t, "Fizz\nFizz\n");
        while t.screens.active().pages.total_pages() < 3 {
            write(&mut t, "\n");
        }
        for _ in 0..t.screens.active().pages.rows {
            write(&mut t, "\n");
        }
        write(&mut t, "Fizz.");

        let mut search = ScreenSearch::init(t.screens.active_mut(), b"Fizz").unwrap();
        search.search_all(t.screens.active_mut()).unwrap();

        write(&mut t, "\nFizz\nFizz\n");
        while t.screens.active().pages.total_pages() < 4 {
            write(&mut t, "\n");
        }
        for _ in 0..t.screens.active().pages.rows {
            write(&mut t, "\n");
        }

        search.fail_history_append_existing = true;
        assert_eq!(
            Err(TickError::Page(PageError::OutOfMemory)),
            search.select(t.screens.active_mut(), Select::Next)
        );
        search.deinit(t.screens.active_mut());
    }

    #[test]
    fn reload_active_partial_history_cleanup_on_loop_append_error() {
        let mut t = term(10, 2, usize::MAX);
        write(&mut t, "Fizz\nFizz\n");
        while t.screens.active().pages.total_pages() < 3 {
            write(&mut t, "\n");
        }
        for _ in 0..t.screens.active().pages.rows {
            write(&mut t, "\n");
        }
        write(&mut t, "Fizz.");

        let mut search = ScreenSearch::init(t.screens.active_mut(), b"Fizz").unwrap();
        search.search_all(t.screens.active_mut()).unwrap();

        write(&mut t, "\nFizz\nFizz\n");
        while t.screens.active().pages.total_pages() < 4 {
            write(&mut t, "\n");
        }
        for _ in 0..t.screens.active().pages.rows {
            write(&mut t, "\n");
        }

        search.fail_history_append = Some(1);
        assert_eq!(
            Err(TickError::Page(PageError::OutOfMemory)),
            search.select(t.screens.active_mut(), Select::Next)
        );
        search.deinit(t.screens.active_mut());
    }

    #[test]
    fn select_after_clearing_scrollback() {
        let mut t = term(10, 2, usize::MAX);
        write(&mut t, "error\n");
        while t.screens.active().pages.total_pages() < 3 {
            write(&mut t, "error\n");
        }
        for _ in 0..t.screens.active().pages.rows {
            write(&mut t, "\n");
        }
        write(&mut t, "error.");

        let mut search = ScreenSearch::init(t.screens.active_mut(), b"error").unwrap();
        search.search_all(t.screens.active_mut()).unwrap();
        assert!(!search.history_results.is_empty());
        assert!(!search.active_results.is_empty());

        assert!(search.select(t.screens.active_mut(), Select::Next).unwrap());
        assert!(search.selected.is_some());

        t.erase_display(csi::EraseDisplay::Scrollback, false);

        assert!(search.select(t.screens.active_mut(), Select::Next).unwrap());
        assert!(search.select(t.screens.active_mut(), Select::Prev).unwrap());
        search.deinit(t.screens.active_mut());
    }

    fn fill_cells(page: &crate::terminal::page::Page, text: &[u8], row: usize) {
        for (x, c) in text.iter().enumerate() {
            let rac = page.get_row_and_cell(x, row);
            unsafe { *rac.cell = Cell::init(u32::from(*c)) };
        }
    }

    #[test]
    fn feed_after_complete_discovers_prepended_history_pages() {
        let mut t = term(10, 2, usize::MAX);
        write(&mut t, "st\nTest\n");
        while t.screens.active().pages.total_pages() < 2 {
            write(&mut t, "\n");
        }
        for _ in 0..t.screens.active().pages.rows {
            write(&mut t, "\n");
        }
        write(&mut t, "Test");
        let old_first = t.screens.active().pages.first().unwrap();

        let mut search = ScreenSearch::init(t.screens.active_mut(), b"Test").unwrap();
        search.search_all(t.screens.active_mut()).unwrap();
        assert!(search.state.is_complete());
        assert_eq!(1, search.active_results.len());
        assert_eq!(1, search.history_results.len());
        assert!(search.select(t.screens.active_mut(), Select::Prev).unwrap());
        let selected_idx = search.selected.unwrap().idx;
        assert_eq!(1, selected_idx);
        let selected_before = search.selected_match().unwrap().untracked();
        assert_eq!(old_first, selected_before.start.node);

        {
            let pages = &mut t.screens.active_mut().pages;
            let first = pages.first().unwrap();
            unsafe { (*pages.page(first).get_row(0)).set_wrap_continuation(true) };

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
                fill_cells(page, b"Test", 0);
                fill_cells(page, b"xxxxxxxxTe", 1);
                unsafe { (*page.get_row(1)).set_wrap(true) };
            }
            allocation
                .finalize(AllocationLocation::Prepend, FinalizeOptions::default())
                .unwrap();
        }
        let newest = t.screens.active().pages.first().unwrap();

        search.feed(t.screens.active_mut()).unwrap();
        assert!(!search.state.is_complete());
        search.search_all(t.screens.active_mut()).unwrap();
        assert_eq!(1, search.active_results.len());
        assert_eq!(3, search.history_results.len());

        {
            let boundary = search.history_results[1].untracked();
            assert_eq!(newest, boundary.start.node);
            assert_eq!(old_first, boundary.end.node);
            assert_eq!(1, boundary.start.y);
            assert_eq!(8, boundary.start.x);
            assert_eq!(0, boundary.end.y);
            assert_eq!(1, boundary.end.x);
            let opts = crate::terminal::formatter::Options {
                emit: crate::terminal::formatter::Format::Plain,
                unwrap: true,
                trim: true,
                codepoint_map: Vec::new(),
            };
            let mut formatter = crate::terminal::formatter::PageListFormatter::new(
                &mut t.screens.active_mut().pages,
                opts,
            );
            formatter.top_left = Some(boundary.start);
            formatter.bottom_right = Some(boundary.end);
            let mut text = String::new();
            formatter.format(&mut text);
            assert_eq!("Test", text);
        }
        {
            let oldest = search.history_results[2].untracked();
            assert_eq!(newest, oldest.start.node);
            assert_eq!(0, oldest.start.y);
            assert_eq!(0, oldest.start.x);
        }

        assert_eq!(selected_idx, search.selected.unwrap().idx);
        {
            let selected_after = search.selected_match().unwrap().untracked();
            assert!(selected_before.start.eql(selected_after.start));
            assert!(selected_before.end.eql(selected_after.end));
        }

        {
            let pages = &mut t.screens.active_mut().pages;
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
                fill_cells(page, b"Test", 0);
            }
            allocation
                .finalize(AllocationLocation::Prepend, FinalizeOptions::default())
                .unwrap();
        }
        let oldest_node = t.screens.active().pages.first().unwrap();
        search.feed(t.screens.active_mut()).unwrap();
        search.search_all(t.screens.active_mut()).unwrap();
        assert_eq!(4, search.history_results.len());
        assert_eq!(
            oldest_node,
            search.history_results[3].untracked().start.node
        );
        assert_eq!(selected_idx, search.selected.unwrap().idx);
        {
            let selected_after = search.selected_match().unwrap().untracked();
            assert!(selected_before.start.eql(selected_after.start));
            assert!(selected_before.end.eql(selected_after.end));
        }

        search.feed(t.screens.active_mut()).unwrap();
        assert!(search.state.is_complete());
        assert_eq!(5, search.matches_len());
        search.deinit(t.screens.active_mut());
    }
}
