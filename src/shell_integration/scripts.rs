//! Embedded shell-integration scripts written to a cache directory on demand.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

const TEAL_PS1: &str = include_str!("scripts/teal.ps1");
const GHOSTTY_BASH: &str = include_str!("scripts/ghostty.bash");
const BASH_PREEXEC: &str = include_str!("scripts/bash-preexec.sh");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScriptKind {
    TealPs1,
    GhosttyBash,
    BashPreexec,
}

impl ScriptKind {
    const fn file_name(self) -> &'static str {
        match self {
            Self::TealPs1 => "teal.ps1",
            Self::GhosttyBash => "ghostty.bash",
            Self::BashPreexec => "bash-preexec.sh",
        }
    }

    const fn contents(self) -> &'static str {
        match self {
            Self::TealPs1 => TEAL_PS1,
            Self::GhosttyBash => GHOSTTY_BASH,
            Self::BashPreexec => BASH_PREEXEC,
        }
    }
}

/// Directory for extracted scripts.
///
/// `TEAL_RESOURCES_DIR/cache/shell-integration` when that variable is set. On
/// Windows the installed layout uses `<exe>/resources/cache/shell-integration`
/// (Scoop persists `resources/cache` across updates); a source build with the
/// older `<prefix>/share/teal` layout uses that directory. Other platforms
/// keep `$XDG_DATA_HOME/teal/shell-integration` (or
/// `~/.local/share/teal/shell-integration`).
pub fn cache_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("TEAL_RESOURCES_DIR") {
        let dir = PathBuf::from(dir).join("cache").join("shell-integration");
        if ensure_dir(&dir).is_ok() {
            return Some(dir);
        }
    }

    cache_dir_default()
}

#[cfg(windows)]
fn cache_dir_default() -> Option<PathBuf> {
    let dir = crate::config::file::resources_dir()?
        .join("cache")
        .join("shell-integration");
    ensure_dir(&dir).ok().map(|()| dir)
}

#[cfg(not(windows))]
fn cache_dir_default() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share"))
        })?;
    let dir = base.join("teal").join("shell-integration");
    ensure_dir(&dir).ok()?;
    Some(dir)
}

/// Write `kind` to the cache if missing or contents changed; return its path.
pub fn ensure_script(kind: ScriptKind) -> io::Result<PathBuf> {
    let dir = cache_dir().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "no shell-integration cache directory",
        )
    })?;
    let path = dir.join(kind.file_name());
    let contents = kind.contents();
    match fs::read_to_string(&path) {
        Ok(existing) if existing == contents => {}
        _ => {
            let tmp = dir.join(format!("{}.tmp", kind.file_name()));
            fs::write(&tmp, contents)?;
            fs::rename(&tmp, &path).or_else(|_| {
                fs::copy(&tmp, &path)?;
                fs::remove_file(&tmp)
            })?;
        }
    }
    Ok(path)
}

fn ensure_dir(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_teal_ps1_once() {
        let path = ensure_script(ScriptKind::TealPs1).expect("write teal.ps1");
        assert!(path.ends_with("teal.ps1"));
        assert!(path.is_file());
        let again = ensure_script(ScriptKind::TealPs1).expect("reuse teal.ps1");
        assert_eq!(path, again);
    }
}
