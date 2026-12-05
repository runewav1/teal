//! Keyboard key encoding.
//!
//! This is a port of `src/input/key_encode.zig`. It turns a
//! [`KeyEvent`] into the bytes expected by the program running in the
//! terminal, choosing between the Kitty keyboard protocol and the legacy
//! (traditional + xterm `modifyOtherKeys` + fixterms) protocol.
//!
//! # Divergence from Ghostty
//!
//! - [`encode`] appends to a [`Vec<u8>`] instead of writing to a
//!   `std.Io.Writer`, matching the focus/paste/mouse ports. Appending to a
//!   vector cannot fail, so the encoder is infallible. The emitted bytes are
//!   unchanged.
//! - [`KeyEvent`] takes `&str` for `utf8`, so invalid UTF-8 cannot reach the
//!   encoder. The upstream fallbacks for invalid UTF-8 (in `kitty`'s
//!   plain-text/alternate checks and in `KittySequence::encodeFull`) are
//!   therefore unreachable and are omitted; valid UTF-8 follows the same
//!   paths. Codepoint iteration uses `str::chars` instead of
//!   `std.unicode.Utf8View`.
//! - `event` is passed by reference, and `encode` takes the output vector as
//!   its first argument like the other input encoders in this crate.
//! - Zig's `comptime builtin.target.os.tag` checks become
//!   `cfg!(target_os = "macos")`. As upstream, the macOS-only tests return
//!   early when the target is not macOS.
//! - Zig's packed `CsiUMods` and `KittyMods` structs become plain structs of
//!   `bool`s with [`CsiUMods::int`]/[`KittyMods::int`] preserving the exact
//!   bit layout. Zig `u21` values are `u32` here, like
//!   [`KeyEvent::unshifted_codepoint`].
//! - [`Options::from_terminal`] reads the ported terminal state. Every
//!   upstream field is exposed by [`Terminal`]: keyboard modes come from
//!   `modes`, `modify_other_keys_state_2` from `flags`, and the Kitty flags
//!   from the active screen's Kitty keyboard stack. `macos_option_as_alt`
//!   still cannot be derived from terminal state and keeps its default.
//! - [`pc_style_function_key`] reuses
//!   [`crate::input::function_keys::find_sequence`] instead of iterating the
//!   table inline. The table and selection rules are identical, including
//!   DECBKM, keypad, cursor-key, and modify-other-keys filtering.
//! - The unused upstream `copyToBuf` helper is omitted.
//! - The upstream tests are collected into one `#[cfg(test)] mod tests`.
//!   Fixed-size `std.Io.Writer`s become `Vec<u8>`s. Tests that upstream skips
//!   on non-macOS targets return early under the same condition.

use std::io::Write as _;

use crate::input::function_keys;
use crate::input::key::{Action, Key, KeyEvent};
use crate::input::key_mods::{ModSide, Mods, OptionAsAlt};
use crate::input::kitty::{Entry, entry};
use crate::terminal::kitty::key::Flags as KittyFlags;
use crate::terminal::modes::Mode;
use crate::terminal::terminal::Terminal;

/// Options that affect key encoding behavior. This is a mix of behavior
/// from terminal state as well as application configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Options {
    /// Terminal DEC mode 1
    pub cursor_key_application: bool,

    /// Terminal DEC mode 66
    pub keypad_key_application: bool,

    // DEC Backarrow Key Mode (DECBKM)
    // See https://vt100.net/dec/ek-vt3xx-tp-002.pdf page 170
    // If `false` (the default), `backspace` emits 0x7f
    // If `true`, `backspace` emits 0x08
    pub backarrow_key_mode: bool,

    /// Terminal DEC mode 1035
    pub ignore_keypad_with_numlock: bool,

    /// Terminal DEC mode 1036
    pub alt_esc_prefix: bool,

    /// xterm "modifyOtherKeys mode 2". Details here:
    /// https://invisible-island.net/xterm/modified-keys.html
    pub modify_other_keys_state_2: bool,

    /// Kitty keyboard protocol flags.
    pub kitty_flags: KittyFlags,

    /// Determines whether the "option" key on macOS is treated
    /// as "alt" or not. See the Ghostty `macos_option-as-alt` config
    /// docs for a more detailed description of why this is needed.
    pub macos_option_as_alt: OptionAsAlt,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            cursor_key_application: false,
            keypad_key_application: false,
            backarrow_key_mode: false,
            ignore_keypad_with_numlock: false,
            alt_esc_prefix: false,
            modify_other_keys_state_2: false,
            kitty_flags: KittyFlags::DISABLED,
            macos_option_as_alt: OptionAsAlt::False,
        }
    }
}

impl Options {
    /// Initialize our options from the terminal state.
    ///
    /// Note that `macos_option_as_alt` cannot be determined from
    /// terminal state so it must be set manually after this call.
    pub const fn from_terminal(t: &Terminal) -> Self {
        Self {
            alt_esc_prefix: t.modes.get(Mode::AltEscPrefix),
            cursor_key_application: t.modes.get(Mode::CursorKeys),
            keypad_key_application: t.modes.get(Mode::KeypadKeys),
            backarrow_key_mode: t.modes.get(Mode::BackarrowKeyMode),
            ignore_keypad_with_numlock: t.modes.get(Mode::IgnoreKeypadWithNumlock),
            modify_other_keys_state_2: t.flags.modify_other_keys_2,
            kitty_flags: t.screens.active().kitty_keyboard.current(),

            // These can't be known from the terminal state.
            macos_option_as_alt: OptionAsAlt::False,
        }
    }
}

/// Encode the key event by appending bytes in the proper format given
/// the options. For example, this will properly encode a key press
/// such as "ctrl+A" to Kitty format if Kitty encoding is enabled.
///
/// Not all key events will result in output. It is up to the caller to
/// track whether any output was written if they care about that.
pub fn encode(out: &mut Vec<u8>, event: &KeyEvent<'_>, opts: Options) {
    if opts.kitty_flags.int() != 0 {
        kitty(out, event, opts);
    } else {
        legacy(out, event, opts);
    }
}

/// Perform Kitty keyboard protocol encoding of the key event.
fn kitty(out: &mut Vec<u8>, event: &KeyEvent<'_>, opts: Options) {
    // This should never happen but we'll check anyway.
    if opts.kitty_flags.int() == 0 {
        legacy(out, event, opts);
        return;
    }

    // We only processed "press" events unless report events is active
    if event.action == Action::Release {
        if !opts.kitty_flags.report_events {
            return;
        }

        // Enter, backspace, and tab do not report release events unless
        // "report all" is set
        if !opts.kitty_flags.report_all {
            match event.key {
                Key::Enter | Key::Backspace | Key::Tab => return,
                _ => {}
            }
        }
    }

    let all_mods = event.mods;
    let effective_mods = event.effective_mods();
    let binding_mods = effective_mods.binding();

    // Find the entry for this key in the kitty table.
    let kitty_entry: Option<Entry> = match entry(event.key) {
        // Functional or predefined keys
        Some(entry) => Some(*entry),

        // Otherwise, we use our unicode codepoint from UTF8. We
        // always use the unshifted value.
        None => {
            if event.unshifted_codepoint > 0 {
                Some(Entry {
                    key: event.key,
                    code: event.unshifted_codepoint,
                    r#final: b'u',
                    modifier: false,
                })
            } else {
                None
            }
        }
    };

    if event.composing {
        // When composing, the only keys sent are plain modifiers.
        match kitty_entry {
            Some(entry) if entry.modifier => {}
            _ => return,
        }
    } else {
        // IME confirmation still sends an enter key so if we have enter
        // and UTF8 text we just send it directly since we assume that is
        // what's happening. See legacy()'s similar logic for more details
        // on how to verify this.
        if !event.utf8.is_empty() {
            match event.key {
                // See legacy for why we handle this way.
                Key::Enter | Key::Backspace if !is_control_utf8(event.utf8) => {
                    if event.key == Key::Backspace {
                        return;
                    }
                    out.extend_from_slice(event.utf8.as_bytes());
                    return;
                }
                _ => {}
            }
        }

        // If we're reporting all then we always send CSI sequences.
        if !opts.kitty_flags.report_all {
            // Quote:
            // The only exceptions are the Enter, Tab and Backspace keys which
            // still generate the same bytes as in legacy mode this is to allow the
            // user to type and execute commands in the shell such as reset after a
            // program that sets this mode crashes without clearing it.
            //
            // Quote ("report all" mode):
            // Note that all keys are reported as escape codes, including Enter,
            // Tab, Backspace etc.
            if binding_mods.empty() {
                match event.key {
                    Key::Enter => {
                        out.push(b'\r');
                        return;
                    }
                    Key::Tab => {
                        out.push(b'\t');
                        return;
                    }
                    Key::Backspace => {
                        out.push(0x7F);
                        return;
                    }
                    _ => {}
                }
            }

            // Shift can produce printable text such as ':' or 'A'. Keep that
            // text on press and repeat; release events use the encoded key.
            if !event.utf8.is_empty()
                && !binding_mods.ctrl
                && !binding_mods.alt
                && !binding_mods.super_key
                && event.action != Action::Release
            {
                // We only do this for printable characters. We should
                // inspect the real unicode codepoint properties here but
                // the real world issue is usually control characters.
                if !event.utf8.chars().any(|cp| is_control(cp as u32)) {
                    out.extend_from_slice(event.utf8.as_bytes());
                    return;
                }
            }
        }
    }

    let Some(kitty_entry) = kitty_entry else {
        // No entry found. If we have UTF-8 text this is a pure text event
        // (e.g. composed/IME text), so send it as-is so programs can
        // still receive it. Release events never insert text, same as the
        // plain-text path above.
        if event.action == Action::Release {
            return;
        }
        if event.utf8.is_empty() {
            return;
        }
        out.extend_from_slice(event.utf8.as_bytes());
        return;
    };

    // If this is just a modifier we require "report all" to send the sequence.
    if kitty_entry.modifier && !opts.kitty_flags.report_all {
        return;
    }

    let mut seq = KittySequence {
        key: kitty_entry.code,
        r#final: kitty_entry.r#final,
        mods: KittyMods::from_input(event.action, event.key, all_mods),
        ..KittySequence::default()
    };

    if opts.kitty_flags.report_events {
        seq.event = match event.action {
            Action::Press => Event::Press,
            Action::Release => Event::Release,
            Action::Repeat => Event::Repeat,
        };
    }

    if opts.kitty_flags.report_alternates && !is_control(seq.key) {
        let mut chars = event.utf8.chars();

        // If we have a codepoint in our UTF-8 sequence, then we can
        // report the shifted version.
        match chars.next() {
            Some(cp1) => {
                let cp1 = cp1 as u32;

                // Set the first alternate (shifted version)
                if cp1 != seq.key && seq.mods.shift {
                    seq.alternates[0] = Some(cp1);
                }

                // We want to know if there are additional codepoints because
                // our logic below depends on the utf8 being a single codepoint.
                let has_cp2 = chars.next().is_some();

                // Set the base layout key. We only report this if this codepoint
                // differs from our pressed key.
                if let Some(base) = event.key.codepoint()
                    && base != seq.key
                    && (cp1 != base && !has_cp2)
                {
                    seq.alternates[1] = Some(base);
                }
            }
            None => {
                // No UTF-8 so we can't report a shifted key but we can still
                // report a base layout key.
                if let Some(base) = event.key.codepoint()
                    && base != seq.key
                {
                    seq.alternates[1] = Some(base);
                }
            }
        }
    }

    if opts.kitty_flags.report_associated && seq.event != Event::Release {
        // Determine if the Alt modifier should be treated as an actual
        // modifier (in which case it prevents associated text) or as
        // the macOS Option key, which does not prevent associated text.
        let alt_prevents_text = if cfg!(target_os = "macos") {
            match opts.macos_option_as_alt {
                OptionAsAlt::Left => all_mods.sides.alt == ModSide::Left,
                OptionAsAlt::Right => all_mods.sides.alt == ModSide::Right,
                OptionAsAlt::True => true,
                OptionAsAlt::False => false,
            }
        } else {
            true
        };

        if !seq.mods.prevents_text(alt_prevents_text) {
            seq.text = event.utf8;
        }
    }

    seq.encode(out);
}

