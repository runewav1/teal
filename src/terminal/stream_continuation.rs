//! Continuation snapshots for an unfinished [`crate::terminal::stream::Stream`].
//!
//! A feed can end in the middle of a VT sequence or a UTF-8 codepoint. A
//! continuation is the minimal byte suffix that, when fed to a fresh stream at
//! ground, reconstructs exactly that unfinished parser state without repeating
//! handler-visible work.
//!
//! This is a port of `src/terminal/stream_continuation.zig`.
//!
//! # Divergence from Ghostty
//!
//! Ghostty writes continuations to a `std.Io.Writer`. Rust writes to a
//! [`Vec<u8>`], so [`Tracker::write`] is infallible. A `String` cannot hold
//! arbitrary partial UTF-8 continuation bytes, so it is not used here. The
//! Zig tests that use a fixed writer or a failing allocator are therefore
//! expressed against the byte output or omitted where there is no Rust
//! equivalent.
//!
//! Ghostty's `UTF8Decoder` exposes its DFA state. The Rust decoder keeps its
//! state private, so [`BoundaryScanner`] and the stream track whether the last
//! decoder call was incomplete. That boolean is exactly `state != 0`.
//!
//! The backward escape search uses the shared SIMD byte scanners.

use crate::terminal::parser::{Parser, State};
use crate::terminal::utf8_decoder::Utf8Decoder;

/// Errors possible while validating a snapshot continuation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValidateError {
    /// Nonempty input left both the VT parser and UTF-8 decoder at ground.
    ///
    /// A continuation exists only to reconstruct state that was unfinished at
    /// the snapshot cut. Input that returns to ground is a complete PTY
    /// fragment, not a continuation. Replaying it would repeat work already
    /// represented by the Terminal snapshot. For example, `ESC [ 3 1 m`
    /// completes an SGR command and must not be stored as a continuation.
    NoPendingState,

    /// The input contains bytes that aren't needed to rebuild the
    /// unfinished state.
    ///
    /// A continuation must start exactly where the unfinished state starts.
    /// For a VT sequence, that is the byte that began the sequence. For a
    /// UTF-8 codepoint, that is its first (lead) byte. Anything earlier is
    /// extra input that a restored Stream would drop when it exports its
    /// continuation again, so the round trip would not give back the same
    /// bytes. Extra input could also replay unrelated earlier work.
    ///
    /// For example, `ESC [ 1 ESC [ 2` is rejected because the second
    /// `ESC` starts a new sequence. The valid continuation is `ESC [ 2`.
    ///
    /// The same applies to 8-bit C1 introducers such as 0x9B, the
    /// single-byte form of `ESC [`. Input such as `ESC _ data 0x9B` is
    /// rejected, and its valid continuation is `ESC [`. See [`Tracker::write`]
    /// for why C1 introducers are always written in their `ESC` form.
    NonCanonicalContinuation,

    /// Replaying the input would perform handler-visible work.
    ///
    /// The Terminal snapshot already contains every mutation committed before
    /// its capture cut. A continuation may rebuild unfinished parser or
    /// builder state, but it must not mutate the Terminal or repeat an external
    /// effect while doing so. For example, BEL inside an unfinished CSI would
    /// ring again even though the CSI itself remains pending.
    ReplayWouldCommit,
}

