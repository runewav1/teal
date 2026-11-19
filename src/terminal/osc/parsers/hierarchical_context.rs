//! OSC 3008: Hierarchical Context Signalling (UAPI spec).
//!
//! Specification: <https://uapi-group.org/specifications/specs/osc_context/>
//!
//! OSC 3008 allows programs to signal context changes to the terminal
//! emulator. Each context has an identifier and metadata fields. Contexts are
//! hierarchical and form a stack.
//!
//! This is a port of `src/terminal/osc/parsers/hierarchical_context.zig`.
//!
//! # Divergence from Ghostty
//!
//! [`Command`] and [`UnescapedString`] own their bytes, and the Zig
//! comptime-typed `readOption` is exposed as one typed accessor per field.

use crate::terminal::osc::{Command as OscCommand, Parser, State, parse_uint};

/// Maximum length of a context identifier (per spec).
const MAX_CONTEXT_ID_LEN: usize = 64;

/// A string from a context metadata field that may contain `\x3b` and `\x5c`
/// escape sequences.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct UnescapedString {
    pub raw: Vec<u8>,
}

impl UnescapedString {
    /// Create an iterator over the unescaped content.
    pub fn iterator(&self) -> UnescapedIterator<'_> {
        UnescapedIterator {
            raw: &self.raw,
            index: 0,
        }
    }

    /// Allocate a new string with the unescaped content.
    pub fn to_allocated(&self) -> Vec<u8> {
        self.iterator().collect()
    }

    /// Returns true if the unescaped string matches `other`.
    pub fn eql(&self, other: &[u8]) -> bool {
        let mut it = self.iterator();
        for &c in other {
            match it.next_byte() {
                Some(next) => {
                    if next != c {
                        return false;
                    }
                }
                None => return false,
            }
        }
        it.next_byte().is_none()
    }
}

impl UnescapedIterator<'_> {
    /// Return the next unescaped byte.
    pub fn next_byte(&mut self) -> Option<u8> {
        if self.index >= self.raw.len() {
            return None;
        }

        if self.raw[self.index] == b'\\' && self.index + 3 < self.raw.len() {
            if &self.raw[self.index..self.index + 4] == b"\\x3b" {
                self.index += 4;
                return Some(b';');
            }
            if &self.raw[self.index..self.index + 4] == b"\\x5c" {
                self.index += 4;
                return Some(b'\\');
            }
        }

        let c = self.raw[self.index];
        self.index += 1;
        Some(c)
    }
}

impl std::iter::Iterator for UnescapedIterator<'_> {
    type Item = u8;

    fn next(&mut self) -> Option<u8> {
        self.next_byte()
    }
}

/// An iterator that decodes `\x3b` (semicolon) and `\x5c` (backslash) escape
/// sequences. Yields one unescaped byte at a time.
#[derive(Debug, Clone)]
pub struct UnescapedIterator<'a> {
    raw: &'a [u8],
    index: usize,
}

/// A single OSC 3008 hierarchical context command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Command {
    pub action: Action,
    /// The context identifier. Must be 1-64 characters in the 32..126 byte
    /// range.
    pub id: Vec<u8>,
    /// Raw unparsed metadata fields after the context ID. Fields are
    /// semicolon-separated `key=value` pairs.
    pub metadata: Vec<u8>,
}

impl Command {
    fn read_raw(&self, key: &[u8]) -> Option<&[u8]> {
        for full in self.metadata.split(|&b| b == b';') {
            let Some(eql_idx) = full.iter().position(|&b| b == b'=') else {
                continue;
            };
            if &full[..eql_idx] == key {
                return Some(&full[eql_idx + 1..]);
            }
        }
        None
    }

    fn read_string(&self, key: &[u8]) -> Option<UnescapedString> {
        let value = self.read_raw(key)?;
        if value.is_empty() {
            return None;
        }
        Some(UnescapedString {
            raw: value.to_vec(),
        })
    }

    pub fn context_type(&self) -> Option<ContextType> {
        ContextType::parse(self.read_raw(b"type")?)
    }

    pub fn user(&self) -> Option<UnescapedString> {
        self.read_string(b"user")
    }

    pub fn hostname(&self) -> Option<UnescapedString> {
        self.read_string(b"hostname")
    }

    pub fn machineid(&self) -> Option<UnescapedString> {
        self.read_string(b"machineid")
    }

