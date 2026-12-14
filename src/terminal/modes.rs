//! Terminal modes supported by Ghostty and the types that track their state.
//!
//! This is a port of `src/terminal/modes.zig`. It contains the mode table, the
//! [`ModeTag`] key used to identify a mode, the packed bit set [`ModePacked`],
//! and the more general [`ModeState`], which tracks current, saved, and default
//! values and produces DECRPM reports.
//!
//! # Divergence from Ghostty
//!
//! - Ghostty generates the mode enum, packed struct, and lookup table at
//!   comptime. Rust has no equivalent machinery here, so [`Mode`] is a plain
//!   `#[repr(u16)]` enum whose discriminants are the exact tag bits Ghostty
//!   bit-casts to (`value` in the low 15 bits, the ANSI flag in bit 15). A
//!   single entry table drives names, defaults, and configurability.
//! - Rust has no `u15`, so [`ModeTag::value`] is a `u16` that callers must keep
//!   at or below [`ModeTag::MAX_VALUE`]. `ModeTag.Backing` becomes a plain
//!   `u16`, and [`ModeTag::to_bits`] / [`ModeTag::from_bits`] replace Zig's
//!   `@bitCast` round trip; `from_bits` masks the high bit into
//!   [`ModeTag::ansi`].
//! - [`ModePacked`] is a `u64` bitfield with [`ModePacked::get`] and
//!   [`ModePacked::set`] instead of a generated packed struct of named `bool`
//!   fields. It remains exactly 8 bytes, and defaults are applied the same way.
//! - Zig's nested `Report.Tag` and `Report.State` types are flattened to
//!   [`ReportTag`] and [`ReportState`], since Rust cannot declare types inside
//!   an `impl` block.
//! - `Report.encode` writes to any [`std::fmt::Write`] rather than a
//!   `std::Io.Writer`.
//! - The `ghostty/vt.h Mode` test and `Report.State`'s C integer type are
//!   C-ABI concerns and are not ported; they belong to the C bindings layer.
//! - The `132_column` variant is named [`Mode::Column132`] because a Rust
//!   identifier cannot start with a digit. [`Mode::name`] still returns
//!   `"132_column"`.

use std::fmt;

use crate::terminal::mouse;

pub(super) const MOUSE_EVENT_MODES: [Mode; 4] = [
    Mode::MouseEventX10,
    Mode::MouseEventNormal,
    Mode::MouseEventButton,
    Mode::MouseEventAny,
];

pub(super) const MOUSE_FORMAT_MODES: [Mode; 4] = [
    Mode::MouseFormatUtf8,
    Mode::MouseFormatSgr,
    Mode::MouseFormatUrxvt,
    Mode::MouseFormatSgrPixels,
];

/// A struct that maintains the state of all the settable modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ModeState {
    /// The values of the current modes.
    pub values: ModePacked,

    /// The saved values. We only allow saving each mode once.
    ///
    /// This is in line with other terminals that implement XTSAVE and
    /// XTRESTORE. We can improve this in the future if it becomes a real-world
    /// issue, but we need to be aware of a DoS vector.
    pub saved: ModePacked,

    /// The default values for the modes, used to reset the modes to their
    /// default values during reset.
    pub default: ModePacked,
}

impl ModeState {
    /// Reset the modes to their default values. This also clears the saved
    /// state.
    pub fn reset(&mut self) {
        self.values = self.default;
        self.saved = ModePacked::default();
    }

    /// Set a mode to a value.
    pub const fn set(&mut self, mode: Mode, value: bool) {
        self.values.set(mode, value);
    }

    /// Set the reset default and current value for a mode.
    pub const fn set_default(&mut self, mode: Mode, value: bool) {
        self.values.set(mode, value);
        self.default.set(mode, value);
    }

    /// Get the value of a mode.
    pub const fn get(&self, mode: Mode) -> bool {
        self.values.get(mode)
    }

    /// Get the value a mode is reset to.
    pub const fn get_default(&self, mode: Mode) -> bool {
        self.default.get(mode)
    }

