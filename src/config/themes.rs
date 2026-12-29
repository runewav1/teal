//! Theme discovery shared by the CLI and the API.

use std::fs;
use std::path::PathBuf;

use super::{Config, file};

pub(crate) fn list() -> Vec<Theme> {
    let mut themes = Vec::new();

    for (dir, location) in file::theme_sources() {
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

    themes.sort_by(|lhs, rhs| {
        lhs.name
            .to_ascii_lowercase()
            .cmp(&rhs.name.to_ascii_lowercase())
            .then_with(|| lhs.name.cmp(&rhs.name))
            .then_with(|| lhs.location.cmp(rhs.location))
    });

    themes
}

pub(crate) struct Theme {
    pub name: String,
    pub path: PathBuf,
    pub location: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ColorFilter {
    All,
    Dark,
    Light,
}

impl ColorFilter {
    /// Mirror `shouldIncludeTheme` in `list_themes.zig`: a luminance below 0.5
    /// is dark.
    pub(crate) fn includes(self, theme: &Theme) -> bool {
        if self == Self::All {
            return true;
        }

        let mut config = Config::default();
        if config
            .load_file_phase(&theme.path, super::Phase::Theme)
            .is_err()
        {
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
