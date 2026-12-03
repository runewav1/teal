//! OSC 9: iTerm2 notifications and ConEmu extensions.
//!
//! This is a port of `src/terminal/osc/parsers/osc9.zig`.
//!
//! # Divergence from Ghostty
//!
//! Command data is owned instead of borrowed from the parser buffer.

use crate::terminal::osc::semantic_prompt::{Action, Command as SemanticPrompt};
use crate::terminal::osc::{Command, Parser, ProgressReport, State, parse_uint};

/// Parse OSC 9, which could be an iTerm2 notification or a ConEmu extension.
pub(crate) fn parse(parser: &mut Parser) -> Option<()> {
    let data = {
        let Some(capture) = parser.capture.as_ref() else {
            parser.state = State::Invalid;
            return None;
        };
        capture.trailing().to_vec()
    };

    // Check first to see if this is a ConEmu OSC.
    // https://conemu.github.io/en/AnsiEscapeCodes.html#ConEmu_specific_OSC
    'conemu: {
        if data.is_empty() {
            break 'conemu;
        }
        match data[0] {
            // Check for OSC 9;1 9;10 9;11 9;12
            b'1' => {
                if data.len() < 2 {
                    break 'conemu;
                }
                match data[1] {
                    // OSC 9;1 sleep
                    b';' => {
                        let duration_ms = parse_uint(&data[2..], 10)
                            .and_then(|n| u16::try_from(n).ok())
                            .map(|n| n.min(10_000))
                            .unwrap_or(100);
                        parser.command = Command::ConemuSleep { duration_ms };
                        return Some(());
                    }
                    // OSC 9;10 xterm keyboard and output emulation
                    b'0' => {
                        if data.len() == 2 {
                            parser.command = Command::ConemuXtermEmulation {
                                keyboard: Some(true),
                                output: Some(true),
                            };
                            return Some(());
                        }
                        if data.len() < 4 {
                            break 'conemu;
                        }
                        if data[2] != b';' {
                            break 'conemu;
                        }
                        let (keyboard, output) = match data[3] {
                            b'0' => (Some(false), Some(false)),
                            b'1' => (Some(true), Some(true)),
                            b'2' => (None, Some(false)),
                            b'3' => (None, Some(true)),
                            _ => break 'conemu,
                        };
                        parser.command = Command::ConemuXtermEmulation { keyboard, output };
                        return Some(());
                    }
                    // OSC 9;11 comment
                    b'1' => {
                        if data.len() < 3 {
                            break 'conemu;
                        }
                        if data[2] != b';' {
                            break 'conemu;
                        }
                        let data = append_nul(parser)?;
                        parser.command = Command::ConemuComment(data[3..data.len() - 1].to_vec());
                        return Some(());
                    }
                    // OSC 9;12 mark prompt start
                    b'2' => {
                        parser.command = Command::SemanticPrompt(SemanticPrompt::new(
                            Action::FreshLineNewPrompt,
                        ));
                        return Some(());
                    }
                    _ => break 'conemu,
                }
            }
            // OSC 9;2 show message box
            b'2' => {
                if data.len() < 2 {
                    break 'conemu;
                }
                if data[1] != b';' {
                    break 'conemu;
                }
                let data = append_nul(parser)?;
                parser.command = Command::ConemuShowMessageBox(data[2..data.len() - 1].to_vec());
                return Some(());
            }
            // OSC 9;3 change tab title
            b'3' => {
                if data.len() < 2 {
                    break 'conemu;
                }
                if data[1] != b';' {
                    break 'conemu;
                }
                if data.len() == 2 {
                    parser.command = Command::ConemuChangeTabTitle(
                        crate::terminal::osc::ConemuChangeTabTitle::Reset,
                    );
                    return Some(());
                }
                let data = append_nul(parser)?;
                parser.command = Command::ConemuChangeTabTitle(
                    crate::terminal::osc::ConemuChangeTabTitle::Value(
                        data[2..data.len() - 1].to_vec(),
                    ),
                );
                return Some(());
            }
            // OSC 9;4 progress report
            b'4' => {
                if data.len() < 2 {
                    break 'conemu;
                }
                if data[1] != b';' {
                    break 'conemu;
                }
                if data.len() < 3 {
                    break 'conemu;
                }
                let state = match data[2] {
                    b'0' => crate::terminal::osc::ProgressState::Remove,
                    b'1' => crate::terminal::osc::ProgressState::Set,
                    b'2' => crate::terminal::osc::ProgressState::Error,
                    b'3' => crate::terminal::osc::ProgressState::Indeterminate,
                    b'4' => crate::terminal::osc::ProgressState::Pause,
                    _ => break 'conemu,
                };
                let progress = if matches!(
                    state,
                    crate::terminal::osc::ProgressState::Set
                        | crate::terminal::osc::ProgressState::Error
                        | crate::terminal::osc::ProgressState::Pause
                ) && data.len() >= 4
                    && data[3] == b';'
                {
                    parse_uint(&data[4..], 10).map(|n| n.min(100) as u8)
                } else {
                    None
                };
                parser.command = Command::ConemuProgressReport(ProgressReport { state, progress });
                return Some(());
            }
            // OSC 9;5 wait for input
            b'5' => {
                parser.command = Command::ConemuWaitInput;
                return Some(());
            }
            // OSC 9;6 guimacro
            b'6' => {
                if data.len() < 2 {
                    break 'conemu;
                }
                if data[1] != b';' {
                    break 'conemu;
                }
                let data = append_nul(parser)?;
                parser.command = Command::ConemuGuimacro(data[2..data.len() - 1].to_vec());
                return Some(());
            }
            // OSC 9;7 run process
            b'7' => {
                if data.len() < 2 {
                    break 'conemu;
                }
                if data[1] != b';' {
                    break 'conemu;
                }
                let data = append_nul(parser)?;
                parser.command = Command::ConemuRunProcess(data[2..data.len() - 1].to_vec());
                return Some(());
            }
            // OSC 9;8 output environment variable
            b'8' => {
                if data.len() < 2 {
                    break 'conemu;
                }
                if data[1] != b';' {
                    break 'conemu;
                }
                let data = append_nul(parser)?;
                parser.command =
                    Command::ConemuOutputEnvironmentVariable(data[2..data.len() - 1].to_vec());
                return Some(());
            }
            // OSC 9;9 current working directory
            b'9' => {
                if data.len() < 2 {
                    break 'conemu;
                }
                if data[1] != b';' {
                    break 'conemu;
                }
                let data = append_nul(parser)?;
                parser.command = Command::ReportPwd {
                    value: data[2..data.len() - 1].to_vec(),
                };
                return Some(());
            }
            _ => break 'conemu,
        }
    }

    // If it's not a ConEmu OSC, it's an iTerm2 notification.
    let data = append_nul(parser)?;
    parser.command = Command::ShowDesktopNotification {
        title: Vec::new(),
        body: data[..data.len() - 1].to_vec(),
    };
    Some(())
}

