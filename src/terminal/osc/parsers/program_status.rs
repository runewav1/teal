//! OSC 7501: Program Status Protocol.
//!
//! Specification: <https://www.superlogical.com/rex/docs/build/program-status>
//!
//! This is a port of `src/terminal/osc/parsers/program_status.zig`.
//!
//! # Divergence from Ghostty
//!
//! [`Report`] owns its body bytes. Instead of the comptime-typed
//! `readOption`/`writeText` pair, it exposes one typed accessor per option and
//! [`Report::write_text`] returns an owned buffer.

use crate::terminal::osc::encoding::is_safe_utf8;
use crate::terminal::osc::kitty_metadata::ValueIterator;
use crate::terminal::osc::{Command as OscCommand, Parser, Terminator};

/// The longest whole sequence, from `ESC ]` through the terminator.
pub const MAX_SEQUENCE_BYTES: usize = 4096;

/// The longest body, everything after `7501;`.
pub const MAX_BODY_BYTES: usize = MAX_SEQUENCE_BYTES - b"\x1b]7501;".len() - b"\x1b\\".len();

/// The longest key, including keys this parser doesn't know.
pub const MAX_KEY_BYTES: usize = 16;

/// The longest `msg` value before and after base64 decoding.
pub const MAX_MSG_ENCODED_BYTES: usize = 2732;
pub const MAX_MSG_BYTES: usize = 2048;

/// The longest `title` value before and after base64 decoding.
pub const MAX_TITLE_ENCODED_BYTES: usize = 256;
pub const MAX_TITLE_BYTES: usize = 192;

/// The longest `app` value.
pub const MAX_APP_BYTES: usize = 32;

/// The longest `id` value, the longest part between two slashes, and the most
/// parts an id can have.
pub const MAX_ID_BYTES: usize = 128;
pub const MAX_ID_SEGMENT_BYTES: usize = 32;
pub const MAX_ID_DEPTH: usize = 8;

/// The body of the reply to a support query.
pub const QUERY_REPLY: &[u8] =
    b"?:states=idle,working,done,blocked,error:kinds=permission,question,auth";

/// A parsed OSC 7501 sequence: either a support query or a report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// The program asked whether the terminal supports the protocol.
    Query(Terminator),
    /// A valid status report for one record.
    Report(Report),
}

/// The value of the required `state` key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// At rest, waiting for the user's next instruction.
    Idle,
    /// Running. May carry a progress percentage.
    Working,
    /// Finished a piece of work the user hasn't looked at yet.
    Done,
    /// Can't continue until the user does something.
    Blocked,
    /// Failed and stopped.
    Error,
    /// Not a real state. Removes the addressed record and every record
    /// beneath it.
    Clear,
}

impl State {
    const ALL: [(&[u8], State); 6] = [
        (b"idle", State::Idle),
        (b"working", State::Working),
        (b"done", State::Done),
        (b"blocked", State::Blocked),
        (b"error", State::Error),
        (b"clear", State::Clear),
    ];

    fn parse(value: &[u8]) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find_map(|(name, state)| (name == value).then_some(state))
    }
}

/// The value of the `kind` key, which says what a blocked program needs from
/// the user.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Approval to do something.
    Permission,
    /// An answer the user has to type.
    Question,
    /// A login, token, or other credential.
    Auth,
}

impl Kind {
    const ALL: [(&[u8], Kind); 3] = [
        (b"permission", Kind::Permission),
        (b"question", Kind::Question),
        (b"auth", Kind::Auth),
    ];

    fn parse(value: &[u8]) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find_map(|(name, kind)| (name == value).then_some(kind))
    }
}

/// The keys of a report, other than `state`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReportOption {
    Id,
    Kind,
    Progress,
    App,
    Title,
    Msg,
}

/// A status report that passed every check in the specification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    /// What the program is doing.
    pub state: State,

    /// Everything after `7501;`, already validated by the parser.
    pub data: Vec<u8>,
}

