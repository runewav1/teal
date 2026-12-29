//! `+config get`.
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
pub fn run(argv: &[&str]) -> Result<u8> {
    let mut query = None;
    for &arg in argv {
        if let Some(("no-pager", value)) = args::split_long(arg) {
            args::flag("no-pager", value)?;
            continue;
        }
        anyhow::ensure!(
            query.replace(arg).is_none(),
            "+config get takes one setting"
        );
    }
    let arg = query.ok_or_else(|| anyhow::anyhow!("usage: teal +config get <key>[=<value>]"))?;
    let target = match args::split_long(arg) {
        Some((name @ ("option" | "keybind"), value)) => {
            let value = value
                .filter(|v| !v.is_empty())
                .ok_or_else(|| anyhow::anyhow!("--{name} requires a value"))?;
            return if name == "option" {
                explain_option(value)
            } else {
                explain_keybind(value)
            };
        }
        Some((_, Some(_))) => &arg[2..],
        _ if arg.starts_with('-') => anyhow::bail!("+config get: unknown option `{arg}`"),
        _ => arg,
    };

    // A bare positional tries configuration options first and keybind actions
    // as a fallback, matching upstream. Explicit `--option` and `--keybind`
    // stay in their own namespace.
    if !target.contains('=') && !is_known_option(target) && KeybindAction::parse(target).is_ok() {
        return explain_keybind(target);
    }

    explain_option(target)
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