/// Append a NUL byte to the capture and return the captured data.
fn append_nul(parser: &mut Parser) -> Option<Vec<u8>> {
    let result = {
        let capture = parser.capture.as_mut()?;
        capture
            .write_byte(0)
            .ok()
            .map(|()| capture.trailing().to_vec())
    };
    if result.is_none() {
        parser.state = State::Invalid;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::osc::ProgressState;

    fn feed(input: &[u8]) -> Parser {
        let mut p = Parser::with_allocator();
        for &ch in input {
            p.next(ch);
        }
        p
    }

    fn command(input: &[u8]) -> Command {
        feed(input).end(Some(0x1b)).cloned().unwrap()
    }

    fn notification(input: &[u8]) -> Vec<u8> {
        match command(input) {
            Command::ShowDesktopNotification { title, body } => {
                assert!(title.is_empty());
                body
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn numeric_fields_reject_digit_separators() {
        match command(b"9;1;4_2") {
            Command::ConemuSleep { duration_ms } => assert_eq!(duration_ms, 100),
            other => panic!("unexpected command: {other:?}"),
        }

        match command(b"9;4;1;4_2") {
            Command::ConemuProgressReport(report) => assert_eq!(report.progress, None),
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn show_desktop_notification() {
        assert_eq!(notification(b"9;Hello world"), b"Hello world");
    }

    #[test]
    fn show_single_character_desktop_notification() {
        assert_eq!(notification(b"9;H"), b"H");
    }

    #[test]
    fn conemu_sleep() {
        match command(b"9;1;420") {
            Command::ConemuSleep { duration_ms } => assert_eq!(duration_ms, 420),
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn conemu_sleep_with_no_value_defaults_to_100ms() {
        match command(b"9;1;") {
            Command::ConemuSleep { duration_ms } => assert_eq!(duration_ms, 100),
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn conemu_sleep_cannot_exceed_10000ms() {
        match command(b"9;1;12345") {
            Command::ConemuSleep { duration_ms } => assert_eq!(duration_ms, 10000),
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn conemu_sleep_invalid_input() {
        match command(b"9;1;foo") {
            Command::ConemuSleep { duration_ms } => assert_eq!(duration_ms, 100),
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn conemu_sleep_to_desktop_notification_1() {
        assert_eq!(notification(b"9;1"), b"1");
    }

    #[test]
    fn conemu_sleep_to_desktop_notification_2() {
        assert_eq!(notification(b"9;1a"), b"1a");
    }

    #[test]
    fn conemu_message_box() {
        match command(b"9;2;hello world") {
            Command::ConemuShowMessageBox(value) => assert_eq!(value, b"hello world"),
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn conemu_message_box_empty_message() {
        match command(b"9;2;") {
            Command::ConemuShowMessageBox(value) => assert!(value.is_empty()),
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn conemu_message_box_spaces_only_message() {
        match command(b"9;2;   ") {
            Command::ConemuShowMessageBox(value) => assert_eq!(value, b"   "),
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn message_box_to_desktop_notification_1() {
        assert_eq!(notification(b"9;2"), b"2");
    }

    #[test]
    fn message_box_to_desktop_notification_2() {
        assert_eq!(notification(b"9;2a"), b"2a");
    }

    #[test]
    fn conemu_change_tab_title() {
        match command(b"9;3;foo bar") {
            Command::ConemuChangeTabTitle(crate::terminal::osc::ConemuChangeTabTitle::Value(v)) => {
                assert_eq!(v, b"foo bar");
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn conemu_change_tab_title_reset() {
        assert_eq!(
            command(b"9;3;"),
            Command::ConemuChangeTabTitle(crate::terminal::osc::ConemuChangeTabTitle::Reset)
        );
    }

    #[test]
    fn conemu_change_tab_title_spaces_only() {
        match command(b"9;3;   ") {
            Command::ConemuChangeTabTitle(crate::terminal::osc::ConemuChangeTabTitle::Value(v)) => {
                assert_eq!(v, b"   ");
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn change_tab_title_to_desktop_notification_1() {
        assert_eq!(notification(b"9;3"), b"3");
    }

    #[test]
    fn message_box_to_desktop_notification_3a() {
        assert_eq!(notification(b"9;3a"), b"3a");
    }

    #[test]
    fn conemu_progress_set() {
        match command(b"9;4;1;100") {
            Command::ConemuProgressReport(report) => {
                assert_eq!(report.state, ProgressState::Set);
                assert_eq!(report.progress, Some(100));
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn conemu_progress_set_overflow() {
        match command(b"9;4;1;900") {
            Command::ConemuProgressReport(report) => {
                assert_eq!(report.state, ProgressState::Set);
                assert_eq!(report.progress, Some(100));
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn conemu_progress_set_single_digit() {
        match command(b"9;4;1;9") {
            Command::ConemuProgressReport(report) => {
                assert_eq!(report.state, ProgressState::Set);
                assert_eq!(report.progress, Some(9));
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn conemu_progress_set_double_digit() {
        match command(b"9;4;1;94") {
            Command::ConemuProgressReport(report) => {
                assert_eq!(report.state, ProgressState::Set);
                assert_eq!(report.progress, Some(94));
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn conemu_progress_set_extra_semicolon_ignored() {
        match command(b"9;4;1;100") {
            Command::ConemuProgressReport(report) => {
                assert_eq!(report.state, ProgressState::Set);
                assert_eq!(report.progress, Some(100));
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn conemu_progress_remove_with_no_progress() {
        match command(b"9;4;0;") {
            Command::ConemuProgressReport(report) => {
                assert_eq!(report.state, ProgressState::Remove);
                assert_eq!(report.progress, None);
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn conemu_progress_remove_with_double_semicolon() {
        match command(b"9;4;0;;") {
            Command::ConemuProgressReport(report) => {
                assert_eq!(report.state, ProgressState::Remove);
                assert_eq!(report.progress, None);
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn conemu_progress_remove_ignores_progress() {
        match command(b"9;4;0;100") {
            Command::ConemuProgressReport(report) => {
                assert_eq!(report.state, ProgressState::Remove);
                assert_eq!(report.progress, None);
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn conemu_progress_remove_extra_semicolon() {
        match command(b"9;4;0;100;") {
            Command::ConemuProgressReport(report) => {
                assert_eq!(report.state, ProgressState::Remove);
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn conemu_progress_error() {
        match command(b"9;4;2") {
            Command::ConemuProgressReport(report) => {
                assert_eq!(report.state, ProgressState::Error);
                assert_eq!(report.progress, None);
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn conemu_progress_error_with_progress() {
        match command(b"9;4;2;100") {
            Command::ConemuProgressReport(report) => {
                assert_eq!(report.state, ProgressState::Error);
                assert_eq!(report.progress, Some(100));
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn progress_pause() {
        match command(b"9;4;4") {
            Command::ConemuProgressReport(report) => {
                assert_eq!(report.state, ProgressState::Pause);
                assert_eq!(report.progress, None);
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn conemu_progress_pause_with_progress() {
        match command(b"9;4;4;100") {
            Command::ConemuProgressReport(report) => {
                assert_eq!(report.state, ProgressState::Pause);
                assert_eq!(report.progress, Some(100));
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn progress_to_desktop_notification_1() {
        assert_eq!(notification(b"9;4"), b"4");
    }

    #[test]
    fn progress_to_desktop_notification_2() {
        assert_eq!(notification(b"9;4;"), b"4;");
    }

    #[test]
    fn progress_to_desktop_notification_3() {
        assert_eq!(notification(b"9;4;5"), b"4;5");
    }

    #[test]
    fn progress_to_desktop_notification_4() {
        assert_eq!(notification(b"9;4;5a"), b"4;5a");
    }

    #[test]
    fn conemu_wait_input() {
        assert!(matches!(command(b"9;5"), Command::ConemuWaitInput));
    }

    #[test]
    fn conemu_wait_ignores_trailing_characters() {
        assert!(matches!(command(b"9;5;foo"), Command::ConemuWaitInput));
    }

    #[test]
    fn conemu_guimacro_1() {
        match command(b"9;6;a") {
            Command::ConemuGuimacro(value) => assert_eq!(value, b"a"),
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn conemu_guimacro_2() {
        match command(b"9;6;ab") {
            Command::ConemuGuimacro(value) => assert_eq!(value, b"ab"),
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn conemu_guimacro_incomplete_to_desktop_notification() {
        assert_eq!(notification(b"9;6"), b"6");
    }

    #[test]
    fn conemu_run_process_1() {
        match command(b"9;7;ab") {
            Command::ConemuRunProcess(value) => assert_eq!(value, b"ab"),
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn conemu_run_process_2() {
        match command(b"9;7;") {
            Command::ConemuRunProcess(value) => assert!(value.is_empty()),
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn conemu_run_process_incomplete_to_desktop_notification() {
        assert_eq!(notification(b"9;7"), b"7");
    }

    #[test]
    fn conemu_output_environment_variable_1() {
        match command(b"9;8;ab") {
            Command::ConemuOutputEnvironmentVariable(value) => assert_eq!(value, b"ab"),
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn conemu_output_environment_variable_2() {
        match command(b"9;8;") {
            Command::ConemuOutputEnvironmentVariable(value) => assert!(value.is_empty()),
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn conemu_output_environment_variable_incomplete_to_desktop_notification() {
        assert_eq!(notification(b"9;8"), b"8");
    }

    #[test]
    fn conemu_set_current_working_directory() {
        match command(b"9;9;ab") {
            Command::ReportPwd { value } => assert_eq!(value, b"ab"),
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn conemu_set_current_working_directory_incomplete_to_desktop_notification() {
        assert_eq!(notification(b"9;9"), b"9");
    }

    #[test]
    fn conemu_xterm_emulation_1() {
        match command(b"9;10") {
            Command::ConemuXtermEmulation { keyboard, output } => {
                assert_eq!(keyboard, Some(true));
                assert_eq!(output, Some(true));
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn conemu_xterm_emulation_2() {
        match command(b"9;10;0") {
            Command::ConemuXtermEmulation { keyboard, output } => {
                assert_eq!(keyboard, Some(false));
                assert_eq!(output, Some(false));
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn conemu_xterm_emulation_3() {
        match command(b"9;10;1") {
            Command::ConemuXtermEmulation { keyboard, output } => {
                assert_eq!(keyboard, Some(true));
                assert_eq!(output, Some(true));
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn conemu_xterm_emulation_4() {
        match command(b"9;10;2") {
            Command::ConemuXtermEmulation { keyboard, output } => {
                assert_eq!(keyboard, None);
                assert_eq!(output, Some(false));
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn conemu_xterm_emulation_5() {
        match command(b"9;10;3") {
            Command::ConemuXtermEmulation { keyboard, output } => {
                assert_eq!(keyboard, None);
                assert_eq!(output, Some(true));
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn conemu_xterm_emulation_6() {
        assert_eq!(notification(b"9;10;4"), b"10;4");
    }

    #[test]
    fn conemu_xterm_emulation_7() {
        assert_eq!(notification(b"9;10;"), b"10;");
    }

    #[test]
    fn conemu_xterm_emulation_8() {
        assert_eq!(notification(b"9;10;abc"), b"10;abc");
    }

    #[test]
    fn conemu_comment() {
        match command(b"9;11;ab") {
            Command::ConemuComment(value) => assert_eq!(value, b"ab"),
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn conemu_comment_incomplete_to_desktop_notification() {
        assert_eq!(notification(b"9;11"), b"11");
    }

    #[test]
    fn conemu_mark_prompt_start_1() {
        match command(b"9;12") {
            Command::SemanticPrompt(prompt) => {
                assert_eq!(prompt.action, Action::FreshLineNewPrompt);
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn conemu_mark_prompt_start_2() {
        match command(b"9;12;abc") {
            Command::SemanticPrompt(prompt) => {
                assert_eq!(prompt.action, Action::FreshLineNewPrompt);
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }
}
