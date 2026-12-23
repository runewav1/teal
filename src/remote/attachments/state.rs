//! Viewer defaults: a sequence of (tag, little-endian u16 length, bytes).
//! Each group replaces its defaults in full. Unknown groups are skippable.

use std::io::{self, Read};

use super::{check_size, invalid};
use crate::config::{Config, CursorStyle};
use crate::session::{Theme, theme::Defaults};
use crate::terminal::color::{DEFAULT, RGB, TerminalColor};

pub(crate) const LIMIT: usize = 1024;
const GRID: u8 = 1;
const COLORS: u8 = 2;
const PALETTE: u8 = 3;
const CURSOR: u8 = 4;
const CWD: u8 = 5;
// Tag 6 was the experimental inline upload protocol.
const FILE_DROPS: u8 = 7;
const RESUMABLE: u8 = 8;
const CREATE: u8 = 9;

pub type Grid = (u16, u16, u32, u32);

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct State {
    pub grid: Option<Grid>,
    pub theme: Theme,
    pub cwd: Option<String>,
    pub file_drops: bool,
    pub resumable: bool,
    pub create: bool,
}

impl State {
    pub(crate) fn frame(&self) -> io::Result<Vec<u8>> {
        let bytes = self.encode()?;
        let mut frame = Vec::with_capacity(bytes.len() + 2);
        frame.extend((bytes.len() as u16).to_le_bytes());
        frame.extend(bytes);
        Ok(frame)
    }

    pub(crate) fn read(reader: &mut impl Read) -> io::Result<Self> {
        let mut len = [0; 2];
        reader.read_exact(&mut len)?;
        let bytes = super::read_payload(reader, u16::from_le_bytes(len).into(), LIMIT)?;
        Self::decode(&bytes)
    }

    pub fn new(grid: Grid, config: &Config) -> Self {
        Self {
            grid: Some(grid),
            theme: Theme::from_config(config),
            cwd: None,
            file_drops: true,
            resumable: false,
            create: false,
        }
    }

    pub fn encode(&self) -> io::Result<Vec<u8>> {
        let mut out = Vec::with_capacity(128);
        if let Some((cols, rows, w, h)) = self.grid {
            validate_grid((cols, rows, w, h))?;
            section(&mut out, GRID, |out| {
                for value in [cols, rows, w as u16, h as u16] {
                    out.extend(value.to_le_bytes());
                }
            });
        }
        if let Some(c) = self.theme.colors {
            section(&mut out, COLORS, |out| {
                rgb(out, c.foreground);
                rgb(out, c.background);
                for color in [
                    c.cursor,
                    c.cursor_text,
                    c.selection_foreground,
                    c.selection_background,
                ] {
                    match color {
                        None => out.push(0),
                        Some(TerminalColor::CellForeground) => out.push(1),
                        Some(TerminalColor::CellBackground) => out.push(2),
                        Some(TerminalColor::Rgb(value)) => {
                            out.push(3);
                            rgb(out, value);
                        }
                    }
                }
            });
        }
        if let Some(palette) = &self.theme.palette {
            section(&mut out, PALETTE, |out| {
                // Sparse entries always refer to the built-in palette, never
                // the previous viewer's palette. At 192 changes RGB is cheaper.
                let changed = palette.iter().zip(&DEFAULT).filter(|(a, b)| a != b).count();
                let full = changed >= 192;
                out.push(u8::from(full));
                for (i, &color) in palette.iter().enumerate() {
                    if !full {
                        if color == DEFAULT[i] {
                            continue;
                        }
                        out.push(i as u8);
                    }
                    rgb(out, color);
                }
            });
        }
        if let Some((style, blink)) = self.theme.cursor {
            let shape = match style {
                CursorStyle::Block => 0,
                CursorStyle::Bar => 1,
                CursorStyle::Underline => 2,
                CursorStyle::BlockHollow => 3,
            };
            section(&mut out, CURSOR, |out| out.extend([shape, u8::from(blink)]));
        }
        if self.file_drops {
            section(&mut out, FILE_DROPS, |_| {});
        }
        if self.resumable {
            section(&mut out, RESUMABLE, |_| {});
        }
        if self.create {
            section(&mut out, CREATE, |_| {});
        }
        // Optional spawn hint. Keep the frame readable by older services.
        if let Some(path) = &self.cwd
            && out.len() + 3 + path.len() <= LIMIT
        {
            section(&mut out, CWD, |out| out.extend(path.as_bytes()));
        }
        check_size(out.len(), LIMIT)?;
        Ok(out)
    }

