//! OSC 1337: iTerm2 proprietary escape codes.
//!
//! <https://iterm2.com/documentation-escape-codes.html>
//!
//! This is a port of `src/terminal/osc/parsers/iterm2.zig`.
//!
//! # Divergence from Ghostty
//!
//! Command data is owned. The case-insensitive static string map is replaced
//! by an ASCII-lowercase byte match.

use crate::terminal::osc::{Command, Parser, State, Terminator};

/// A key of the iTerm2 OSC protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Key {
    AddAnnotation,
    AddHiddenAnnotation,
    Block,
    Button,
    ClearCapturedOutput,
    ClearScrollback,
    Copy,
    CopyToClipboard,
    CurrentDir,
    CursorShape,
    Custom,
    Disinter,
    EndCopy,
    File,
    FileEnd,
    FilePart,
    HighlightCursorLine,
    MultipartFile,
    OpenUrl,
    PopKeyLabels,
    PushKeyLabels,
    RemoteHost,
    ReportCellSize,
    ReportVariable,
    RequestAttention,
    RequestUpload,
    SetBackgroundImageFile,
    SetBadgeFormat,
    SetColors,
    SetKeyLabel,
    SetMark,
    SetProfile,
    SetUserVar,
    ShellIntegrationVersion,
    StealFocus,
    UnicodeVersion,
}

/// Parse a key, ASCII case-insensitively.
fn parse_key(key_str: &[u8]) -> Option<Key> {
    let lower: Vec<u8> = key_str.iter().map(u8::to_ascii_lowercase).collect();
    Some(match lower.as_slice() {
        b"addannotation" => Key::AddAnnotation,
        b"addhiddenannotation" => Key::AddHiddenAnnotation,
        b"block" => Key::Block,
        b"button" => Key::Button,
        b"clearcapturedoutput" => Key::ClearCapturedOutput,
        b"clearscrollback" => Key::ClearScrollback,
        b"copy" => Key::Copy,
        b"copytoclipboard" => Key::CopyToClipboard,
        b"currentdir" => Key::CurrentDir,
        b"cursorshape" => Key::CursorShape,
        b"custom" => Key::Custom,
        b"disinter" => Key::Disinter,
        b"endcopy" => Key::EndCopy,
        b"file" => Key::File,
        b"fileend" => Key::FileEnd,
        b"filepart" => Key::FilePart,
        b"highlightcursorline" => Key::HighlightCursorLine,
        b"multipartfile" => Key::MultipartFile,
        b"openurl" => Key::OpenUrl,
        b"popkeylabels" => Key::PopKeyLabels,
        b"pushkeylabels" => Key::PushKeyLabels,
        b"remotehost" => Key::RemoteHost,
        b"reportcellsize" => Key::ReportCellSize,
        b"reportvariable" => Key::ReportVariable,
        b"requestattention" => Key::RequestAttention,
        b"requestupload" => Key::RequestUpload,
        b"setbackgroundimagefile" => Key::SetBackgroundImageFile,
        b"setbadgeformat" => Key::SetBadgeFormat,
        b"setcolors" => Key::SetColors,
        b"setkeylabel" => Key::SetKeyLabel,
        b"setmark" => Key::SetMark,
        b"setprofile" => Key::SetProfile,
        b"setuservar" => Key::SetUserVar,
        b"shellintegrationversion" => Key::ShellIntegrationVersion,
        b"stealfocus" => Key::StealFocus,
        b"unicodeversion" => Key::UnicodeVersion,
        _ => return None,
    })
}

