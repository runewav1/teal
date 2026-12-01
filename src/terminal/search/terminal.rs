//! Terminal-wide search orchestration.
//!
//! This is a port of `src/terminal/search/terminal.zig`.
//!
//! # Divergence from Ghostty
//!
//! - `Thread.zig` is intentionally not ported; it depends on xev and a
//!   libghostty-vt search thread. Hosts can pump [`TerminalSearch::tick`] and
//!   [`TerminalSearch::feed`] themselves.
//! - The terminal is passed as `&mut Terminal` to every operation that reads or
//!   scrolls it. The search does not store a terminal pointer.
//! - Screens are stored in two key-indexed slots instead of an `EnumMap`.
//!   Generation numbers, not pointer identity, decide whether a cached
//!   [`ScreenSearch`] still belongs to the live screen.
//! - Viewport matches own their chunks. The viewport cache still drains the
//!   viewport searcher once and serves the cached list on subsequent reads.
//! - Allocation failures are infallible in owned Rust state except for the
//!   test-only fault injection in [`super::screen`]; `feed` swallows page-list
//!   errors, mirroring upstream's logging behavior.
//!
//! # Test coverage
//!
//! Six of the seven upstream tests are ported. The snapshot-restore test
//! (`feed after complete discovers prepended snapshot history`) is omitted
//! because snapshot encoding/decoding is not ported; the screen-level version
//! of the same prepend behavior is covered in [`super::screen`].

use crate::terminal::highlight::Flattened;
use crate::terminal::pagelist::PageError;
use crate::terminal::screen_set::{Key, ScreenSet};
use crate::terminal::terminal::Terminal;

use super::screen::{ScreenSearch, Select, TickError};
use super::viewport::ViewportSearch;

/// Overall status derived from the per-screen search states.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// Progress is possible without terminal access.
    Running,
    /// Blocked until the next feed. This is also the initial state.
    FeedRequired,
    /// Caught up with the terminal as of the last feed.
    Complete,
}

/// Result of [`TerminalSearch::tick`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tick {
    /// All searches are complete.
    Complete,
    /// Progress was made on at least one screen.
    Progress,
    /// All incomplete searches are blocked on a feed.
    Blocked,
}

/// Viewport scroll behavior used by [`TerminalSearch::select`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectScroll {
    /// Scroll only when the selected match is not already visible.
    IfNeeded,
    /// Never scroll.
    None,
}

const fn key_index(key: Key) -> usize {
    match key {
        Key::Primary => 0,
        Key::Alternate => 1,
    }
}

const fn key_at(index: usize) -> Key {
    match index {
        0 => Key::Primary,
        _ => Key::Alternate,
    }
}

/// Searches a whole terminal across all live screens plus the viewport.
pub struct TerminalSearch {
    viewport: ViewportSearch,
    screens: [Option<ScreenSearch>; 2],
    screen_generations: [Option<usize>; 2],
    active_key: Key,
    stale_viewport_matches: bool,
    viewport_matches: Vec<Flattened>,
}

impl TerminalSearch {
    /// Initialize a search for the given needle. The first feed reads the
    /// terminal.
    pub fn init(needle: &[u8]) -> Result<Self, PageError> {
        let mut viewport = ViewportSearch::init(needle);
        // Use dirty tracking for active-area changes and start dirty so the
        // first change is re-searched.
        viewport.active_dirty = Some(true);

        Ok(Self {
            viewport,
            screens: [None, None],
            screen_generations: [None, None],
            active_key: Key::Primary,
            stale_viewport_matches: true,
            viewport_matches: Vec::new(),
        })
    }

