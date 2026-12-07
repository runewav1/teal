//! Shared policy for extending terminal cell backgrounds into grid padding.

use crate::config::window::PaddingColor;
use crate::terminal::page::SemanticPrompt;
use crate::terminal::render::RenderState;
use crate::terminal::screen_set::Key;

/// Whether to extend the first and last visible rows vertically into the
/// padding. `None` leaves the entire padding at the terminal background.
/// `Some` also allows the side padding to use the edge cells' colors.
pub fn extended_rows(mode: PaddingColor, state: &RenderState) -> Option<[bool; 2]> {
    extended_rows_at_offset(mode, state, 0, 1)
}

pub(super) fn extended_rows_at_offset(
    mode: PaddingColor,
    state: &RenderState,
    scroll_offset: u32,
    cell_height: u32,
) -> Option<[bool; 2]> {
    if mode == PaddingColor::Background || state.rows == 0 || state.cols == 0 {
        return None;
    }
    if mode == PaddingColor::ExtendAlways || state.screen == Key::Alternate {
        return Some([true, true]);
    }

    let extends = |index: usize| {
        state.row_data.get(index).is_some_and(|row| {
            row.raw.semantic_prompt() == SemanticPrompt::None
                && row.cells().all(|cell| {
                    !matches!(
                        cell.raw.codepoint(),
                        0xE0B0..=0xE0C8 | 0xE0CA | 0xE0CC..=0xE0D2 | 0xE0D4
                    ) && cell
                        .style
                        .bg(&cell.raw, &state.colors.palette)
                        .is_some_and(|bg| bg != state.colors.background)
                })
        })
    };
    let start = state.viewport_start();
    let first = start + usize::from(scroll_offset >= cell_height.max(1));
    let last = start + usize::from(state.rows) - 1 + usize::from(scroll_offset != 0);
    Some([extends(first), extends(last)])
}
