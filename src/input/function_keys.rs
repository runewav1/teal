//! PC-style function key sequences.
//!
//! This is a port of `src/input/function_keys.zig`. The table lists the
//! "PC style function keys" that xterm supports for the legacy keyboard
//! protocols. These always take priority because even the most modern keyboard
//! protocols remain backwards compatible with these sequences.
//!
//! The upstream table is based on a variety of sources cross-referenced but
//! mostly on foot's `keymap.h`: https://codeberg.org/dnkl/foot/src/branch/master/keymap.h
//!
//! # Divergence from Ghostty
//!
//! Zig uses `std.EnumArray(key.Key, []const Entry)` and builds the table at
//! comptime, with `std.fmt.comptimePrint` generating the `pcStyle` entries.
//! Rust cannot format strings at comptime and cannot index an array by an enum
//! without a representation guarantee, so the table is built once on first use
//! behind a `OnceLock` and looked up with [`entries`]. Generated sequences are
//! leaked into `'static` storage while the table is built, which is safe for a
//! process-lifetime table and keeps [`Entry`] `Copy`.
//!
//! Zig's `Entry.sequence` is `[]const u8`; here it is `&'static [u8]`, since
//! the encoder ultimately writes bytes to the PTY. `sequence_decbkm` follows
//! the same change.
//!
//! [`find`] returns the matching [`Entry`] rather than the sequence directly.
//! [`find_sequence`] applies the DECBKM sequence selection exactly as the
//! upstream caller does, so either shape is available to the encoder.
//!
//! The upstream test asserts every sequence fits in `termio`'s small write
//! buffer (`Message.WriteReq.Small.Max`, 38 bytes). The terminal layer is a
//! sibling module, so the test below restates that limit locally instead of
//! importing `termio`.

use std::sync::OnceLock;

use crate::input::key::Key;
use crate::input::key_mods::Mods;

/// Cursor key mode required by an entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CursorMode {
    Any,
    Normal,
    Application,
}

/// Keypad mode required by an entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KeypadMode {
    Any,
    Normal,
    Application,
}

/// The "modify other keys" setting required by an entry.
///
/// This is deliberately a three-state value: we only change behavior for
/// `set_other`, which is `ESC [ > 4 ; 2 m`. `Any` means we do not care, `Set`
/// means modify keys must be set except for "other keys" mode, and `SetOther`
/// means modify keys must be set to "other keys" mode.
///
/// See: https://invisible-island.net/xterm/modified-keys.html
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ModifyKeys {
    Any,
    Set,
    SetOther,
}

/// A single entry in the table of keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Entry {
    /// The exact set of modifiers that must be active for this entry to match.
    /// If `mods_empty_is_any` is true then empty mods means any set of mods can
    /// match. Otherwise, empty mods means no mods must be active.
    pub mods: Mods,
    pub mods_empty_is_any: bool,

    /// The state required for cursor/keypad mode.
    pub cursor: CursorMode,
    pub keypad: KeypadMode,

    /// Whether or not this entry should be used.
    pub modify_other_keys: ModifyKeys,

    /// The sequence to send to the pty if this entry matches.
    pub sequence: &'static [u8],

    /// Sequence to send to the PTY if DECBKM is set.
    pub sequence_decbkm: Option<&'static [u8]>,
}

/// An empty entry with all-default modes, used to keep the table literals
/// focused on the fields that differ from the upstream defaults.
fn empty_entry() -> Entry {
    Entry {
        mods: Mods::default(),
        mods_empty_is_any: true,
        cursor: CursorMode::Any,
        keypad: KeypadMode::Any,
        modify_other_keys: ModifyKeys::Any,
        sequence: b"",
        sequence_decbkm: None,
    }
}

/// Builds binding-only modifiers, matching the subset used by the upstream
/// function key table. Lock keys and side bits are never set here.
fn bm(shift: bool, ctrl: bool, alt: bool, super_key: bool) -> Mods {
    Mods {
        shift,
        ctrl,
        alt,
        super_key,
        ..Mods::default()
    }
}

/// Moves a generated string into `'static` storage.
///
/// The keys table is built exactly once and lives for the process lifetime, so
/// the allocation is intentionally not reclaimed.
fn static_bytes(value: String) -> &'static [u8] {
    Box::leak(value.into_bytes().into_boxed_slice())
}

