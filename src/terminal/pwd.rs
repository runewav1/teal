//! Decode terminal working-directory reports into filesystem paths.
//!
//! OSC 7 (`file://` / `kitty-shell-cwd://`), ConEmu OSC 9;9, and iTerm
//! `CurrentDir` all land as raw bytes on [`crate::terminal::terminal::Terminal`].
//! This module turns those payloads into a spawnable [`PathBuf`].
//!
//! Ghostty validates the OSC 7 hostname on Unix and leaves Windows
//! unimplemented; Teal follows Partty's Windows-aware `file://` decode so
//! split/tab inheritance works with ConPTY shells.

use std::path::{Path, PathBuf};

/// A remote OSC 7 authority identifies the reporting host, not a UNC share.
/// Preserve POSIX paths even when the viewer runs on Windows.
pub(crate) fn remote_path(raw: &[u8]) -> Option<PathBuf> {
    let raw = std::str::from_utf8(raw).ok()?;
    let path = if let Some(uri) = raw
        .strip_prefix("file://")
        .or_else(|| raw.strip_prefix("FILE://"))
    {
        percent_decode(&uri[uri.find('/')?..])?
    } else if let Some(uri) = raw.strip_prefix("kitty-shell-cwd://") {
        uri[uri.find('/')?..].to_owned()
    } else {
        raw.to_owned()
    };
    (path.starts_with('/') && !path.contains('\0')).then(|| path.into())
}

#[test]
fn remote_reports_keep_posix_paths() {
    for raw in [
        "file://kiwi/a%20b",
        "file:///a%20b",
        "kitty-shell-cwd://kiwi/a b",
        "/a b",
    ] {
        assert_eq!(remote_path(raw.as_bytes()).unwrap().as_os_str(), "/a b");
    }
    assert!(remote_path(b"file://kiwi").is_none());
    assert!(remote_path(b"file://kiwi/a%00b").is_none());
}

/// Decode a ReportPwd payload into a local filesystem path.
///
/// Empty input clears the reported directory and returns `None`.
pub fn path_from_report(raw: &[u8]) -> Option<PathBuf> {
    let text = std::str::from_utf8(raw).ok()?.trim();
    if text.is_empty() {
        return None;
    }
    path_from_report_str(text)
}

/// String form of [`path_from_report`].
pub fn path_from_report_str(raw: &str) -> Option<PathBuf> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }

    if let Some(path) = parse_file_uri(raw) {
        return normalize_path(path);
    }
    if let Some(path) = parse_kitty_shell_cwd(raw) {
        return normalize_path(path);
    }

    // ConEmu OSC 9;9 and iTerm CurrentDir send a bare path.
    normalize_path(raw.to_owned())
}

fn parse_file_uri(raw: &str) -> Option<String> {
    let rest = raw
        .strip_prefix("file://")
        .or_else(|| raw.strip_prefix("FILE://"))?;
    if rest.starts_with('/') {
        // file:///C:/path or file:///posix/path
        let trimmed = rest.trim_start_matches('/');
        let decoded = percent_decode(trimmed)?;
        if is_windows_drive(&decoded) {
            Some(decoded.replace('/', "\\"))
        } else {
            Some(format!("/{decoded}"))
        }
    } else if rest.is_empty() {
        None
    } else {
        // file://server/share → UNC, or file://localhost/C:/…
        let slash = rest.find('/')?;
        let host = &rest[..slash];
        let path = &rest[slash + 1..];
        let decoded_path = percent_decode(path)?;
        if host_is_local(host) {
            if is_windows_drive(&decoded_path) {
                Some(decoded_path.replace('/', "\\"))
            } else if decoded_path.starts_with('/') {
                Some(decoded_path)
            } else {
                Some(format!("/{decoded_path}"))
            }
        } else {
            let decoded_host = percent_decode(host)?;
            Some(format!("\\\\{decoded_host}\\{decoded_path}").replace('/', "\\"))
        }
    }
}

fn parse_kitty_shell_cwd(raw: &str) -> Option<String> {
    // kitty-shell-cwd://host/path — path is not percent-encoded.
    let rest = raw.strip_prefix("kitty-shell-cwd://")?;
    let slash = rest.find('/')?;
    let path = &rest[slash..];
    if path.is_empty() || path == "/" {
        return None;
    }
    Some(path.to_owned())
}

fn host_is_local(host: &str) -> bool {
    host.is_empty()
        || host.eq_ignore_ascii_case("localhost")
        || host == "127.0.0.1"
        || host == "::1"
        || host == "[::1]"
}

const fn is_windows_drive(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

fn percent_decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16)?;
            let lo = (bytes[i + 2] as char).to_digit(16)?;
            out.push((hi * 16 + lo) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn normalize_path(path: String) -> Option<PathBuf> {
    if path.is_empty() {
        return None;
    }
    let path = if cfg!(windows) && is_windows_drive(&path) {
        path.replace('/', "\\")
    } else {
        path
    };
    Some(PathBuf::from(path))
}

/// Whether `path` looks usable as a child-process working directory.
pub fn is_spawnable_cwd(path: &Path) -> bool {
    path.is_absolute() && path.is_dir()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_windows_file_uri() {
        let path = path_from_report_str("file:///C:/Users/rune/proj").unwrap();
        assert_eq!(path, PathBuf::from(r"C:\Users\rune\proj"));
    }

    #[test]
    fn parses_windows_file_uri_with_localhost() {
        let path = path_from_report_str("file://localhost/C:/tmp").unwrap();
        assert_eq!(path, PathBuf::from(r"C:\tmp"));
    }

    #[test]
    fn parses_unc_file_uri() {
        let path = path_from_report_str("file://server/share/dir").unwrap();
        assert_eq!(path, PathBuf::from(r"\\server\share\dir"));
    }

    #[test]
    fn parses_posix_file_uri() {
        let path = path_from_report_str("file:///tmp/example").unwrap();
        assert_eq!(path, PathBuf::from("/tmp/example"));
    }

    #[test]
    fn percent_decodes_spaces() {
        let path = path_from_report_str("file:///C:/Users/rune/My%20Projects").unwrap();
        assert_eq!(path, PathBuf::from(r"C:\Users\rune\My Projects"));
    }

    #[test]
    fn parses_kitty_shell_cwd() {
        let path = path_from_report_str("kitty-shell-cwd://hostname/tmp/work").unwrap();
        assert_eq!(path, PathBuf::from("/tmp/work"));
    }

    #[test]
    fn parses_bare_windows_path() {
        let path = path_from_report_str(r"C:\Users\rune").unwrap();
        assert_eq!(path, PathBuf::from(r"C:\Users\rune"));
    }

    #[test]
    fn parses_bare_posix_path() {
        let path = path_from_report_str("/home/rune").unwrap();
        assert_eq!(path, PathBuf::from("/home/rune"));
    }

    #[test]
    fn empty_report_clears() {
        assert!(path_from_report(b"").is_none());
        assert!(path_from_report_str("").is_none());
    }
}
