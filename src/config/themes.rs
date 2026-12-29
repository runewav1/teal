//! Theme discovery shared by the CLI and the API.

use std::fs;
use std::path::PathBuf;

use super::{Config, file};

impl Config {
    /// Ghostty themes contribute colors only. Explicit TOML colors win,
    /// including overrides that happen to equal the built-in defaults.
    pub(super) fn load_theme(&mut self, path: &std::path::Path) -> std::io::Result<()> {
        use super::color::{self, BoldColor, TerminalColor};
        let source = file::read(path)?;
        let mut theme = super::Colors::default();
        for line in file::lines(file::strip_bom(&source)) {
            let value = line.value.unwrap_or_default();
            let result = match line.key {
                "background" => color::parse_color(value).map(|v| theme.background = v),
                "foreground" => color::parse_color(value).map(|v| theme.foreground = v),
                "bold-color" => BoldColor::parse(value).map(|v| theme.bold_color = Some(v)),
                "cursor-color" => TerminalColor::parse(value).map(|v| theme.cursor_color = Some(v)),
                "cursor-text" => TerminalColor::parse(value).map(|v| theme.cursor_text = Some(v)),
                "selection-foreground" => {
                    TerminalColor::parse(value).map(|v| theme.selection_foreground = Some(v))
                }
                "selection-background" => {
                    TerminalColor::parse(value).map(|v| theme.selection_background = Some(v))
                }
                "palette" => theme.palette.parse(value),
                _ => continue,
            };
            if let Err(err) = result {
                self.push_diagnostic(
                    Some(super::Origin {
                        path: path.into(),
                        line: line.number,
                    }),
                    line.key,
                    err.to_string(),
                );
            }
        }
        let colors = &mut self.colors;
        if !self.explicit_background {
            colors.background = theme.background;
        }
        if !self.explicit_foreground {
            colors.foreground = theme.foreground;
        }
        colors.bold_color = colors.bold_color.or(theme.bold_color);
        colors.cursor_color = colors.cursor_color.or(theme.cursor_color);
        colors.cursor_text = colors.cursor_text.or(theme.cursor_text);
        colors.selection_background = colors.selection_background.or(theme.selection_background);
        colors.selection_foreground = colors.selection_foreground.or(theme.selection_foreground);
        for i in 0..=u8::MAX {
            if theme.palette.mask.is_set(i) && !colors.palette.mask.is_set(i) {
                colors.palette.colors[i as usize] = theme.palette.colors[i as usize];
                colors.palette.mask.set(i);
            }
        }
        Ok(())
    }
}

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
        if config.load_theme(&theme.path).is_err() {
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
