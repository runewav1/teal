//! Cursor styles.
//!
//! This is a port of `src/terminal/cursor.zig`.
//!
//! # Divergence from Ghostty
//!
//! The enum uses an explicit `u8` representation where Ghostty uses the
//! smallest Zig integer type; the discriminants are unchanged.

/// The visual style of the cursor. Whether or not it blinks
/// is determined by mode 12 (modes.zig). This mode is synchronized
/// with CSI q, the same as xterm.
///
/// Bar, block, and underline correspond to DECSCUSR 5/6, 1/2, and 3/4.
/// Hollow block is Ghostty-specific and is reported as DECSCUSR 1 or 2.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Style {
    /// DECSCUSR 5, 6
    Bar = 0,

    /// DECSCUSR 1, 2
    Block = 1,

    /// DECSCUSR 3, 4
    Underline = 2,

    /// Hollow block cursor. This is a block cursor with the center empty.
    /// Reported as DECSCUSR 1 or 2 (block).
    ///
    /// This style is not known by DECSCUSR and is custom implemented in
    /// Ghostty.
    BlockHollow = 3,
}
