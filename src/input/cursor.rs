//! Terminal mouse shape to winit cursor icon mapping.
//!
//! This is host glue, not a port of an upstream file. Ghostty's
//! [`crate::terminal::mouse::Shape`] follows the W3C cursor names, and winit's
//! [`CursorIcon`] uses the same vocabulary, so the mapping is almost
//! one-to-one. Shapes that a platform cannot draw are still mapped to the
//! closest W3C icon; winit/backends fall back to their default when a theme
//! lacks the requested icon.

use winit::window::CursorIcon;

use crate::terminal::mouse::Shape;

/// Map a terminal mouse cursor shape to the winit icon of the same meaning.
///
/// Every W3C shape Ghostty supports has an exact winit counterpart. Unknown
/// future [`Shape`] variants cannot occur because the enum is exhaustive, but
/// keeping [`Shape::Default`] as the fallback documents the desired behavior
/// for a platform that cannot honor an individual icon.
pub const fn cursor_icon(shape: Shape) -> CursorIcon {
    use Shape as S;

    match shape {
        S::Default => CursorIcon::Default,
        S::ContextMenu => CursorIcon::ContextMenu,
        S::Help => CursorIcon::Help,
        S::Pointer => CursorIcon::Pointer,
        S::Progress => CursorIcon::Progress,
        S::Wait => CursorIcon::Wait,
        S::Cell => CursorIcon::Cell,
        S::Crosshair => CursorIcon::Crosshair,
        S::Text => CursorIcon::Text,
        S::VerticalText => CursorIcon::VerticalText,
        S::Alias => CursorIcon::Alias,
        S::Copy => CursorIcon::Copy,
        S::Move => CursorIcon::Move,
        S::NoDrop => CursorIcon::NoDrop,
        S::NotAllowed => CursorIcon::NotAllowed,
        S::Grab => CursorIcon::Grab,
        S::Grabbing => CursorIcon::Grabbing,
        S::AllScroll => CursorIcon::AllScroll,
        S::ColResize => CursorIcon::ColResize,
        S::RowResize => CursorIcon::RowResize,
        S::NResize => CursorIcon::NResize,
        S::EResize => CursorIcon::EResize,
        S::SResize => CursorIcon::SResize,
        S::WResize => CursorIcon::WResize,
        S::NeResize => CursorIcon::NeResize,
        S::NwResize => CursorIcon::NwResize,
        S::SeResize => CursorIcon::SeResize,
        S::SwResize => CursorIcon::SwResize,
        S::EwResize => CursorIcon::EwResize,
        S::NsResize => CursorIcon::NsResize,
        S::NeswResize => CursorIcon::NeswResize,
        S::NwseResize => CursorIcon::NwseResize,
        S::ZoomIn => CursorIcon::ZoomIn,
        S::ZoomOut => CursorIcon::ZoomOut,
    }
}
