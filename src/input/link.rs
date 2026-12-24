//! Terminal link matching. Like Ghostty, match the logical line under the
//! pointer and use the formatter's byte-to-cell map for soft wraps and Unicode.

use std::ops::Range;

use swash::text::{Category, Codepoint};

use crate::terminal::{
    page::Wide,
    point::{Coordinate, Point, Tag},
    render::CellSet,
    screen::{Screen, SelectLine, SelectionString},
};

mod path;
mod scan;
pub(crate) use scan::{Occurrence, scan};

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Target {
    Url(String),
    Path(String),
}

impl Target {
    pub fn uri(uri: String) -> Self {
        if uri
            .get(..5)
            .is_some_and(|part| part.eq_ignore_ascii_case("file:"))
        {
            Self::Path(uri)
        } else {
            Self::Url(uri)
        }
    }

    pub fn into_text(self) -> String {
        match self {
            Self::Url(text) | Self::Path(text) => text,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Link {
    pub target: Target,
    pub cells: CellSet,
}

pub(crate) fn detect(screen: &mut Screen, point: Coordinate, visible_rows: u32) -> Option<Link> {
    if point.y >= visible_rows {
        return None;
    }
    let mut pin = screen.pages.pin(Point::Viewport(point))?;
    let cell = screen.pages.pin_cell(pin);
    if cell.wide() == Wide::SpacerTail {
        pin.x = pin.x.checked_sub(1)?;
    } else if !cell.has_text() || char::from_u32(cell.codepoint()).is_some_and(char::is_whitespace)
    {
        return None;
    }
    // Bound scanning and formatting when a program floods the terminal with
    // one very long logical line.
    let rows = (16_384 / usize::from(screen.pages.cols).max(1)).max(1);
    let line = screen.select_line_bounded(
        SelectLine {
            whitespace: None,
            ..SelectLine::new(pin)
        },
        rows,
    )?;

    let line = screen.selection_string_map(SelectionString {
        sel: line,
        trim: false,
    });
    let under_pointer = |range: &Range<usize>| {
        range
            .clone()
            .any(|offset| line.map.get(offset) == Some(pin))
    };
    let (range, is_uri) = ranges(&line.string, false).find(|(range, _)| under_pointer(range))?;
    let target = detected_target(&line.string[range.clone()], is_uri);
    let mut cells = CellSet::new();
    let mut previous = None;
    let mut row = None;
    let mut viewport_y = None;
    for current in range.filter_map(|offset| line.map.get(offset)) {
        if previous.replace(current) == Some(current) {
            continue;
        }
        if row != Some((current.node, current.y)) {
            row = Some((current.node, current.y));
            viewport_y = screen
                .pages
                .point_from_pin(Tag::Viewport, current)
                .map(|p| p.coord().y);
        }
        let Some(y) = viewport_y else {
            continue;
        };
        if y >= visible_rows {
            break;
        }
        let point = Coordinate { x: current.x, y };
        cells.insert(point);
        let cell = screen.pages.pin_cell(current);
        if cell.wide() == Wide::Wide && point.x + 1 < screen.pages.cols {
            cells.insert(Coordinate {
                x: point.x + 1,
                y: point.y,
            });
        }
    }
    Some(Link { target, cells })
}

/// Match paths only in the gaps between URLs. The empty final range flushes
/// the trailing gap without a separate scan.
fn ranges(line: &str, filenames: bool) -> impl Iterator<Item = (Range<usize>, bool)> + '_ {
    let mut start = 0;
    url_ranges(line)
        .chain(std::iter::once(line.len()..line.len()))
        .flat_map(move |url| {
            let gap = start;
            start = url.end;
            path::ranges_with_filenames(&line[gap..url.start], filenames)
                .map(move |range| (gap + range.start..gap + range.end, false))
                .chain((!url.is_empty()).then_some((url, true)))
        })
}

fn detected_target(text: &str, is_uri: bool) -> Target {
    if !is_uri {
        Target::Path(text.to_owned())
    } else if text
        .get(..4)
        .is_some_and(|p| p.eq_ignore_ascii_case("www."))
    {
        Target::Url(format!("https://{text}"))
    } else {
        Target::uri(text.to_owned())
    }
}

const PREFIXES: &[&str] = &[
    "https://",
    "http://",
    "ftp://",
    "mailto:",
    "www.",
    "file:",
    "ssh:",
    "git://",
    "tel:",
    "magnet:",
    "ipfs://",
    "ipns://",
    "gemini://",
    "gopher://",
    "news:",
];

fn url_ranges(line: &str) -> impl Iterator<Item = Range<usize>> + '_ {
    let mut end = 0;
    let mut after_word = false;
    line.char_indices().filter_map(move |(start, ch)| {
        let starts_word = !after_word;
        after_word = ch.is_alphanumeric() || matches!(ch, '_' | '-');
        if start < end || !starts_word || !ch.is_ascii_alphabetic() {
            return None;
        }
        let rest = &line[start..];
        let prefix = PREFIXES.iter().find(|prefix| {
            rest.get(..prefix.len())
                .is_some_and(|p| p.eq_ignore_ascii_case(prefix))
        })?;
        let body_start = start + prefix.len();
        let raw = url_body(&line[body_start..]);
        let body = raw.trim_end_matches(['.', ',']);
        end = body_start + raw.len();
        if body.is_empty()
            || ((prefix.ends_with("://") || *prefix == "www.") && !has_authority(body))
        {
            return None;
        }
        Some(start..body_start + body.len())
    })
}

/// The explicit-scheme branch of Ghostty's `src/config/url.zig`:
/// IPv6 literals and runs of URL characters, with optional bracketed words.
/// Match paired delimiters and scan forward without regex backtracking.
fn url_body(body: &str) -> &str {
    let mut rest = body;
    while !rest.is_empty() {
        if let Some(after) = ipv6_segment(rest) {
            rest = after;
            continue;
        }
        let run = rest.find(|ch| !url_char(ch)).unwrap_or(rest.len());
        if run == 0 {
            break;
        }
        rest = &rest[run..];
        if let Some((inner, close)) = rest
            .strip_prefix('(')
            .map(|s| (s, ')'))
            .or_else(|| rest.strip_prefix('[').map(|s| (s, ']')))
        {
            let word = inner.find(|ch| !url_word(ch)).unwrap_or(inner.len());
            if let Some(after) = inner[word..].strip_prefix(close) {
                rest = after;
            }
        }
    }
    &body[..body.len() - rest.len()]
}

fn ipv6_segment(rest: &str) -> Option<&str> {
    let inner = rest.strip_prefix('[')?;
    let end = inner.find(|ch: char| !(ch.is_ascii_hexdigit() || ch == ':'))?;
    if end == 0 {
        return None;
    }
    let after = inner[end..].strip_prefix(']')?;
    if let Some(port) = after.strip_prefix(':') {
        let digits = port
            .find(|ch: char| !ch.is_ascii_digit())
            .unwrap_or(port.len());
        if digits != 0 {
            return Some(&port[digits..]);
        }
    }
    Some(after)
}

fn url_char(ch: char) -> bool {
    matches!(
        ch,
        '-' | '.'
            | '~'
            | ':'
            | '/'
            | '?'
            | '#'
            | '@'
            | '!'
            | '$'
            | '&'
            | '*'
            | '+'
            | ','
            | ';'
            | '='
            | '%'
    ) || url_word(ch)
}

// Oniguruma's UTF-8 \w: letters, marks, numbers, and connector punctuation.
fn url_word(ch: char) -> bool {
    if ch.is_ascii() {
        return ch.is_ascii_alphanumeric() || ch == '_';
    }
    matches!(
        ch.category(),
        Category::UppercaseLetter
            | Category::LowercaseLetter
            | Category::TitlecaseLetter
            | Category::ModifierLetter
            | Category::OtherLetter
            | Category::NonspacingMark
            | Category::SpacingMark
            | Category::EnclosingMark
            | Category::DecimalNumber
            | Category::LetterNumber
            | Category::OtherNumber
            | Category::ConnectorPunctuation
    )
}

fn has_authority(rest: &str) -> bool {
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host = authority.rsplit('@').next().unwrap_or_default();
    host.chars()
        .next()
        .is_some_and(|c| c == '[' || c.is_alphanumeric())
}

fn can_open(url: &str) -> bool {
    if url.contains('\\') || url.chars().any(|ch| ch.is_whitespace() || ch.is_control()) {
        return false;
    }
    let Some((scheme, rest)) = url.split_once(':') else {
        return false;
    };
    if scheme.eq_ignore_ascii_case("mailto") {
        return !rest.is_empty() && !rest.starts_with('/');
    }
    ["https", "http", "ftp"]
        .iter()
        .any(|s| scheme.eq_ignore_ascii_case(s))
        && rest.strip_prefix("//").is_some_and(has_authority)
}

pub(crate) fn open(url: &str) -> std::io::Result<()> {
    if !can_open(url) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "unsupported link URL",
        ));
    }

    #[cfg(windows)]
    {
        use windows::{
            Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL},
            core::{PCWSTR, w},
        };
        let wide: Vec<u16> = url.encode_utf16().chain([0]).collect();
        // SAFETY: the URI is NUL-terminated and is passed as the target, not
        // as shell or command-line syntax.
        let result = unsafe {
            ShellExecuteW(
                None,
                w!("open"),
                PCWSTR(wide.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                SW_SHOWNORMAL,
            )
        };
        if result.0 as isize <= 32 {
            return Err(std::io::Error::other(format!(
                "Windows could not open the link ({})",
                result.0 as isize
            )));
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let opener = if cfg!(target_os = "macos") {
            "open"
        } else {
            "xdg-open"
        };
        let mut child = std::process::Command::new(opener).arg(url).spawn()?;
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::terminal::{Options, Terminal};

    #[test]
    fn detects_web_links_without_surrounding_punctuation() {
        let line =
            "See (https://example.org/Rust_(language)), <HTTP://[::1]:8080/a>, or www.example.org.";
        let urls: Vec<_> = url_ranges(line).map(|range| &line[range]).collect();
        assert_eq!(
            urls,
            [
                "https://example.org/Rust_(language)",
                "HTTP://[::1]:8080/a",
                "www.example.org",
            ]
        );
        assert_eq!(url_ranges("no: https:// or file:").count(), 0);
    }

    #[test]
    fn matches_ghostty_url_examples() {
        // URL cases from Ghostty's config/url.zig. Filesystem paths are
        // matched separately from URLs.
        for (line, expected) in [
            (
                "https://example.com/foo(bar)baz more",
                "https://example.com/foo(bar)baz",
            ),
            (
                "[mode 2027](https://example.com/mode-2027)",
                "https://example.com/mode-2027",
            ),
            ("dot.http://example.com", "http://example.com"),
            ("'https://example.com'", "https://example.com"),
            (
                "https://example.com/~user/?query=1&other=2#hash and more",
                "https://example.com/~user/?query=1&other=2#hash",
            ),
            (
                "https://example.com/[foo] and more",
                "https://example.com/[foo]",
            ),
            (
                "[https://example.com/docs/Too-Many-Statements.md]",
                "https://example.com/docs/Too-Many-Statements.md",
            ),
            (
                "Serving HTTP on :: port 8000 (http://[::]:8000/)",
                "http://[::]:8000/",
            ),
            (
                "[link](http://[2001:db8::1]/docs)",
                "http://[2001:db8::1]/docs",
            ),
            (
                "https://[fe80::1234:5678:9abc]",
                "https://[fe80::1234:5678:9abc]",
            ),
            (
                "https://[2001:db8::1]:8080/api?param=value&other=123",
                "https://[2001:db8::1]:8080/api?param=value&other=123",
            ),
        ] {
            let range = url_ranges(line)
                .next()
                .unwrap_or_else(|| panic!("no link in {line:?}"));
            assert_eq!(&line[range], expected, "{line:?}");
        }
        let urls = [
            "mailto:test@example.com",
            "ftp://example.com",
            "file://example.com",
            "ssh://example.com",
            "git://example.com",
            "tel:+18005551234",
            "magnet:?xt=urn:btih:1234567890",
            "ipfs://QmSomeHashValue",
            "ipns://QmSomeHashValue",
            "gemini://example.com",
            "gopher://example.com",
            "news:comp.infosystems.www.servers.unix",
        ];
        let line = urls.join(" ");
        assert!(url_ranges(&line).map(|range| &line[range]).eq(urls));
        assert_eq!(
            url_ranges("http://[aaaaaaaaaaaaaaaaaaaaaaaaaaaa").next(),
            None
        );
    }

    #[test]
    fn url_character_rules_stop_at_non_url_punctuation() {
        for delimiter in ['|', '^', '\\', '{', '<', '\'', '”', '😀'] {
            let line = format!("https://example.org/foo{delimiter}bar");
            let range = url_ranges(&line).next().unwrap();
            assert_eq!(&line[range], "https://example.org/foo", "{line}");
        }
        let line = "(HTTPS://example.org/cafe\u{301}(界)?.), WWW.example.org/path!";
        let urls = url_ranges(line).map(|range| &line[range]);
        assert!(urls.eq([
            "HTTPS://example.org/cafe\u{301}(界)?",
            "WWW.example.org/path!"
        ]));
    }

    #[test]
    fn detected_link_maps_wrapped_rows_and_wide_cells() {
        let mut terminal = Terminal::init(Options {
            cols: 12,
            rows: 5,
            ..Options::default()
        })
        .unwrap();
        for ch in "(https://e.test/界), next".chars() {
            terminal.print(ch as u32).unwrap();
        }
        let screen = terminal.screens.active_mut();
        let rows = u32::from(screen.pages.rows);
        let link = detect(screen, Coordinate { x: 5, y: 1 }, rows).unwrap();
        assert_eq!(link.target, Target::Url("https://e.test/界".into()));
        assert!(link.cells.contains(&Coordinate { x: 1, y: 0 }));
        assert!(link.cells.contains(&Coordinate { x: 4, y: 1 }));
        assert!(link.cells.contains(&Coordinate { x: 5, y: 1 }));
        assert!(detect(screen, Coordinate { x: 0, y: 0 }, rows).is_none());
        assert!(detect(screen, Coordinate { x: 6, y: 1 }, rows).is_none());
    }

    #[test]
    fn only_known_browser_and_mail_schemes_can_open() {
        for url in [
            "HTTPS://example.org/?q=a&z=b",
            "http://[::1]/",
            "mailto:user@example.org",
        ] {
            assert!(can_open(url), "{url}");
        }
        for url in [
            "file:///C:/Windows",
            "javascript:alert(1)",
            "https:///missing-host",
            "https://host/\0",
            r"https://example.org\path",
            "custom://test",
        ] {
            assert!(!can_open(url), "{url:?}");
        }
    }

    #[test]
    fn detected_paths_and_urls_stay_separate_across_soft_wraps() {
        let mut terminal = Terminal::init(Options {
            cols: 22,
            rows: 5,
            ..Options::default()
        })
        .unwrap();
        let paths = r"C:\src\dir\main.rs:7:3 https://example.org/a file:///home/me/test.rs";
        for ch in paths.chars() {
            terminal.print(ch as u32).unwrap();
        }
        let screen = terminal.screens.active_mut();
        for (offset, expected) in [
            (4, Target::Path(r"C:\src\dir\main.rs:7:3".into())),
            (32, Target::Url("https://example.org/a".into())),
            (58, Target::Path("file:///home/me/test.rs".into())),
        ] {
            let point = Coordinate {
                x: (offset % 22) as u16,
                y: (offset / 22) as u32,
            };
            let rows = u32::from(screen.pages.rows);
            let link = detect(screen, point, rows).unwrap();
            assert_eq!(link.target, expected);
            assert!(link.cells.contains(&point));
        }
    }
}