/// The list of modifier combinations for modify other key sequences.
/// The mode value is index + 2.
///
/// This is a function rather than a `const` because [`Mods`] exposes no const
/// bitmask operators; the array is built once and cached in a `OnceLock`.
pub fn modifiers() -> &'static [Mods; 15] {
    static MODIFIERS: OnceLock<[Mods; 15]> = OnceLock::new();
    MODIFIERS.get_or_init(|| {
        [
            bm(true, false, false, false),
            bm(false, false, true, false),
            bm(true, false, true, false),
            bm(false, true, false, false),
            bm(true, true, false, false),
            bm(false, true, true, false),
            bm(true, true, true, false),
            bm(false, false, false, true),
            bm(true, false, false, true),
            bm(false, false, true, true),
            bm(true, false, true, true),
            bm(false, true, false, true),
            bm(true, true, false, true),
            bm(false, true, true, true),
            bm(true, true, true, true),
        ]
    })
}

/// Builds a set of PC-style function key entries using the given format.
///
/// The format must have exactly one `{}` hole for the modifier code. The
/// upstream comptime function loops over [`modifiers`] with codes 2 through 16.
fn pc_style(fmt: &str) -> Vec<Entry> {
    modifiers()
        .iter()
        .enumerate()
        .map(|(i, &mods)| Entry {
            mods,
            sequence: static_bytes(fmt.replace("{}", &(i + 2).to_string())),
            ..empty_entry()
        })
        .collect()
}

/// Builds entries that are dependent on cursor key settings.
fn cursor_key(normal: &str, application: &str) -> Vec<Entry> {
    vec![
        Entry {
            cursor: CursorMode::Normal,
            sequence: static_bytes(normal.to_owned()),
            ..empty_entry()
        },
        Entry {
            cursor: CursorMode::Application,
            sequence: static_bytes(application.to_owned()),
            ..empty_entry()
        },
    ]
}

/// `pcStyle` plus the unmodified cursor-mode entries.
fn pc_style_with_cursor(fmt: &str, normal: &str, application: &str) -> Vec<Entry> {
    let mut result = pc_style(fmt);
    result.extend(cursor_key(normal, application));
    result
}

/// `pcStyle` plus a single entry with no modifiers set.
fn pc_style_with_plain(fmt: &str, plain: &str) -> Vec<Entry> {
    let mut result = pc_style(fmt);
    result.push(Entry {
        sequence: static_bytes(plain.to_owned()),
        ..empty_entry()
    });
    result
}

/// Returns the entries for a keypad key.
///
/// The suffix is the final character of the sent sequence, such as `r` for
/// keypad 2. The order mirrors upstream `kpKeys`: the default application-mode
/// entry, then the PC-style application-mode entries, then the numeric/normal
/// entry.
fn kp_keys(suffix: &str, normal: &str) -> Vec<Entry> {
    let mut result = Vec::with_capacity(modifiers().len() + 2);

    // kpDefault
    result.push(Entry {
        mods_empty_is_any: false,
        keypad: KeypadMode::Application,
        sequence: static_bytes(format!("\x1bO{suffix}")),
        ..empty_entry()
    });

    // pcStyle("\x1bO{}" ++ suffix) with keypad application mode forced.
    for (i, &mods) in modifiers().iter().enumerate() {
        result.push(Entry {
            mods,
            keypad: KeypadMode::Application,
            sequence: static_bytes(format!("\x1bO{}{suffix}", i + 2)),
            ..empty_entry()
        });
    }

    // The normal (numeric) mode entry.
    result.push(Entry {
        keypad: KeypadMode::Normal,
        sequence: static_bytes(normal.to_owned()),
        ..empty_entry()
    });

    result
}

