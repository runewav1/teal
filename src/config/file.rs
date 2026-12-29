//! Configuration locations and file access. Only profiles and Ghostty
//! themes use the line reader; the main config and includes are TOML.
//! - The default config path is `$TEAL_CONFIG`, then `~/.teal/config.toml` on
//!   Windows or `$XDG_CONFIG_HOME/teal/config.toml` (falling back to
//!   `~/.config/teal/config.toml`) elsewhere.
//! - Theme lookup searches the user theme directory, the pre-rebrand user
//!   theme directory, and then the installed resources directory. Windows uses
//!   `~/.teal/themes` for user themes and `<exe>/resources` for resources;
//!   other platforms keep `TEAL_RESOURCES_DIR` or `<prefix>/share/teal`.
//!   Ghostty's theme collection can be installed with
//!   `scripts/install-ghostty-themes.ps1`.
//! - On Windows the application creates `~/.teal` and `~/.teal/themes` on
//!   startup. Scoop only owns the executable and resources, so uninstalling or
//!   updating leaves the user configuration and themes in place.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// One profile or theme entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Line<'a> {
    /// 1-based line number in the source.
    pub number: usize,
    /// The trimmed key.
    pub key: &'a str,
    /// The trimmed, unquoted value; `None` for a bare key.
    pub value: Option<&'a str>,
}

pub(super) fn lines(source: &str) -> impl Iterator<Item = Line<'_>> {
    source.lines().enumerate().filter_map(|(index, raw)| {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            return None;
        }
        let (key, value) = match line.split_once('=') {
            Some((key, value)) => (key.trim_end(), Some(super::value::unquote(value.trim()))),
            None => (line, None),
        };
        Some(Line {
            number: index + 1,
            key,
            value,
        })
    })
}

/// Strip a UTF-8 byte order mark, if present.
pub fn strip_bom(source: &str) -> &str {
    source.strip_prefix('\u{feff}').unwrap_or(source)
}

/// Read a configuration file as UTF-8.
pub fn read(path: &Path) -> io::Result<String> {
    fs::read_to_string(path)
}

/// Detect edits between reading a source and registering a new watch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SourceStamp {
    Present {
        modified: Option<SystemTime>,
        len: u64,
    },
    Unavailable(io::ErrorKind),
}

impl SourceStamp {
    pub(crate) fn read(path: &Path) -> Self {
        match fs::metadata(path) {
            Ok(meta) => Self::Present {
                modified: meta.modified().ok(),
                len: meta.len(),
            },
            Err(error) => Self::Unavailable(error.kind()),
        }
    }
}

/// The user configuration directory.
///
/// Windows uses the single `~/.teal` dotfolder so the config, themes, and the
/// Scoop-managed application live together. Other platforms use
/// `$XDG_CONFIG_HOME/teal` when set, otherwise `~/.config/teal`, so the same
/// config file is portable between them.
pub fn config_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        windows_user_dir()
    }
    #[cfg(not(windows))]
    {
        config_dir_named("teal")
    }
}

/// The per-user Teal directory on Windows (`~/.teal`).
#[cfg(windows)]
fn windows_user_dir() -> Option<PathBuf> {
    super::path::home_dir().map(|home| home.join(".teal"))
}

/// Create the Windows user data directories (`~/.teal` and `~/.teal/themes`).
///
/// This is called once at application startup. The configuration file is left
/// alone until the user creates it (for example with `+edit-config`), so first
/// launch does not invent a config. On other platforms the existing XDG
/// directories are used by their owners and nothing is created here.
pub fn ensure_user_dirs() -> io::Result<()> {
    #[cfg(windows)]
    {
        let Some(root) = windows_user_dir() else {
            return Ok(());
        };
        ensure_user_dirs_at(&root)?;
    }
    Ok(())
}

#[cfg(windows)]
fn ensure_user_dirs_at(root: &Path) -> io::Result<()> {
    fs::create_dir_all(root.join("themes"))
}

/// The pre-rebrand Mina configuration directory.
///
/// This is a fallback for existing configuration and themes so those files
/// keep working without being moved.
fn legacy_config_dir() -> Option<PathBuf> {
    config_dir_named("mina")
}

fn config_dir_named(name: &str) -> Option<PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
        let xdg = PathBuf::from(xdg);
        if xdg.is_absolute() {
            return Some(xdg.join(name));
        }
    }

    super::path::home_dir().map(|home| home.join(".config").join(name))
}

/// The directory searched for `theme = name` entries.
pub fn theme_dir() -> Option<PathBuf> {
    config_dir().map(|dir| dir.join("themes"))
}

