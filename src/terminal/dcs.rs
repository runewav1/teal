//! DCS command handling.
//!
//! This is a port of `src/terminal/dcs.zig`. The [`Handler`] is hooked into
//! the stream handler: `hook`, `put`, and `unhook` are meant to be called from
//! the terminal stream's DCS hook, put, and unhook callbacks respectively.
//!
//! # Divergence from Ghostty
//!
//! - The tmux control-mode command is not ported. An `ESC P 1000 p` hook is
//!   therefore unknown and ignored, just like a build of Ghostty with the
//!   `tmux_control_mode` terminal option disabled. The command union and
//!   handler state have no tmux variants.
//! - Terminfo lookup is not ported. XTGETTCAP only implements the request
//!   side: the requested key list is collected, uppercased, and exposed for
//!   iteration exactly like upstream. A future stream handler owns turning
//!   those keys into responses.
//! - Allocation is infallible in Rust, so the allocator parameter and the
//!   command's `deinit` are gone; [`Handler`]'s owning values are released on
//!   drop. The configured byte limit still applies.
//! - [`Command::Decrqss`] encoding appends into a caller-provided slice and
//!   returns [`None`] when the slice is too small instead of returning a
//!   writer error. The encoded bytes and [`Decrqss::MAX_RESPONSE_BYTES`] are
//!   unchanged.
//! - [`XtgetTcap::keys`] returns a restartable [`Keys`] iterator rather than
//!   mutating an index inside the command, so the upstream key sequence is
//!   preserved without shadowing [`Iterator::next`].
//! - A command is dispatched only after a complete ST. Ghostty's parser emits
//!   `dcs_unhook` on every exit from `dcs_passthrough`, so CAN, SUB, or a
//!   replacement ESC also finalize the command. This port treats those exits
//!   as cancellation and discards the buffered command instead.

use super::modes::Mode;
use super::parser;
use super::screen::CursorStyle;
use super::terminal::Terminal;

/// DCS command handler.
///
/// Hook this into a terminal stream handler. A handler is reusable: after
/// `unhook` or `discard` it returns to the inactive state.
#[derive(Debug)]
pub struct Handler {
    state: State,

    /// Maximum bytes any DCS command can take. This prevents malicious input
    /// from causing unbounded allocation. Upstream uses the same 1MB default.
    pub max_bytes: usize,
}

impl Default for Handler {
    fn default() -> Self {
        Self {
            state: State::Inactive,
            max_bytes: 1024 * 1024,
        }
    }
}

impl Handler {
    /// Release any state held by the handler.
    pub fn deinit(&mut self) {
        self.discard();
    }

    /// Handle a DCS hook.
    ///
    /// Returns a command if the hook starts a supported command. Unknown hooks
    /// put the handler in the ignore state until the matching unhook.
    pub fn hook(&mut self, dcs: &parser::DCS) -> Option<Command> {
        debug_assert!(matches!(self.state, State::Inactive));

        // Initialize our state to ignore in case the hook is unknown.
        self.state = State::Ignore;

        let hook = self.try_hook(dcs)?;
        self.state = hook.state;
        hook.command
    }

    /// Handle one DCS data byte.
    ///
    /// Returns a command if the byte completes one. This port has no tmux
    /// control mode, so it always returns [`None`].
    pub fn put(&mut self, byte: u8) -> Option<Command> {
        self.put_slice(std::slice::from_ref(&byte));
        None
    }

    /// Handle a run of DCS data bytes.
    ///
    /// This is equivalent to calling [`Handler::put`] for every byte in order,
    /// including discarding the command as soon as it would exceed its limit.
    pub fn put_slice(&mut self, bytes: &[u8]) {
        if self.try_put_slice(bytes).is_err() {
            // On error, discard our state and ignore the rest of the command.
            self.discard();
            self.state = State::Ignore;
        }
    }

