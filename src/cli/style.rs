//! Minimal ANSI styling for CLI help and diagnostics.
//!
//! Styling is only emitted when stdout is an ANSI-capable terminal. Output
//! piped to a file or another program stays plain. `NO_COLOR`,
//! `CLICOLOR`, `CLICOLOR_FORCE`, and `TERM=dumb` are honored following the
//! usual color conventions.

use std::env;
use std::ffi::OsStr;
use std::io::IsTerminal;

const RESET: &str = "\x1b[0m";
const BOLD: &str = "\x1b[1m";
const DIM: &str = "\x1b[2m";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Style {
    enabled: bool,
}

impl Style {
    /// Detect styling for standard output.
    pub(crate) fn stdout() -> Self {
        let is_tty = std::io::stdout().is_terminal();
        let enabled = should_style(
            is_tty,
            env::var_os("NO_COLOR").as_deref(),
            env::var_os("CLICOLOR").as_deref(),
            env::var_os("CLICOLOR_FORCE").as_deref(),
            env::var_os("TERM").as_deref(),
        );
        if enabled && is_tty {
            #[cfg(windows)]
            if !enable_virtual_terminal() {
                return Self { enabled: false };
            }
        }
        Self { enabled }
    }

    #[cfg(test)]
    pub(crate) fn plain() -> Self {
        Self { enabled: false }
    }

    #[cfg(test)]
    pub(crate) fn forced() -> Self {
        Self { enabled: true }
    }

    pub(crate) fn bold(&self, text: &str) -> String {
        self.wrap(BOLD, text)
    }

    pub(crate) fn dim(&self, text: &str) -> String {
        self.wrap(DIM, text)
    }

    fn wrap(&self, code: &str, text: &str) -> String {
        if self.enabled {
            format!("{code}{text}{RESET}")
        } else {
            text.to_owned()
        }
    }
}

fn should_style(
    is_tty: bool,
    no_color: Option<&OsStr>,
    clicolor: Option<&OsStr>,
    clicolor_force: Option<&OsStr>,
    term: Option<&OsStr>,
) -> bool {
    let non_empty = |value: Option<&OsStr>| value.is_some_and(|value| !value.is_empty());
    if non_empty(no_color) {
        return false;
    }
    if non_empty(clicolor_force) {
        return true;
    }
    if clicolor.is_some_and(|value| value == "0") {
        return false;
    }
    if !is_tty {
        return false;
    }
    let term_supports_color = match term {
        Some(term) => term != "dumb",
        None => cfg!(windows),
    };
    let clicolor_enabled = clicolor.is_some_and(|value| value != "0");
    term_supports_color || clicolor_enabled
}

#[cfg(windows)]
fn enable_virtual_terminal() -> bool {
    use windows::Win32::System::Console::{
        CONSOLE_MODE, ENABLE_VIRTUAL_TERMINAL_PROCESSING, GetConsoleMode, GetStdHandle,
        STD_OUTPUT_HANDLE, SetConsoleMode,
    };

    // SAFETY: queries and updates the mode of the standard output console
    // handle. Failure simply leaves styling disabled.
    unsafe {
        let Ok(handle) = GetStdHandle(STD_OUTPUT_HANDLE) else {
            return false;
        };
        let mut mode = CONSOLE_MODE(0);
        if GetConsoleMode(handle, &mut mode).is_err() {
            return false;
        }
        mode |= ENABLE_VIRTUAL_TERMINAL_PROCESSING;
        SetConsoleMode(handle, mode).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(value: &str) -> Option<&OsStr> {
        Some(OsStr::new(value))
    }

    #[test]
    fn plain_output_has_no_escapes() {
        let style = Style::plain();
        assert_eq!(style.bold("help"), "help");
        assert_eq!(style.dim("alias"), "alias");
    }

    #[test]
    fn styled_output_wraps_and_resets() {
        let style = Style::forced();
        assert_eq!(style.bold("help"), "\x1b[1mhelp\x1b[0m");
        assert_eq!(style.dim("alias"), "\x1b[2malias\x1b[0m");
    }

    #[test]
    fn detection_follows_color_conventions() {
        assert_eq!(should_style(true, None, None, None, None), cfg!(windows));
        assert!(should_style(true, None, None, None, s("xterm-256color")));
        assert!(!should_style(false, None, None, None, None));
        assert!(!should_style(true, s("1"), None, s("1"), None));
        assert!(should_style(true, s(""), None, s("1"), None));
        assert!(should_style(false, None, None, s("1"), None));
        assert!(!should_style(true, None, s("0"), None, None));
        assert!(!should_style(true, None, None, None, s("dumb")));
        assert!(should_style(true, None, s("1"), None, None));
    }
}
