//! OSC 133: semantic prompts.
//!
//! <https://gitlab.freedesktop.org/Per_Bothner/specifications/blob/master/proposals/semantic-prompts.md>
//!
//! This is a port of `src/terminal/osc/parsers/semantic_prompt.zig`.
//!
//! # Divergence from Ghostty
//!
//! [`Command`] owns its options string with a [`Vec`], and command-line
//! decoding returns an owned [`Vec`] instead of writing to a Zig
//! `std.Io.Writer`. The two string decoders from `src/os/string_encoding.zig`
//! are implemented locally because that module is outside the OSC port.

use crate::terminal::osc::{Command as OscCommand, Parser, State, parse_int};

/// A single semantic prompt command.
///
/// Technically according to the spec, not all commands have options, but it is
/// easier to be "liberal in what we accept" here since all except one do and
/// the spec also says to ignore unknown options.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Command {
    pub action: Action,
    pub options_unvalidated: Vec<u8>,
}

impl Command {
    /// Initialize a command with no options.
    pub const fn new(action: Action) -> Self {
        Self {
            action,
            options_unvalidated: Vec::new(),
        }
    }

    /// Read the `aid` option.
    pub fn aid(&self) -> Option<&[u8]> {
        read_aid(&self.options_unvalidated)
    }

    /// Read the `cl` option.
    pub fn cl(&self) -> Option<Click> {
        read_cl(&self.options_unvalidated)
    }

    /// Read the `k` option.
    pub fn prompt_kind(&self) -> Option<PromptKind> {
        read_prompt_kind(&self.options_unvalidated)
    }

    /// Read the `err` option.
    pub fn err(&self) -> Option<&[u8]> {
        read_err(&self.options_unvalidated)
    }

    /// Read the `redraw` option.
    pub fn redraw(&self) -> Option<Redraw> {
        read_redraw(&self.options_unvalidated)
    }

    /// Read the `special_key` option.
    pub fn special_key(&self) -> Option<bool> {
        read_special_key(&self.options_unvalidated)
    }

    /// Read the `click_events` option.
    pub fn click_events(&self) -> Option<ClickEvents> {
        read_click_events(&self.options_unvalidated)
    }

    /// Read the raw `cmdline` option.
    pub fn cmdline(&self) -> Option<&[u8]> {
        read_cmdline(&self.options_unvalidated)
    }

    /// Read the raw `cmdline_url` option.
    pub fn cmdline_url(&self) -> Option<&[u8]> {
        read_cmdline_url(&self.options_unvalidated)
    }

    /// Read the `exit_code` option.
    pub fn exit_code(&self) -> Option<i32> {
        read_exit_code(&self.options_unvalidated)
    }

    /// Write the decoded command line (if any) to a new buffer.
    ///
    /// If an error is returned, no output is returned at all.
    pub fn write_command_line(&self) -> Result<Vec<u8>, DecodeError> {
        if let Some(command_line) = self.cmdline() {
            return printf_q_decode(command_line);
        }
        if let Some(command_line) = self.cmdline_url() {
            return url_percent_decode(command_line);
        }
        Ok(Vec::new())
    }
}

/// The action of a semantic prompt command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// 'L'
    FreshLine,
    /// 'A'
    FreshLineNewPrompt,
    /// 'N'
    NewCommand,
    /// 'P'
    PromptStart,
    /// 'B'
    EndPromptStartInput,
    /// 'I'
    EndPromptStartInputTerminateEol,
    /// 'C'
    EndInputStartOutput,
    /// 'D'
    EndCommand,
}

/// The `cl` option, which specifies what kind of cursor key sequences are
/// handled by the application for click-to-move-cursor functionality.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Click {
    /// Allows motion within a single input line.
    Line,
    /// Allows movement between different lines using left/right sequences.
    Multiple,
    /// Like `Multiple` but cursor up/down should be used.
    ConservativeVertical,
    /// Like `ConservativeVertical` with smart vertical movement.
    SmartVertical,
}

