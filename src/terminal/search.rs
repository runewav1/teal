//! Search functionality for the terminal.
//!
//! This is a port of `src/terminal/search.zig` and its `search/` submodules.
//!
//! # Divergence from Ghostty
//!
//! - [`search/Thread.zig`](https://github.com/ghostty-org/ghostty) is not
//!   ported. It depends on xev and libghostty-vt threading, which have no
//!   std-only equivalent here. A host application can drive [`Screen`] and
//!   [`Terminal`] incrementally with their `tick` and `feed` methods instead.
//! - Search state owns its allocations instead of taking an `Allocator`.
//!   Rust allocation failures abort rather than returning `error.OutOfMemory`;
//!   the fallible signatures are retained where they also carry page-list
//!   errors. Ghostty's two allocator-tripwire tests are mirrored with a
//!   test-only fault injection so the cleanup paths stay covered.
//! - Searchers borrow the terminal state they inspect (`&mut Screen`,
//!   `&mut Terminal`, `&mut PageList`) instead of storing raw pointers.
//!   This keeps aliasing explicit at each call site.
//! - Flattened highlights own their chunk vector. Ghostty's flattened
//!   highlights borrow a sliding window's reusable chunk buffer.
//! - The host terminal exposes no renderer-maintained dirty flag here, so
//!   callers pass `active_dirty` to [`Terminal::feed`] themselves, as with
//!   upstream.
//!
//! The public facade mirrors upstream:
//!
//! - [`Active`] searches only the mutable active area.
//! - [`PageList`] searches immutable history pages.
//! - [`Screen`] caches results for one screen.
//! - [`Terminal`] orchestrates all live screens plus the viewport.
//! - [`Viewport`] searches only the pages covering the visible viewport.

pub mod active;
pub mod pagelist;
pub mod screen;
pub(crate) mod sliding_window;
pub mod terminal;
pub mod viewport;

pub use active::ActiveSearch as Active;
pub use pagelist::PageListSearch as PageList;
pub use screen::ScreenSearch as Screen;
pub use terminal::TerminalSearch as Terminal;
pub use viewport::ViewportSearch as Viewport;

#[cfg(test)]
mod tests {
    //! Mirrors the `refAllDecls` smoke test in `search.zig`.

    use super::*;

    #[test]
    fn facade_exports_all_searchers() {
        fn assert_type<T>() {}
        assert_type::<Active>();
        assert_type::<PageList>();
        assert_type::<Screen>();
        assert_type::<Terminal>();
        assert_type::<Viewport>();
        assert_type::<sliding_window::SlidingWindow>();
    }
}