/// This is the table of entries for the PC style function keys as mapped to our
/// set of possible key codes. Not every key has any entries.
fn build_keys() -> Vec<(Key, Vec<Entry>)> {
    let mut keys: Vec<(Key, Vec<Entry>)> = vec![(
        Key::ArrowUp,
        pc_style_with_cursor("\x1b[1;{}A", "\x1b[A", "\x1bOA"),
    )];
    keys.push((
        Key::ArrowDown,
        pc_style_with_cursor("\x1b[1;{}B", "\x1b[B", "\x1bOB"),
    ));
    keys.push((
        Key::ArrowRight,
        pc_style_with_cursor("\x1b[1;{}C", "\x1b[C", "\x1bOC"),
    ));
    keys.push((
        Key::ArrowLeft,
        pc_style_with_cursor("\x1b[1;{}D", "\x1b[D", "\x1bOD"),
    ));
    keys.push((
        Key::Home,
        pc_style_with_cursor("\x1b[1;{}H", "\x1b[H", "\x1bOH"),
    ));
    keys.push((
        Key::End,
        pc_style_with_cursor("\x1b[1;{}F", "\x1b[F", "\x1bOF"),
    ));
    keys.push((Key::Insert, pc_style_with_plain("\x1b[2;{}~", "\x1B[2~")));
    keys.push((Key::Delete, pc_style_with_plain("\x1b[3;{}~", "\x1B[3~")));
    keys.push((Key::PageUp, pc_style_with_plain("\x1b[5;{}~", "\x1B[5~")));
    keys.push((Key::PageDown, pc_style_with_plain("\x1b[6;{}~", "\x1B[6~")));
    keys.push((Key::Help, pc_style_with_plain("\x1b[28;{}~", "\x1B[28~")));
    keys.push((
        Key::ContextMenu,
        pc_style_with_plain("\x1b[29;{}~", "\x1B[29~"),
    ));

    // Function Keys. TODO: f26-f35 once those keys exist in input::key.
    keys.push((Key::F1, pc_style_with_plain("\x1b[1;{}P", "\x1BOP")));
    keys.push((Key::F2, pc_style_with_plain("\x1b[1;{}Q", "\x1BOQ")));
    keys.push((Key::F3, pc_style_with_plain("\x1b[13;{}~", "\x1BOR")));
    keys.push((Key::F4, pc_style_with_plain("\x1b[1;{}S", "\x1BOS")));
    keys.push((Key::F5, pc_style_with_plain("\x1b[15;{}~", "\x1B[15~")));
    keys.push((Key::F6, pc_style_with_plain("\x1b[17;{}~", "\x1B[17~")));
    keys.push((Key::F7, pc_style_with_plain("\x1b[18;{}~", "\x1B[18~")));
    keys.push((Key::F8, pc_style_with_plain("\x1b[19;{}~", "\x1B[19~")));
    keys.push((Key::F9, pc_style_with_plain("\x1b[20;{}~", "\x1B[20~")));
    keys.push((Key::F10, pc_style_with_plain("\x1b[21;{}~", "\x1B[21~")));
    keys.push((Key::F11, pc_style_with_plain("\x1b[23;{}~", "\x1B[23~")));
    keys.push((Key::F12, pc_style_with_plain("\x1b[24;{}~", "\x1B[24~")));
    keys.push((Key::F13, pc_style_with_plain("\x1b[25;{}~", "\x1B[25~")));
    keys.push((Key::F14, pc_style_with_plain("\x1b[26;{}~", "\x1B[26~")));
    keys.push((Key::F15, pc_style_with_plain("\x1b[28;{}~", "\x1B[28~")));
    keys.push((Key::F16, pc_style_with_plain("\x1b[29;{}~", "\x1B[29~")));
    keys.push((Key::F17, pc_style_with_plain("\x1b[31;{}~", "\x1B[31~")));
    keys.push((Key::F18, pc_style_with_plain("\x1b[32;{}~", "\x1B[32~")));
    keys.push((Key::F19, pc_style_with_plain("\x1b[33;{}~", "\x1B[33~")));
    keys.push((Key::F20, pc_style_with_plain("\x1b[34;{}~", "\x1B[34~")));
    keys.push((Key::F21, pc_style_with_plain("\x1b[42;{}~", "\x1B[42~")));
    keys.push((Key::F22, pc_style_with_plain("\x1b[43;{}~", "\x1B[43~")));
    keys.push((Key::F23, pc_style_with_plain("\x1b[44;{}~", "\x1B[44~")));
    keys.push((Key::F24, pc_style_with_plain("\x1b[45;{}~", "\x1B[45~")));
    keys.push((Key::F25, pc_style_with_plain("\x1b[46;{}~", "\x1B[46~")));

    // Keypad keys
    keys.push((Key::Numpad0, kp_keys("p", "0")));
    keys.push((Key::Numpad1, kp_keys("q", "1")));
    keys.push((Key::Numpad2, kp_keys("r", "2")));
    keys.push((Key::Numpad3, kp_keys("s", "3")));
    keys.push((Key::Numpad4, kp_keys("t", "4")));
    keys.push((Key::Numpad5, kp_keys("u", "5")));
    keys.push((Key::Numpad6, kp_keys("v", "6")));
    keys.push((Key::Numpad7, kp_keys("w", "7")));
    keys.push((Key::Numpad8, kp_keys("x", "8")));
    keys.push((Key::Numpad9, kp_keys("y", "9")));
    keys.push((Key::NumpadDecimal, kp_keys("n", ".")));
    keys.push((Key::NumpadDivide, kp_keys("o", "/")));
    keys.push((Key::NumpadMultiply, kp_keys("j", "*")));
    keys.push((Key::NumpadSubtract, kp_keys("m", "-")));
    keys.push((Key::NumpadAdd, kp_keys("k", "+")));
    keys.push((Key::NumpadEnter, kp_keys("M", "\r")));
    keys.push((
        Key::NumpadUp,
        pc_style_with_cursor("\x1b[1;{}A", "\x1b[A", "\x1bOA"),
    ));
    keys.push((
        Key::NumpadDown,
        pc_style_with_cursor("\x1b[1;{}B", "\x1b[B", "\x1bOB"),
    ));
    keys.push((
        Key::NumpadRight,
        pc_style_with_cursor("\x1b[1;{}C", "\x1b[C", "\x1bOC"),
    ));
    keys.push((
        Key::NumpadLeft,
        pc_style_with_cursor("\x1b[1;{}D", "\x1b[D", "\x1bOD"),
    ));
    keys.push((
        Key::NumpadBegin,
        pc_style_with_cursor("\x1b[1;{}E", "\x1b[E", "\x1bOE"),
    ));
    keys.push((
        Key::NumpadHome,
        pc_style_with_cursor("\x1b[1;{}H", "\x1b[H", "\x1bOH"),
    ));
    keys.push((
        Key::NumpadEnd,
        pc_style_with_cursor("\x1b[1;{}F", "\x1b[F", "\x1bOF"),
    ));
    keys.push((
        Key::NumpadInsert,
        pc_style_with_plain("\x1b[2;{}~", "\x1B[2~"),
    ));
    keys.push((
        Key::NumpadDelete,
        pc_style_with_plain("\x1b[3;{}~", "\x1B[3~"),
    ));
    keys.push((
        Key::NumpadPageUp,
        pc_style_with_plain("\x1b[5;{}~", "\x1B[5~"),
    ));
    keys.push((
        Key::NumpadPageDown,
        pc_style_with_plain("\x1b[6;{}~", "\x1B[6~"),
    ));

    keys.push((
        Key::Backspace,
        vec![
            // Modify Keys Normal
            Entry {
                mods: bm(true, false, false, false),
                modify_other_keys: ModifyKeys::Set,
                sequence: b"\x7f",
                ..empty_entry()
            },
            Entry {
                mods: bm(false, false, true, false),
                modify_other_keys: ModifyKeys::Set,
                sequence: b"\x1b\x7f",
                ..empty_entry()
            },
            Entry {
                mods: bm(true, false, true, false),
                modify_other_keys: ModifyKeys::Set,
                sequence: b"\x1b\x7f",
                ..empty_entry()
            },
            Entry {
                mods: bm(true, true, false, false),
                modify_other_keys: ModifyKeys::Set,
                sequence: b"\x08",
                ..empty_entry()
            },
            Entry {
                mods: bm(false, true, true, false),
                modify_other_keys: ModifyKeys::Set,
                sequence: b"\x1b\x08",
                ..empty_entry()
            },
            Entry {
                mods: bm(true, true, true, false),
                modify_other_keys: ModifyKeys::Set,
                sequence: b"\x1b\x08",
                ..empty_entry()
            },
            Entry {
                mods: bm(false, false, false, true),
                modify_other_keys: ModifyKeys::Set,
                sequence: b"\x7f",
                ..empty_entry()
            },
            Entry {
                mods: bm(true, false, false, true),
                modify_other_keys: ModifyKeys::Set,
                sequence: b"\x7f",
                ..empty_entry()
            },
            Entry {
                mods: bm(false, false, true, true),
                modify_other_keys: ModifyKeys::Set,
                sequence: b"\x1b\x7f",
                ..empty_entry()
            },
            Entry {
                mods: bm(true, false, true, true),
                modify_other_keys: ModifyKeys::Set,
                sequence: b"\x1b\x7f",
                ..empty_entry()
            },
            Entry {
                mods: bm(false, true, false, true),
                modify_other_keys: ModifyKeys::Set,
                sequence: b"\x08",
                ..empty_entry()
            },
            Entry {
                mods: bm(true, true, false, true),
                modify_other_keys: ModifyKeys::Set,
                sequence: b"\x08",
                ..empty_entry()
            },
            Entry {
                mods: bm(false, true, true, true),
                modify_other_keys: ModifyKeys::Set,
                sequence: b"\x1b\x08",
                ..empty_entry()
            },
            Entry {
                mods: bm(true, true, true, true),
                modify_other_keys: ModifyKeys::Set,
                sequence: b"\x1b\x08",
                ..empty_entry()
            },
            // Modify Keys Other
            Entry {
                mods: bm(true, false, false, false),
                modify_other_keys: ModifyKeys::SetOther,
                sequence: b"\x1b[27;2;127~",
                ..empty_entry()
            },
            Entry {
                mods: bm(false, false, true, false),
                modify_other_keys: ModifyKeys::SetOther,
                sequence: b"\x1b[27;3;127~",
                ..empty_entry()
            },
            Entry {
                mods: bm(true, false, true, false),
                modify_other_keys: ModifyKeys::SetOther,
                sequence: b"\x1b[27;4;127~",
                ..empty_entry()
            },
            Entry {
                mods: bm(true, true, false, false),
                modify_other_keys: ModifyKeys::SetOther,
                sequence: b"\x1b[27;6;127~",
                ..empty_entry()
            },
            Entry {
                mods: bm(false, true, true, false),
                modify_other_keys: ModifyKeys::SetOther,
                sequence: b"\x1b[27;7;127~",
                ..empty_entry()
            },
            Entry {
                mods: bm(true, true, true, false),
                modify_other_keys: ModifyKeys::SetOther,
                sequence: b"\x1b[27;8;127~",
                ..empty_entry()
            },
            Entry {
                mods: bm(false, false, false, true),
                modify_other_keys: ModifyKeys::SetOther,
                sequence: b"\x1b[27;9;127~",
                ..empty_entry()
            },
            Entry {
                mods: bm(true, false, false, true),
                modify_other_keys: ModifyKeys::SetOther,
                sequence: b"\x1b[27;10;127~",
                ..empty_entry()
            },
            Entry {
                mods: bm(false, false, true, true),
                modify_other_keys: ModifyKeys::SetOther,
                sequence: b"\x1b[27;11;127~",
                ..empty_entry()
            },
            Entry {
                mods: bm(true, false, true, true),
                modify_other_keys: ModifyKeys::SetOther,
                sequence: b"\x1b[27;12;127~",
                ..empty_entry()
            },
            Entry {
                mods: bm(false, true, false, true),
                modify_other_keys: ModifyKeys::SetOther,
                sequence: b"\x1b[27;13;127~",
                ..empty_entry()
            },
            Entry {
                mods: bm(true, true, false, true),
                modify_other_keys: ModifyKeys::SetOther,
                sequence: b"\x1b[27;14;127~",
                ..empty_entry()
            },
            Entry {
                mods: bm(false, true, true, true),
                modify_other_keys: ModifyKeys::SetOther,
                sequence: b"\x1b[27;15;127~",
                ..empty_entry()
            },
            Entry {
                mods: bm(true, true, true, true),
                modify_other_keys: ModifyKeys::SetOther,
                sequence: b"\x1b[27;16;127~",
                ..empty_entry()
            },
            Entry {
                mods: bm(false, true, false, false),
                sequence: b"\x08",
                sequence_decbkm: Some(b"\x7f"),
                ..empty_entry()
            },
            Entry {
                sequence: b"\x7f",
                sequence_decbkm: Some(b"\x08"),
                ..empty_entry()
            },
        ],
    ));

    keys.push((
        Key::Tab,
        vec![
            // Modify Keys Normal
            Entry {
                mods: bm(true, false, false, false),
                modify_other_keys: ModifyKeys::Set,
                sequence: b"\x1b[Z",
                ..empty_entry()
            },
            Entry {
                mods: bm(false, false, true, false),
                modify_other_keys: ModifyKeys::Set,
                sequence: b"\x1b\t",
                ..empty_entry()
            },
            // Modify Keys Other
            Entry {
                mods: bm(true, false, false, false),
                modify_other_keys: ModifyKeys::SetOther,
                sequence: b"\x1b[27;2;9~",
                ..empty_entry()
            },
            Entry {
                mods: bm(false, false, true, false),
                modify_other_keys: ModifyKeys::SetOther,
                sequence: b"\x1b[27;3;9~",
                ..empty_entry()
            },
            // Everything else
            Entry {
                mods: bm(true, false, true, false),
                sequence: b"\x1b[27;4;9~",
                ..empty_entry()
            },
            Entry {
                mods: bm(false, true, false, false),
                sequence: b"\x1b[27;5;9~",
                ..empty_entry()
            },
            Entry {
                mods: bm(true, true, false, false),
                sequence: b"\x1b[27;6;9~",
                ..empty_entry()
            },
            Entry {
                mods: bm(false, true, true, false),
                sequence: b"\x1b[27;7;9~",
                ..empty_entry()
            },
            Entry {
                mods: bm(true, true, true, false),
                sequence: b"\x1b[27;8;9~",
                ..empty_entry()
            },
            Entry {
                mods: bm(false, false, false, true),
                sequence: b"\x1b[27;9;9~",
                ..empty_entry()
            },
            Entry {
                mods: bm(true, false, false, true),
                sequence: b"\x1b[27;10;9~",
                ..empty_entry()
            },
            Entry {
                mods: bm(false, false, true, true),
                sequence: b"\x1b[27;11;9~",
                ..empty_entry()
            },
            Entry {
                mods: bm(true, false, true, true),
                sequence: b"\x1b[27;12;9~",
                ..empty_entry()
            },
            Entry {
                mods: bm(false, true, false, true),
                sequence: b"\x1b[27;13;9~",
                ..empty_entry()
            },
            Entry {
                mods: bm(true, true, false, true),
                sequence: b"\x1b[27;14;9~",
                ..empty_entry()
            },
            Entry {
                mods: bm(false, true, true, true),
                sequence: b"\x1b[27;15;9~",
                ..empty_entry()
            },
            Entry {
                mods: bm(true, true, true, true),
                sequence: b"\x1b[27;16;9~",
                ..empty_entry()
            },
            Entry {
                sequence: b"\t",
                ..empty_entry()
            },
        ],
    ));

    keys.push((
        Key::Enter,
        vec![
            Entry {
                mods: bm(true, false, false, false),
                sequence: b"\x1b[27;2;13~",
                ..empty_entry()
            },
            // Modify Keys Normal
            Entry {
                mods: bm(false, false, true, false),
                modify_other_keys: ModifyKeys::Set,
                sequence: b"\x1b\r",
                ..empty_entry()
            },
            // Modify Keys Other
            Entry {
                mods: bm(false, false, true, false),
                modify_other_keys: ModifyKeys::SetOther,
                sequence: b"\x1b[27;3;13~",
                ..empty_entry()
            },
            // Everything else
            Entry {
                mods: bm(true, false, true, false),
                sequence: b"\x1b[27;4;13~",
                ..empty_entry()
            },
            Entry {
                mods: bm(false, true, false, false),
                sequence: b"\x1b[27;5;13~",
                ..empty_entry()
            },
            Entry {
                mods: bm(true, true, false, false),
                sequence: b"\x1b[27;6;13~",
                ..empty_entry()
            },
            Entry {
                mods: bm(false, true, true, false),
                sequence: b"\x1b[27;7;13~",
                ..empty_entry()
            },
            Entry {
                mods: bm(true, true, true, false),
                sequence: b"\x1b[27;8;13~",
                ..empty_entry()
            },
            Entry {
                mods: bm(false, false, false, true),
                sequence: b"\x1b[27;9;13~",
                ..empty_entry()
            },
            Entry {
                mods: bm(true, false, false, true),
                sequence: b"\x1b[27;10;13~",
                ..empty_entry()
            },
            Entry {
                mods: bm(false, false, true, true),
                sequence: b"\x1b[27;11;13~",
                ..empty_entry()
            },
            Entry {
                mods: bm(true, false, true, true),
                sequence: b"\x1b[27;12;13~",
                ..empty_entry()
            },
            Entry {
                mods: bm(false, true, false, true),
                sequence: b"\x1b[27;13;13~",
                ..empty_entry()
            },
            Entry {
                mods: bm(true, true, false, true),
                sequence: b"\x1b[27;14;13~",
                ..empty_entry()
            },
            Entry {
                mods: bm(false, true, true, true),
                sequence: b"\x1b[27;15;13~",
                ..empty_entry()
            },
            Entry {
                mods: bm(true, true, true, true),
                sequence: b"\x1b[27;16;13~",
                ..empty_entry()
            },
            Entry {
                sequence: b"\r",
                ..empty_entry()
            },
        ],
    ));

    keys.push((
        Key::Escape,
        vec![
            Entry {
                mods: bm(true, false, false, false),
                sequence: b"\x1b[27;2;27~",
                ..empty_entry()
            },
            Entry {
                mods: bm(false, false, true, false),
                modify_other_keys: ModifyKeys::Set,
                sequence: b"\x1b\x1b",
                ..empty_entry()
            },
            Entry {
                mods: bm(false, false, true, false),
                modify_other_keys: ModifyKeys::SetOther,
                sequence: b"\x1b[27;3;27~",
                ..empty_entry()
            },
            Entry {
                mods: bm(true, false, true, false),
                sequence: b"\x1b[27;4;27~",
                ..empty_entry()
            },
            Entry {
                mods: bm(false, true, false, false),
                sequence: b"\x1b[27;5;27~",
                ..empty_entry()
            },
            Entry {
                mods: bm(true, true, false, false),
                sequence: b"\x1b[27;6;27~",
                ..empty_entry()
            },
            Entry {
                mods: bm(false, true, true, false),
                sequence: b"\x1b[27;7;27~",
                ..empty_entry()
            },
            Entry {
                mods: bm(true, true, true, false),
                sequence: b"\x1b[27;8;27~",
                ..empty_entry()
            },
            Entry {
                mods: bm(false, false, false, true),
                sequence: b"\x1b[27;9;27~",
                ..empty_entry()
            },
            Entry {
                mods: bm(true, false, false, true),
                sequence: b"\x1b[27;10;27~",
                ..empty_entry()
            },
            Entry {
                mods: bm(false, false, true, true),
                sequence: b"\x1b[27;11;27~",
                ..empty_entry()
            },
            Entry {
                mods: bm(true, false, true, true),
                sequence: b"\x1b[27;12;27~",
                ..empty_entry()
            },
            Entry {
                mods: bm(false, true, false, true),
                sequence: b"\x1b[27;13;27~",
                ..empty_entry()
            },
            Entry {
                mods: bm(true, true, false, true),
                sequence: b"\x1b[27;14;27~",
                ..empty_entry()
            },
            Entry {
                mods: bm(false, true, true, true),
                sequence: b"\x1b[27;15;27~",
                ..empty_entry()
            },
            Entry {
                mods: bm(true, true, true, true),
                sequence: b"\x1b[27;16;27~",
                ..empty_entry()
            },
            Entry {
                sequence: b"\x1b",
                ..empty_entry()
            },
        ],
    ));

    keys
}

