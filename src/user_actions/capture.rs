//! Plain-text capture sources for terminals.

use crate::terminal::point::Tag;

pub(crate) enum Capture {
    Selection,
    Region(Tag),
}