/// Check that `bytes` is a valid continuation, the exact form that
/// [`Tracker::write`] produces. Empty input is valid and means the stream is
/// at ground with nothing to replay.
///
/// Valid continuation bytes:
///
///   - leave a VT sequence or UTF-8 codepoint unfinished
///   - start exactly where that unfinished state starts
///   - write any 8-bit C1 introducer in its 7-bit `ESC` form
///   - do nothing visible when replayed, such as printing text or
///     ringing the bell
///
/// For example:
///
/// ```text
/// ESC [ 3 1          valid, an unfinished CSI
/// ESC [ 3 1 m        NoPendingState, the CSI is complete
/// A ESC [ 3 1        NonCanonicalContinuation, `A` is extra
/// ESC _ G 0x9B 1     NonCanonicalContinuation, use `ESC [ 1`
/// ESC [ 3 BEL 1      ReplayWouldCommit, BEL rings on replay
/// ```
pub fn validate(bytes: &[u8]) -> Result<(), ValidateError> {
    // Empty explicitly requests ground state and needs no replay.
    if bytes.is_empty() {
        return Ok(());
    }

    // We need the final parser and decoder states to classify the input, so a
    // committed byte cannot return early. Remember it while scanning the rest.
    let mut scanner = BoundaryScanner::new();
    let mut committed_work = false;
    let mut c1_restart = false;
    for &byte in bytes {
        if scanner.next(byte) != Effect::Uncommitted {
            committed_work = true;
        }
        if scanner.c1_restart.is_some() {
            c1_restart = true;
        }
    }

    // Nonempty continuation bytes must leave state that future input needs.
    if scanner.ground() {
        return Err(ValidateError::NoPendingState);
    }

    // The tracker exports the minimal suffix beginning at the effective replay
    // start. A different prefix would not survive byte-identical re-export.
    //
    // The tracker writes C1 introducers in their ESC form, so a raw one that
    // started a new sequence means the bytes did not come from the tracker.
    // It also can't be byte zero, because a Stream at ground reads C1 bytes
    // as UTF-8 text, so there is always extra input before it.
    if c1_restart {
        return Err(ValidateError::NonCanonicalContinuation);
    }
    let replay_start = match scanner.parser.state {
        State::DcsEscape | State::OscEscape | State::ApcEscape => find_string_replay_start(bytes),
        State::Ground => find_utf8_replay_start(bytes),
        _ => find_vt_replay_start(bytes),
    };
    if replay_start != Some(0) {
        return Err(ValidateError::NonCanonicalContinuation);
    }

    // At this point the input is unfinished and minimal, but replay must also
    // be inert with respect to the already-restored Terminal and its effects.
    if committed_work {
        return Err(ValidateError::ReplayWouldCommit);
    }

    Ok(())
}

/// Which state machine is unfinished at the end of a feed. When the VT
/// parser is outside ground the unfinished state is an escape sequence.
/// When it is grounded, only the UTF-8 decoder can be unfinished, with
/// an incomplete codepoint ending the feed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pending {
    Vt,
    Utf8,
    /// A string is waiting for the byte after ESC to decide whether it
    /// completes ST. Replay needs the entire pending string.
    StringTerminator,
}

/// Retains the input needed to reconstruct unfinished Stream parser state.
///
/// A feed is one chunk of bytes given to a Stream. It can end in the middle of
/// a VT sequence or a UTF-8 codepoint. To continue in another Stream, that
/// Stream starts from ground (with no sequence in progress) and reads the
/// saved bytes again. The first saved byte is called the replay start.
///
/// Stream updates this tracker once per feed based on where that replay start
/// is:
///
///   - Ground (parser and UTF-8 decoder): `reset`, no suffix is needed.
///   - Anything unfinished: `append`, which replaces the suffix with the
///     bytes from the replay start onward when that start is inside this
///     feed, and otherwise extends the suffix with this whole feed because
///     the unfinished state began in an earlier one.
///
/// The saved bytes begin at the last ESC or UTF-8 lead byte. While waiting
/// for the backslash of ST, replay starts at the string introducer instead.
///
/// If the suffix exceeds `max_bytes`, or retaining it fails, [`Tracker::is_broken`]
/// is set until a later feed ends at ground (`reset`) or contains a new
/// replay start (`append`). A replacement of pending ST also recovers because
/// only the trailing ESC is needed from the discarded string.
///
/// Replay semantics are guaranteed for the standard TerminalStream handler.
/// Custom handlers, including handlers that intercept raw actions, are
/// unsupported.
#[derive(Debug, Clone)]
pub struct Tracker {
    max_bytes: usize,
    bytes: Vec<u8>,
    broken: bool,
    /// The previous append ended at the ESC of a pending string terminator.
    pending_string_terminator: bool,
}

impl Tracker {
    /// The best-effort initial capacity, matching Ghostty.
    const INITIAL_CAPACITY: usize = 4096;

    /// Initialize a tracker that retains at most `max_bytes` continuation
    /// bytes.
    pub fn new(max_bytes: usize) -> Self {
        let mut result = Self {
            max_bytes,
            bytes: Vec::new(),
            broken: false,
            pending_string_terminator: false,
        };
        // This reservation is only an optimization. Allocation failure is not
        // recoverable in Rust, so a later append cannot mark us broken because
        // of it.
        result.bytes.reserve(max_bytes.min(Self::INITIAL_CAPACITY));
        result
    }

