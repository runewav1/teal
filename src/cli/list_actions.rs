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

    for arg in args::command_args(argv) {
        let Some((name, value)) = args::split_long(arg) else {
            eprintln!("teal: +list-actions: unexpected argument `{arg}`");
            return Ok(1);
        };

        match name {
            "docs" => match args::bool_value(value) {
                Some(value) => docs = value,
                None => {
                    eprintln!("teal: +list-actions: invalid value for --docs");
                    return Ok(1);
                }
            },
            _ => {
                eprintln!("teal: +list-actions: unknown option `--{name}`");
                return Ok(1);
            }
        }
    }

    if docs {
        let mut seen = BTreeSet::new();
        for command in command::defaults() {
            let name = command.action.name();
            if !seen.insert(name) {
                continue;
            }
            println!("{name}");
            println!("  {}", command.title);
            println!("  {}", command.description);
            println!();
        }
        return Ok(0);
    }

    let names: BTreeSet<&str> = command::defaults()
        .iter()
        .map(|command| command.action.name())
        .collect();

    for name in names {
        println!("{name}");
    }

    Ok(0)
}
