//! Match path text without consulting the host filesystem or interpreting
//! terminal-supplied paths as local. POSIX heuristics follow Ghostty's
//! `src/config/url.zig`; Windows syntax is recognized on every host.

use std::ops::Range;

use super::url_word;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Shape {
    Explicit,
    Bare,
}

#[cfg(test)]
pub(super) fn ranges(line: &str) -> impl Iterator<Item = Range<usize>> + '_ {
    ranges_with_filenames(line, false)
}

pub(super) fn ranges_with_filenames(
    line: &str,
    filenames: bool,
) -> impl Iterator<Item = Range<usize>> + '_ {
    let classify = move |name: &str| {
        shape(name).or_else(|| {
            (filenames && !name.contains(sep) && contains_extension(name)).then_some(Shape::Bare)
        })
    };
    let mut end = 0;
    let mut after_path_char = false;
    line.char_indices().filter_map(move |(start, ch)| {
        let boundary = !after_path_char;
        after_path_char = path_char(ch) && !matches!(ch, ':' | ';' | '!' | '?');
        if start < end || !boundary {
            return None;
        }
        let rest = &line[start..];
        if matches!(ch, '"' | '\'' | '`') {
            let inner_start = start + ch.len_utf8();
            if let Some((inner, _)) = line[inner_start..].split_once(ch)
                && !inner.chars().any(char::is_control)
                && classify(inner).is_some()
            {
                let inner_end = inner_start + inner.len();
                end = inner_end + ch.len_utf8();
                return Some(inner_start..inner_end);
            }
            return None;
        }

        if !path_char(ch) {
            return None;
        }
        let first = token(rest);
        // Do not retry a rejected token at each punctuation character in it.
        end = start + first.len();
        let name = trim(first);
        let shape = classify(name)?;
        let mut length = first.len();
        if shape == Shape::Explicit {
            let dotted = contains_extension(name);
            // Ghostty admits spaces in rooted paths, but a file-like path
            // only extends into a following word with more path syntax.
            while !rest[..length].ends_with([':', ';', '!', '?'])
                && let Some(next) = rest[length..].strip_prefix(' ')
            {
                let word = token(next);
                let name = trim(word);
                if name.is_empty()
                    || explicit_prefix(name)
                    || (dotted && (filenames || (!name.contains(sep) && !contains_extension(name))))
                {
                    break;
                }
                length += 1 + word.len();
            }
        }
        end = start + length;
        Some(start..start + trim(&rest[..length]).len())
    })
}

fn sep(ch: char) -> bool {
    matches!(ch, '/' | '\\')
}

fn path_char(ch: char) -> bool {
    matches!(
        ch,
        '-' | '.'
            | '~'
            | ':'
            | '/'
            | '\\'
            | '?'
            | '#'
            | '@'
            | '!'
            | '$'
            | '&'
            | '*'
            | '+'
            | ';'
            | '='
            | '%'
            | '{'
            | '}'
    ) || url_word(ch)
}

fn token(text: &str) -> &str {
    let end = text.find(|ch| !path_char(ch)).unwrap_or(text.len());
    &text[..end]
}

fn trim(text: &str) -> &str {
    let text = text.trim_end_matches([':', ';', '!', '?']);
    if text == "."
        || text == ".."
        || text
            .rsplit_once(sep)
            .is_some_and(|(_, last)| matches!(last, "." | ".."))
    {
        return text;
    }
    text.trim_end_matches(['.', ':', ';', '!', '?'])
}

fn contains_extension(text: &str) -> bool {
    text.split(sep).any(|component| {
        component
            .split_once('.')
            .is_some_and(|(_, tail)| tail.chars().any(|ch| ch != '.'))
    })
}

fn drive(text: &str) -> bool {
    matches!(text.as_bytes(), [letter, b':', ..] if letter.is_ascii_alphabetic())
}

fn network(text: &str) -> bool {
    let Some(rest) = text.strip_prefix(r"\\").or_else(|| text.strip_prefix("//")) else {
        return false;
    };
    let mut components = rest.split(sep);
    matches!((components.next(), components.next()), (Some(host), Some(share)) if !host.is_empty() && !share.is_empty())
}

fn variable(text: &str) -> bool {
    let mut components = text.split(sep);
    components.any(|part| {
        let name = if let Some(name) = part.strip_prefix("${").and_then(|s| s.strip_suffix('}')) {
            name
        } else if let Some(name) = part.strip_prefix('$') {
            name
        } else if let Some(name) = part.strip_prefix('%').and_then(|s| s.strip_suffix('%')) {
            name
        } else {
            return false;
        };
        let mut bytes = name.bytes();
        bytes
            .next()
            .is_some_and(|first| first.is_ascii_alphabetic() || first == b'_')
            && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    })
}

