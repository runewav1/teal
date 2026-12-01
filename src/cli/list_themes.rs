//! `+list-themes`.
//!
//! Ports the plain-list path of `src/cli/list_themes.zig`.
//!
//! # Divergence from Ghostty
//!
//! - The interactive TUI preview is not ported. Output is always the plain
//!   listing that upstream emits when stdout is not a TTY.
//! - Theme lookup searches [`crate::config::file::theme_dir`] and
//!   `MINA_RESOURCES_DIR/themes`. Upstream also searches its installed
//!   resources path and ships built-in themes.
//! - `--plain` is accepted but has no effect because there is no preview.
//! - Theme directories are read one level deep, like upstream.

use std::env;
use std::fs;
use std::path::PathBuf;

use anyhow::Result;

use crate::config::Config;
use crate::config::file;

use super::args;

/// List themes.
pub fn run(argv: &[String]) -> Result<u8> {
    let mut path_names = false;
    let mut color = ColorFilter::All;

    for arg in args::command_args(argv) {
        let Some((name, value)) = args::split_long(arg) else {
            eprintln!("mina: +list-themes: unexpected argument `{arg}`");
            return Ok(1);
        };

        match name {
            "path" => match args::bool_value(value) {
                Some(value) => path_names = value,
                None => {
                    eprintln!("mina: +list-themes: invalid value for --path");
                    return Ok(1);
                }
            },
            "plain" => {
                if args::bool_value(value).is_none() {
                    eprintln!("mina: +list-themes: invalid value for --plain");
                    return Ok(1);
                }
            }
            "color" => {
                color = match value {
                    Some("all") => ColorFilter::All,
                    Some("dark") => ColorFilter::Dark,
                    Some("light") => ColorFilter::Light,
                    _ => {
                        eprintln!("mina: +list-themes: --color must be all, dark, or light");
                        return Ok(1);
                    }
                };
            }
            _ => {
                eprintln!("mina: +list-themes: unknown option `--{name}`");
                return Ok(1);
            }
        }
    }

    let mut themes = Vec::new();
    let mut dirs = Vec::new();

    if let Some(dir) = file::theme_dir() {
        dirs.push((dir, "user"));
    }
    if let Some(resources) = env::var_os("MINA_RESOURCES_DIR") {
        dirs.push((PathBuf::from(resources).join("themes"), "resources"));
    }

    for (dir, location) in dirs {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };

        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }

            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            if name == ".DS_Store" {
                continue;
            }

            themes.push(Theme {
                name: name.to_owned(),
                path,
                location,
            });
        }
    }

    if themes.is_empty() {
        eprintln!("No themes found, check to make sure that the themes were installed correctly.");
        return Ok(1);
    }

    themes.sort_by(|lhs, rhs| {
        lhs.name
            .to_ascii_lowercase()
            .cmp(&rhs.name.to_ascii_lowercase())
            .then_with(|| lhs.name.cmp(&rhs.name))
            .then_with(|| lhs.location.cmp(rhs.location))
    });

    for theme in themes {
        if !color.includes(&theme.path) {
            continue;
        }

        if path_names {
            println!(
                "{} ({}) {}",
                theme.name,
                theme.location,
                theme.path.display()
            );
        } else {
            println!("{} ({})", theme.name, theme.location);
        }
    }

    Ok(0)
}

struct Theme {
    name: String,
    path: PathBuf,
    location: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ColorFilter {
    All,
    Dark,
    Light,
}

impl ColorFilter {
    /// Mirror `shouldIncludeTheme` in `list_themes.zig`: a luminance below 0.5
    /// is dark.
    fn includes(self, path: &std::path::Path) -> bool {
        if self == Self::All {
            return true;
        }

        let mut config = Config::default();
        if config.load_file(path).is_err() {
            return true;
        }

        let background = config.colors.background;
        let red = f32::from(background.r) / 255.0;
        let green = f32::from(background.g) / 255.0;
        let blue = f32::from(background.b) / 255.0;
        let luminance = 0.0722f32.mul_add(blue, 0.7152f32.mul_add(green, 0.2126 * red));
        let is_dark = luminance < 0.5;

        match self {
            Self::All => true,
            Self::Dark => is_dark,
            Self::Light => !is_dark,
        }
    }
}
