//! `+explain-config`.
//!
//! Ports the lookup shape of `src/cli/explain_config.zig`, but reports the
//! resulting value of a configuration option instead of embedded
//! documentation.
//!
//! # Divergence from Ghostty
//!
//! - Ghostty prints the doc comment for an option or keybind action. Teal does
//!   not embed those comments, so a config option is explained by loading the
//!   effective configuration and printing the matching formatted entry. A
//!   `key=value` argument applies the override first, so the printed value is
//!   the one that would result from that setting.
//! - Keybind actions are explained by parsing the action and reporting its
//!   scope.
//! - The pager is not ported.

use anyhow::Result;

use crate::config::Config;
use crate::input::binding::{Action as KeybindAction, Scope};

use super::args;

/// Explain one configuration option or keybind action.
pub fn run(argv: &[String]) -> Result<u8> {
    let mut target: Option<String> = None;
    let mut keybind_name: Option<String> = None;
    let mut option_name: Option<String> = None;

    for arg in args::command_args(argv) {
        if let Some((name, value)) = args::split_long(arg) {
            match name {
                "option" => match value {
                    Some(value) if !value.is_empty() => option_name = Some(value.to_owned()),
                    _ => {
                        eprintln!("teal: +explain-config: --option requires a value");
                        return Ok(1);
                    }
                },
                "keybind" => match value {
                    Some(value) if !value.is_empty() => keybind_name = Some(value.to_owned()),
                    _ => {
                        eprintln!("teal: +explain-config: --keybind requires a value");
                        return Ok(1);
                    }
                },
                "no-pager" => {
                    if args::bool_value(value).is_none() {
                        eprintln!("teal: +explain-config: invalid value for --no-pager");
                        return Ok(1);
                    }
                }
                // Accept `--key=value` as a convenient shorthand for
                // `--option=key=value`.
                _ => match value {
                    Some(value) => target = Some(format!("{name}={value}")),
                    None => {
                        eprintln!("teal: +explain-config: unknown option `--{name}`");
                        return Ok(1);
                    }
                },
            }
            continue;
        }

        if arg.starts_with('-') {
            eprintln!("teal: +explain-config: unknown option `{arg}`");
            return Ok(1);
        }

        target = Some(arg.to_owned());
    }

    if let Some(name) = keybind_name {
        return explain_keybind(&name);
    }

    let explicit_option = option_name.is_some();
    let Some(target) = option_name.or(target) else {
        eprintln!("Usage: teal +explain-config <option>");
        eprintln!("       teal +explain-config --option=<option>");
        eprintln!("       teal +explain-config --keybind=<action>");
        return Ok(1);
    };

    // A bare positional tries configuration options first and keybind actions
    // as a fallback, matching upstream. Explicit `--option` and `--keybind`
    // stay in their own namespace.
    if !explicit_option
        && !target.contains('=')
        && !is_known_option(&target)
        && KeybindAction::parse(&target).is_ok()
    {
        return explain_keybind(&target);
    }

    explain_option(&target)
}

fn is_known_option(key: &str) -> bool {
    let mut probe = Config::default();
    probe.apply_cli_arg(&format!("--{key}"));
    !probe
        .diagnostics()
        .iter()
        .any(|diagnostic| diagnostic.message == "unknown field")
}

fn explain_option(target: &str) -> Result<u8> {
    let (key, value) = match target.split_once('=') {
        Some((key, value)) => (key, Some(value)),
        None => (target, None),
    };

    // Probe a pristine config so an unknown key is reported as unknown rather
    // than merely "not set" in the effective config.
    if !is_known_option(key) {
        eprintln!("Unknown: '{target}'.");
        return Ok(1);
    }

    let mut config = Config::load();
    if let Some(value) = value {
        let baseline = config.diagnostics().len();
        config.apply_cli_arg(&format!("--{key}={value}"));
        config.finalize();

        let errors = &config.diagnostics()[baseline..];
        if !errors.is_empty() {
            for diagnostic in errors {
                eprintln!("{diagnostic}");
            }
            return Ok(1);
        }
    }

    let formatted = crate::config::formatter::format_all(&config);
    let key = crate::config::canonical_key(key);
    let key_prefix = format!("{key} =");
    let entries: Vec<&str> = formatted
        .lines()
        .filter(|line| {
            *line == key_prefix
                || line
                    .strip_prefix(&key_prefix)
                    .is_some_and(|rest| rest.starts_with(' '))
        })
        .collect();

    if entries.is_empty() {
        // The option exists but is optional and unset.
        println!("{key} =");
        return Ok(0);
    }

    for entry in entries {
        println!("{entry}");
    }

    Ok(0)
}

fn explain_keybind(name: &str) -> Result<u8> {
    match KeybindAction::parse(name) {
        Ok(action) => {
            let scope = match action.scope() {
                Scope::App => "app",
                Scope::Surface => "surface",
            };
            println!("{name}: keybind action");
            println!("  scope: {scope}");
            Ok(0)
        }
        Err(_) => {
            eprintln!("Unknown: '{name}'.");
            Ok(1)
        }
    }
}