    /// Handle the completed end of a DCS command (ST).
    ///
    /// The stream must call this only when a full ST ended the string. Use
    /// [`Handler::discard`] for CAN, SUB, or a replacement ESC.
    pub fn unhook(&mut self) -> Option<Command> {
        // Some commands transfer memory ownership into the returned command
        // (XTGETTCAP here), so the state is replaced rather than deinitialized
        // in place.
        match std::mem::replace(&mut self.state, State::Inactive) {
            State::Inactive | State::Ignore => None,

            State::XtgetTcap(mut data) => {
                for byte in &mut data {
                    *byte = byte.to_ascii_uppercase();
                }
                Some(Command::XtgetTcap(XtgetTcap { data }))
            }

            State::Decrqss { data, len } => Some(Command::Decrqss(match len {
                0 => Decrqss::None,
                1 => match data[0] {
                    b'm' => Decrqss::Sgr,
                    b'r' => Decrqss::Decstbm,
                    b's' => Decrqss::Decslrm,
                    _ => Decrqss::None,
                },
                2 => match data {
                    [b' ', b'q'] => Decrqss::Decscusr,
                    _ => Decrqss::None,
                },
                _ => unreachable!("DECRQSS buffers at most two bytes"),
            })),
        }
    }

    fn try_hook(&self, dcs: &parser::DCS) -> Option<Hook> {
        match dcs.intermediates.as_slice() {
            [] => match dcs.final_ {
                // Tmux control mode is not ported. See the module docs.
                b'p' => None,
                _ => None,
            },

            [b'+'] => match dcs.final_ {
                // XTGETTCAP
                // https://github.com/mitchellh/ghostty/issues/517
                b'q' => Some(Hook {
                    state: State::XtgetTcap(Vec::with_capacity(128)),
                    command: None,
                }),
                _ => None,
            },

            [b'$'] => match dcs.final_ {
                // DECRQSS
                b'q' => Some(Hook {
                    state: State::Decrqss {
                        data: [0; 2],
                        len: 0,
                    },
                    command: None,
                }),
                _ => None,
            },

            _ => None,
        }
    }

    fn try_put_slice(&mut self, bytes: &[u8]) -> Result<(), PutError> {
        match &mut self.state {
            State::Inactive | State::Ignore => {}
            State::XtgetTcap(list) => {
                if bytes.len() > self.max_bytes.saturating_sub(list.len()) {
                    return Err(PutError);
                }
                list.extend_from_slice(bytes);
            }
            State::Decrqss { data, len } => {
                let index = usize::from(*len);
                if bytes.len() > data.len() - index {
                    return Err(PutError);
                }
                data[index..index + bytes.len()].copy_from_slice(bytes);
                *len += bytes.len() as u8;
            }
        }

        Ok(())
    }

    /// Abandon the current command without dispatching it.
    ///
    /// The stream calls this when CAN, SUB, or a replacement ESC ends a DCS
    /// string. Only [`Handler::unhook`] after a complete ST may return a
    /// command.
    pub(crate) fn discard(&mut self) {
        // Dropping the old state releases any buffered XTGETTCAP bytes.
        self.state = State::Inactive;
    }
}

/// The error from putting a byte into a command that is full.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PutError;

struct Hook {
    state: State,
    command: Option<Command>,
}

/// A command completed by a DCS handler.
#[derive(Debug)]
pub enum Command {
    /// XTGETTCAP: the requested terminfo keys.
    XtgetTcap(XtgetTcap),

    /// DECRQSS: a request-terminal-state setting.
    Decrqss(Decrqss),
}

/// The requested terminfo keys of an XTGETTCAP command.
#[derive(Debug)]
pub struct XtgetTcap {
    data: Vec<u8>,
}

impl XtgetTcap {
    /// The raw uppercased request data, including `;` separators.
    pub fn data(&self) -> &[u8] {
        &self.data
    }

    /// Iterate over the requested keys.
    ///
    /// Upstream stores the cursor in `XTGETTCAP` and exposes `next`; this
    /// port's iterator is immutable and can be restarted, while yielding the
    /// same key sequence.
    pub fn keys(&self) -> Keys<'_> {
        Keys {
            data: &self.data,
            i: 0,
        }
    }
}

