//! VT-series parser for escape and control sequences.
//!
//! This is implemented directly as the state machine described on vt100.net:
//! <https://vt100.net/emu/dec_ansi_parser>
//!
//! This is a port of `src/terminal/Parser.zig`.
//!
//! # Divergence from Ghostty
//!
//! Zig's `Action.CSI`, `Action.ESC`, and `Action.DCS` borrow the parser's
//! intermediate and parameter buffers, so they are only valid until the next
//! call to [`Parser::next`]. Rust cannot express that self-referential borrow,
//! so those payloads are copied into owned [`Vec`]s. `Action.OscDispatch`
//! likewise owns a cloned [`osc::Command`].
//!
//! Because Rust cannot nest a struct inside an enum or its `impl`, the payload
//! structs are module-level [`CSI`], [`ESC`], and [`DCS`] types. The reserved
//! Zig field name `final` is spelled `final_`. [`Action::Print`] carries a
//! `u32`; Zig's `u21` has no distinct Rust type, and the parser only ever
//! supplies bytes.
//!
//! The parser arrays are zero-initialized instead of left `undefined`; every
//! element is overwritten before it is read, so behavior is unchanged.

use crate::terminal::osc;
use crate::terminal::parse_table;

/// Maximum number of intermediate characters during parsing. This is 4
/// because we also use the intermediates array for UTF-8 decoding which can
/// be at most 4 bytes.
pub const MAX_INTERMEDIATE: usize = 4;

/// Maximum number of CSI parameters. This is arbitrary. Practically, the only
/// CSI command that uses more than 3 parameters is the SGR command which can
/// be infinitely long. 24 is a reasonable limit based on empirical data. This
/// used to be 16 but Kakoune has a SGR command that uses 17 parameters.
///
/// We could in the future make this the static limit and then allocate after
/// but that's a lot more work and practically it's so rare to exceed this
/// number.
pub const MAX_PARAMS: usize = 24;

/// The state of the VT parser state machine.
///
/// The first states match Ghostty's `Parser.State`; the transition table
/// indexes by these values.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum State {
    Ground = 0,
    Escape = 1,
    EscapeIntermediate = 2,
    CsiEntry = 3,
    CsiIntermediate = 4,
    CsiParam = 5,
    CsiIgnore = 6,
    DcsEntry = 7,
    DcsParam = 8,
    DcsIntermediate = 9,
    DcsPassthrough = 10,
    DcsIgnore = 11,
    OscString = 12,
    SosPmApcString = 13,
    /// ESC after a DCS payload; the next byte completes ST or replaces it.
    DcsEscape = 14,
    /// ESC after an OSC payload; the next byte completes ST or replaces it.
    OscEscape = 15,
    /// ESC after an APC payload; the next byte completes ST or replaces it.
    ApcEscape = 16,
}

impl State {
    /// Every state, in table order.
    pub const ALL: [Self; 17] = [
        Self::Ground,
        Self::Escape,
        Self::EscapeIntermediate,
        Self::CsiEntry,
        Self::CsiIntermediate,
        Self::CsiParam,
        Self::CsiIgnore,
        Self::DcsEntry,
        Self::DcsParam,
        Self::DcsIntermediate,
        Self::DcsPassthrough,
        Self::DcsIgnore,
        Self::OscString,
        Self::SosPmApcString,
        Self::DcsEscape,
        Self::OscEscape,
        Self::ApcEscape,
    ];

    /// Convert a table index to a state.
    pub const fn from_index(index: usize) -> Self {
        Self::ALL[index]
    }
}

/// An action taken during a state transition.
///
/// This is the parser's internal transition action, not the public
/// [`Action`] emitted to callers.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TransitionAction {
    None = 0,
    Ignore = 1,
    Print = 2,
    Execute = 3,
    Collect = 4,
    Param = 5,
    EscDispatch = 6,
    CsiDispatch = 7,
    Put = 8,
    OscPut = 9,
    ApcPut = 10,
}

/// The separator used between CSI parameters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sep {
    Semicolon = 0,
    Colon = 1,
}

/// A set of parameter indexes that were followed by a colon separator rather
/// than a semicolon.
///
/// This is `std.bit_set.Static(MAX_PARAMS)` in Ghostty.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SepList {
    bits: u32,
}

impl SepList {
    /// An empty separator list.
    pub const EMPTY: Self = Self { bits: 0 };

    /// Mark the separator after parameter `idx` as a colon.
    pub fn set(&mut self, idx: usize) {
        debug_assert!(idx < MAX_PARAMS);
        self.bits |= 1 << idx;
    }

    /// Mark the separator after parameter `idx` as a semicolon.
    pub fn unset(&mut self, idx: usize) {
        debug_assert!(idx < MAX_PARAMS);
        self.bits &= !(1 << idx);
    }

    /// Return true if the separator after parameter `idx` is a colon.
    ///
    /// Indexes outside the valid range have no separator.
    pub const fn is_set(&self, idx: usize) -> bool {
        idx < MAX_PARAMS && self.bits & (1 << idx) != 0
    }

    /// Return the number of colon separators.
    pub const fn count(&self) -> usize {
        self.bits.count_ones() as usize
    }

    /// Remove all separators.
    pub const fn clear(&mut self) {
        self.bits = 0;
    }
}

/// Action is the action that a caller of the parser is expected to take as a
/// result of some input character.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Draw character to the screen. This is a unicode codepoint.
    Print(u32),

    /// Execute the C0 or C1 function.
    Execute(u8),

    /// Execute the CSI command.
    CsiDispatch(CSI),

    /// Execute the ESC command.
    EscDispatch(ESC),

    /// Execute the OSC command.
    OscDispatch(osc::Command),

    /// DCS-related events.
    DcsHook(DCS),
    DcsPut(u8),
    /// The DCS string ended. The payload is `true` only for a complete ST;
    /// CAN, SUB, and a replacement ESC end the string without one.
    DcsUnhook(bool),

    /// APC data.
    ApcStart,
    ApcPut(u8),
    /// The APC string ended. The payload is `true` only when `ESC \` or a raw
    /// 0x9C during the payload completed it; CAN, SUB, and a replacement ESC
    /// end the string with `false`.
    ApcEnd(bool),
}