    /// Initialize a tracker. This mirrors Zig's `Tracker.init`.
    pub fn init(max_bytes: usize) -> Self {
        Self::new(max_bytes)
    }

    /// Release the retained bytes.
    pub fn deinit(&mut self) {
        self.bytes.clear();
    }

    /// Clear the current continuation suffix and broken state while keeping
    /// its allocation. Stream calls this after reaching ground because no
    /// earlier input is needed to reconstruct the next unfinished state.
    pub fn reset(&mut self) {
        self.broken = false;
        self.bytes.clear();
        self.pending_string_terminator = false;
    }

    /// True if the retained suffix was lost and cannot be written.
    pub const fn is_broken(&self) -> bool {
        self.broken
    }

    /// The retained bytes, for inspection in tests.
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Retain the part of `input` needed to replay a feed that ended with
    /// `pending` state unfinished.
    ///
    /// When the input contains the replay start for that state, it replaces
    /// the retained suffix outright because nothing earlier is needed. The
    /// new suffix is complete on its own, so this also repairs a broken
    /// tracker. Otherwise the unfinished state began in an earlier feed and
    /// this whole input extends the current suffix.
    pub fn append(&mut self, pending: Pending, input: &[u8]) {
        let start = match pending {
            Pending::Vt => find_vt_replay_start(input),
            Pending::Utf8 => find_utf8_replay_start(input),
            Pending::StringTerminator => find_string_replay_start(input),
        };
        match start {
            Some(start) => self.replace(&input[start..]),
            None if pending == Pending::Vt && self.pending_string_terminator => {
                // The previous feed's ESC now introduces the replacement.
                // Retain just that byte, even if the old string hit the cap.
                self.replace(b"\x1b");
                self.extend(input);
            }
            None => self.extend(input),
        }
        self.pending_string_terminator = pending == Pending::StringTerminator;
    }

    /// Replace the continuation suffix with one that has a new replay start.
    fn replace(&mut self, suffix: &[u8]) {
        self.bytes.clear();
        if suffix.len() > self.max_bytes {
            self.mark_broken();
            return;
        }
        self.bytes.extend_from_slice(suffix);
        self.broken = false;
    }

    /// Extend the continuation suffix with a fragment that contains no replay
    /// start of its own. The stream stayed unfinished for the whole fragment,
    /// so the existing suffix plus this fragment reproduces the current state.
    fn extend(&mut self, fragment: &[u8]) {
        if self.broken {
            return;
        }
        if fragment.len() > self.max_bytes.saturating_sub(self.bytes.len()) {
            self.mark_broken();
            return;
        }
        self.bytes.extend_from_slice(fragment);
    }

    /// Write the continuation to `out`. Feeding the written bytes to a
    /// new Stream puts it in the same unfinished state as this one, without
    /// repeating any work this Stream already did. The tracker must not be
    /// broken.
    ///
    /// The output can differ from the saved bytes in two ways.
    ///
    /// First, bytes that already had a visible effect are left out. A BEL
    /// inside an unfinished CSI rings the bell but doesn't change the CSI,
    /// so writing it would only ring the bell again on replay:
    ///
    /// ```text
    /// saved:   ESC [ 1 BEL ; 2
    /// written: ESC [ 1 ; 2
    /// ```
    ///
    /// Second, output starts at the last 8-bit C1 introducer that began a
    /// new sequence, written in its `ESC` form. In this example, 0x9B ends
    /// the APC and starts a CSI. Writing the APC would make replay end it a
    /// second time:
    ///
    /// ```text
    /// saved:   ESC _ data 0x9B 1
    /// written: ESC [ 1
    /// ```
    ///
    /// The `ESC` form is required because a Stream at ground reads a raw C1
    /// byte as UTF-8 text, not as a control. Both forms leave the parser in
    /// the same state.
    pub fn write(&self, out: &mut Vec<u8>) {
        // Find the last C1 introducer that started a new sequence. This
        // scans the saved bytes a second time, but only on export.
        struct Restart {
            idx: usize,
            final_: u8,
        }

        let mut restart: Option<Restart> = None;
        {
            let mut scanner = BoundaryScanner::new();
            for (i, &c) in self.bytes.iter().enumerate() {
                let _ = scanner.next(c);
                if let Some(final_) = scanner.c1_restart {
                    restart = Some(Restart { idx: i, final_ });
                }
            }
        }

        // Write the introducer in its ESC form and skip everything before
        // it. The scanner sees the same ESC form so it classifies the rest
        // of the bytes from the same parser state that replay will have.
        let mut scanner = BoundaryScanner::new();
        let rest: &[u8] = match restart {
            Some(r) => {
                for c in [0x1B, r.final_] {
                    // `next` mutates the scanner state that classifies `rest`
                    // below, so it must run in release builds too. Keep the
                    // assertion separate from the state transition.
                    let effect = scanner.next(c);
                    debug_assert_eq!(effect, Effect::Uncommitted);
                    out.push(c);
                }
                &self.bytes[r.idx + 1..]
            }
            None => &self.bytes,
        };

        for &c in rest {
            if scanner.next(c) == Effect::Omittable {
                continue;
            }
            out.push(c);
        }
    }

