//! `+config validate`.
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

use super::args;
use crate::config::Config;

/// Load and validate the configuration.
pub fn run(argv: &[&str]) -> Result<u8> {
    let mut words = argv.iter().copied();
    let config_file = match words.next() {
        None => None,
        Some(path) if !path.starts_with('-') => Some(path),
        Some(arg) => {
            let Some(("config-file", value)) = args::split_long(arg) else {
                anyhow::bail!("+config validate: unknown option `{arg}`");
            };
            Some(args::value("config-file", value, &mut words)?)
        }
    };
    anyhow::ensure!(
        words.next().is_none(),
        "usage: teal +config validate [path]"
    );

    let config = match config_file {
        Some(path) => {
            let mut config = Config::default();
            anyhow::ensure!(!path.is_empty(), "expected a configuration path");
            if let Err(err) = config.load_file(Path::new(path)) {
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