    /// Release all state.
    ///
    /// Pass the live terminal when it still exists so tracked pins are
    /// returned; pass `None` after the terminal has been destroyed.
    pub fn deinit(mut self, terminal: Option<&mut Terminal>) {
        self.clear_viewport_matches();

        match terminal {
            Some(terminal) => {
                for index in 0..2 {
                    let Some(search) = self.screens[index].take() else {
                        continue;
                    };
                    let key = key_at(index);
                    let valid = self.screen_generations[index]
                        == Some(terminal.screens.generation(key))
                        && terminal.screens.get(key).is_some();
                    if valid {
                        let screen = terminal.screens.get_mut(key).expect("valid screen");
                        search.deinit(screen);
                    } else {
                        search.deinit_screen_invalid();
                    }
                }
            }
            None => {
                for screen in &mut self.screens {
                    if let Some(search) = screen.take() {
                        search.deinit_screen_invalid();
                    }
                }
            }
        }
    }

    fn screen_is_valid(&self, screens: &ScreenSet, key: Key, index: usize) -> bool {
        if self.screen_generations[index] != Some(screens.generation(key)) {
            return false;
        }
        screens.get(key).is_some()
    }

    /// The needle this search uses.
    pub fn needle(&self) -> &[u8] {
        self.viewport.needle()
    }

    /// The searcher for the screen active as of the last feed.
    pub const fn active_screen_search(&self) -> Option<&ScreenSearch> {
        self.screens[key_index(self.active_key)].as_ref()
    }

    /// True when every per-screen search is complete.
    pub fn is_complete(&self) -> bool {
        self.screens
            .iter()
            .flatten()
            .all(|search| search.state().is_complete())
    }

    /// Overall status derived from per-screen states.
    pub fn status(&self) -> Status {
        let mut saw_any = false;
        let mut result = Status::Complete;

        for search in self.screens.iter().flatten() {
            saw_any = true;
            match search.state() {
                super::screen::State::Active | super::screen::State::History => {
                    return Status::Running;
                }
                super::screen::State::HistoryFeed => result = Status::FeedRequired,
                super::screen::State::Complete => {}
            }
        }

        if !saw_any {
            return Status::FeedRequired;
        }
        result
    }

    /// Tick searches forward without reading terminal state.
    pub fn tick(&mut self) -> Tick {
        let mut result = Tick::Complete;

        for search in self.screens.iter_mut().flatten() {
            match search.tick() {
                Ok(()) => result = Tick::Progress,
                Err(TickError::Page(_)) => {}
                Err(TickError::SearchComplete) => {}
                Err(TickError::FeedRequired) => {
                    if result == Tick::Complete {
                        result = Tick::Blocked;
                    }
                }
            }
        }

        result
    }

    /// Reconcile screens, reload dirty active areas, and feed searchers.
    pub fn feed(&mut self, terminal: &mut Terminal, active_dirty: bool) {
        if terminal.screens.active_key() != self.active_key {
            self.active_key = terminal.screens.active_key();
        }

        // Remove searches for screens that no longer exist or were replaced.
        for index in 0..2 {
            let key = key_at(index);
            let remove = self.screens[index].is_some()
                && !self.screen_is_valid(&terminal.screens, key, index);
            if remove {
                let search = self.screens[index].take().expect("invalid search");
                search.deinit_screen_invalid();
                self.screen_generations[index] = None;
            }
        }

        // Add searches for live screens we do not have yet.
        for index in 0..2 {
            let key = key_at(index);
            if self.screens[index].is_some() {
                continue;
            }
            if terminal.screens.get(key).is_none() {
                continue;
            }

            let needle = self.viewport.needle().to_vec();
            let screen = terminal.screens.get_mut(key).expect("live screen");
            match ScreenSearch::init(screen, &needle) {
                Ok(search) => {
                    self.screens[index] = Some(search);
                    self.screen_generations[index] = Some(terminal.screens.generation(key));
                }
                Err(_) => {
                    // Wait for the next reconciliation to retry.
                }
            }
        }

        if active_dirty {
            self.viewport.active_dirty = Some(true);

            let index = key_index(self.active_key);
            if let Some(search) = self.screens[index].as_mut() {
                let screen = terminal.screens.active_mut();
                let _ = search.reload_active(screen);
            }
        }

        let viewport_update = {
            let screen = terminal.screens.active_mut();
            self.viewport.update(&mut screen.pages)
        };
        match viewport_update {
            Ok(true) => self.stale_viewport_matches = true,
            Ok(false) => {}
            Err(_) => {}
        }

        for (index, slot) in self.screens.iter_mut().enumerate() {
            let Some(search) = slot.as_mut() else {
                continue;
            };
            if !search.state().needs_feed() {
                continue;
            }
            let key = key_at(index);
            let screen = terminal.screens.get_mut(key).expect("live screen");
            let _ = search.feed(screen);
        }
    }