    /// Save the state of the given mode. This can then be restored with
    /// [`ModeState::restore`]. This will only be accurate if the previous mode
    /// was saved exactly once and not restored. Otherwise this will just keep
    /// restoring the last stored value in memory.
    pub const fn save(&mut self, mode: Mode) {
        let value = self.values.get(mode);
        self.saved.set(mode, value);
    }

    /// See [`ModeState::save`]. This returns the restored value.
    pub const fn restore(&mut self, mode: Mode) -> bool {
        let value = self.saved.get(mode);
        self.values.set(mode, value);
        value
    }

    /// Return a DECRPM report for the given mode tag.
    ///
    /// If the tag does not correspond to a known mode, the report state is
    /// [`ReportState::NotRecognized`], except for the permanently-reset modes
    /// below.
    pub fn get_report(&self, tag: ReportTag) -> Report {
        // DECECM (Erase Color Mode, DEC private mode 117) controls whether
        // erasing and scrolling use the default background or the active
        // background color. Ghostty's behavior is fixed equivalent to DECECM
        // reset, and DECRQM has a "permanently reset" response for recognized
        // modes that cannot be changed. Report that instead of "not recognized"
        // so applications can query and adapt to Ghostty's erase-color
        // behavior.
        //
        // See VT520/VT525 Programmer Information, "Erase Color" and
        // DECRQM/DECRPM:
        // https://web.mit.edu/dosathena/doc/www/ek-vt520-rm.pdf
        if !tag.ansi && tag.value == 117 {
            return Report {
                tag,
                state: ReportState::PermanentlyReset,
            };
        }

        // These unimplemented ANSI modes report fixed reset, matching xterm:
        // GATM, SRTM, VEM, HEM, PUM, FEAM, FETM, MATM, TTM, SATM, TSM, EBM.
        // Report permanently_reset instead of not_recognized so DECRQM callers
        // hear "unsupported" rather than "unknown".
        //
        // None of these may gain a settable mode table entry without leaving
        // this list first; the const check below enforces that.
        if tag.ansi
            && matches!(
                tag.value,
                1 | 5 | 7 | 10 | 11 | 13 | 14 | 15 | 16 | 17 | 18 | 19
            )
        {
            return Report {
                tag,
                state: ReportState::PermanentlyReset,
            };
        }

        let Some(mode) = mode_from_int(tag.value, tag.ansi) else {
            return Report {
                tag,
                state: ReportState::NotRecognized,
            };
        };
        Report {
            tag,
            state: if self.get(mode) {
                ReportState::Set
            } else {
                ReportState::Reset
            },
        }
    }
}

/// A packed set of all the settable modes.
///
/// This shouldn't be used directly but rather through [`ModeState`]. The bit
/// for a mode is its position in the mode table, so the whole set fits in one
/// `u64` as it does in Ghostty's generated packed struct.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModePacked {
    bits: u64,
}

impl ModePacked {
    /// Set a mode to a value.
    pub const fn set(&mut self, mode: Mode, value: bool) {
        let bit = 1u64 << mode.entry_index();
        if value {
            self.bits |= bit;
        } else {
            self.bits &= !bit;
        }
    }

    /// Get the value of a mode.
    pub const fn get(self, mode: Mode) -> bool {
        self.bits & (1u64 << mode.entry_index()) != 0
    }
}

impl Default for ModePacked {
    fn default() -> Self {
        let mut packed = Self { bits: 0 };
        let mut i = 0;
        while i < MODE_ENTRIES.len() {
            if MODE_ENTRIES[i].default {
                packed.bits |= 1u64 << i;
            }
            i += 1;
        }
        packed
    }
}

