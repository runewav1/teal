//! `+list-keybinds`.
//!
//! Ports the plain-output path of `src/cli/list_keybinds.zig` through
//! [`crate::config::formatter`].
//!
//! # Divergence from Ghostty
//!
//! - The vaxis table view is not ported. Output is always the plain
//!   `keybind = trigger=action` form.
//! - Only single-action leaf bindings are representable. Leader sequences and
//!   chained actions are omitted because the formatter does not have a syntax
//!   for them yet.
//! - `--docs` is accepted for compatibility but no documentation is emitted.

use anyhow::Result;

use crate::config::Config;

use super::args;

/// List effective keybindings.
pub fn run(argv: &[String]) -> Result<u8> {
    let mut default = false;

    for arg in args::command_args(argv) {
        let Some((name, value)) = args::split_long(arg) else {
            eprintln!("mina: +list-keybinds: unexpected argument `{arg}`");
            return Ok(1);
        };

        match name {
            "default" => match args::bool_value(value) {
                Some(value) => default = value,
                None => {
                    eprintln!("mina: +list-keybinds: invalid value for --default");
                    return Ok(1);
                }
            },
            // `--docs` currently prints nothing in upstream as well, and
            // `--plain` selects the output mode we always use.
            "docs" | "plain" => {
                if args::bool_value(value).is_none() {
                    eprintln!("mina: +list-keybinds: invalid value for --{name}");
                    return Ok(1);
                }
            }
            _ => {
                eprintln!("mina: +list-keybinds: unknown option `--{name}`");
                return Ok(1);
            }
        }
    }

    let config = if default {
        let mut config = Config::default();
        config.finalize();
        config
    } else {
        Config::load()
    };

    for line in crate::config::formatter::format_all(&config)
        .lines()
        .filter(|line| line.starts_with("keybind = "))
    {
        println!("{line}");
    }

    Ok(0)
}
