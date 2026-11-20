//! Platform keycode tables.
//!
//! This is a port of `src/input/keycodes.zig`, which is based on Chromium's
//! `dom_code_data.inc` (BSD-style licensed) UI Events keycode data.
//!
//! # Divergence from Ghostty
//!
//! Zig selects the native column and materializes the whole platform entry
//! list at comptime. Rust cannot key a comptime map by string, so the raw
//! six-column table is stored once as [`RAW_ENTRIES`] and the platform-specific
//! [`entries`] list is built lazily on first use behind a `OnceLock`.
//!
//! Ghostty raises a compile error on unsupported operating systems. Here every
//! target that is neither Windows nor Apple falls back to the XKB/Linux column,
//! which also covers FreeBSD and the other Unixes.
//!
//! The private comptime `code_to_key` map is exposed as [`key_from_code`] so
//! callers can resolve a W3C DOM code without first going through the platform
//! table. This is a strict superset of the upstream API and does not change any
//! table contents.
//!
//! The upstream `RawEntry` tuple becomes a named struct; field order and every
//! value are preserved. `entries` becomes [`entries`] and the lookup helpers
//! ([`entry_by_native`], [`entry_by_code`], [`key_from_code`]) are additions for
//! the platform runtime.

use std::sync::OnceLock;

use crate::input::key::Key;

/// The full list of entries for the current platform.
///
/// The list is built once on first use from [`RAW_ENTRIES`], selecting the
/// native keycode column for the target OS. Entries are in upstream table
/// order, including rows whose DOM code is empty.
pub fn entries() -> &'static [Entry] {
    static ENTRIES: OnceLock<Vec<Entry>> = OnceLock::new();
    ENTRIES.get_or_init(|| {
        RAW_ENTRIES
            .iter()
            .map(|raw| Entry {
                key: key_from_code(raw.code).unwrap_or(Key::Unidentified),
                usb: raw.usb,
                native: native(raw),
                code: raw.code,
            })
            .collect()
    })
}

/// Entry contains the USB code, native keycode, and W3C DOM code for the
/// current platform.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Entry {
    /// Input key enum value, derived from the DOM code.
    pub key: Key,
    /// USB HID usage code.
    pub usb: u32,
    /// Native keycode for the current platform.
    pub native: u32,
    /// W3C DOM code, static memory.
    pub code: &'static str,
}

/// A map from W3C DOM code to a key.
///
/// This mirrors Ghostty's private `code_to_key` comptime map, which is used
/// only to populate [`Entry::key`]. Codes that Ghostty does not map (for
/// example `Hyper`, `Abort`, or the empty code) return `None`; callers that
/// are building entries substitute [`Key::Unidentified`], exactly like the
/// upstream `orelse .unidentified`.
pub fn key_from_code(code: &str) -> Option<Key> {
    match code {
        "KeyA" => Some(Key::KeyA),
        "KeyB" => Some(Key::KeyB),
        "KeyC" => Some(Key::KeyC),
        "KeyD" => Some(Key::KeyD),
        "KeyE" => Some(Key::KeyE),
        "KeyF" => Some(Key::KeyF),
        "KeyG" => Some(Key::KeyG),
        "KeyH" => Some(Key::KeyH),
        "KeyI" => Some(Key::KeyI),
        "KeyJ" => Some(Key::KeyJ),
        "KeyK" => Some(Key::KeyK),
        "KeyL" => Some(Key::KeyL),
        "KeyM" => Some(Key::KeyM),
        "KeyN" => Some(Key::KeyN),
        "KeyO" => Some(Key::KeyO),
        "KeyP" => Some(Key::KeyP),
        "KeyQ" => Some(Key::KeyQ),
        "KeyR" => Some(Key::KeyR),
        "KeyS" => Some(Key::KeyS),
        "KeyT" => Some(Key::KeyT),
        "KeyU" => Some(Key::KeyU),
        "KeyV" => Some(Key::KeyV),
        "KeyW" => Some(Key::KeyW),
        "KeyX" => Some(Key::KeyX),
        "KeyY" => Some(Key::KeyY),
        "KeyZ" => Some(Key::KeyZ),
        "Digit1" => Some(Key::Digit1),
        "Digit2" => Some(Key::Digit2),
        "Digit3" => Some(Key::Digit3),
        "Digit4" => Some(Key::Digit4),
        "Digit5" => Some(Key::Digit5),
        "Digit6" => Some(Key::Digit6),
        "Digit7" => Some(Key::Digit7),
        "Digit8" => Some(Key::Digit8),
        "Digit9" => Some(Key::Digit9),
        "Digit0" => Some(Key::Digit0),
        "Enter" => Some(Key::Enter),
        "Escape" => Some(Key::Escape),
        "Backspace" => Some(Key::Backspace),
        "Tab" => Some(Key::Tab),
        "Space" => Some(Key::Space),
        "Minus" => Some(Key::Minus),
        "Equal" => Some(Key::Equal),
        "BracketLeft" => Some(Key::BracketLeft),
        "BracketRight" => Some(Key::BracketRight),
        "Backslash" => Some(Key::Backslash),
        "Semicolon" => Some(Key::Semicolon),
        "Quote" => Some(Key::Quote),
        "Backquote" => Some(Key::Backquote),
        "Comma" => Some(Key::Comma),
        "Period" => Some(Key::Period),
        "Slash" => Some(Key::Slash),
        "CapsLock" => Some(Key::CapsLock),
        "F1" => Some(Key::F1),
        "F2" => Some(Key::F2),
        "F3" => Some(Key::F3),
        "F4" => Some(Key::F4),
        "F5" => Some(Key::F5),
        "F6" => Some(Key::F6),
        "F7" => Some(Key::F7),
        "F8" => Some(Key::F8),
        "F9" => Some(Key::F9),
        "F10" => Some(Key::F10),
        "F11" => Some(Key::F11),
        "F12" => Some(Key::F12),
        "F13" => Some(Key::F13),
        "F14" => Some(Key::F14),
        "F15" => Some(Key::F15),
        "F16" => Some(Key::F16),
        "F17" => Some(Key::F17),
        "F18" => Some(Key::F18),
        "F19" => Some(Key::F19),
        "F20" => Some(Key::F20),
        "F21" => Some(Key::F21),
        "F22" => Some(Key::F22),
        "F23" => Some(Key::F23),
        "F24" => Some(Key::F24),
        "PrintScreen" => Some(Key::PrintScreen),
        "ScrollLock" => Some(Key::ScrollLock),
        "Pause" => Some(Key::Pause),
        "Insert" => Some(Key::Insert),
        "Home" => Some(Key::Home),
        "PageUp" => Some(Key::PageUp),
        "Delete" => Some(Key::Delete),
        "End" => Some(Key::End),
        "Copy" => Some(Key::Copy),
        "Cut" => Some(Key::Cut),
        "Paste" => Some(Key::Paste),
        "PageDown" => Some(Key::PageDown),
        "ArrowRight" => Some(Key::ArrowRight),
        "ArrowLeft" => Some(Key::ArrowLeft),
        "ArrowDown" => Some(Key::ArrowDown),
        "ArrowUp" => Some(Key::ArrowUp),
        "NumLock" => Some(Key::NumLock),
        "NumpadDivide" => Some(Key::NumpadDivide),
        "NumpadMultiply" => Some(Key::NumpadMultiply),
        "NumpadSubtract" => Some(Key::NumpadSubtract),
        "NumpadAdd" => Some(Key::NumpadAdd),
        "NumpadEnter" => Some(Key::NumpadEnter),
        "Numpad1" => Some(Key::Numpad1),
        "Numpad2" => Some(Key::Numpad2),
        "Numpad3" => Some(Key::Numpad3),
        "Numpad4" => Some(Key::Numpad4),
        "Numpad5" => Some(Key::Numpad5),
        "Numpad6" => Some(Key::Numpad6),
        "Numpad7" => Some(Key::Numpad7),
        "Numpad8" => Some(Key::Numpad8),
        "Numpad9" => Some(Key::Numpad9),
        "Numpad0" => Some(Key::Numpad0),
        "NumpadDecimal" => Some(Key::NumpadDecimal),
        "NumpadEqual" => Some(Key::NumpadEqual),
        "ContextMenu" => Some(Key::ContextMenu),
        "ControlLeft" => Some(Key::ControlLeft),
        "ShiftLeft" => Some(Key::ShiftLeft),
        "AltLeft" => Some(Key::AltLeft),
        "MetaLeft" => Some(Key::MetaLeft),
        "ControlRight" => Some(Key::ControlRight),
        "ShiftRight" => Some(Key::ShiftRight),
        "AltRight" => Some(Key::AltRight),
        "MetaRight" => Some(Key::MetaRight),
        _ => None,
    }
}

/// Returns the first entry whose native keycode matches, if any.
///
/// The search uses the same linear scan as Ghostty's embedded apprt, so the
/// first row wins when multiple rows share a native code (several Apple rows
/// use the `0xffff` unmapped sentinel).
pub fn entry_by_native(native_code: u32) -> Option<&'static Entry> {
    entries().iter().find(|entry| entry.native == native_code)
}

