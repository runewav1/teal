//! Adapter from `winit` 0.30 input events to the ported input encoders.
//!
//! This module is host glue rather than a port of an upstream file. It maps
//! winit's [`KeyCode`], `ModifiersState`,
//! `KeyEvent`, `MouseButton`, and `MouseScrollDelta` types onto Mina's
//! [`crate::input::key`], [`crate::input::key_mods`], and
//! [`crate::input::mouse`] models so the existing encoders can be called
//! without leaking winit types into the input layer.
//!
//! # Divergence from Ghostty
//!
//! Ghostty's native apprts receive a richer event than winit exposes. The
//! helpers here preserve as much information as winit provides and leave
//! fields empty or defaulted where it does not:
//!
//! - **Modifier sides.** [`Mods::sides`] always keeps its default value
//!   (every side is [`crate::input::key_mods::ModSide::Left`]).
//!   `ModifiersState` is an unsided
//!   bitmask, so a left and right shift are indistinguishable. Ghostty
//!   apprts that support sided modifiers must provide them out of band.
//! - **Caps and num lock.** [`Mods::caps_lock`] and [`Mods::num_lock`] are
//!   always `false`. `ModifiersState` does not expose lock state. A host can
//!   track it from `CapsLock`/`NumLock` key events, or from platform APIs,
//!   and set the fields after calling [`mods_from_winit`]. Doing so here would
//!   make the conversion depend on mutable state, so it is left to the
//!   caller.
//! - **Consumed modifiers.** [`KeyEvent::consumed_mods`] is empty, so
//!   [`KeyEvent::effective_mods`] returns [`KeyEvent::mods`] unchanged.
//!   winit does not report which modifiers were consumed to produce `text`
//!   (for example, shift for an uppercase character or Option for a composed
//!   macOS character). Ghostty apprts compute this themselves.
//! - **IME and composition.** Dead-key and IME preedit state is delivered
//!   separately via `WindowEvent::Ime` in winit; there is no per-key
//!   "composing" flag. [`key_event_from_winit`] therefore leaves
//!   [`KeyEvent::composing`] `false` and uses `text` as-is for `utf8`. Hosts
//!   that implement IME pass their composition state to
//!   [`key_event_from_winit_composing`] or [`encode_key_composing`], which
//!   sets `composing` so the encoders drop the key sequence and keep only
//!   plain modifier keys.
//! - **Paste.** winit has no paste event. [`is_paste_shortcut`] and
//!   [`paste_shortcut_key`] recognize the host-level Ctrl+Shift+V and
//!   Shift+Insert bindings; the host reads the clipboard and encodes it with
//!   [`encode_paste`] instead of the key path. Returning the physical key lets
//!   the host swallow the matching release so Kitty event reporting does not
//!   see a release without a press.
//! - **Unshifted codepoint.** winit has no direct equivalent of Ghostty's
//!   unshifted codepoint. [`key_event_from_winit`] approximates it from
//!   `KeyEventExtModifierSupplement::key_without_modifiers()`: the first
//!   character of a `Key::Character` value is used, everything else is `0`.
//!   winit itself documents `key_without_modifiers` as layout-resolved, so on
//!   layouts with dead keys or multi-codepoint outputs the value can be
//!   approximate or absent. This is the same limitation the upstream macOS
//!   and GTK apprts work around with native keycode tables.
//! - **Key coverage.** [`key_from_winit`] explicitly maps every winit
//!   `KeyCode` that has a Ghostty [`Key`] counterpart. `NumpadStar`, the
//!   phone/remote-control `*` key, maps to [`Key::NumpadMultiply`] because
//!   Ghostty has no separate star key. The following winit codes have no exact
//!   counterpart and map to [`Key::Unidentified`]: `Lang1`..`Lang5`,
//!   `Hiragana`, `Katakana`, `NumpadHash`, the legacy
//!   `Meta`/`Hyper`/`Turbo`/`Abort`/`Resume`/`Suspend` modifiers, the Sun keys
//!   (`Again`, `Find`, `Open`, `Props`, `Select`, `Undo`), and `F26`..`F35`.
//!   Ghostty's extended numpad keys (`NumpadSeparator`, `NumpadUp`..
//!   `NumpadBegin`, `NumpadHome`..`NumpadPageDown`) have no winit `KeyCode`,
//!   so this bridge can never produce them. Ghostty's `F25` is the highest
//!   function key winit agrees on. `KeyCode` is `#[non_exhaustive]`, so future
//!   winit variants also fall through to `Unidentified`.
//! - **Mouse buttons.** [`mouse_button_from_winit`] maps winit's named
//!   buttons and the X11 extra-button numbers 8 through 11. winit's
//!   `MouseButton::Other(n)` value is platform-native (an X11 button number,
//!   a Windows XBUTTON index, a macOS button number, or a Linux `BTN_*` code),
//!   so `Other` values other than 8..=11 are reported as unsupported.
//! - **Scroll deltas.** Pixel deltas are converted to line counts with a fixed
//!   approximation ([`PIXELS_PER_SCROLL_LINE`]) because the bridge has no
//!   access to the cell height or Ghostty's scroll multiplier configuration.
//!   A single winit wheel event can carry both axes; [`scroll_button`]
//!   returns only the dominant axis, while [`scroll_buttons`] exposes both.
//!   Hosts that know the cell height use [`scroll_delta`] with
//!   [`crate::input::scroll::Scroller`] instead, which accumulates fractional
//!   deltas and adds touchpad momentum.
//! - **Motion.** `ElementState` has only pressed/released, so
//!   [`mouse_action_from_winit`] never returns [`mouse::Action::Motion`].
//!   Hosts must construct motion events directly from cursor movement.