    /// Return cached viewport matches as of the last feed.
    pub fn viewport_matches(&mut self) -> &[Flattened] {
        if !self.stale_viewport_matches {
            return &self.viewport_matches;
        }

        self.stale_viewport_matches = false;
        self.clear_viewport_matches();

        while let Some(highlight) = self.viewport.next() {
            self.viewport_matches.push(highlight);
        }

        &self.viewport_matches
    }

    fn clear_viewport_matches(&mut self) {
        self.viewport_matches.clear();
    }

    /// Select the next or previous result on the active screen.
    ///
    /// This feeds first so selection always works against current state. It
    /// returns false when there is nothing to select.
    pub fn select(
        &mut self,
        terminal: &mut Terminal,
        to: Select,
        scroll: SelectScroll,
    ) -> Result<bool, TickError> {
        // Reconcile while we have terminal access before touching any pins
        // from a screen that may have been removed.
        self.feed(terminal, false);

        let index = key_index(self.active_key);
        let Some(search) = self.screens[index].as_mut() else {
            return Ok(false);
        };

        let key = key_at(index);
        let screen = terminal.screens.get_mut(key).expect("active screen");
        let _ = search.select(screen, to)?;

        let Some(flattened) = search.selected_match().cloned() else {
            return Ok(false);
        };

        if scroll == SelectScroll::None {
            return Ok(true);
        }

        // If the match already overlaps the viewport, do nothing.
        let screen = terminal.screens.get_mut(key).expect("active screen");
        let mut iterator = screen.pages.page_iterator(
            crate::terminal::pagelist::Direction::RightDown,
            crate::terminal::point::Point::Viewport(crate::terminal::point::Coordinate {
                x: 0,
                y: 0,
            }),
            None,
        );
        while let Some(chunk) = iterator.next(&screen.pages) {
            for highlight_chunk in &flattened.chunks {
                if chunk.overlaps(&crate::terminal::pagelist::Chunk {
                    node: highlight_chunk.node,
                    start: highlight_chunk.start,
                    end: highlight_chunk.end,
                }) {
                    return Ok(true);
                }
            }
        }

        screen.scroll(crate::terminal::screen::ScreenScroll::Pin(
            flattened.start_pin(),
        ));
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::point::{Coordinate, Point, Tag};
    use crate::terminal::screen_set::Key;
    use crate::terminal::terminal::{self, Terminal};

    fn term(cols: u16, rows: u16, scrollback: usize) -> Terminal {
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

    fn pump(search: &mut TerminalSearch, t: &mut Terminal) {
        while search.status() != Status::Complete {
            match search.status() {
                Status::FeedRequired => search.feed(t, true),
                Status::Running => {
                    let _ = search.tick();
                }
                Status::Complete => unreachable!(),
            }
        }
    }

    #[test]
    fn starts_feed_required_and_runs_to_complete() {
        let mut t = term(10, 2, 10_000);
        write(&mut t, "Fizz\nBuzz\nFizz\nBang");

        let mut search = TerminalSearch::init(b"Fizz").unwrap();
        assert!(search.is_complete());
        assert_eq!(Status::FeedRequired, search.status());

        pump(&mut search, &mut t);

        assert_eq!(2, search.active_screen_search().unwrap().matches_len());
        search.deinit(Some(&mut t));
    }

    #[test]
    fn viewport_matches_are_cached_until_the_next_feed() {
        let mut t = term(10, 10, 10_000);
        write(&mut t, "Fizz\nBuzz\nFizz\nBang");

        let mut search = TerminalSearch::init(b"Fizz").unwrap();
        search.feed(&mut t, true);

        // The sliding window drains on read, so the second read must use the
        // cache rather than returning an empty list.
        assert_eq!(2, search.viewport_matches().len());
        assert_eq!(2, search.viewport_matches().len());

        write(&mut t, "\nFizz");
        search.feed(&mut t, true);
        assert_eq!(3, search.viewport_matches().len());
        search.deinit(Some(&mut t));
    }

    #[test]
    fn select_after_active_screen_removal() {
        let mut t = term(20, 2, 10_000);
        assert!(t.switch_screen(Key::Alternate));

        let mut search = TerminalSearch::init(b"needle").unwrap();
        search.feed(&mut t, false);
        assert_eq!(Key::Alternate, search.active_key);
        assert!(search.screens[key_index(Key::Alternate)].is_some());

        assert!(t.switch_screen(Key::Primary));
        t.screens.remove(Key::Alternate);

        let _ = search.select(&mut t, Select::Next, SelectScroll::IfNeeded);
        assert_eq!(Key::Primary, search.active_key);
        assert!(search.screens[key_index(Key::Alternate)].is_none());
        search.deinit(Some(&mut t));
    }

    fn visible(t: &Terminal, search: &TerminalSearch) -> bool {
        let pin = search
            .active_screen_search()
            .unwrap()
            .selected_match()
            .unwrap()
            .start_pin();
        let pages = &t.screens.active().pages;
        let Some(pt) = pages.point_from_pin(Tag::Viewport, pin) else {
            return false;
        };
        pt.coord().y < u32::from(pages.rows)
    }

    #[test]
    fn select_scrolls_the_viewport_only_when_needed() {
        let mut t = term(10, 2, usize::MAX);
        write(&mut t, "Fizz\n");
        for _ in 0..30 {
            write(&mut t, "\n");
        }
        write(&mut t, "Fizz");

        let mut search = TerminalSearch::init(b"Fizz").unwrap();
        pump(&mut search, &mut t);

        assert!(
            search
                .select(&mut t, Select::Next, SelectScroll::IfNeeded)
                .unwrap()
        );
        assert_eq!(
            Point::Active(Coordinate { x: 0, y: 1 }),
            t.screens
                .active()
                .pages
                .point_from_pin(
                    Tag::Active,
                    search
                        .active_screen_search()
                        .unwrap()
                        .selected_match()
                        .unwrap()
                        .start_pin()
                )
                .unwrap()
        );
        assert!(visible(&t, &search));

        assert!(
            search
                .select(&mut t, Select::Next, SelectScroll::IfNeeded)
                .unwrap()
        );
        assert!(visible(&t, &search));

        assert!(
            search
                .select(&mut t, Select::Next, SelectScroll::None)
                .unwrap()
        );
        assert!(!visible(&t, &search));
        search.deinit(Some(&mut t));
    }

    #[test]
    fn deinit_after_the_terminal_is_gone() {
        let mut t = term(10, 2, usize::MAX);
        write(&mut t, "Fizz\nBuzz\nFizz");

        let mut search = TerminalSearch::init(b"Fizz").unwrap();
        pump(&mut search, &mut t);
        assert!(
            search
                .select(&mut t, Select::Next, SelectScroll::None)
                .unwrap()
        );

        // Pins die with the terminal's page storage. Only search-owned memory
        // remains to be released.
        drop(t);
        search.deinit(None);
    }

    #[test]
    fn no_matches_selects_nothing() {
        let mut t = term(10, 2, 10_000);
        let mut search = TerminalSearch::init(b"Fizz").unwrap();
        search.feed(&mut t, true);
        assert!(
            !search
                .select(&mut t, Select::Next, SelectScroll::IfNeeded)
                .unwrap()
        );
        assert!(
            !search
                .select(&mut t, Select::Prev, SelectScroll::IfNeeded)
                .unwrap()
        );
        search.deinit(Some(&mut t));
    }
}