/// Returns the first entry whose W3C DOM code matches, if any.
pub fn entry_by_code(code: &str) -> Option<&'static Entry> {
    entries().iter().find(|entry| entry.code == code)
}

/// The codes from the Chromium data set. These are ALL the codes, not just the
/// ones supported by the current platform.
///
/// The format is: usb, evdev, xkb, win, mac, code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RawEntry {
    /// USB HID usage code.
    pub usb: u32,
    /// Linux evdev keycode.
    pub evdev: u32,
    /// XKB/Linux keycode.
    pub xkb: u32,
    /// Windows virtual-key code.
    pub win: u32,
    /// macOS virtual keycode; `0xffff` means unmapped.
    pub mac: u32,
    /// W3C DOM code, static memory.
    pub code: &'static str,
}

/// Selects the native column for the current target.
///
/// iOS and macOS share the macOS column, Windows uses the Win column, and
/// FreeBSD, Linux, and every other target use the XKB column.
#[cfg(target_os = "windows")]
const fn native(raw: &RawEntry) -> u32 {
    raw.win
}

/// Selects the native column for the current target.
#[cfg(any(target_os = "macos", target_os = "ios"))]
const fn native(raw: &RawEntry) -> u32 {
    raw.mac
}

/// Selects the native column for the current target.
#[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "ios")))]
const fn native(raw: &RawEntry) -> u32 {
    raw.xkb
}