/// Perform legacy encoding of the key event. "Legacy" in this case
/// is referring to the behavior of traditional terminals, plus
/// xterm's `modifyOtherKeys`, plus Paul Evans's "fixterms" spec.
/// These together combine the legacy protocol because they're all
/// meant to be extensions that do not change any existing behavior
/// and therefore safe to combine.
fn legacy(out: &mut Vec<u8>, event: &KeyEvent<'_>, opts: Options) {
    let all_mods = event.mods;
    let effective_mods = event.effective_mods();
    let binding_mods = effective_mods.binding();

    // Legacy encoding only does press/repeat
    if event.action != Action::Press && event.action != Action::Repeat {
        return;
    }

    // If we're in a dead key state then we never emit a sequence.
    if event.composing {
        return;
    }

    // If we match a PC style function key then that is our result.
    if let Some(sequence) = pc_style_function_key(
        event.key,
        all_mods,
        opts.cursor_key_application,
        opts.keypad_key_application,
        opts.ignore_keypad_with_numlock,
        opts.modify_other_keys_state_2,
        opts.backarrow_key_mode,
    ) {
        // If we have UTF-8 text, then we never emit PC style function
        // keys. Many function keys (escape, enter, backspace) have
        // a specific meaning when dead keys are active and so we don't
        // want to send that to the terminal. Examples:
        //
        //   - Japanese: escape clears the dead key state
        //   - Korean: escape commits the dead key state
        //   - Korean: backspace should delete a single preedit char
        //
        let has_committed_text = !event.utf8.is_empty()
            && matches!(event.key, Key::Backspace | Key::Enter | Key::Escape)
            && !is_control_utf8(event.utf8);
        if has_committed_text {
            // Backspace encodes nothing because we modified IME.
            // Enter/escape don't encode the PC-style encoding
            // because we want to encode committed text.
            if event.key == Key::Backspace {
                return;
            }
        } else {
            out.extend_from_slice(sequence);
            return;
        }
    }

    // In modify other keys state 2, we send the CSI 27 sequence
    // for any char with a modifier. This must happen before converting
    // Ctrl+<char> to a C0 byte because mode 2 encodes those keys, too.
    let utf8 = event.utf8;
    if opts.modify_other_keys_state_2 {
        let mut chars = utf8.chars();
        if let Some(codepoint) = chars.next()
            // We only do this if we have a single codepoint. There shouldn't
            // ever be a multi-codepoint sequence that triggers this.
            && chars.next().is_none()
        {
            let codepoint = codepoint as u32;

            // The mods we encode for this are just the binding mods (shift, ctrl,
            // super, alt unless it is actually option).
            let mut mods = event.mods.binding();
            if cfg!(target_os = "macos") {
                let keep_alt = match opts.macos_option_as_alt {
                    OptionAsAlt::False => false,
                    OptionAsAlt::True => true,
                    OptionAsAlt::Left => event.mods.sides.alt == ModSide::Left,
                    OptionAsAlt::Right => event.mods.sides.alt == ModSide::Right,
                };
                if !keep_alt {
                    mods.alt = false;
                }
            }

            // This copies xterm's `ModifyOtherKeys` function that returns
            // whether modify other keys should be encoded for the given
            // input.
            let should_modify = {
                // xterm IsControlInput
                if (0x40..=0x7F).contains(&codepoint) {
                    true
                } else {
                    // If we have anything other than shift pressed, encode.
                    let mut mods_no_shift = mods;
                    mods_no_shift.shift = false;
                    if !mods_no_shift.empty() {
                        true
                    } else {
                        // We only have shift pressed. We only allow space.
                        // This logic isn't complete but I don't fully understand
                        // the rest so I'm going to wait until we can have a
                        // reasonable test scenario.
                        codepoint == b' ' as u32
                    }
                }
            };

            if should_modify {
                for (i, modset) in function_keys::modifiers().iter().enumerate() {
                    if !mods.equal(*modset) {
                        continue;
                    }
                    write!(out, "\x1B[27;{};{}~", i + 2, codepoint)
                        .expect("writing to Vec<u8> cannot fail");
                    return;
                }
            }
        }
    }

    // If we match a control sequence, we output that directly. For
    // ctrlSeq we have to use all mods because we want it to only
    // match ctrl+<char>.
    if let Some(char) = ctrl_seq(event.key, event.utf8, event.unshifted_codepoint, all_mods) {
        // C0 sequences support alt-as-esc prefixing.
        if binding_mods.alt {
            out.push(0x1B);
            out.push(char);
            return;
        }

        out.push(char);
        return;
    }

    // If we have no UTF8 text then the only possibility is the
    // alt-prefix handling of unshifted codepoints... so we process that.
    if utf8.is_empty() {
        legacy_alt_prefix(out, event, binding_mods, all_mods, opts);
        return;
    }

    // Let's see if we should apply fixterms to this codepoint.
    // At this stage of key processing, we only need to apply fixterms
    // to unicode codepoints if we have ctrl set.
    if event.mods.ctrl {
        // Important: we want to use the original mods here, not the
        // effective mods. The fixterms spec states the shifted chars
        // should be sent uppercase but Kitty changes that behavior
        // so we'll send all the mods.
        let mut csi_u_mods = CsiUMods::from_input(event.mods);

        // Get our codepoint. If we have more than one codepoint this
        // can't be valid CSIu.
        let mut chars = event.utf8.chars();
        if let Some(char) = chars.next()
            && chars.next().is_none()
        {
            let mut char = char as u32;

            // If our character is A to Z and we have shift set, then
            // we lowercase it. This is a Kitty-specific behavior that
            // we choose to follow and diverge from the fixterms spec.
            // This makes it easier for programs to detect shifted letters
            // for keybindings and is not just theoretical but used by
            // real programs.
            if (b'A' as u32..=b'Z' as u32).contains(&char) && csi_u_mods.shift {
                // We want to rely on apprt to send us the correct
                // unshifted codepoint...
                char = u32::from((char as u8).to_ascii_lowercase());
            }

            // If our unshifted codepoint is identical to the shifted
            // then we consider shift. Otherwise, we do not because the
            // shift key was used to obtain the character. This is specified
            // by fixterms.
            if event.unshifted_codepoint != char {
                csi_u_mods.shift = false;
            }

            write!(out, "\x1B[{};{}u", char, csi_u_mods.seq_int())
                .expect("writing to Vec<u8> cannot fail");
            return;
        }
    }

    // If we have alt-pressed and alt-esc-prefix is enabled, then
    // we need to prefix the utf8 sequence with an esc.
    if legacy_alt_prefix(out, event, binding_mods, all_mods, opts) {
        return;
    }

    // If we are on macOS, command+keys do not encode text. It isn't
    // typical for command+keys on macOS to ever encode text. They
    // don't in native text inputs (i.e. TextEdit) and they also don't
    // in other native terminals (Terminal.app officially but also
    // iTerm2).
    //
    // For Linux, we continue to encode text because it is typical.
    // For example on Gnome Console Super+b will encode a "b" character
    // with legacy encoding.
    if cfg!(target_os = "macos") && all_mods.super_key {
        return;
    }

    out.extend_from_slice(utf8.as_bytes());
}

/// Apply the alt-as-esc prefix to the UTF-8 text, if the modifiers and
/// options call for it. Returns true if anything was written.
fn legacy_alt_prefix(
    out: &mut Vec<u8>,
    event: &KeyEvent<'_>,
    binding_mods: Mods,
    mods: Mods,
    opts: Options,
) -> bool {
    // This only takes effect with alt pressed
    if !binding_mods.alt || !opts.alt_esc_prefix {
        return false;
    }

    // On macOS, we only handle option like alt in certain
    // circumstances. Otherwise, macOS does a unicode translation
    // and we allow that to happen.
    if cfg!(target_os = "macos") {
        match opts.macos_option_as_alt {
            OptionAsAlt::False => return false,
            OptionAsAlt::Left => {
                if mods.sides.alt == ModSide::Right {
                    return false;
                }
            }
            OptionAsAlt::Right => {
                if mods.sides.alt == ModSide::Left {
                    return false;
                }
            }
            OptionAsAlt::True => {}
        }
    }

    // A single byte is already the exact text we want to prefix. In
    // particular, this preserves shifted ASCII punctuation.
    let utf8 = event.utf8;
    if utf8.len() == 1 {
        out.push(0x1B);
        out.extend_from_slice(utf8.as_bytes());
        return true;
    }

    let mut unshifted_buf = [0u8; 4];
    let value: &[u8] = 'value: {
        // On macOS, Option may translate the text into a different Unicode
        // value. When Option is configured as Alt, use the physical key's
        // unshifted codepoint just as the single-byte implementation did.
        if cfg!(target_os = "macos") && event.unshifted_codepoint > 0 {
            let Some(len) = char::from_u32(event.unshifted_codepoint)
                .map(|c| c.encode_utf8(&mut unshifted_buf).len())
            else {
                return false;
            };
            break 'value &unshifted_buf[..len];
        }

        // Outside of the macOS translation case, prefix the complete UTF-8
        // text rather than truncating it to a single byte.
        if !utf8.is_empty() {
            break 'value utf8.as_bytes();
        }

        // Frontends may omit UTF-8 while still supplying the physical key's
        // unshifted codepoint. Encode the complete scalar in that case.
        if event.unshifted_codepoint > 0 {
            let Some(len) = char::from_u32(event.unshifted_codepoint)
                .map(|c| c.encode_utf8(&mut unshifted_buf).len())
            else {
                return false;
            };
            break 'value &unshifted_buf[..len];
        }

        return false;
    };

    out.push(0x1B);
    out.extend_from_slice(value);
    true
}

/// Determines whether the key should be encoded in the xterm
/// "PC-style Function Key" syntax (roughly). This uses the hardcoded
/// table of keys and modifiers that result in a specific sequence.
fn pc_style_function_key(
    keyval: Key,
    mods: Mods,
    cursor_key_application: bool,
    keypad_key_application_req: bool,
    ignore_keypad_with_numlock: bool,
    modify_other_keys: bool, // True if state 2
    backarrow_key_mode: bool,
) -> Option<&'static [u8]> {
    // Keypad application keymode isn't super straightforward.
    // On xterm, in VT220 mode, numlock alone is enough to trigger
    // application mode. But in more modern modes, numlock is
    // ignored by default via mode 1035 (default true). If mode
    // 1035 is on, we always are in numerical keypad mode. If
    // mode 1035 is off, we are in application mode if the
    // proper numlock state is pressed. The numlock state is implicitly
    // determined based on the keycode sent (i.e. 1 with numlock
    // on will be kp_end).
    let keypad_key_application = if ignore_keypad_with_numlock {
        // If we're ignoring keypad then this is always false.
        // In other words, we're always in numerical keypad mode.
        false
    } else {
        // If we're not ignoring then we enable the desired state.
        keypad_key_application_req
    };

    function_keys::find_sequence(
        keyval,
        mods,
        cursor_key_application,
        keypad_key_application,
        modify_other_keys,
        backarrow_key_mode,
    )
}