/// The lazily-built key table.
static KEYS: OnceLock<Vec<(Key, Vec<Entry>)>> = OnceLock::new();

fn keys() -> &'static Vec<(Key, Vec<Entry>)> {
    KEYS.get_or_init(build_keys)
}

/// Returns the entries for a key. Not every key has entries; an unknown or
/// unsupported key yields an empty slice.
pub fn entries(key: Key) -> &'static [Entry] {
    keys()
        .iter()
        .find(|(candidate, _)| *candidate == key)
        .map(|(_, entries)| entries.as_slice())
        .unwrap_or(&[])
}

/// Finds the first entry matching the key, modifiers, and terminal modes.
///
/// This mirrors `pcStyleFunctionKey` in `src/input/key_encode.zig`:
///
/// * cursor/keypad/mode filters are applied first,
/// * then non-empty entry modifiers must match exactly,
/// * an empty entry modifier set matches when the effective modifiers are
///   empty, or when `mods_empty_is_any` is set.
///
/// The effective modifiers are reduced with `Mods::binding()`, matching
/// upstream, so lock keys and side bits do not affect the match.
pub fn find(
    key: Key,
    mods: Mods,
    cursor_key_application: bool,
    keypad_key_application: bool,
    modify_other_keys: bool,
) -> Option<&'static Entry> {
    let mods_int = mods.binding().int();

    for entry in entries(key) {
        match entry.cursor {
            CursorMode::Any => {}
            CursorMode::Normal => {
                if cursor_key_application {
                    continue;
                }
            }
            CursorMode::Application => {
                if !cursor_key_application {
                    continue;
                }
            }
        }

        match entry.keypad {
            KeypadMode::Any => {}
            KeypadMode::Normal => {
                if keypad_key_application {
                    continue;
                }
            }
            KeypadMode::Application => {
                if !keypad_key_application {
                    continue;
                }
            }
        }

        match entry.modify_other_keys {
            ModifyKeys::Any => {}
            ModifyKeys::Set => {
                if modify_other_keys {
                    continue;
                }
            }
            ModifyKeys::SetOther => {
                if !modify_other_keys {
                    continue;
                }
            }
        }

        let entry_mods_int = entry.mods.int();
        if entry_mods_int == 0 {
            if mods_int != 0 && !entry.mods_empty_is_any {
                continue;
            }
            // mods are either empty, or empty means any so we allow it.
        } else if entry_mods_int != mods_int {
            // Any set mods require an exact match.
            continue;
        }

        return Some(entry);
    }

    None
}