/// All of the full entries.
///
/// This is public but should NOT be referenced directly for normal lookups
/// because it contains the columns for every platform. Use [`entries`]
/// instead, which contains just the relevant data for the target platform.
pub const RAW_ENTRIES: &[RawEntry] = &[
    //   USB     evdev    XKB     Win     Mac   Code
    RawEntry {
        usb: 0x000000,
        evdev: 0x0000,
        xkb: 0x0000,
        win: 0x0000,
        mac: 0xffff,
        code: "",
    },
    // =========================================
    // Non-USB codes
    // =========================================

    //   USB     evdev    XKB     Win     Mac   Code
    RawEntry {
        usb: 0x000010,
        evdev: 0x0000,
        xkb: 0x0000,
        win: 0x0000,
        mac: 0xffff,
        code: "Hyper",
    },
    RawEntry {
        usb: 0x000011,
        evdev: 0x0000,
        xkb: 0x0000,
        win: 0x0000,
        mac: 0xffff,
        code: "Super",
    },
    RawEntry {
        usb: 0x000012,
        evdev: 0x0000,
        xkb: 0x0000,
        win: 0x0000,
        mac: 0xffff,
        code: "Fn",
    },
    RawEntry {
        usb: 0x000013,
        evdev: 0x0000,
        xkb: 0x0000,
        win: 0x0000,
        mac: 0xffff,
        code: "FnLock",
    },
    RawEntry {
        usb: 0x000014,
        evdev: 0x0000,
        xkb: 0x0000,
        win: 0x0000,
        mac: 0xffff,
        code: "Suspend",
    },
    RawEntry {
        usb: 0x000015,
        evdev: 0x0000,
        xkb: 0x0000,
        win: 0x0000,
        mac: 0xffff,
        code: "Resume",
    },
    RawEntry {
        usb: 0x000016,
        evdev: 0x0000,
        xkb: 0x0000,
        win: 0x0000,
        mac: 0xffff,
        code: "Turbo",
    },
    // =========================================
    // USB Usage Page 0x01: Generic Desktop Page
    // =========================================

    // Sleep could be encoded as USB#0c0032, but there's no corresponding WakeUp
    // in the 0x0c USB page.
    //   USB     evdev    XKB     Win     Mac
    RawEntry {
        usb: 0x010082,
        evdev: 0x008e,
        xkb: 0x0096,
        win: 0xe05f,
        mac: 0xffff,
        code: "Sleep",
    },
    RawEntry {
        usb: 0x010083,
        evdev: 0x008f,
        xkb: 0x0097,
        win: 0xe063,
        mac: 0xffff,
        code: "WakeUp",
    },
    RawEntry {
        usb: 0x0100a9,
        evdev: 0x00f8,
        xkb: 0x0100,
        win: 0x0000,
        mac: 0xffff,
        code: "",
    },
    RawEntry {
        usb: 0x0100b5,
        evdev: 0x00e3,
        xkb: 0x00eb,
        win: 0x0000,
        mac: 0xffff,
        code: "DisplayToggleIntExt",
    },
    // =========================================
    // USB Usage Page 0x07: Keyboard/Keypad Page
    // =========================================

    // TODO(garykac):
    // XKB#005c ISO Level3 Shift (AltGr)
    // XKB#005e <>||
    // XKB#006d Linefeed
    // XKB#008a SunProps cf. USB#0700a3 CrSel/Props
    // XKB#008e SunOpen
    // Mac#003f kVK_Function
    // Mac#000a kVK_ISO_Section (ISO keyboards only)
    // Mac#0066 kVK_JIS_Eisu (USB#07008a Henkan?)

    //   USB     evdev    XKB     Win     Mac
    RawEntry {
        usb: 0x070000,
        evdev: 0x0000,
        xkb: 0x0000,
        win: 0x0000,
        mac: 0xffff,
        code: "",
    },
    RawEntry {
        usb: 0x070001,
        evdev: 0x0000,
        xkb: 0x0000,
        win: 0x00ff,
        mac: 0xffff,
        code: "",
    },
    RawEntry {
        usb: 0x070002,
        evdev: 0x0000,
        xkb: 0x0000,
        win: 0x00fc,
        mac: 0xffff,
        code: "",
    },
    RawEntry {
        usb: 0x070003,
        evdev: 0x0000,
        xkb: 0x0000,
        win: 0x0000,
        mac: 0xffff,
        code: "",
    },
    RawEntry {
        usb: 0x070004,
        evdev: 0x001e,
        xkb: 0x0026,
        win: 0x001e,
        mac: 0x0000,
        code: "KeyA",
    },
    RawEntry {
        usb: 0x070005,
        evdev: 0x0030,
        xkb: 0x0038,
        win: 0x0030,
        mac: 0x000b,
        code: "KeyB",
    },
    RawEntry {
        usb: 0x070006,
        evdev: 0x002e,
        xkb: 0x0036,
        win: 0x002e,
        mac: 0x0008,
        code: "KeyC",
    },
    RawEntry {
        usb: 0x070007,
        evdev: 0x0020,
        xkb: 0x0028,
        win: 0x0020,
        mac: 0x0002,
        code: "KeyD",
    },
    RawEntry {
        usb: 0x070008,
        evdev: 0x0012,
        xkb: 0x001a,
        win: 0x0012,
        mac: 0x000e,
        code: "KeyE",
    },
    RawEntry {
        usb: 0x070009,
        evdev: 0x0021,
        xkb: 0x0029,
        win: 0x0021,
        mac: 0x0003,
        code: "KeyF",
    },
    RawEntry {
        usb: 0x07000a,
        evdev: 0x0022,
        xkb: 0x002a,
        win: 0x0022,
        mac: 0x0005,
        code: "KeyG",
    },
    RawEntry {
        usb: 0x07000b,
        evdev: 0x0023,
        xkb: 0x002b,
        win: 0x0023,
        mac: 0x0004,
        code: "KeyH",
    },
    RawEntry {
        usb: 0x07000c,
        evdev: 0x0017,
        xkb: 0x001f,
        win: 0x0017,
        mac: 0x0022,
        code: "KeyI",
    },
    RawEntry {
        usb: 0x07000d,
        evdev: 0x0024,
        xkb: 0x002c,
        win: 0x0024,
        mac: 0x0026,
        code: "KeyJ",
    },
    RawEntry {
        usb: 0x07000e,
        evdev: 0x0025,
        xkb: 0x002d,
        win: 0x0025,
        mac: 0x0028,
        code: "KeyK",
    },
    RawEntry {
        usb: 0x07000f,
        evdev: 0x0026,
        xkb: 0x002e,
        win: 0x0026,
        mac: 0x0025,
        code: "KeyL",
    },
    RawEntry {
        usb: 0x070010,
        evdev: 0x0032,
        xkb: 0x003a,
        win: 0x0032,
        mac: 0x002e,
        code: "KeyM",
    },
    RawEntry {
        usb: 0x070011,
        evdev: 0x0031,
        xkb: 0x0039,
        win: 0x0031,
        mac: 0x002d,
        code: "KeyN",
    },
    RawEntry {
        usb: 0x070012,
        evdev: 0x0018,
        xkb: 0x0020,
        win: 0x0018,
        mac: 0x001f,
        code: "KeyO",
    },
    RawEntry {
        usb: 0x070013,
        evdev: 0x0019,
        xkb: 0x0021,
        win: 0x0019,
        mac: 0x0023,
        code: "KeyP",
    },
    RawEntry {
        usb: 0x070014,
        evdev: 0x0010,
        xkb: 0x0018,
        win: 0x0010,
        mac: 0x000c,
        code: "KeyQ",
    },
    RawEntry {
        usb: 0x070015,
        evdev: 0x0013,
        xkb: 0x001b,
        win: 0x0013,
        mac: 0x000f,
        code: "KeyR",
    },
    RawEntry {
        usb: 0x070016,
        evdev: 0x001f,
        xkb: 0x0027,
        win: 0x001f,
        mac: 0x0001,
        code: "KeyS",
    },
    RawEntry {
        usb: 0x070017,
        evdev: 0x0014,
        xkb: 0x001c,
        win: 0x0014,
        mac: 0x0011,
        code: "KeyT",
    },
    RawEntry {
        usb: 0x070018,
        evdev: 0x0016,
        xkb: 0x001e,
        win: 0x0016,
        mac: 0x0020,
        code: "KeyU",
    },
    RawEntry {
        usb: 0x070019,
        evdev: 0x002f,
        xkb: 0x0037,
        win: 0x002f,
        mac: 0x0009,
        code: "KeyV",
    },
    RawEntry {
        usb: 0x07001a,
        evdev: 0x0011,
        xkb: 0x0019,
        win: 0x0011,
        mac: 0x000d,
        code: "KeyW",
    },
    RawEntry {
        usb: 0x07001b,
        evdev: 0x002d,
        xkb: 0x0035,
        win: 0x002d,
        mac: 0x0007,
        code: "KeyX",
    },
    RawEntry {
        usb: 0x07001c,
        evdev: 0x0015,
        xkb: 0x001d,
        win: 0x0015,
        mac: 0x0010,
        code: "KeyY",
    },
    RawEntry {
        usb: 0x07001d,
        evdev: 0x002c,
        xkb: 0x0034,
        win: 0x002c,
        mac: 0x0006,
        code: "KeyZ",
    },
    RawEntry {
        usb: 0x07001e,
        evdev: 0x0002,
        xkb: 0x000a,
        win: 0x0002,
        mac: 0x0012,
        code: "Digit1",
    },
    RawEntry {
        usb: 0x07001f,
        evdev: 0x0003,
        xkb: 0x000b,
        win: 0x0003,
        mac: 0x0013,
        code: "Digit2",
    },
    RawEntry {
        usb: 0x070020,
        evdev: 0x0004,
        xkb: 0x000c,
        win: 0x0004,
        mac: 0x0014,
        code: "Digit3",
    },
    RawEntry {
        usb: 0x070021,
        evdev: 0x0005,
        xkb: 0x000d,
        win: 0x0005,
        mac: 0x0015,
        code: "Digit4",
    },
    RawEntry {
        usb: 0x070022,
        evdev: 0x0006,
        xkb: 0x000e,
        win: 0x0006,
        mac: 0x0017,
        code: "Digit5",
    },
    RawEntry {
        usb: 0x070023,
        evdev: 0x0007,
        xkb: 0x000f,
        win: 0x0007,
        mac: 0x0016,
        code: "Digit6",
    },
    RawEntry {
        usb: 0x070024,
        evdev: 0x0008,
        xkb: 0x0010,
        win: 0x0008,
        mac: 0x001a,
        code: "Digit7",
    },
    RawEntry {
        usb: 0x070025,
        evdev: 0x0009,
        xkb: 0x0011,
        win: 0x0009,
        mac: 0x001c,
        code: "Digit8",
    },
    RawEntry {
        usb: 0x070026,
        evdev: 0x000a,
        xkb: 0x0012,
        win: 0x000a,
        mac: 0x0019,
        code: "Digit9",
    },
    RawEntry {
        usb: 0x070027,
        evdev: 0x000b,
        xkb: 0x0013,
        win: 0x000b,
        mac: 0x001d,
        code: "Digit0",
    },
    RawEntry {
        usb: 0x070028,
        evdev: 0x001c,
        xkb: 0x0024,
        win: 0x001c,
        mac: 0x0024,
        code: "Enter",
    },
    RawEntry {
        usb: 0x070029,
        evdev: 0x0001,
        xkb: 0x0009,
        win: 0x0001,
        mac: 0x0035,
        code: "Escape",
    },
    RawEntry {
        usb: 0x07002a,
        evdev: 0x000e,
        xkb: 0x0016,
        win: 0x000e,
        mac: 0x0033,
        code: "Backspace",
    },
    RawEntry {
        usb: 0x07002b,
        evdev: 0x000f,
        xkb: 0x0017,
        win: 0x000f,
        mac: 0x0030,
        code: "Tab",
    },
    RawEntry {
        usb: 0x07002c,
        evdev: 0x0039,
        xkb: 0x0041,
        win: 0x0039,
        mac: 0x0031,
        code: "Space",
    },
    RawEntry {
        usb: 0x07002d,
        evdev: 0x000c,
        xkb: 0x0014,
        win: 0x000c,
        mac: 0x001b,
        code: "Minus",
    },
    RawEntry {
        usb: 0x07002e,
        evdev: 0x000d,
        xkb: 0x0015,
        win: 0x000d,
        mac: 0x0018,
        code: "Equal",
    },
    RawEntry {
        usb: 0x07002f,
        evdev: 0x001a,
        xkb: 0x0022,
        win: 0x001a,
        mac: 0x0021,
        code: "BracketLeft",
    },
    RawEntry {
        usb: 0x070030,
        evdev: 0x001b,
        xkb: 0x0023,
        win: 0x001b,
        mac: 0x001e,
        code: "BracketRight",
    },
    RawEntry {
        usb: 0x070031,
        evdev: 0x002b,
        xkb: 0x0033,
        win: 0x002b,
        mac: 0x002a,
        code: "Backslash",
    },
    // USB#070032 never appears on keyboards that have USB#070031.
    // Platforms use the same scancode as for the two keys.
    // Hence this code can only be generated synthetically
    // (e.g. in a DOM Level 3 KeyboardEvent).
    // The keycap varies on international keyboards:
    //   Dan: '*  Dutch: <>  Ger: #'  UK: #~
    // TODO(garykac): Verify Mac intl keyboard.
    //.{ 0x070032, 0x0000, 0x0000, 0x0000, 0xffff, ""},
    RawEntry {
        usb: 0x070033,
        evdev: 0x0027,
        xkb: 0x002f,
        win: 0x0027,
        mac: 0x0029,
        code: "Semicolon",
    },
    RawEntry {
        usb: 0x070034,
        evdev: 0x0028,
        xkb: 0x0030,
        win: 0x0028,
        mac: 0x0027,
        code: "Quote",
    },
    RawEntry {
        usb: 0x070035,
        evdev: 0x0029,
        xkb: 0x0031,
        win: 0x0029,
        mac: 0x0032,
        code: "Backquote",
    },
    RawEntry {
        usb: 0x070036,
        evdev: 0x0033,
        xkb: 0x003b,
        win: 0x0033,
        mac: 0x002b,
        code: "Comma",
    },
    RawEntry {
        usb: 0x070037,
        evdev: 0x0034,
        xkb: 0x003c,
        win: 0x0034,
        mac: 0x002f,
        code: "Period",
    },
    RawEntry {
        usb: 0x070038,
        evdev: 0x0035,
        xkb: 0x003d,
        win: 0x0035,
        mac: 0x002c,
        code: "Slash",
    },
    // TODO(garykac): CapsLock requires special handling for each platform.
    RawEntry {
        usb: 0x070039,
        evdev: 0x003a,
        xkb: 0x0042,
        win: 0x003a,
        mac: 0x0039,
        code: "CapsLock",
    },
    RawEntry {
        usb: 0x07003a,
        evdev: 0x003b,
        xkb: 0x0043,
        win: 0x003b,
        mac: 0x007a,
        code: "F1",
    },
    RawEntry {
        usb: 0x07003b,
        evdev: 0x003c,
        xkb: 0x0044,
        win: 0x003c,
        mac: 0x0078,
        code: "F2",
    },
    RawEntry {
        usb: 0x07003c,
        evdev: 0x003d,
        xkb: 0x0045,
        win: 0x003d,
        mac: 0x0063,
        code: "F3",
    },
    RawEntry {
        usb: 0x07003d,
        evdev: 0x003e,
        xkb: 0x0046,
        win: 0x003e,
        mac: 0x0076,
        code: "F4",
    },
    RawEntry {
        usb: 0x07003e,
        evdev: 0x003f,
        xkb: 0x0047,
        win: 0x003f,
        mac: 0x0060,
        code: "F5",
    },
    RawEntry {
        usb: 0x07003f,
        evdev: 0x0040,
        xkb: 0x0048,
        win: 0x0040,
        mac: 0x0061,
        code: "F6",
    },
    RawEntry {
        usb: 0x070040,
        evdev: 0x0041,
        xkb: 0x0049,
        win: 0x0041,
        mac: 0x0062,
        code: "F7",
    },
    RawEntry {
        usb: 0x070041,
        evdev: 0x0042,
        xkb: 0x004a,
        win: 0x0042,
        mac: 0x0064,
        code: "F8",
    },
    RawEntry {
        usb: 0x070042,
        evdev: 0x0043,
        xkb: 0x004b,
        win: 0x0043,
        mac: 0x0065,
        code: "F9",
    },
    RawEntry {
        usb: 0x070043,
        evdev: 0x0044,
        xkb: 0x004c,
        win: 0x0044,
        mac: 0x006d,
        code: "F10",
    },
    RawEntry {
        usb: 0x070044,
        evdev: 0x0057,
        xkb: 0x005f,
        win: 0x0057,
        mac: 0x0067,
        code: "F11",
    },
    RawEntry {
        usb: 0x070045,
        evdev: 0x0058,
        xkb: 0x0060,
        win: 0x0058,
        mac: 0x006f,
        code: "F12",
    },
    // PrintScreen is effectively F13 on Mac OS X.
    RawEntry {
        usb: 0x070046,
        evdev: 0x0063,
        xkb: 0x006b,
        win: 0xe037,
        mac: 0xffff,
        code: "PrintScreen",
    },
    RawEntry {
        usb: 0x070047,
        evdev: 0x0046,
        xkb: 0x004e,
        win: 0x0046,
        mac: 0xffff,
        code: "ScrollLock",
    },
    RawEntry {
        usb: 0x070048,
        evdev: 0x0077,
        xkb: 0x007f,
        win: 0x0045,
        mac: 0xffff,
        code: "Pause",
    },
    // USB#0x070049 Insert, labeled "Help/Insert" on Mac -- see note M1 at top.
    RawEntry {
        usb: 0x070049,
        evdev: 0x006e,
        xkb: 0x0076,
        win: 0xe052,
        mac: 0x0072,
        code: "Insert",
    },
    RawEntry {
        usb: 0x07004a,
        evdev: 0x0066,
        xkb: 0x006e,
        win: 0xe047,
        mac: 0x0073,
        code: "Home",
    },
    RawEntry {
        usb: 0x07004b,
        evdev: 0x0068,
        xkb: 0x0070,
        win: 0xe049,
        mac: 0x0074,
        code: "PageUp",
    },
    // Delete (Forward Delete) named DEL because DELETE conflicts with <windows.h>
    RawEntry {
        usb: 0x07004c,
        evdev: 0x006f,
        xkb: 0x0077,
        win: 0xe053,
        mac: 0x0075,
        code: "Delete",
    },
    RawEntry {
        usb: 0x07004d,
        evdev: 0x006b,
        xkb: 0x0073,
        win: 0xe04f,
        mac: 0x0077,
        code: "End",
    },
    RawEntry {
        usb: 0x07004e,
        evdev: 0x006d,
        xkb: 0x0075,
        win: 0xe051,
        mac: 0x0079,
        code: "PageDown",
    },
    RawEntry {
        usb: 0x07004f,
        evdev: 0x006a,
        xkb: 0x0072,
        win: 0xe04d,
        mac: 0x007c,
        code: "ArrowRight",
    },
    RawEntry {
        usb: 0x070050,
        evdev: 0x0069,
        xkb: 0x0071,
        win: 0xe04b,
        mac: 0x007b,
        code: "ArrowLeft",
    },
    RawEntry {
        usb: 0x070051,
        evdev: 0x006c,
        xkb: 0x0074,
        win: 0xe050,
        mac: 0x007d,
        code: "ArrowDown",
    },
    RawEntry {
        usb: 0x070052,
        evdev: 0x0067,
        xkb: 0x006f,
        win: 0xe048,
        mac: 0x007e,
        code: "ArrowUp",
    },
    RawEntry {
        usb: 0x070053,
        evdev: 0x0045,
        xkb: 0x004d,
        win: 0xe045,
        mac: 0x0047,
        code: "NumLock",
    },
    RawEntry {
        usb: 0x070054,
        evdev: 0x0062,
        xkb: 0x006a,
        win: 0xe035,
        mac: 0x004b,
        code: "NumpadDivide",
    },
    RawEntry {
        usb: 0x070055,
        evdev: 0x0037,
        xkb: 0x003f,
        win: 0x0037,
        mac: 0x0043,
        code: "NumpadMultiply",
    },
    RawEntry {
        usb: 0x070056,
        evdev: 0x004a,
        xkb: 0x0052,
        win: 0x004a,
        mac: 0x004e,
        code: "NumpadSubtract",
    },
    RawEntry {
        usb: 0x070057,
        evdev: 0x004e,
        xkb: 0x0056,
        win: 0x004e,
        mac: 0x0045,
        code: "NumpadAdd",
    },
    RawEntry {
        usb: 0x070058,
        evdev: 0x0060,
        xkb: 0x0068,
        win: 0xe01c,
        mac: 0x004c,
        code: "NumpadEnter",
    },
    RawEntry {
        usb: 0x070059,
        evdev: 0x004f,
        xkb: 0x0057,
        win: 0x004f,
        mac: 0x0053,
        code: "Numpad1",
    }, // +End
    RawEntry {
        usb: 0x07005a,
        evdev: 0x0050,
        xkb: 0x0058,
        win: 0x0050,
        mac: 0x0054,
        code: "Numpad2",
    }, // +Down
    RawEntry {
        usb: 0x07005b,
        evdev: 0x0051,
        xkb: 0x0059,
        win: 0x0051,
        mac: 0x0055,
        code: "Numpad3",
    }, // +PageDown
    RawEntry {
        usb: 0x07005c,
        evdev: 0x004b,
        xkb: 0x0053,
        win: 0x004b,
        mac: 0x0056,
        code: "Numpad4",
    }, // +Left
    RawEntry {
        usb: 0x07005d,
        evdev: 0x004c,
        xkb: 0x0054,
        win: 0x004c,
        mac: 0x0057,
        code: "Numpad5",
    },
    RawEntry {
        usb: 0x07005e,
        evdev: 0x004d,
        xkb: 0x0055,
        win: 0x004d,
        mac: 0x0058,
        code: "Numpad6",
    }, // +Right
    RawEntry {
        usb: 0x07005f,
        evdev: 0x0047,
        xkb: 0x004f,
        win: 0x0047,
        mac: 0x0059,
        code: "Numpad7",
    }, // +Home
    RawEntry {
        usb: 0x070060,
        evdev: 0x0048,
        xkb: 0x0050,
        win: 0x0048,
        mac: 0x005b,
        code: "Numpad8",
    }, // +Up
    RawEntry {
        usb: 0x070061,
        evdev: 0x0049,
        xkb: 0x0051,
        win: 0x0049,
        mac: 0x005c,
        code: "Numpad9",
    }, // +PageUp
    RawEntry {
        usb: 0x070062,
        evdev: 0x0052,
        xkb: 0x005a,
        win: 0x0052,
        mac: 0x0052,
        code: "Numpad0",
    }, // +Insert
    RawEntry {
        usb: 0x070063,
        evdev: 0x0053,
        xkb: 0x005b,
        win: 0x0053,
        mac: 0x0041,
        code: "NumpadDecimal",
    }, // +Delete
    // USB#070064 is not present on US keyboard.
    // This key is typically located near LeftShift key.
    // The keycap varies on international keyboards:
    //   Dan: <> Dutch: ][ Ger: <> UK: \|
    RawEntry {
        usb: 0x070064,
        evdev: 0x0056,
        xkb: 0x005e,
        win: 0x0056,
        mac: 0x000a,
        code: "IntlBackslash",
    },
    // USB#0x070065 Application Menu (next to RWin key) -- see note L2 at top.
    RawEntry {
        usb: 0x070065,
        evdev: 0x007f,
        xkb: 0x0087,
        win: 0xe05d,
        mac: 0x006e,
        code: "ContextMenu",
    },
    RawEntry {
        usb: 0x070066,
        evdev: 0x0074,
        xkb: 0x007c,
        win: 0xe05e,
        mac: 0xffff,
        code: "Power",
    },
    RawEntry {
        usb: 0x070067,
        evdev: 0x0075,
        xkb: 0x007d,
        win: 0x0059,
        mac: 0x0051,
        code: "NumpadEqual",
    },
    RawEntry {
        usb: 0x070068,
        evdev: 0x00b7,
        xkb: 0x00bf,
        win: 0x0064,
        mac: 0x0069,
        code: "F13",
    },
    RawEntry {
        usb: 0x070069,
        evdev: 0x00b8,
        xkb: 0x00c0,
        win: 0x0065,
        mac: 0x006b,
        code: "F14",
    },
    RawEntry {
        usb: 0x07006a,
        evdev: 0x00b9,
        xkb: 0x00c1,
        win: 0x0066,
        mac: 0x0071,
        code: "F15",
    },
    RawEntry {
        usb: 0x07006b,
        evdev: 0x00ba,
        xkb: 0x00c2,
        win: 0x0067,
        mac: 0x006a,
        code: "F16",
    },
    RawEntry {
        usb: 0x07006c,
        evdev: 0x00bb,
        xkb: 0x00c3,
        win: 0x0068,
        mac: 0x0040,
        code: "F17",
    },
    RawEntry {
        usb: 0x07006d,
        evdev: 0x00bc,
        xkb: 0x00c4,
        win: 0x0069,
        mac: 0x004f,
        code: "F18",
    },
    RawEntry {
        usb: 0x07006e,
        evdev: 0x00bd,
        xkb: 0x00c5,
        win: 0x006a,
        mac: 0x0050,
        code: "F19",
    },
    RawEntry {
        usb: 0x07006f,
        evdev: 0x00be,
        xkb: 0x00c6,
        win: 0x006b,
        mac: 0x005a,
        code: "F20",
    },
    RawEntry {
        usb: 0x070070,
        evdev: 0x00bf,
        xkb: 0x00c7,
        win: 0x006c,
        mac: 0xffff,
        code: "F21",
    },
    RawEntry {
        usb: 0x070071,
        evdev: 0x00c0,
        xkb: 0x00c8,
        win: 0x006d,
        mac: 0xffff,
        code: "F22",
    },
    RawEntry {
        usb: 0x070072,
        evdev: 0x00c1,
        xkb: 0x00c9,
        win: 0x006e,
        mac: 0xffff,
        code: "F23",
    },
    // USB#0x070073 -- see note W1 at top.
    RawEntry {
        usb: 0x070073,
        evdev: 0x00c2,
        xkb: 0x00ca,
        win: 0x0076,
        mac: 0xffff,
        code: "F24",
    },
    RawEntry {
        usb: 0x070074,
        evdev: 0x0086,
        xkb: 0x008e,
        win: 0x0000,
        mac: 0xffff,
        code: "Open",
    },
    // USB#0x070075 Help -- see note M1 at top.
    RawEntry {
        usb: 0x070075,
        evdev: 0x008a,
        xkb: 0x0092,
        win: 0xe03b,
        mac: 0xffff,
        code: "Help",
    },
    // USB#0x070076 Keyboard Menu -- see note L2 at top.
    //.{ 0x070076, 0x0000, 0x0000, 0x0000, 0xffff, ""},
    RawEntry {
        usb: 0x070077,
        evdev: 0x0084,
        xkb: 0x008c,
        win: 0x0000,
        mac: 0xffff,
        code: "Select",
    },
    //.{ 0x070078, 0x0080, 0x0088, 0x0000, 0xffff, ""},
    RawEntry {
        usb: 0x070079,
        evdev: 0x0081,
        xkb: 0x0089,
        win: 0x0000,
        mac: 0xffff,
        code: "Again",
    },
    RawEntry {
        usb: 0x07007a,
        evdev: 0x0083,
        xkb: 0x008b,
        win: 0xe008,
        mac: 0xffff,
        code: "Undo",
    },
    RawEntry {
        usb: 0x07007b,
        evdev: 0x0089,
        xkb: 0x0091,
        win: 0xe017,
        mac: 0xffff,
        code: "Cut",
    },
    RawEntry {
        usb: 0x07007c,
        evdev: 0x0085,
        xkb: 0x008d,
        win: 0xe018,
        mac: 0xffff,
        code: "Copy",
    },
    RawEntry {
        usb: 0x07007d,
        evdev: 0x0087,
        xkb: 0x008f,
        win: 0xe00a,
        mac: 0xffff,
        code: "Paste",
    },
    RawEntry {
        usb: 0x07007e,
        evdev: 0x0088,
        xkb: 0x0090,
        win: 0x0000,
        mac: 0xffff,
        code: "Find",
    },
    RawEntry {
        usb: 0x07007f,
        evdev: 0x0071,
        xkb: 0x0079,
        win: 0xe020,
        mac: 0x004a,
        code: "AudioVolumeMute",
    },
    RawEntry {
        usb: 0x070080,
        evdev: 0x0073,
        xkb: 0x007b,
        win: 0xe030,
        mac: 0x0048,
        code: "AudioVolumeUp",
    },
    RawEntry {
        usb: 0x070081,
        evdev: 0x0072,
        xkb: 0x007a,
        win: 0xe02e,
        mac: 0x0049,
        code: "AudioVolumeDown",
    },
    //.{ 0x070082, 0x0000, 0x0000, 0x0000, 0xffff, ""},
    //.{ 0x070083, 0x0000, 0x0000, 0x0000, 0xffff, ""},
    //.{ 0x070084, 0x0000, 0x0000, 0x0000, 0xffff, ""},
    RawEntry {
        usb: 0x070085,
        evdev: 0x0079,
        xkb: 0x0081,
        win: 0x007e,
        mac: 0x005f,
        code: "NumpadComma",
    },
    // International1
    // USB#070086 is used on AS/400 keyboards. Standard Keypad_= is USB#070067.
    //.{ 0x070086, 0x0000, 0x0000, 0x0000, 0xffff, ""},
    // USB#070087 is used for Brazilian /? and Japanese _ 'ro'.
    RawEntry {
        usb: 0x070087,
        evdev: 0x0059,
        xkb: 0x0061,
        win: 0x0073,
        mac: 0x005e,
        code: "IntlRo",
    },
    // International2
    // USB#070088 is used as Japanese Hiragana/Katakana key.
    RawEntry {
        usb: 0x070088,
        evdev: 0x005d,
        xkb: 0x0065,
        win: 0x0070,
        mac: 0xffff,
        code: "KanaMode",
    },
    // International3
    // USB#070089 is used as Japanese Yen key.
    RawEntry {
        usb: 0x070089,
        evdev: 0x007c,
        xkb: 0x0084,
        win: 0x007d,
        mac: 0x005d,
        code: "IntlYen",
    },
    // International4
    // USB#07008a is used as Japanese Henkan (Convert) key.
    RawEntry {
        usb: 0x07008a,
        evdev: 0x005c,
        xkb: 0x0064,
        win: 0x0079,
        mac: 0xffff,
        code: "Convert",
    },
    // International5
    // USB#07008b is used as Japanese Muhenkan (No-convert) key.
    RawEntry {
        usb: 0x07008b,
        evdev: 0x005e,
        xkb: 0x0066,
        win: 0x007b,
        mac: 0xffff,
        code: "NonConvert",
    },
    //.{ 0x07008c, 0x005f, 0x0067, 0x005c, 0xffff, ""},
    //.{ 0x07008d, 0x0000, 0x0000, 0x0000, 0xffff, ""},
    //.{ 0x07008e, 0x0000, 0x0000, 0x0000, 0xffff, ""},
    //.{ 0x07008f, 0x0000, 0x0000, 0x0000, 0xffff, ""},

    // LANG1
    // USB#070090 is used as Korean Hangul/English toggle key, and as the Kana key
    // on the Apple Japanese keyboard.
    RawEntry {
        usb: 0x070090,
        evdev: 0x007a,
        xkb: 0x0082,
        win: 0x0072,
        mac: 0x0068,
        code: "Lang1",
    },
    // LANG2
    // USB#070091 is used as Korean Hanja conversion key, and as the Eisu key on
    // the Apple Japanese keyboard.
    RawEntry {
        usb: 0x070091,
        evdev: 0x007b,
        xkb: 0x0083,
        win: 0x0071,
        mac: 0x0066,
        code: "Lang2",
    },
    // LANG3
    // USB#070092 is used as Japanese Katakana key.
    RawEntry {
        usb: 0x070092,
        evdev: 0x005a,
        xkb: 0x0062,
        win: 0x0078,
        mac: 0xffff,
        code: "Lang3",
    },
    // LANG4
    // USB#070093 is used as Japanese Hiragana key.
    RawEntry {
        usb: 0x070093,
        evdev: 0x005b,
        xkb: 0x0063,
        win: 0x0077,
        mac: 0xffff,
        code: "Lang4",
    },
    // LANG5
    // USB#070094 is used as Japanese Zenkaku/Hankaku (Fullwidth/halfwidth) key.
    // Not mapped on Windows -- see note W1 at top.
    RawEntry {
        usb: 0x070094,
        evdev: 0x0055,
        xkb: 0x005d,
        win: 0x0000,
        mac: 0xffff,
        code: "Lang5",
    },
    //.{ 0x070095, 0x0000, 0x0000, 0x0000, 0xffff, ""},
    //.{ 0x070096, 0x0000, 0x0000, 0x0000, 0xffff, ""},
    //.{ 0x070097, 0x0000, 0x0000, 0x0000, 0xffff, ""},
    //.{ 0x070098, 0x0000, 0x0000, 0x0000, 0xffff, ""},

    //.{ 0x070099, 0x0000, 0x0000, 0x0000, 0xffff, ""},
    //.{ 0x07009a, 0x0000, 0x0000, 0x0000, 0xffff, ""},
    RawEntry {
        usb: 0x07009b,
        evdev: 0x0000,
        xkb: 0x0000,
        win: 0x0000,
        mac: 0xffff,
        code: "Abort",
    },
    // USB#0x07009c Keyboard Clear -- see note L1 at top.
    //.{ 0x07009c, 0x0000, 0x0000, 0x0000, 0xffff, ""},
    //.{ 0x07009d, 0x0000, 0x0000, 0x0000, 0xffff, ""},
    //.{ 0x07009e, 0x0000, 0x0000, 0x0000, 0xffff, ""},
    //.{ 0x07009f, 0x0000, 0x0000, 0x0000, 0xffff, ""},

    //.{ 0x0700a0, 0x0000, 0x0000, 0x0000, 0xffff, ""},
    //.{ 0x0700a1, 0x0000, 0x0000, 0x0000, 0xffff, ""},
    //.{ 0x0700a2, 0x0000, 0x0000, 0x0000, 0xffff, ""},
    // USB#0x0700a3 Props -- see note L2 at top.
    RawEntry {
        usb: 0x0700a3,
        evdev: 0x0000,
        xkb: 0x0000,
        win: 0x0000,
        mac: 0xffff,
        code: "Props",
    },
    //.{ 0x0700a4, 0x0000, 0x0000, 0x0000, 0xffff, ""},

    //.{ 0x0700b0, 0x0000, 0x0000, 0x0000, 0xffff, ""},
    //.{ 0x0700b1, 0x0000, 0x0000, 0x0000, 0xffff, ""},
    //.{ 0x0700b2, 0x0000, 0x0000, 0x0000, 0xffff, ""},
    //.{ 0x0700b3, 0x0000, 0x0000, 0x0000, 0xffff, ""},
    //.{ 0x0700b4, 0x0000, 0x0000, 0x0000, 0xffff, ""},
    //.{ 0x0700b5, 0x0000, 0x0000, 0x0000, 0xffff, ""},
    RawEntry {
        usb: 0x0700b6,
        evdev: 0x00b3,
        xkb: 0x00bb,
        win: 0x0000,
        mac: 0xffff,
        code: "NumpadParenLeft",
    },
    RawEntry {
        usb: 0x0700b7,
        evdev: 0x00b4,
        xkb: 0x00bc,
        win: 0x0000,
        mac: 0xffff,
        code: "NumpadParenRight",
    },
    //.{ 0x0700b8, 0x0000, 0x0000, 0x0000, 0xffff, ""},
    //.{ 0x0700b9, 0x0000, 0x0000, 0x0000, 0xffff, ""},
    //.{ 0x0700ba, 0x0000, 0x0000, 0x0000, 0xffff, ""},
    RawEntry {
        usb: 0x0700bb,
        evdev: 0x0000,
        xkb: 0x0000,
        win: 0x0000,
        mac: 0xffff,
        code: "NumpadBackspace",
    },
    //.{ 0x0700bc, 0x0000, 0x0000, 0x0000, 0xffff, ""},
    //.{ 0x0700bd, 0x0000, 0x0000, 0x0000, 0xffff, ""},
    //.{ 0x0700be, 0x0000, 0x0000, 0x0000, 0xffff, ""},
    //.{ 0x0700bf, 0x0000, 0x0000, 0x0000, 0xffff, ""},

    //.{ 0x0700c0, 0x0000, 0x0000, 0x0000, 0xffff, ""},
    //.{ 0x0700c1, 0x0000, 0x0000, 0x0000, 0xffff, ""},
    //.{ 0x0700c2, 0x0000, 0x0000, 0x0000, 0xffff, ""},
    //.{ 0x0700c3, 0x0000, 0x0000, 0x0000, 0xffff, ""},
    //.{ 0x0700c4, 0x0000, 0x0000, 0x0000, 0xffff, ""},
    //.{ 0x0700c5, 0x0000, 0x0000, 0x0000, 0xffff, ""},
    //.{ 0x0700c6, 0x0000, 0x0000, 0x0000, 0xffff, ""},
    //.{ 0x0700c7, 0x0000, 0x0000, 0x0000, 0xffff, ""},

    //.{ 0x0700c8, 0x0000, 0x0000, 0x0000, 0xffff, ""},
    //.{ 0x0700c9, 0x0000, 0x0000, 0x0000, 0xffff, ""},
    //.{ 0x0700ca, 0x0000, 0x0000, 0x0000, 0xffff, ""},
    //           NUMPAD_DOUBLE_VERTICAL_BAR),  // Keypad_||
    //.{ 0x0700cb, 0x0000, 0x0000, 0x0000, 0xffff, ""},
    //.{ 0x0700cc, 0x0000, 0x0000, 0x0000, 0xffff, ""},
    //.{ 0x0700cd, 0x0000, 0x0000, 0x0000, 0xffff, ""},
    //.{ 0x0700ce, 0x0000, 0x0000, 0x0000, 0xffff, ""},
    //.{ 0x0700cf, 0x0000, 0x0000, 0x0000, 0xffff, ""},
    RawEntry {
        usb: 0x0700d0,
        evdev: 0x0000,
        xkb: 0x0000,
        win: 0x0000,
        mac: 0xffff,
        code: "NumpadMemoryStore",
    },
    RawEntry {
        usb: 0x0700d1,
        evdev: 0x0000,
        xkb: 0x0000,
        win: 0x0000,
        mac: 0xffff,
        code: "NumpadMemoryRecall",
    },
    RawEntry {
        usb: 0x0700d2,
        evdev: 0x0000,
        xkb: 0x0000,
        win: 0x0000,
        mac: 0xffff,
        code: "NumpadMemoryClear",
    },
    RawEntry {
        usb: 0x0700d3,
        evdev: 0x0000,
        xkb: 0x0000,
        win: 0x0000,
        mac: 0xffff,
        code: "NumpadMemoryAdd",
    },
    RawEntry {
        usb: 0x0700d4,
        evdev: 0x0000,
        xkb: 0x0000,
        win: 0x0000,
        mac: 0xffff,
        code: "NumpadMemorySubtract",
    },
    //.{ 0x0700d5, 0x0000, 0x0000, 0x0000, 0xffff, ""},
    //.{ 0x0700d6, 0x0000, 0x0000, 0x0000, 0xffff, ""},
    RawEntry {
        usb: 0x0700d7,
        evdev: 0x0076,
        xkb: 0x007e,
        win: 0x0000,
        mac: 0xffff,
        code: "",
    },
    // USB#0x0700d8 Keypad Clear -- see note L1 at top.
    RawEntry {
        usb: 0x0700d8,
        evdev: 0x0000,
        xkb: 0x0000,
        win: 0x0000,
        mac: 0xffff,
        code: "NumpadClear",
    },
    RawEntry {
        usb: 0x0700d9,
        evdev: 0x0000,
        xkb: 0x0000,
        win: 0x0000,
        mac: 0xffff,
        code: "NumpadClearEntry",
    },
    //.{ 0x0700da, 0x0000, 0x0000, 0x0000, 0xffff, ""},
    //.{ 0x0700db, 0x0000, 0x0000, 0x0000, 0xffff, ""},
    //.{ 0x0700dc, 0x0000, 0x0000, 0x0000, 0xffff, ""},
    //.{ 0x0700dd, 0x0000, 0x0000, 0x0000, 0xffff, ""},

    // USB#0700de - #0700df are reserved.
    RawEntry {
        usb: 0x0700e0,
        evdev: 0x001d,
        xkb: 0x0025,
        win: 0x001d,
        mac: 0x003b,
        code: "ControlLeft",
    },
    RawEntry {
        usb: 0x0700e1,
        evdev: 0x002a,
        xkb: 0x0032,
        win: 0x002a,
        mac: 0x0038,
        code: "ShiftLeft",
    },
    // USB#0700e2: left Alt key (Mac left Option key).
    RawEntry {
        usb: 0x0700e2,
        evdev: 0x0038,
        xkb: 0x0040,
        win: 0x0038,
        mac: 0x003a,
        code: "AltLeft",
    },
    // USB#0700e3: left GUI key, e.g. Windows, Mac Command, ChromeOS Search.
    RawEntry {
        usb: 0x0700e3,
        evdev: 0x007d,
        xkb: 0x0085,
        win: 0xe05b,
        mac: 0x0037,
        code: "MetaLeft",
    },
    RawEntry {
        usb: 0x0700e4,
        evdev: 0x0061,
        xkb: 0x0069,
        win: 0xe01d,
        mac: 0x003e,
        code: "ControlRight",
    },
    RawEntry {
        usb: 0x0700e5,
        evdev: 0x0036,
        xkb: 0x003e,
        win: 0x0036,
        mac: 0x003c,
        code: "ShiftRight",
    },
    // USB#0700e6: right Alt key (Mac right Option key).
    RawEntry {
        usb: 0x0700e6,
        evdev: 0x0064,
        xkb: 0x006c,
        win: 0xe038,
        mac: 0x003d,
        code: "AltRight",
    },
    // USB#0700e7: right GUI key, e.g. Windows, Mac Command, ChromeOS Search.
    RawEntry {
        usb: 0x0700e7,
        evdev: 0x007e,
        xkb: 0x0086,
        win: 0xe05c,
        mac: 0x0036,
        code: "MetaRight",
    },
    // USB#0700e8 - #07ffff are reserved

    // ==================================
    // USB Usage Page 0x0c: Consumer Page
    // ==================================
    // AL = Application Launch
    // AC = Application Control

    // TODO(garykac): Many XF86 keys have multiple scancodes mapping to them.
    // We need to map all of these into a canonical USB scancode without
    // confusing the reverse-lookup - most likely by simply returning the first
    // found match.

    // TODO(garykac): Find appropriate mappings for:
    // Win#e03c Music - USB#0c0193 is AL_AVCapturePlayback
    // Win#e064 Pictures
    // XKB#0080 XF86LaunchA
    // XKB#0099 XF86Send
    // XKB#009b XF86Xfer
    // XKB#009c XF86Launch1
    // XKB#009d XF86Launch2
    // XKB... remaining XF86 keys

    // KEY_BRIGHTNESS* added in Linux 3.16
    // http://www.usb.org/developers/hidpage/HUTRR41.pdf
    //
    // Keyboard backlight/illumination spec update.
    // https://www.usb.org/sites/default/files/hutrr73_-_fn_key_and_keyboard_backlight_brightness_0.pdf
    //   USB     evdev    XKB     Win     Mac   Code
    RawEntry {
        usb: 0x0c0060,
        evdev: 0x0166,
        xkb: 0x016e,
        win: 0x0000,
        mac: 0xffff,
        code: "",
    },
    RawEntry {
        usb: 0x0c0061,
        evdev: 0x0172,
        xkb: 0x017a,
        win: 0x0000,
        mac: 0xffff,
        code: "",
    },
    RawEntry {
        usb: 0x0c006f,
        evdev: 0x00e1,
        xkb: 0x00e9,
        win: 0x0000,
        mac: 0xffff,
        code: "BrightnessUp",
    },
    RawEntry {
        usb: 0x0c0070,
        evdev: 0x00e0,
        xkb: 0x00e8,
        win: 0x0000,
        mac: 0xffff,
        code: "BrightnessDown",
    },
    RawEntry {
        usb: 0x0c0072,
        evdev: 0x01af,
        xkb: 0x01b7,
        win: 0x0000,
        mac: 0xffff,
        code: "",
    },
    RawEntry {
        usb: 0x0c0073,
        evdev: 0x0250,
        xkb: 0x0258,
        win: 0x0000,
        mac: 0xffff,
        code: "",
    },
    RawEntry {
        usb: 0x0c0074,
        evdev: 0x0251,
        xkb: 0x0259,
        win: 0x0000,
        mac: 0xffff,
        code: "",
    },
    RawEntry {
        usb: 0x0c0075,
        evdev: 0x00f4,
        xkb: 0x00fc,
        win: 0x0000,
        mac: 0xffff,
        code: "",
    },
    RawEntry {
        usb: 0x0c0079,
        evdev: 0x00e6,
        xkb: 0x00ee,
        win: 0x0000,
        mac: 0xffff,
        code: "",
    },
    RawEntry {
        usb: 0x0c007a,
        evdev: 0x00e5,
        xkb: 0x00ed,
        win: 0x0000,
        mac: 0xffff,
        code: "",
    },
    RawEntry {
        usb: 0x0c007c,
        evdev: 0x00e4,
        xkb: 0x00ec,
        win: 0x0000,
        mac: 0xffff,
        code: "",
    },
    RawEntry {
        usb: 0x0c0083,
        evdev: 0x0195,
        xkb: 0x019d,
        win: 0x0000,
        mac: 0xffff,
        code: "",
    },
    RawEntry {
        usb: 0x0c008c,
        evdev: 0x00a9,
        xkb: 0x00b1,
        win: 0x0000,
        mac: 0xffff,
        code: "",
    },
    RawEntry {
        usb: 0x0c008d,
        evdev: 0x016a,
        xkb: 0x0172,
        win: 0x0000,
        mac: 0xffff,
        code: "",
    },
    RawEntry {
        usb: 0x0c0094,
        evdev: 0x00ae,
        xkb: 0x00b6,
        win: 0x0000,
        mac: 0xffff,
        code: "",
    },
    RawEntry {
        usb: 0x0c009c,
        evdev: 0x019a,
        xkb: 0x01a2,
        win: 0x0000,
        mac: 0xffff,
        code: "",
    },
    RawEntry {
        usb: 0x0c009d,
        evdev: 0x019b,
        xkb: 0x01a3,
        win: 0x0000,
        mac: 0xffff,
        code: "",
    },
    //              USB     evdev    XKB     Win     Mac
    RawEntry {
        usb: 0x0c00b0,
        evdev: 0x00cf,
        xkb: 0x00d7,
        win: 0x0000,
        mac: 0xffff,
        code: "MediaPlay",
    },
    RawEntry {
        usb: 0x0c00b1,
        evdev: 0x00c9,
        xkb: 0x00d1,
        win: 0x0000,
        mac: 0xffff,
        code: "MediaPause",
    },
    RawEntry {
        usb: 0x0c00b2,
        evdev: 0x00a7,
        xkb: 0x00af,
        win: 0x0000,
        mac: 0xffff,
        code: "MediaRecord",
    },
    RawEntry {
        usb: 0x0c00b3,
        evdev: 0x00d0,
        xkb: 0x00d8,
        win: 0x0000,
        mac: 0xffff,
        code: "MediaFastForward",
    },
    RawEntry {
        usb: 0x0c00b4,
        evdev: 0x00a8,
        xkb: 0x00b0,
        win: 0x0000,
        mac: 0xffff,
        code: "MediaRewind",
    },
    RawEntry {
        usb: 0x0c00b5,
        evdev: 0x00a3,
        xkb: 0x00ab,
        win: 0xe019,
        mac: 0xffff,
        code: "MediaTrackNext",
    },
    RawEntry {
        usb: 0x0c00b6,
        evdev: 0x00a5,
        xkb: 0x00ad,
        win: 0xe010,
        mac: 0xffff,
        code: "MediaTrackPrevious",
    },
    RawEntry {
        usb: 0x0c00b7,
        evdev: 0x00a6,
        xkb: 0x00ae,
        win: 0xe024,
        mac: 0xffff,
        code: "MediaStop",
    },
    RawEntry {
        usb: 0x0c00b8,
        evdev: 0x00a1,
        xkb: 0x00a9,
        win: 0xe02c,
        mac: 0xffff,
        code: "Eject",
    },
    RawEntry {
        usb: 0x0c00cd,
        evdev: 0x00a4,
        xkb: 0x00ac,
        win: 0xe022,
        mac: 0xffff,
        code: "MediaPlayPause",
    },
    RawEntry {
        usb: 0x0c00cf,
        evdev: 0x0246,
        xkb: 0x024e,
        win: 0x0000,
        mac: 0xffff,
        code: "",
    },
    RawEntry {
        usb: 0x0c00d8,
        evdev: 0x024a,
        xkb: 0x0252,
        win: 0x0000,
        mac: 0xffff,
        code: "",
    },
    RawEntry {
        usb: 0x0c00d9,
        evdev: 0x0249,
        xkb: 0x0251,
        win: 0x0000,
        mac: 0xffff,
        code: "",
    },
    RawEntry {
        usb: 0x0c00e5,
        evdev: 0x00d1,
        xkb: 0x00d9,
        win: 0x0000,
        mac: 0xffff,
        code: "",
    },
    //.{ 0x0c00e6, 0x0000, 0x0000, 0x0000, 0xffff, ""},
    //.{ 0x0c0150, 0x0000, 0x0000, 0x0000, 0xffff, ""},
    //.{ 0x0c0151, 0x0000, 0x0000, 0x0000, 0xffff, ""},
    //.{ 0x0c0152, 0x0000, 0x0000, 0x0000, 0xffff, ""},
    //.{ 0x0c0153, 0x0000, 0x0000, 0x0000, 0xffff, ""},
    //.{ 0x0c0154, 0x0000, 0x0000, 0x0000, 0xffff, ""},
    //.{ 0x0c0155, 0x0000, 0x0000, 0x0000, 0xffff, ""},
    // USB#0c0183: AL Consumer Control Configuration
    RawEntry {
        usb: 0x0c0183,
        evdev: 0x00ab,
        xkb: 0x00b3,
        win: 0xe06d,
        mac: 0xffff,
        code: "MediaSelect",
    },
    RawEntry {
        usb: 0x0c0184,
        evdev: 0x01a5,
        xkb: 0x01ad,
        win: 0x0000,
        mac: 0xffff,
        code: "",
    },
    RawEntry {
        usb: 0x0c0186,
        evdev: 0x01a7,
        xkb: 0x01af,
        win: 0x0000,
        mac: 0xffff,
        code: "",
    },
    // USB#0x0c018a AL_EmailReader
    RawEntry {
        usb: 0x0c018a,
        evdev: 0x009b,
        xkb: 0x00a3,
        win: 0xe06c,
        mac: 0xffff,
        code: "LaunchMail",
    },
    // USB#0x0c018d: AL Contacts/Address Book
    RawEntry {
        usb: 0x0c018d,
        evdev: 0x01ad,
        xkb: 0x01b5,
        win: 0x0000,
        mac: 0xffff,
        code: "",
    },
    // USB#0x0c018e: AL Calendar/Schedule
    RawEntry {
        usb: 0x0c018e,
        evdev: 0x018d,
        xkb: 0x0195,
        win: 0x0000,
        mac: 0xffff,
        code: "",
    },
    // USB#0x0c018f AL Task/Project Manager
    //.{ 0x0c018f, 0x0241, 0x0249, 0x0000, 0xffff, ""},
    // USB#0x0c0190: AL Log/Journal/Timecard
    //.{ 0x0c0190, 0x0242, 0x024a, 0x0000, 0xffff, ""},
    // USB#0x0c0192: AL_Calculator
    RawEntry {
        usb: 0x0c0192,
        evdev: 0x008c,
        xkb: 0x0094,
        win: 0xe021,
        mac: 0xffff,
        code: "LaunchApp2",
    },
    // USB#0c0194: My Computer (AL_LocalMachineBrowser)
    RawEntry {
        usb: 0x0c0194,
        evdev: 0x0090,
        xkb: 0x0098,
        win: 0xe06b,
        mac: 0xffff,
        code: "LaunchApp1",
    },
    RawEntry {
        usb: 0x0c0196,
        evdev: 0x0096,
        xkb: 0x009e,
        win: 0x0000,
        mac: 0xffff,
        code: "",
    },
    RawEntry {
        usb: 0x0c019c,
        evdev: 0x01b1,
        xkb: 0x01b9,
        win: 0x0000,
        mac: 0xffff,
        code: "",
    },
    // USB#0x0c019e: AL Terminal Lock/Screensaver
    RawEntry {
        usb: 0x0c019e,
        evdev: 0x0098,
        xkb: 0x00a0,
        win: 0x0000,
        mac: 0xffff,
        code: "",
    },
    // USB#0x0c019f AL Control Panel
    RawEntry {
        usb: 0x0c019f,
        evdev: 0x0243,
        xkb: 0x024b,
        win: 0x0000,
        mac: 0xffff,
        code: "LaunchControlPanel",
    },
    // USB#0x0c01a2: AL Select Task/Application
    RawEntry {
        usb: 0x0c01a2,
        evdev: 0x0244,
        xkb: 0x024c,
        win: 0x0000,
        mac: 0xffff,
        code: "SelectTask",
    },
    // USB#0x0c01a7: AL_Documents
    RawEntry {
        usb: 0x0c01a7,
        evdev: 0x00eb,
        xkb: 0x00f3,
        win: 0x0000,
        mac: 0xffff,
        code: "",
    },
    RawEntry {
        usb: 0x0c01ab,
        evdev: 0x01b0,
        xkb: 0x01b8,
        win: 0x0000,
        mac: 0xffff,
        code: "",
    },
    // USB#0x0c01ae: AL Keyboard Layout
    RawEntry {
        usb: 0x0c01ae,
        evdev: 0x0176,
        xkb: 0x017e,
        win: 0x0000,
        mac: 0xffff,
        code: "",
    },
    RawEntry {
        usb: 0x0c01b1,
        evdev: 0x0245,
        xkb: 0x024d,
        win: 0x0000,
        mac: 0xffff,
        code: "LaunchScreenSaver",
    },
    RawEntry {
        usb: 0x0c01cb,
        evdev: 0x0247,
        xkb: 0x024f,
        win: 0x0000,
        mac: 0xffff,
        code: "LaunchAssistant",
    },
    // USB#0c01b4: Home Directory (AL_FileBrowser) (Explorer)
    //.{ 0x0c01b4, 0x0000, 0x0000, 0x0000, 0xffff, ""},
    // USB#0x0c01b7: AL Audio Browser
    RawEntry {
        usb: 0x0c01b7,
        evdev: 0x0188,
        xkb: 0x0190,
        win: 0x0000,
        mac: 0xffff,
        code: "",
    },
    // USB#0x0c0201: AC New
    RawEntry {
        usb: 0x0c0201,
        evdev: 0x00b5,
        xkb: 0x00bd,
        win: 0x0000,
        mac: 0xffff,
        code: "",
    },
    // USB#0x0c0203: AC Close
    RawEntry {
        usb: 0x0c0203,
        evdev: 0x00ce,
        xkb: 0x00d6,
        win: 0x0000,
        mac: 0xffff,
        code: "",
    },
    // USB#0x0c0207: AC Close
    RawEntry {
        usb: 0x0c0207,
        evdev: 0x00ea,
        xkb: 0x00f2,
        win: 0x0000,
        mac: 0xffff,
        code: "",
    },
    // USB#0x0c0208: AC Print
    RawEntry {
        usb: 0x0c0208,
        evdev: 0x00d2,
        xkb: 0x00da,
        win: 0x0000,
        mac: 0xffff,
        code: "",
    },
    // USB#0x0c0221:  AC_Search
    RawEntry {
        usb: 0x0c0221,
        evdev: 0x00d9,
        xkb: 0x00e1,
        win: 0xe065,
        mac: 0xffff,
        code: "BrowserSearch",
    },
    // USB#0x0c0223:  AC_Home
    RawEntry {
        usb: 0x0c0223,
        evdev: 0x00ac,
        xkb: 0x00b4,
        win: 0xe032,
        mac: 0xffff,
        code: "BrowserHome",
    },
    // USB#0x0c0224:  AC_Back
    RawEntry {
        usb: 0x0c0224,
        evdev: 0x009e,
        xkb: 0x00a6,
        win: 0xe06a,
        mac: 0xffff,
        code: "BrowserBack",
    },
    // USB#0x0c0225:  AC_Forward
    RawEntry {
        usb: 0x0c0225,
        evdev: 0x009f,
        xkb: 0x00a7,
        win: 0xe069,
        mac: 0xffff,
        code: "BrowserForward",
    },
    // USB#0x0c0226:  AC_Stop
    RawEntry {
        usb: 0x0c0226,
        evdev: 0x0080,
        xkb: 0x0088,
        win: 0xe068,
        mac: 0xffff,
        code: "BrowserStop",
    },
    // USB#0x0c0227:  AC_Refresh (Reload)
    RawEntry {
        usb: 0x0c0227,
        evdev: 0x00ad,
        xkb: 0x00b5,
        win: 0xe067,
        mac: 0xffff,
        code: "BrowserRefresh",
    },
    // USB#0x0c022a:  AC_Bookmarks (Favorites)
    RawEntry {
        usb: 0x0c022a,
        evdev: 0x009c,
        xkb: 0x00a4,
        win: 0xe066,
        mac: 0xffff,
        code: "BrowserFavorites",
    },
    RawEntry {
        usb: 0x0c022d,
        evdev: 0x01a2,
        xkb: 0x01aa,
        win: 0x0000,
        mac: 0xffff,
        code: "",
    },
    RawEntry {
        usb: 0x0c022e,
        evdev: 0x01a3,
        xkb: 0x01ab,
        win: 0x0000,
        mac: 0xffff,
        code: "",
    },
    // USB#0x0c0230:  AC Full Screen View
    //.{ 0x0c0230, 0x0000, 0x0000, 0x0000, 0xffff, ""},
    // USB#0x0c0231:  AC Normal View
    //.{ 0x0c0231, 0x0000, 0x0000, 0x0000, 0xffff, ""},
    RawEntry {
        usb: 0x0c0232,
        evdev: 0x0174,
        xkb: 0x017c,
        win: 0x0000,
        mac: 0xffff,
        code: "ZoomToggle",
    },
    // USB#0x0c0279:  AC Redo/Repeat
    RawEntry {
        usb: 0x0c0279,
        evdev: 0x00b6,
        xkb: 0x00be,
        win: 0x0000,
        mac: 0xffff,
        code: "",
    },
    // USB#0x0c0289:  AC_Reply
    RawEntry {
        usb: 0x0c0289,
        evdev: 0x00e8,
        xkb: 0x00f0,
        win: 0x0000,
        mac: 0xffff,
        code: "MailReply",
    },
    // USB#0x0c028b:  AC_ForwardMsg (MailForward)
    RawEntry {
        usb: 0x0c028b,
        evdev: 0x00e9,
        xkb: 0x00f1,
        win: 0x0000,
        mac: 0xffff,
        code: "MailForward",
    },
    // USB#0x0c028c:  AC_Send
    RawEntry {
        usb: 0x0c028c,
        evdev: 0x00e7,
        xkb: 0x00ef,
        win: 0x0000,
        mac: 0xffff,
        code: "MailSend",
    },
    // USB#0x0c029d:  AC Next Keyboard Layout Select
    RawEntry {
        usb: 0x0c029d,
        evdev: 0x0248,
        xkb: 0x0250,
        win: 0x0000,
        mac: 0xffff,
        code: "KeyboardLayoutSelect",
    },
    RawEntry {
        usb: 0x0c029f,
        evdev: 0x0078,
        xkb: 0x0080,
        win: 0x0000,
        mac: 0xffff,
        code: "ShowAllWindows",
    },
    RawEntry {
        usb: 0x0c02a2,
        evdev: 0x00cc,
        xkb: 0x00d4,
        win: 0x0000,
        mac: 0xffff,
        code: "",
    },
    RawEntry {
        usb: 0x0c02d0,
        evdev: 0x0279,
        xkb: 0x0281,
        win: 0x0000,
        mac: 0xffff,
        code: "",
    },
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entries_cover_every_raw_entry() {
        assert_eq!(entries().len(), RAW_ENTRIES.len());
    }

    #[test]
    fn code_lookup_uses_the_w3c_table() {
        assert_eq!(key_from_code("KeyA"), Some(Key::KeyA));
        assert_eq!(key_from_code("Digit1"), Some(Key::Digit1));
        assert_eq!(key_from_code("ArrowLeft"), Some(Key::ArrowLeft));
        assert_eq!(key_from_code("Numpad0"), Some(Key::Numpad0));
        assert_eq!(key_from_code("NoSuchCode"), None);
    }

    #[test]
    fn entry_lookups_round_trip() {
        let entry = entry_by_code("KeyA").expect("KeyA entry");
        assert_eq!(entry.key, Key::KeyA);
        assert_eq!(entry.usb, 0x070004);
        assert_eq!(entry_by_native(entry.native), Some(entry));
    }
}
