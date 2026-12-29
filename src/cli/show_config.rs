//! `+config show`.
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
pub fn run(argv: &[&str]) -> Result<u8> {
    let mut default = false;
    let mut changes_only = true;
    let mut docs = false;

    for &arg in argv {
        let Some((name, value)) = args::split_long(arg) else {
            anyhow::bail!("+config show: unexpected argument `{arg}`");
        };
        let flag = || args::flag(name, value);
        match name {
            "default" => default = flag()?,
            "all" => changes_only = !flag()?,
            "changes-only" => changes_only = flag()?,
            "no-pager" => {
                flag()?;
            }
            "docs" => docs = flag()?,
            _ => anyhow::bail!("+config show: unknown option `--{name}`"),
        }
    }

    if docs {
        eprintln!("teal: +config show: --docs is not implemented; omitting documentation");
    }

    let mut defaults = Config::default();
    defaults.finalize();

    let loaded = (!default).then(Config::load);
    let config = loaded.as_ref().unwrap_or(&defaults);

    // `--default` always prints every field; changes-only has no effect.
    let mode = if default || !changes_only {
        Mode::All
    } else {
        Mode::ChangesOnly
    };

    print!("{}", formatter::format_with(config, &defaults, mode));
    Ok(0)
}
