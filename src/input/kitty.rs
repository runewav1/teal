//! Kitty keyboard protocol keymap.
//!
//! This is a port of `src/input/kitty.zig`.
//!
//! # Divergence from Ghostty
//!
//! - Zig's `u21` is represented as a `u32`, since Rust has no 21-bit integer
//!   type. Every upstream value fits comfortably in the copied table.
//! - The upstream `Entry.final` field is kept under its original name using a
//!   raw identifier (`r#final`) because `final` is a Rust keyword.
//! - Ghostty converts `raw_entries` into `entries` at comptime. Rust evaluates
//!   the equivalent const block once at compile time, producing [`ENTRIES`].
//! - The lookup helper [`entry`] is provided because the table is small
//!   enough for a linear search, exactly as the upstream comment recommends.
//! - The libghostty C ABI and GObject helpers are not involved, so no C
//!   integer types are used.

use crate::input::key::Key;

/// A single entry in the kitty keymap data. There are only ~100 entries so
/// the recommendation is to just use a linear search to find the entry for a
/// given key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Entry {
    pub key: Key,
    pub code: u32,
    pub r#final: u8,
    pub modifier: bool,
}

/// Raw entry is the tuple form of an entry for easy human management. This
/// should never be used in a real program, so it is not public. For real
/// programs, use [`ENTRIES`], which has properly typed, structured data.
#[derive(Debug, Clone, Copy)]
struct RawEntry(Key, u32, u8, bool);