/// An iterator over the keys of an [`XtgetTcap`] request.
#[derive(Debug)]
pub struct Keys<'a> {
    data: &'a [u8],
    i: usize,
}

impl<'a> Iterator for Keys<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<Self::Item> {
        if self.i >= self.data.len() {
            return None;
        }

        let remaining = &self.data[self.i..];
        let index = remaining
            .iter()
            .position(|byte| *byte == b';')
            .unwrap_or(remaining.len());

        // At the end, `index + 1` is one past the end. That is fine because
        // the next call sees `i >= data.len()` and returns None without
        // reading.
        self.i += index + 1;

        Some(&remaining[..index])
    }
}

/// Supported DECRQSS settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decrqss {
    /// The request is not for a setting we support.
    None,
    Sgr,
    Decscusr,
    Decstbm,
    Decslrm,
}

impl Decrqss {
    /// Fixed upper bound for an encoded DECRQSS response.
    ///
    /// Upstream's comptime-calculated maximum was around 63 bytes at the time
    /// of writing, so 256 leaves ample room for future settings.
    pub const MAX_RESPONSE_BYTES: usize = 256;

    /// Encode the response for this request into `response`.
    ///
    /// Returns the encoded bytes, or [`None`] if `response` cannot hold the
    /// entire response. The first byte of the response indicates success with
    /// a `1` and failure with a `0`.
    pub fn encode<'a>(&self, terminal: &Terminal, response: &'a mut [u8]) -> Option<&'a [u8]> {
        const PREFIX_LEN: usize = 5; // "\x1bP0$r"
        const SUFFIX: &[u8] = b"\x1b\\";

        let mut body = String::new();
        match self {
            Self::None => {}
            Self::Sgr => {
                body.push_str(&terminal.print_attributes());
                body.push('m');
            }
            Self::Decscusr => {
                let blink = terminal.modes.get(Mode::CursorBlinking);
                let style = match terminal.screens.active().cursor.cursor_style {
                    CursorStyle::Block | CursorStyle::BlockHollow => {
                        if blink {
                            1
                        } else {
                            2
                        }
                    }
                    CursorStyle::Underline => {
                        if blink {
                            3
                        } else {
                            4
                        }
                    }
                    CursorStyle::Bar => {
                        if blink {
                            5
                        } else {
                            6
                        }
                    }
                };
                use std::fmt::Write;
                let _ = write!(&mut body, "{style} q");
            }
            Self::Decstbm => {
                use std::fmt::Write;
                let _ = write!(
                    &mut body,
                    "{};{}r",
                    terminal.scrolling_region.top + 1,
                    terminal.scrolling_region.bottom + 1
                );
            }
            Self::Decslrm => {
                if terminal.modes.get(Mode::EnableLeftAndRightMargin) {
                    use std::fmt::Write;
                    let _ = write!(
                        &mut body,
                        "{};{}s",
                        terminal.scrolling_region.left + 1,
                        terminal.scrolling_region.right + 1
                    );
                }
            }
        }

        let valid = !body.is_empty();
        let total = PREFIX_LEN + body.len() + SUFFIX.len();
        if response.len() < total {
            return None;
        }

        let prefix: &[u8] = if valid { b"\x1bP1$r" } else { b"\x1bP0$r" };
        response[..PREFIX_LEN].copy_from_slice(prefix);
        response[PREFIX_LEN..PREFIX_LEN + body.len()].copy_from_slice(body.as_bytes());
        response[PREFIX_LEN + body.len()..total].copy_from_slice(SUFFIX);

        Some(&response[..total])
    }
}

#[derive(Debug)]
enum State {
    /// Not in a DCS command.
    Inactive,

    /// We're hooked, but the command is unknown or went invalid, so the rest
    /// of the command is ignored.
    Ignore,

    /// XTGETTCAP request bytes.
    XtgetTcap(Vec<u8>),

    /// DECRQSS request bytes.
    Decrqss { data: [u8; 2], len: u8 },
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::sgr;
    use crate::terminal::{ansi, color};

