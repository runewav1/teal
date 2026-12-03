//! `+show-config`.
//!
//! Ports `src/cli/show_config.zig` and drives the config formatter in
//! `src/config/formatter.rs`.
//!
//! # Divergence from Ghostty
//!
//! - The pager and terminal styling are not ported; output is always plain.
//! - `--docs` is accepted but not implemented because configuration
//!   documentation is not embedded in the binary. A warning is printed rather
//!   than silently ignoring the flag.
//! - Changes-only output compares formatted values against a finalized default
//!   config. Palette output lists only the changed indexes instead of
//!   repeating all 256 entries when the palette differs.

use anyhow::Result;

use crate::config::Config;
use crate::config::formatter::{self, Mode};

use super::args;

/// Print the effective configuration.
pub fn run(argv: &[String]) -> Result<u8> {
    let mut default = false;
    let mut changes_only = true;
    let mut docs = false;

    for arg in args::command_args(argv) {
        let Some((name, value)) = args::split_long(arg) else {
            eprintln!("teal: +show-config: unexpected argument `{arg}`");
            return Ok(1);
        };

        match name {
            "default" => match args::bool_value(value) {
                Some(value) => default = value,
                None => {
                    eprintln!("teal: +show-config: invalid value for --{name}");
                    return Ok(1);
                }
            },
            "changes-only" => match args::bool_value(value) {
                Some(value) => changes_only = value,
                None => {
                    eprintln!("teal: +show-config: invalid value for --{name}");
                    return Ok(1);
                }
            },
            "no-pager" => {
                if args::bool_value(value).is_none() {
                    eprintln!("teal: +show-config: invalid value for --{name}");
                    return Ok(1);
                }
            }
            "docs" => {
                if args::bool_value(value).is_none() {
                    eprintln!("teal: +show-config: invalid value for --{name}");
                    return Ok(1);
                }
                docs = true;
            }
            _ => {
                eprintln!("teal: +show-config: unknown option `--{name}`");
                return Ok(1);
            }
        }
    }

    if docs {
        eprintln!("teal: +show-config: --docs is not implemented; omitting documentation");
    }

    let mut defaults = Config::default();
    defaults.finalize();

    let config = if default {
        defaults.clone()
    } else {
        Config::load()
    };

    // `--default` always prints every field; changes-only has no effect.
    let mode = if default || !changes_only {
        Mode::All
    } else {
        Mode::ChangesOnly
    };

    print!("{}", formatter::format_with(&config, &defaults, mode));
    Ok(0)
}