/// A terminal mode.
///
/// The numeric value of each variant is the [`ModeTag`] bits, not the mode
/// number that appears in a control sequence. Use [`ModeTag::from_mode`] to
/// get the number and ANSI/DEC distinction.
#[repr(u16)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Mode {
    // ANSI
    DisableKeyboard = 0x8002, // KAM
    Insert = 0x8004,
    SendReceiveMode = 0x800C, // SRM
    Linefeed = 0x8014,

    // DEC
    CursorKeys = 1, // DECCKM
    Column132 = 3,
    SlowScroll = 4,
    ReverseColors = 5,
    Origin = 6,
    Wraparound = 7,
    Autorepeat = 8,
    MouseEventX10 = 9,
    CursorBlinking = 12,
    CursorVisible = 25,
    EnableMode3 = 40,
    ReverseWrap = 45,
    AltScreenLegacy = 47,
    KeypadKeys = 66,
    BackarrowKeyMode = 67,
    EnableLeftAndRightMargin = 69,
    MouseEventNormal = 1000,
    MouseEventButton = 1002,
    MouseEventAny = 1003,
    FocusEvent = 1004,
    MouseFormatUtf8 = 1005,
    MouseFormatSgr = 1006,
    MouseAlternateScroll = 1007,
    MouseFormatUrxvt = 1015,
    MouseFormatSgrPixels = 1016,
    IgnoreKeypadWithNumlock = 1035,
    AltEscPrefix = 1036,
    AltSendsEscape = 1039,
    ReverseWrapExtended = 1045,
    AltScreen = 1047,
    SaveCursor = 1048,
    AltScreenSaveCursorClearEnter = 1049,
    BracketedPaste = 2004,
    SynchronizedOutput = 2026,
    GraphemeCluster = 2027,
    ReportColorScheme = 2031,
    ReportVisibility = 2033,
    InBandSizeReports = 2048,
    KittyPasteEvents = 5522,
}

impl Mode {
    /// The index of this mode in [`MODE_ENTRIES`], also its bit position in
    /// [`ModePacked`].
    const fn entry_index(self) -> usize {
        let mut i = 0;
        while i < MODE_ENTRIES.len() {
            if MODE_ENTRIES[i].mode as u16 == self as u16 {
                return i;
            }
            i += 1;
        }
        unreachable!()
    }

    /// The table entry for this mode.
    const fn entry(self) -> &'static ModeEntry {
        &MODE_ENTRIES[self.entry_index()]
    }

    /// The upstream Ghostty name of this mode.
    pub const fn name(self) -> &'static str {
        self.entry().name
    }

    /// Decode a mode from its packed tag bits.
    ///
    /// This replaces Ghostty's comptime-generated sorted integer set lookup.
    const fn from_bits(bits: u16) -> Option<Self> {
        Some(match bits {
            0x8002 => Self::DisableKeyboard,
            0x8004 => Self::Insert,
            0x800C => Self::SendReceiveMode,
            0x8014 => Self::Linefeed,

            1 => Self::CursorKeys,
            3 => Self::Column132,
            4 => Self::SlowScroll,
            5 => Self::ReverseColors,
            6 => Self::Origin,
            7 => Self::Wraparound,
            8 => Self::Autorepeat,
            9 => Self::MouseEventX10,
            12 => Self::CursorBlinking,
            25 => Self::CursorVisible,
            40 => Self::EnableMode3,
            45 => Self::ReverseWrap,
            47 => Self::AltScreenLegacy,
            66 => Self::KeypadKeys,
            67 => Self::BackarrowKeyMode,
            69 => Self::EnableLeftAndRightMargin,
            1000 => Self::MouseEventNormal,
            1002 => Self::MouseEventButton,
            1003 => Self::MouseEventAny,
            1004 => Self::FocusEvent,
            1005 => Self::MouseFormatUtf8,
            1006 => Self::MouseFormatSgr,
            1007 => Self::MouseAlternateScroll,
            1015 => Self::MouseFormatUrxvt,
            1016 => Self::MouseFormatSgrPixels,
            1035 => Self::IgnoreKeypadWithNumlock,
            1036 => Self::AltEscPrefix,
            1039 => Self::AltSendsEscape,
            1045 => Self::ReverseWrapExtended,
            1047 => Self::AltScreen,
            1048 => Self::SaveCursor,
            1049 => Self::AltScreenSaveCursorClearEnter,
            2004 => Self::BracketedPaste,
            2026 => Self::SynchronizedOutput,
            2027 => Self::GraphemeCluster,
            2031 => Self::ReportColorScheme,
            2033 => Self::ReportVisibility,
            2048 => Self::InBandSizeReports,
            5522 => Self::KittyPasteEvents,
            _ => return None,
        })
    }

    pub(super) const fn mouse_event(self) -> Option<mouse::Event> {
        Some(match self {
            Self::MouseEventX10 => mouse::Event::X10,
            Self::MouseEventNormal => mouse::Event::Normal,
            Self::MouseEventButton => mouse::Event::Button,
            Self::MouseEventAny => mouse::Event::Any,
            _ => return None,
        })
    }

    pub(super) const fn mouse_format(self) -> Option<mouse::Format> {
        Some(match self {
            Self::MouseFormatUtf8 => mouse::Format::Utf8,
            Self::MouseFormatSgr => mouse::Format::Sgr,
            Self::MouseFormatUrxvt => mouse::Format::Urxvt,
            Self::MouseFormatSgrPixels => mouse::Format::SgrPixels,
            _ => return None,
        })
    }
}