use winit::event::{
    ElementState, KeyEvent as WinitKeyEvent, MouseButton as WinitMouseButton, MouseScrollDelta,
    MouseScrollDelta::LineDelta, MouseScrollDelta::PixelDelta,
};
use winit::keyboard::{KeyCode, ModifiersState, PhysicalKey};
use winit::platform::modifier_supplement::KeyEventExtModifierSupplement;

use crate::input::key::{Action, Key, KeyEvent};
use crate::input::key_encode;
use crate::input::key_mods::Mods;
use crate::input::mouse;
use crate::input::paste;
use crate::input::scroll;

/// The number of pixels treated as one scroll line for
/// [`MouseScrollDelta::PixelDelta`].
///
/// winit reports raw pixels for high-precision devices but the input encoders
/// work in discrete wheel steps. This is a rough conversion so touchpad input
/// still produces wheel events; hosts with a known cell height should scale
/// the delta themselves and use [`scroll_buttons`] with line deltas instead.
pub const PIXELS_PER_SCROLL_LINE: f64 = 20.0;

/// One wheel step: the Ghostty button and the number of times to send it.
pub type ScrollStep = (mouse::Button, u32);

/// Vertical and horizontal wheel steps from one scroll event.
///
/// Either axis may be absent when its delta is zero.
pub type ScrollSteps = (Option<ScrollStep>, Option<ScrollStep>);

