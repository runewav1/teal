//! `+list keybinds`.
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
pub fn run(argv: &[&str]) -> Result<u8> {
    let mut default = false;

    for &arg in argv {
        match args::split_long(arg) {
            Some(("default", value)) => default = args::flag("default", value)?,
            Some((name @ ("docs" | "plain"), value)) => {
                args::flag(name, value)?;
            }
            _ => anyhow::bail!("+list keybinds: unexpected argument `{arg}`"),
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