/// The installed resources directory, used for bundled themes and assets.
///
/// `TEAL_RESOURCES_DIR` overrides the location. On Windows an installed build
/// keeps resources next to the executable (`<exe>/resources`); a source build
/// with the older `<prefix>/share/teal` layout keeps using that. Other
/// platforms keep `<prefix>/share/teal`.
pub fn resources_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("TEAL_RESOURCES_DIR") {
        return Some(PathBuf::from(dir));
    }

    let exe = std::env::current_exe().ok()?;
    let parent = exe.parent()?;

    #[cfg(windows)]
    {
        let local = parent.join("resources");
        if local.exists() {
            return Some(local);
        }
    }

    let canonical = parent.join("..").join("share").join("teal");
    if canonical.exists() {
        return Some(canonical);
    }

    // An existing pre-rebrand installation keeps its bundled resources.
    let legacy = parent.join("..").join("share").join("mina");
    if legacy.exists() {
        return Some(legacy);
    }

    #[cfg(windows)]
    return Some(parent.join("resources"));

    #[cfg(not(windows))]
    Some(canonical)
}

/// All directories searched for themes, in priority order.
///
/// The user theme directory comes first, then the legacy user theme directory
/// from the pre-rebrand location, then the installed resources directory.
/// Directories that do not exist are still returned; callers check for the
/// file itself.
pub fn theme_dirs() -> Vec<PathBuf> {
    theme_sources().map(|(dir, _)| dir).collect()
}

/// Search directories and their labels for `+list-themes`.
pub(crate) fn theme_sources() -> impl Iterator<Item = (PathBuf, &'static str)> {
    theme_dir()
        .into_iter()
        .map(|dir| (dir, "user"))
        .chain(
            legacy_config_dir()
                .map(|dir| dir.join("themes"))
                .into_iter()
                .map(|dir| (dir, "legacy user")),
        )
        .chain(resources_dir().map(|dir| (dir.join("themes"), "resources")))
}

/// The preferred configuration file path.
///
/// `TEAL_CONFIG` overrides the default. The canonical path is
/// `~/.teal/config.toml` on Windows and `$XDG_CONFIG_HOME/teal/config.toml`
/// (or `~/.config/teal/config.toml`) elsewhere.
pub fn default_path() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("TEAL_CONFIG") {
        return Some(PathBuf::from(path));
    }

    Some(config_dir()?.join("config.toml"))
}

#[cfg(test)]
mod tests {
    use super::*;

    // Mirrors `cli/args.zig` "LineIterator".
    #[test]
    fn parses_simple_lines() {
        let parsed: Vec<_> = lines("a = 42\nb = hello\n").collect();
        assert_eq!(
            parsed,
            vec![
                Line {
                    number: 1,
                    key: "a",
                    value: Some("42")
                },
                Line {
                    number: 2,
                    key: "b",
                    value: Some("hello")
                },
            ]
        );
    }

    // Mirrors "LineIterator end in newline".
    #[test]
    fn handles_trailing_newline() {
        assert_eq!(lines("a = 42\n").count(), 1);
    }

    // Mirrors "LineIterator spaces around '='".
    #[test]
    fn trims_spaces_around_equals() {
        let parsed: Vec<_> = lines("  a   =   b  ").collect();
        assert_eq!(parsed[0].key, "a");
        assert_eq!(parsed[0].value, Some("b"));
    }

    // Mirrors "LineIterator no value".
    #[test]
    fn bare_key_has_no_value() {
        let parsed: Vec<_> = lines("font-thicken").collect();
        assert_eq!(parsed[0].key, "font-thicken");
        assert_eq!(parsed[0].value, None);
    }

    // Mirrors "LineIterator with CRLF line endings".
    #[test]
    fn handles_crlf() {
        let parsed: Vec<_> = lines("a = 1\r\nb = 2\r\n").collect();
        assert_eq!(parsed[0].value, Some("1"));
        assert_eq!(parsed[1].value, Some("2"));
    }

    #[test]
    fn skips_comments_and_blank_lines() {
        let parsed: Vec<_> = lines("# comment\n\n   \na = 1\n  # indented comment\n").collect();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].number, 4);
    }

    #[test]
    fn strips_one_layer_of_quotes() {
        let parsed: Vec<_> = lines("title = \"hello world\"\n").collect();
        assert_eq!(parsed[0].value, Some("hello world"));
    }

    #[cfg(windows)]
    #[test]
    fn creates_windows_theme_dir() {
        let root = std::env::temp_dir().join(format!("teal-user-dirs-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        ensure_user_dirs_at(&root).expect("create user dirs");
        assert!(root.join("themes").is_dir());
        let _ = fs::remove_dir_all(&root);
    }
}
