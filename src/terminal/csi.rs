//! CSI command parameter types.
//!
//! This is a port of `src/terminal/csi.zig`.
//!
//! # Divergence from Ghostty
//!
//! - All enums are plain fieldless Rust enums with an explicit `repr`. Values
//!   that Ghostty leaves non-exhaustive get an [`EraseLine::Other`] or
//!   [`TabClear::Other`] catch-all variant instead of `_`. A fieldless Rust
//!   enum cannot carry the original integer, so every unrecognized value
//!   collapses into that variant.
//! - [`TitlePushPop::Op`] is nested in Zig; Rust has no nested type
//!   declarations, so it is flattened to [`TitlePushPopOp`].
//! - The `lib.Enum` generated names are converted to Rust's CamelCase
//!   variants. The backing integer values are unchanged.

/// Modes for the ED CSI command.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EraseDisplay {
    Below = 0,
    Above = 1,
    Complete = 2,
    Scrollback = 3,

    /// This is an extension added by Kitty to move the viewport into the
    /// scrollback and then erase the display.
    ScrollComplete = 22,
}

/// Modes for the EL CSI command.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EraseLine {
    Right = 0,
    Left = 1,
    Complete = 2,
    RightUnlessPendingWrap = 4,

    /// Any value not listed above. The inputs are user-generated; Ghostty's
    /// enum is non-exhaustive so converting one never fails.
    Other = 255,
}

/// Modes for the TBC (tab clear) command.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TabClear {
    Current = 0,
    All = 3,

    /// Any value not listed above. The inputs are user-generated; Ghostty's
    /// enum is non-exhaustive so converting one never fails.
    Other = 255,
}

/// Style formats for terminal size reports.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SizeReportStyle {
    // XTWINOPS
    Csi14T = 0,
    Csi16T = 1,
    Csi18T = 2,
    Csi19T = 3,
    Csi21T = 4,
}

/// XTWINOPS CSI 22/23
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TitlePushPop {
    pub op: TitlePushPopOp,
    pub index: u16,
}

/// The operation of a [`TitlePushPop`].
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TitlePushPopOp {
    Push,
    Pop,
}
