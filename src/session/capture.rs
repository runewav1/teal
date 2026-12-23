//! Plain-text capture sources for terminals.

use crate::terminal::{
    point::{Coordinate, Point, Tag},
    screen::Screen,
    selection::Selection,
};
use anyhow::{Context, Result};

/// Inclusive (row, column) endpoints in retained screen coordinates.
#[derive(Clone, Copy)]
pub(crate) struct CellRange {
    pub start: (u32, u16),
    pub end: (u32, u16),
    pub rectangular: bool,
}

impl CellRange {
    pub(super) fn resolve(self, screen: &Screen) -> Result<Selection> {
        let pin = |(y, x)| {
            screen
                .pages
                .pin(Point::Screen(Coordinate { x, y }))
                .context("bad_request: cell outside retained terminal rows")
        };
        Ok(Selection::init(
            pin(self.start)?,
            pin(self.end)?,
            self.rectangular,
        ))
    }
}

pub(crate) enum Capture {
    Selection,
    Region(Tag),
    Range(CellRange),
}
