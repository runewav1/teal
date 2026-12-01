//! Configuration path values.
//!
//! This ports `src/config/path.zig` (`Path` and `RepeatablePath`).
//!
//! # Divergence from Ghostty
//!
//! - Paths are [`std::path::PathBuf`] values rather than sentinel strings.
//! - A leading `?` marks the path optional, exactly like upstream.
//! - `~/` is expanded on every platform, including Windows. Upstream only
//!   expands it on non-Windows because its Windows support is newer than the
//!   path code.
//! - Relative paths are joined to the base directory without resolving
//!   symlinks (`realpath`), so expansion does not require the file to exist.
//! - Environment-variable expansion is not performed; upstream does not do it
//!   for config paths either.

use std::path::{Path, PathBuf};

/// A path that may be optional.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathValue {
    /// The path must exist; a missing file is reported.
    Required(PathBuf),
    /// The path may be missing without producing a diagnostic.
    Optional(PathBuf),
}

impl PathValue {
    /// Parse a path value. Returns `None` for an empty value.
    ///
    /// A leading `?` before an optional quoted value is accepted, matching
    /// upstream.
    pub fn parse(input: &str) -> Option<Self> {
        let mut value = input;
        let optional = if let Some(rest) = value.strip_prefix('?') {
            value = rest;
            true
        } else {
            false
        };

        let value = super::value::unquote(value.trim_matches([' ', '\t']));
        if value.is_empty() {
            return None;
        }

        let path = PathBuf::from(value);
        Some(if optional {
            Self::Optional(path)
        } else {
            Self::Required(path)
        })
    }

    /// The path, regardless of optionality.
    pub fn path(&self) -> &Path {
        match self {
            Self::Required(path) | Self::Optional(path) => path,
        }
    }

    /// Whether a missing path is allowed.
    pub const fn is_optional(&self) -> bool {
        matches!(self, Self::Optional(_))
    }

    /// Make the path absolute relative to `base`.
    ///
    /// `~`, `~/`, and `~\` expand to the user's home directory. Absolute paths
    /// are left alone. Other paths are joined to `base` and normalized
    /// lexically.
    pub fn expand(&mut self, base: &Path) {
        let path = match self {
            Self::Required(path) | Self::Optional(path) => path.clone(),
        };

        if path.is_absolute() {
            return;
        }

        let expanded = if let Ok(rest) = path.strip_prefix("~/") {
            home_dir().map(|home| home.join(rest)).unwrap_or(path)
        } else if let Ok(rest) = path.strip_prefix("~\\") {
            home_dir().map(|home| home.join(rest)).unwrap_or(path)
        } else {
            base.join(path)
        };

        let expanded = normalize(&expanded);
        *self = match self {
            Self::Required(_) => Self::Required(expanded),
            Self::Optional(_) => Self::Optional(expanded),
        };
    }
}

/// Return the user's home directory.
pub fn home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        if let Some(home) = std::env::var_os("USERPROFILE") {
            return Some(PathBuf::from(home));
        }
        let drive = std::env::var_os("HOMEDRIVE");
        let path = std::env::var_os("HOMEPATH");
        if let (Some(drive), Some(path)) = (drive, path) {
            let mut home = PathBuf::from(drive);
            home.push(path);
            return Some(home);
        }
    }

    std::env::var_os("HOME").map(PathBuf::from)
}

/// Remove `.` and resolve `..` lexically.
fn normalize(path: &Path) -> PathBuf {
    let mut result = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if !result.pop() {
                    result.push("..");
                }
            }
            other => result.push(other.as_os_str()),
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    // Mirrors the `Path.parse` cases in `config/path.zig`.
    #[test]
    fn parses_required_and_optional_paths() {
        assert_eq!(
            PathValue::parse("config.1"),
            Some(PathValue::Required(PathBuf::from("config.1")))
        );
        assert_eq!(
            PathValue::parse("?config.2"),
            Some(PathValue::Optional(PathBuf::from("config.2")))
        );
        assert_eq!(
            PathValue::parse("\"?config.3\""),
            Some(PathValue::Required(PathBuf::from("?config.3")))
        );
        assert_eq!(PathValue::parse(""), None);
        assert_eq!(PathValue::parse("?"), None);
        assert_eq!(PathValue::parse("\"\""), None);
    }

    #[test]
    fn expands_relative_paths_against_the_base() {
        let base = if cfg!(windows) {
            PathBuf::from(r"C:\configs")
        } else {
            PathBuf::from("/configs")
        };
        let mut value = PathValue::Required(PathBuf::from("sub/config"));
        value.expand(&base);
        assert_eq!(value.path(), base.join("sub").join("config"));
    }

    #[test]
    fn normalizes_parent_components() {
        let base = if cfg!(windows) {
            PathBuf::from(r"C:\configs")
        } else {
            PathBuf::from("/configs")
        };
        let mut value = PathValue::Required(PathBuf::from("../other/config"));
        value.expand(&base);
        let expected = if cfg!(windows) {
            PathBuf::from(r"C:\other\config")
        } else {
            PathBuf::from("/other/config")
        };
        assert_eq!(value.path(), expected);
    }

    #[test]
    fn absolute_paths_are_unchanged() {
        let absolute = if cfg!(windows) {
            PathBuf::from(r"C:\already\absolute")
        } else {
            PathBuf::from("/already/absolute")
        };
        let mut value = PathValue::Required(absolute.clone());
        value.expand(Path::new("ignored"));
        assert_eq!(value.path(), absolute);
    }
}