fn explicit_prefix(text: &str) -> bool {
    text.starts_with(sep)
        || drive(text)
        || text.split_once(sep).is_some_and(|(first, _)| {
            first == "."
                || first == ".."
                || first.starts_with(['~', '$', '%'])
                || remote_prefix(first)
        })
}

fn shape(text: &str) -> Option<Shape> {
    if drive(text) {
        return (text.len() > 2).then_some(Shape::Explicit);
    }
    if text.starts_with("//") || text.starts_with(r"\\") {
        return network(text).then_some(Shape::Explicit);
    }
    let (first, rest) = text.split_once(sep)?;
    if rest.is_empty() {
        return None;
    }
    if first.is_empty()
        || matches!(first, "." | "..")
        || first.starts_with(['~', '.'])
        || remote_prefix(first)
        || variable(text)
    {
        return Some(Shape::Explicit);
    }
    if !first.chars().next().is_some_and(url_word) || first.contains(['$', '~']) {
        return None;
    }
    if text.contains('\\') || contains_extension(text) {
        Some(Shape::Bare)
    } else {
        None
    }
}

// Explicit scp-style user@host:/path. Keep the host in the copied text.
fn remote_prefix(first: &str) -> bool {
    let Some((user, host)) = first
        .strip_suffix(':')
        .and_then(|part| part.split_once('@'))
    else {
        return false;
    };
    [user, host].into_iter().all(|part| {
        !part.is_empty()
            && part
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_ghostty_posix_path_examples() {
        for (line, expected) in [
            ("See /etc/hosts.", "/etc/hosts"),
            ("./space middle", "./space middle"),
            ("/tmp/test folder/file.txt", "/tmp/test folder/file.txt"),
            ("/tmp/test  folder/file.txt", "/tmp/test"),
            ("diff --git a/src/file.zig b/src/file.zig", "a/src/file.zig"),
            ("/tmp/foo /tmp/bar", "/tmp/foo"),
            (
                "lib/ghostty/terminal.zig:42:10",
                "lib/ghostty/terminal.zig:42:10",
            ),
            ("src/foo.c,baz.txt", "src/foo.c"),
            ("open ~/Documents/notes.md please", "~/Documents/notes.md"),
            (
                "Shift+Cmd+click ~/.config/ghostty/config again.",
                "~/.config/ghostty/config",
            ),
            (
                "project dir: $PWD/src/ghostty/main.zig",
                "$PWD/src/ghostty/main.zig",
            ),
            ("foo/$BAR/baz", "foo/$BAR/baz"),
            ("foo.local/share", "foo.local/share"),
            ("./Downloads: Operation not permitted", "./Downloads"),
            ("cd ../../..", "../../.."),
            ("ls ~/.", "~/."),
        ] {
            let range = ranges(line)
                .next()
                .unwrap_or_else(|| panic!("no path in {line:?}"));
            assert_eq!(&line[range], expected, "{line:?}");
        }
        for line in [
            "foo/bar",
            "$10/bar.txt",
            "foo$BAR/baz.txt",
            "foo~/bar.txt",
            "//foo",
            "see foo/bar.",
        ] {
            assert_eq!(ranges(line).next(), None, "{line:?}");
        }
    }

    #[test]
    fn recognizes_path_syntax_independent_of_host() {
        for (line, expected) in [
            (
                r#"Open "C:\Program Files (x86)\app\main.rs""#,
                r"C:\Program Files (x86)\app\main.rs",
            ),
            (
                r"C:\Program Files\app\main.rs:42:10",
                r"C:\Program Files\app\main.rs:42:10",
            ),
            (r"C:/src/main.rs", "C:/src/main.rs"),
            (r"X:relative\main.rs", r"X:relative\main.rs"),
            (
                r"\\wsl.localhost\Ubuntu\home\rune\main.rs",
                r"\\wsl.localhost\Ubuntu\home\rune\main.rs",
            ),
            (
                r"\\?\UNC\server\share\folder",
                r"\\?\UNC\server\share\folder",
            ),
            ("//server/share/dir", "//server/share/dir"),
            (
                r"%USERPROFILE%\Documents\notes.txt",
                r"%USERPROFILE%\Documents\notes.txt",
            ),
            (r"..\src\main.rs", r"..\src\main.rs"),
            (r"\Windows\System32", r"\Windows\System32"),
            (
                "`${HOME}/My Documents/notebook`",
                "${HOME}/My Documents/notebook",
            ),
            (
                "read '/Users/me/Notes (old)/draft.md'",
                "/Users/me/Notes (old)/draft.md",
            ),
            (
                "rune@kiwi:/srv/project/main.rs",
                "rune@kiwi:/srv/project/main.rs",
            ),
        ] {
            let range = ranges(line)
                .next()
                .unwrap_or_else(|| panic!("no path in {line:?}"));
            assert_eq!(&line[range], expected, "{line:?}");
        }
    }
}