/// Converts a winit physical key code to a Ghostty [`Key`].
///
/// The mapping is layout-independent, matching Ghostty's physical-key model.
/// Keys without an exact Ghostty counterpart (and unknown future winit keys)
/// map to [`Key::Unidentified`]; see the module documentation for the list.
pub const fn key_from_winit(code: KeyCode) -> Key {
    use KeyCode as C;

    match code {
        // "Writing System Keys" § 3.1.1
        C::Backquote => Key::Backquote,
        C::Backslash => Key::Backslash,
        C::BracketLeft => Key::BracketLeft,
        C::BracketRight => Key::BracketRight,
        C::Comma => Key::Comma,
        C::Digit0 => Key::Digit0,
        C::Digit1 => Key::Digit1,
        C::Digit2 => Key::Digit2,
        C::Digit3 => Key::Digit3,
        C::Digit4 => Key::Digit4,
        C::Digit5 => Key::Digit5,
        C::Digit6 => Key::Digit6,
        C::Digit7 => Key::Digit7,
        C::Digit8 => Key::Digit8,
        C::Digit9 => Key::Digit9,
        C::Equal => Key::Equal,
        C::IntlBackslash => Key::IntlBackslash,
        C::IntlRo => Key::IntlRo,
        C::IntlYen => Key::IntlYen,
        C::KeyA => Key::KeyA,
        C::KeyB => Key::KeyB,
        C::KeyC => Key::KeyC,
        C::KeyD => Key::KeyD,
        C::KeyE => Key::KeyE,
        C::KeyF => Key::KeyF,
        C::KeyG => Key::KeyG,
        C::KeyH => Key::KeyH,
        C::KeyI => Key::KeyI,
        C::KeyJ => Key::KeyJ,
        C::KeyK => Key::KeyK,
        C::KeyL => Key::KeyL,
        C::KeyM => Key::KeyM,
        C::KeyN => Key::KeyN,
        C::KeyO => Key::KeyO,
        C::KeyP => Key::KeyP,
        C::KeyQ => Key::KeyQ,
        C::KeyR => Key::KeyR,
        C::KeyS => Key::KeyS,
        C::KeyT => Key::KeyT,
        C::KeyU => Key::KeyU,
        C::KeyV => Key::KeyV,
        C::KeyW => Key::KeyW,
        C::KeyX => Key::KeyX,
        C::KeyY => Key::KeyY,
        C::KeyZ => Key::KeyZ,
        C::Minus => Key::Minus,
        C::Period => Key::Period,
        C::Quote => Key::Quote,
        C::Semicolon => Key::Semicolon,
        C::Slash => Key::Slash,

        // "Functional Keys" § 3.1.2
        C::AltLeft => Key::AltLeft,
        C::AltRight => Key::AltRight,
        C::Backspace => Key::Backspace,
        C::CapsLock => Key::CapsLock,
        C::ContextMenu => Key::ContextMenu,
        C::ControlLeft => Key::ControlLeft,
        C::ControlRight => Key::ControlRight,
        C::Enter => Key::Enter,
        C::SuperLeft => Key::MetaLeft,
        C::SuperRight => Key::MetaRight,
        C::ShiftLeft => Key::ShiftLeft,
        C::ShiftRight => Key::ShiftRight,
        C::Space => Key::Space,
        C::Tab => Key::Tab,
        C::Convert => Key::Convert,
        C::KanaMode => Key::KanaMode,
        C::NonConvert => Key::NonConvert,

        // "Control Pad Section" § 3.2
        C::Delete => Key::Delete,
        C::End => Key::End,
        C::Help => Key::Help,
        C::Home => Key::Home,
        C::Insert => Key::Insert,
        C::PageDown => Key::PageDown,
        C::PageUp => Key::PageUp,

        // "Arrow Pad Section" § 3.3
        C::ArrowDown => Key::ArrowDown,
        C::ArrowLeft => Key::ArrowLeft,
        C::ArrowRight => Key::ArrowRight,
        C::ArrowUp => Key::ArrowUp,

        // "Numpad Section" § 3.4
        C::NumLock => Key::NumLock,
        C::Numpad0 => Key::Numpad0,
        C::Numpad1 => Key::Numpad1,
        C::Numpad2 => Key::Numpad2,
        C::Numpad3 => Key::Numpad3,
        C::Numpad4 => Key::Numpad4,
        C::Numpad5 => Key::Numpad5,
        C::Numpad6 => Key::Numpad6,
        C::Numpad7 => Key::Numpad7,
        C::Numpad8 => Key::Numpad8,
        C::Numpad9 => Key::Numpad9,
        C::NumpadAdd => Key::NumpadAdd,
        C::NumpadBackspace => Key::NumpadBackspace,
        C::NumpadClear => Key::NumpadClear,
        C::NumpadClearEntry => Key::NumpadClearEntry,
        C::NumpadComma => Key::NumpadComma,
        C::NumpadDecimal => Key::NumpadDecimal,
        C::NumpadDivide => Key::NumpadDivide,
        C::NumpadEnter => Key::NumpadEnter,
        C::NumpadEqual => Key::NumpadEqual,
        C::NumpadMemoryAdd => Key::NumpadMemoryAdd,
        C::NumpadMemoryClear => Key::NumpadMemoryClear,
        C::NumpadMemoryRecall => Key::NumpadMemoryRecall,
        C::NumpadMemoryStore => Key::NumpadMemoryStore,
        C::NumpadMemorySubtract => Key::NumpadMemorySubtract,
        C::NumpadMultiply => Key::NumpadMultiply,
        C::NumpadStar => Key::NumpadMultiply,
        C::NumpadParenLeft => Key::NumpadParenLeft,
        C::NumpadParenRight => Key::NumpadParenRight,
        C::NumpadSubtract => Key::NumpadSubtract,

        // "Function Section" § 3.5
        C::Escape => Key::Escape,
        C::F1 => Key::F1,
        C::F2 => Key::F2,
        C::F3 => Key::F3,
        C::F4 => Key::F4,
        C::F5 => Key::F5,
        C::F6 => Key::F6,
        C::F7 => Key::F7,
        C::F8 => Key::F8,
        C::F9 => Key::F9,
        C::F10 => Key::F10,
        C::F11 => Key::F11,
        C::F12 => Key::F12,
        C::F13 => Key::F13,
        C::F14 => Key::F14,
        C::F15 => Key::F15,
        C::F16 => Key::F16,
        C::F17 => Key::F17,
        C::F18 => Key::F18,
        C::F19 => Key::F19,
        C::F20 => Key::F20,
        C::F21 => Key::F21,
        C::F22 => Key::F22,
        C::F23 => Key::F23,
        C::F24 => Key::F24,
        C::F25 => Key::F25,
        C::Fn => Key::Fn,
        C::FnLock => Key::FnLock,
        C::PrintScreen => Key::PrintScreen,
        C::ScrollLock => Key::ScrollLock,
        C::Pause => Key::Pause,

        // "Media Keys" § 3.6
        C::BrowserBack => Key::BrowserBack,
        C::BrowserFavorites => Key::BrowserFavorites,
        C::BrowserForward => Key::BrowserForward,
        C::BrowserHome => Key::BrowserHome,
        C::BrowserRefresh => Key::BrowserRefresh,
        C::BrowserSearch => Key::BrowserSearch,
        C::BrowserStop => Key::BrowserStop,
        C::Eject => Key::Eject,
        C::LaunchApp1 => Key::LaunchApp1,
        C::LaunchApp2 => Key::LaunchApp2,
        C::LaunchMail => Key::LaunchMail,
        C::MediaPlayPause => Key::MediaPlayPause,
        C::MediaSelect => Key::MediaSelect,
        C::MediaStop => Key::MediaStop,
        C::MediaTrackNext => Key::MediaTrackNext,
        C::MediaTrackPrevious => Key::MediaTrackPrevious,
        C::Power => Key::Power,
        C::Sleep => Key::Sleep,
        C::AudioVolumeDown => Key::AudioVolumeDown,
        C::AudioVolumeMute => Key::AudioVolumeMute,
        C::AudioVolumeUp => Key::AudioVolumeUp,
        C::WakeUp => Key::WakeUp,

        // "Legacy, Non-standard, and Special Keys" § 3.7
        C::Copy => Key::Copy,
        C::Cut => Key::Cut,
        C::Paste => Key::Paste,

        // Lang1..=Lang5, Hiragana, Katakana, NumpadHash, Meta, Hyper, Turbo,
        // Abort, Resume, Suspend, Again, Find, Open, Props, Select, Undo,
        // F26..=F35, and future winit variants.
        _ => Key::Unidentified,
    }
}

