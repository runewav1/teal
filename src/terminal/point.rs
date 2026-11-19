//! Terminal points and coordinates.
//!
//! This is a port of `src/terminal/point.zig`.
//!
//! # Divergence from Ghostty
//!
//! [`Point`] is a native Rust enum that carries its [`Coordinate`] in each
//! variant rather than a Zig tagged union. [`Tag`] is kept as a separate enum
//! so callers can describe a reference location independently of a
//! coordinate, and [`Point::tag`] recovers the tag of a point.
//!
//! The libghostty C ABI types (`Point.C`, `Point.CValue`, `cval`) and
//! `Point.fromC` are not ported; they belong to the C bindings layer.
//!
//! Enum discriminants use an explicit `u8` representation where Ghostty uses
//! the smallest Zig integer type; the values are unchanged.

use super::size;

/// The possible reference locations for a point. When someone says "(42, 80)"
/// in the context of a terminal, that could mean multiple things: it is in the
/// current visible viewport? the current active area of the screen where the
/// cursor is? the entire scrollback history? etc.
///
/// This tag is used to differentiate those cases.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Tag {
    /// Top-left is part of the active area where a running program can
    /// jump the cursor and make changes. The active area is the "editable"
    /// part of the screen.
    ///
    /// The bottom-right of the active tag differs from all other tags
    /// because it includes the full height (rows) of the screen, including
    /// rows that may not be written yet. This is required because the active
    /// area is fully "addressable" by the running program (see below) whereas
    /// the other tags are used primarily for reading/modifying past-written
    /// data so they can't address unwritten rows.
    ///
    /// Note for those less familiar with terminal functionality: there
    /// are escape sequences to move the cursor to any position on
    /// the screen, but it is limited to the size of the viewport and
    /// the bottommost part of the screen. Terminal programs can't --
    /// with sequences at the time of writing this comment -- modify
    /// anything in the scrollback, visible viewport (if it differs
    /// from the active area), etc.
    Active = 0,

    /// Top-left is the visible viewport. This means that if the user
    /// has scrolled in any direction, top-left changes. The bottom-right
    /// is the last written row from the top-left.
    Viewport = 1,

    /// Top-left is the furthest back in the scrollback history
    /// supported by the screen and the bottom-right is the bottom-right
    /// of the last written row. Note this last point is important: the
    /// bottom right is NOT necessarily the same as "active" because
    /// "active" always allows referencing the full rows tall of the
    /// screen whereas "screen" only contains written rows.
    Screen = 2,

    /// The top-left is the same as "screen" but the bottom-right is
    /// the line just before the top of "active". This contains only
    /// the scrollback history.
    History = 3,
}

/// An x/y point in the terminal for some definition of location (tag).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Point {
    /// A point in the active area.
    Active(Coordinate),

    /// A point in the visible viewport.
    Viewport(Coordinate),

    /// A point in the scrollback screen.
    Screen(Coordinate),

    /// A point in the scrollback history.
    History(Coordinate),
}

impl Point {
    /// The coordinate regardless of the point's reference location.
    pub const fn coord(self) -> Coordinate {
        match self {
            Self::Active(v) | Self::Viewport(v) | Self::Screen(v) | Self::History(v) => v,
        }
    }

    /// The reference location for this point.
    pub const fn tag(self) -> Tag {
        match self {
            Self::Active(_) => Tag::Active,
            Self::Viewport(_) => Tag::Viewport,
            Self::Screen(_) => Tag::Screen,
            Self::History(_) => Tag::History,
        }
    }
}

/// An x/y coordinate in the terminal.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Coordinate {
    /// x can use size.CellCountInt because the number of columns
    /// can't ever be more than a valid number of columns in a Page.
    pub x: size::CellCountInt,

    /// y does not use size.CellCountInt because certain coordinate
    /// usage such as screen/history can have more rows than are possible
    /// in a single page.
    pub y: u32,
}

impl Coordinate {
    /// Initialize a coordinate.
    pub const fn new(x: size::CellCountInt, y: u32) -> Self {
        Self { x, y }
    }

    /// True if the coordinates are equal.
    pub const fn eql(self, other: Coordinate) -> bool {
        self.x == other.x && self.y == other.y
    }
}
