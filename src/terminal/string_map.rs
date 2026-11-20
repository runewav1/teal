//! A formatted string with a per-byte mapping back to screen pins.
//!
//! This is a port of `src/terminal/StringMap.zig`.
//!
//! # Divergence from Ghostty
//!
//! Ghostty's `StringMap` exposes a regular-expression `searchIterator` when
//! built with Oniguruma support. This port has no regex dependency, so the
//! search iterator is not ported. The text and pin mapping, which are the
//! parts used by selection strings, are fully preserved.

use super::formatter::PinMap;

/// A string along with the mapping of each individual byte in the string to
/// a point in the screen.
#[derive(Debug, Clone, Default)]
pub struct StringMap {
    /// The formatted text.
    pub string: String,

    /// Mapping of string byte offsets to pins.
    pub map: PinMap,
}

impl StringMap {
    /// Release the map. Owned Rust values are released on drop.
    pub fn deinit(self) {}
}