/// The tag type for our enum is a `u16`, but we use separate fields in order to
/// pack the ANSI bit into the tag.
///
/// Zig uses a packed struct with a `u15` `value`; Rust has no `u15`, so `value`
/// is a `u16` that must be at most [`ModeTag::MAX_VALUE`]. The low 15 bits are
/// the mode number and bit 15 is the ANSI flag, so [`ModeTag::to_bits`]
/// round-trips through a `u16` exactly like Zig's `@bitCast`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct ModeTag {
    pub value: u16,
    pub ansi: bool,
}

impl ModeTag {
    /// The largest mode number that fits in the 15-bit `value` field.
    pub const MAX_VALUE: u16 = 0x7FFF;

    /// Build a tag from a mode.
    pub const fn from_mode(mode: Mode) -> Self {
        Self::from_bits(mode as u16)
    }

    /// Build a tag from its packed `u16` representation.
    pub const fn from_bits(bits: u16) -> Self {
        Self {
            value: bits & Self::MAX_VALUE,
            ansi: bits & 0x8000 != 0,
        }
    }

    /// The packed `u16` representation of this tag.
    pub const fn to_bits(self) -> u16 {
        self.value | if self.ansi { 0x8000 } else { 0 }
    }
}

/// Returns the mode for a mode number as it appears in a control sequence, or
/// `None` if the mode is unknown or disabled.
///
/// ANSI and DEC private modes are numbered separately, so the same number can
/// mean two different modes. `ansi` selects which one. For example,
/// `CSI ? 4 h` is `mode_from_int(4, false)` (slow scroll) and `CSI 4 h` is
/// `mode_from_int(4, true)` (insert).
pub fn mode_from_int(v: u16, ansi: bool) -> Option<Mode> {
    // ModeTag stores the number in 15 bits. A larger number can't be a known
    // mode, and packing it below would spill into the ANSI bit.
    if v > ModeTag::MAX_VALUE {
        return None;
    }

    // This runs for every mode that is set, reset, or queried, so we use the
    // explicit tag lookup instead of comparing against each entry in turn.
    let tag = ModeTag { value: v, ansi };
    let mode = Mode::from_bits(tag.to_bits())?;

    // Ghostty skips the disabled check entirely when no entry is disabled.
    if ANY_ENTRY_DISABLED && mode.entry().disabled {
        return None;
    }

    Some(mode)
}

/// Whether an embedder may safely configure this bit as reset policy.
///
/// This excludes modes whose set/reset operations have side effects beyond
/// changing the mode bit; those must use their semantic configuration API.
pub const fn default_configurable(mode: Mode) -> bool {
    mode.entry().default_configurable
}

/// A single entry of a possible mode we support. This drives the mode table.
struct ModeEntry {
    name: &'static str,
    mode: Mode,
    value: u16,
    /// True if this is an ANSI mode, false if it is a DEC mode
    /// (`?`-prefixed).
    ansi: bool,
    default: bool,
    /// If true, this mode is disabled and Ghostty will not allow it to be set
    /// or queried. The mode enum still has it, allowing Ghostty developers to
    /// develop a mode without exposing it to real users.
    disabled: bool,
    /// Whether an embedder may safely configure this bit as reset policy.
    default_configurable: bool,
}