fn parse_click(value: &[u8]) -> Option<Click> {
    if value.len() == 1 {
        match value[0] {
            b'm' => Some(Click::Multiple),
            b'v' => Some(Click::ConservativeVertical),
            b'w' => Some(Click::SmartVertical),
            _ => None,
        }
    } else if value == b"line" {
        Some(Click::Line)
    } else {
        None
    }
}

/// The prompt kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptKind {
    Initial,
    Right,
    Continuation,
    Secondary,
}

impl PromptKind {
    const fn init(c: u8) -> Option<Self> {
        match c {
            b'i' => Some(Self::Initial),
            b'r' => Some(Self::Right),
            b'c' => Some(Self::Continuation),
            b's' => Some(Self::Secondary),
            _ => None,
        }
    }
}

/// The values for the `redraw` extension to OSC 133.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Redraw {
    /// The shell supports redrawing the full prompt and all continuations.
    True,
    /// The shell does NOT support redrawing.
    False,
    /// The shell supports redrawing only the LAST line of the prompt.
    Last,
}

/// The `click_events` option value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClickEvents {
    /// Sends a click event with the absolute coordinates of the click.
    Absolute,
    /// Sends a click event with coordinates relative to the prompt area.
    Relative,
}

/// Errors decoding a command line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DecodeError;

/// Locate the value of `key` in a raw OSC 133 options string.
fn find_value<'a>(raw: &'a [u8], key: &[u8]) -> Option<&'a [u8]> {
    let mut remaining = raw;
    while !remaining.is_empty() {
        let len = remaining
            .iter()
            .position(|&b| b == b';')
            .unwrap_or(remaining.len());
        let full = &remaining[..len];
        if let Some(eql_idx) = full.iter().position(|&b| b == b'=')
            && &full[..eql_idx] == key
        {
            return Some(&full[eql_idx + 1..]);
        }
        if len < remaining.len() {
            remaining = &remaining[len + 1..];
            continue;
        }
        break;
    }
    None
}

fn read_aid(raw: &[u8]) -> Option<&[u8]> {
    find_value(raw, b"aid")
}

fn read_cl(raw: &[u8]) -> Option<Click> {
    parse_click(find_value(raw, b"cl")?)
}

fn read_prompt_kind(raw: &[u8]) -> Option<PromptKind> {
    let value = find_value(raw, b"k")?;
    if value.len() == 1 {
        PromptKind::init(value[0])
    } else {
        None
    }
}

fn read_err(raw: &[u8]) -> Option<&[u8]> {
    find_value(raw, b"err")
}

fn read_redraw(raw: &[u8]) -> Option<Redraw> {
    match find_value(raw, b"redraw")? {
        b"0" => Some(Redraw::False),
        b"1" => Some(Redraw::True),
        b"last" => Some(Redraw::Last),
        _ => None,
    }
}

fn read_special_key(raw: &[u8]) -> Option<bool> {
    match find_value(raw, b"special_key")? {
        b"0" => Some(false),
        b"1" => Some(true),
        _ => None,
    }
}

fn read_click_events(raw: &[u8]) -> Option<ClickEvents> {
    match find_value(raw, b"click_events")? {
        b"1" => Some(ClickEvents::Absolute),
        b"2" => Some(ClickEvents::Relative),
        _ => None,
    }
}

fn read_cmdline(raw: &[u8]) -> Option<&[u8]> {
    find_value(raw, b"cmdline")
}

fn read_cmdline_url(raw: &[u8]) -> Option<&[u8]> {
    find_value(raw, b"cmdline_url")
}

fn read_exit_code(raw: &[u8]) -> Option<i32> {
    let len = raw.iter().position(|&b| b == b';').unwrap_or(raw.len());
    let value = parse_int(&raw[..len], 10)?;
    i32::try_from(value).ok()
}

