//! ANSI control types shared by the terminal implementation.
//!
//! This is a port of `src/terminal/ansi.zig`.
//!
//! # Divergence from Ghostty
//!
//! Zig's non-exhaustive enums can hold any integer. The types that have that
//! property ([`C0`], [`RenditionAspect`], and [`StatusLineType`]) are newtypes
//! over the backing integer with associated constants, so unknown values are
//! preserved rather than lost. The exhaustive `lib.Enum` types are plain Rust
//! enums.

/// C0 (7-bit) control characters from ANSI.
///
/// This is not complete: control characters are only added as the terminal
/// emulator handles them. Unknown values are preserved in the backing byte.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct C0(pub u8);

impl C0 {
    /// Null.
    pub const NUL: Self = Self(0x00);
    /// Start of heading.
    pub const SOH: Self = Self(0x01);
    /// Start of text.
    pub const STX: Self = Self(0x02);
    /// Enquiry.
    pub const ENQ: Self = Self(0x05);
    /// Bell.
    pub const BEL: Self = Self(0x07);
    /// Backspace.
    pub const BS: Self = Self(0x08);
    /// Horizontal tab.
    pub const HT: Self = Self(0x09);
    /// Line feed.
    pub const LF: Self = Self(0x0A);
    /// Vertical tab.
    pub const VT: Self = Self(0x0B);
    /// Form feed.
    pub const FF: Self = Self(0x0C);
    /// Carriage return.
    pub const CR: Self = Self(0x0D);
    /// Shift out.
    pub const SO: Self = Self(0x0E);
    /// Shift in.
    pub const SI: Self = Self(0x0F);
}

/// The SGR rendition aspects that can be set, sometimes known as attributes.
///
/// The value corresponds to the parameter value for the SGR command
/// (`ESC [ m`). Unknown values are preserved in the backing integer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RenditionAspect(pub u16);

impl RenditionAspect {
    pub const DEFAULT: Self = Self(0);
    pub const BOLD: Self = Self(1);
    pub const DEFAULT_FG: Self = Self(39);
    pub const DEFAULT_BG: Self = Self(49);
}

/// Possible cursor styles (`ESC [ q`).
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CursorStyle {
    Default = 0,
    BlinkingBlock = 1,
    SteadyBlock = 2,
    BlinkingUnderline = 3,
    SteadyUnderline = 4,
    BlinkingBar = 5,
    SteadyBar = 6,
}

/// The status line type for DECSSDT.
///
/// Unknown values are preserved in the backing integer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct StatusLineType(pub u16);

impl StatusLineType {
    pub const NONE: Self = Self(0);
    pub const INDICATOR: Self = Self(1);
    pub const HOST_WRITABLE: Self = Self(2);
}

/// The display to target for status updates (DECSASD).
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StatusDisplay {
    Main = 0,
    StatusLine = 1,
}

/// The possible modify-key formats for `ESC [ > {a};{b} m`.
///
/// This is not complete; more formats are added as they are supported.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ModifyKeyFormat {
    Legacy = 0,
    CursorKeys = 1,
    FunctionKeys = 2,
    OtherKeysNone = 3,
    OtherKeysNumericExcept = 4,
    OtherKeysNumeric = 5,
}

/// The protection modes that can be set for the terminal.
///
/// See DECSCA and `ESC V`, `W`.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProtectedMode {
    Off = 0,
    /// `ESC V`, `W`.
    Iso = 1,
    /// `CSI Ps " q`.
    Dec = 2,
}