    fn dcs(intermediates: &[u8], final_: u8) -> parser::DCS {
        parser::DCS {
            intermediates: intermediates.to_vec(),
            params: Vec::new(),
            final_,
        }
    }

    #[test]
    fn unknown_dcs_command() {
        let mut h = Handler::default();
        h.deinit();

        assert!(h.hook(&dcs(b"", b'A')).is_none());
        assert!(matches!(h.state, State::Ignore));
        assert!(h.unhook().is_none());
        assert!(matches!(h.state, State::Inactive));
    }

    #[test]
    fn xtgettcap_command() {
        let mut h = Handler::default();
        h.deinit();

        assert!(h.hook(&dcs(b"+", b'q')).is_none());
        for byte in b"536D756C78" {
            assert!(h.put(*byte).is_none());
        }

        let cmd = h.unhook().unwrap();
        let Command::XtgetTcap(value) = &cmd else {
            panic!("expected XTGETTCAP");
        };
        let mut keys = value.keys();
        assert_eq!(Some(b"536D756C78".as_slice()), keys.next());
        assert_eq!(None, keys.next());
    }

    #[test]
    fn xtgettcap_mixed_case() {
        let mut h = Handler::default();
        h.deinit();

        assert!(h.hook(&dcs(b"+", b'q')).is_none());
        for byte in b"536d756C78" {
            assert!(h.put(*byte).is_none());
        }

        let cmd = h.unhook().unwrap();
        let Command::XtgetTcap(value) = &cmd else {
            panic!("expected XTGETTCAP");
        };
        let mut keys = value.keys();
        assert_eq!(Some(b"536D756C78".as_slice()), keys.next());
        assert_eq!(None, keys.next());
    }

    #[test]
    fn xtgettcap_command_multiple_keys() {
        let mut h = Handler::default();
        h.deinit();

        assert!(h.hook(&dcs(b"+", b'q')).is_none());
        for byte in b"536D756C78;536D756C78" {
            assert!(h.put(*byte).is_none());
        }

        let cmd = h.unhook().unwrap();
        let Command::XtgetTcap(value) = &cmd else {
            panic!("expected XTGETTCAP");
        };
        let mut keys = value.keys();
        assert_eq!(Some(b"536D756C78".as_slice()), keys.next());
        assert_eq!(Some(b"536D756C78".as_slice()), keys.next());
        assert_eq!(None, keys.next());
    }

    #[test]
    fn xtgettcap_command_invalid_data() {
        let mut h = Handler::default();
        h.deinit();

        assert!(h.hook(&dcs(b"+", b'q')).is_none());
        for byte in b"who;536D756C78" {
            assert!(h.put(*byte).is_none());
        }

        let cmd = h.unhook().unwrap();
        let Command::XtgetTcap(value) = &cmd else {
            panic!("expected XTGETTCAP");
        };
        let mut keys = value.keys();
        assert_eq!(Some(b"WHO".as_slice()), keys.next());
        assert_eq!(Some(b"536D756C78".as_slice()), keys.next());
        assert_eq!(None, keys.next());
    }

    #[test]
    fn decrqss_command() {
        let mut h = Handler::default();
        h.deinit();

        assert!(h.hook(&dcs(b"$", b'q')).is_none());
        assert!(h.put(b'm').is_none());

        let cmd = h.unhook().unwrap();
        assert!(matches!(cmd, Command::Decrqss(Decrqss::Sgr)));
    }

    #[test]
    fn decrqss_invalid_command() {
        let mut h = Handler::default();
        h.deinit();

        assert!(h.hook(&dcs(b"$", b'q')).is_none());
        assert!(h.put(b'z').is_none());
        let cmd = h.unhook().unwrap();
        assert!(matches!(cmd, Command::Decrqss(Decrqss::None)));

        h.discard();

        assert!(h.hook(&dcs(b"$", b'q')).is_none());
        assert!(h.put(b'"').is_none());
        assert!(h.put(b' ').is_none());
        assert!(h.put(b'q').is_none());
        assert!(h.unhook().is_none());
    }