/// The raw data for how to map keys to Kitty data. Based on the information:
/// <https://sw.kovidgoyal.net/kitty/keyboard-protocol/#functional-key-definitions>
/// And the exact table is ported from Foot:
/// <https://codeberg.org/dnkl/foot/src/branch/master/kitty-keymap.h>
///
/// Note that we currently don't support all the same keysyms as Kitty, but we
/// can add them as we add support.
///
/// These are stored in order of the above Kitty link, so it is easy to find
/// the entry for a given key.
const RAW_ENTRIES: &[RawEntry] = &[
    RawEntry(Key::Escape, 27, b'u', false),
    RawEntry(Key::Enter, 13, b'u', false),
    RawEntry(Key::Tab, 9, b'u', false),
    RawEntry(Key::Backspace, 127, b'u', false),
    RawEntry(Key::Insert, 2, b'~', false),
    RawEntry(Key::Delete, 3, b'~', false),
    RawEntry(Key::ArrowLeft, 1, b'D', false),
    RawEntry(Key::ArrowRight, 1, b'C', false),
    RawEntry(Key::ArrowUp, 1, b'A', false),
    RawEntry(Key::ArrowDown, 1, b'B', false),
    RawEntry(Key::PageUp, 5, b'~', false),
    RawEntry(Key::PageDown, 6, b'~', false),
    RawEntry(Key::Home, 1, b'H', false),
    RawEntry(Key::End, 1, b'F', false),
    RawEntry(Key::CapsLock, 57358, b'u', true),
    RawEntry(Key::ScrollLock, 57359, b'u', false),
    RawEntry(Key::NumLock, 57360, b'u', true),
    RawEntry(Key::PrintScreen, 57361, b'u', false),
    RawEntry(Key::Pause, 57362, b'u', false),
    RawEntry(Key::F1, 1, b'P', false),
    RawEntry(Key::F2, 1, b'Q', false),
    RawEntry(Key::F3, 13, b'~', false),
    RawEntry(Key::F4, 1, b'S', false),
    RawEntry(Key::F5, 15, b'~', false),
    RawEntry(Key::F6, 17, b'~', false),
    RawEntry(Key::F7, 18, b'~', false),
    RawEntry(Key::F8, 19, b'~', false),
    RawEntry(Key::F9, 20, b'~', false),
    RawEntry(Key::F10, 21, b'~', false),
    RawEntry(Key::F11, 23, b'~', false),
    RawEntry(Key::F12, 24, b'~', false),
    RawEntry(Key::F13, 57376, b'u', false),
    RawEntry(Key::F14, 57377, b'u', false),
    RawEntry(Key::F15, 57378, b'u', false),
    RawEntry(Key::F16, 57379, b'u', false),
    RawEntry(Key::F17, 57380, b'u', false),
    RawEntry(Key::F18, 57381, b'u', false),
    RawEntry(Key::F19, 57382, b'u', false),
    RawEntry(Key::F20, 57383, b'u', false),
    RawEntry(Key::F21, 57384, b'u', false),
    RawEntry(Key::F22, 57385, b'u', false),
    RawEntry(Key::F23, 57386, b'u', false),
    RawEntry(Key::F24, 57387, b'u', false),
    RawEntry(Key::F25, 57388, b'u', false),
    RawEntry(Key::Numpad0, 57399, b'u', false),
    RawEntry(Key::Numpad1, 57400, b'u', false),
    RawEntry(Key::Numpad2, 57401, b'u', false),
    RawEntry(Key::Numpad3, 57402, b'u', false),
    RawEntry(Key::Numpad4, 57403, b'u', false),
    RawEntry(Key::Numpad5, 57404, b'u', false),
    RawEntry(Key::Numpad6, 57405, b'u', false),
    RawEntry(Key::Numpad7, 57406, b'u', false),
    RawEntry(Key::Numpad8, 57407, b'u', false),
    RawEntry(Key::Numpad9, 57408, b'u', false),
    RawEntry(Key::NumpadDecimal, 57409, b'u', false),
    RawEntry(Key::NumpadDivide, 57410, b'u', false),
    RawEntry(Key::NumpadMultiply, 57411, b'u', false),
    RawEntry(Key::NumpadSubtract, 57412, b'u', false),
    RawEntry(Key::NumpadAdd, 57413, b'u', false),
    RawEntry(Key::NumpadEnter, 57414, b'u', false),
    RawEntry(Key::NumpadEqual, 57415, b'u', false),
    RawEntry(Key::NumpadSeparator, 57416, b'u', false),
    RawEntry(Key::NumpadLeft, 57417, b'u', false),
    RawEntry(Key::NumpadRight, 57418, b'u', false),
    RawEntry(Key::NumpadUp, 57419, b'u', false),
    RawEntry(Key::NumpadDown, 57420, b'u', false),
    RawEntry(Key::NumpadPageUp, 57421, b'u', false),
    RawEntry(Key::NumpadPageDown, 57422, b'u', false),
    RawEntry(Key::NumpadHome, 57423, b'u', false),
    RawEntry(Key::NumpadEnd, 57424, b'u', false),
    RawEntry(Key::NumpadInsert, 57425, b'u', false),
    RawEntry(Key::NumpadDelete, 57426, b'u', false),
    RawEntry(Key::NumpadBegin, 57427, b'u', false),
    RawEntry(Key::ShiftLeft, 57441, b'u', true),
    RawEntry(Key::ShiftRight, 57447, b'u', true),
    RawEntry(Key::ControlLeft, 57442, b'u', true),
    RawEntry(Key::ControlRight, 57448, b'u', true),
    RawEntry(Key::MetaLeft, 57444, b'u', true),
    RawEntry(Key::MetaRight, 57450, b'u', true),
    RawEntry(Key::AltLeft, 57443, b'u', true),
    RawEntry(Key::AltRight, 57449, b'u', true),
];

/// The number of entries in the keymap.
const ENTRY_COUNT: usize = RAW_ENTRIES.len();

/// The full list of entries for the current platform.
const ENTRY_TABLE: [Entry; ENTRY_COUNT] = {
    let first = RAW_ENTRIES[0];
    let mut result = [Entry {
        key: first.0,
        code: first.1,
        r#final: first.2,
        modifier: first.3,
    }; ENTRY_COUNT];

    let mut i = 0;
    while i < ENTRY_COUNT {
        let raw = RAW_ENTRIES[i];
        result[i] = Entry {
            key: raw.0,
            code: raw.1,
            r#final: raw.2,
            modifier: raw.3,
        };
        i += 1;
    }

    result
};

/// The full list of entries for the current platform.
pub const ENTRIES: &[Entry] = &ENTRY_TABLE;

/// Return the entry for a key, if the keymap has one.
///
/// The table is small, so a linear search is intentional.
pub fn entry(key: Key) -> Option<&'static Entry> {
    ENTRIES.iter().find(|entry| entry.key == key)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entries() {
        // Upstream uses this test only to force comptime evaluation of
        // `entries`. Rust evaluates the const table unconditionally, so the
        // equivalent check is that every raw entry became a structured entry.
        assert_eq!(RAW_ENTRIES.len(), ENTRIES.len());
    }
}