/// Parse OSC 1337.
pub(crate) fn parse(parser: &mut Parser) -> Option<()> {
    debug_assert_eq!(parser.state, State::S1337);

    let data = {
        let Some(capture) = parser.capture.as_mut() else {
            parser.state = State::Invalid;
            return None;
        };
        if capture.write_byte(0).is_err() {
            parser.state = State::Invalid;
            return None;
        }
        capture.trailing().to_vec()
    };

    let (key_str, value) = match data.iter().position(|&b| b == b'=') {
        Some(index) => (&data[..index], Some(&data[index + 1..data.len() - 1])),
        None => (&data[..data.len() - 1], None),
    };

    let Some(key) = parse_key(key_str) else {
        parser.command = Command::Invalid;
        return None;
    };

    match key {
        Key::Copy => {
            let Some(mut value) = value else {
                parser.command = Command::Invalid;
                return None;
            };

            // Sending a blank entry to clear the clipboard is an OSC 52-ism,
            // make sure that is invalid here.
            if value.is_empty() {
                parser.command = Command::Invalid;
                return None;
            }

            // Base64 value must be prefixed by a colon.
            if value[0] != b':' {
                parser.command = Command::Invalid;
                return None;
            }

            value = &value[1..];

            // Sending a blank entry to clear the clipboard is an OSC 52-ism,
            // make sure that is invalid here.
            if value.is_empty() {
                parser.command = Command::Invalid;
                return None;
            }

            // Sending a '?' to query the clipboard is an OSC 52-ism, make
            // sure that is invalid here.
            if value == b"?" {
                parser.command = Command::Invalid;
                return None;
            }

            parser.command = Command::ClipboardContents {
                kind: b'c',
                data: value.to_vec(),
                terminator: Terminator::St,
            };
            Some(())
        }

        Key::CurrentDir => {
            let Some(value) = value else {
                parser.command = Command::Invalid;
                return None;
            };
            if value.is_empty() {
                parser.command = Command::Invalid;
                return None;
            }
            parser.command = Command::ReportPwd {
                value: value.to_vec(),
            };
            Some(())
        }

        Key::AddAnnotation
        | Key::AddHiddenAnnotation
        | Key::Block
        | Key::Button
        | Key::ClearCapturedOutput
        | Key::ClearScrollback
        | Key::CopyToClipboard
        | Key::CursorShape
        | Key::Custom
        | Key::Disinter
        | Key::EndCopy
        | Key::File
        | Key::FileEnd
        | Key::FilePart
        | Key::HighlightCursorLine
        | Key::MultipartFile
        | Key::OpenUrl
        | Key::PopKeyLabels
        | Key::PushKeyLabels
        | Key::RemoteHost
        | Key::ReportCellSize
        | Key::ReportVariable
        | Key::RequestAttention
        | Key::RequestUpload
        | Key::SetBackgroundImageFile
        | Key::SetBadgeFormat
        | Key::SetColors
        | Key::SetKeyLabel
        | Key::SetMark
        | Key::SetProfile
        | Key::SetUserVar
        | Key::ShellIntegrationVersion
        | Key::StealFocus
        | Key::UnicodeVersion => {
            parser.command = Command::Invalid;
            None
        }
    }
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

    fn expected_none(input: &[u8]) {
        assert!(feed(input).end(Some(0x1b)).is_none(), "input: {:?}", input);
    }

    fn expected_pwd(input: &[u8], expected: &[u8]) {
        match feed(input).end(Some(0x1b)).cloned().unwrap() {
            Command::ReportPwd { value } => assert_eq!(value, expected),
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn valid_unimplemented_key_with_no_value() {
        expected_none(b"1337;SetBadgeFormat");
    }

    #[test]
    fn valid_unimplemented_key_with_empty_value() {
        expected_none(b"1337;SetBadgeFormat=");
    }

    #[test]
    fn valid_unimplemented_key_with_non_empty_value() {
        expected_none(b"1337;SetBadgeFormat=abc123");
    }

    #[test]
    fn valid_key_lower_case_with_no_value() {
        expected_none(b"1337;setbadgeformat");
    }

    #[test]
    fn valid_key_lower_case_with_empty_value() {
        expected_none(b"1337;setbadgeformat=");
    }

    #[test]
    fn valid_key_lower_case_with_non_empty_value() {
        expected_none(b"1337;setbadgeformat=abc123");
    }

    #[test]
    fn invalid_key_with_no_value() {
        expected_none(b"1337;BobrKurwa");
    }

    #[test]
    fn invalid_key_with_empty_value() {
        expected_none(b"1337;BobrKurwa=");
    }

    #[test]
    fn invalid_key_with_non_empty_value() {
        expected_none(b"1337;BobrKurwa=abc123");
    }

    #[test]
    fn copy_with_no_value() {
        expected_none(b"1337;Copy");
    }

    #[test]
    fn copy_with_empty_value() {
        expected_none(b"1337;Copy=");
    }

    #[test]
    fn copy_with_only_prefix_colon() {
        expected_none(b"1337;Copy=:");
    }

    #[test]
    fn copy_with_question_mark() {
        expected_none(b"1337;Copy=:?");
    }

    #[test]
    fn copy_not_prefixed_with_colon() {
        expected_none(b"1337;Copy=YWJjMTIz");
    }

    #[test]
    fn copy_with_valid_base64() {
        match feed(b"1337;Copy=:YWJjMTIz")
            .end(Some(0x1b))
            .cloned()
            .unwrap()
        {
            Command::ClipboardContents {
                kind,
                data,
                terminator,
            } => {
                assert_eq!(kind, b'c');
                assert_eq!(data, b"YWJjMTIz");
                assert_eq!(terminator, Terminator::St);
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn current_dir_with_no_value() {
        expected_none(b"1337;CurrentDir");
    }

    #[test]
    fn current_dir_with_empty_value() {
        expected_none(b"1337;CurrentDir=");
    }

    #[test]
    fn current_dir_with_non_empty_value() {
        expected_pwd(b"1337;CurrentDir=abc123", b"abc123");
    }
}