/// Returns the C0 byte for the key event if it should be used.
/// This converts a key event into the expected terminal behavior
/// such as Ctrl+C turning into 0x03, amongst many other translations.
///
/// This will return `None` if the key event should not be converted
/// into a C0 byte. There are many cases for this and you should read
/// the source code to understand them.
fn ctrl_seq(logical_key: Key, utf8: &str, unshifted_codepoint: u32, mods: Mods) -> Option<u8> {
    let ctrl_only = Mods {
        ctrl: true,
        ..Mods::default()
    }
    .int();

    // If ctrl is not pressed then we never do anything.
    if !mods.ctrl {
        return None;
    }

    let (char, unset_mods) = {
        // We need to only get binding modifiers so we strip lock
        // keys, sides, etc.
        let mut unset_mods = mods.binding();

        // Remove alt from our modifiers because it does not impact whether
        // we are generating a ctrl sequence and we handle the ESC-prefix
        // logic separately.
        unset_mods.alt = false;

        let char: u8 = {
            // If we have exactly one UTF8 byte, we assume that is the
            // character we want to convert to a C0 byte.
            if utf8.len() == 1 {
                utf8.as_bytes()[0]
            } else {
                // If we have a logical key that maps to a single byte
                // printable character, we use that. History to explain this:
                // this was added to support cyrillic keyboard layouts such
                // as Russian and Mongolian. These layouts have a `c` key that
                // maps to U+0441 (cyrillic small letter "c") but every
                // terminal I've tested encodes this as ctrl+c.
                let cp = logical_key.codepoint()?;

                // Otherwise we don't have a character to convert that
                // we can reliably map to a C0 byte.
                if cp > u8::MAX as u32 {
                    return None;
                }

                // For this specific case, we only map to the key if
                // we have exactly ctrl pressed. This is because shift
                // would modify the key and we don't know how to do that
                // properly here (don't have the layout). And we want
                // to encode shift as CSIu.
                if unset_mods.int() != ctrl_only {
                    return None;
                }

                cp as u8
            }
        };

        // Remove shift if we have something outside of the US letter
        // range. This is so that characters such as `ctrl+shift+-`
        // generate the correct ctrl-seq (used by emacs).
        if unset_mods.shift && !char.is_ascii_uppercase() {
            // Special case for fixterms awkward case as specified.
            if char != b'@' {
                unset_mods.shift = false;
            }
        }

        // If the character is uppercase, we convert it to lowercase. We
        // rely on the unshifted codepoint to do this. This handles
        // the scenario where we have caps lock pressed. Note that
        // shifted characters are handled above, if we are just pressing
        // shift then the ctrl-only check will fail later and we won't
        // ctrl-seq encode.
        if char.is_ascii_uppercase()
            && unshifted_codepoint > 0
            && unshifted_codepoint <= u8::MAX as u32
        {
            // Note: the cast is safe due to the check above.
            let byte = unshifted_codepoint as u8;
            return ctrl_seq_byte(byte, unset_mods, ctrl_only);
        }

        // An additional note on caps lock and shift interaction.
        // If we have caps lock set and an ASCII letter is pressed,
        // we lowercase it (above). If we have only control pressed,
        // we process it as a ctrl seq. For example ctrl+M with caps
        // lock but no shift will encode as 0x0D.
        //
        // But, if you press ctrl+shift+m, this will not encode as a
        // ctrl-seq and falls through to CSIu encoding. This lets programs
        // detect the difference between ctrl+M and ctrl+shift+M. This
        // diverges from the fixterms "spec" and most terminals. This
        // only matches Kitty in behavior. But I believe this is a
        // justified divergence because it's a useful distinction.

        (char, unset_mods)
    };

    ctrl_seq_byte(char, unset_mods, ctrl_only)
}

/// Applies the final "only control is set" check and the Kitty C0 mapping.
fn ctrl_seq_byte(char: u8, unset_mods: Mods, ctrl_only: u16) -> Option<u8> {
    // After unsetting, we only continue if we have ONLY control set.
    if unset_mods.int() != ctrl_only {
        return None;
    }

    // From Kitty's key encoding logic. I tried to discern the exact
    // behavior across different terminals but it's not clear, so I'm
    // just going to repeat what Kitty does.
    match char {
        b' ' => Some(0),
        b'/' => Some(31),
        b'0' => Some(48),
        b'1' => Some(49),
        b'2' => Some(0),
        b'3' => Some(27),
        b'4' => Some(28),
        b'5' => Some(29),
        b'6' => Some(30),
        b'7' => Some(31),
        b'8' => Some(127),
        b'9' => Some(57),
        b'?' => Some(127),
        b'@' => Some(0),
        b'\\' => Some(28),
        b']' => Some(29),
        b'^' => Some(30),
        b'_' => Some(31),
        b'a' => Some(1),
        b'b' => Some(2),
        b'c' => Some(3),
        b'd' => Some(4),
        b'e' => Some(5),
        b'f' => Some(6),
        b'g' => Some(7),
        b'h' => Some(8),
        b'j' => Some(10),
        b'k' => Some(11),
        b'l' => Some(12),
        b'n' => Some(14),
        b'o' => Some(15),
        b'p' => Some(16),
        b'q' => Some(17),
        b'r' => Some(18),
        b's' => Some(19),
        b't' => Some(20),
        b'u' => Some(21),
        b'v' => Some(22),
        b'w' => Some(23),
        b'x' => Some(24),
        b'y' => Some(25),
        b'z' => Some(26),
        b'~' => Some(30),

        // These are purposely NOT handled here because of the fixterms
        // specification: https://www.leonerd.org.uk/hacks/fixterms/
        // These are processed as CSI u.
        // 'i' => 0x09,
        // 'm' => 0x0D,
        // '[' => 0x1B,
        _ => None,
    }
}

/// Returns true if this is an ASCII control character, matches libc implementation.
const fn is_control(cp: u32) -> bool {
    cp < 0x20 || cp == 0x7F
}

/// Returns true if this string is comprised of a single
/// control character. This returns false for multi-byte strings.
fn is_control_utf8(str: &str) -> bool {
    str.len() == 1 && is_control(u32::from(str.as_bytes()[0]))
}

/// This is the bitmask for fixterm CSI u modifiers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct CsiUMods {
    shift: bool,
    alt: bool,
    ctrl: bool,
}

impl CsiUMods {
    /// Convert an input mods value into the CSI u mods value.
    const fn from_input(mods: Mods) -> Self {
        Self {
            shift: mods.shift,
            alt: mods.alt,
            ctrl: mods.ctrl,
        }
    }

    /// Returns the raw int value of this packed struct.
    const fn int(self) -> u8 {
        (self.shift as u8) | ((self.alt as u8) << 1) | ((self.ctrl as u8) << 2)
    }

    /// Returns the integer value sent as part of the CSI u sequence.
    /// This adds 1 to the bitmask value as described in the spec.
    const fn seq_int(self) -> u8 {
        self.int() + 1
    }
}

/// This is the bitfields for Kitty modifiers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct KittyMods {
    shift: bool,
    alt: bool,
    ctrl: bool,
    super_key: bool,
    hyper: bool,
    meta: bool,
    caps_lock: bool,
    num_lock: bool,
}

impl KittyMods {
    /// Convert an input mods value into the Kitty mods value.
    fn from_input(_action: Action, _key: Key, mods: Mods) -> Self {
        Self {
            shift: mods.shift,
            alt: mods.alt,
            ctrl: mods.ctrl,
            super_key: mods.super_key,
            caps_lock: mods.caps_lock,
            num_lock: mods.num_lock,
            ..Self::default()
        }
    }

    /// Returns true if the modifiers prevent printable text.
    ///
    /// The `alt_prevents_text` parameter determines whether or not the Alt
    /// modifier prevents printable text. On Linux, this is always true. On
    /// macOS, this is only true if macos-option-as-alt is set.
    const fn prevents_text(self, alt_prevents_text: bool) -> bool {
        (self.alt && alt_prevents_text) || self.ctrl || self.super_key || self.hyper || self.meta
    }

    /// Returns the raw int value of this packed struct.
    const fn int(self) -> u8 {
        (self.shift as u8)
            | ((self.alt as u8) << 1)
            | ((self.ctrl as u8) << 2)
            | ((self.super_key as u8) << 3)
            | ((self.hyper as u8) << 4)
            | ((self.meta as u8) << 5)
            | ((self.caps_lock as u8) << 6)
            | ((self.num_lock as u8) << 7)
    }

    /// Returns the integer value sent as part of the Kitty sequence.
    /// This adds 1 to the bitmask value as described in the spec.
    fn seq_int(self) -> u16 {
        u16::from(self.int()) + 1
    }
}

/// Values for the event code (see "event-type" in the sequence format).
/// Note that Kitty omits the ":1" for the press event but other
/// terminals include it. We'll include it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Event {
    #[default]
    None = 0,
    Press = 1,
    Repeat = 2,
    Release = 3,
}

/// Represents a kitty key sequence and has helpers for encoding it.
/// The sequence from the Kitty specification:
///
/// CSI unicode-key-code:alternate-key-codes ; modifiers:event-type ; text-as-codepoints u
#[derive(Debug, Clone, Copy, Default)]
struct KittySequence<'a> {
    key: u32,
    r#final: u8,
    mods: KittyMods,
    event: Event,
    alternates: [Option<u32>; 2],
    text: &'a str,
}