    fn mark_broken(&mut self) {
        self.broken = true;
        self.bytes.clear();
    }
}

/// Find where replay must begin when a feed ends inside a VT sequence.
///
/// VT parsers treat ESC specially: it abandons the previous parser state and
/// starts a fresh escape state no matter what was being parsed. Because of
/// that rule, feeding the bytes from the last ESC onward into a grounded
/// Stream recreates the unfinished state at the end of `input`.
///
/// The caller must only use this when the VT parser ended outside ground.
/// The returned value is the index of the last ESC in `input`. A `None`
/// result means the sequence began in an earlier feed, so this entire input
/// must be appended to the continuation bytes already retained.
pub fn find_vt_replay_start(input: &[u8]) -> Option<usize> {
    crate::simd::last_escape(input)
}

/// Find where replay must begin when a control string ends with ESC and waits
/// for `\`.
///
/// The trailing ESC is part of the pending string, so look for the preceding
/// ESC instead. A `None` result means this feed extends the earlier suffix.
fn find_string_replay_start(input: &[u8]) -> Option<usize> {
    let pending = input.len().checked_sub(1)?;
    debug_assert_eq!(Some(&0x1B), input.get(pending));
    find_vt_replay_start(&input[..pending])
}

/// Find where replay must begin when a feed ends inside a UTF-8 codepoint.
///
/// A UTF-8 codepoint starts with a lead byte and may have up to three
/// continuation bytes. If the lead byte is in this input, replay must begin
/// there so the decoder sees the complete partial codepoint again. Since an
/// incomplete codepoint can contain at most three bytes, only the final three
/// input bytes need to be searched.
///
/// The caller must only use this when the VT parser is at ground and the
/// UTF-8 decoder ended mid-codepoint. The returned value is the lead byte's
/// index. A `None` result means the lead byte was in an earlier feed, so this
/// entire input must be appended to the continuation bytes already retained.
pub const fn find_utf8_replay_start(input: &[u8]) -> Option<usize> {
    const MAX_PENDING: usize = 3;
    let mut idx = input.len();
    while idx > 0 && input.len() - idx < MAX_PENDING {
        idx -= 1;
        if input[idx] >= 0xC0 {
            return Some(idx);
        }
    }
    None
}

/// How one byte affects committed work and the continuation suffix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Effect {
    /// The byte commits no handler-visible work. It must remain because it
    /// may still build the unfinished VT, UTF-8, APC, or DCS state.
    Uncommitted,

    /// The byte commits handler-visible work but also changes a parser
    /// state tag or reaches ground. It cannot be omitted in isolation;
    /// boundary analysis decides whether the surrounding prefix is safe.
    Committed,

    /// The byte commits handler-visible work without changing either
    /// state-machine tag or reaching ground. It can be omitted without
    /// changing the unfinished state, avoiding a duplicate effect.
    Omittable,
}

