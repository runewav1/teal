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
pub fn event_sends_motion(event: Event) -> bool {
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
    pub fn from_string(v: &str) -> Option<Shape> {
        Some(match v {
            // W3C
            "default" => Shape::Default,
            "context-menu" => Shape::ContextMenu,
            "help" => Shape::Help,
            "pointer" => Shape::Pointer,
            "progress" => Shape::Progress,
            "wait" => Shape::Wait,
            "cell" => Shape::Cell,
            "crosshair" => Shape::Crosshair,
            "text" => Shape::Text,
            "vertical-text" => Shape::VerticalText,
            "alias" => Shape::Alias,
            "copy" => Shape::Copy,
            "move" => Shape::Move,
            "no-drop" => Shape::NoDrop,
            "not-allowed" => Shape::NotAllowed,
            "grab" => Shape::Grab,
            "grabbing" => Shape::Grabbing,
            "all-scroll" => Shape::AllScroll,
            "col-resize" => Shape::ColResize,
            "row-resize" => Shape::RowResize,
            "n-resize" => Shape::NResize,
            "e-resize" => Shape::EResize,
            "s-resize" => Shape::SResize,
            "w-resize" => Shape::WResize,
            "ne-resize" => Shape::NeResize,
            "nw-resize" => Shape::NwResize,
            "se-resize" => Shape::SeResize,
            "sw-resize" => Shape::SwResize,
            "ew-resize" => Shape::EwResize,
            "ns-resize" => Shape::NsResize,
            "nesw-resize" => Shape::NeswResize,
            "nwse-resize" => Shape::NwseResize,
            "zoom-in" => Shape::ZoomIn,
            "zoom-out" => Shape::ZoomOut,

            // xterm/foot
            "left_ptr" => Shape::Default,
            "question_arrow" => Shape::Help,
            "hand" => Shape::Pointer,
            "left_ptr_watch" => Shape::Progress,
            "watch" => Shape::Wait,
            "cross" => Shape::Crosshair,
            "xterm" => Shape::Text,
            "dnd-link" => Shape::Alias,
            "dnd-copy" => Shape::Copy,
            "dnd-move" => Shape::Move,
            "dnd-no-drop" => Shape::NoDrop,
            "crossed_circle" => Shape::NotAllowed,
            "hand1" => Shape::Grab,
            "right_side" => Shape::EResize,
            "top_side" => Shape::NResize,
            "top_right_corner" => Shape::NeResize,
            "top_left_corner" => Shape::NwResize,
            "bottom_side" => Shape::SResize,
            "bottom_right_corner" => Shape::SeResize,
            "bottom_left_corner" => Shape::SwResize,
            "left_side" => Shape::WResize,
            "fleur" => Shape::AllScroll,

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
