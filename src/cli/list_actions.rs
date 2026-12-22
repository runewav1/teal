//! `+list-actions`.
//!
//! Ports the plain-output path of `src/cli/list_actions.zig`, using Teal's
//! default command table from [`crate::input::command`].
//!
//! # Divergence from Ghostty
//!
//! - Upstream generates the list from `input/helpgen_actions.zig`, which
//!   reflects every variant of the keybind action enum. Teal has no equivalent
//!   runtime reflection, so this command lists the actions that appear in
//!   [`crate::input::command::defaults`]. That table covers the actions exposed
//!   by the named action table rather than every parseable action.
//! - `--docs` prints the command title and description instead of generated
//!   documentation.

use std::collections::BTreeSet;
use std::io::{self, Write};

use anyhow::Result;

use crate::user_actions;

use super::args;

/// List keybind actions.
pub fn run(argv: &[String]) -> Result<u8> {
    let mut docs = false;
    let mut ids = false;
    let mut picker = false;
    let mut live = false;
    let mut pid = None;

    for arg in args::command_args(argv) {
        let Some((name, value)) = args::split_long(arg) else {
            eprintln!("teal: +list-actions: unexpected argument `{arg}`");
            return Ok(1);
        };

        let flag = match name {
            "ids" => &mut ids,
            "available" => &mut live,
            "docs" => &mut docs,
            "format" => {
                picker = match value {
                    Some("plain") => false,
                    Some("picker") => true,
                    _ => anyhow::bail!("--format must be plain or picker"),
                };
                continue;
            }
            "pid" => {
                pid = Some(super::exec::parse_pid(value.unwrap_or_default())?);
                continue;
            }
            _ => {
                eprintln!("teal: +list-actions: unknown option `--{name}`");
                return Ok(1);
            }
        };
        let Some(value) = args::bool_value(value) else {
            eprintln!("teal: +list-actions: invalid value for --{name}");
            return Ok(1);
        };
        *flag = value;
    }

    anyhow::ensure!(live || pid.is_none(), "--pid requires --available");
    anyhow::ensure!(
        !picker || !docs,
        "--docs cannot be used with --format=picker"
    );
    let commands = if live {
        let query = crate::api::Query {
            operation: crate::api::Operation::Call {
                method: "action.list".into(),
                args: serde_json::json!({}),
            },
            ..Default::default()
        };
        serde_json::from_str(&super::api::request(query, pid, false)?)?
    } else {
        user_actions::commands(None, true)
    };
    if let Err(err) = print_actions(io::stdout().lock(), commands, picker, docs, ids)
        && err.kind() != io::ErrorKind::BrokenPipe
    {
        #[cfg(windows)]
        if err.raw_os_error() == Some(windows::Win32::Foundation::ERROR_NO_DATA.0 as i32) {
            return Ok(0);
        }
        return Err(err.into());
    }
    Ok(0)
}

fn print_actions(
    mut out: impl Write,
    commands: Vec<user_actions::Command>,
    picker: bool,
    docs: bool,
    ids: bool,
) -> io::Result<()> {
    let mut seen = BTreeSet::new();
    for entry in commands.into_iter().filter(|entry| entry.available) {
        if picker {
            writeln!(out, "{}\t{}", entry.title, entry.id)?;
            continue;
        }
        let name = if ids { entry.id } else { entry.name };
        if seen.insert(name.clone()) && docs {
            writeln!(out, "{name}")?;
            if entry.builtin {
                writeln!(out, "  {}", entry.title)?;
            }
            writeln!(out, "  {}\n", entry.description)?;
        }
    }
    if !docs {
        for name in seen {
            writeln!(out, "{name}")?;
        }
    }
    Ok(())
}