impl Report {
    /// Read the value of a key, or null if the program didn't send it. If the
    /// program sent a key more than once, the last value wins.
    ///
    /// `title` and `msg` are returned still encoded as base64; use
    /// [`Report::write_text`] to read their text.
    pub fn read_option(&self, option: ReportOption) -> Option<ReportValue> {
        let value = last_value(&self.data, option.key())?;
        match option {
            // The parser already discarded reports with an invalid id.
            ReportOption::Id => Some(ReportValue::Bytes(value.to_vec())),
            ReportOption::App => is_name(value).then(|| ReportValue::Bytes(value.to_vec())),
            ReportOption::Kind => {
                if self.state != State::Blocked {
                    return None;
                }
                Kind::parse(value).map(ReportValue::Kind)
            }
            ReportOption::Progress => match self.state {
                State::Working | State::Blocked => parse_progress(value).map(ReportValue::Progress),
                _ => None,
            },
            ReportOption::Title | ReportOption::Msg => {
                if value.is_empty() {
                    None
                } else {
                    Some(ReportValue::Bytes(value.to_vec()))
                }
            }
        }
    }

    pub fn id(&self) -> Option<&[u8]> {
        match self.read_option(ReportOption::Id) {
            Some(ReportValue::Bytes(_)) => last_value(&self.data, b"id"),
            _ => None,
        }
    }

    pub fn kind(&self) -> Option<Kind> {
        match self.read_option(ReportOption::Kind) {
            Some(ReportValue::Kind(kind)) => Some(kind),
            _ => None,
        }
    }

    pub fn progress(&self) -> Option<u8> {
        match self.read_option(ReportOption::Progress) {
            Some(ReportValue::Progress(progress)) => Some(progress),
            _ => None,
        }
    }

    pub fn app(&self) -> Option<&[u8]> {
        match self.read_option(ReportOption::App) {
            Some(ReportValue::Bytes(_)) => last_value(&self.data, b"app"),
            _ => None,
        }
    }

    pub fn title(&self) -> Option<&[u8]> {
        match self.read_option(ReportOption::Title) {
            Some(ReportValue::Bytes(_)) => last_value(&self.data, b"title"),
            _ => None,
        }
    }

    pub fn msg(&self) -> Option<&[u8]> {
        match self.read_option(ReportOption::Msg) {
            Some(ReportValue::Bytes(_)) => last_value(&self.data, b"msg"),
            _ => None,
        }
    }

    /// Write the decoded text of `title` or `msg`.
    ///
    /// Returns `None` if the program didn't send it. The parser already
    /// checked that the text decodes.
    pub fn write_text(&self, option: ReportOption) -> Option<Vec<u8>> {
        assert!(matches!(option, ReportOption::Title | ReportOption::Msg));
        let encoded = match option {
            ReportOption::Title => self.title(),
            ReportOption::Msg => self.msg(),
            _ => unreachable!(),
        }?;
        Some(decode_text(encoded).expect("parser validated text"))
    }

    /// The decoded `title` text, if present.
    pub fn title_text(&self) -> Option<Vec<u8>> {
        self.write_text(ReportOption::Title)
    }

    /// The decoded `msg` text, if present.
    pub fn msg_text(&self) -> Option<Vec<u8>> {
        self.write_text(ReportOption::Msg)
    }
}

/// A typed option value returned by [`Report::read_option`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReportValue {
    Kind(Kind),
    Progress(u8),
    Bytes(Vec<u8>),
}

impl std::fmt::Display for ReportOption {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            ReportOption::Id => "id",
            ReportOption::Kind => "kind",
            ReportOption::Progress => "progress",
            ReportOption::App => "app",
            ReportOption::Title => "title",
            ReportOption::Msg => "msg",
        })
    }
}

impl ReportOption {
    /// The protocol name of this option.
    pub fn key(self) -> &'static [u8] {
        match self {
            ReportOption::Id => b"id",
            ReportOption::Kind => b"kind",
            ReportOption::Progress => b"progress",
            ReportOption::App => b"app",
            ReportOption::Title => b"title",
            ReportOption::Msg => b"msg",
        }
    }
}

/// Parse OSC 7501. The body is everything after `7501;`.
pub(crate) fn parse(parser: &mut Parser, terminator_ch: Option<u8>) -> Option<()> {
    debug_assert_eq!(parser.state, crate::terminal::osc::State::S7501);

    let data = {
        let Some(capture) = parser.capture.as_ref() else {
            parser.state = crate::terminal::osc::State::Invalid;
            return None;
        };
        capture.trailing().to_vec()
    };

    if data.len() > MAX_BODY_BYTES {
        parser.state = crate::terminal::osc::State::Invalid;
        return None;
    }

    if data == b"?" {
        parser.command =
            OscCommand::ProgramStatus(Command::Query(Terminator::from_char(terminator_ch)));
        return Some(());
    }

    let Ok(state) = validate(&data) else {
        parser.state = crate::terminal::osc::State::Invalid;
        return None;
    };

    parser.command = OscCommand::ProgramStatus(Command::Report(Report { state, data }));
    Some(())
}