impl Action {
    /// The tag identifying this action's variant.
    pub const fn tag(&self) -> Tag {
        match self {
            Self::Print(_) => Tag::Print,
            Self::Execute(_) => Tag::Execute,
            Self::CsiDispatch(_) => Tag::CsiDispatch,
            Self::EscDispatch(_) => Tag::EscDispatch,
            Self::OscDispatch(_) => Tag::OscDispatch,
            Self::DcsHook(_) => Tag::DcsHook,
            Self::DcsPut(_) => Tag::DcsPut,
            Self::DcsUnhook(_) => Tag::DcsUnhook,
            Self::ApcStart => Tag::ApcStart,
            Self::ApcPut(_) => Tag::ApcPut,
            Self::ApcEnd(_) => Tag::ApcEnd,
        }
    }
}

/// A CSI dispatch payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CSI {
    pub intermediates: Vec<u8>,
    pub params: Vec<u16>,
    pub params_sep: SepList,
    pub final_: u8,
}

/// A completed CSI sequence borrowing its parameters from the parser.
#[derive(Debug, Clone, Copy)]
pub struct CsiRef<'a> {
    pub intermediates: &'a [u8],
    pub params: &'a [u16],
    pub params_sep: SepList,
    pub final_: u8,
}

impl CSI {
    pub(crate) fn as_ref(&self) -> CsiRef<'_> {
        CsiRef {
            intermediates: &self.intermediates,
            params: &self.params,
            params_sep: self.params_sep,
            final_: self.final_,
        }
    }
}

/// An ESC dispatch payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ESC {
    pub intermediates: Vec<u8>,
    pub final_: u8,
}

/// A DCS hook payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DCS {
    pub intermediates: Vec<u8>,
    pub params: Vec<u16>,
    pub final_: u8,
}

/// The tag of an [`Action`], mirroring Zig's `Action.Tag`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Tag {
    Print,
    Execute,
    CsiDispatch,
    EscDispatch,
    OscDispatch,
    DcsHook,
    DcsPut,
    DcsUnhook,
    ApcStart,
    ApcPut,
    ApcEnd,
}

/// The VT parser.
#[derive(Debug)]
pub struct Parser {
    /// Current state of the state machine.
    pub state: State,

    /// Intermediate tracking.
    intermediates: [u8; MAX_INTERMEDIATE],
    intermediates_idx: u8,

    /// Param tracking, building.
    params: [u16; MAX_PARAMS],
    params_sep: SepList,
    params_idx: u8,
    param_acc: u16,
    param_acc_idx: u8,

    /// Valid in the shared SOS/PM/APC state; only APC dispatches actions.
    apc_string: bool,

    /// Parser for OSC sequences.
    pub osc_parser: osc::Parser,
}

impl Default for Parser {
    fn default() -> Self {
        Self::new()
    }
}

impl Parser {
    /// Create a new parser.
    pub const fn new() -> Self {
        Self {
            state: State::Ground,
            intermediates: [0; MAX_INTERMEDIATE],
            intermediates_idx: 0,
            params: [0; MAX_PARAMS],
            params_sep: SepList::EMPTY,
            params_idx: 0,
            param_acc: 0,
            param_acc_idx: 0,
            apc_string: false,
            osc_parser: osc::Parser::new(),
        }
    }

    /// Create a new parser, mirroring Zig's `Parser.init`.
    pub const fn init() -> Self {
        Self::new()
    }

    /// Clean up any allocated memory.
    ///
    /// In Rust, dropping the parser releases its memory; this method is
    /// retained for parity and delegates to the OSC parser.
    pub fn deinit(&mut self) {
        self.osc_parser.deinit();
    }

    /// Next consumes the next character `c` and returns the actions to
    /// execute. Up to 3 actions may need to be executed -- in order --
    /// representing the state exit, transition, and entry actions.
    pub fn next(&mut self, c: u8) -> [Option<Action>; 3] {
        self.next_with_csi(c, |_| false)
    }