/// Classifies bytes of a continuation suffix for export.
///
/// The retained suffix reconstructs unfinished state exactly, but it can
/// contain bytes whose handler-visible work already committed the first
/// time (e.g. a C0 control executed inside an unfinished CSI sequence).
/// This implements a minimal VT stream processor (to avoid circular imports
/// with `stream.rs`) so [`Tracker::write`] can omit those bytes and replay
/// never repeats a terminal effect. It only runs at export time, never on
/// the feed path.
///
/// This is allocation-free apart from the parser's OSC buffers.
#[derive(Debug)]
pub struct BoundaryScanner {
    parser: Parser,
    utf8decoder: Utf8Decoder,
    /// True while the decoder is in the middle of a codepoint.
    utf8_pending: bool,

    /// Set by each call to [`BoundaryScanner::next`]. It is non-null when
    /// that byte was an 8-bit C1 introducer that started a new sequence and
    /// discarded the previous parser state. The value is the byte that
    /// follows `ESC` in the introducer's 7-bit form. For example, 0x9B sets
    /// this to `[` because 0x9B and `ESC [` both start a CSI.
    c1_restart: Option<u8>,
}

impl BoundaryScanner {
    /// Initialize both state machines.
    pub fn new() -> Self {
        Self {
            parser: Parser::new(),
            utf8decoder: Utf8Decoder::default(),
            utf8_pending: false,
            c1_restart: None,
        }
    }

    /// True only when neither state machine needs prior bytes to continue.
    fn ground(&self) -> bool {
        self.parser.state == State::Ground && !self.utf8_pending
    }

    /// Consume one byte using the same scalar UTF-8 retry and VT transitions
    /// as Stream, then classify its effect on continuation construction.
    fn next(&mut self, c: u8) -> Effect {
        // Preserve the state tags so we can recognize committed controls that
        // do not contribute to the unfinished sequence.
        let parser_state = self.parser.state;
        let utf8_state = self.utf8_pending;
        self.c1_restart = None;

        // A byte is committed when replaying it would repeat handler-visible
        // work already captured outside the continuation suffix. Actions that
        // only build unfinished APC or DCS state are not committed because
        // replay must reconstruct that state.
        let committed = if self.parser.state == State::Ground {
            // Match Stream's scalar UTF-8 path, including retrying a byte that
            // follows a malformed sequence.
            let mut committed = false;
            let (cp, consumed) = self.decode(c);
            if let Some(cp) = cp {
                committed = self.codepoint(cp) || committed;
            }
            if !consumed {
                let (cp, consumed) = self.decode(c);
                debug_assert!(consumed);
                if let Some(cp) = cp {
                    committed = self.codepoint(cp) || committed;
                }
            }
            committed
        } else {
            let actions = self.parser.next(c);

            // Check whether this byte is a C1 introducer that started a new
            // sequence. `final_` is the byte that follows `ESC` in the
            // equivalent 7-bit form, and `state` is the parser state both
            // forms lead to. Other C1 bytes, such as 0x9C (string
            // terminator), end a sequence instead of starting one.
            let intro: Option<(u8, State)> = match c {
                0x90 => Some((b'P', State::DcsEntry)),
                0x98 => Some((b'X', State::SosPmApcString)),
                0x9B => Some((b'[', State::CsiEntry)),
                0x9D => Some((b']', State::OscString)),
                0x9E => Some((b'^', State::SosPmApcString)),
                0x9F => Some((b'_', State::SosPmApcString)),
                _ => None,
            };

            // An introducer only starts a new sequence when it moves the
            // parser into the state it introduces. Two cases don't count.
            // OSC and DCS strings treat high bytes as ordinary data, so the
            // parser stays where it was. And a byte that introduces the
            // state the parser is already in, such as 0x9F inside an APC,
            // changes nothing.
            if let Some((final_, state)) = intro
                && self.parser.state == state
                && parser_state != state
            {
                self.c1_restart = Some(final_);
            }

            let mut committed = false;
            for action in actions.into_iter().flatten() {
                match action {
                    // These actions only build standard handler state. Their
                    // matching end/unhook actions are committed work.
                    crate::terminal::parser::Action::DcsHook(_)
                    | crate::terminal::parser::Action::DcsPut(_)
                    | crate::terminal::parser::Action::ApcStart
                    | crate::terminal::parser::Action::ApcPut(_) => {}
                    _ => {
                        committed = true;
                        break;
                    }
                }
            }
            committed
        };

        if !committed {
            return Effect::Uncommitted;
        }

        // A committed byte is independently omittable only while the stream
        // remains unfinished and neither state-machine tag changes.
        let state_changed = parser_state != self.parser.state || utf8_state != self.utf8_pending;
        if !state_changed && !self.ground() {
            Effect::Omittable
        } else {
            Effect::Committed
        }
    }

