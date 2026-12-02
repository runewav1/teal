//! Cursor trail settings shared by the file and environment parsers.

use super::value::Duration;

pub const DEFAULT_DECAY: (f32, f32) = (0.1, 0.4);
pub const DEFAULT_THRESHOLD: (u32, u32) = (2, 2);

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CursorTrailConfig {
    pub stationary: Duration,
    pub decay: (f32, f32),
    pub start_threshold: (u32, u32),
    pub color: Option<[u8; 3]>,
    pub terminal_hopping: bool,
}

impl Default for CursorTrailConfig {
    fn default() -> Self {
        Self {
            stationary: Duration::from_millis(0),
            decay: DEFAULT_DECAY,
            start_threshold: DEFAULT_THRESHOLD,
            color: None,
            terminal_hopping: false,
        }
    }
}

fn pair_parts(value: &str) -> impl Iterator<Item = &str> {
    value
        .split(|c: char| c.is_whitespace() || c == ',')
        .filter(|part| !part.is_empty())
}

/// Two non-negative decay times in seconds, with `slow >= fast`.
pub fn parse_decay(value: &str) -> Option<(f32, f32)> {
    let mut parts = pair_parts(value);
    let fast: f32 = parts.next()?.parse().ok()?;
    let slow: f32 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || !fast.is_finite() || !slow.is_finite() || fast < 0.0 || slow < 0.0
    {
        return None;
    }
    Some((fast, slow.max(fast)))
}

/// One threshold for both axes or separate X and Y cell counts.
pub fn parse_start_threshold(value: &str) -> Option<(u32, u32)> {
    let mut parts = pair_parts(value);
    let x: u32 = parts.next()?.parse().ok()?;
    let y = match parts.next() {
        Some(y) => y.parse().ok()?,
        None => x,
    };
    parts.next().is_none().then_some((x, y))
}

/// `none` uses the cursor color; otherwise accept `RRGGBB` or `#RRGGBB`.
pub fn parse_color(value: &str) -> Option<Option<[u8; 3]>> {
    if value.eq_ignore_ascii_case("none") {
        return Some(None);
    }
    let hex = value.strip_prefix('#').unwrap_or(value);
    if hex.len() != 6 || !hex.is_ascii() {
        return None;
    }
    let channel = |i: usize| u8::from_str_radix(&hex[i..i + 2], 16).ok();
    Some(Some([channel(0)?, channel(2)?, channel(4)?]))
}