    #[test]
    fn decrqss_response_encoding() {
        let mut t = Terminal::init(Default::default()).unwrap();

        fn expect_response(term: &Terminal, request: Decrqss, expected: &str) {
            let mut buf = [0u8; Decrqss::MAX_RESPONSE_BYTES];
            let encoded = request.encode(term, &mut buf).unwrap();
            assert_eq!(expected.as_bytes(), encoded);
        }

        expect_response(&t, Decrqss::None, "\x1BP0$r\x1B\\");
        expect_response(&t, Decrqss::Sgr, "\x1BP1$r0m\x1B\\");

        t.set_attribute(sgr::Attribute::Bold).unwrap();
        t.set_attribute(sgr::Attribute::Underline(sgr::Underline::Curly))
            .unwrap();
        expect_response(&t, Decrqss::Sgr, "\x1BP1$r0;1;4:3m\x1B\\");

        t.set_cursor_style(ansi::CursorStyle::SteadyUnderline);
        expect_response(&t, Decrqss::Decscusr, "\x1BP1$r4 q\x1B\\");

        t.scrolling_region.top = 4;
        t.scrolling_region.bottom = 19;
        expect_response(&t, Decrqss::Decstbm, "\x1BP1$r5;20r\x1B\\");

        expect_response(&t, Decrqss::Decslrm, "\x1BP0$r\x1B\\");
        t.modes.set(Mode::EnableLeftAndRightMargin, true);
        t.scrolling_region.left = 2;
        t.scrolling_region.right = 69;
        expect_response(&t, Decrqss::Decslrm, "\x1BP1$r3;70s\x1B\\");
    }

    #[test]
    fn decrqss_largest_response_fits_fixed_buffer() {
        let mut t = Terminal::init(Default::default()).unwrap();

        t.set_attribute(sgr::Attribute::Bold).unwrap();
        t.set_attribute(sgr::Attribute::Faint).unwrap();
        t.set_attribute(sgr::Attribute::Italic).unwrap();
        t.set_attribute(sgr::Attribute::Underline(sgr::Underline::Dashed))
            .unwrap();
        t.set_attribute(sgr::Attribute::Blink).unwrap();
        t.set_attribute(sgr::Attribute::Inverse).unwrap();
        t.set_attribute(sgr::Attribute::Invisible).unwrap();
        t.set_attribute(sgr::Attribute::Strikethrough).unwrap();
        t.set_attribute(sgr::Attribute::Overline).unwrap();
        t.set_attribute(sgr::Attribute::DirectColorFg(color::RGB {
            r: 255,
            g: 255,
            b: 255,
        }))
        .unwrap();
        t.set_attribute(sgr::Attribute::DirectColorBg(color::RGB {
            r: 255,
            g: 255,
            b: 255,
        }))
        .unwrap();

        let mut buf = [0u8; Decrqss::MAX_RESPONSE_BYTES];
        let encoded = Decrqss::Sgr.encode(&t, &mut buf).unwrap();

        let expected = "\x1BP1$r0;1;2;3;4:5;53;5;7;8;9\
                        ;38:2::255:255:255\
                        ;48:2::255:255:255m\x1B\\";
        assert_eq!(expected.as_bytes(), encoded);
        assert!(encoded.len() <= Decrqss::MAX_RESPONSE_BYTES);
    }

    #[test]
    fn tmux_enter_and_implicit_exit() {
        // Upstream skips this test when tmux control mode is not built. This
        // port does not port the tmux control module at all, so the hook is
        // unknown, exactly like a Ghostty build with the option disabled.
        let mut h = Handler::default();
        h.deinit();

        assert!(
            h.hook(&parser::DCS {
                intermediates: Vec::new(),
                params: vec![1000],
                final_: b'p',
            })
            .is_none()
        );
        assert!(matches!(h.state, State::Ignore));
        assert!(h.unhook().is_none());
    }
}
