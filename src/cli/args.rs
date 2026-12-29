//! CLI argument parsing and special command detection.
//!
//! This ports the argument semantics of `src/cli/args.zig` and the command
//! detection in `src/cli/action.zig`. The command enum itself lives in
//! [`super`], mirroring `src/cli/ghostty.zig`.
//!
//! Parsing rules:
//!
//! - `--key=value` sets a configuration key.
//! - `--key` is a bare boolean flag; the config loader decides whether a value
//!   was required.
//! - `--help`/`-h` selects the `help` command unless a `+command` is present.
//! - `--version` always selects `version`, regardless of position.
//! - `-e <command>` ends option parsing; the remainder is the initial command.
//! - A positional argument is an `invalid field` diagnostic, not a fatal
//!   error.
//! - An unknown `+command` is reported as [`DetectError::InvalidAction`].
//!
//! # Divergence from Ghostty
//!
//! - Arguments are lossily converted to UTF-8 by the executable before they
//!   reach this module. The ported configuration parser works on `str`, so
//!   non-UTF-8 arguments cannot be represented.
//! - Diagnostics reuse [`crate::config::Diagnostic`] so the CLI and config
//!   layers print the same shape.
//! - Unknown or invalid configuration values are not parsed here. They are
//!   forwarded to [`crate::config::Config::apply_cli_arg`], which records
//!   recoverable diagnostics exactly like a configuration file entry.
//! - `-e` is recorded but not executed; the GUI host has no initial-command
//!   hook yet.

use std::fmt;

use crate::config::Diagnostic;

use super::Action;

/// Errors from action detection. Mirrors `cli/action.zig`'s `DetectError`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DetectError {
    /// More than one `+command` was specified.
    MultipleActions,
    /// A `+command` name is not recognized.
    InvalidAction(String),
}

impl fmt::Display for DetectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MultipleActions => f.write_str("specify only one +command"),
            Self::InvalidAction(command) => {
                write!(f, "unknown command `{command}`. Run `teal --help`.")
            }
        }
    }
}

impl std::error::Error for DetectError {}

/// The result of scanning the command line for a special action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Detection {
    /// The selected action, if any.
    pub action: Option<Action>,
    /// True if `--help` or `-h` was seen. A `+command` takes precedence and
    /// prints its own help.
    pub help: bool,
}

/// A fully parsed command line.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Parsed {
    /// The selected special action, if any.
    pub action: Option<Action>,
    /// True if `--help` or `-h` was seen.
    pub help: bool,
    /// Configuration overrides in `--key` / `--key=value` form.
    pub config_args: Vec<String>,
    /// The initial command from `-e`, including the program name.
    pub command: Option<Vec<String>>,
    /// Recoverable argument problems.
    pub diagnostics: Vec<Diagnostic>,
}

/// Detect the special action in `args`.
///
/// Mirrors `action.detectIter`: `--version` returns immediately, `--help`
/// installs a fallback, and `-e` aborts detection when no action has been seen
/// yet.
pub fn detect(args: &[String]) -> Result<Detection, DetectError> {
    let mut fallback = None;
    let mut pending = None;
    let mut help = false;

    for (index, arg) in args.iter().enumerate() {
        if session_name_arg(pending, args, index) {
            continue;
        }
        // Allow `teal -e ghostty +command`: a `-e` before any command means the
        // rest is a command, not a special command selection.
        if arg == "-e" && pending.is_none() {
            return Ok(Detection {
                action: None,
                help: false,
            });
        }

        // `--version` always wins, no matter what other arguments exist.
        if arg == "--version" {
            return Ok(Detection {
                action: Some(Action::Version),
                help: false,
            });
        }

        // `--help` matches "help" but a `+command` gets its own help text.
        if arg == "--help" || arg == "-h" {
            fallback = Some(Action::Help);
            help = true;
            continue;
        }

        if let Some(name) = arg.strip_prefix('+') {
            if pending.is_some() {
                return Err(DetectError::MultipleActions);
            }
            pending = Some(
                Action::from_name(name).ok_or_else(|| DetectError::InvalidAction(arg.clone()))?,
            );
        }
    }

    Ok(Detection {
        action: pending.or(fallback),
        help,
    })
}