/// Check a report body against the specification and return its state.
fn validate(data: &[u8]) -> Result<State, ()> {
    // A key that is too long breaks a limit, even a key we don't know.
    for pair in data.split(|&b| b == b':') {
        let Some(eq) = pair.iter().position(|&b| b == b'=') else {
            continue;
        };
        let key = trim_ascii(&pair[..eq]);
        if key.len() > MAX_KEY_BYTES {
            return Err(());
        }
    }

    // Every value is checked against its limit, even one a later pair
    // replaces, because any limit violation discards the whole report.
    let ids = ValueIterator::new(data, b"id", None);
    for value in ids {
        validate_id(value)?;
    }

    for (key, limit) in [
        (b"app".as_slice(), MAX_APP_BYTES),
        (b"title".as_slice(), MAX_TITLE_ENCODED_BYTES),
        (b"msg".as_slice(), MAX_MSG_ENCODED_BYTES),
    ] {
        let it = ValueIterator::new(data, key, None);
        for value in it {
            if value.len() > limit {
                return Err(());
            }
        }
    }

    if let Some(value) = last_value(data, b"title")
        && decode_text(value)?.len() > MAX_TITLE_BYTES
    {
        return Err(());
    }
    if let Some(value) = last_value(data, b"msg") {
        let _ = decode_text(value)?;
    }

    // An unknown state discards the report rather than guessing.
    let state = last_value(data, b"state").ok_or(())?;
    State::parse(state).ok_or(())
}

/// The last value of `key` in a report body. Pairs without an `=` and values
/// with bytes outside the value alphabet are skipped.
fn last_value<'a>(data: &'a [u8], key: &'a [u8]) -> Option<&'a [u8]> {
    ValueIterator::new(data, key, Some(VALUE_BYTES)).last()
}

/// The bytes allowed in a name and a value. A name is the form of an `app`
/// value and of each part of an `id`.
const NAME_BYTES: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789_.+-";
const VALUE_BYTES: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789_.+-,/=";

fn is_name(s: &[u8]) -> bool {
    !s.is_empty() && s.iter().all(|b| NAME_BYTES.contains(b))
}

/// Validate an id: names joined by single slashes, within the limits.
fn validate_id(value: &[u8]) -> Result<(), ()> {
    if value.len() > MAX_ID_BYTES {
        return Err(());
    }
    let mut depth = 0;
    for segment in value.split(|&b| b == b'/') {
        depth += 1;
        if depth > MAX_ID_DEPTH {
            return Err(());
        }
        if segment.len() > MAX_ID_SEGMENT_BYTES {
            return Err(());
        }
        if !is_name(segment) {
            return Err(());
        }
    }
    Ok(())
}

/// Parse a whole number from 0 to 100. Anything else is treated as absent.
fn parse_progress(value: &[u8]) -> Option<u8> {
    if value.is_empty() {
        return None;
    }
    let mut n: u16 = 0;
    for &c in value {
        let digit = match c {
            b'0'..=b'9' => c - b'0',
            _ => return None,
        };
        n = n * 10 + u16::from(digit);
        if n > 100 {
            return None;
        }
    }
    u8::try_from(n).ok()
}

/// Decode a base64 title or msg and check that the text is safe to show.
fn decode_text(encoded: &[u8]) -> Result<Vec<u8>, ()> {
    let decoded = base64_decode(encoded)?;
    if decoded.len() > MAX_MSG_BYTES {
        return Err(());
    }
    if !is_safe_utf8(&decoded) {
        return Err(());
    }
    Ok(decoded)
}

/// Decode standard base64 with optional padding.
fn base64_decode(encoded: &[u8]) -> Result<Vec<u8>, ()> {
    fn value(c: u8) -> Result<u32, ()> {
        match c {
            b'A'..=b'Z' => Ok(u32::from(c - b'A')),
            b'a'..=b'z' => Ok(u32::from(c - b'a') + 26),
            b'0'..=b'9' => Ok(u32::from(c - b'0') + 52),
            b'+' => Ok(62),
            b'/' => Ok(63),
            _ => Err(()),
        }
    }

    let pad = encoded.iter().rev().take_while(|&&c| c == b'=').count();
    if pad > 2 {
        return Err(());
    }
    let data = &encoded[..encoded.len() - pad];
    if pad == 0 {
        if encoded.len() % 4 == 1 {
            return Err(());
        }
    } else if !encoded.len().is_multiple_of(4) {
        return Err(());
    }

    let mut out = Vec::with_capacity(data.len() * 3 / 4);
    let mut buf: u32 = 0;
    let mut bits: u32 = 0;
    for &c in data {
        buf = (buf << 6) | value(c)?;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
            buf &= (1 << bits) - 1;
        }
    }
    Ok(out)
}