/// Build an entry from its name and mode, with the value and ANSI flag derived
/// from the mode's tag bits and all flags at their Ghostty defaults.
const fn entry(name: &'static str, mode: Mode) -> ModeEntry {
    let bits = mode as u16;
    ModeEntry {
        name,
        mode,
        value: bits & ModeTag::MAX_VALUE,
        ansi: bits & 0x8000 != 0,
        default: false,
        disabled: false,
        default_configurable: true,
    }
}

/// The full list of available entries, in the same order as Ghostty.
///
/// For documentation see how they're used within Ghostty or google their
/// values. It is not valuable to redocument them all here.
const MODE_ENTRIES: [ModeEntry; 43] = [
    // ANSI
    entry("disable_keyboard", Mode::DisableKeyboard), // KAM
    entry("insert", Mode::Insert),
    ModeEntry {
        default: true,
        ..entry("send_receive_mode", Mode::SendReceiveMode) // SRM
    },
    entry("linefeed", Mode::Linefeed),
    // DEC
    entry("cursor_keys", Mode::CursorKeys), // DECCKM
    ModeEntry {
        default_configurable: false,
        ..entry("132_column", Mode::Column132)
    },
    entry("slow_scroll", Mode::SlowScroll),
    entry("reverse_colors", Mode::ReverseColors),
    ModeEntry {
        default_configurable: false,
        ..entry("origin", Mode::Origin)
    },
    ModeEntry {
        default: true,
        ..entry("wraparound", Mode::Wraparound)
    },
    entry("autorepeat", Mode::Autorepeat),
    ModeEntry {
        default_configurable: false,
        ..entry("mouse_event_x10", Mode::MouseEventX10)
    },
    ModeEntry {
        default_configurable: false,
        ..entry("cursor_blinking", Mode::CursorBlinking)
    },
    ModeEntry {
        default: true,
        ..entry("cursor_visible", Mode::CursorVisible)
    },
    entry("enable_mode_3", Mode::EnableMode3),
    entry("reverse_wrap", Mode::ReverseWrap),
    ModeEntry {
        default_configurable: false,
        ..entry("alt_screen_legacy", Mode::AltScreenLegacy)
    },
    entry("keypad_keys", Mode::KeypadKeys),
    // DEC Backarrow Key Mode (DECBKM)
    // See https://vt100.net/dec/ek-vt3xx-tp-002.pdf page 170
    // If `false` (the default), `backspace` emits 0x7f
    // If `true`, `backspace` emits 0x08
    entry("backarrow_key_mode", Mode::BackarrowKeyMode),
    ModeEntry {
        default_configurable: false,
        ..entry(
            "enable_left_and_right_margin",
            Mode::EnableLeftAndRightMargin,
        )
    },
    ModeEntry {
        default_configurable: false,
        ..entry("mouse_event_normal", Mode::MouseEventNormal)
    },
    ModeEntry {
        default_configurable: false,
        ..entry("mouse_event_button", Mode::MouseEventButton)
    },
    ModeEntry {
        default_configurable: false,
        ..entry("mouse_event_any", Mode::MouseEventAny)
    },
    entry("focus_event", Mode::FocusEvent),
    ModeEntry {
        default_configurable: false,
        ..entry("mouse_format_utf8", Mode::MouseFormatUtf8)
    },
    ModeEntry {
        default_configurable: false,
        ..entry("mouse_format_sgr", Mode::MouseFormatSgr)
    },
    ModeEntry {
        default: true,
        ..entry("mouse_alternate_scroll", Mode::MouseAlternateScroll)
    },
    ModeEntry {
        default_configurable: false,
        ..entry("mouse_format_urxvt", Mode::MouseFormatUrxvt)
    },
    ModeEntry {
        default_configurable: false,
        ..entry("mouse_format_sgr_pixels", Mode::MouseFormatSgrPixels)
    },
    ModeEntry {
        default: true,
        ..entry("ignore_keypad_with_numlock", Mode::IgnoreKeypadWithNumlock)
    },
    ModeEntry {
        default: true,
        ..entry("alt_esc_prefix", Mode::AltEscPrefix)
    },
    entry("alt_sends_escape", Mode::AltSendsEscape),
    entry("reverse_wrap_extended", Mode::ReverseWrapExtended),
    ModeEntry {
        default_configurable: false,
        ..entry("alt_screen", Mode::AltScreen)
    },
    ModeEntry {
        default_configurable: false,
        ..entry("save_cursor", Mode::SaveCursor)
    },
    ModeEntry {
        default_configurable: false,
        ..entry(
            "alt_screen_save_cursor_clear_enter",
            Mode::AltScreenSaveCursorClearEnter,
        )
    },
    entry("bracketed_paste", Mode::BracketedPaste),
    ModeEntry {
        default_configurable: false,
        ..entry("synchronized_output", Mode::SynchronizedOutput)
    },
    entry("grapheme_cluster", Mode::GraphemeCluster),
    entry("report_color_scheme", Mode::ReportColorScheme),
    ModeEntry {
        default_configurable: false,
        ..entry("report_visibility", Mode::ReportVisibility)
    },
    entry("in_band_size_reports", Mode::InBandSizeReports),
    // Kitty clipboard protocol paste events. When set, a user-initiated
    // paste sends an unsolicited OSC 5522 targets listing with a
    // one-time password instead of pasting the text.
    // See https://sw.kovidgoyal.net/kitty/clipboard/
    entry("kitty_paste_events", Mode::KittyPasteEvents),
];