/// Parse `args` into action selection, configuration overrides, and the `-e`
/// command tail.
///
/// Unknown positionals are reported as diagnostics and parsing continues, so a
/// mistyped argument cannot prevent the terminal from starting.
pub fn parse(args: &[String]) -> Result<Parsed, DetectError> {
    let detection = detect(args)?;

    let (head, command) = match args.iter().position(|arg| arg == "-e") {
        Some(index) => (&args[..index], Some(args[index + 1..].to_vec())),
        None => (args, None),
    };

    let mut config_args = Vec::new();
    let mut diagnostics = Vec::new();

    for arg in head {
        // Actions are handled by [`detect`], and the `help`/`version`
        // shorthands are not configuration keys.
        if arg.starts_with('+') || arg == "--version" || arg == "--help" || arg == "-h" {
            continue;
        }

        if arg.starts_with("--") {
            config_args.push(arg.clone());
            continue;
        }

        diagnostics.push(Diagnostic {
            origin: None,
            key: arg.clone(),
            message: "invalid field".to_owned(),
        });
    }

    Ok(Parsed {
        action: detection.action,
        help: detection.help,
        config_args,
        command,
        diagnostics,
    })
}

// A session label is opaque even if it looks like a global CLI action.
fn session_name_arg(action: Option<Action>, args: &[String], index: usize) -> bool {
    let before = &args[..index];
    matches!(
        action,
        Some(Action::Ssh | Action::Device | Action::Service) if before.last().is_some_and(|s| s == "--id" || s == "--kill")
    )
}

/// Arguments that belong to a `+<command>` invocation.
///
/// The `+<command>` token, the global `--help`/`-h`/`--version` shorthands, and
/// everything after `-e` are skipped. Each command parses the returned slice
/// with its own option struct, mirroring upstream.
pub fn command_args(args: &[String]) -> Vec<&str> {
    let mut result = Vec::new();
    let mut action = None;

    for (index, arg) in args.iter().enumerate() {
        if session_name_arg(action, args, index) {
            result.push(arg.as_str());
            continue;
        }
        if arg == "-e" && !matches!(action, Some(Action::Service | Action::Ssh)) {
            break;
        }
        if let Some(name) = arg.strip_prefix('+') {
            action = Action::from_name(name);
            continue;
        }
        if matches!(arg.as_str(), "--version" | "--help" | "-h") {
            continue;
        }
        result.push(arg.as_str());
    }

    result
}

/// Parse a nonzero Teal process ID.
pub fn parse_pid(value: &str) -> Result<u32, anyhow::Error> {
    value
        .parse::<std::num::NonZeroU32>()
        .map(std::num::NonZeroU32::get)
        .map_err(|_| anyhow::anyhow!("--pid requires a positive process ID"))
}

/// Split `--name` or `--name=value` into its parts.
pub fn split_long(arg: &str) -> Option<(&str, Option<&str>)> {
    let rest = arg.strip_prefix("--")?;
    Some(match rest.split_once('=') {
        Some((name, value)) => (name, Some(value)),
        None => (rest, None),
    })
}

/// Accept `--name=value` and `--name value`. Only inline values may
/// start with a dash. SSH session names have their own opaque syntax.
pub(super) fn value<'a>(
    name: &str,
    inline: Option<&'a str>,
    rest: &mut impl Iterator<Item = &'a str>,
) -> anyhow::Result<&'a str> {
    inline
        .or_else(|| rest.next().filter(|v| !v.starts_with('-')))
        .filter(|v| !v.is_empty())
        .ok_or_else(|| anyhow::anyhow!("--{name} requires a value"))
}

/// Parse a boolean option value. A bare flag means `true`.
///
/// Returns `None` when the value is present but not a boolean.
pub fn bool_value(value: Option<&str>) -> Option<bool> {
    match value {
        None | Some("1" | "t" | "T" | "true") => Some(true),
        Some("0" | "f" | "F" | "false") => Some(false),
        Some(_) => None,
    }
}