/// Finds the sequence to send, applying DECBKM selection when requested.
///
/// This is the direct equivalent of the upstream `pcStyleFunctionKey` return
/// value: when `backarrow_key_mode` is true and the matched entry has a
/// `sequence_decbkm`, that sequence is returned instead of `sequence`.
pub fn find_sequence(
    key: Key,
    mods: Mods,
    cursor_key_application: bool,
    keypad_key_application: bool,
    modify_other_keys: bool,
    backarrow_key_mode: bool,
) -> Option<&'static [u8]> {
    let entry = find(
        key,
        mods,
        cursor_key_application,
        keypad_key_application,
        modify_other_keys,
    )?;

    if backarrow_key_mode && let Some(sequence) = entry.sequence_decbkm {
        return Some(sequence);
    }

    Some(entry.sequence)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `termio.Message.WriteReq.Small.Max`, the size all upstream sequences
    /// must fit into.
    const WRITE_REQ_SMALL_MAX: usize = 38;

    #[test]
    fn arrow_up_generates_pc_style_then_cursor_entries() {
        let entries = entries(Key::ArrowUp);
        assert_eq!(entries.len(), modifiers().len() + 2);

        for (i, entry) in entries[..modifiers().len()].iter().enumerate() {
            assert_eq!(entry.mods, modifiers()[i]);
            assert_eq!(
                entry.sequence,
                format!("\x1b[1;{}A", i + 2).as_bytes(),
                "modifier code starts at 2"
            );
            assert_eq!(entry.cursor, CursorMode::Any);
            assert_eq!(entry.keypad, KeypadMode::Any);
            assert_eq!(entry.modify_other_keys, ModifyKeys::Any);
        }

        assert_eq!(entries[15].cursor, CursorMode::Normal);
        assert_eq!(entries[15].sequence, b"\x1b[A");
        assert_eq!(entries[16].cursor, CursorMode::Application);
        assert_eq!(entries[16].sequence, b"\x1bOA");
    }

    #[test]
    fn keypad_entries_follow_upstream_order() {
        let entries = entries(Key::Numpad2);
        assert_eq!(entries.len(), modifiers().len() + 2);

        // Default application-mode entry: no mods allowed, not "any".
        assert_eq!(entries[0].keypad, KeypadMode::Application);
        assert!(!entries[0].mods_empty_is_any);
        assert_eq!(entries[0].sequence, b"\x1bOr");

        // PC-style application entries.
        assert_eq!(entries[1].mods, modifiers()[0]);
        assert_eq!(entries[1].keypad, KeypadMode::Application);
        assert_eq!(entries[1].sequence, b"\x1bO2r");
        assert_eq!(entries[15].mods, modifiers()[14]);
        assert_eq!(entries[15].sequence, b"\x1bO16r");

        // The normal (numeric) entry comes last.
        assert_eq!(entries[16].keypad, KeypadMode::Normal);
        assert_eq!(entries[16].sequence, b"2");
    }

    #[test]
    fn find_matches_exact_modifiers_and_modes() {
        assert_eq!(
            find(
                Key::ArrowUp,
                bm(true, false, false, false),
                false,
                false,
                false
            )
            .unwrap()
            .sequence,
            b"\x1b[1;2A"
        );
        assert_eq!(
            find(
                Key::ArrowUp,
                bm(true, false, true, false),
                false,
                false,
                false,
            )
            .unwrap()
            .sequence,
            b"\x1b[1;4A"
        );

        // Empty mods match the cursor-mode entries.
        assert_eq!(
            find(Key::ArrowUp, Mods::default(), false, false, false)
                .unwrap()
                .sequence,
            b"\x1b[A"
        );
        assert_eq!(
            find(Key::ArrowUp, Mods::default(), true, false, false)
                .unwrap()
                .sequence,
            b"\x1bOA"
        );
    }

    #[test]
    fn find_respects_modify_other_keys() {
        assert_eq!(
            find(
                Key::Backspace,
                bm(true, false, false, false),
                false,
                false,
                false
            )
            .unwrap()
            .sequence,
            b"\x7f"
        );
        assert_eq!(
            find(
                Key::Backspace,
                bm(true, false, false, false),
                false,
                false,
                true
            )
            .unwrap()
            .sequence,
            b"\x1b[27;2;127~"
        );
    }

    #[test]
    fn find_sequence_applies_decbkm() {
        assert_eq!(
            find_sequence(Key::Backspace, Mods::default(), false, false, false, false),
            Some(b"\x7f".as_slice())
        );
        assert_eq!(
            find_sequence(Key::Backspace, Mods::default(), false, false, false, true),
            Some(b"\x08".as_slice())
        );
    }

    #[test]
    fn all_sequences_fit_termio_small_write() {
        for (key, entries) in keys() {
            for entry in entries {
                assert!(
                    entry.sequence.len() <= WRITE_REQ_SMALL_MAX,
                    "{key:?} sequence is {} bytes",
                    entry.sequence.len()
                );
                if let Some(sequence) = entry.sequence_decbkm {
                    assert!(
                        sequence.len() <= WRITE_REQ_SMALL_MAX,
                        "{key:?} DECBKM sequence is {} bytes",
                        sequence.len()
                    );
                }
            }
        }
    }
}