/// Converts winit's modifier bitmask to Ghostty [`Mods`].
///
/// Lock state and modifier sides are not available from
/// [`ModifiersState`]; see the module
/// documentation. They keep their [`Mods::default`] values (locks off, sides
/// left).
pub fn mods_from_winit(state: ModifiersState) -> Mods {
    Mods {
        shift: state.shift_key(),
        ctrl: state.control_key(),
        alt: state.alt_key(),
        super_key: state.super_key(),
        ..Mods::default()
    }
}

/// Converts a winit element state and repeat flag to a key [`Action`].
///
/// winit only reports repeats while pressed, but a release is always treated
/// as [`Action::Release`] even if a repeat flag were somehow set.
pub const fn action_from_winit(state: ElementState, repeat: bool) -> Action {
    match state {
        ElementState::Pressed if repeat => Action::Repeat,
        ElementState::Pressed => Action::Press,
        ElementState::Released => Action::Release,
    }
}

/// Builds a Ghostty [`KeyEvent`] borrowing text from a winit key event.
///
/// The `action` comes from `event.state`/`event.repeat`, the key comes from
/// `event.physical_key`, and `utf8` borrows `event.text`. Because the result
/// borrows the winit event, the winit event must outlive any encoding call.
///
/// `consumed_mods` stays empty and `composing` stays `false`; see the module
/// documentation for why winit cannot supply them.
pub fn key_event_from_winit<'a>(event: &'a WinitKeyEvent, mods: ModifiersState) -> KeyEvent<'a> {
    key_event_from_winit_composing(event, mods, false)
}