    pub fn bootid(&self) -> Option<UnescapedString> {
        self.read_string(b"bootid")
    }

    pub fn pid(&self) -> Option<u64> {
        parse_uint(self.read_raw(b"pid")?, 10)
    }

    pub fn pidfdid(&self) -> Option<u64> {
        parse_uint(self.read_raw(b"pidfdid")?, 10)
    }

    pub fn comm(&self) -> Option<UnescapedString> {
        self.read_string(b"comm")
    }

    pub fn cwd(&self) -> Option<UnescapedString> {
        self.read_string(b"cwd")
    }

    pub fn cmdline(&self) -> Option<UnescapedString> {
        self.read_string(b"cmdline")
    }

    pub fn vm(&self) -> Option<UnescapedString> {
        self.read_string(b"vm")
    }

    pub fn container(&self) -> Option<UnescapedString> {
        self.read_string(b"container")
    }

    pub fn targetuser(&self) -> Option<UnescapedString> {
        self.read_string(b"targetuser")
    }

    pub fn targethost(&self) -> Option<UnescapedString> {
        self.read_string(b"targethost")
    }

    pub fn sessionid(&self) -> Option<UnescapedString> {
        self.read_string(b"sessionid")
    }

    pub fn exit(&self) -> Option<ExitStatus> {
        ExitStatus::parse(self.read_raw(b"exit")?)
    }

    pub fn status(&self) -> Option<u64> {
        parse_uint(self.read_raw(b"status")?, 10)
    }

    pub fn signal(&self) -> Option<UnescapedString> {
        self.read_string(b"signal")
    }
}

/// The action of an OSC 3008 command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// OSC 3008;start=<id> — initiates, updates, or returns to a context.
    Start,
    /// OSC 3008;end=<id> — terminates a context.
    End,
}

/// Context types defined by the specification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContextType {
    Boot,
    Container,
    Vm,
    Elevate,
    Chpriv,
    Subcontext,
    Remote,
    Shell,
    Command,
    App,
    Service,
    Session,
}

impl ContextType {
    const ALL: [(&[u8], ContextType); 12] = [
        (b"boot", ContextType::Boot),
        (b"container", ContextType::Container),
        (b"vm", ContextType::Vm),
        (b"elevate", ContextType::Elevate),
        (b"chpriv", ContextType::Chpriv),
        (b"subcontext", ContextType::Subcontext),
        (b"remote", ContextType::Remote),
        (b"shell", ContextType::Shell),
        (b"command", ContextType::Command),
        (b"app", ContextType::App),
        (b"service", ContextType::Service),
        (b"session", ContextType::Session),
    ];

    /// Parse a context type.
    pub fn parse(value: &[u8]) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find_map(|(name, value_)| (name == value).then_some(value_))
    }
}

/// Exit status for the `exit` end-sequence field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitStatus {
    Success,
    Failure,
    Crash,
    Interrupt,
}

impl ExitStatus {
    /// Parse an exit status.
    pub fn parse(value: &[u8]) -> Option<Self> {
        match value {
            b"success" => Some(Self::Success),
            b"failure" => Some(Self::Failure),
            b"crash" => Some(Self::Crash),
            b"interrupt" => Some(Self::Interrupt),
            _ => None,
        }
    }
}

