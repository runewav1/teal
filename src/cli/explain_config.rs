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
    let mut words = argv.iter().copied();
    while let Some(arg) = words.next() {
        let item = match args::split_long(arg) {
            Some(("no-pager", value)) => {
                args::flag("no-pager", value)?;
                continue;
            }
            Some((name @ ("option" | "keybind"), value)) => {
                (Some(name), args::value(name, value, &mut words)?)
            }
            Some((_, Some(_))) => (None, &arg[2..]),
            _ if arg.starts_with('-') => anyhow::bail!("+config get: unknown option `{arg}`"),
            _ => (None, arg),
        };
        anyhow::ensure!(
            query.replace(item).is_none(),
            "+config get takes one setting"
        );
    }
    let (kind, target) =
        query.ok_or_else(|| anyhow::anyhow!("usage: teal +config get <key>[=<value>]"))?;

    // A bare positional tries configuration options first and keybind actions
    // as a fallback, matching upstream. Explicit `--option` and `--keybind`
    // stay in their own namespace.
    if kind == Some("keybind")
        || (kind.is_none()
            && !target.contains('=')
            && !is_known_option(target)
            && KeybindAction::parse(target).is_ok())
    {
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
        anyhow::bail!("unknown configuration key `{key}`");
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
    let field =
        crate::config::toml::field(key).unwrap_or_else(|| crate::config::canonical_key(key));
    let key_prefix = format!("{field} =");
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
        println!("{key}{}", &entry[field.len()..]);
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
            anyhow::bail!("unknown keybinding action `{name}`")
        }
    }
}