/// Builds a [`KeyEvent`] with an explicit IME composition flag.
///
/// This is [`key_event_from_winit`] plus the one piece of state winit does not
/// attach to the key event. The host tracks composition from
/// [`winit::event::WindowEvent::Ime`] and passes [`crate::input::ime::State::composing`]
/// here. With `composing` true the encoders emit only plain modifier keys and
/// never treat the preedit text as committed input.
pub fn key_event_from_winit_composing<'a>(
    event: &'a WinitKeyEvent,
    mods: ModifiersState,
    composing: bool,
) -> KeyEvent<'a> {
    let key = match event.physical_key {
        PhysicalKey::Code(code) => key_from_winit(code),
        PhysicalKey::Unidentified(_) => Key::Unidentified,
    };

    KeyEvent {
        action: action_from_winit(event.state, event.repeat),
        key,
        mods: mods_from_winit(mods),
        consumed_mods: Mods::default(),
        composing,
        utf8: event.text.as_deref().unwrap_or(""),
        unshifted_codepoint: unshifted_codepoint(event),
    }
}

/// Extracts Ghostty's unshifted codepoint approximation from a winit event.
///
/// Prefers `key_without_modifiers()` when it yields a single character. When
/// that is missing (common for Ctrl/Alt chords on Windows), falls back to the
/// US-QWERTY codepoint for physical letter and digit keys so unicode keybinds
/// like `ctrl+shift+o` still resolve.
fn unshifted_codepoint(event: &WinitKeyEvent) -> u32 {
    if let winit::keyboard::Key::Character(text) = event.key_without_modifiers()
        && let Some(cp) = text.chars().next().map(u32::from)
        && cp != 0
    {
        return cp;
    }
    physical_unshifted_codepoint(event.physical_key)
}

/// US-QWERTY unshifted codepoint for a physical key, or `0` when unknown.
const fn physical_unshifted_codepoint(key: PhysicalKey) -> u32 {
    let PhysicalKey::Code(code) = key else {
        return 0;
    };
    match code {
        KeyCode::KeyA => 'a' as u32,
        KeyCode::KeyB => 'b' as u32,
        KeyCode::KeyC => 'c' as u32,
        KeyCode::KeyD => 'd' as u32,
        KeyCode::KeyE => 'e' as u32,
        KeyCode::KeyF => 'f' as u32,
        KeyCode::KeyG => 'g' as u32,
        KeyCode::KeyH => 'h' as u32,
        KeyCode::KeyI => 'i' as u32,
        KeyCode::KeyJ => 'j' as u32,
        KeyCode::KeyK => 'k' as u32,
        KeyCode::KeyL => 'l' as u32,
        KeyCode::KeyM => 'm' as u32,
        KeyCode::KeyN => 'n' as u32,
        KeyCode::KeyO => 'o' as u32,
        KeyCode::KeyP => 'p' as u32,
        KeyCode::KeyQ => 'q' as u32,
        KeyCode::KeyR => 'r' as u32,
        KeyCode::KeyS => 's' as u32,
        KeyCode::KeyT => 't' as u32,
        KeyCode::KeyU => 'u' as u32,
        KeyCode::KeyV => 'v' as u32,
        KeyCode::KeyW => 'w' as u32,
        KeyCode::KeyX => 'x' as u32,
        KeyCode::KeyY => 'y' as u32,
        KeyCode::KeyZ => 'z' as u32,
        KeyCode::Digit0 => '0' as u32,
        KeyCode::Digit1 => '1' as u32,
        KeyCode::Digit2 => '2' as u32,
        KeyCode::Digit3 => '3' as u32,
        KeyCode::Digit4 => '4' as u32,
        KeyCode::Digit5 => '5' as u32,
        KeyCode::Digit6 => '6' as u32,
        KeyCode::Digit7 => '7' as u32,
        KeyCode::Digit8 => '8' as u32,
        KeyCode::Digit9 => '9' as u32,
        _ => 0,
    }
}