    /// Try dispatching a completed CSI before creating an owned action for it.
    pub(crate) fn next_with_csi(
        &mut self,
        c: u8,
        dispatch_csi: impl FnOnce(CsiRef<'_>) -> bool,
    ) -> [Option<Action>; 3] {
        let effect = parse_table::table()[usize::from(c)][self.state as usize];
        let action = effect.action;

        // CSI dispatch always transitions from a CSI state to Ground, with
        // no entry or exit actions to deliver around it.
        if action == TransitionAction::CsiDispatch {
            debug_assert_eq!(effect.state, State::Ground);
            self.state = State::Ground;
            let action = self.finish_csi(c).and_then(|csi| {
                (!dispatch_csi(csi)).then(|| {
                    Action::CsiDispatch(CSI {
                        intermediates: csi.intermediates.to_vec(),
                        params: csi.params.to_vec(),
                        params_sep: csi.params_sep,
                        final_: csi.final_,
                    })
                })
            });
            return [None, action, None];
        }

        // Only APC has a command to hold for ST. ESC after an ignored PM or
        // SOS leaves an ordinary escape, just as it did before.
        let next_state = match effect.state {
            State::ApcEscape if !self.apc_string => State::Escape,
            state => state,
        };

        // When going from one state to another, the actions take place in
        // this order:
        //
        // 1. exit action from old state
        // 2. transition action
        // 3. entry action to new state
        let exit_action = if self.state == next_state {
            None
        } else {
            match self.state {
                State::OscString if next_state != State::OscEscape => self
                    .osc_parser
                    .end(Some(c))
                    .cloned()
                    .map(Action::OscDispatch),
                State::OscEscape if c == b'\\' => self
                    .osc_parser
                    .end(Some(0x1B))
                    .cloned()
                    .map(Action::OscDispatch),
                State::OscEscape => {
                    self.osc_parser.reset();
                    None
                }
                State::DcsPassthrough if next_state != State::DcsEscape => {
                    Some(Action::DcsUnhook(false))
                }
                State::DcsEscape => Some(Action::DcsUnhook(c == b'\\')),
                State::SosPmApcString if next_state != State::ApcEscape => {
                    self.apc_string.then_some(Action::ApcEnd(c == 0x9C))
                }
                State::ApcEscape => Some(Action::ApcEnd(c == b'\\')),
                _ => None,
            }
        };

        let transition_action = self.do_action(action, c);

        let entry_action = if self.state == next_state {
            None
        } else {
            match next_state {
                State::Escape
                | State::DcsEscape
                | State::OscEscape
                | State::ApcEscape
                | State::DcsEntry
                | State::CsiEntry => {
                    self.clear();
                    None
                }
                State::OscString => {
                    self.osc_parser.reset();
                    None
                }
                State::DcsPassthrough => {
                    // Ignore too many parameters.
                    if usize::from(self.params_idx) >= MAX_PARAMS {
                        None
                    } else {
                        // Finalize parameters.
                        if self.param_acc_idx > 0 {
                            self.params[usize::from(self.params_idx)] = self.param_acc;
                            self.params_idx += 1;
                        }
                        Some(Action::DcsHook(DCS {
                            intermediates: self.intermediates
                                [..usize::from(self.intermediates_idx)]
                                .to_vec(),
                            params: self.params[..usize::from(self.params_idx)].to_vec(),
                            final_: c,
                        }))
                    }
                }
                State::SosPmApcString => {
                    // The shared state is entered by ESC X, ^, _ or the C1
                    // forms 0x98, 0x9E, 0x9F. Only APC has a handler.
                    self.apc_string = c == b'_' || c == 0x9F;
                    self.apc_string.then_some(Action::ApcStart)
                }
                _ => None,
            }
        };

        self.state = next_state;

        [exit_action, transition_action, entry_action]
    }

    /// Parse one plain CSI sequence directly from `input`.
    ///
    /// This recognizes the common form of parameter bytes (digits and
    /// semicolons) followed by a final byte, with no collected intermediate
    /// or existing state. It avoids the per-byte transition table and action
    /// loop while leaving every other sequence to [`Self::next_with_csi`].
    ///
    /// Returns `None` without changing parser state when the general state
    /// machine is needed. On success returns the bytes consumed and, when
    /// `dispatch_csi` declines the borrowed sequence, the owned CSI action.
    pub(crate) fn next_plain_csi(
        &mut self,
        input: &[u8],
        dispatch_csi: impl FnOnce(CsiRef<'_>) -> bool,
    ) -> Option<(usize, Option<Action>)> {
        if self.state != State::CsiEntry
            || self.intermediates_idx != 0
            || self.params_idx != 0
            || self.param_acc_idx != 0
            || self.params_sep.count() != 0
        {
            return None;
        }

        let mut params = [0u16; MAX_PARAMS];
        let mut len = 0usize;
        let mut acc = 0u16;
        let mut digits = 0u16;
        let mut index = 0usize;
        loop {
            let c = *input.get(index)?;
            match c {
                b'0'..=b'9' => {
                    acc = acc.saturating_mul(10).saturating_add(u16::from(c - b'0'));
                    digits += 1;
                    if digits > u16::from(u8::MAX) {
                        return None;
                    }
                    index += 1;
                }
                b';' => {
                    if len >= MAX_PARAMS {
                        return None;
                    }
                    params[len] = acc;
                    len += 1;
                    acc = 0;
                    digits = 0;
                    index += 1;
                }
                0x40..=0x7E => {
                    if digits > 0 {
                        if len >= MAX_PARAMS {
                            return None;
                        }
                        params[len] = acc;
                        len += 1;
                    }

                    self.params[..len].copy_from_slice(&params[..len]);
                    self.params_idx = len as u8;
                    self.param_acc = 0;
                    self.param_acc_idx = 0;
                    self.params_sep = SepList::EMPTY;
                    self.intermediates_idx = 0;
                    self.state = State::Ground;

                    let params_sep = SepList::EMPTY;
                    let csi = CsiRef {
                        intermediates: &[],
                        params: &self.params[..len],
                        params_sep,
                        final_: c,
                    };
                    let action = (!dispatch_csi(csi)).then(|| {
                        Action::CsiDispatch(CSI {
                            intermediates: Vec::new(),
                            params: self.params[..len].to_vec(),
                            params_sep,
                            final_: c,
                        })
                    });
                    return Some((index + 1, action));
                }
                _ => return None,
            }
        }
    }

    fn finish_csi(&mut self, final_: u8) -> Option<CsiRef<'_>> {
        if usize::from(self.params_idx) >= MAX_PARAMS {
            return None;
        }
        if self.param_acc_idx > 0 {
            self.params[usize::from(self.params_idx)] = self.param_acc;
            self.params_idx += 1;
        }
        // Only SGR accepts colon or mixed separators.
        if final_ != b'm' && self.params_sep.count() > 0 {
            return None;
        }
        Some(CsiRef {
            intermediates: &self.intermediates[..usize::from(self.intermediates_idx)],
            params: &self.params[..usize::from(self.params_idx)],
            params_sep: self.params_sep,
            final_,
        })
    }

    /// Collect an intermediate byte.
    pub fn collect(&mut self, c: u8) {
        if usize::from(self.intermediates_idx) >= MAX_INTERMEDIATE {
            return;
        }

        self.intermediates[usize::from(self.intermediates_idx)] = c;
        self.intermediates_idx += 1;
    }

    fn do_action(&mut self, action: TransitionAction, c: u8) -> Option<Action> {
        match action {
            TransitionAction::None | TransitionAction::Ignore => None,
            TransitionAction::Print => Some(Action::Print(u32::from(c))),
            TransitionAction::Execute => Some(Action::Execute(c)),
            TransitionAction::Collect => {
                self.collect(c);
                None
            }
            TransitionAction::Param => {
                // Semicolon separates parameters. If we encounter a semicolon
                // we need to store and move on to the next parameter.
                if c == b';' || c == b':' {
                    // Ignore too many parameters.
                    if usize::from(self.params_idx) >= MAX_PARAMS {
                        return None;
                    }

                    // Set param final value.
                    let idx = usize::from(self.params_idx);
                    self.params[idx] = self.param_acc;
                    if c == b':' {
                        self.params_sep.set(idx);
                    }
                    self.params_idx += 1;

                    // Reset current param value to 0.
                    self.param_acc = 0;
                    self.param_acc_idx = 0;
                    return None;
                }

                // A numeric value. Add it to our accumulator.
                self.param_acc = self
                    .param_acc
                    .saturating_mul(10)
                    .saturating_add(u16::from(c - b'0'));

                // Increment our accumulator index. If we overflow then we're
                // out of bounds and we exit immediately.
                let (next, overflow) = self.param_acc_idx.overflowing_add(1);
                self.param_acc_idx = next;
                if overflow {
                    return None;
                }

                // The client is expected to perform no action.
                None
            }
            TransitionAction::OscPut => {
                self.osc_parser.next(c);
                None
            }
            TransitionAction::CsiDispatch => unreachable!("CSI dispatch handled by next_with_csi"),
            TransitionAction::EscDispatch => Some(Action::EscDispatch(ESC {
                intermediates: self.intermediates[..usize::from(self.intermediates_idx)].to_vec(),
                final_: c,
            })),
            TransitionAction::Put => Some(Action::DcsPut(c)),
            TransitionAction::ApcPut => self.apc_string.then_some(Action::ApcPut(c)),
        }
    }

    /// Whether the payload in the shared SOS/PM/APC state belongs to APC.
    pub(crate) fn in_apc_string(&self) -> bool {
        debug_assert_eq!(self.state, State::SosPmApcString);
        self.apc_string
    }

    /// Clear the current sequence state.
    pub const fn clear(&mut self) {
        self.intermediates_idx = 0;
        self.params_idx = 0;
        self.params_sep = SepList::EMPTY;
        self.param_acc = 0;
        self.param_acc_idx = 0;
    }
}

/// Create a new parser. This mirrors Zig's free-standing `Parser.init`.
pub const fn init() -> Parser {
    Parser::new()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::color::Dynamic;
    use crate::terminal::osc::color::{Operation, Request, Target};

    #[test]
    fn sep_list() {
        let mut list = SepList::EMPTY;
        assert!(!list.is_set(0));
        assert!(!list.is_set(1));

        list.set(0);
        list.set(1);
        assert!(list.is_set(0));
        assert!(list.is_set(1));
        assert!(!list.is_set(2));
        assert!(!list.is_set(MAX_PARAMS));

        list.unset(0);
        assert!(!list.is_set(0));
        assert!(list.is_set(1));

        list.clear();
        assert!(!list.is_set(1));
    }

    fn assert_no_actions(a: &[Option<Action>; 3]) {
        assert!(a[0].is_none());
        assert!(a[1].is_none());
        assert!(a[2].is_none());
    }

    #[test]
    fn basic_states() {
        let mut p = Parser::new();
        let _ = p.next(0x9E);
        assert_eq!(p.state, State::SosPmApcString);
        let _ = p.next(0x9C);
        assert_eq!(p.state, State::Ground);

        {
            let a = p.next(b'a');
            assert_eq!(p.state, State::Ground);
            assert!(a[0].is_none());
            assert!(matches!(a[1], Some(Action::Print(_))));
            assert!(a[2].is_none());
        }

        {
            let a = p.next(0x19);
            assert_eq!(p.state, State::Ground);
            assert!(a[0].is_none());
            assert!(matches!(a[1], Some(Action::Execute(_))));
            assert!(a[2].is_none());
        }
    }

    #[test]
    fn only_apc_dispatches_apc_actions() {
        let apc_expected = [
            Action::ApcStart,
            Action::ApcPut(b'a'),
            Action::ApcPut(b'b'),
            Action::ApcEnd(true),
        ];
        let cases: &[(&[u8], bool)] = &[
            (b"\x1b_ab\x1b\\", true),
            (b"\x1bXab\x1b\\", false),
            (b"\x1b^ab\x1b\\", false),
            (b"\x1b[1\x9fab\x1b\\", true),
            (b"\x1b[1\x9fab\x9c", true),
            (b"\x1b[1\x98ab\x9c", false),
            (b"\x1b[1\x9eab\x9c", false),
        ];

        for &(input, is_apc) in cases {
            let mut p = Parser::new();
            let mut actions = Vec::new();
            for &c in input {
                actions.extend(p.next(c).into_iter().flatten());
            }
            let apc_actions: Vec<_> = actions
                .into_iter()
                .filter(|action| {
                    matches!(
                        action,
                        Action::ApcStart | Action::ApcPut(_) | Action::ApcEnd(_)
                    )
                })
                .collect();
            let expected: &[Action] = if is_apc { &apc_expected } else { &[] };
            assert_eq!(expected, apc_actions.as_slice(), "input {input:?}");
        }
    }

    #[test]
    fn esc_after_pm_or_sos_is_an_ordinary_escape() {
        for &introducer in b"X^" {
            let mut p = Parser::new();
            for byte in [0x1B, introducer, b'x', 0x1B] {
                assert_no_actions(&p.next(byte));
            }
            assert_eq!(State::Escape, p.state);
        }
    }

    #[test]
    fn esc_esc_paren_b() {
        let mut p = Parser::new();
        let _ = p.next(0x1B);
        let _ = p.next(b'(');

        let a = p.next(b'B');
        assert_eq!(p.state, State::Ground);
        assert!(a[0].is_none());
        assert!(a[2].is_none());

        match &a[1] {
            Some(Action::EscDispatch(d)) => {
                assert_eq!(d.final_, b'B');
                assert_eq!(d.intermediates, b"(");
            }
            other => panic!("unexpected action: {other:?}"),
        }
    }

    #[test]
    fn csi_esc_bracket_h() {
        let mut p = Parser::new();
        let _ = p.next(0x1B);
        let _ = p.next(0x5B);

        let a = p.next(0x48);
        assert_eq!(p.state, State::Ground);
        assert!(a[0].is_none());
        assert!(a[2].is_none());

        match &a[1] {
            Some(Action::CsiDispatch(d)) => {
                assert_eq!(d.final_, 0x48);
                assert!(d.params.is_empty());
            }
            other => panic!("unexpected action: {other:?}"),
        }
    }

    #[test]
    fn csi_esc_bracket_1_semicolon_4_h() {
        let mut p = Parser::new();
        let _ = p.next(0x1B);
        let _ = p.next(0x5B);
        let _ = p.next(0x31);
        let _ = p.next(0x3B);
        let _ = p.next(0x34);

        let a = p.next(0x48);
        assert_eq!(p.state, State::Ground);
        assert!(a[0].is_none());
        assert!(a[2].is_none());

        match &a[1] {
            Some(Action::CsiDispatch(d)) => {
                assert_eq!(d.final_, b'H');
                assert_eq!(d.params, [1, 4]);
            }
            other => panic!("unexpected action: {other:?}"),
        }
    }

    #[test]
    fn csi_sgr_38_colon_2_m() {
        let mut p = Parser::new();
        let _ = p.next(0x1B);
        let _ = p.next(b'[');
        let _ = p.next(b'3');
        let _ = p.next(b'8');
        let _ = p.next(b':');
        let _ = p.next(b'2');

        let a = p.next(b'm');
        assert_eq!(p.state, State::Ground);
        assert!(a[0].is_none());
        assert!(a[2].is_none());

        match &a[1] {
            Some(Action::CsiDispatch(d)) => {
                assert_eq!(d.final_, b'm');
                assert_eq!(d.params, [38, 2]);
                assert!(d.params_sep.is_set(0));
                assert!(!d.params_sep.is_set(1));
            }
            other => panic!("unexpected action: {other:?}"),
        }
    }

    #[test]
    fn csi_sgr_colon_followed_by_semicolon() {
        let mut p = Parser::new();
        let _ = p.next(0x1B);
        for &c in b"[48:2" {
            assert_no_actions(&p.next(c));
        }

        {
            let a = p.next(b'm');
            assert_eq!(p.state, State::Ground);
            assert!(a[0].is_none());
            assert!(a[2].is_none());
            assert!(matches!(a[1], Some(Action::CsiDispatch(_))));
        }

        let _ = p.next(0x1B);
        let _ = p.next(b'[');
        {
            let a = p.next(b'H');
            assert_eq!(p.state, State::Ground);
            assert!(a[0].is_none());
            assert!(a[2].is_none());
            assert!(matches!(a[1], Some(Action::CsiDispatch(_))));
        }
    }

    #[test]
    fn csi_sgr_mixed_colon_and_semicolon() {
        let mut p = Parser::new();
        let _ = p.next(0x1B);
        for &c in b"[38:5:1;48:5:0" {
            assert_no_actions(&p.next(c));
        }

        let a = p.next(b'm');
        assert_eq!(p.state, State::Ground);
        assert!(a[0].is_none());
        assert!(a[2].is_none());
        assert!(matches!(a[1], Some(Action::CsiDispatch(_))));
    }

    #[test]
    fn csi_sgr_48_colon_2_m() {
        let mut p = Parser::new();
        let _ = p.next(0x1B);
        for &c in b"[48:2:240:143:104" {
            assert_no_actions(&p.next(c));
        }

        let a = p.next(b'm');
        assert_eq!(p.state, State::Ground);
        assert!(a[0].is_none());
        assert!(a[2].is_none());

        match &a[1] {
            Some(Action::CsiDispatch(d)) => {
                assert_eq!(d.final_, b'm');
                assert_eq!(d.params, [48, 2, 240, 143, 104]);
                for i in 0..4 {
                    assert!(d.params_sep.is_set(i), "separator {i}");
                }
                assert!(!d.params_sep.is_set(4));
            }
            other => panic!("unexpected action: {other:?}"),
        }
    }

    #[test]
    fn csi_sgr_4_colon_3_m() {
        let mut p = Parser::new();
        let _ = p.next(0x1B);
        let _ = p.next(b'[');
        let _ = p.next(b'4');
        let _ = p.next(b':');
        let _ = p.next(b'3');

        let a = p.next(b'm');
        assert_eq!(p.state, State::Ground);
        assert!(a[0].is_none());
        assert!(a[2].is_none());

        match &a[1] {
            Some(Action::CsiDispatch(d)) => {
                assert_eq!(d.final_, b'm');
                assert_eq!(d.params, [4, 3]);
                assert!(d.params_sep.is_set(0));
                assert!(!d.params_sep.is_set(1));
            }
            other => panic!("unexpected action: {other:?}"),
        }
    }

    #[test]
    fn csi_sgr_with_many_blank_and_colon() {
        let mut p = Parser::new();
        let _ = p.next(0x1B);
        for &c in b"[58:2::240:143:104" {
            assert_no_actions(&p.next(c));
        }

        let a = p.next(b'm');
        assert_eq!(p.state, State::Ground);
        assert!(a[0].is_none());
        assert!(a[2].is_none());

        match &a[1] {
            Some(Action::CsiDispatch(d)) => {
                assert_eq!(d.final_, b'm');
                assert_eq!(d.params, [58, 2, 0, 240, 143, 104]);
                for i in 0..5 {
                    assert!(d.params_sep.is_set(i), "separator {i}");
                }
                assert!(!d.params_sep.is_set(5));
            }
            other => panic!("unexpected action: {other:?}"),
        }
    }

    // This is from a Kakoune actual SGR sequence.
    #[test]
    fn csi_sgr_mixed_colon_and_semicolon_with_blank() {
        let mut p = Parser::new();
        let _ = p.next(0x1B);
        for &c in b"[;4:3;38;2;175;175;215;58:2::190:80:70" {
            assert_no_actions(&p.next(c));
        }

        let a = p.next(b'm');
        assert_eq!(p.state, State::Ground);
        assert!(a[0].is_none());
        assert!(a[2].is_none());

        match &a[1] {
            Some(Action::CsiDispatch(d)) => {
                assert_eq!(d.final_, b'm');
                assert_eq!(
                    d.params,
                    [0, 4, 3, 38, 2, 175, 175, 215, 58, 2, 0, 190, 80, 70]
                );
                let cset = [1, 8, 9, 10, 11, 12];
                for i in 0..d.params.len() {
                    assert_eq!(d.params_sep.is_set(i), cset.contains(&i), "sep {i}");
                }
            }
            other => panic!("unexpected action: {other:?}"),
        }
    }

    // This is from a Kakoune actual SGR sequence also.
    #[test]
    fn csi_sgr_mixed_colon_and_semicolon_setting_underline_bg_fg() {
        let mut p = Parser::new();
        let _ = p.next(0x1B);
        for &c in b"[4:3;38;2;51;51;51;48;2;170;170;170;58;2;255;97;136" {
            assert_no_actions(&p.next(c));
        }

        let a = p.next(b'm');
        assert_eq!(p.state, State::Ground);
        assert!(a[0].is_none());
        assert!(a[2].is_none());

        match &a[1] {
            Some(Action::CsiDispatch(d)) => {
                assert_eq!(d.final_, b'm');
                assert_eq!(
                    d.params,
                    [
                        4, 3, 38, 2, 51, 51, 51, 48, 2, 170, 170, 170, 58, 2, 255, 97, 136
                    ]
                );
                assert!(d.params_sep.is_set(0));
                for i in 1..d.params.len() {
                    assert!(!d.params_sep.is_set(i), "sep {i}");
                }
            }
            other => panic!("unexpected action: {other:?}"),
        }
    }

    #[test]
    fn csi_colon_for_non_m_final() {
        let mut p = Parser::new();
        let _ = p.next(0x1B);
        for &c in b"[38:2h" {
            assert_no_actions(&p.next(c));
        }

        assert_eq!(p.state, State::Ground);
    }

    #[test]
    fn csi_request_mode_decrqm() {
        let mut p = Parser::new();
        let _ = p.next(0x1B);
        for &c in b"[?2026$" {
            assert_no_actions(&p.next(c));
        }

        let a = p.next(b'p');
        assert_eq!(p.state, State::Ground);
        assert!(a[0].is_none());
        assert!(a[2].is_none());

        match &a[1] {
            Some(Action::CsiDispatch(d)) => {
                assert_eq!(d.final_, b'p');
                assert_eq!(d.intermediates, b"?$");
                assert_eq!(d.params, [2026]);
            }
            other => panic!("unexpected action: {other:?}"),
        }
    }

    #[test]
    fn csi_change_cursor() {
        let mut p = Parser::new();
        let _ = p.next(0x1B);
        for &c in b"[3 " {
            assert_no_actions(&p.next(c));
        }

        let a = p.next(b'q');
        assert_eq!(p.state, State::Ground);
        assert!(a[0].is_none());
        assert!(a[2].is_none());

        match &a[1] {
            Some(Action::CsiDispatch(d)) => {
                assert_eq!(d.final_, b'q');
                assert_eq!(d.intermediates, b" ");
                assert_eq!(d.params, [3]);
            }
            other => panic!("unexpected action: {other:?}"),
        }
    }

    #[test]
    fn osc_change_window_title() {
        let mut p = Parser::new();
        let _ = p.next(0x1B);
        let _ = p.next(b']');
        let _ = p.next(b'0');
        let _ = p.next(b';');
        let _ = p.next(b'a');
        let _ = p.next(b'b');
        let _ = p.next(b'c');

        let a = p.next(0x07);
        assert_eq!(p.state, State::Ground);
        assert!(a[1].is_none());
        assert!(a[2].is_none());

        match &a[0] {
            Some(Action::OscDispatch(osc::Command::ChangeWindowTitle { title })) => {
                assert_eq!(title, b"abc");
            }
            other => panic!("unexpected action: {other:?}"),
        }
    }

    #[test]
    fn osc_change_window_title_end_in_esc() {
        let mut p = Parser::new();
        let _ = p.next(0x1B);
        let _ = p.next(b']');
        let _ = p.next(b'0');
        let _ = p.next(b';');
        let _ = p.next(b'a');
        let _ = p.next(b'b');
        let _ = p.next(b'c');

        // ESC is only the first byte of ST. The command stays pending.
        let a = p.next(0x1B);
        assert_eq!(State::OscEscape, p.state);
        assert!(a.iter().all(Option::is_none));

        let a = p.next(b'\\');
        assert_eq!(p.state, State::Ground);
        assert!(a[1].is_none());
        assert!(a[2].is_none());

        match &a[0] {
            Some(Action::OscDispatch(osc::Command::ChangeWindowTitle { title })) => {
                assert_eq!(title, b"abc");
            }
            other => panic!("unexpected action: {other:?}"),
        }
    }

    #[test]
    fn osc_replacement_escape_cancels_pending_command() {
        let mut p = Parser::new();
        for &c in b"\x1b]0;abc" {
            assert_no_actions(&p.next(c));
        }
        assert_no_actions(&p.next(0x1B));
        assert_eq!(State::OscEscape, p.state);

        // `[` replaces the pending ST with a CSI and never dispatches the
        // title. The CSI itself still works.
        let a = p.next(b'[');
        assert_eq!(State::CsiEntry, p.state);
        assert!(a.iter().all(Option::is_none));
        assert_no_actions(&p.next(b'1'));
        let a = p.next(b'm');
        assert!(matches!(a[1], Some(Action::CsiDispatch(_))));

        // A second ESC also replaces the pending ST.
        for &c in b"\x1b]0;def" {
            assert_no_actions(&p.next(c));
        }
        assert_no_actions(&p.next(0x1B));
        let a = p.next(0x1B);
        assert_eq!(State::Escape, p.state);
        assert!(a.iter().all(Option::is_none));
        assert_no_actions(&p.next(b'['));
    }

    #[test]
    fn osc_can_sub_and_bel_end_distinctly() {
        for (terminator, dispatched) in [(0x07, true), (0x18, false), (0x1A, false)] {
            let mut p = Parser::new();
            for &c in b"\x1b]0;abc" {
                assert_no_actions(&p.next(c));
            }
            let a = p.next(terminator);
            assert_eq!(State::Ground, p.state);
            if dispatched {
                assert!(matches!(
                    a[0],
                    Some(Action::OscDispatch(osc::Command::ChangeWindowTitle { .. }))
                ));
            } else {
                assert!(
                    !a.iter()
                        .flatten()
                        .any(|action| matches!(action, Action::OscDispatch(_)))
                );
                assert!(matches!(a[1], Some(Action::Execute(c)) if c == terminator));
            }
        }
    }

    #[test]
    fn osc_pending_st_requires_ascii_backslash() {
        // A raw C1 ST is OSC payload data here, matching the existing parser
        // policy. After ESC it is a replacement control, not the second byte
        // of `ESC \`, so it cancels the pending command like Windows Terminal
        // and the DCS path.
        let mut p = Parser::new();
        for &c in b"\x1b]0;abc" {
            assert_no_actions(&p.next(c));
        }
        assert_no_actions(&p.next(0x1B));
        let a = p.next(0x9C);
        assert_eq!(State::Ground, p.state);
        assert!(
            !a.iter()
                .flatten()
                .any(|action| matches!(action, Action::OscDispatch(_)))
        );

        // Inside the payload, 0x9C remains data and the title completes at BEL.
        let mut p = Parser::new();
        for &c in b"\x1b]0;a\x9cb" {
            assert_no_actions(&p.next(c));
        }
        let a = p.next(0x07);
        assert!(matches!(
            &a[0],
            Some(Action::OscDispatch(osc::Command::ChangeWindowTitle { title })) if title == b"a\x9cb"
        ));
    }

    // https://github.com/darrenstarr/VtNetCore/pull/14
    // Saw this on HN, decided to add a test case because why not.
    #[test]
    fn osc_112_incomplete_sequence() {
        let mut p = Parser::new();
        p.osc_parser.has_allocator = true;

        let _ = p.next(0x1B);
        let _ = p.next(b']');
        let _ = p.next(b'1');
        let _ = p.next(b'1');
        let _ = p.next(b'2');

        let a = p.next(0x07);
        assert_eq!(p.state, State::Ground);
        assert!(a[1].is_none());
        assert!(a[2].is_none());

        match &a[0] {
            Some(Action::OscDispatch(osc::Command::ColorOperation {
                op,
                requests,
                terminator,
            })) => {
                assert_eq!(*terminator, osc::Terminator::Bel);
                assert_eq!(*op, Operation::Osc112);
                assert_eq!(requests.len(), 1);
                assert_eq!(
                    requests[0],
                    Request::Reset(Target::Dynamic(Dynamic::Cursor))
                );
            }
            other => panic!("unexpected action: {other:?}"),
        }
    }

    #[test]
    fn osc_104_empty() {
        let mut p = Parser::new();
        p.osc_parser.has_allocator = true;

        let _ = p.next(0x1B);
        let _ = p.next(b']');
        let _ = p.next(b'1');
        let _ = p.next(b'0');
        let _ = p.next(b'4');

        let a = p.next(0x07);
        assert_eq!(p.state, State::Ground);
        assert!(a[1].is_none());
        assert!(a[2].is_none());

        match &a[0] {
            Some(Action::OscDispatch(osc::Command::ColorOperation {
                op,
                requests,
                terminator,
            })) => {
                assert_eq!(*terminator, osc::Terminator::Bel);
                assert_eq!(*op, Operation::Osc104);
                assert_eq!(requests.len(), 1);
                assert_eq!(requests[0], Request::ResetPalette);
            }
            other => panic!("unexpected action: {other:?}"),
        }
    }

    #[test]
    fn osc_105_empty() {
        let mut p = Parser::new();
        // Upstream's Zig test omits setting the OSC allocator here even though
        // color operations require one; the Rust port enables it so the test
        // exercises the parser behavior it describes.
        p.osc_parser.has_allocator = true;

        for &c in b"\x1b]105" {
            let _ = p.next(c);
        }

        let a = p.next(0x07);
        match &a[0] {
            Some(Action::OscDispatch(osc::Command::ColorOperation { op, .. })) => {
                assert_eq!(*op, Operation::Osc105);
            }
            other => panic!("unexpected action: {other:?}"),
        }
    }

    #[test]
    fn csi_too_many_params() {
        let mut p = Parser::new();
        let _ = p.next(0x1B);
        let _ = p.next(b'[');
        for _ in 0..100 {
            let _ = p.next(b'1');
            let _ = p.next(b';');
        }
        let _ = p.next(b'1');

        let a = p.next(b'C');
        assert_eq!(p.state, State::Ground);
        assert_no_actions(&a);
    }

    #[test]
    fn csi_sgr_with_up_to_our_max_parameters() {
        for max in 1..=MAX_PARAMS {
            let mut p = Parser::new();
            let _ = p.next(0x1B);
            let _ = p.next(b'[');

            for _ in 0..max - 1 {
                let _ = p.next(b'1');
                let _ = p.next(b';');
            }
            let _ = p.next(b'2');

            let a = p.next(b'H');
            assert_eq!(p.state, State::Ground);
            assert!(a[0].is_none());
            assert!(a[2].is_none());

            match &a[1] {
                Some(Action::CsiDispatch(csi)) => {
                    assert_eq!(csi.params.len(), max);
                    assert_eq!(csi.params[max - 1], 2);
                }
                other => panic!("unexpected action: {other:?}"),
            }
        }
    }

    #[test]
    fn csi_sgr_beyond_our_max_drops_it() {
        // Has to be +2 for the loops below.
        let max = MAX_PARAMS + 2;

        let mut p = Parser::new();
        let _ = p.next(0x1B);
        let _ = p.next(b'[');

        for _ in 0..max - 1 {
            let _ = p.next(b'1');
            let _ = p.next(b';');
        }
        let _ = p.next(b'2');

        let a = p.next(b'H');
        assert_eq!(p.state, State::Ground);
        assert_no_actions(&a);
    }

    #[test]
    fn dcs_xtgettcap() {
        let mut p = Parser::new();
        let _ = p.next(0x1B);
        for &c in b"P+" {
            assert_no_actions(&p.next(c));
        }

        let a = p.next(b'q');
        assert_eq!(p.state, State::DcsPassthrough);
        assert!(a[0].is_none());
        assert!(a[1].is_none());

        match &a[2] {
            Some(Action::DcsHook(hook)) => {
                assert_eq!(hook.intermediates, b"+");
                assert!(hook.params.is_empty());
                assert_eq!(hook.final_, b'q');
            }
            other => panic!("unexpected action: {other:?}"),
        }
    }

    #[test]
    fn dcs_params() {
        let mut p = Parser::new();
        let _ = p.next(0x1B);
        for &c in b"P1000" {
            assert_no_actions(&p.next(c));
        }

        let a = p.next(b'p');
        assert_eq!(p.state, State::DcsPassthrough);
        assert!(a[0].is_none());
        assert!(a[1].is_none());

        match &a[2] {
            Some(Action::DcsHook(hook)) => {
                assert_eq!(hook.params, [1000]);
                assert_eq!(hook.final_, b'p');
            }
            other => panic!("unexpected action: {other:?}"),
        }
    }

    fn start_decrqss(p: &mut Parser) {
        for &c in b"\x1bP$" {
            assert_no_actions(&p.next(c));
        }
        let a = p.next(b'q');
        assert!(matches!(a[2], Some(Action::DcsHook(_))));
    }

    #[test]
    fn dcs_st_requires_both_esc_and_backslash() {
        let mut p = Parser::new();
        start_decrqss(&mut p);

        // ESC alone leaves the DCS command pending.
        assert_no_actions(&p.next(0x1B));
        assert_eq!(State::DcsEscape, p.state);

        let a = p.next(b'\\');
        assert_eq!(State::Ground, p.state);
        assert!(matches!(a, [Some(Action::DcsUnhook(true)), None, None]));
    }

    #[test]
    fn dcs_replacement_sequence_aborts_pending_st() {
        let mut p = Parser::new();
        start_decrqss(&mut p);
        assert_no_actions(&p.next(0x1B));

        let a = p.next(b'[');
        assert_eq!(State::CsiEntry, p.state);
        assert!(matches!(a[0], Some(Action::DcsUnhook(false))));
        assert!(a[1].is_none());
        assert!(a[2].is_none());
    }

    #[test]
    fn dcs_can_and_sub_abort_without_st() {
        for terminator in [0x18, 0x1A] {
            let mut p = Parser::new();
            start_decrqss(&mut p);

            let a = p.next(terminator);
            assert_eq!(State::Ground, p.state);
            assert!(matches!(a[0], Some(Action::DcsUnhook(false))));
            assert!(matches!(a[1], Some(Action::Execute(c)) if c == terminator));
            assert!(a[2].is_none());
        }
    }

    #[test]
    fn dcs_too_many_params() {
        // Regression test for a crash found by fuzzing (afl). When a DCS
        // sequence has more than MAX_PARAMS parameters and param_acc_idx > 0,
        // entering dcs_passthrough wrote to params[params_idx] without a
        // bounds check, causing an out-of-bounds access.
        let mut p = Parser::new();
        let _ = p.next(0x1B);
        let _ = p.next(b'P');

        // Feed a digit then MAX_PARAMS semicolons to fill all param slots.
        let _ = p.next(b'6');
        for _ in 0..MAX_PARAMS {
            let _ = p.next(b';');
        }
        // Feed another digit so param_acc_idx > 0 while params_idx == MAX_PARAMS.
        let _ = p.next(b'7');

        // A final byte triggers entry to dcs_passthrough. The DCS should be
        // dropped entirely, consistent with how CSI handles overflow.
        let a = p.next(b'p');
        assert_no_actions(&a);
    }
}
