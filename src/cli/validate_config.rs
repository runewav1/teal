//! `+validate-config`.
//!
//! Ports `src/cli/validate_config.zig`.
//!
//! # Divergence from Ghostty
//!
//! - Diagnostics are printed to stderr instead of stdout. They are problems,
//!   and the CLI contract in this port keeps problems off the output stream.
//! - There is no pager.

use std::path::Path;

use anyhow::Result;

use crate::config::Config;

use super::args;

/// Load and validate the configuration.
pub fn run(argv: &[String]) -> Result<u8> {
    let mut config_file: Option<String> = None;

    for arg in args::command_args(argv) {
        let Some((name, value)) = args::split_long(arg) else {
            eprintln!("teal: +validate-config: unexpected argument `{arg}`");
            return Ok(1);
        };

        match name {
            "config-file" => match value {
                Some(value) if !value.is_empty() => config_file = Some(value.to_owned()),
                _ => {
                    eprintln!("teal: +validate-config: --config-file requires a value");
                    return Ok(1);
                }
            },
            _ => {
                eprintln!("teal: +validate-config: unknown option `--{name}`");
                return Ok(1);
            }
        }
    }

    let config = match config_file {
        Some(path) => {
            let mut config = Config::default();
            if let Err(err) = config.load_file(Path::new(&path)) {
                eprintln!("teal: error opening {path}: {err}");
                return Ok(1);
            }
            config.load_pending_includes();
            config.finalize();
            config
        }
        None => Config::load(),
    };

    let diagnostics = config.diagnostics();
    if diagnostics.is_empty() {
        return Ok(0);
    }

    for diagnostic in diagnostics {
        eprintln!("{diagnostic}");
    }

    Ok(1)
}