/// Encodes a winit key event with [`key_encode::encode`].
///
/// This is a convenience wrapper around [`key_event_from_winit`]. The
/// returned vector contains exactly the bytes appended by the encoder; an
/// empty vector is a valid "this event produces no output" result.
pub fn encode_key(
    event: &WinitKeyEvent,
    mods: ModifiersState,
    opts: key_encode::Options,
) -> Vec<u8> {
    encode_key_composing(event, mods, opts, false)
}

/// Encodes a winit key event while an IME composition is active.
///
/// This is [`encode_key`] with [`key_event_from_winit_composing`]. While
/// composing, both the Kitty and legacy encoders suppress the key sequence and
/// preedit text; only plain modifier keys are reported.
pub fn encode_key_composing(
    event: &WinitKeyEvent,
    mods: ModifiersState,
    opts: key_encode::Options,
    composing: bool,
) -> Vec<u8> {
    let key_event = key_event_from_winit_composing(event, mods, composing);
    let mut out = Vec::new();
    key_encode::encode(&mut out, &key_event, opts);
    out
}

/// Returns true when a key event is the host's clipboard paste shortcut.
///
/// The bindings are Ctrl+Shift+V and Shift+Insert, matching common terminal
/// conventions. The check is physical-key based so it works on every layout.
/// Releases and key repeats are ignored: holding the shortcut pastes once, just
/// like a single press, rather than flooding the PTY.
///
/// Alt and Super must be absent from both bindings. Ctrl+Shift+V also requires
/// Ctrl, and Shift+Insert requires that Ctrl is absent so Ctrl+Shift+Insert
/// does not paste.
pub fn is_paste_shortcut(event: &WinitKeyEvent, mods: ModifiersState) -> bool {
    paste_shortcut_key(event, mods).is_some()
}

/// Returns the physical key of a paste-shortcut press, if this event is one.
///
/// The returned key lets the host swallow the matching release as well. That
/// matters for Kitty keyboard reporting, where a release would otherwise be
/// forwarded even though the press became a paste. Releases and key repeats
/// return `None`.
pub fn paste_shortcut_key(event: &WinitKeyEvent, mods: ModifiersState) -> Option<KeyCode> {
    if event.state != ElementState::Pressed || event.repeat {
        return None;
    }
    if mods.alt_key() || mods.super_key() {
        return None;
    }

    let PhysicalKey::Code(code) = event.physical_key else {
        return None;
    };

    match code {
        KeyCode::KeyV if mods.control_key() && mods.shift_key() => Some(code),
        KeyCode::Insert if mods.shift_key() && !mods.control_key() => Some(code),
        _ => None,
    }
}

/// Maps a winit mouse button to a Ghostty [`mouse::Button`].
///
/// Returns `None` for buttons the terminal mouse protocols cannot represent.
/// winit's `Other(n)` is platform-native; only the X11 extra-button numbers
/// 8 through 11 are mapped. See the module documentation.
pub const fn mouse_button_from_winit(button: WinitMouseButton) -> Option<mouse::Button> {
    match button {
        WinitMouseButton::Left => Some(mouse::Button::Left),
        WinitMouseButton::Right => Some(mouse::Button::Right),
        WinitMouseButton::Middle => Some(mouse::Button::Middle),
        WinitMouseButton::Back => Some(mouse::Button::Eight),
        WinitMouseButton::Forward => Some(mouse::Button::Nine),
        WinitMouseButton::Other(8) => Some(mouse::Button::Eight),
        WinitMouseButton::Other(9) => Some(mouse::Button::Nine),
        WinitMouseButton::Other(10) => Some(mouse::Button::Ten),
        WinitMouseButton::Other(11) => Some(mouse::Button::Eleven),
        WinitMouseButton::Other(_) => None,
    }
}

/// Converts a winit element state to a mouse [`mouse::Action`].
///
/// winit has no motion element state, so this never returns
/// [`mouse::Action::Motion`].
pub const fn mouse_action_from_winit(state: ElementState) -> mouse::Action {
    match state {
        ElementState::Pressed => mouse::Action::Press,
        ElementState::Released => mouse::Action::Release,
    }
}