    /// Decode one byte and keep [`BoundaryScanner::utf8_pending`] in sync.
    fn decode(&mut self, c: u8) -> (Option<u32>, bool) {
        let result = self.utf8decoder.next(c);
        self.utf8_pending = result.0.is_none();
        result
    }

    /// Apply the Stream.handleCodepoint behavior relevant to replay. Returns
    /// whether the accepted codepoint would commit handler-visible work.
    const fn codepoint(&mut self, cp: u32) -> bool {
        if cp == 0x1B {
            self.parser.state = State::Escape;
            self.parser.clear();
            return false;
        }

        // Match Stream.handleCodepoint: all other accepted codepoints have
        // already caused a handler-visible action (including supported C0s).
        true
    }
}

impl Default for BoundaryScanner {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boundary_scanner_classifies_effects_and_ground() {
        let mut scanner = BoundaryScanner::new();

        assert!(scanner.ground());
        assert_eq!(Effect::Committed, scanner.next(b'A'));
        assert!(scanner.ground());

        assert_eq!(Effect::Uncommitted, scanner.next(0x1B));
        assert!(!scanner.ground());
        assert_eq!(Effect::Uncommitted, scanner.next(b'['));
        assert_eq!(Effect::Uncommitted, scanner.next(b'1'));

        // BEL commits an execute action without changing the unfinished CSI.
        assert_eq!(Effect::Omittable, scanner.next(0x07));
        assert!(!scanner.ground());

        assert_eq!(Effect::Committed, scanner.next(b'm'));
        assert!(scanner.ground());
    }

    #[test]
    fn boundary_scanner_preserves_unfinished_builder_actions() {
        let mut apc = BoundaryScanner::new();
        assert_eq!(Effect::Uncommitted, apc.next(0x1B));
        assert_eq!(Effect::Uncommitted, apc.next(b'_'));
        assert_eq!(Effect::Uncommitted, apc.next(b'G'));
        // ESC only starts ST; the payload remains pending for replay.
        assert_eq!(Effect::Uncommitted, apc.next(0x1B));
        assert_eq!(apc.parser.state, State::ApcEscape);
        assert_eq!(Effect::Committed, apc.next(b'\\'));
        assert!(apc.ground());

        let mut dcs = BoundaryScanner::new();
        assert_eq!(Effect::Uncommitted, dcs.next(0x1B));
        assert_eq!(Effect::Uncommitted, dcs.next(b'P'));
        assert_eq!(Effect::Uncommitted, dcs.next(b'q'));
        assert_eq!(Effect::Uncommitted, dcs.next(b'x'));
        // ESC only starts ST; the command remains pending for replay.
        assert_eq!(Effect::Uncommitted, dcs.next(0x1B));
        assert_eq!(dcs.parser.state, State::DcsEscape);
        assert_eq!(Effect::Committed, dcs.next(b'\\'));
        assert!(dcs.ground());

        let mut osc = BoundaryScanner::new();
        assert_eq!(Effect::Uncommitted, osc.next(0x1B));
        assert_eq!(Effect::Uncommitted, osc.next(b']'));
        assert_eq!(Effect::Uncommitted, osc.next(b'2'));
        assert_eq!(Effect::Uncommitted, osc.next(b';'));
        assert_eq!(Effect::Uncommitted, osc.next(b't'));
        // ESC only starts ST; the title remains pending for replay.
        assert_eq!(Effect::Uncommitted, osc.next(0x1B));
        assert_eq!(osc.parser.state, State::OscEscape);
        assert_eq!(Effect::Committed, osc.next(b'\\'));
        assert!(osc.ground());
    }

    #[test]
    fn boundary_scanner_handles_utf8_and_malformed_retries() {
        let mut valid = BoundaryScanner::new();
        assert_eq!(Effect::Uncommitted, valid.next(0xF0));
        assert!(!valid.ground());
        assert_eq!(Effect::Uncommitted, valid.next(0x9F));
        assert_eq!(Effect::Uncommitted, valid.next(0x98));
        assert_eq!(Effect::Committed, valid.next(0x84));
        assert!(valid.ground());

        let mut malformed = BoundaryScanner::new();
        assert_eq!(Effect::Uncommitted, malformed.next(0xE0));
        assert_eq!(Effect::Uncommitted, malformed.next(0xA0));
        assert_ne!(Effect::Uncommitted, malformed.next(0xF0));
        assert!(!malformed.ground());
    }