/// Parse OSC 3008: hierarchical context signalling.
pub(crate) fn parse(parser: &mut Parser) -> Option<()> {
    let data = {
        let Some(capture) = parser.capture.as_ref() else {
            parser.state = State::Invalid;
            return None;
        };
        capture.trailing().to_vec()
    };

    if data.is_empty() {
        parser.state = State::Invalid;
        return None;
    }

    let (action, prefix_len) = if data.starts_with(b"start=") {
        (Action::Start, b"start=".len())
    } else if data.starts_with(b"end=") {
        (Action::End, b"end=".len())
    } else {
        parser.state = State::Invalid;
        return None;
    };

    let rest = &data[prefix_len..];
    if rest.is_empty() {
        parser.state = State::Invalid;
        return None;
    }

    let id_end = rest.iter().position(|&b| b == b';').unwrap_or(rest.len());
    let id = &rest[..id_end];

    if id.is_empty() || id.len() > MAX_CONTEXT_ID_LEN {
        parser.state = State::Invalid;
        return None;
    }

    for &c in id {
        if !(0x20..=0x7e).contains(&c) {
            parser.state = State::Invalid;
            return None;
        }
    }

    let metadata = if id_end < rest.len() {
        rest[id_end + 1..].to_vec()
    } else {
        Vec::new()
    };

    parser.command = OscCommand::HierarchicalContext(Command {
        action,
        id: id.to_vec(),
        metadata,
    });
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(input: &[u8]) -> Parser {
        let mut p = Parser::new();
        for &ch in input {
            p.next(ch);
        }
        p
    }

    fn command(input: &[u8]) -> Command {
        match feed(input).end(None).cloned().unwrap() {
            OscCommand::HierarchicalContext(command) => command,
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn basic_start_command() {
        let cmd = command(b"3008;start=abc123");
        assert_eq!(cmd.action, Action::Start);
        assert_eq!(cmd.id, b"abc123");
        assert!(cmd.metadata.is_empty());
    }

    #[test]
    fn basic_end_command() {
        let cmd = command(b"3008;end=abc123");
        assert_eq!(cmd.action, Action::End);
        assert_eq!(cmd.id, b"abc123");
        assert!(cmd.metadata.is_empty());
    }

    #[test]
    fn start_with_metadata_fields() {
        let cmd = command(
            b"3008;start=bed86fab93af4328bbed0a1224af6d40;type=container;user=lennart;hostname=zeta",
        );
        assert_eq!(cmd.action, Action::Start);
        assert_eq!(cmd.id, b"bed86fab93af4328bbed0a1224af6d40");
        assert_eq!(cmd.context_type(), Some(ContextType::Container));
        assert!(cmd.user().unwrap().eql(b"lennart"));
        assert!(cmd.hostname().unwrap().eql(b"zeta"));
    }

    #[test]
    fn start_with_all_common_fields() {
        let cmd = command(
            b"3008;start=myctx;type=shell;user=root;hostname=myhost;machineid=3deb5353d3ba43d08201c136a47ead7b;bootid=d4a3d0fdf2e24fdea6d971ce73f4fbf2;pid=1062862;pidfdid=1063162;comm=bash",
        );
        assert_eq!(cmd.context_type(), Some(ContextType::Shell));
        assert!(cmd.user().unwrap().eql(b"root"));
        assert!(cmd.hostname().unwrap().eql(b"myhost"));
        assert!(
            cmd.machineid()
                .unwrap()
                .eql(b"3deb5353d3ba43d08201c136a47ead7b")
        );
        assert!(
            cmd.bootid()
                .unwrap()
                .eql(b"d4a3d0fdf2e24fdea6d971ce73f4fbf2")
        );
        assert_eq!(cmd.pid(), Some(1062862));
        assert_eq!(cmd.pidfdid(), Some(1063162));
        assert!(cmd.comm().unwrap().eql(b"bash"));
    }

    #[test]
    fn end_with_exit_metadata() {
        let cmd = command(b"3008;end=myctx;exit=success;status=0");
        assert_eq!(cmd.action, Action::End);
        assert_eq!(cmd.id, b"myctx");
        assert_eq!(cmd.exit(), Some(ExitStatus::Success));
        assert_eq!(cmd.status(), Some(0));
    }

    #[test]
    fn end_with_failure_exit() {
        let cmd = command(b"3008;end=myctx;exit=failure;status=1;signal=SIGKILL");
        assert_eq!(cmd.exit(), Some(ExitStatus::Failure));
        assert_eq!(cmd.status(), Some(1));
        assert!(cmd.signal().unwrap().eql(b"SIGKILL"));
    }

    #[test]
    fn numeric_fields_reject_non_digits() {
        let cmd = command(b"3008;start=myctx;pid=4_2;pidfdid=+42;status=-1");
        assert_eq!(cmd.pid(), None);
        assert_eq!(cmd.pidfdid(), None);
        assert_eq!(cmd.status(), None);
    }

    #[test]
    fn unknown_fields_are_ignored() {
        let cmd = command(b"3008;start=myctx;type=shell;unknownfield=value;user=root");
        assert_eq!(cmd.context_type(), Some(ContextType::Shell));
        assert!(cmd.user().unwrap().eql(b"root"));
    }

    #[test]
    fn missing_field_returns_null() {
        let cmd = command(b"3008;start=myctx;user=lennart");
        assert_eq!(cmd.context_type(), None);
        assert_eq!(cmd.hostname(), None);
        assert_eq!(cmd.pid(), None);
    }

    #[test]
    fn invalid_prefix() {
        assert!(feed(b"3008;bogus=abc123").end(None).is_none());
    }

    #[test]
    fn empty_data() {
        assert!(feed(b"3008;start=").end(None).is_none());
    }

    #[test]
    fn max_length_context_id() {
        let mut input = b"3008;start=".to_vec();
        input.extend_from_slice(&[b'a'; 64]);
        let cmd = command(&input);
        assert_eq!(cmd.id, vec![b'a'; 64]);
    }

    #[test]
    fn over_length_context_id() {
        let mut input = b"3008;start=".to_vec();
        input.extend_from_slice(&[b'a'; 65]);
        assert!(feed(&input).end(None).is_none());
    }

    #[test]
    fn context_type_enum_coverage() {
        let types: [(&[u8], ContextType); 12] = [
            (b"boot", ContextType::Boot),
            (b"container", ContextType::Container),
            (b"vm", ContextType::Vm),
            (b"elevate", ContextType::Elevate),
            (b"chpriv", ContextType::Chpriv),
            (b"subcontext", ContextType::Subcontext),
            (b"remote", ContextType::Remote),
            (b"shell", ContextType::Shell),
            (b"command", ContextType::Command),
            (b"app", ContextType::App),
            (b"service", ContextType::Service),
            (b"session", ContextType::Session),
        ];
        for (s, expected) in types {
            assert_eq!(ContextType::parse(s), Some(expected));
        }
        assert_eq!(ContextType::parse(b"invalid"), None);
    }

    #[test]
    fn exit_status_enum_coverage() {
        assert_eq!(ExitStatus::parse(b"success"), Some(ExitStatus::Success));
        assert_eq!(ExitStatus::parse(b"failure"), Some(ExitStatus::Failure));
        assert_eq!(ExitStatus::parse(b"crash"), Some(ExitStatus::Crash));
        assert_eq!(ExitStatus::parse(b"interrupt"), Some(ExitStatus::Interrupt));
        assert_eq!(ExitStatus::parse(b"invalid"), None);
    }

    #[test]
    fn spec_example_container_start() {
        let cmd = command(
            b"3008;start=bed86fab93af4328bbed0a1224af6d40;type=container;user=lennart;hostname=zeta;machineid=3deb5353d3ba43d08201c136a47ead7b;bootid=d4a3d0fdf2e24fdea6d971ce73f4fbf2;pid=1062862;pidfdid=1063162;comm=systemd-nspawn;container=foobar",
        );
        assert_eq!(cmd.action, Action::Start);
        assert_eq!(cmd.id, b"bed86fab93af4328bbed0a1224af6d40");
        assert_eq!(cmd.context_type(), Some(ContextType::Container));
        assert!(cmd.user().unwrap().eql(b"lennart"));
        assert!(cmd.hostname().unwrap().eql(b"zeta"));
        assert!(cmd.comm().unwrap().eql(b"systemd-nspawn"));
        assert!(cmd.container().unwrap().eql(b"foobar"));
        assert_eq!(cmd.pid(), Some(1062862));
    }

    #[test]
    fn spec_example_context_end() {
        let cmd = command(b"3008;end=bed86fab93af4328bbed0a1224af6d40");
        assert_eq!(cmd.action, Action::End);
        assert_eq!(cmd.id, b"bed86fab93af4328bbed0a1224af6d40");
    }

    #[test]
    fn cwd_and_cmdline_fields() {
        let cmd = command(b"3008;start=myctx;type=command;cwd=/home/user;cmdline=ls -la");
        assert!(cmd.cwd().unwrap().eql(b"/home/user"));
        assert!(cmd.cmdline().unwrap().eql(b"ls -la"));
    }

    #[test]
    fn start_command_with_no_fields() {
        let cmd = command(b"3008;start=simpleid");
        assert_eq!(cmd.action, Action::Start);
        assert_eq!(cmd.id, b"simpleid");
        assert_eq!(cmd.context_type(), None);
        assert_eq!(cmd.user(), None);
        assert_eq!(cmd.exit(), None);
    }

    #[test]
    fn string_unescaping() {
        let cmd =
            command(b"3008;start=myctx;cmdline=echo \\x3b \\x5c;cwd=\\x5csystem07\\x5cC$\\x5c");
        assert!(cmd.cmdline().unwrap().eql(b"echo ; \\"));
        assert!(cmd.cwd().unwrap().eql(b"\\system07\\C$\\"));
    }
}
