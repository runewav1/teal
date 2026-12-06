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

use anyhow::Result;

use crate::input::command;

use super::args;

/// List keybind actions.
pub fn run(argv: &[String]) -> Result<u8> {
    let mut docs = false;
    let mut ids = false;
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
    let live_ids = if live {
        let snapshot = pid
            .is_none()
            .then(|| std::env::var(crate::user_actions::AVAILABLE_ENV).ok())
            .flatten();
        Some(match snapshot {
            Some(snapshot) => snapshot,
            None => crate::control::request(pid, "list")?,
        })
    } else {
        None
    };
    let live_ids = live_ids
        .as_deref()
        .map(|output| output.lines().collect::<BTreeSet<_>>());
    let mut seen = BTreeSet::new();
    for entry in command::defaults() {
        let id = (ids || live).then(|| entry.action.to_string());
        if let Some(available) = &live_ids
            && !id.as_deref().is_some_and(|id| available.contains(id))
        {
            continue;
        }
        let name = if ids {
            id.expect("formatted action ID")
        } else {
            entry.action.name().to_owned()
        };
        if seen.insert(name.clone()) && docs {
            println!("{name}");
            println!("  {}", entry.title);
            println!("  {}", entry.description);
            println!();
        }
    }
    for name in crate::user_actions::installed() {
        let id = format!("run_action:{name}");
        if docs {
            println!("{id}\n  Run {name} in an action terminal.\n");
        } else {
            seen.insert(id);
        }
    }
    if !docs {
        for name in seen {
            println!("{name}");
        }
    }
    Ok(0)
}