fn trim_ascii(s: &[u8]) -> &[u8] {
    crate::terminal::osc::kitty_metadata::trim_ascii(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(input: &[u8]) -> Parser {
        let mut p = Parser::with_allocator();
        for &ch in input {
            p.next(ch);
        }
        p
    }

    fn report(input: &[u8]) -> Report {
        match feed(input).end(Some(0x1b)).cloned().unwrap() {
            OscCommand::ProgramStatus(Command::Report(report)) => report,
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn query() {
        let mut p = Parser::with_allocator();
        p.next_slice(b"7501;?");
        match p.end(Some(0x1b)).unwrap() {
            OscCommand::ProgramStatus(Command::Query(terminator)) => {
                assert_eq!(*terminator, Terminator::St);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        p.reset();
        p.next_slice(b"7501;?");
        match p.end(Some(0x07)).unwrap() {
            OscCommand::ProgramStatus(Command::Query(terminator)) => {
                assert_eq!(*terminator, Terminator::Bel);
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn query_reply_lists_every_state_and_kind() {
        assert_eq!(
            QUERY_REPLY,
            b"?:states=idle,working,done,blocked,error:kinds=permission,question,auth"
        );
    }

    #[test]
    fn minimal_report() {
        let report = report(b"7501;state=idle");
        assert_eq!(report.state, State::Idle);
        assert_eq!(report.kind(), None);
        assert_eq!(report.progress(), None);
        assert_eq!(report.id(), None);
        assert_eq!(report.app(), None);
        assert_eq!(report.title(), None);
        assert_eq!(report.msg(), None);
    }

    #[test]
    fn all_keys() {
        let report = report(
            b"7501;state=blocked:kind=permission:progress=42:id=tf/plan:app=terraform:title=UGxhbg==:msg=QXBwbHkgMyB0byBhZGQsIDEgdG8gY2hhbmdlLCAwIHRvIGRlc3Ryb3k/",
        );
        assert_eq!(report.state, State::Blocked);
        assert_eq!(report.kind(), Some(Kind::Permission));
        assert_eq!(report.progress(), Some(42));
        assert_eq!(report.id(), Some(b"tf/plan".as_slice()));
        assert_eq!(report.app(), Some(b"terraform".as_slice()));
        assert_eq!(report.title_text().unwrap(), b"Plan");
        assert_eq!(
            report.msg_text().unwrap(),
            b"Apply 3 to add, 1 to change, 0 to destroy?"
        );
    }

    #[test]
    fn base64_padding_is_optional() {
        let report = report(b"7501;state=done:msg=UGxhbg");
        assert_eq!(report.msg_text().unwrap(), b"Plan");
    }

    #[test]
    fn whitespace_around_keys_and_values() {
        let report = report(b"7501; state = working :\tapp=cargo\t");
        assert_eq!(report.state, State::Working);
        assert_eq!(report.app(), Some(b"cargo".as_slice()));
    }

    #[test]
    fn last_value_wins() {
        let report = report(b"7501;state=idle:app=a:state=done:app=b");
        assert_eq!(report.state, State::Done);
        assert_eq!(report.app(), Some(b"b".as_slice()));
    }

    #[test]
    fn malformed_pairs_and_unknown_keys_are_skipped() {
        let report = report(b"7501;garbage:=x:Bad=1:app=b@d:future=yes:state=working:app=ok:::");
        assert_eq!(report.state, State::Working);
        assert_eq!(report.app(), Some(b"ok".as_slice()));
    }

    #[test]
    fn kind_and_progress_only_apply_to_some_states() {
        let mut p = Parser::with_allocator();
        p.next_slice(b"7501;state=working:kind=auth:progress=10");
        let report = match p.end(Some(0x1b)).unwrap() {
            OscCommand::ProgramStatus(Command::Report(report)) => report.clone(),
            other => panic!("unexpected command: {other:?}"),
        };
        assert_eq!(report.kind(), None);
        assert_eq!(report.progress(), Some(10));

        p.reset();
        p.next_slice(b"7501;state=done:kind=auth:progress=10");
        let report = match p.end(Some(0x1b)).unwrap() {
            OscCommand::ProgramStatus(Command::Report(report)) => report.clone(),
            other => panic!("unexpected command: {other:?}"),
        };
        assert_eq!(report.kind(), None);
        assert_eq!(report.progress(), None);

        p.reset();
        p.next_slice(b"7501;state=blocked:kind=dance");
        let report = match p.end(Some(0x1b)).unwrap() {
            OscCommand::ProgramStatus(Command::Report(report)) => report.clone(),
            other => panic!("unexpected command: {other:?}"),
        };
        assert_eq!(report.kind(), None);
    }

    #[test]
    fn out_of_range_progress_is_absent() {
        let cases: [(&[u8], Option<u8>); 11] = [
            (b"0", Some(0)),
            (b"100", Some(100)),
            (b"101", None),
            (b"256", None),
            (b"99999999999999999999", None),
            (b"-1", None),
            (b"+1", None),
            (b"4.5", None),
            (b"1_0", None),
            (b"007", Some(7)),
            (b"", None),
        ];

        let mut p = Parser::with_allocator();
        for (value, expected) in cases {
            p.reset();
            p.next_slice(b"7501;state=working:progress=");
            p.next_slice(value);
            let report = match p.end(Some(0x1b)).unwrap() {
                OscCommand::ProgramStatus(Command::Report(report)) => report.clone(),
                other => panic!("unexpected command: {other:?}"),
            };
            assert_eq!(report.progress(), expected);
        }
    }

    #[test]
    fn invalid_app_is_ignored() {
        let report = report(b"7501;state=idle:app=a/b");
        assert_eq!(report.app(), None);
    }

    #[test]
    fn ids() {
        let mut p = Parser::with_allocator();

        let max_segment = vec![b'a'; MAX_ID_SEGMENT_BYTES];
        let valid: Vec<Vec<u8>> = vec![
            b"a".to_vec(),
            b"build/test".to_vec(),
            b"A-Z_0.9+".to_vec(),
            max_segment.clone(),
            b"a/b/c/d/e/f/g/h".to_vec(),
        ];
        for id in valid {
            p.reset();
            p.next_slice(b"7501;state=clear:id=");
            p.next_slice(&id);
            let report = match p.end(Some(0x1b)).unwrap() {
                OscCommand::ProgramStatus(Command::Report(report)) => report.clone(),
                other => panic!("unexpected command: {other:?}"),
            };
            assert_eq!(report.id().unwrap(), id);
        }

        let mut longs = Vec::new();
        for _ in 0..4 {
            longs.extend_from_slice(&[b'a'; 31]);
            longs.push(b'/');
        }
        assert_eq!(longs.len(), 128);

        let mut invalid: Vec<Vec<u8>> = vec![
            b"".to_vec(),
            b"/".to_vec(),
            b"a/".to_vec(),
            b"/a".to_vec(),
            b"a//b".to_vec(),
            b"a,b".to_vec(),
            b"a=b".to_vec(),
            b"a@b".to_vec(),
            b"a b".to_vec(),
            b"a%20b".to_vec(),
            max_segment.iter().copied().chain(*b"a").collect(),
            b"a/b/c/d/e/f/g/h/i".to_vec(),
        ];
        let mut long = longs.clone();
        long.push(b'a');
        invalid.push(long);

        for id in invalid {
            for terminator in [0x1b, 0x07] {
                p.reset();
                p.next_slice(b"7501;state=clear:id=");
                p.next_slice(&id);
                assert!(p.end(Some(terminator)).is_none());
            }

            // An invalid id is never replaced by a later valid one.
            p.reset();
            p.next_slice(b"7501;state=clear:id=");
            p.next_slice(&id);
            p.next_slice(b":id=a");
            assert!(p.end(Some(0x1b)).is_none());
        }
    }

    #[test]
    fn limits_apply_to_values_with_disallowed_bytes() {
        let mut p = Parser::with_allocator();
        p.next_slice(b"7501;state=idle:app=@");
        p.next_slice(&[b'a'; MAX_APP_BYTES]);
        assert!(p.end(Some(0x1b)).is_none());
    }

    #[test]
    fn text_must_decode_to_safe_utf8() {
        let invalid: [&[u8]; 6] = [
            // Not base64.
            b"7501;state=done:msg=a",
            b"7501;state=done:msg=QQ=",
            b"7501;state=done:title=a",
            // "a\nb", a control character.
            b"7501;state=done:msg=YQpi",
            // "\x9b", a C1 control character as UTF-8.
            b"7501;state=done:msg=wps=",
            // Invalid UTF-8.
            b"7501;state=done:msg=/w==",
        ];
        let mut p = Parser::with_allocator();
        for input in invalid {
            p.reset();
            p.next_slice(input);
            assert!(p.end(Some(0x1b)).is_none());
        }

        // Unicode is fine. "安全"
        p.reset();
        p.next_slice(b"7501;state=done:msg=5a6J5YWo");
        let report = match p.end(Some(0x1b)).unwrap() {
            OscCommand::ProgramStatus(Command::Report(report)) => report.clone(),
            other => panic!("unexpected command: {other:?}"),
        };
        assert_eq!(report.msg_text().unwrap(), "安全".as_bytes());
    }

    #[test]
    fn empty_text_is_absent() {
        let report = report(b"7501;state=done:msg=:title=");
        assert_eq!(report.msg(), None);
        assert_eq!(report.title(), None);
    }

    #[test]
    fn discarded_reports() {
        let mut p = Parser::with_allocator();

        // 192 bytes of title and 2048 bytes of message are the most allowed.
        // "QUFB" decodes to "AAA" and "QUE" to "AA".
        let title = b"QUFB".repeat(MAX_TITLE_ENCODED_BYTES / 4);
        let main = b"QUFB".repeat(MAX_MSG_BYTES / 3 * 4 / 4);
        let mut msg = main.clone();
        msg.extend_from_slice(b"QUE");
        let fill = MAX_SEQUENCE_BYTES - b"\x1b]7501;state=idle:".len() - b"\x1b\\".len();

        let mut cases: Vec<(Vec<u8>, bool)> = vec![
            // A missing or unknown state.
            (b"7501;".to_vec(), false),
            (b"7501;app=cargo".to_vec(), false),
            (b"7501;state=sleeping".to_vec(), false),
            (b"7501;state=".to_vec(), false),
            (b"7501;state=IDLE".to_vec(), false),
            // A key that is too long, even one we don't know.
            (
                [
                    b"7501;state=idle:".as_slice(),
                    &[b'a'; MAX_KEY_BYTES],
                    b"=1",
                ]
                .concat(),
                true,
            ),
            (
                [
                    b"7501;state=idle:".as_slice(),
                    &[b'a'; MAX_KEY_BYTES + 1],
                    b"=1",
                ]
                .concat(),
                false,
            ),
            // An app that is too long, even if a later pair replaces it.
            (
                [
                    b"7501;state=idle:app=".as_slice(),
                    &[b'a'; MAX_APP_BYTES + 1],
                ]
                .concat(),
                false,
            ),
            (
                [
                    b"7501;state=idle:app=".as_slice(),
                    &[b'a'; MAX_APP_BYTES + 1],
                    b":app=ok",
                ]
                .concat(),
                false,
            ),
            // Text at its limits and one step over.
            (
                [b"7501;state=idle:title=".as_slice(), &title].concat(),
                true,
            ),
            (
                [b"7501;state=idle:title=".as_slice(), &title, b"QUFB"].concat(),
                false,
            ),
            ([b"7501;state=idle:msg=".as_slice(), &msg].concat(), true),
            (
                [b"7501;state=idle:msg=".as_slice(), &main, b"QUFB"].concat(),
                false,
            ),
            // The whole sequence, including the terminator.
            (
                [b"7501;state=idle:".as_slice(), &vec![b'x'; fill]].concat(),
                true,
            ),
            (
                [b"7501;state=idle:".as_slice(), &vec![b'x'; fill + 1]].concat(),
                false,
            ),
            // Numbers that only start like 7501.
            (b"75;state=idle".to_vec(), false),
            (b"750;state=idle".to_vec(), false),
            (b"75010;state=idle".to_vec(), false),
            (b"7501".to_vec(), false),
        ];

        for (input, expected) in cases.drain(..) {
            p.reset();
            p.next_slice(&input);
            assert_eq!(p.end(Some(0x1b)).is_some(), expected);
        }
    }

    #[test]
    fn no_allocator() {
        let mut p = Parser::new();
        p.next_slice(b"7501;state=working:app=cargo");
        let report = match p.end(Some(0x1b)).unwrap() {
            OscCommand::ProgramStatus(Command::Report(report)) => report.clone(),
            other => panic!("unexpected command: {other:?}"),
        };
        assert_eq!(report.state, State::Working);
        assert_eq!(report.app(), Some(b"cargo".as_slice()));
    }
}
