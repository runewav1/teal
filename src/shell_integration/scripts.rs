//! Embedded shell-integration scripts written to a cache directory on demand.
//!
//! The cache is content-addressed: the directory name is a compile-time hash of
//! the script bytes plus a format version. An application update that changes
//! any script therefore points at a new directory and is written exactly once;
//! startup never scans or hashes the cache. Shells are only given a path when a
//! shell is actually spawned.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

const TEAL_PS1: &str = include_str!("scripts/teal.ps1");
const GHOSTTY_BASH: &str = include_str!("scripts/ghostty.bash");
const BASH_PREEXEC: &str = include_str!("scripts/bash-preexec.sh");

/// Bump when the cache layout changes even if the script bytes do not.
const CACHE_FORMAT: &[u8] = b"teal-shell-cache-v1";

/// FNV-1a over the format marker and all embedded scripts, evaluated at
/// compile time. The resulting hash is the cache directory name.
const SHELL_CACHE_ID: u64 = {
    let mut hash = 0xcbf29ce484222325u64;
    hash = fnv1a(hash, CACHE_FORMAT);
    hash = fnv1a(hash, include_bytes!("scripts/teal.ps1"));
    hash = fnv1a(hash, include_bytes!("scripts/ghostty.bash"));
    hash = fnv1a(hash, include_bytes!("scripts/bash-preexec.sh"));
    hash
};

const fn fnv1a(mut hash: u64, bytes: &[u8]) -> u64 {
    let mut index = 0;
    while index < bytes.len() {
        hash ^= bytes[index] as u64;
        hash = hash.wrapping_mul(0x100000001b3);
        index += 1;
    }
    hash
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScriptKind {
    TealPs1,
    GhosttyBash,
    BashPreexec,
}

impl ScriptKind {
    const ALL: [Self; 3] = [Self::TealPs1, Self::GhosttyBash, Self::BashPreexec];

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

/// The directory containing the extracted scripts for this build.
///
/// Windows uses `~/.teal/cache/shell/<hash>`; other platforms use
/// `$XDG_CACHE_HOME/teal/shell/<hash>` (or `~/.cache/teal/shell/<hash>`). The
/// directory is created and populated on first use, not at application
/// startup.
pub fn cache_dir() -> Option<PathBuf> {
    let root = cache_root()?;
    ensure_cache(&root).ok()
}

#[cfg(windows)]
fn cache_root() -> Option<PathBuf> {
    crate::config::file::config_dir().map(|dir| dir.join("cache").join("shell"))
}

#[cfg(not(windows))]
fn cache_root() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| crate::config::path::home_dir().map(|home| home.join(".cache")))?;
    Some(base.join("teal").join("shell"))
}

fn cache_name() -> String {
    format!("{SHELL_CACHE_ID:016x}")
}

fn all_scripts_present(dir: &Path) -> bool {
    ScriptKind::ALL
        .into_iter()
        .all(|kind| dir.join(kind.file_name()).is_file())
}

fn write_scripts(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    for kind in ScriptKind::ALL {
        fs::write(dir.join(kind.file_name()), kind.contents())?;
    }
    Ok(())
}

/// Ensure the content-addressed directory exists and contains every script.
fn ensure_cache(root: &Path) -> io::Result<PathBuf> {
    let dir = root.join(cache_name());
    if all_scripts_present(&dir) {
        return Ok(dir);
    }

    fs::create_dir_all(root)?;

    if dir.is_dir() {
        // A partial or corrupted cache for this exact content hash. Writing
        // the files in place is idempotent, and avoids deleting a directory
        // another process may be using.
        write_scripts(&dir)?;
        return Ok(dir);
    }

    let tmp = root.join(format!(".tmp-{}-{}", std::process::id(), nonce()));
    let _ = fs::remove_dir_all(&tmp);
    if let Err(err) = write_scripts(&tmp) {
        let _ = fs::remove_dir_all(&tmp);
        return Err(err);
    }

    // Another process may have created the final directory first.
    if let Err(rename_err) = fs::rename(&tmp, &dir) {
        let _ = fs::remove_dir_all(&tmp);
        if !all_scripts_present(&dir)
            && let Err(write_err) = write_scripts(&dir)
        {
            return Err(if dir.is_dir() { write_err } else { rename_err });
        }
    }

    prune_old(root, &dir);
    Ok(dir)
}

/// Best-effort removal of prior content hashes and abandoned temp dirs. This
/// runs only when a new cache directory is written, never at startup.
fn prune_old(root: &Path, keep: &Path) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path == keep {
            continue;
        }
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let is_hash = name.len() == 16 && name.bytes().all(|byte| byte.is_ascii_hexdigit());
        if is_hash || name.starts_with(".tmp-") {
            let _ = fs::remove_dir_all(&path);
        }
    }
}

fn nonce() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
}

/// Ensure the cache exists and return the path to `kind`.
pub fn ensure_script(kind: ScriptKind) -> io::Result<PathBuf> {
    let dir = cache_dir().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "no shell-integration cache directory",
        )
    })?;
    Ok(dir.join(kind.file_name()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_teal_ps1_once() {
        let path = ensure_script(ScriptKind::TealPs1).expect("write teal.ps1");
        assert!(path.ends_with("teal.ps1"));
        assert!(path.is_file());

        let dir = path.parent().expect("cache directory");
        assert!(dir.join("ghostty.bash").is_file());
        assert!(dir.join("bash-preexec.sh").is_file());
        assert_eq!(dir.file_name().unwrap().to_string_lossy().len(), 16);

        let again = ensure_script(ScriptKind::TealPs1).expect("reuse teal.ps1");
        assert_eq!(path, again);
    }
}