    #[test]
    fn find_vt_replay_start_finds_the_latest_esc() {
        assert_eq!(None, find_vt_replay_start(b""));
        assert_eq!(None, find_vt_replay_start(b"no escapes here"));
        assert_eq!(Some(0), find_vt_replay_start(b"\x1b"));
        assert_eq!(Some(5), find_vt_replay_start(b"\x1b[1m \x1b[2"));

        // Exercise replay starts at every position of a buffer larger than
        // any vector width (the scalar port has no vector width, but the
        // coverage is the same).
        let mut buf = [b'a'; 193];
        assert_eq!(None, find_vt_replay_start(&buf));
        for idx in 0..buf.len() {
            buf.fill(b'a');
            buf[idx] = 0x1B;
            assert_eq!(Some(idx), find_vt_replay_start(&buf));

            // The latest ESC wins.
            if idx > 0 {
                buf[idx - 1] = 0x1B;
                assert_eq!(Some(idx), find_vt_replay_start(&buf));
            }
        }
    }

    #[test]
    fn find_string_replay_start_skips_the_pending_esc() {
        assert_eq!(None, find_string_replay_start(b""));
        assert_eq!(None, find_string_replay_start(b"\x1b"));
        assert_eq!(Some(0), find_string_replay_start(b"\x1bP$qm\x1b"));
        assert_eq!(Some(4), find_string_replay_start(b"text\x1b]2;t\x1b"));
        assert_eq!(
            Some(12),
            find_string_replay_start(b"text\x1b]0;a\x1b\\x\x1b]2;t\x1b")
        );
    }

    #[test]
    fn find_utf8_replay_start_finds_the_pending_lead_byte() {
        assert_eq!(None, find_utf8_replay_start(b""));
        assert_eq!(Some(4), find_utf8_replay_start(b"text\xF0"));
        assert_eq!(Some(4), find_utf8_replay_start(b"text\xF0\x9F"));
        assert_eq!(Some(4), find_utf8_replay_start(b"text\xF0\x9F\x98"));
        assert_eq!(Some(0), find_utf8_replay_start(b"\xE0\xA0"));

        // A malformed prefix rejected earlier doesn't hide the pending lead.
        assert_eq!(Some(2), find_utf8_replay_start(b"\xE0\xA0\xF0"));

        // Continuation bytes of a sequence that started in an earlier input
        // have no replay start of their own.
        assert_eq!(None, find_utf8_replay_start(b"\x9F"));
        assert_eq!(None, find_utf8_replay_start(b"\x9F\x98"));
    }

    #[test]
    fn tracker_retains_and_normalizes_replay_safe_bytes() {
        let mut tracker = Tracker::new(64);

        tracker.append(Pending::Vt, b"committed\x1b[1\x07");
        tracker.append(Pending::Vt, b";2");
        assert!(!tracker.is_broken());

        let mut out = Vec::new();
        tracker.write(&mut out);
        assert_eq!(b"\x1b[1;2", out.as_slice());

        // A feed with a later replay start drops the previous suffix entirely.
        tracker.append(Pending::Vt, b"committed\x1b]0;t");
        let mut out = Vec::new();
        tracker.write(&mut out);
        assert_eq!(b"\x1b]0;t", out.as_slice());

        // An incomplete UTF-8 codepoint seeds at its lead byte and grows with
        // continuation bytes from later feeds.
        tracker.append(Pending::Utf8, b"committed\xF0");
        tracker.append(Pending::Utf8, b"\x9F");
        let mut out = Vec::new();
        tracker.write(&mut out);
        assert_eq!([0xF0u8, 0x9F].as_slice(), out.as_slice());
    }