/// True if any entry is disabled. When false, [`mode_from_int`] skips the
/// disabled check entirely, like Ghostty's `entries_any_disabled`.
const ANY_ENTRY_DISABLED: bool = {
    let mut i = 0;
    let mut any = false;
    while i < MODE_ENTRIES.len() {
        any |= MODE_ENTRIES[i].disabled;
        i += 1;
    }
    any
};

// The ANSI modes reported as permanently reset must not also exist in the mode
// table, or a real settable mode would be reported as unchangeable.
const _: () = {
    let mut i = 0;
    while i < MODE_ENTRIES.len() {
        let table_entry = &MODE_ENTRIES[i];
        if table_entry.ansi {
            assert!(
                !matches!(
                    table_entry.value,
                    1 | 5 | 7 | 10 | 11 | 13 | 14 | 15 | 16 | 17 | 18 | 19
                ),
                "ANSI mode is in the mode table and must not be reported as permanently reset"
            );
        }
        i += 1;
    }
};

/// A DECRPM mode report response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Report {
    pub tag: ReportTag,
    pub state: ReportState,
}

impl Report {
    /// The maximum encoded size of a report.
    ///
    /// Ghostty computes this by encoding the largest possible report at
    /// comptime: `ESC [ ? 65535 ; 4 $ y`.
    pub const MAX_SIZE: usize = 12;

    /// Encode the DECRPM report sequence.
    pub fn encode<W: fmt::Write>(&self, writer: &mut W) -> fmt::Result {
        write!(
            writer,
            "\x1b[{}{};{}$y",
            if self.tag.ansi { "" } else { "?" },
            self.tag.value,
            self.state as u8,
        )
    }
}

/// A mode report query identifier.
///
/// This is `Report.Tag` in Ghostty. A query identifier can use the full parser
/// parameter range. Keep it separate from [`ModeTag`], which packs supported
/// modes and the ANSI flag into a `u16` and is also used by the public C API.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ReportTag {
    pub value: u16,
    pub ansi: bool,
}

impl ReportTag {
    /// Build a report tag from a mode.
    pub const fn from_mode(mode: Mode) -> Self {
        let tag = ModeTag::from_mode(mode);
        Self {
            value: tag.value,
            ansi: tag.ansi,
        }
    }
}

/// The state of a mode as reported in a DECRPM response.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReportState {
    NotRecognized = 0,
    Set = 1,
    Reset = 2,
    PermanentlySet = 3,
    PermanentlyReset = 4,
}