impl KittySequence<'_> {
    fn encode(&self, out: &mut Vec<u8>) {
        if self.r#final == b'u' || self.r#final == b'~' {
            self.encode_full(out);
        } else {
            self.encode_special(out);
        }
    }

    fn encode_full(&self, out: &mut Vec<u8>) {
        // Key section
        write!(out, "\x1B[{}", self.key).expect("writing to Vec<u8> cannot fail");

        // Write our alternates
        if let Some(shifted) = self.alternates[0] {
            write!(out, ":{shifted}").expect("writing to Vec<u8> cannot fail");
        }
        if let Some(base) = self.alternates[1] {
            if self.alternates[0].is_none() {
                write!(out, "::{base}").expect("writing to Vec<u8> cannot fail");
            } else {
                write!(out, ":{base}").expect("writing to Vec<u8> cannot fail");
            }
        }

        // Mods and events section
        let mods = self.mods.seq_int();
        let mut emit_prior = false;
        if self.event != Event::None && self.event != Event::Press {
            write!(out, ";{mods}:{}", self.event as u8).expect("writing to Vec<u8> cannot fail");
            emit_prior = true;
        } else if mods > 1 {
            write!(out, ";{mods}").expect("writing to Vec<u8> cannot fail");
            emit_prior = true;
        }

        // Text section
        if !self.text.is_empty() {
            let mut count: usize = 0;
            for cp in self.text.chars() {
                let cp = cp as u32;

                // If the codepoint is non-printable ASCII character, skip.
                if is_control(cp) {
                    continue;
                }

                // We need to add our ";". We need to add two if we didn't emit
                // the modifier section. We only do this initially.
                if count == 0 {
                    if !emit_prior {
                        out.push(b';');
                    }
                    out.push(b';');
                } else {
                    out.push(b':');
                }

                write!(out, "{cp}").expect("writing to Vec<u8> cannot fail");
                count += 1;
            }
        }

        out.push(self.r#final);
    }

    fn encode_special(&self, out: &mut Vec<u8>) {
        let mods = self.mods.seq_int();
        if self.event != Event::None {
            write!(out, "\x1B[1;{mods}:{}", self.event as u8)
                .expect("writing to Vec<u8> cannot fail");
            out.push(self.r#final);
            return;
        }

        if mods > 1 {
            write!(out, "\x1B[1;{mods}").expect("writing to Vec<u8> cannot fail");
            out.push(self.r#final);
            return;
        }

        out.extend_from_slice(b"\x1B[");
        out.push(self.r#final);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Encode a Kitty-protocol event into a fresh vector.
    fn enc_kitty(event: &KeyEvent<'_>, opts: Options) -> Vec<u8> {
        let mut out = Vec::new();
        kitty(&mut out, event, opts);
        out
    }

    /// Encode a legacy-protocol event into a fresh vector.
    fn enc_legacy(event: &KeyEvent<'_>, opts: Options) -> Vec<u8> {
        let mut out = Vec::new();
        legacy(&mut out, event, opts);
        out
    }

    #[test]
    fn csi_u_mods_modifier_sequence_values() {
        // This is all sort of trivially seen by looking at the code but
        // we want to make sure we never regress this.
        let mut mods = CsiUMods::default();
        assert_eq!(1, mods.seq_int());

        mods = CsiUMods {
            shift: true,
            ..CsiUMods::default()
        };
        assert_eq!(2, mods.seq_int());

        mods = CsiUMods {
            alt: true,
            ..CsiUMods::default()
        };
        assert_eq!(3, mods.seq_int());

        mods = CsiUMods {
            ctrl: true,
            ..CsiUMods::default()
        };
        assert_eq!(5, mods.seq_int());

        mods = CsiUMods {
            alt: true,
            shift: true,
            ..CsiUMods::default()
        };
        assert_eq!(4, mods.seq_int());

        mods = CsiUMods {
            ctrl: true,
            shift: true,
            ..CsiUMods::default()
        };
        assert_eq!(6, mods.seq_int());

        mods = CsiUMods {
            alt: true,
            ctrl: true,
            ..CsiUMods::default()
        };
        assert_eq!(7, mods.seq_int());

        mods = CsiUMods {
            alt: true,
            ctrl: true,
            shift: true,
        };
        assert_eq!(8, mods.seq_int());
    }

    #[test]
    fn kitty_mods_modifier_sequence_values() {
        // This is all sort of trivially seen by looking at the code but
        // we want to make sure we never regress this.
        let mut mods = KittyMods::default();
        assert_eq!(1, mods.seq_int());

        mods = KittyMods {
            shift: true,
            ..KittyMods::default()
        };
        assert_eq!(2, mods.seq_int());

        mods = KittyMods {
            alt: true,
            ..KittyMods::default()
        };
        assert_eq!(3, mods.seq_int());

        mods = KittyMods {
            ctrl: true,
            ..KittyMods::default()
        };
        assert_eq!(5, mods.seq_int());

        mods = KittyMods {
            alt: true,
            shift: true,
            ..KittyMods::default()
        };
        assert_eq!(4, mods.seq_int());

        mods = KittyMods {
            ctrl: true,
            shift: true,
            ..KittyMods::default()
        };
        assert_eq!(6, mods.seq_int());

        mods = KittyMods {
            alt: true,
            ctrl: true,
            ..KittyMods::default()
        };
        assert_eq!(7, mods.seq_int());

        mods = KittyMods {
            alt: true,
            ctrl: true,
            shift: true,
            ..KittyMods::default()
        };
        assert_eq!(8, mods.seq_int());
    }

    #[test]
    fn kitty_sequence_backspace() {
        // Plain
        {
            let mut out = Vec::new();
            let seq = KittySequence {
                key: 127,
                r#final: b'u',
                ..KittySequence::default()
            };
            seq.encode(&mut out);
            assert_eq!(b"\x1B[127u", out.as_slice());
        }

        // Release event
        {
            let mut out = Vec::new();
            let seq = KittySequence {
                key: 127,
                r#final: b'u',
                event: Event::Release,
                ..KittySequence::default()
            };
            seq.encode(&mut out);
            assert_eq!(b"\x1B[127;1:3u", out.as_slice());
        }

        // Shift
        {
            let mut out = Vec::new();
            let seq = KittySequence {
                key: 127,
                r#final: b'u',
                mods: KittyMods {
                    shift: true,
                    ..KittyMods::default()
                },
                ..KittySequence::default()
            };
            seq.encode(&mut out);
            assert_eq!(b"\x1B[127;2u", out.as_slice());
        }
    }

    #[test]
    fn kitty_sequence_text() {
        // Plain
        {
            let mut out = Vec::new();
            let seq = KittySequence {
                key: 127,
                r#final: b'u',
                text: "A",
                ..KittySequence::default()
            };
            seq.encode(&mut out);
            assert_eq!(b"\x1B[127;;65u", out.as_slice());
        }

        // Release
        {
            let mut out = Vec::new();
            let seq = KittySequence {
                key: 127,
                r#final: b'u',
                event: Event::Release,
                text: "A",
                ..KittySequence::default()
            };
            seq.encode(&mut out);
            assert_eq!(b"\x1B[127;1:3;65u", out.as_slice());
        }

        // Shift
        {
            let mut out = Vec::new();
            let seq = KittySequence {
                key: 127,
                r#final: b'u',
                mods: KittyMods {
                    shift: true,
                    ..KittyMods::default()
                },
                text: "A",
                ..KittySequence::default()
            };
            seq.encode(&mut out);
            assert_eq!(b"\x1B[127;2;65u", out.as_slice());
        }
    }

    #[test]
    fn kitty_sequence_text_with_control_characters() {
        // By itself
        {
            let mut out = Vec::new();
            let seq = KittySequence {
                key: 127,
                r#final: b'u',
                text: "\n",
                ..KittySequence::default()
            };
            seq.encode(&mut out);
            assert_eq!(b"\x1b[127u", out.as_slice());
        }

        // With other printables
        {
            let mut out = Vec::new();
            let seq = KittySequence {
                key: 127,
                r#final: b'u',
                text: "A\n",
                ..KittySequence::default()
            };
            seq.encode(&mut out);
            assert_eq!(b"\x1b[127;;65u", out.as_slice());
        }
    }

    #[test]
    fn kitty_sequence_special_no_mods() {
        let mut out = Vec::new();
        let seq = KittySequence {
            key: 1,
            r#final: b'A',
            ..KittySequence::default()
        };
        seq.encode(&mut out);
        assert_eq!(b"\x1B[A", out.as_slice());
    }

    #[test]
    fn kitty_sequence_special_mods_only() {
        let mut out = Vec::new();
        let seq = KittySequence {
            key: 1,
            r#final: b'A',
            mods: KittyMods {
                shift: true,
                ..KittyMods::default()
            },
            ..KittySequence::default()
        };
        seq.encode(&mut out);
        assert_eq!(b"\x1B[1;2A", out.as_slice());
    }

    #[test]
    fn kitty_sequence_special_mods_and_event() {
        let mut out = Vec::new();
        let seq = KittySequence {
            key: 1,
            r#final: b'A',
            event: Event::Release,
            mods: KittyMods {
                shift: true,
                ..KittyMods::default()
            },
            ..KittySequence::default()
        };
        seq.encode(&mut out);
        assert_eq!(b"\x1B[1;2:3A", out.as_slice());
    }

    #[test]
    fn kitty_plain_text() {
        let out = enc_kitty(
            &KeyEvent {
                key: Key::KeyA,
                utf8: "abcd",
                ..Default::default()
            },
            Options {
                kitty_flags: KittyFlags {
                    disambiguate: true,
                    ..KittyFlags::default()
                },
                ..Options::default()
            },
        );
        assert_eq!(b"abcd", out.as_slice());
    }

    #[test]
    fn kitty_repeat_with_just_disambiguate() {
        let out = enc_kitty(
            &KeyEvent {
                key: Key::KeyA,
                action: Action::Repeat,
                utf8: "a",
                ..Default::default()
            },
            Options {
                kitty_flags: KittyFlags {
                    disambiguate: true,
                    ..KittyFlags::default()
                },
                ..Options::default()
            },
        );
        assert_eq!(b"a", out.as_slice());
    }

    #[test]
    fn kitty_enter_backspace_tab() {
        {
            let out = enc_kitty(
                &KeyEvent {
                    key: Key::Enter,
                    ..Default::default()
                },
                Options {
                    kitty_flags: KittyFlags {
                        disambiguate: true,
                        ..KittyFlags::default()
                    },
                    ..Options::default()
                },
            );
            assert_eq!(b"\r", out.as_slice());
        }
        {
            // DECBKM reset
            let out = enc_kitty(
                &KeyEvent {
                    key: Key::Backspace,
                    ..Default::default()
                },
                Options {
                    kitty_flags: KittyFlags {
                        disambiguate: true,
                        ..KittyFlags::default()
                    },
                    backarrow_key_mode: false,
                    ..Options::default()
                },
            );
            assert_eq!(b"\x7f", out.as_slice());
        }
        {
            // DECBKM set (Kitty does not support DECBKM so there should be no change)
            let out = enc_kitty(
                &KeyEvent {
                    key: Key::Backspace,
                    ..Default::default()
                },
                Options {
                    kitty_flags: KittyFlags {
                        disambiguate: true,
                        ..KittyFlags::default()
                    },
                    backarrow_key_mode: true,
                    ..Options::default()
                },
            );
            assert_eq!(b"\x7f", out.as_slice());
        }
        {
            let out = enc_kitty(
                &KeyEvent {
                    key: Key::Tab,
                    ..Default::default()
                },
                Options {
                    kitty_flags: KittyFlags {
                        disambiguate: true,
                        ..KittyFlags::default()
                    },
                    ..Options::default()
                },
            );
            assert_eq!(b"\t", out.as_slice());
        }

        // No release events if "report_all" is not set
        {
            let out = enc_kitty(
                &KeyEvent {
                    action: Action::Release,
                    key: Key::Enter,
                    ..Default::default()
                },
                Options {
                    kitty_flags: KittyFlags {
                        disambiguate: true,
                        report_events: true,
                        ..KittyFlags::default()
                    },
                    ..Options::default()
                },
            );
            assert_eq!(b"", out.as_slice());
        }
        {
            let out = enc_kitty(
                &KeyEvent {
                    action: Action::Release,
                    key: Key::Backspace,
                    ..Default::default()
                },
                Options {
                    kitty_flags: KittyFlags {
                        disambiguate: true,
                        report_events: true,
                        ..KittyFlags::default()
                    },
                    ..Options::default()
                },
            );
            assert_eq!(b"", out.as_slice());
        }
        {
            let out = enc_kitty(
                &KeyEvent {
                    action: Action::Release,
                    key: Key::Tab,
                    ..Default::default()
                },
                Options {
                    kitty_flags: KittyFlags {
                        disambiguate: true,
                        report_events: true,
                        ..KittyFlags::default()
                    },
                    ..Options::default()
                },
            );
            assert_eq!(b"", out.as_slice());
        }

        // Release events if "report_all" is set
        {
            let out = enc_kitty(
                &KeyEvent {
                    action: Action::Release,
                    key: Key::Enter,
                    ..Default::default()
                },
                Options {
                    kitty_flags: KittyFlags {
                        disambiguate: true,
                        report_events: true,
                        report_all: true,
                        ..KittyFlags::default()
                    },
                    ..Options::default()
                },
            );
            assert_eq!(b"\x1b[13;1:3u", out.as_slice());
        }
        {
            let out = enc_kitty(
                &KeyEvent {
                    action: Action::Release,
                    key: Key::Backspace,
                    ..Default::default()
                },
                Options {
                    kitty_flags: KittyFlags {
                        disambiguate: true,
                        report_events: true,
                        report_all: true,
                        ..KittyFlags::default()
                    },
                    ..Options::default()
                },
            );
            assert_eq!(b"\x1b[127;1:3u", out.as_slice());
        }
        {
            let out = enc_kitty(
                &KeyEvent {
                    action: Action::Release,
                    key: Key::Tab,
                    ..Default::default()
                },
                Options {
                    kitty_flags: KittyFlags {
                        disambiguate: true,
                        report_events: true,
                        report_all: true,
                        ..KittyFlags::default()
                    },
                    ..Options::default()
                },
            );
            assert_eq!(b"\x1b[9;1:3u", out.as_slice());
        }
    }

    #[test]
    fn kitty_shift_backspace_emits_csi_u() {
        // Backspace with shift modifier should emit CSI u sequence, not raw 0x7F.
        // This is important for programs that want to distinguish shift+backspace.
        let out = enc_kitty(
            &KeyEvent {
                key: Key::Backspace,
                mods: Mods {
                    shift: true,
                    ..Mods::default()
                },
                ..Default::default()
            },
            Options {
                kitty_flags: KittyFlags {
                    disambiguate: true,
                    ..KittyFlags::default()
                },
                ..Options::default()
            },
        );
        assert_eq!(b"\x1b[127;2u", out.as_slice());
    }

    #[test]
    fn kitty_alt_backspace_emits_csi_u() {
        let out = enc_kitty(
            &KeyEvent {
                key: Key::Backspace,
                mods: Mods {
                    alt: true,
                    ..Mods::default()
                },
                // macOS may mark Option as consumed while translating the key. With
                // no attached control text, all modifiers must remain effective.
                consumed_mods: Mods {
                    alt: true,
                    ..Mods::default()
                },
                ..Default::default()
            },
            Options {
                kitty_flags: KittyFlags {
                    disambiguate: true,
                    ..KittyFlags::default()
                },
                ..Options::default()
            },
        );
        assert_eq!(b"\x1b[127;3u", out.as_slice());
    }

    #[test]
    fn kitty_shift_enter_emits_csi_u() {
        let out = enc_kitty(
            &KeyEvent {
                key: Key::Enter,
                mods: Mods {
                    shift: true,
                    ..Mods::default()
                },
                ..Default::default()
            },
            Options {
                kitty_flags: KittyFlags {
                    disambiguate: true,
                    ..KittyFlags::default()
                },
                ..Options::default()
            },
        );
        assert_eq!(b"\x1b[13;2u", out.as_slice());
    }

    #[test]
    fn kitty_shift_tab_emits_csi_u() {
        let out = enc_kitty(
            &KeyEvent {
                key: Key::Tab,
                mods: Mods {
                    shift: true,
                    ..Mods::default()
                },
                ..Default::default()
            },
            Options {
                kitty_flags: KittyFlags {
                    disambiguate: true,
                    ..KittyFlags::default()
                },
                ..Options::default()
            },
        );
        assert_eq!(b"\x1b[9;2u", out.as_slice());
    }

    #[test]
    fn kitty_enter_with_all_flags() {
        let out = enc_kitty(
            &KeyEvent {
                key: Key::Enter,
                ..Default::default()
            },
            Options {
                kitty_flags: KittyFlags::TRUE,
                ..Options::default()
            },
        );
        assert_eq!(b"[13u", &out[1..]);
    }

    #[test]
    fn kitty_ctrl_with_all_flags() {
        let out = enc_kitty(
            &KeyEvent {
                key: Key::ControlLeft,
                mods: Mods {
                    ctrl: true,
                    ..Mods::default()
                },
                ..Default::default()
            },
            Options {
                kitty_flags: KittyFlags::TRUE,
                ..Options::default()
            },
        );
        assert_eq!(b"[57442;5u", &out[1..]);
    }

    #[test]
    fn kitty_ctrl_release_with_ctrl_mod_set() {
        let out = enc_kitty(
            &KeyEvent {
                action: Action::Release,
                key: Key::ControlLeft,
                mods: Mods {
                    ctrl: true,
                    ..Mods::default()
                },
                ..Default::default()
            },
            Options {
                kitty_flags: KittyFlags::TRUE,
                ..Options::default()
            },
        );
        assert_eq!(b"[57442;5:3u", &out[1..]);
    }

    #[test]
    fn kitty_delete() {
        let out = enc_kitty(
            &KeyEvent {
                key: Key::Delete,
                utf8: "\x7F",
                ..Default::default()
            },
            Options {
                kitty_flags: KittyFlags {
                    disambiguate: true,
                    ..KittyFlags::default()
                },
                ..Options::default()
            },
        );
        assert_eq!(b"\x1b[3~", out.as_slice());
    }

    #[test]
    fn kitty_composing_with_no_modifier() {
        let out = enc_kitty(
            &KeyEvent {
                key: Key::KeyA,
                mods: Mods {
                    shift: true,
                    ..Mods::default()
                },
                composing: true,
                ..Default::default()
            },
            Options {
                kitty_flags: KittyFlags {
                    disambiguate: true,
                    ..KittyFlags::default()
                },
                ..Options::default()
            },
        );
        assert_eq!(b"", out.as_slice());
    }

    #[test]
    fn kitty_composing_with_modifier() {
        let out = enc_kitty(
            &KeyEvent {
                key: Key::ShiftLeft,
                mods: Mods {
                    shift: true,
                    ..Mods::default()
                },
                composing: true,
                ..Default::default()
            },
            Options {
                kitty_flags: KittyFlags {
                    disambiguate: true,
                    report_all: true,
                    ..KittyFlags::default()
                },
                ..Options::default()
            },
        );
        assert_eq!(b"\x1b[57441;2u", out.as_slice());
    }

    #[test]
    fn kitty_composed_text_with_report_all() {
        let out = enc_kitty(
            &KeyEvent {
                key: Key::Unidentified,
                utf8: "\u{00fb}", // û
                ..Default::default()
            },
            Options {
                kitty_flags: KittyFlags::TRUE,
                ..Options::default()
            },
        );
        assert_eq!("\u{00fb}".as_bytes(), out.as_slice());
    }

    // A key whose base (unshifted) keysym is a dead key has no unshifted
    // codepoint, so it has no kitty entry and falls back to writing the text
    // directly. That must not happen on release or the text is inserted twice.
    #[test]
    fn kitty_text_fallback_on_release() {
        for report_all in [false, true] {
            let out = enc_kitty(
                &KeyEvent {
                    action: Action::Release,
                    key: Key::Unidentified,
                    mods: Mods {
                        shift: true,
                        ..Mods::default()
                    },
                    utf8: "!",
                    ..Default::default()
                },
                Options {
                    kitty_flags: KittyFlags {
                        disambiguate: true,
                        report_events: true,
                        report_alternates: true,
                        report_all,
                        report_associated: true,
                    },
                    ..Options::default()
                },
            );
            assert_eq!(b"", out.as_slice());
        }
    }

    #[test]
    fn kitty_text_fallback_on_repeat() {
        let out = enc_kitty(
            &KeyEvent {
                action: Action::Repeat,
                key: Key::Unidentified,
                mods: Mods {
                    shift: true,
                    ..Mods::default()
                },
                utf8: "!",
                ..Default::default()
            },
            Options {
                kitty_flags: KittyFlags {
                    disambiguate: true,
                    report_events: true,
                    report_alternates: true,
                    report_associated: true,
                    ..KittyFlags::default()
                },
                ..Options::default()
            },
        );
        assert_eq!(b"!", out.as_slice());
    }

    #[test]
    fn kitty_shift_a_on_us_keyboard() {
        let out = enc_kitty(
            &KeyEvent {
                key: Key::KeyA,
                mods: Mods {
                    shift: true,
                    ..Mods::default()
                },
                utf8: "A",
                unshifted_codepoint: 97, // lowercase A
                ..Default::default()
            },
            Options {
                kitty_flags: KittyFlags {
                    disambiguate: true,
                    report_alternates: true,
                    ..KittyFlags::default()
                },
                ..Options::default()
            },
        );
        assert_eq!(b"A", out.as_slice());
    }

    #[test]
    fn kitty_matching_unshifted_codepoint() {
        let out = enc_kitty(
            &KeyEvent {
                key: Key::KeyA,
                mods: Mods {
                    shift: true,
                    ..Mods::default()
                },
                utf8: "A",
                unshifted_codepoint: 65,
                ..Default::default()
            },
            Options {
                kitty_flags: KittyFlags {
                    disambiguate: true,
                    report_all: true,
                    report_alternates: true,
                    ..KittyFlags::default()
                },
                ..Options::default()
            },
        );
        // WARNING: This is not a valid encoding. This is a hypothetical encoding
        // just to test that our logic is correct around matching unshifted
        // codepoints. We get an alternate here because the unshifted_codepoint does
        // not match the base key
        assert_eq!(b"\x1b[65::97;2u", out.as_slice());
    }

    #[test]
    fn kitty_report_alternates_with_caps() {
        let out = enc_kitty(
            &KeyEvent {
                key: Key::KeyJ,
                mods: Mods {
                    caps_lock: true,
                    ..Mods::default()
                },
                utf8: "J",
                unshifted_codepoint: 106,
                ..Default::default()
            },
            Options {
                kitty_flags: KittyFlags {
                    disambiguate: true,
                    report_all: true,
                    report_alternates: true,
                    report_associated: true,
                    ..KittyFlags::default()
                },
                ..Options::default()
            },
        );
        assert_eq!(b"\x1b[106;65;74u", out.as_slice());
    }

    #[test]
    fn kitty_shifted_colon_is_text_when_reporting_events() {
        let opts = Options {
            kitty_flags: KittyFlags {
                disambiguate: true,
                report_events: true,
                ..KittyFlags::default()
            },
            ..Options::default()
        };
        for action in [Action::Press, Action::Repeat] {
            let out = enc_kitty(
                &KeyEvent {
                    action,
                    key: Key::Semicolon,
                    mods: Mods {
                        shift: true,
                        ..Mods::default()
                    },
                    utf8: ":",
                    unshifted_codepoint: u32::from(';'),
                    ..Default::default()
                },
                opts,
            );
            assert_eq!(out, b":");
        }
    }

    #[test]
    fn kitty_report_alternates_colon_shift_semicolon() {
        let out = enc_kitty(
            &KeyEvent {
                key: Key::Semicolon,
                mods: Mods {
                    shift: true,
                    ..Mods::default()
                },
                utf8: ":",
                unshifted_codepoint: u32::from(b';'),
                ..Default::default()
            },
            Options {
                kitty_flags: KittyFlags {
                    disambiguate: true,
                    report_all: true,
                    report_alternates: true,
                    report_associated: true,
                    ..KittyFlags::default()
                },
                ..Options::default()
            },
        );
        assert_eq!(b"\x1b[59:58;2;58u", out.as_slice());
    }

    #[test]
    fn kitty_report_alternates_with_ru_layout() {
        let out = enc_kitty(
            &KeyEvent {
                key: Key::Semicolon,
                utf8: "ч",
                unshifted_codepoint: 1095,
                ..Default::default()
            },
            Options {
                kitty_flags: KittyFlags {
                    disambiguate: true,
                    report_all: true,
                    report_alternates: true,
                    report_associated: true,
                    ..KittyFlags::default()
                },
                ..Options::default()
            },
        );
        assert_eq!(b"\x1b[1095::59;;1095u", out.as_slice());
    }

    #[test]
    fn kitty_report_alternates_with_ru_layout_shifted() {
        let out = enc_kitty(
            &KeyEvent {
                key: Key::Semicolon,
                mods: Mods {
                    shift: true,
                    ..Mods::default()
                },
                utf8: "Ч",
                unshifted_codepoint: 1095,
                ..Default::default()
            },
            Options {
                kitty_flags: KittyFlags {
                    disambiguate: true,
                    report_all: true,
                    report_alternates: true,
                    report_associated: true,
                    ..KittyFlags::default()
                },
                ..Options::default()
            },
        );
        assert_eq!(b"\x1b[1095:1063:59;2;1063u", out.as_slice());
    }

    #[test]
    fn kitty_report_alternates_with_ru_layout_caps_lock() {
        let out = enc_kitty(
            &KeyEvent {
                key: Key::Semicolon,
                mods: Mods {
                    caps_lock: true,
                    ..Mods::default()
                },
                utf8: "Ч",
                unshifted_codepoint: 1095,
                ..Default::default()
            },
            Options {
                kitty_flags: KittyFlags {
                    disambiguate: true,
                    report_all: true,
                    report_alternates: true,
                    report_associated: true,
                    ..KittyFlags::default()
                },
                ..Options::default()
            },
        );
        assert_eq!(b"\x1b[1095::59;65;1063u", out.as_slice());
    }

    #[test]
    fn kitty_report_alternates_with_hu_layout_release() {
        let out = enc_kitty(
            &KeyEvent {
                action: Action::Release,
                key: Key::BracketLeft,
                mods: Mods {
                    ctrl: true,
                    ..Mods::default()
                },
                utf8: "",
                unshifted_codepoint: 337,
                ..Default::default()
            },
            Options {
                kitty_flags: KittyFlags::TRUE,
                ..Options::default()
            },
        );
        assert_eq!(b"[337::91;5:3u", &out[1..]);
    }

    // macOS generates utf8 text for arrow keys.
    #[test]
    fn kitty_up_arrow_with_utf8() {
        let out = enc_kitty(
            &KeyEvent {
                key: Key::ArrowUp,
                utf8: "\u{001e}",
                ..Default::default()
            },
            Options {
                kitty_flags: KittyFlags {
                    disambiguate: true,
                    ..KittyFlags::default()
                },
                ..Options::default()
            },
        );
        assert_eq!(b"\x1b[A", out.as_slice());
    }

    #[test]
    fn kitty_shift_tab() {
        let out = enc_kitty(
            &KeyEvent {
                key: Key::Tab,
                mods: Mods {
                    shift: true,
                    ..Mods::default()
                },
                utf8: "",
                ..Default::default()
            },
            Options {
                kitty_flags: KittyFlags {
                    disambiguate: true,
                    report_alternates: true,
                    ..KittyFlags::default()
                },
                ..Options::default()
            },
        );
        assert_eq!(b"\x1b[9;2u", out.as_slice());
    }

    #[test]
    fn kitty_left_shift() {
        let out = enc_kitty(
            &KeyEvent {
                key: Key::ShiftLeft,
                ..Default::default()
            },
            Options {
                kitty_flags: KittyFlags {
                    disambiguate: true,
                    report_alternates: true,
                    ..KittyFlags::default()
                },
                ..Options::default()
            },
        );
        assert_eq!(b"", out.as_slice());
    }

    #[test]
    fn kitty_left_shift_with_report_all() {
        let out = enc_kitty(
            &KeyEvent {
                key: Key::ShiftLeft,
                ..Default::default()
            },
            Options {
                kitty_flags: KittyFlags {
                    disambiguate: true,
                    report_all: true,
                    ..KittyFlags::default()
                },
                ..Options::default()
            },
        );
        assert_eq!(b"\x1b[57441u", out.as_slice());
    }

    #[test]
    fn kitty_report_associated_with_alt_text_on_macos_with_option() {
        if !cfg!(target_os = "macos") {
            return;
        }

        let out = enc_kitty(
            &KeyEvent {
                key: Key::KeyW,
                mods: Mods {
                    alt: true,
                    ..Mods::default()
                },
                utf8: "∑",
                unshifted_codepoint: 119,
                ..Default::default()
            },
            Options {
                kitty_flags: KittyFlags {
                    disambiguate: true,
                    report_all: true,
                    report_alternates: true,
                    report_associated: true,
                    ..KittyFlags::default()
                },
                macos_option_as_alt: OptionAsAlt::False,
                ..Options::default()
            },
        );
        assert_eq!(b"\x1b[119;3;8721u", out.as_slice());
    }

    #[test]
    fn kitty_report_associated_with_alt_text_on_macos_with_alt() {
        if !cfg!(target_os = "macos") {
            return;
        }

        {
            // With Alt modifier
            let out = enc_kitty(
                &KeyEvent {
                    key: Key::KeyW,
                    mods: Mods {
                        alt: true,
                        ..Mods::default()
                    },
                    utf8: "∑",
                    unshifted_codepoint: 119,
                    ..Default::default()
                },
                Options {
                    kitty_flags: KittyFlags {
                        disambiguate: true,
                        report_all: true,
                        report_alternates: true,
                        report_associated: true,
                        ..KittyFlags::default()
                    },
                    macos_option_as_alt: OptionAsAlt::True,
                    ..Options::default()
                },
            );
            assert_eq!(b"\x1b[119;3u", out.as_slice());
        }

        {
            // Without Alt modifier
            let out = enc_kitty(
                &KeyEvent {
                    key: Key::KeyW,
                    utf8: "∑",
                    unshifted_codepoint: 119,
                    ..Default::default()
                },
                Options {
                    kitty_flags: KittyFlags {
                        disambiguate: true,
                        report_all: true,
                        report_alternates: true,
                        report_associated: true,
                        ..KittyFlags::default()
                    },
                    macos_option_as_alt: OptionAsAlt::True,
                    ..Options::default()
                },
            );
            assert_eq!(b"\x1b[119;;8721u", out.as_slice());
        }
    }

    #[test]
    fn kitty_report_associated_with_modifiers() {
        let out = enc_kitty(
            &KeyEvent {
                key: Key::KeyJ,
                mods: Mods {
                    ctrl: true,
                    ..Mods::default()
                },
                utf8: "j",
                unshifted_codepoint: 106,
                ..Default::default()
            },
            Options {
                kitty_flags: KittyFlags {
                    disambiguate: true,
                    report_all: true,
                    report_alternates: true,
                    report_associated: true,
                    ..KittyFlags::default()
                },
                ..Options::default()
            },
        );
        assert_eq!(b"\x1b[106;5u", out.as_slice());
    }

    #[test]
    fn kitty_report_associated() {
        let out = enc_kitty(
            &KeyEvent {
                key: Key::KeyJ,
                mods: Mods {
                    shift: true,
                    ..Mods::default()
                },
                utf8: "J",
                unshifted_codepoint: 106,
                ..Default::default()
            },
            Options {
                kitty_flags: KittyFlags {
                    disambiguate: true,
                    report_all: true,
                    report_alternates: true,
                    report_associated: true,
                    ..KittyFlags::default()
                },
                ..Options::default()
            },
        );
        assert_eq!(b"\x1b[106:74;2;74u", out.as_slice());
    }

    #[test]
    fn kitty_report_associated_on_release() {
        let out = enc_kitty(
            &KeyEvent {
                action: Action::Release,
                key: Key::KeyJ,
                mods: Mods {
                    shift: true,
                    ..Mods::default()
                },
                utf8: "J",
                unshifted_codepoint: 106,
                ..Default::default()
            },
            Options {
                kitty_flags: KittyFlags::TRUE,
                ..Options::default()
            },
        );
        assert_eq!(b"[106:74;2:3u", &out[1..]);
    }

    #[test]
    fn kitty_alternates_omit_control_characters() {
        let out = enc_kitty(
            &KeyEvent {
                key: Key::Delete,
                utf8: "\x7F",
                ..Default::default()
            },
            Options {
                kitty_flags: KittyFlags {
                    disambiguate: true,
                    report_alternates: true,
                    report_all: true,
                    ..KittyFlags::default()
                },
                ..Options::default()
            },
        );
        assert_eq!(b"\x1b[3~", out.as_slice());
    }

    #[test]
    fn kitty_enter_with_utf8_dead_key_state() {
        let out = enc_kitty(
            &KeyEvent {
                key: Key::Enter,
                utf8: "A",
                unshifted_codepoint: 0x0D,
                ..Default::default()
            },
            Options {
                kitty_flags: KittyFlags {
                    disambiguate: true,
                    report_alternates: true,
                    report_all: true,
                    ..KittyFlags::default()
                },
                ..Options::default()
            },
        );
        assert_eq!(b"A", out.as_slice());
    }

    #[test]
    fn kitty_keypad_number() {
        let out = enc_kitty(
            &KeyEvent {
                key: Key::Numpad1,
                utf8: "1",
                ..Default::default()
            },
            Options {
                kitty_flags: KittyFlags::TRUE,
                ..Options::default()
            },
        );
        assert_eq!(b"[57400;;49u", &out[1..]);
    }

    #[test]
    fn kitty_backspace_with_utf8_dead_key_state() {
        let out = enc_kitty(
            &KeyEvent {
                key: Key::Backspace,
                utf8: "A",
                unshifted_codepoint: 0x0D,
                ..Default::default()
            },
            Options {
                kitty_flags: KittyFlags::TRUE,
                ..Options::default()
            },
        );
        assert_eq!(b"", out.as_slice());
    }

    #[test]
    fn legacy_backspace_with_utf8_dead_key_state() {
        let out = enc_legacy(
            &KeyEvent {
                key: Key::Backspace,
                utf8: "A",
                unshifted_codepoint: 0x0D,
                ..Default::default()
            },
            Options::default(),
        );
        assert_eq!(b"", out.as_slice());
    }

    #[test]
    fn kitty_backspace_decbkm_reset_report_all() {
        let out = enc_kitty(
            &KeyEvent {
                key: Key::Backspace,
                ..Default::default()
            },
            Options {
                kitty_flags: KittyFlags::TRUE,
                backarrow_key_mode: false,
                ..Options::default()
            },
        );
        assert_eq!(b"\x1b[127u", out.as_slice());
    }

    #[test]
    fn kitty_backspace_decbkm_set_report_all() {
        // Kitty does not support DECBKM so there should be no difference.
        let out = enc_kitty(
            &KeyEvent {
                key: Key::Backspace,
                ..Default::default()
            },
            Options {
                kitty_flags: KittyFlags::TRUE,
                backarrow_key_mode: true,
                ..Options::default()
            },
        );
        assert_eq!(b"\x1b[127u", out.as_slice());
    }

    #[test]
    fn legacy_enter_with_utf8_dead_key_state() {
        let out = enc_legacy(
            &KeyEvent {
                key: Key::Enter,
                utf8: "A",
                unshifted_codepoint: 0x0D,
                ..Default::default()
            },
            Options::default(),
        );
        assert_eq!(b"A", out.as_slice());
    }

    #[test]
    fn legacy_esc_with_utf8_dead_key_state() {
        let out = enc_legacy(
            &KeyEvent {
                key: Key::Escape,
                utf8: "A",
                unshifted_codepoint: 0x0D,
                ..Default::default()
            },
            Options::default(),
        );
        assert_eq!(b"A", out.as_slice());
    }

    #[test]
    fn legacy_alt_escape_with_modify_other_state_2() {
        {
            let out = enc_legacy(
                &KeyEvent {
                    key: Key::Escape,
                    mods: Mods {
                        alt: true,
                        ..Mods::default()
                    },
                    ..Default::default()
                },
                Options::default(),
            );
            assert_eq!(b"\x1b\x1b", out.as_slice());
        }

        {
            let out = enc_legacy(
                &KeyEvent {
                    key: Key::Escape,
                    mods: Mods {
                        alt: true,
                        ..Mods::default()
                    },
                    ..Default::default()
                },
                Options {
                    modify_other_keys_state_2: true,
                    ..Options::default()
                },
            );
            assert_eq!(b"\x1b[27;3;27~", out.as_slice());
        }
    }

    #[test]
    fn legacy_ctrl_shift_minus_underscore_on_us() {
        let out = enc_legacy(
            &KeyEvent {
                key: Key::Minus,
                mods: Mods {
                    ctrl: true,
                    shift: true,
                    ..Mods::default()
                },
                utf8: "_",
                ..Default::default()
            },
            Options::default(),
        );
        assert_eq!(b"\x1F", out.as_slice());
    }

    #[test]
    fn legacy_ctrl_alt_c() {
        let out = enc_legacy(
            &KeyEvent {
                key: Key::KeyC,
                mods: Mods {
                    ctrl: true,
                    alt: true,
                    ..Mods::default()
                },
                utf8: "c",
                ..Default::default()
            },
            Options::default(),
        );
        assert_eq!(b"\x1b\x03", out.as_slice());
    }

    #[test]
    fn legacy_alt_c() {
        let out = enc_legacy(
            &KeyEvent {
                key: Key::KeyC,
                utf8: "c",
                mods: Mods {
                    alt: true,
                    ..Mods::default()
                },
                ..Default::default()
            },
            Options {
                alt_esc_prefix: true,
                macos_option_as_alt: OptionAsAlt::True,
                ..Options::default()
            },
        );
        assert_eq!(b"\x1Bc", out.as_slice());
    }

    #[test]
    fn legacy_alt_e_only_unshifted() {
        let out = enc_legacy(
            &KeyEvent {
                key: Key::KeyE,
                unshifted_codepoint: u32::from(b'e'),
                mods: Mods {
                    alt: true,
                    ..Mods::default()
                },
                ..Default::default()
            },
            Options {
                alt_esc_prefix: true,
                macos_option_as_alt: OptionAsAlt::True,
                ..Options::default()
            },
        );
        assert_eq!(b"\x1Be", out.as_slice());
    }

    #[test]
    fn legacy_alt_unicode() {
        struct Case {
            text: &'static str,
            codepoint: u32,
            expected: &'static [u8],
        }

        let cases = [
            Case {
                text: "é",
                codepoint: u32::from('é'),
                expected: b"\x1B\xc3\xa9",
            },
            Case {
                text: "ő",
                codepoint: u32::from('ő'),
                expected: b"\x1B\xc5\x91",
            },
            Case {
                text: "界",
                codepoint: u32::from('界'),
                expected: b"\x1B\xe7\x95\x8c",
            },
            Case {
                text: "😀",
                codepoint: u32::from('😀'),
                expected: b"\x1B\xf0\x9f\x98\x80",
            },
        ];

        for case in cases {
            let out = enc_legacy(
                &KeyEvent {
                    key: Key::Unidentified,
                    utf8: case.text,
                    unshifted_codepoint: case.codepoint,
                    mods: Mods {
                        alt: true,
                        ..Mods::default()
                    },
                    ..Default::default()
                },
                Options {
                    alt_esc_prefix: true,
                    macos_option_as_alt: OptionAsAlt::True,
                    ..Options::default()
                },
            );
            assert_eq!(case.expected, out.as_slice());
        }
    }

    #[test]
    fn legacy_alt_unicode_only_unshifted() {
        let out = enc_legacy(
            &KeyEvent {
                key: Key::Unidentified,
                unshifted_codepoint: u32::from('界'),
                mods: Mods {
                    alt: true,
                    ..Mods::default()
                },
                ..Default::default()
            },
            Options {
                alt_esc_prefix: true,
                macos_option_as_alt: OptionAsAlt::True,
                ..Options::default()
            },
        );
        assert_eq!(b"\x1B\xe7\x95\x8c", out.as_slice());
    }

    #[test]
    fn legacy_alt_unicode_without_unshifted() {
        let out = enc_legacy(
            &KeyEvent {
                key: Key::Unidentified,
                utf8: "😀",
                mods: Mods {
                    alt: true,
                    ..Mods::default()
                },
                ..Default::default()
            },
            Options {
                alt_esc_prefix: true,
                macos_option_as_alt: OptionAsAlt::True,
                ..Options::default()
            },
        );
        assert_eq!(b"\x1B\xf0\x9f\x98\x80", out.as_slice());
    }

    #[test]
    fn legacy_alt_x_macos() {
        if !cfg!(target_os = "macos") {
            return;
        }

        let out = enc_legacy(
            &KeyEvent {
                key: Key::KeyC,
                utf8: "≈",
                unshifted_codepoint: u32::from(b'c'),
                mods: Mods {
                    alt: true,
                    ..Mods::default()
                },
                ..Default::default()
            },
            Options {
                alt_esc_prefix: true,
                macos_option_as_alt: OptionAsAlt::True,
                ..Options::default()
            },
        );
        assert_eq!(b"\x1Bc", out.as_slice());
    }

    #[test]
    fn legacy_shift_alt_period_macos() {
        if !cfg!(target_os = "macos") {
            return;
        }

        let out = enc_legacy(
            &KeyEvent {
                key: Key::Period,
                utf8: ">",
                unshifted_codepoint: u32::from(b'.'),
                mods: Mods {
                    alt: true,
                    shift: true,
                    ..Mods::default()
                },
                ..Default::default()
            },
            Options {
                alt_esc_prefix: true,
                macos_option_as_alt: OptionAsAlt::True,
                ..Options::default()
            },
        );
        assert_eq!(b"\x1B>", out.as_slice());
    }

    #[test]
    fn legacy_alt_cyrillic_f() {
        let out = enc_legacy(
            &KeyEvent {
                key: Key::KeyF,
                utf8: "ф",
                mods: Mods {
                    alt: true,
                    ..Mods::default()
                },
                ..Default::default()
            },
            Options {
                alt_esc_prefix: true,
                macos_option_as_alt: OptionAsAlt::True,
                ..Options::default()
            },
        );
        assert_eq!(b"\x1B\xd1\x84", out.as_slice());
    }

    #[test]
    fn legacy_ctrl_c() {
        let out = enc_legacy(
            &KeyEvent {
                key: Key::KeyC,
                mods: Mods {
                    ctrl: true,
                    ..Mods::default()
                },
                utf8: "c",
                ..Default::default()
            },
            Options::default(),
        );
        assert_eq!(b"\x03", out.as_slice());
    }

    #[test]
    fn legacy_ctrl_space() {
        let out = enc_legacy(
            &KeyEvent {
                key: Key::Space,
                mods: Mods {
                    ctrl: true,
                    ..Mods::default()
                },
                utf8: " ",
                ..Default::default()
            },
            Options::default(),
        );
        assert_eq!(b"\x00", out.as_slice());
    }

    #[test]
    fn legacy_ctrl_shift_backspace() {
        let out = enc_legacy(
            &KeyEvent {
                key: Key::Backspace,
                mods: Mods {
                    ctrl: true,
                    shift: true,
                    ..Mods::default()
                },
                ..Default::default()
            },
            Options::default(),
        );
        assert_eq!(b"\x08", out.as_slice());
    }

    #[test]
    fn legacy_ctrl_alt_shift_backspace() {
        let event = KeyEvent {
            key: Key::Backspace,
            mods: Mods {
                ctrl: true,
                alt: true,
                shift: true,
                ..Mods::default()
            },
            ..Default::default()
        };

        let out = enc_legacy(&event, Options::default());
        assert_eq!(b"\x1b\x08", out.as_slice());

        let out = enc_legacy(
            &event,
            Options {
                modify_other_keys_state_2: true,
                ..Options::default()
            },
        );
        assert_eq!(b"\x1b[27;8;127~", out.as_slice());
    }

    #[test]
    fn legacy_backspace_decbkm_reset() {
        let out = enc_legacy(
            &KeyEvent {
                key: Key::Backspace,
                ..Default::default()
            },
            Options {
                backarrow_key_mode: false,
                ..Options::default()
            },
        );
        assert_eq!(b"\x7f", out.as_slice());
    }

    #[test]
    fn legacy_backspace_decbkm_reset_with_ctrl() {
        let out = enc_legacy(
            &KeyEvent {
                key: Key::Backspace,
                mods: Mods {
                    ctrl: true,
                    ..Mods::default()
                },
                ..Default::default()
            },
            Options {
                backarrow_key_mode: false,
                ..Options::default()
            },
        );
        assert_eq!(b"\x08", out.as_slice());
    }

    #[test]
    fn legacy_backspace_decbkm_set() {
        let out = enc_legacy(
            &KeyEvent {
                key: Key::Backspace,
                ..Default::default()
            },
            Options {
                backarrow_key_mode: true,
                ..Options::default()
            },
        );
        assert_eq!(b"\x08", out.as_slice());
    }

    #[test]
    fn legacy_backspace_decbkm_set_with_ctrl() {
        let out = enc_legacy(
            &KeyEvent {
                key: Key::Backspace,
                mods: Mods {
                    ctrl: true,
                    ..Mods::default()
                },
                ..Default::default()
            },
            Options {
                backarrow_key_mode: true,
                ..Options::default()
            },
        );
        assert_eq!(b"\x7f", out.as_slice());
    }

    #[test]
    fn legacy_ctrl_shift_char_with_modify_other_state_2() {
        let out = enc_legacy(
            &KeyEvent {
                key: Key::KeyH,
                mods: Mods {
                    ctrl: true,
                    shift: true,
                    ..Mods::default()
                },
                utf8: "H",
                ..Default::default()
            },
            Options {
                modify_other_keys_state_2: true,
                ..Options::default()
            },
        );
        assert_eq!(b"\x1b[27;6;72~", out.as_slice());
    }

    #[test]
    fn legacy_ctrl_char_with_modify_other_state_2() {
        let out = enc_legacy(
            &KeyEvent {
                key: Key::KeyP,
                mods: Mods {
                    ctrl: true,
                    ..Mods::default()
                },
                utf8: "p",
                ..Default::default()
            },
            Options {
                modify_other_keys_state_2: true,
                ..Options::default()
            },
        );
        assert_eq!(b"\x1b[27;5;112~", out.as_slice());
    }

    #[test]
    fn legacy_ctrl_char_without_modify_other_state_2() {
        let out = enc_legacy(
            &KeyEvent {
                key: Key::KeyP,
                mods: Mods {
                    ctrl: true,
                    ..Mods::default()
                },
                utf8: "p",
                ..Default::default()
            },
            Options::default(),
        );
        assert_eq!(b"\x10", out.as_slice());
    }

    #[test]
    fn legacy_ctrl_shift_char_with_modify_other_state_2_and_consumed_mods() {
        let out = enc_legacy(
            &KeyEvent {
                key: Key::KeyH,
                mods: Mods {
                    ctrl: true,
                    shift: true,
                    ..Mods::default()
                },
                consumed_mods: Mods {
                    shift: true,
                    ..Mods::default()
                },
                utf8: "H",
                ..Default::default()
            },
            Options {
                modify_other_keys_state_2: true,
                ..Options::default()
            },
        );
        assert_eq!(b"\x1b[27;6;72~", out.as_slice());
    }

    #[test]
    fn legacy_alt_digit_with_modify_other_state_2() {
        let out = enc_legacy(
            &KeyEvent {
                key: Key::Digit8,
                mods: Mods {
                    alt: true,
                    ..Mods::default()
                },
                consumed_mods: Mods::default(),
                utf8: "8",
                ..Default::default()
            },
            Options {
                modify_other_keys_state_2: true,
                macos_option_as_alt: OptionAsAlt::True,
                ..Options::default()
            },
        );
        assert_eq!(b"\x1b[27;3;56~", out.as_slice());
    }

    #[test]
    fn legacy_alt_digit_with_modify_other_state_2_and_macos_option_as_alt_false() {
        if !cfg!(target_os = "macos") {
            return;
        }
        let out = enc_legacy(
            &KeyEvent {
                key: Key::Digit8,
                mods: Mods {
                    alt: true,
                    ..Mods::default()
                },
                consumed_mods: Mods {
                    alt: true,
                    ..Mods::default()
                },
                // common translation of option+8 with European keyboard layouts
                utf8: "[",
                ..Default::default()
            },
            Options {
                modify_other_keys_state_2: true,
                macos_option_as_alt: OptionAsAlt::False,
                ..Options::default()
            },
        );
        assert_eq!(b"[", out.as_slice());
    }

    #[test]
    fn legacy_fixterm_awkward_letters() {
        {
            let out = enc_legacy(
                &KeyEvent {
                    key: Key::KeyI,
                    mods: Mods {
                        ctrl: true,
                        ..Mods::default()
                    },
                    utf8: "i",
                    ..Default::default()
                },
                Options::default(),
            );
            assert_eq!(b"\x1b[105;5u", out.as_slice());
        }
        {
            let out = enc_legacy(
                &KeyEvent {
                    key: Key::KeyM,
                    mods: Mods {
                        ctrl: true,
                        ..Mods::default()
                    },
                    utf8: "m",
                    ..Default::default()
                },
                Options::default(),
            );
            assert_eq!(b"\x1b[109;5u", out.as_slice());
        }
        {
            let out = enc_legacy(
                &KeyEvent {
                    key: Key::BracketLeft,
                    mods: Mods {
                        ctrl: true,
                        ..Mods::default()
                    },
                    utf8: "[",
                    ..Default::default()
                },
                Options::default(),
            );
            assert_eq!(b"\x1b[91;5u", out.as_slice());
        }
        {
            let out = enc_legacy(
                &KeyEvent {
                    key: Key::Digit2,
                    mods: Mods {
                        ctrl: true,
                        shift: true,
                        ..Mods::default()
                    },
                    utf8: "@",
                    unshifted_codepoint: u32::from(b'2'),
                    ..Default::default()
                },
                Options::default(),
            );
            assert_eq!(b"\x1b[64;5u", out.as_slice());
        }
    }

    // These tests apply Kitty's behavior to CSIu where ctrl+shift+letter
    // is sent as the unshifted letter with the shift modifier present.
    #[test]
    fn legacy_ctrl_shift_letter_ascii() {
        let out = enc_legacy(
            &KeyEvent {
                key: Key::KeyM,
                mods: Mods {
                    ctrl: true,
                    shift: true,
                    ..Mods::default()
                },
                utf8: "M",
                unshifted_codepoint: u32::from(b'm'),
                ..Default::default()
            },
            Options::default(),
        );
        assert_eq!(b"\x1b[109;6u", out.as_slice());
    }

    #[test]
    fn legacy_shift_function_key_should_use_all_mods() {
        let out = enc_legacy(
            &KeyEvent {
                key: Key::ArrowUp,
                mods: Mods {
                    shift: true,
                    ..Mods::default()
                },
                consumed_mods: Mods {
                    shift: true,
                    ..Mods::default()
                },
                ..Default::default()
            },
            Options::default(),
        );
        assert_eq!(b"\x1b[1;2A", out.as_slice());
    }

    #[test]
    fn legacy_keypad_enter() {
        let out = enc_legacy(
            &KeyEvent {
                key: Key::NumpadEnter,
                ..Default::default()
            },
            Options::default(),
        );
        assert_eq!(b"\r", out.as_slice());
    }

    #[test]
    fn legacy_keypad_1() {
        let out = enc_legacy(
            &KeyEvent {
                key: Key::Numpad1,
                utf8: "1",
                ..Default::default()
            },
            Options::default(),
        );
        assert_eq!(b"1", out.as_slice());
    }

    #[test]
    fn legacy_keypad_1_with_modify_other_state_2() {
        {
            let out = enc_legacy(
                &KeyEvent {
                    key: Key::Numpad1,
                    mods: Mods {
                        ctrl: true,
                        ..Mods::default()
                    },
                    utf8: "1",
                    ..Default::default()
                },
                Options {
                    modify_other_keys_state_2: true,
                    ..Options::default()
                },
            );
            assert_eq!(b"1", out.as_slice());
        }

        {
            let out = enc_legacy(
                &KeyEvent {
                    key: Key::Numpad1,
                    mods: Mods {
                        ctrl: true,
                        ..Mods::default()
                    },
                    utf8: "1",
                    ..Default::default()
                },
                Options {
                    keypad_key_application: true,
                    modify_other_keys_state_2: true,
                    ..Options::default()
                },
            );
            assert_eq!(b"\x1bO5q", out.as_slice());
        }
    }

    #[test]
    fn legacy_keypad_1_with_application_keypad() {
        let out = enc_legacy(
            &KeyEvent {
                key: Key::Numpad1,
                utf8: "1",
                ..Default::default()
            },
            Options {
                keypad_key_application: true,
                ..Options::default()
            },
        );
        assert_eq!(b"\x1bOq", out.as_slice());
    }

    #[test]
    fn legacy_keypad_1_with_application_keypad_and_numlock() {
        let out = enc_legacy(
            &KeyEvent {
                key: Key::Numpad1,
                mods: Mods {
                    num_lock: true,
                    ..Mods::default()
                },
                utf8: "1",
                ..Default::default()
            },
            Options {
                keypad_key_application: true,
                ..Options::default()
            },
        );
        assert_eq!(b"\x1bOq", out.as_slice());
    }

    #[test]
    fn legacy_keypad_1_with_application_keypad_and_numlock_ignore() {
        let out = enc_legacy(
            &KeyEvent {
                key: Key::Numpad1,
                mods: Mods {
                    num_lock: false,
                    ..Mods::default()
                },
                utf8: "1",
                ..Default::default()
            },
            Options {
                keypad_key_application: true,
                ignore_keypad_with_numlock: true,
                ..Options::default()
            },
        );
        assert_eq!(b"1", out.as_slice());
    }

    #[test]
    fn legacy_f1_through_f5() {
        // F1
        {
            let out = enc_legacy(
                &KeyEvent {
                    key: Key::F1,
                    mods: Mods {
                        ctrl: true,
                        ..Mods::default()
                    },
                    ..Default::default()
                },
                Options::default(),
            );
            assert_eq!(b"\x1b[1;5P", out.as_slice());
        }

        // F2
        {
            let out = enc_legacy(
                &KeyEvent {
                    key: Key::F2,
                    mods: Mods {
                        ctrl: true,
                        ..Mods::default()
                    },
                    ..Default::default()
                },
                Options::default(),
            );
            assert_eq!(b"\x1b[1;5Q", out.as_slice());
        }

        // F3
        {
            let out = enc_legacy(
                &KeyEvent {
                    key: Key::F3,
                    mods: Mods {
                        ctrl: true,
                        ..Mods::default()
                    },
                    ..Default::default()
                },
                Options::default(),
            );
            assert_eq!(b"\x1b[13;5~", out.as_slice());
        }

        // F4
        {
            let out = enc_legacy(
                &KeyEvent {
                    key: Key::F4,
                    mods: Mods {
                        ctrl: true,
                        ..Mods::default()
                    },
                    ..Default::default()
                },
                Options::default(),
            );
            assert_eq!(b"\x1b[1;5S", out.as_slice());
        }

        // F5 uses new encoding
        {
            let out = enc_legacy(
                &KeyEvent {
                    key: Key::F5,
                    mods: Mods {
                        ctrl: true,
                        ..Mods::default()
                    },
                    ..Default::default()
                },
                Options::default(),
            );
            assert_eq!(b"\x1b[15;5~", out.as_slice());
        }
    }

    #[test]
    fn legacy_f13_through_f25() {
        let cases = [
            (Key::F13, 25),
            (Key::F14, 26),
            (Key::F15, 28),
            (Key::F16, 29),
            (Key::F17, 31),
            (Key::F18, 32),
            (Key::F19, 33),
            (Key::F20, 34),
            (Key::F21, 42),
            (Key::F22, 43),
            (Key::F23, 44),
            (Key::F24, 45),
            (Key::F25, 46),
        ];

        for (key, code) in cases {
            {
                let out = enc_legacy(
                    &KeyEvent {
                        key,
                        ..Default::default()
                    },
                    Options::default(),
                );
                let expected = format!("\x1b[{code}~");
                assert_eq!(expected.as_bytes(), out.as_slice());
            }

            {
                let out = enc_legacy(
                    &KeyEvent {
                        key,
                        mods: Mods {
                            ctrl: true,
                            ..Mods::default()
                        },
                        ..Default::default()
                    },
                    Options {
                        modify_other_keys_state_2: true,
                        ..Options::default()
                    },
                );
                let expected = format!("\x1b[{code};5~");
                assert_eq!(expected.as_bytes(), out.as_slice());
            }
        }
    }

    #[test]
    fn legacy_help_and_context_menu() {
        let cases = [(Key::Help, 28), (Key::ContextMenu, 29)];

        for (key, code) in cases {
            {
                let out = enc_legacy(
                    &KeyEvent {
                        key,
                        ..Default::default()
                    },
                    Options::default(),
                );
                let expected = format!("\x1b[{code}~");
                assert_eq!(expected.as_bytes(), out.as_slice());
            }

            {
                let out = enc_legacy(
                    &KeyEvent {
                        key,
                        mods: Mods {
                            ctrl: true,
                            ..Mods::default()
                        },
                        ..Default::default()
                    },
                    Options {
                        modify_other_keys_state_2: true,
                        ..Options::default()
                    },
                );
                let expected = format!("\x1b[{code};5~");
                assert_eq!(expected.as_bytes(), out.as_slice());
            }
        }
    }

    #[test]
    fn legacy_left_shift_tab() {
        let out = enc_legacy(
            &KeyEvent {
                key: Key::Tab,
                mods: Mods {
                    shift: true,
                    sides: crate::input::key_mods::Sides {
                        shift: ModSide::Left,
                        ..Default::default()
                    },
                    ..Mods::default()
                },
                ..Default::default()
            },
            Options::default(),
        );
        assert_eq!(b"\x1b[Z", out.as_slice());
    }

    #[test]
    fn legacy_right_shift_tab() {
        let out = enc_legacy(
            &KeyEvent {
                key: Key::Tab,
                mods: Mods {
                    shift: true,
                    sides: crate::input::key_mods::Sides {
                        shift: ModSide::Right,
                        ..Default::default()
                    },
                    ..Mods::default()
                },
                ..Default::default()
            },
            Options::default(),
        );
        assert_eq!(b"\x1b[Z", out.as_slice());
    }

    #[test]
    fn legacy_hu_layout_ctrl_sends_proper_codepoint() {
        let out = enc_legacy(
            &KeyEvent {
                key: Key::BracketLeft,
                mods: Mods {
                    ctrl: true,
                    ..Mods::default()
                },
                utf8: "ő",
                unshifted_codepoint: 337,
                ..Default::default()
            },
            Options::default(),
        );
        assert_eq!(b"[337;5u", &out[1..]);
    }

    #[test]
    fn legacy_super_only_on_macos_with_text() {
        if !cfg!(target_os = "macos") {
            return;
        }

        let out = enc_legacy(
            &KeyEvent {
                key: Key::KeyB,
                utf8: "b",
                mods: Mods {
                    super_key: true,
                    ..Mods::default()
                },
                ..Default::default()
            },
            Options::default(),
        );
        assert_eq!(b"", out.as_slice());
    }

    #[test]
    fn legacy_super_and_other_mods_on_macos_with_text() {
        if !cfg!(target_os = "macos") {
            return;
        }

        let out = enc_legacy(
            &KeyEvent {
                key: Key::KeyB,
                utf8: "B",
                mods: Mods {
                    super_key: true,
                    shift: true,
                    ..Mods::default()
                },
                ..Default::default()
            },
            Options::default(),
        );
        assert_eq!(b"", out.as_slice());
    }

    #[test]
    fn legacy_backspace_with_del_utf8_decbkm_reset() {
        let out = enc_legacy(
            &KeyEvent {
                key: Key::Backspace,
                utf8: "\x7F",
                unshifted_codepoint: 0x08,
                ..Default::default()
            },
            Options {
                backarrow_key_mode: false,
                ..Options::default()
            },
        );
        assert_eq!(b"\x7F", out.as_slice());
    }

    #[test]
    fn legacy_backspace_with_del_utf8_decbkm_set() {
        let out = enc_legacy(
            &KeyEvent {
                key: Key::Backspace,
                utf8: "\x7F",
                unshifted_codepoint: 0x08,
                ..Default::default()
            },
            Options {
                backarrow_key_mode: true,
                ..Options::default()
            },
        );
        assert_eq!(b"\x08", out.as_slice());
    }

    #[test]
    fn ctrlseq_normal_ctrl_c() {
        let seq = ctrl_seq(
            Key::Unidentified,
            "c",
            u32::from(b'c'),
            Mods {
                ctrl: true,
                ..Mods::default()
            },
        );
        assert_eq!(Some(0x03), seq);
    }

    #[test]
    fn ctrlseq_normal_ctrl_c_right_control() {
        let seq = ctrl_seq(
            Key::Unidentified,
            "c",
            u32::from(b'c'),
            Mods {
                ctrl: true,
                sides: crate::input::key_mods::Sides {
                    ctrl: ModSide::Right,
                    ..Default::default()
                },
                ..Mods::default()
            },
        );
        assert_eq!(Some(0x03), seq);
    }

    #[test]
    fn ctrlseq_alt_should_be_allowed() {
        let seq = ctrl_seq(
            Key::Unidentified,
            "c",
            u32::from(b'c'),
            Mods {
                alt: true,
                ctrl: true,
                ..Mods::default()
            },
        );
        assert_eq!(Some(0x03), seq);
    }

    #[test]
    fn ctrlseq_no_ctrl_does_nothing() {
        assert_eq!(
            None,
            ctrl_seq(Key::Unidentified, "c", u32::from(b'c'), Mods::default())
        );
    }

    #[test]
    fn ctrlseq_shifted_non_character() {
        let seq = ctrl_seq(
            Key::Unidentified,
            "_",
            u32::from(b'-'),
            Mods {
                ctrl: true,
                shift: true,
                ..Mods::default()
            },
        );
        assert_eq!(Some(0x1F), seq);
    }

    #[test]
    fn ctrlseq_caps_ascii_letter() {
        let seq = ctrl_seq(
            Key::Unidentified,
            "C",
            u32::from(b'c'),
            Mods {
                ctrl: true,
                caps_lock: true,
                ..Mods::default()
            },
        );
        assert_eq!(Some(0x03), seq);
    }

    #[test]
    fn ctrlseq_shift_does_not_generate_ctrl_seq() {
        assert_eq!(
            None,
            ctrl_seq(
                Key::Unidentified,
                "C",
                u32::from(b'c'),
                Mods {
                    shift: true,
                    ..Mods::default()
                },
            )
        );
        assert_eq!(
            None,
            ctrl_seq(
                Key::Unidentified,
                "C",
                u32::from(b'c'),
                Mods {
                    shift: true,
                    ctrl: true,
                    ..Mods::default()
                },
            )
        );
    }

    #[test]
    fn ctrlseq_russian_ctrl_c() {
        let seq = ctrl_seq(
            Key::KeyC,
            "с",
            0x0441,
            Mods {
                ctrl: true,
                ..Mods::default()
            },
        );
        assert_eq!(Some(0x03), seq);
    }

    #[test]
    fn ctrlseq_russian_shifted_ctrl_c() {
        let seq = ctrl_seq(
            Key::KeyC,
            "с",
            0x0441,
            Mods {
                ctrl: true,
                shift: true,
                ..Mods::default()
            },
        );
        assert_eq!(None, seq);
    }

    #[test]
    fn ctrlseq_russian_alt_ctrl_c() {
        let seq = ctrl_seq(
            Key::KeyC,
            "с",
            0x0441,
            Mods {
                ctrl: true,
                alt: true,
                ..Mods::default()
            },
        );
        assert_eq!(Some(0x03), seq);
    }

    #[test]
    fn ctrlseq_right_ctrl_c() {
        let seq = ctrl_seq(
            Key::KeyC,
            "с",
            u32::from(b'c'),
            Mods {
                ctrl: true,
                sides: crate::input::key_mods::Sides {
                    ctrl: ModSide::Right,
                    ..Default::default()
                },
                ..Mods::default()
            },
        );
        assert_eq!(Some(0x03), seq);
    }
}