    #[test]
    fn tracker_restarts_at_a_c1_introducer_that_aborts_a_string() {
        let cases: &[(&[u8], &[u8])] = &[
            (b"\x1b_hello\x9b", b"\x1b["),
            (b"\x1b_hello\x9b1;2", b"\x1b[1;2"),
            (b"\x1b_hello\x90q", b"\x1bPq"),
            (b"\x1b_hello\x9d2;t", b"\x1b]2;t"),
            (b"\x1b[1\x9fx", b"\x1b_x"),
            (b"\x1b[1\x9b2", b"\x1b[2"),
            (b"\x1b\x98", b"\x1bX"),
            (b"\x1b[1\x9e", b"\x1b^"),
            // String payload states take high bytes as data, and re-entering
            // the same state does not restart it.
            (b"\x1b]2;\x9b", b"\x1b]2;\x9b"),
            (b"\x1bPq\x9b", b"\x1bPq\x9b"),
            (b"\x1b_a\x9fb", b"\x1b_a\x9fb"),
        ];

        let mut tracker = Tracker::new(64);
        for (input, expected) in cases {
            tracker.reset();
            tracker.append(Pending::Vt, input);

            let mut out = Vec::new();
            tracker.write(&mut out);
            assert_eq!(*expected, out.as_slice(), "input {input:?}");
            validate(&out).unwrap();
        }

        // The introducer can arrive in a later feed than the aborted string.
        tracker.reset();
        tracker.append(Pending::Vt, b"\x1b_hello");
        tracker.append(Pending::Vt, b"\x9b");
        tracker.append(Pending::Vt, b"3");
        let mut out = Vec::new();
        tracker.write(&mut out);
        assert_eq!(b"\x1b[3", out.as_slice());
    }

    #[test]
    fn validate_matches_its_documented_examples() {
        validate(b"").unwrap();
        validate(b"\x1b[31").unwrap();
        assert_eq!(Err(ValidateError::NoPendingState), validate(b"\x1b[31m"));
        assert_eq!(
            Err(ValidateError::NonCanonicalContinuation),
            validate(b"A\x1b[31")
        );
        assert_eq!(
            Err(ValidateError::NonCanonicalContinuation),
            validate(b"\x1b_G\x9b1")
        );
        assert_eq!(
            Err(ValidateError::ReplayWouldCommit),
            validate(b"\x1b[3\x071")
        );
    }

    #[test]
    fn validate_rejects_c1_introducers_as_non_canonical() {
        // A grounded stream decodes C1 bytes as UTF-8, so a bare C1 introducer
        // can't recreate the sequence it starts.
        assert_eq!(Err(ValidateError::NoPendingState), validate(b"\x9b"));

        assert_eq!(
            Err(ValidateError::NonCanonicalContinuation),
            validate(b"\x1b_hello\x9b")
        );
        assert_eq!(
            Err(ValidateError::NonCanonicalContinuation),
            validate(b"\x1b[1\x9b2")
        );

        // High bytes in string payloads are data, not introducers.
        validate(b"\x1b]2;\x9b").unwrap();
        validate(b"\x1bPq\x9b").unwrap();
    }

    #[test]
    fn tracker_cap_reset_and_broken_recovery() {
        let mut tracker = Tracker::new(4);

        tracker.append(Pending::Vt, b"\x1b[123");
        assert!(tracker.is_broken());

        // Feeds without a replay start are dropped while broken.
        tracker.append(Pending::Vt, b"4");
        assert!(tracker.is_broken());
        assert_eq!(0, tracker.bytes().len());

        // Suffixes that grow past the cap break tracking.
        tracker.reset();
        tracker.append(Pending::Vt, b"\x1b[1");
        tracker.append(Pending::Vt, b"23");
        assert!(tracker.is_broken());

        // A new replay start that fits recovers without a reset.
        tracker.append(Pending::Vt, b"\x1b[");
        assert!(!tracker.is_broken());
        let mut out = Vec::new();
        tracker.write(&mut out);
        assert_eq!(b"\x1b[", out.as_slice());

        tracker.append(Pending::Vt, b"\x1b[123");
        assert!(tracker.is_broken());
        tracker.reset();
        assert!(!tracker.is_broken());
        let mut out = Vec::new();
        tracker.write(&mut out);
        assert!(out.is_empty());
    }

    // The upstream test "tracker reports writer failure and defers allocation
    // failure" relies on `std.Io.Writer` failing on a fixed buffer and on
    // `testing.FailingAllocator`. Writing to a Rust `Vec<u8>` cannot fail and
    // Rust has no test-only failing allocator, so it is omitted.
}