#[cfg(test)]
mod tests {
    use std::mem::size_of;

    use super::*;

    #[test]
    fn mode_packed_size() {
        // We have this here so that we explicitly fail when we change the
        // size of modes. The size of modes is NOT particularly important,
        // we just want to be mentally aware when it happens.
        assert_eq!(8, size_of::<ModePacked>());
    }

    // The upstream `ghostty/vt.h Mode` test checks that every mode has a
    // `GHOSTTY_MODE_*` macro in the C header. That is a C-ABI concern and is
    // not ported.

    #[test]
    fn mode_tag_order() {
        let tag = ModeTag {
            value: 1,
            ansi: false,
        };
        assert_eq!(1, tag.to_bits());
    }

    #[test]
    fn mode_from_int_lookup() {
        assert_eq!(Some(Mode::Insert), mode_from_int(4, true));
        assert_eq!(None, mode_from_int(9, true));
        assert_eq!(Some(Mode::MouseEventX10), mode_from_int(9, false));
        assert_eq!(None, mode_from_int(14, true));

        // Numbers too large for the tag must not be mistaken for an ANSI mode.
        assert_eq!(None, mode_from_int(4 | 0x8000, false));
        assert_eq!(None, mode_from_int(u16::MAX, true));
    }

    #[test]
    fn mode_from_int_matches_entries_exhaustively() {
        // Compare every possible input against a plain scan of the entries.
        for ansi in [false, true] {
            for v in 0..=u16::MAX {
                let expected = MODE_ENTRIES
                    .iter()
                    .find(|entry| !entry.disabled && entry.value == v && entry.ansi == ansi)
                    .map(|entry| entry.mode);
                assert_eq!(expected, mode_from_int(v, ansi), "v={v} ansi={ansi}");
            }
        }
    }

    #[test]
    fn mode_state() {
        let mut state = ModeState::default();

        // Normal set/get
        assert!(!state.get(Mode::CursorKeys));
        state.set(Mode::CursorKeys, true);
        assert!(state.get(Mode::CursorKeys));

        // Save/restore
        state.save(Mode::CursorKeys);
        state.set(Mode::CursorKeys, false);
        assert!(!state.get(Mode::CursorKeys));
        assert!(state.restore(Mode::CursorKeys));
        assert!(state.get(Mode::CursorKeys));
    }

    #[test]
    fn mode_state_set_default_updates_current_and_reset_value() {
        let mut state = ModeState::default();

        state.set_default(Mode::GraphemeCluster, true);
        assert!(state.get(Mode::GraphemeCluster));
        assert!(state.default.get(Mode::GraphemeCluster));

        state.set(Mode::GraphemeCluster, false);
        assert!(!state.get(Mode::GraphemeCluster));
        assert!(state.default.get(Mode::GraphemeCluster));

        state.set_default(Mode::GraphemeCluster, true);
        assert!(state.get(Mode::GraphemeCluster));

        state.set(Mode::GraphemeCluster, false);
        state.reset();
        assert!(state.get(Mode::GraphemeCluster));
    }

    #[test]
    fn default_configurable_modes() {
        assert!(default_configurable(Mode::GraphemeCluster));
        assert!(default_configurable(Mode::Wraparound));
        assert!(!default_configurable(Mode::AltScreen));
        assert!(!default_configurable(Mode::CursorBlinking));
    }

    #[test]
    fn get_report_known_dec_mode() {
        let mut state = ModeState::default();
        let report = state.get_report(ReportTag {
            value: 1,
            ansi: false,
        });
        assert_eq!(ReportState::Reset, report.state);
        assert!(!report.tag.ansi);
        assert_eq!(1, report.tag.value);

        state.set(Mode::CursorKeys, true);
        let report = state.get_report(ReportTag {
            value: 1,
            ansi: false,
        });
        assert_eq!(ReportState::Set, report.state);
    }

