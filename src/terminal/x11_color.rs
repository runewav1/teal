//! The X11 named colors.
//!
//! The color data is the X11 project's `rgb.txt`, embedded at compile time and
//! parsed once on first use. Names are matched case-insensitively.
//!
//! This is a port of `src/terminal/x11_color.zig`.

use std::collections::HashMap;
use std::sync::LazyLock;

use super::color::RGB;

/// The `rgb.txt` file from the X11 project.
///
/// Sourced from <https://gitlab.freedesktop.org/xorg/app/rgb>. The data is
/// licensed under the MIT/X11 license while this file is licensed under the
/// same license as the rest of the project.
const DATA: &str = include_str!("res/rgb.txt");

/// A single X11 color entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Entry {
    /// The color name, exactly as it appears in `rgb.txt`.
    pub name: &'static str,

    /// The color value.
    pub color: RGB,
}

/// All X11 colors in `rgb.txt` file order.
///
/// This is kept in file order because callers such as a C API may want a
/// stable order and the original spelling of names. Lookups should use
/// [`get`], which is case-insensitive.
pub static ENTRIES: LazyLock<Vec<Entry>> = LazyLock::new(|| {
    let mut entries = Vec::new();

    for raw_line in DATA.split('\n') {
        // Trim \r so this works with both LF and CRLF line endings, since git
        // may convert rgb.txt to CRLF on Windows checkouts.
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if line.is_empty() {
            continue;
        }

        // The format is fixed-width: three space-padded decimal fields
        // followed by a tab-separated name.
        let bytes = line.as_bytes();
        assert!(bytes.len() >= 12, "malformed rgb.txt line: {line:?}");

        let r = parse_component(&line[0..3]);
        let g = parse_component(&line[4..7]);
        let b = parse_component(&line[8..11]);
        let name = line[12..].trim_matches([' ', '\t']);

        entries.push(Entry {
            name,
            color: RGB::new(r, g, b),
        });
    }

    entries
});

/// The map of all available X11 colors, keyed by lowercased name.
static MAP: LazyLock<HashMap<String, RGB>> = LazyLock::new(|| {
    let mut map = HashMap::with_capacity(ENTRIES.len());
    for entry in ENTRIES.iter() {
        map.insert(entry.name.to_ascii_lowercase(), entry.color);
    }
    map
});

/// Return the color for an X11 color name, case-insensitively.
pub fn get(name: &str) -> Option<RGB> {
    MAP.get(&name.to_ascii_lowercase()).copied()
}

fn parse_component(field: &str) -> u8 {
    field.trim_matches(' ').parse::<u8>().unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rgb(r: u8, g: u8, b: u8) -> RGB {
        RGB::new(r, g, b)
    }

    #[test]
    fn lookup() {
        assert_eq!(None, get("nosuchcolor"));
        assert_eq!(Some(rgb(255, 255, 255)), get("white"));
        assert_eq!(Some(rgb(0, 250, 154)), get("medium spring green"));
        assert_eq!(Some(rgb(34, 139, 34)), get("ForestGreen"));
        assert_eq!(Some(rgb(34, 139, 34)), get("FoReStGReen"));
        assert_eq!(Some(rgb(0, 0, 0)), get("black"));
        assert_eq!(Some(rgb(255, 0, 0)), get("red"));
        assert_eq!(Some(rgb(0, 255, 0)), get("green"));
        assert_eq!(Some(rgb(0, 0, 255)), get("blue"));
        assert_eq!(Some(rgb(255, 255, 255)), get("white"));
        assert_eq!(Some(rgb(124, 252, 0)), get("lawngreen"));
        assert_eq!(Some(rgb(0, 250, 154)), get("mediumspringgreen"));
        assert_eq!(Some(rgb(34, 139, 34)), get("forestgreen"));
    }

    #[test]
    fn entries() {
        assert!(ENTRIES.len() > 700);
        for entry in ENTRIES.iter() {
            assert_eq!(Some(entry.color), get(entry.name));
        }
        assert_eq!("snow", ENTRIES[0].name);
    }
}
