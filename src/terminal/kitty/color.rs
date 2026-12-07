//! Kitty color protocol types.
//!
//! This is a port of `src/terminal/kitty/color.zig`.
//!
//! # Divergence from Ghostty
//!
//! [`OSC`] and [`Kind`] own their data; Zig's `OSC` holds an `ArrayList` tied
//! to an allocator and requires `deinit`, while the Rust value releases its
//! memory on drop.

use crate::terminal::color::RGB;
use crate::terminal::osc::Terminator;

/// The Kitty color protocol (OSC 21) payload.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct OSC {
    /// The list of requests in this sequence.
    pub list: Vec<Request>,

    /// We must reply with the same string terminator (ST) as used in the
    /// request.
    pub terminator: Terminator,
}

/// A single request in an OSC 21 sequence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    Query(Kind),
    Set { key: Kind, color: RGB },
    Reset(Kind),
    Dynamic(Kind),
    Unknown(Vec<u8>),
}

impl Request {
    /// Return the wire name of a field that has no implementation in Teal.
    pub(crate) fn unknown_name(&self) -> Option<&[u8]> {
        let key = match self {
            Self::Unknown(name) => return Some(name),
            Self::Set { key, .. } | Self::Query(key) | Self::Reset(key) | Self::Dynamic(key) => {
                *key
            }
        };
        match key {
            Kind::Special(special) if !key.has_terminal_query_color() => Some(special.name()),
            _ => None,
        }
    }
}

/// A special color understood by the Kitty color protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Special {
    Foreground,
    Background,
    SelectionForeground,
    SelectionBackground,
    Cursor,
    CursorText,
    VisualBell,
    SecondTransparentBackground,
}

impl Special {
    const ALL: [Self; 8] = [
        Self::Foreground,
        Self::Background,
        Self::SelectionForeground,
        Self::SelectionBackground,
        Self::Cursor,
        Self::CursorText,
        Self::VisualBell,
        Self::SecondTransparentBackground,
    ];

    /// Parse a special color name.
    pub fn parse(value: &[u8]) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|special| special.name() == value)
    }

    /// The protocol name of this special color.
    pub const fn name(self) -> &'static [u8] {
        match self {
            Self::Foreground => b"foreground",
            Self::Background => b"background",
            Self::SelectionForeground => b"selection_foreground",
            Self::SelectionBackground => b"selection_background",
            Self::Cursor => b"cursor",
            Self::CursorText => b"cursor_text",
            Self::VisualBell => b"visual_bell",
            Self::SecondTransparentBackground => b"second_transparent_background",
        }
    }
}

/// A color key in the Kitty color protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    Palette(u8),
    Special(Special),
}

impl Kind {
    /// The largest number of distinct keys, used to bound a request list.
    pub const MAX: usize = u8::MAX as usize + 1 + Special::ALL.len();

    /// Parse a key from its protocol representation.
    pub fn parse(key: &[u8]) -> Option<Self> {
        if let Some(special) = Special::parse(key) {
            return Some(Self::Special(special));
        }
        let value = crate::terminal::osc::parse_uint(key, 10)?;
        Some(Self::Palette(u8::try_from(value).ok()?))
    }

    /// Returns true when a terminal has built-in state for this key.
    ///
    /// Unsupported special colors may still be valid Kitty protocol keys, but
    /// Teal cannot report them because Terminal does not store them.
    pub const fn has_terminal_query_color(self) -> bool {
        match self {
            Self::Palette(_) => true,
            Self::Special(special) => matches!(
                special,
                Special::Foreground
                    | Special::Background
                    | Special::Cursor
                    | Special::CursorText
                    | Special::SelectionForeground
                    | Special::SelectionBackground
            ),
        }
    }

    /// Format this key the way the protocol does.
    pub fn write_string(&self, out: &mut String) {
        use std::fmt::Write;
        match self {
            Self::Palette(p) => {
                let _ = write!(out, "{p}");
            }
            Self::Special(s) => {
                out.push_str(&String::from_utf8_lossy(s.name()));
            }
        }
    }
}

impl std::fmt::Display for Kind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Palette(p) => write!(f, "{p}"),
            Self::Special(s) => f.write_str(&String::from_utf8_lossy(s.name())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn color_indexes_reject_digit_separators() {
        assert_eq!(Kind::parse(b"1_0"), None);
        assert_eq!(Kind::parse(b"10"), Some(Kind::Palette(10)));
        assert_eq!(
            Kind::parse(b"selection_foreground"),
            Some(Kind::Special(Special::SelectionForeground))
        );
    }

    #[test]
    fn color_protocol_kind_string() {
        assert_eq!(Kind::Special(Special::Foreground).to_string(), "foreground");
        assert_eq!(Kind::Palette(42).to_string(), "42");

        assert!(Kind::Palette(42).has_terminal_query_color());
        assert!(Kind::Special(Special::Foreground).has_terminal_query_color());
        assert!(Kind::Special(Special::SelectionBackground).has_terminal_query_color());
        assert!(!Kind::Special(Special::VisualBell).has_terminal_query_color());
    }
}
