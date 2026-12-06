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

/// Bump when the cache layout changes even if the script bytes do not.
const CACHE_FORMAT: &[u8] = b"teal-shell-cache-v2";

const SCRIPTS: &[(&str, &[u8])] = &[
    ("teal.ps1", include_bytes!("scripts/teal.ps1")),
    ("ghostty.bash", include_bytes!("scripts/ghostty.bash")),
    ("bash-preexec.sh", include_bytes!("scripts/bash-preexec.sh")),
    (
        "fish/vendor_conf.d/teal.fish",
        include_bytes!("scripts/fish/vendor_conf.d/teal.fish"),
    ),
    (
        "elvish/lib/teal-integration.elv",
        include_bytes!("scripts/elvish/lib/teal-integration.elv"),
    ),
    ("zsh/.zshenv", include_bytes!("scripts/zsh/.zshenv")),
    ("zsh/teal.zsh", include_bytes!("scripts/zsh/teal.zsh")),
    ("teal.nu", include_bytes!("scripts/teal.nu")),
];

/// FNV-1a over the format marker and all embedded scripts, evaluated at
/// compile time. The resulting hash is the cache directory name.
const SHELL_CACHE_ID: u64 = {
    let mut hash = fnv1a(0xcbf29ce484222325u64, CACHE_FORMAT);
    let mut index = 0;
    while index < SCRIPTS.len() {
        let (path, contents) = SCRIPTS[index];
        hash = fnv1a(hash, path.as_bytes());
        hash = fnv1a(hash, contents);
        index += 1;
    }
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
    SCRIPTS.iter().all(|(path, _)| dir.join(path).is_file())
}

fn write_scripts(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    for (path, contents) in SCRIPTS {
        let path = dir.join(path);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, contents)?;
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

    Ok(dir)
}

fn nonce() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_teal_ps1_once() {
        let dir = cache_dir().expect("write integration scripts");
        let path = dir.join("teal.ps1");
        assert!(path.ends_with("teal.ps1"));
        assert!(path.is_file());

        assert!(all_scripts_present(&dir));
        assert_eq!(dir.file_name().unwrap().to_string_lossy().len(), 16);

        assert_eq!(Some(dir), cache_dir());
    }
}