/// Parse OSC 133, semantic prompts.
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

    let action = match data[0] {
        b'A' => Action::FreshLineNewPrompt,
        b'B' => Action::EndPromptStartInput,
        b'I' => Action::EndPromptStartInputTerminateEol,
        b'C' => Action::EndInputStartOutput,
        b'D' => Action::EndCommand,
        b'L' => {
            if data.len() > 1 {
                parser.state = State::Invalid;
                return None;
            }
            parser.command = OscCommand::SemanticPrompt(Command::new(Action::FreshLine));
            return Some(());
        }
        b'N' => Action::NewCommand,
        b'P' => Action::PromptStart,
        _ => {
            parser.state = State::Invalid;
            return None;
        }
    };

    if data.len() > 1 && data[1] != b';' {
        parser.state = State::Invalid;
        return None;
    }

    let mut command = Command::new(action);
    if data.len() > 1 {
        command.options_unvalidated = data[2..].to_vec();
    }
    parser.command = OscCommand::SemanticPrompt(command);
    Some(())
}

/// Decode data encoded the way `bash`'s `printf %q` encodes a string.
fn printf_q_decode(buf: &[u8]) -> Result<Vec<u8>, DecodeError> {
    let data: &[u8] = if let Some(rest) = buf.strip_prefix(b"$'") {
        if buf.len() < 3 || !buf.ends_with(b"'") {
            return Err(DecodeError);
        }
        &rest[..rest.len() - 1]
    } else if let Some(rest) = buf.strip_prefix(b"'") {
        if buf.len() < 2 || !buf.ends_with(b"'") {
            return Err(DecodeError);
        }
        &rest[..rest.len() - 1]
    } else {
        buf
    };

    let mut out = Vec::with_capacity(data.len());
    let mut src = 0;
    while src < data.len() {
        match data[src] {
            b'\\' => {
                if src + 1 >= data.len() {
                    return Err(DecodeError);
                }
                let byte = match data[src + 1] {
                    b' ' => b' ',
                    b'\\' => b'\\',
                    b'"' => b'"',
                    b'\'' => b'\'',
                    b'$' => b'$',
                    b'e' => 0x1b,
                    b'n' => b'\n',
                    b'r' => b'\r',
                    b't' => b'\t',
                    b'v' => 0x0b,
                    _ => return Err(DecodeError),
                };
                out.push(byte);
                src += 2;
            }
            byte => {
                out.push(byte);
                src += 1;
            }
        }
    }
    Ok(out)
}

