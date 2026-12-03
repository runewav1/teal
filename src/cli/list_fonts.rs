//! `+list-fonts`.
//!
//! Ports `src/cli/list_fonts.zig` using the same `fontdb` database that
//! `teal::font` uses for discovery.
//!
//! # Divergence from Ghostty
//!
//! - `teal::font` has no general enumeration API yet (it loads only the primary
//!   face and its fallbacks), so this command queries `fontdb` directly. The
//!   crate is already a dependency of the font layer.
//! - `--family` is a case-insensitive substring match for convenience. The
//!   results are always sorted, because there is no exposed priority order.
//! - `--style` matches the font's `fontdb` style name (`normal`, `italic`,
//!   `oblique`) rather than an advertised free-form style string.
//! - `--bold` and `--italic` filter instead of merely prioritizing.
//! - Without `--family`, only monospaced faces are listed, matching upstream.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::Result;
use fontdb::{Database, Style};

use super::args;

/// List available fonts grouped by family.
pub fn run(argv: &[String]) -> Result<u8> {
    let mut family: Option<String> = None;
    let mut style: Option<String> = None;
    let mut bold = false;
    let mut italic = false;

    for arg in args::command_args(argv) {
        let Some((name, value)) = args::split_long(arg) else {
            eprintln!("teal: +list-fonts: unexpected argument `{arg}`");
            return Ok(1);
        };

        match name {
            "family" => match value {
                Some(value) if !value.is_empty() => family = Some(value.to_owned()),
                _ => {
                    eprintln!("teal: +list-fonts: --family requires a value");
                    return Ok(1);
                }
            },
            "style" => match value {
                Some(value) => style = Some(value.to_lowercase()),
                None => {
                    eprintln!("teal: +list-fonts: --style requires a value");
                    return Ok(1);
                }
            },
            "bold" | "italic" => {
                let flag = match args::bool_value(value) {
                    Some(flag) => flag,
                    None => {
                        eprintln!("teal: +list-fonts: invalid value for --{name}");
                        return Ok(1);
                    }
                };
                if name == "bold" {
                    bold = flag;
                } else {
                    italic = flag;
                }
            }
            _ => {
                eprintln!("teal: +list-fonts: unknown option `--{name}`");
                return Ok(1);
            }
        }
    }

    let mut db = Database::new();
    db.load_system_fonts();

    let family_filter = family.as_deref().map(str::to_lowercase);
    let mut families: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();

    for face in db.faces() {
        if family_filter.is_none() && !face.monospaced {
            continue;
        }

        let Some((family_name, _)) = face.families.first() else {
            continue;
        };
        if family_name.is_empty() {
            continue;
        }

        if family_filter
            .as_deref()
            .is_some_and(|filter| !family_name.to_lowercase().contains(filter))
        {
            continue;
        }

        if style.as_deref().is_some_and(|filter| {
            let name = match face.style {
                Style::Normal => "normal",
                Style::Italic => "italic",
                Style::Oblique => "oblique",
            };
            !name.contains(filter)
        }) {
            continue;
        }

        if bold && face.weight.0 < 700 {
            continue;
        }

        if italic && face.style == Style::Normal {
            continue;
        }

        let face_name = if face.post_script_name.is_empty() {
            family_name.clone()
        } else {
            face.post_script_name.clone()
        };

        families
            .entry(family_name.clone())
            .or_default()
            .insert(face_name);
    }

    for (family, faces) in families {
        println!("{family}");
        for face in faces {
            println!("  {face}");
        }
        println!();
    }

    Ok(0)
}