/// Converts a winit scroll delta into vertical and horizontal wheel buttons.
///
/// Returns `(vertical, horizontal)`, where each component is the Ghostty
/// button plus a repeat count. Vertical scrolling uses [`mouse::Button::Four`]
/// (up) and [`mouse::Button::Five`] (down); horizontal scrolling uses
/// [`mouse::Button::Six`] (left) and [`mouse::Button::Seven`] (right). A zero
/// axis returns `None`.
///
/// winit's positive deltas mean the content moves right/down, revealing
/// content to the left/above, which is wheel up/left. Pushing a mouse wheel
/// away therefore reports wheel up, and the OS touchpad direction setting
/// (natural or traditional) is preserved. Pixel deltas are divided by
/// [`PIXELS_PER_SCROLL_LINE`]; line deltas are rounded directly.
pub fn scroll_buttons(delta: MouseScrollDelta) -> ScrollSteps {
    let (x, y, units_per_line) = match delta {
        LineDelta(x, y) => (f64::from(x), f64::from(y), 1.0),
        PixelDelta(pos) => (pos.x, pos.y, PIXELS_PER_SCROLL_LINE),
    };

    (
        scroll_axis(y, units_per_line, mouse::Button::Five, mouse::Button::Four),
        scroll_axis(x, units_per_line, mouse::Button::Seven, mouse::Button::Six),
    )
}

/// Converts a winit scroll delta into a [`scroll::Delta`] for the scroller.
///
/// The result uses the scroller's convention (positive scrolls down/right),
/// which is the negation of winit's content-movement convention; see
/// [`scroll_buttons`]. `invert` reverses both axes for users who want the
/// opposite of the OS direction.
pub fn scroll_delta(delta: MouseScrollDelta, invert: bool) -> scroll::Delta {
    let sign = if invert { 1.0 } else { -1.0 };
    let (x, y, unit) = match delta {
        LineDelta(x, y) => (f64::from(x), f64::from(y), scroll::Unit::Lines),
        PixelDelta(pos) => (pos.x, pos.y, scroll::Unit::Pixels),
    };
    scroll::Delta {
        x: x * sign,
        y: y * sign,
        unit,
    }
}

/// Converts a winit scroll delta into a single wheel button and repeat count.
///
/// This is the single-axis form of [`scroll_buttons`]: it picks whichever
/// axis has the larger absolute delta and prefers the vertical axis on a tie.
/// Callers that need diagonal scrolling on high-precision devices should use
/// [`scroll_buttons`] instead.
pub fn scroll_button(delta: MouseScrollDelta) -> Option<ScrollStep> {
    let (vertical, horizontal) = scroll_buttons(delta);

    let (x, y) = match delta {
        LineDelta(x, y) => (f64::from(x.abs()), f64::from(y.abs())),
        PixelDelta(pos) => (pos.x.abs(), pos.y.abs()),
    };

    // Ignore a non-finite axis rather than discarding a usable other axis.
    let x = if x.is_finite() { x } else { 0.0 };
    let y = if y.is_finite() { y } else { 0.0 };

    if x == 0.0 && y == 0.0 {
        None
    } else if y >= x {
        vertical
    } else {
        horizontal
    }
}

/// Encode clipboard data with the ported paste encoder.
///
/// `data` is sanitized in place, matching [`paste::encode`]. The returned
/// vector concatenates the encoder's prefix, data, and suffix slices, so it is
/// ready to write to the PTY. This helper exists because winit has no paste
/// event type; the host obtains the clipboard data itself.
pub fn encode_paste(data: &mut [u8], opts: paste::Options) -> Vec<u8> {
    let parts = paste::encode(data, opts);
    let mut out = Vec::with_capacity(parts.iter().map(|part| part.len()).sum());
    for part in parts {
        out.extend_from_slice(part);
    }
    out
}

/// Builds one wheel event for a single scroll axis.
///
/// `units_per_line` is `1.0` for line deltas and the pixel approximation for
/// pixel deltas. Non-finite values are ignored rather than saturating.
fn scroll_axis(
    delta: f64,
    units_per_line: f64,
    negative: mouse::Button,
    positive: mouse::Button,
) -> Option<ScrollStep> {
    if !delta.is_finite() || delta == 0.0 {
        return None;
    }

    let lines = (delta.abs() / units_per_line).round();
    let count = if lines < 1.0 {
        1
    } else {
        lines.min(f64::from(u32::MAX)) as u32
    };

    let button = if delta > 0.0 { positive } else { negative };
    Some((button, count))
}
