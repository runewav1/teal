//! Mouse event reporting modes and cursor shapes.
//!
//! This is a port of `src/terminal/mouse.zig`.
//!
//! # Divergence from Ghostty
//!
//! The libghostty C ABI and GObject helpers are not ported: the `ghostty.h`
//! enum check (which needs `lib.checkGhosttyHEnum`) and `Shape.getGObjectType`
//! belong to the C bindings layer.
//!
//! The `refAllDeclsRecursive` test is omitted. It only forces the Zig compiler
//! to analyze every declaration reachable from this file; Rust compiles the
//! whole module unconditionally, so there is no equivalent check to perform.
//!
//! [`Shape`] keeps its `c_int` (`i32`) backing to match the C enum layout but
//! is otherwise a plain Rust enum. `Shape.fromString` becomes
//! [`Shape::from_string`] and returns `Option<Shape>`.

/// The event types that can be reported for mouse-related activities.
/// These are all mutually exclusive (hence in a single enum).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Event {
    /// Mouse reporting is disabled.
    None,

    /// X10 mouse reporting (mode 9).
    X10,

    /// Normal mouse reporting (mode 1000).
    Normal,

    /// Button-event mouse reporting (mode 1002).
    Button,

    /// Any-event mouse reporting (mode 1003).
    Any,
}

/// Returns true if this event sends motion events.
pub const fn event_sends_motion(event: Event) -> bool {
    matches!(event, Event::Button | Event::Any)
}

/// The format of mouse events when enabled.
/// These are all mutually exclusive (hence in a single enum).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Format {
    /// The original X10 encoding.
    X10,

    /// UTF-8 extension (mode 1005).
    Utf8,

    /// SGR extension (mode 1006).
    Sgr,

    /// urxvt extension (mode 1015).
    Urxvt,

    /// SGR-pixels extension (mode 1016).
    SgrPixels,
}

/// The possible cursor shapes. Not all app runtimes support these shapes.
/// The shapes are always based on the W3C supported cursor styles so we
/// can have a cross platform list.
//
// Must be kept in sync with ghostty_cursor_shape_e
#[repr(i32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Shape {
    /// The default cursor for the runtime.
    #[default]
    Default,
    ContextMenu,
    Help,
    Pointer,
    Progress,
    Wait,
    Cell,
    Crosshair,
    Text,
    VerticalText,
    Alias,
    Copy,
    Move,
    NoDrop,
    NotAllowed,
    Grab,
    Grabbing,
    AllScroll,
    ColResize,
    RowResize,
    NResize,
    EResize,
    SResize,
    WResize,
    NeResize,
    NwResize,
    SeResize,
    SwResize,
    EwResize,
    NsResize,
    NeswResize,
    NwseResize,
    ZoomIn,
    ZoomOut,
}

impl Shape {
    /// Build cursor shape from string or `None` if it's unknown.
    pub fn from_string(v: &str) -> Option<Self> {
        Some(match v {
            // W3C
            "default" => Self::Default,
            "context-menu" => Self::ContextMenu,
            "help" => Self::Help,
            "pointer" => Self::Pointer,
            "progress" => Self::Progress,
            "wait" => Self::Wait,
            "cell" => Self::Cell,
            "crosshair" => Self::Crosshair,
            "text" => Self::Text,
            "vertical-text" => Self::VerticalText,
            "alias" => Self::Alias,
            "copy" => Self::Copy,
            "move" => Self::Move,
            "no-drop" => Self::NoDrop,
            "not-allowed" => Self::NotAllowed,
            "grab" => Self::Grab,
            "grabbing" => Self::Grabbing,
            "all-scroll" => Self::AllScroll,
            "col-resize" => Self::ColResize,
            "row-resize" => Self::RowResize,
            "n-resize" => Self::NResize,
            "e-resize" => Self::EResize,
            "s-resize" => Self::SResize,
            "w-resize" => Self::WResize,
            "ne-resize" => Self::NeResize,
            "nw-resize" => Self::NwResize,
            "se-resize" => Self::SeResize,
            "sw-resize" => Self::SwResize,
            "ew-resize" => Self::EwResize,
            "ns-resize" => Self::NsResize,
            "nesw-resize" => Self::NeswResize,
            "nwse-resize" => Self::NwseResize,
            "zoom-in" => Self::ZoomIn,
            "zoom-out" => Self::ZoomOut,

            // xterm/foot
            "left_ptr" => Self::Default,
            "question_arrow" => Self::Help,
            "hand" => Self::Pointer,
            "left_ptr_watch" => Self::Progress,
            "watch" => Self::Wait,
            "cross" => Self::Crosshair,
            "xterm" => Self::Text,
            "dnd-link" => Self::Alias,
            "dnd-copy" => Self::Copy,
            "dnd-move" => Self::Move,
            "dnd-no-drop" => Self::NoDrop,
            "crossed_circle" => Self::NotAllowed,
            "hand1" => Self::Grab,
            "right_side" => Self::EResize,
            "top_side" => Self::NResize,
            "top_right_corner" => Self::NeResize,
            "top_left_corner" => Self::NwResize,
            "bottom_side" => Self::SResize,
            "bottom_right_corner" => Self::SeResize,
            "bottom_left_corner" => Self::SwResize,
            "left_side" => Self::WResize,
            "fleur" => Self::AllScroll,

            _ => return None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_shape_from_string() {
        assert_eq!(Some(Shape::Default), Shape::from_string("default"));
    }
}