    #[test]
    fn get_report_known_ansi_mode() {
        let mut state = ModeState::default();
        state.set(Mode::Insert, true);
        let report = state.get_report(ReportTag {
            value: 4,
            ansi: true,
        });
        assert_eq!(ReportState::Set, report.state);
        assert!(report.tag.ansi);
    }

    #[test]
    fn get_report_dececm_permanently_reset() {
        let state = ModeState::default();
        let report = state.get_report(ReportTag {
            value: 117,
            ansi: false,
        });
        assert_eq!(ReportState::PermanentlyReset, report.state);
        assert!(!report.tag.ansi);
    }

    #[test]
    fn get_report_unsupported_ansi_modes_permanently_reset() {
        let state = ModeState::default();
        // GATM, SRTM, VEM, HEM, PUM, FEAM, FETM, MATM, TTM, SATM, TSM, EBM.
        for value in [1, 5, 7, 10, 11, 13, 14, 15, 16, 17, 18, 19] {
            // None of these may gain a settable mode table entry without
            // leaving this list first.
            assert_eq!(None, mode_from_int(value, true));
            let report = state.get_report(ReportTag { value, ansi: true });
            assert_eq!(ReportState::PermanentlyReset, report.state);
            assert!(report.tag.ansi);
            assert_eq!(value, report.tag.value);
        }

        // An unlisted ANSI mode is still unknown, not permanently reset.
        let unknown = state.get_report(ReportTag {
            value: 9,
            ansi: true,
        });
        assert_eq!(ReportState::NotRecognized, unknown.state);
    }

    #[test]
    fn get_report_unknown_mode() {
        let state = ModeState::default();
        let report = state.get_report(ReportTag {
            value: 9999,
            ansi: false,
        });
        assert_eq!(ReportState::NotRecognized, report.state);
    }

    #[test]
    fn report_encode_dec_mode_set() {
        let mut buf = String::new();
        let report = Report {
            tag: ReportTag {
                value: 1,
                ansi: false,
            },
            state: ReportState::Set,
        };
        report.encode(&mut buf).unwrap();
        assert_eq!("\x1b[?1;1$y", buf);
    }

    #[test]
    fn report_encode_dec_mode_reset() {
        let mut buf = String::new();
        let report = Report {
            tag: ReportTag {
                value: 1,
                ansi: false,
            },
            state: ReportState::Reset,
        };
        report.encode(&mut buf).unwrap();
        assert_eq!("\x1b[?1;2$y", buf);
    }

    #[test]
    fn report_encode_ansi_mode() {
        let mut buf = String::new();
        let report = Report {
            tag: ReportTag {
                value: 4,
                ansi: true,
            },
            state: ReportState::Set,
        };
        report.encode(&mut buf).unwrap();
        assert_eq!("\x1b[4;1$y", buf);
    }

    #[test]
    fn report_encode_not_recognized() {
        let mut buf = String::new();
        let report = Report {
            tag: ReportTag {
                value: 9999,
                ansi: false,
            },
            state: ReportState::NotRecognized,
        };
        report.encode(&mut buf).unwrap();
        assert_eq!("\x1b[?9999;0$y", buf);
    }

    #[test]
    fn get_report_large_unknown_modes() {
        let state = ModeState::default();
        // These would alias ANSI insert mode and fixed-status DEC mode 117.
        for tag in [
            ReportTag {
                value: 32772,
                ansi: true,
            },
            ReportTag {
                value: 32885,
                ansi: false,
            },
        ] {
            let report = state.get_report(tag);
            assert_eq!(ReportState::NotRecognized, report.state);
            assert_eq!(tag, report.tag);
        }
    }

    #[test]
    fn report_encode_maximum_size() {
        let mut buf = String::new();
        let report = Report {
            tag: ReportTag {
                value: 65535,
                ansi: false,
            },
            state: ReportState::PermanentlyReset,
        };
        report.encode(&mut buf).unwrap();
        assert_eq!("\x1b[?65535;4$y", buf);
        assert_eq!(Report::MAX_SIZE, buf.len());
    }

    #[test]
    fn mode_types_compile() {
        let _ = Mode::Insert;
        let _ = ModePacked::default();
    }
}