/// Decode data that has been URL percent encoded.
fn url_percent_decode(buf: &[u8]) -> Result<Vec<u8>, DecodeError> {
    fn hex(c: u8) -> u8 {
        match c {
            b'0'..=b'9' => c - b'0',
            b'a'..=b'f' => c - b'a' + 10,
            b'A'..=b'F' => c - b'A' + 10,
            _ => unreachable!(),
        }
    }

    let mut out = Vec::with_capacity(buf.len());
    let mut src = 0;
    while src < buf.len() {
        match buf[src] {
            b'%' => {
                if src + 2 >= buf.len() {
                    return Err(DecodeError);
                }
                match buf[src + 1] {
                    b'0'..=b'9' | b'a'..=b'f' | b'A'..=b'F' => match buf[src + 2] {
                        b'0'..=b'9' | b'a'..=b'f' | b'A'..=b'F' => {
                            out.push(hex(buf[src + 1]) << 4 | hex(buf[src + 2]));
                            src += 3;
                        }
                        _ => return Err(DecodeError),
                    },
                    _ => return Err(DecodeError),
                }
            }
            byte => {
                out.push(byte);
                src += 1;
            }
        }
    }
    Ok(out)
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
        let mut p = feed(input);
        match p.end(None).cloned().unwrap() {
            OscCommand::SemanticPrompt(command) => command,
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn end_input_start_output() {
        let cmd = command(b"133;C");
        assert_eq!(cmd.action, Action::EndInputStartOutput);
        assert_eq!(cmd.aid(), None);
        assert_eq!(cmd.cl(), None);
    }

    #[test]
    fn end_input_start_output_extra_contents() {
        assert!(feed(b"133;Cextra").end(None).is_none());
    }

    #[test]
    fn end_input_start_output_with_options() {
        let cmd = command(b"133;C;aid=foo");
        assert_eq!(cmd.action, Action::EndInputStartOutput);
        assert_eq!(cmd.aid().unwrap(), b"foo");
    }

    #[test]
    fn end_input_start_output_with_cmdline() {
        let cmd = command(b"133;C;cmdline=echo bobr kurwa");
        assert_eq!(cmd.action, Action::EndInputStartOutput);
        assert_eq!(cmd.write_command_line().unwrap(), b"echo bobr kurwa");
    }

    #[test]
    fn end_input_start_output_with_cmdline_3() {
        let cmd = command(b"133;C;cmdline=echo bobr\\nkurwa");
        assert_eq!(cmd.write_command_line().unwrap(), b"echo bobr\nkurwa");
    }

    #[test]
    fn end_input_start_output_with_cmdline_4() {
        let cmd = command(b"133;C;cmdline=$'echo bobr kurwa'");
        assert_eq!(cmd.action, Action::EndInputStartOutput);
        assert_eq!(cmd.write_command_line().unwrap(), b"echo bobr kurwa");
    }

    #[test]
    fn end_input_start_output_with_cmdline_5() {
        let cmd = command(b"133;C;cmdline='echo bobr kurwa'");
        assert_eq!(cmd.write_command_line().unwrap(), b"echo bobr kurwa");
    }

    #[test]
    fn end_input_start_output_with_cmdline_6() {
        let cmd = command(b"133;C;cmdline='echo bobr kurwa");
        assert_eq!(cmd.action, Action::EndInputStartOutput);
        assert_eq!(cmd.write_command_line(), Err(DecodeError));
    }

    #[test]
    fn end_input_start_output_with_cmdline_7() {
        let cmd = command(b"133;C;cmdline=$'echo bobr kurwa");
        assert_eq!(cmd.write_command_line(), Err(DecodeError));
    }

    #[test]
    fn end_input_start_output_with_cmdline_8() {
        let cmd = command(b"133;C;cmdline=$'");
        assert_eq!(cmd.write_command_line(), Err(DecodeError));
    }

    #[test]
    fn end_input_start_output_with_cmdline_9() {
        let cmd = command(b"133;C;cmdline=");
        assert_eq!(cmd.write_command_line().unwrap(), b"");
    }

    #[test]
    fn end_input_start_output_with_cmdline_url_1() {
        let cmd = command(b"133;C;cmdline_url=echo bobr kurwa");
        assert_eq!(cmd.write_command_line().unwrap(), b"echo bobr kurwa");
    }

    #[test]
    fn end_input_start_output_with_cmdline_url_2() {
        let cmd = command(b"133;C;cmdline_url=echo bobr%20kurwa");
        assert_eq!(cmd.write_command_line().unwrap(), b"echo bobr kurwa");
    }

    #[test]
    fn end_input_start_output_with_cmdline_url_3() {
        let cmd = command(b"133;C;cmdline_url=echo bobr%3bkurwa");
        assert_eq!(cmd.write_command_line().unwrap(), b"echo bobr;kurwa");
    }

    #[test]
    fn end_input_start_output_with_cmdline_url_4() {
        let cmd = command(b"133;C;cmdline_url=echo bobr%3kurwa");
        assert_eq!(cmd.write_command_line(), Err(DecodeError));
    }

    #[test]
    fn end_input_start_output_with_cmdline_url_5() {
        let cmd = command(b"133;C;cmdline_url=echo bobr%kurwa");
        assert_eq!(cmd.write_command_line(), Err(DecodeError));
    }

    #[test]
    fn end_input_start_output_with_cmdline_url_6() {
        let cmd = command(b"133;C;cmdline_url=echo bobr kurwa%20");
        assert_eq!(cmd.write_command_line().unwrap(), b"echo bobr kurwa ");
    }

    #[test]
    fn end_input_start_output_with_cmdline_url_7() {
        let cmd = command(b"133;C;cmdline_url=echo bobr kurwa%2");
        assert_eq!(cmd.write_command_line(), Err(DecodeError));
    }

    #[test]
    fn end_input_start_output_with_cmdline_url_8() {
        let cmd = command(b"133;C;cmdline_url=echo bobr kurwa%");
        assert_eq!(cmd.write_command_line(), Err(DecodeError));
    }

    #[test]
    fn fresh_line() {
        let cmd = command(b"133;L");
        assert_eq!(cmd.action, Action::FreshLine);
    }

    #[test]
    fn fresh_line_extra_contents() {
        assert!(feed(b"133;Lol").end(None).is_none());
        assert!(feed(b"133;L;aid=foo").end(None).is_none());
    }

    #[test]
    fn fresh_line_new_prompt() {
        let cmd = command(b"133;A");
        assert_eq!(cmd.action, Action::FreshLineNewPrompt);
        assert_eq!(cmd.aid(), None);
        assert_eq!(cmd.cl(), None);
    }

    #[test]
    fn fresh_line_new_prompt_with_aid() {
        let cmd = command(b"133;A;aid=14");
        assert_eq!(cmd.aid().unwrap(), b"14");
    }

    #[test]
    fn fresh_line_new_prompt_with_equals_in_aid() {
        let cmd = command(b"133;A;aid=a=b");
        assert_eq!(cmd.aid().unwrap(), b"a=b");
    }

    #[test]
    fn fresh_line_new_prompt_with_cl_line() {
        let cmd = command(b"133;A;cl=line");
        assert_eq!(cmd.cl(), Some(Click::Line));
    }

    #[test]
    fn fresh_line_new_prompt_with_cl_m() {
        let cmd = command(b"133;A;cl=m");
        assert_eq!(cmd.cl(), Some(Click::Multiple));
    }

    #[test]
    fn fresh_line_new_prompt_with_invalid_cl() {
        let cmd = command(b"133;A;cl=invalid");
        assert_eq!(cmd.cl(), None);
    }

    #[test]
    fn fresh_line_new_prompt_with_trailing_semicolon() {
        let cmd = command(b"133;A;");
        assert_eq!(cmd.action, Action::FreshLineNewPrompt);
    }

    #[test]
    fn fresh_line_new_prompt_with_bare_key() {
        let cmd = command(b"133;A;barekey");
        assert_eq!(cmd.aid(), None);
        assert_eq!(cmd.cl(), None);
    }

    #[test]
    fn fresh_line_new_prompt_with_multiple_options() {
        let cmd = command(b"133;A;aid=foo;cl=line");
        assert_eq!(cmd.aid().unwrap(), b"foo");
        assert_eq!(cmd.cl(), Some(Click::Line));
    }

    #[test]
    fn fresh_line_new_prompt_default_redraw() {
        let cmd = command(b"133;A");
        assert_eq!(cmd.redraw(), None);
    }

    #[test]
    fn fresh_line_new_prompt_with_redraw_0() {
        assert_eq!(command(b"133;A;redraw=0").redraw(), Some(Redraw::False));
    }

    #[test]
    fn fresh_line_new_prompt_with_redraw_1() {
        assert_eq!(command(b"133;A;redraw=1").redraw(), Some(Redraw::True));
    }

    #[test]
    fn fresh_line_new_prompt_with_invalid_redraw() {
        assert_eq!(command(b"133;A;redraw=x").redraw(), None);
    }

    #[test]
    fn prompt_start() {
        let cmd = command(b"133;P");
        assert_eq!(cmd.action, Action::PromptStart);
        assert_eq!(cmd.prompt_kind(), None);
    }

    #[test]
    fn prompt_start_with_k_i() {
        assert_eq!(
            command(b"133;P;k=i").prompt_kind(),
            Some(PromptKind::Initial)
        );
    }

    #[test]
    fn prompt_start_with_k_r() {
        assert_eq!(command(b"133;P;k=r").prompt_kind(), Some(PromptKind::Right));
    }

    #[test]
    fn prompt_start_with_k_c() {
        assert_eq!(
            command(b"133;P;k=c").prompt_kind(),
            Some(PromptKind::Continuation)
        );
    }

    #[test]
    fn prompt_start_with_k_s() {
        assert_eq!(
            command(b"133;P;k=s").prompt_kind(),
            Some(PromptKind::Secondary)
        );
    }

    #[test]
    fn prompt_start_with_invalid_k() {
        assert_eq!(command(b"133;P;k=x").prompt_kind(), None);
    }

    #[test]
    fn prompt_start_extra_contents() {
        assert!(feed(b"133;Pextra").end(None).is_none());
    }

    #[test]
    fn new_command() {
        let cmd = command(b"133;N");
        assert_eq!(cmd.action, Action::NewCommand);
        assert_eq!(cmd.aid(), None);
        assert_eq!(cmd.cl(), None);
    }

    #[test]
    fn new_command_with_aid() {
        assert_eq!(command(b"133;N;aid=foo").aid().unwrap(), b"foo");
    }

    #[test]
    fn new_command_with_cl_line() {
        assert_eq!(command(b"133;N;cl=line").cl(), Some(Click::Line));
    }

    #[test]
    fn new_command_with_multiple_options() {
        let cmd = command(b"133;N;aid=foo;cl=line");
        assert_eq!(cmd.aid().unwrap(), b"foo");
        assert_eq!(cmd.cl(), Some(Click::Line));
    }

    #[test]
    fn new_command_extra_contents() {
        assert!(feed(b"133;Nextra").end(None).is_none());
    }

    #[test]
    fn end_prompt_start_input() {
        assert_eq!(command(b"133;B").action, Action::EndPromptStartInput);
    }

    #[test]
    fn end_prompt_start_input_extra_contents() {
        assert!(feed(b"133;Bextra").end(None).is_none());
    }

    #[test]
    fn end_prompt_start_input_with_options() {
        let cmd = command(b"133;B;aid=foo");
        assert_eq!(cmd.action, Action::EndPromptStartInput);
        assert_eq!(cmd.aid().unwrap(), b"foo");
    }

    #[test]
    fn end_prompt_start_input_terminate_eol() {
        assert_eq!(
            command(b"133;I").action,
            Action::EndPromptStartInputTerminateEol
        );
    }

    #[test]
    fn end_prompt_start_input_terminate_eol_extra_contents() {
        assert!(feed(b"133;Iextra").end(None).is_none());
    }

    #[test]
    fn end_prompt_start_input_terminate_eol_with_options() {
        let cmd = command(b"133;I;aid=foo");
        assert_eq!(cmd.action, Action::EndPromptStartInputTerminateEol);
        assert_eq!(cmd.aid().unwrap(), b"foo");
    }

    #[test]
    fn end_command() {
        let cmd = command(b"133;D");
        assert_eq!(cmd.action, Action::EndCommand);
        assert_eq!(cmd.exit_code(), None);
        assert_eq!(cmd.aid(), None);
        assert_eq!(cmd.err(), None);
    }

    #[test]
    fn end_command_extra_contents() {
        assert!(feed(b"133;Dextra").end(None).is_none());
    }

    #[test]
    fn end_command_with_exit_code_0() {
        let cmd = command(b"133;D;0");
        assert_eq!(cmd.action, Action::EndCommand);
        assert_eq!(cmd.exit_code(), Some(0));
    }

    #[test]
    fn end_command_with_exit_code_and_aid() {
        let cmd = command(b"133;D;12;aid=foo");
        assert_eq!(cmd.action, Action::EndCommand);
        assert_eq!(cmd.aid().unwrap(), b"foo");
        assert_eq!(cmd.exit_code(), Some(12));
    }

    #[test]
    fn option_read_aid() {
        assert_eq!(read_aid(b"aid=test123").unwrap(), b"test123");
        assert_eq!(read_aid(b"cl=line;aid=myaid;k=i").unwrap(), b"myaid");
        assert_eq!(read_aid(b"cl=line;k=i"), None);
        assert_eq!(read_aid(b"aid=").unwrap(), b"");
        assert_eq!(read_aid(b"k=i;aid=last").unwrap(), b"last");
        assert_eq!(read_aid(b"aid=first;k=i").unwrap(), b"first");
        assert_eq!(read_aid(b""), None);
        assert_eq!(read_aid(b"aid"), None);
        assert_eq!(read_aid(b";;aid=value;;").unwrap(), b"value");
    }

    #[test]
    fn option_read_cl() {
        assert_eq!(read_cl(b"cl=line"), Some(Click::Line));
        assert_eq!(read_cl(b"cl=m"), Some(Click::Multiple));
        assert_eq!(read_cl(b"cl=v"), Some(Click::ConservativeVertical));
        assert_eq!(read_cl(b"cl=w"), Some(Click::SmartVertical));
        assert_eq!(read_cl(b"cl=invalid"), None);
        assert_eq!(read_cl(b"aid=foo"), None);
    }

    #[test]
    fn option_read_prompt_kind() {
        assert_eq!(read_prompt_kind(b"k=i"), Some(PromptKind::Initial));
        assert_eq!(read_prompt_kind(b"k=r"), Some(PromptKind::Right));
        assert_eq!(read_prompt_kind(b"k=c"), Some(PromptKind::Continuation));
        assert_eq!(read_prompt_kind(b"k=s"), Some(PromptKind::Secondary));
        assert_eq!(read_prompt_kind(b"k=x"), None);
        assert_eq!(read_prompt_kind(b"k=ii"), None);
        assert_eq!(read_prompt_kind(b"k="), None);
    }

    #[test]
    fn option_read_err() {
        assert_eq!(read_err(b"err=some_error").unwrap(), b"some_error");
        assert_eq!(read_err(b"aid=foo"), None);
    }

    #[test]
    fn option_read_redraw() {
        assert_eq!(read_redraw(b"redraw=1"), Some(Redraw::True));
        assert_eq!(read_redraw(b"redraw=0"), Some(Redraw::False));
        assert_eq!(read_redraw(b"redraw=last"), Some(Redraw::Last));
        assert_eq!(read_redraw(b"redraw=2"), None);
        assert_eq!(read_redraw(b"redraw=10"), None);
        assert_eq!(read_redraw(b"redraw="), None);
    }

    #[test]
    fn option_read_special_key() {
        assert_eq!(read_special_key(b"special_key=1"), Some(true));
        assert_eq!(read_special_key(b"special_key=0"), Some(false));
        assert_eq!(read_special_key(b"special_key=x"), None);
    }

    #[test]
    fn option_read_click_events() {
        assert_eq!(read_click_events(b"click_events=yes"), None);
        assert_eq!(read_click_events(b"click_events=0"), None);
        assert_eq!(
            read_click_events(b"click_events=1"),
            Some(ClickEvents::Absolute)
        );
        assert_eq!(
            read_click_events(b"click_events=2"),
            Some(ClickEvents::Relative)
        );
    }

    #[test]
    fn option_read_exit_code() {
        assert_eq!(read_exit_code(b"42"), Some(42));
        assert_eq!(read_exit_code(b"0"), Some(0));
        assert_eq!(read_exit_code(b"-1"), Some(-1));
        assert_eq!(read_exit_code(b"abc"), None);
        assert_eq!(read_exit_code(b"127;aid=foo"), Some(127));
    }

    #[test]
    fn exit_codes_reject_digit_separators() {
        let cmd = command(b"133;D;-4_2;aid=foo");
        assert_eq!(cmd.exit_code(), None);
    }
}
