//! `+list colors`.
//!
//! Ports the plain-output path of `src/cli/list_colors.zig` using Teal's X11
//! color table in [`crate::terminal::x11_color`].
//!
//! # Divergence from Ghostty
//!
//! - The vaxis preview is not ported. Output is always plain.
//! - Palette entries are not listed; upstream lists only the X11 named colors
//!   here as well. Use `+config show` to inspect configured palette entries.

use anyhow::Result;

use crate::terminal::x11_color;

use super::args;

/// List named RGB colors.
pub fn run(argv: &[&str]) -> Result<u8> {
    for &arg in argv {
        let Some(("plain", value)) = args::split_long(arg) else {
            anyhow::bail!("+list colors: unexpected argument `{arg}`");
        };
        args::flag("plain", value)?;
    }

    let mut entries: Vec<_> = x11_color::ENTRIES.iter().collect();
    entries.sort_by_key(|entry| entry.name.to_ascii_lowercase());
    entries.dedup_by(|lhs, rhs| lhs.name.eq_ignore_ascii_case(rhs.name));

    for entry in entries {
        let color = entry.color;
        println!(
            "{} = #{:02x}{:02x}{:02x}",
            entry.name, color.r, color.g, color.b
        );
    }

    Ok(0)
}