    pub fn decode(mut bytes: &[u8]) -> io::Result<Self> {
        check_size(bytes.len(), LIMIT)?;
        let mut state = Self::default();
        let mut seen = [false; 256];
        while !bytes.is_empty() {
            let [tag, lo, hi] = take(&mut bytes)?;
            let mut data = bytes
                .split_off(..usize::from(u16::from_le_bytes([lo, hi])))
                .ok_or_else(malformed)?;
            if std::mem::replace(&mut seen[tag as usize], true) {
                return Err(malformed());
            }
            match tag {
                GRID => {
                    let mut value = || take(&mut data).map(u16::from_le_bytes);
                    let grid = (value()?, value()?, value()?.into(), value()?.into());
                    validate_grid(grid)?;
                    state.grid = Some(grid);
                }
                COLORS => {
                    state.theme.colors = Some(Defaults {
                        foreground: read_rgb(&mut data)?,
                        background: read_rgb(&mut data)?,
                        cursor: read_color(&mut data)?,
                        cursor_text: read_color(&mut data)?,
                        selection_foreground: read_color(&mut data)?,
                        selection_background: read_color(&mut data)?,
                    });
                }
                PALETTE => {
                    let mut palette = Box::new(DEFAULT);
                    match take(&mut data)? {
                        [0] => {
                            let mut previous = None;
                            while !data.is_empty() {
                                let [index] = take(&mut data)?;
                                if previous >= Some(index) {
                                    return Err(malformed());
                                }
                                previous = Some(index);
                                palette[index as usize] = read_rgb(&mut data)?;
                            }
                        }
                        [1] => {
                            for color in palette.iter_mut() {
                                *color = read_rgb(&mut data)?;
                            }
                        }
                        _ => return Err(malformed()),
                    }
                    state.theme.palette = Some(palette);
                }
                CURSOR => {
                    let [shape, blink] = take(&mut data)?;
                    let style = match shape {
                        0 => CursorStyle::Block,
                        1 => CursorStyle::Bar,
                        2 => CursorStyle::Underline,
                        3 => CursorStyle::BlockHollow,
                        _ => return Err(malformed()),
                    };
                    if blink > 1 {
                        return Err(malformed());
                    }
                    state.theme.cursor = Some((style, blink == 1));
                }
                FILE_DROPS => state.file_drops = true,
                RESUMABLE => state.resumable = true,
                CREATE => state.create = true,
                CWD => {
                    let path = std::str::from_utf8(data).map_err(|_| malformed())?;
                    if !path.starts_with('/') || path.contains('\0') {
                        return Err(malformed());
                    }
                    state.cwd = Some(path.to_owned());
                    continue;
                }
                _ => continue,
            }
            if !data.is_empty() {
                return Err(malformed());
            }
        }
        Ok(state)
    }
}

fn validate_grid((cols, rows, w, h): Grid) -> io::Result<()> {
    if cols == 0
        || rows == 0
        || u32::from(cols) * u32::from(rows) > 1_048_576
        || !(1..=65535).contains(&w)
        || !(1..=65535).contains(&h)
    {
        return Err(invalid("invalid viewer geometry"));
    }
    Ok(())
}

fn section(out: &mut Vec<u8>, tag: u8, write: impl FnOnce(&mut Vec<u8>)) {
    out.push(tag);
    let start = out.len();
    out.extend([0, 0]);
    write(out);
    let length = (out.len() - start - 2) as u16;
    out[start..start + 2].copy_from_slice(&length.to_le_bytes());
}

fn rgb(out: &mut Vec<u8>, color: RGB) {
    out.extend([color.r, color.g, color.b]);
}

fn malformed() -> io::Error {
    invalid("invalid viewer terminal state")
}

fn take<const N: usize>(data: &mut &[u8]) -> io::Result<[u8; N]> {
    let mut bytes = [0; N];
    data.read_exact(&mut bytes)?;
    Ok(bytes)
}

fn read_rgb(data: &mut &[u8]) -> io::Result<RGB> {
    let [r, g, b] = take(data)?;
    Ok(RGB::new(r, g, b))
}

fn read_color(data: &mut &[u8]) -> io::Result<Option<TerminalColor>> {
    Ok(match take(data)? {
        [0] => None,
        [1] => Some(TerminalColor::CellForeground),
        [2] => Some(TerminalColor::CellBackground),
        [3] => Some(TerminalColor::Rgb(read_rgb(data)?)),
        _ => return Err(malformed()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directory_is_optional_and_never_displaces_viewer_state() {
        let mut state = State::new((80, 24, 8, 16), &Config::default());
        state.cwd = Some("/tmp/日本語 'project'".into());
        assert_eq!(State::decode(&state.encode().unwrap()).unwrap(), state);
        state.cwd = Some("/".repeat(LIMIT));
        let decoded = State::decode(&state.encode().unwrap()).unwrap();
        state.cwd = None;
        assert_eq!(decoded, state);
        assert!(State::decode(&[CWD, 1, 0, b'.']).is_err());
    }

    #[test]
    fn sparse_and_full_themes_round_trip() {
        let mut config = Config::default();
        config.colors.selection_foreground = Some(TerminalColor::CellBackground);
        config.colors.cursor_text = Some(TerminalColor::Rgb(RGB::new(4, 5, 6)));
        for count in [0, 16, 191, 192, 256] {
            config.colors.palette.colors[..count].fill(RGB::new(1, 2, 3));
            let original = State::new((135, 37, 9, 18), &config);
            let mut bytes = original.encode().unwrap();
            assert!(bytes.len() <= 50 + (count * 4).min(768));
            bytes.extend([99, 2, 0, 1, 2]);
            assert_eq!(State::decode(&bytes).unwrap(), original);
        }
    }

    #[test]
    fn partial_state_is_bounded_and_unambiguous() {
        let bytes = [CURSOR, 2, 0, 1, 1];
        let state = State::decode(&bytes).unwrap();
        assert_eq!(state.theme.cursor, Some((CursorStyle::Bar, true)));
        assert!(state.grid.is_none() && state.theme.palette.is_none());
        assert!(State::decode(&[bytes, bytes].concat()).is_err());
        assert!(State::decode(&bytes[..4]).is_err());
        assert!(State::decode(&[PALETTE, 1, 0, 1]).is_err());
        assert!(State::decode(&[GRID, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0]).is_err());
        assert!(State::decode(&[0; LIMIT + 1]).is_err());
    }
}