pub(super) fn flag(name: &str, value: Option<&str>) -> anyhow::Result<bool> {
    bool_value(value).ok_or_else(|| anyhow::anyhow!("invalid value for --{name}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(raw: &str) -> Vec<String> {
        raw.split_whitespace().map(str::to_owned).collect()
    }

    #[test]
    fn explicit_session_names_are_not_global_options() {
        for name in ["--version", "--help", "-h", "-e", "+build", "-A"] {
            for (prefix, action) in [
                ("+ssh mango --id", Action::Ssh),
                ("+device connect home --id", Action::Device),
                ("+ssh mango --kill", Action::Ssh),
                ("+service bridge --id", Action::Service),
            ] {
                let argv = args(&format!("{prefix} {name}"));
                let detected = detect(&argv).unwrap();
                assert_eq!(detected.action, Some(action));
                assert!(!detected.help);
                assert_eq!(command_args(&argv).last(), Some(&name));
            }
        }
        assert_eq!(
            detect(&args("+s bridge")),
            Err(DetectError::InvalidAction("+s".into()))
        );
    }

    // Mirrors `cli/action.zig` "detect direct match".
    #[test]
    fn detect_direct_match() {
        let result = detect(&args("+version")).unwrap();
        assert_eq!(result.action, Some(Action::Version));
    }

    // Mirrors `cli/action.zig` "detect invalid match".
    #[test]
    fn detect_invalid_match() {
        for name in ["+invalid", "+connect", "+action", "+exec", "+list-actions"] {
            assert_eq!(
                detect(&args(&format!("{name} host"))),
                Err(DetectError::InvalidAction(name.into()))
            );
        }
    }

    // Mirrors `cli/action.zig` "detect multiple actions".
    #[test]
    fn detect_multiple_actions() {
        assert_eq!(
            detect(&args("+version +help")),
            Err(DetectError::MultipleActions)
        );
    }

    // Mirrors `cli/action.zig` "detect no match".
    #[test]
    fn detect_no_match() {
        assert_eq!(detect(&args("--some-flag")).unwrap().action, None);
    }

    // Mirrors `cli/action.zig` "detect special case action" and
    // "detect special case fallback".
    #[test]
    fn detect_special_cases() {
        assert_eq!(
            detect(&args("--version +help")).unwrap().action,
            Some(Action::Version)
        );
        assert_eq!(detect(&args("--help")).unwrap().action, Some(Action::Help));
        assert_eq!(
            detect(&args("+version --help")).unwrap().action,
            Some(Action::Version)
        );
    }

    // Mirrors `cli/action.zig` "detect special case abort_if_no_action".
    #[test]
    fn detect_aborts_at_e() {
        assert_eq!(detect(&args("-e")).unwrap().action, None);
        assert_eq!(
            detect(&args("+version -e")).unwrap().action,
            Some(Action::Version)
        );
        assert_eq!(detect(&args("-e +help")).unwrap().action, None);
    }

    // Mirrors `cli/ghostty.zig` "parse action none".
    #[test]
    fn parse_action_none() {
        let parsed = parse(&args("--a=42 --b --b-f=false")).unwrap();
        assert_eq!(parsed.action, None);
    }

    // Mirrors `cli/ghostty.zig` "parse action version".
    #[test]
    fn parse_action_version() {
        for raw in [
            "--a=42 --b --b-f=false --version",
            "--version --a=42 --b --b-f=false",
            "--c=84 --d --version --a=42 --b --b-f=false",
        ] {
            assert_eq!(parse(&args(raw)).unwrap().action, Some(Action::Version));
        }
    }

    // Mirrors `cli/ghostty.zig` "parse action plus".
    #[test]
    fn parse_action_plus() {
        for raw in [
            "--a=42 --b --b-f=false +version",
            "+version --a=42 --b --b-f=false",
            "--c=84 --d +version --a=42 --b --b-f=false",
        ] {
            assert_eq!(parse(&args(raw)).unwrap().action, Some(Action::Version));
        }
    }

    // Mirrors `cli/ghostty.zig` "parse action plus ignores -e".
    #[test]
    fn parse_action_plus_ignores_e() {
        let parsed = parse(&args("--a=42 -e +version")).unwrap();
        assert_eq!(parsed.action, None);
        assert_eq!(parsed.command, Some(vec!["+version".to_owned()]));

        assert_eq!(
            parse(&args("+list-fonts --a=42 -e +version")),
            Err(DetectError::MultipleActions)
        );
    }

    // Mirrors `cli/args.zig` "parse: positional arguments are invalid".
    #[test]
    fn positional_arguments_are_diagnostics() {
        let parsed = parse(&args("--a=84 what")).unwrap();
        assert_eq!(parsed.config_args, vec!["--a=84"]);
        assert_eq!(parsed.diagnostics.len(), 1);
        assert_eq!(parsed.diagnostics[0].key, "what");
        assert_eq!(parsed.diagnostics[0].message, "invalid field");
    }

    #[test]
    fn detects_quit_with_options() {
        let parsed = parse(&args("+quit --no-persist --pid=42")).unwrap();
        assert_eq!(parsed.action, Some(Action::Quit));
        assert_eq!(
            command_args(&args("+quit --no-persist --pid=42")),
            vec!["--no-persist", "--pid=42"]
        );
    }

    #[test]
    fn splits_command_tail() {
        let parsed = parse(&args("--font-size=14 -e vim file.txt")).unwrap();
        assert_eq!(parsed.config_args, vec!["--font-size=14"]);
        assert_eq!(
            parsed.command,
            Some(vec!["vim".to_owned(), "file.txt".to_owned()])
        );
        assert_eq!(
            command_args(&args("+show-config --default -e ignored")),
            vec!["--default"]
        );
    }
}
