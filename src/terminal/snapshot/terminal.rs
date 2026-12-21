//! TERMINAL record payload encoding.
//!
//! This is a port of `src/terminal/snapshot/terminal.zig`.
//!
//! One TERMINAL record holds terminal-wide state shared by every screen. It is
//! the first record in a snapshot and declares which SCREEN sequences follow.
//!
//! ```text
//!   0 +--------------------------+
//!     | Header (103 bytes)       |
//! 103 +--------------------------+
//!     | Tab stops                |
//!     +--------------------------+
//!     | Original palette (768)   |
//!     +--------------------------+
//!     | Palette override mask 32 |
//!     +--------------------------+
//!     | Palette overrides        |
//!     +--------------------------+
//!     | PWD (u32 length + bytes) |
//!     +--------------------------+
//!     | Title (u32 length + data)|
//!     +--------------------------+
//!     | Optional cell colors     |
//!     +--------------------------+
//! ```
//!
//! Canonical encoders write primary first and then alternate, if present.
//! Decoders normalize unknown semantic values while keeping structural fields
//! (dimensions, screen count, and keys) strict.
//!
//! # Divergence from Ghostty
//!
//! `PageList` does not expose its explicit scrollback policies, so canonical
//! snapshots always encode the "unlimited" sentinel and a restored terminal
//! uses its own default limits. The mode registry is encoded and decoded
//! field-by-field because `ModePacked`'s backing integer is private.

use super::io;
use super::record::{self, Tag};
use super::{Error, Result, ScreenKey, screen_key_code, screen_key_from_code};
use crate::terminal::ansi;
use crate::terminal::color::{
    self, CellColorOverride, DynamicCellColor, DynamicPalette, DynamicRGB, RGB, TerminalColor,
};
use crate::terminal::modes::{Mode, ModePacked};
use crate::terminal::mouse;
use crate::terminal::osc::semantic_prompt;
use crate::terminal::screen;
use crate::terminal::tabstops::Tabstops;
use crate::terminal::terminal::Options as TerminalOptions;
use crate::terminal::terminal::{Colors, MouseShiftCapture, ScrollingRegion, Terminal};

/// The mode registry order. Its index is the wire bit position.
const MODE_REGISTRY: [Mode; 43] = [
    Mode::DisableKeyboard,
    Mode::Insert,
    Mode::SendReceiveMode,
    Mode::Linefeed,
    Mode::CursorKeys,
    Mode::Column132,
    Mode::SlowScroll,
    Mode::ReverseColors,
    Mode::Origin,
    Mode::Wraparound,
    Mode::Autorepeat,
    Mode::MouseEventX10,
    Mode::CursorBlinking,
    Mode::CursorVisible,
    Mode::EnableMode3,
    Mode::ReverseWrap,
    Mode::AltScreenLegacy,
    Mode::KeypadKeys,
    Mode::BackarrowKeyMode,
    Mode::EnableLeftAndRightMargin,
    Mode::MouseEventNormal,
    Mode::MouseEventButton,
    Mode::MouseEventAny,
    Mode::FocusEvent,
    Mode::MouseFormatUtf8,
    Mode::MouseFormatSgr,
    Mode::MouseAlternateScroll,
    Mode::MouseFormatUrxvt,
    Mode::MouseFormatSgrPixels,
    Mode::IgnoreKeypadWithNumlock,
    Mode::AltEscPrefix,
    Mode::AltSendsEscape,
    Mode::ReverseWrapExtended,
    Mode::AltScreen,
    Mode::SaveCursor,
    Mode::AltScreenSaveCursorClearEnter,
    Mode::BracketedPaste,
    Mode::SynchronizedOutput,
    Mode::GraphemeCluster,
    Mode::ReportColorScheme,
    Mode::ReportVisibility,
    Mode::InBandSizeReports,
    Mode::KittyPasteEvents,
];

/// A `ModePacked` with every bit clear.
fn zero_modes() -> ModePacked {
    let mut packed = ModePacked::default();
    for mode in MODE_REGISTRY {
        packed.set(mode, false);
    }
    packed
}

fn mode_bits(packed: ModePacked) -> u64 {
    let mut bits = 0u64;
    for (index, mode) in MODE_REGISTRY.into_iter().enumerate() {
        if packed.get(mode) {
            bits |= 1u64 << index;
        }
    }
    bits
}

fn modes_from_bits(bits: u64) -> ModePacked {
    let mut packed = zero_modes();
    for (index, mode) in MODE_REGISTRY.into_iter().enumerate() {
        if bits & (1u64 << index) != 0 {
            packed.set(mode, true);
        }
    }
    packed
}

const MOUSE_SHAPE_REGISTRY: [mouse::Shape; 34] = [
    mouse::Shape::Default,
    mouse::Shape::ContextMenu,
    mouse::Shape::Help,
    mouse::Shape::Pointer,
    mouse::Shape::Progress,
    mouse::Shape::Wait,
    mouse::Shape::Cell,
    mouse::Shape::Crosshair,
    mouse::Shape::Text,
    mouse::Shape::VerticalText,
    mouse::Shape::Alias,
    mouse::Shape::Copy,
    mouse::Shape::Move,
    mouse::Shape::NoDrop,
    mouse::Shape::NotAllowed,
    mouse::Shape::Grab,
    mouse::Shape::Grabbing,
    mouse::Shape::AllScroll,
    mouse::Shape::ColResize,
    mouse::Shape::RowResize,
    mouse::Shape::NResize,
    mouse::Shape::EResize,
    mouse::Shape::SResize,
    mouse::Shape::WResize,
    mouse::Shape::NeResize,
    mouse::Shape::NwResize,
    mouse::Shape::SeResize,
    mouse::Shape::SwResize,
    mouse::Shape::EwResize,
    mouse::Shape::NsResize,
    mouse::Shape::NeswResize,
    mouse::Shape::NwseResize,
    mouse::Shape::ZoomIn,
    mouse::Shape::ZoomOut,
];

/// The fixed fields at the start of every TERMINAL payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    pub columns: u16,
    pub rows: u16,
    pub width_px: u32,
    pub height_px: u32,
    pub scrolling_region_top: u16,
    pub scrolling_region_bottom: u16,
    pub scrolling_region_left: u16,
    pub scrolling_region_right: u16,
    pub status_display: ansi::StatusDisplay,
    pub active_screen_key: ScreenKey,
    pub screen_count: u16,
    pub previous_codepoint: Option<u32>,
    pub cursor_is_default: bool,
    pub cursor_default_style: screen::CursorStyle,
    pub cursor_default_blink: Option<bool>,
    pub shell_redraw: semantic_prompt::Redraw,
    pub modify_other_keys_2: bool,
    pub mouse_event: mouse::Event,
    pub mouse_format: mouse::Format,
    pub mouse_shift_capture: MouseShiftCapture,
    pub mouse_shape: mouse::Shape,
    pub password_input: bool,
    pub current_modes: ModePacked,
    pub saved_modes: ModePacked,
    pub default_modes: ModePacked,
    pub background: DynamicRGB,
    pub foreground: DynamicRGB,
    pub cursor_color: DynamicRGB,
    pub max_scrollback_bytes: Option<u64>,
    pub max_scrollback_rows: Option<u64>,
}

impl Header {
    /// Number of bytes in the fixed header.
    pub const LEN: usize = 103;

    /// Capture the terminal-wide native state represented by this header.
    pub const fn from_terminal(terminal: &Terminal) -> Self {
        Self {
            columns: terminal.cols,
            rows: terminal.rows,
            width_px: terminal.width_px,
            height_px: terminal.height_px,
            scrolling_region_top: terminal.scrolling_region.top,
            scrolling_region_bottom: terminal.scrolling_region.bottom,
            scrolling_region_left: terminal.scrolling_region.left,
            scrolling_region_right: terminal.scrolling_region.right,
            status_display: terminal.status_display,
            active_screen_key: terminal.screens.active_key(),
            screen_count: if terminal.screens.get(ScreenKey::Alternate).is_some() {
                2
            } else {
                1
            },
            previous_codepoint: terminal.previous_char,
            cursor_is_default: terminal.cursor.is_default,
            cursor_default_style: terminal.cursor.default_style,
            cursor_default_blink: terminal.cursor.default_blink,
            shell_redraw: terminal.flags.shell_redraws_prompt,
            modify_other_keys_2: terminal.flags.modify_other_keys_2,
            mouse_event: terminal.flags.mouse_event,
            mouse_format: terminal.flags.mouse_format,
            mouse_shift_capture: terminal.flags.mouse_shift_capture,
            mouse_shape: terminal.mouse_shape,
            password_input: terminal.flags.password_input,
            current_modes: terminal.modes.values,
            saved_modes: terminal.modes.saved,
            default_modes: terminal.modes.default,
            background: terminal.colors.background,
            foreground: terminal.colors.foreground,
            cursor_color: terminal.colors.cursor,
            // The port does not expose explicit PageList limits.
            max_scrollback_bytes: None,
            max_scrollback_rows: None,
        }
    }

    /// Encode the fixed TERMINAL payload header field by field.
    pub fn encode(self, out: &mut Vec<u8>) -> Result<()> {
        self.validate()?;

        io::write_int(out, self.columns);
        io::write_int(out, self.rows);
        io::write_int(out, self.width_px);
        io::write_int(out, self.height_px);
        io::write_int(out, self.scrolling_region_top);
        io::write_int(out, self.scrolling_region_bottom);
        io::write_int(out, self.scrolling_region_left);
        io::write_int(out, self.scrolling_region_right);

        out.push(match self.status_display {
            ansi::StatusDisplay::Main => 0,
            ansi::StatusDisplay::StatusLine => 1,
        });
        io::write_int(out, screen_key_code(self.active_screen_key));
        io::write_int(out, self.screen_count);
        io::write_int(out, self.previous_codepoint.unwrap_or(u32::MAX));

        out.push(u8::from(self.cursor_is_default));
        out.push(self.cursor_default_style as u8);
        out.push(encode_optional_bool(self.cursor_default_blink));
        out.push(self.shell_redraw as u8);
        out.push(u8::from(self.modify_other_keys_2));
        out.push(self.mouse_event as u8);
        out.push(self.mouse_format as u8);
        out.push(match self.mouse_shift_capture {
            MouseShiftCapture::Null => 0,
            MouseShiftCapture::False => 1,
            MouseShiftCapture::True => 2,
        });
        out.push(shape_code(self.mouse_shape));
        out.push(u8::from(self.password_input));

        io::write_int(out, mode_bits(self.current_modes));
        io::write_int(out, mode_bits(self.saved_modes));
        io::write_int(out, mode_bits(self.default_modes));

        encode_dynamic_rgb(self.background, out);
        encode_dynamic_rgb(self.foreground, out);
        encode_dynamic_rgb(self.cursor_color, out);

        io::write_int(out, self.max_scrollback_bytes.unwrap_or(u64::MAX));
        io::write_int(out, self.max_scrollback_rows.unwrap_or(u64::MAX));
        debug_assert_eq!(Self::LEN, out.len());
        Ok(())
    }

    /// Decode the fixed TERMINAL payload header, normalizing semantic values.
    pub fn decode(reader: &mut io::Reader<'_>) -> Result<Self> {
        let columns = reader.read_int::<u16>()?;
        let rows = reader.read_int::<u16>()?;
        let width_px = reader.read_int::<u32>()?;
        let height_px = reader.read_int::<u32>()?;
        let scrolling_region_top = reader.read_int::<u16>()?;
        let scrolling_region_bottom = reader.read_int::<u16>()?;
        let scrolling_region_left = reader.read_int::<u16>()?;
        let scrolling_region_right = reader.read_int::<u16>()?;

        let status_display = match reader.read_u8()? {
            1 => ansi::StatusDisplay::StatusLine,
            _ => ansi::StatusDisplay::Main,
        };
        let active_raw = reader.read_int::<u16>()?;
        let screen_count = reader.read_int::<u16>()?;
        let previous_raw = reader.read_int::<u32>()?;
        let previous_codepoint = if previous_raw == u32::MAX {
            None
        } else if previous_raw <= 0x10FFFF && !(0xD800..=0xDFFF).contains(&previous_raw) {
            Some(previous_raw)
        } else {
            None
        };

        let cursor_is_default = !matches!(reader.read_u8()?, 0);
        let cursor_default_style = match reader.read_u8()? {
            0 => screen::CursorStyle::Bar,
            1 => screen::CursorStyle::Block,
            2 => screen::CursorStyle::Underline,
            3 => screen::CursorStyle::BlockHollow,
            _ => screen::CursorStyle::Block,
        };
        let cursor_default_blink = match reader.read_u8()? {
            0 => None,
            1 => Some(false),
            2 => Some(true),
            _ => None,
        };

        let shell_redraw = match reader.read_u8()? {
            1 => semantic_prompt::Redraw::False,
            2 => semantic_prompt::Redraw::Last,
            _ => semantic_prompt::Redraw::True,
        };
        let modify_other_keys_2 = match reader.read_u8()? {
            0 => false,
            1 => true,
            _ => false,
        };
        let mouse_event = match reader.read_u8()? {
            0 => mouse::Event::None,
            1 => mouse::Event::X10,
            2 => mouse::Event::Normal,
            3 => mouse::Event::Button,
            4 => mouse::Event::Any,
            _ => mouse::Event::None,
        };
        let mouse_format = match reader.read_u8()? {
            0 => mouse::Format::X10,
            1 => mouse::Format::Utf8,
            2 => mouse::Format::Sgr,
            3 => mouse::Format::Urxvt,
            4 => mouse::Format::SgrPixels,
            _ => mouse::Format::X10,
        };
        let mouse_shift_capture = match reader.read_u8()? {
            0 => MouseShiftCapture::Null,
            1 => MouseShiftCapture::False,
            2 => MouseShiftCapture::True,
            _ => MouseShiftCapture::Null,
        };
        let mouse_shape = shape_from_code(reader.read_u8()?);
        let password_input = match reader.read_u8()? {
            0 => false,
            1 => true,
            _ => false,
        };

        let current_modes = modes_from_bits(reader.read_int::<u64>()?);
        let saved_modes = modes_from_bits(reader.read_int::<u64>()?);
        let default_modes = modes_from_bits(reader.read_int::<u64>()?);

        let background = decode_dynamic_rgb(reader)?;
        let foreground = decode_dynamic_rgb(reader)?;
        let cursor_color = decode_dynamic_rgb(reader)?;

        let max_scrollback_bytes = decode_optional_limit(reader.read_int::<u64>()?);
        let max_scrollback_rows = decode_optional_limit(reader.read_int::<u64>()?);

        if columns == 0 || rows == 0 {
            return Err(Error::InvalidDimensions);
        }
        if screen_count != 1 && screen_count != 2 {
            return Err(Error::InvalidScreenCount);
        }

        let vertical_valid =
            scrolling_region_top <= scrolling_region_bottom && scrolling_region_bottom < rows;
        let horizontal_valid =
            scrolling_region_left <= scrolling_region_right && scrolling_region_right < columns;

        let active_screen_key = match screen_key_from_code(active_raw) {
            Some(ScreenKey::Alternate) if screen_count != 2 => ScreenKey::Primary,
            Some(key) => key,
            None => ScreenKey::Primary,
        };

        Ok(Self {
            columns,
            rows,
            width_px,
            height_px,
            scrolling_region_top: if vertical_valid {
                scrolling_region_top
            } else {
                0
            },
            scrolling_region_bottom: if vertical_valid {
                scrolling_region_bottom
            } else {
                rows - 1
            },
            scrolling_region_left: if horizontal_valid {
                scrolling_region_left
            } else {
                0
            },
            scrolling_region_right: if horizontal_valid {
                scrolling_region_right
            } else {
                columns - 1
            },
            status_display,
            active_screen_key,
            screen_count,
            previous_codepoint,
            cursor_is_default,
            cursor_default_style,
            cursor_default_blink,
            shell_redraw,
            modify_other_keys_2,
            mouse_event,
            mouse_format,
            mouse_shift_capture,
            mouse_shape,
            password_input,
            current_modes,
            saved_modes,
            default_modes,
            background,
            foreground,
            cursor_color,
            max_scrollback_bytes,
            max_scrollback_rows,
        })
    }

    fn validate(&self) -> Result<()> {
        if self.columns == 0 || self.rows == 0 {
            return Err(Error::InvalidDimensions);
        }
        if self.scrolling_region_top > self.scrolling_region_bottom
            || self.scrolling_region_bottom >= self.rows
            || self.scrolling_region_left > self.scrolling_region_right
            || self.scrolling_region_right >= self.columns
        {
            return Err(Error::InvalidScrollingRegion);
        }
        if self.screen_count != 1 && self.screen_count != 2 {
            return Err(Error::InvalidScreenCount);
        }
        if self.active_screen_key == ScreenKey::Alternate && self.screen_count != 2 {
            return Err(Error::InvalidActiveScreenKey);
        }
        if let Some(value) = self.previous_codepoint
            && (value > 0x10FFFF || (0xD800..=0xDFFF).contains(&value))
        {
            return Err(Error::InvalidPreviousCodepoint);
        }
        if self.max_scrollback_bytes == Some(u64::MAX) || self.max_scrollback_rows == Some(u64::MAX)
        {
            return Err(Error::InvalidScrollbackLimit);
        }
        Ok(())
    }
}

const fn encode_optional_bool(value: Option<bool>) -> u8 {
    match value {
        None => 0,
        Some(false) => 1,
        Some(true) => 2,
    }
}

fn encode_rgb(value: RGB, out: &mut Vec<u8>) {
    out.push(value.r);
    out.push(value.g);
    out.push(value.b);
}

fn decode_rgb(reader: &mut io::Reader<'_>) -> Result<RGB> {
    Ok(RGB::new(
        reader.read_u8()?,
        reader.read_u8()?,
        reader.read_u8()?,
    ))
}

fn encode_dynamic_rgb(value: DynamicRGB, out: &mut Vec<u8>) {
    match value.default {
        Some(rgb) => {
            out.push(1);
            encode_rgb(rgb, out);
        }
        None => {
            out.push(0);
            out.extend_from_slice(&[0, 0, 0]);
        }
    }
    match value.override_color {
        Some(rgb) => {
            out.push(1);
            encode_rgb(rgb, out);
        }
        None => {
            out.push(0);
            out.extend_from_slice(&[0, 0, 0]);
        }
    }
}

fn decode_dynamic_rgb(reader: &mut io::Reader<'_>) -> Result<DynamicRGB> {
    let default_present = reader.read_u8()?;
    let default = decode_rgb(reader)?;
    let override_present = reader.read_u8()?;
    let override_color = decode_rgb(reader)?;
    Ok(DynamicRGB {
        default: (default_present == 1).then_some(default),
        override_color: (override_present == 1).then_some(override_color),
    })
}

fn decode_optional_limit(raw: u64) -> Option<u64> {
    (raw != u64::MAX).then_some(raw)
}

fn shape_code(shape: mouse::Shape) -> u8 {
    MOUSE_SHAPE_REGISTRY
        .iter()
        .position(|candidate| *candidate == shape)
        .unwrap_or(8) as u8
}

fn shape_from_code(raw: u8) -> mouse::Shape {
    MOUSE_SHAPE_REGISTRY
        .get(usize::from(raw))
        .copied()
        .unwrap_or(mouse::Shape::Text)
}

/// Allocator-owned semantic state decoded from one TERMINAL payload.
struct DecodedPayload {
    header: Header,
    tabstops: Tabstops,
    palette: DynamicPalette,
    pwd: Vec<u8>,
    title: Vec<u8>,
}

/// Encode one complete TERMINAL payload without record framing.
fn encode_payload(
    header: Header,
    tabstops: &Tabstops,
    palette: &DynamicPalette,
    pwd: &[u8],
    title: &[u8],
    out: &mut Vec<u8>,
) -> Result<()> {
    header.validate()?;
    if tabstops.cols != usize::from(header.columns) {
        return Err(Error::InvalidTabStops);
    }
    if pwd.len() > u32::MAX as usize || title.len() > u32::MAX as usize {
        return Err(Error::StringTooLong);
    }
    for (index, (original, current)) in palette
        .original()
        .iter()
        .zip(palette.current.iter())
        .enumerate()
    {
        if !palette.mask().is_set(index as u8) && original != current {
            return Err(Error::InvalidPalette);
        }
    }

    header.encode(out)?;

    let tabstop_len = usize::from(header.columns).div_ceil(8);
    for byte_index in 0..tabstop_len {
        let mut raw = 0u8;
        for bit in 0..8 {
            let column = byte_index * 8 + bit;
            if column >= usize::from(header.columns) {
                break;
            }
            if tabstops.get(column) {
                raw |= 1 << bit;
            }
        }
        out.push(raw);
    }

    for value in palette.original().iter() {
        encode_rgb(*value, out);
    }
    for byte_index in 0..32 {
        let mut raw = 0u8;
        for bit in 0..8 {
            if palette.mask().is_set((byte_index * 8 + bit) as u8) {
                raw |= 1 << bit;
            }
        }
        out.push(raw);
    }
    for (index, value) in palette.current.iter().enumerate() {
        if palette.mask().is_set(index as u8) {
            encode_rgb(*value, out);
        }
    }

    io::write_int(out, pwd.len() as u32);
    out.extend_from_slice(pwd);
    io::write_int(out, title.len() as u32);
    out.extend_from_slice(title);
    Ok(())
}

/// Decode one complete TERMINAL payload.
fn decode_payload(reader: &mut io::Reader<'_>) -> Result<DecodedPayload> {
    let header = Header::decode(reader)?;

    let mut tabstops = Tabstops::init(usize::from(header.columns), 0);
    let tabstop_len = usize::from(header.columns).div_ceil(8);
    for byte_index in 0..tabstop_len {
        let raw = reader.read_u8()?;
        for bit in 0..8 {
            let column = byte_index * 8 + bit;
            if column < usize::from(header.columns) && raw & (1 << bit) != 0 {
                tabstops.set(column);
            }
        }
    }

    let mut original = color::DEFAULT;
    for value in &mut original {
        *value = decode_rgb(reader)?;
    }
    let mut override_mask = [0u8; 32];
    override_mask.copy_from_slice(reader.read_exact(32)?);
    let mut palette = DynamicPalette::new(original);
    for index in 0..256u16 {
        if override_mask[index as usize / 8] & (1 << (index % 8)) != 0 {
            palette.set(index as u8, decode_rgb(reader)?);
        }
    }

    let pwd_len = reader.read_int::<u32>()? as usize;
    let pwd = reader.read_exact(pwd_len)?.to_vec();
    let title_len = reader.read_int::<u32>()? as usize;
    let title = reader.read_exact(title_len)?.to_vec();

    Ok(DecodedPayload {
        header,
        tabstops,
        palette,
        pwd,
        title,
    })
}

/// Encode terminal-wide native state as one framed TERMINAL record.
pub fn encode(terminal: &Terminal, destination: &mut record::Writer<'_>) -> Result<()> {
    let header = Header::from_terminal(terminal);
    let payload = destination.begin(Tag::TERMINAL);
    if let Err(err) = encode_payload(
        header,
        &terminal.tabstops,
        &terminal.colors.palette,
        terminal.get_pwd().unwrap_or(&[]),
        terminal.get_title().unwrap_or(&[]),
        payload,
    ) {
        destination.cancel();
        return Err(err);
    }
    // A missing tail is the original format, with all three colors unset.
    let cells = [
        terminal.colors.cursor_text,
        terminal.colors.selection_foreground,
        terminal.colors.selection_background,
    ];
    if cells
        .iter()
        .any(|c| c.default.is_some() || c.override_color != CellColorOverride::Default)
    {
        for cell in cells {
            match cell.default {
                None => payload.push(0),
                Some(TerminalColor::CellForeground) => payload.push(1),
                Some(TerminalColor::CellBackground) => payload.push(2),
                Some(TerminalColor::Rgb(rgb)) => {
                    payload.push(3);
                    encode_rgb(rgb, payload);
                }
            }
            match cell.override_color {
                CellColorOverride::Default => payload.push(0),
                CellColorOverride::Dynamic => payload.push(1),
                CellColorOverride::Rgb(rgb) => {
                    payload.push(2);
                    encode_rgb(rgb, payload);
                }
            }
        }
    }
    destination.finish()
}

/// Decode one framed TERMINAL record directly into native terminal state.
pub fn decode(record_header: record::Header, payload: &[u8]) -> Result<Terminal> {
    if record_header.tag != Tag::TERMINAL {
        return Err(Error::UnexpectedRecordTag);
    }
    let mut reader = io::Reader::new(payload);
    let decoded = decode_payload(&mut reader)?;
    let mut cells = [DynamicCellColor::UNSET; 3];
    if !reader.is_empty() {
        for cell in &mut cells {
            cell.default = match reader.read_u8()? {
                0 => None,
                1 => Some(TerminalColor::CellForeground),
                2 => Some(TerminalColor::CellBackground),
                3 => Some(TerminalColor::Rgb(decode_rgb(&mut reader)?)),
                _ => return Err(Error::InvalidPalette),
            };
            cell.override_color = match reader.read_u8()? {
                0 => CellColorOverride::Default,
                1 => CellColorOverride::Dynamic,
                2 => CellColorOverride::Rgb(decode_rgb(&mut reader)?),
                _ => return Err(Error::InvalidPalette),
            };
        }
    }
    if !reader.is_empty() {
        return Err(Error::PayloadNotExhausted);
    }

    let header = decoded.header;
    let max_scrollback_bytes = header.max_scrollback_bytes.map(native_scrollback_limit);
    let max_scrollback_lines = header.max_scrollback_rows.map(native_scrollback_limit);

    let mut result = Terminal::init(TerminalOptions {
        cols: header.columns,
        rows: header.rows,
        max_scrollback_bytes,
        max_scrollback_lines,
        colors: Colors {
            background: header.background,
            foreground: header.foreground,
            cursor: header.cursor_color,
            palette: decoded.palette,
            cursor_text: cells[0],
            selection_foreground: cells[1],
            selection_background: cells[2],
        },
        default_modes: header.default_modes,
        default_cursor_style: header.cursor_default_style,
        default_cursor_blink: header.cursor_default_blink,
        ..TerminalOptions::default()
    })
    .map_err(|_| Error::InvalidDimensions)?;

    if header.screen_count == 2 {
        result
            .screens
            .get_init(
                ScreenKey::Alternate,
                screen::Options {
                    cols: header.columns,
                    rows: header.rows,
                    max_scrollback_bytes: Some(0),
                    max_scrollback_lines: None,
                },
            )
            .map_err(|_| Error::OutOfMemory)?;
    }
    result.screens.switch_to(header.active_screen_key);

    result.width_px = header.width_px;
    result.height_px = header.height_px;
    result.scrolling_region = ScrollingRegion {
        top: header.scrolling_region_top,
        bottom: header.scrolling_region_bottom,
        left: header.scrolling_region_left,
        right: header.scrolling_region_right,
    };
    result.status_display = header.status_display;
    result.previous_char = header.previous_codepoint;
    result.cursor.is_default = header.cursor_is_default;
    result.cursor.default_style = header.cursor_default_style;
    result.cursor.default_blink = header.cursor_default_blink;
    result.modes.values = header.current_modes;
    result.modes.saved = header.saved_modes;
    result.modes.default = header.default_modes;
    result.flags.shell_redraws_prompt = header.shell_redraw;
    result.flags.modify_other_keys_2 = header.modify_other_keys_2;
    // Older snapshots could disagree. Keep the selectors used for input.
    result.set_mouse_event(header.mouse_event);
    result.set_mouse_format(header.mouse_format);
    result.flags.mouse_shift_capture = header.mouse_shift_capture;
    result.flags.password_input = header.password_input;
    result.mouse_shape = header.mouse_shape;

    result.set_pwd(&decoded.pwd);
    result.set_title(&decoded.title);
    result.tabstops = decoded.tabstops;
    Ok(result)
}

fn native_scrollback_limit(present: u64) -> usize {
    // Keep one value in reserve for sentinels used by the native snapshot
    // format, matching the original checked clamp.
    present.min((usize::MAX - 1) as u64) as usize
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::modes;
    use crate::terminal::snapshot::fixture;

    fn test_header() -> Header {
        let mut current_modes = zero_modes();
        current_modes.set(Mode::DisableKeyboard, true);
        let mut saved_modes = zero_modes();
        saved_modes.set(Mode::InBandSizeReports, true);
        let mut default_modes = current_modes;
        default_modes.set(Mode::InBandSizeReports, true);

        Header {
            columns: 0x0102,
            rows: 0x0304,
            width_px: 0x0506_0708,
            height_px: 0x090a_0b0c,
            scrolling_region_top: 1,
            scrolling_region_bottom: 2,
            scrolling_region_left: 3,
            scrolling_region_right: 4,
            status_display: ansi::StatusDisplay::StatusLine,
            active_screen_key: ScreenKey::Alternate,
            screen_count: 2,
            previous_codepoint: Some(u32::from('A')),
            cursor_is_default: true,
            cursor_default_style: screen::CursorStyle::BlockHollow,
            cursor_default_blink: Some(true),
            shell_redraw: semantic_prompt::Redraw::Last,
            modify_other_keys_2: true,
            mouse_event: mouse::Event::Any,
            mouse_format: mouse::Format::SgrPixels,
            mouse_shift_capture: MouseShiftCapture::False,
            mouse_shape: mouse::Shape::ZoomOut,
            password_input: true,
            current_modes,
            saved_modes,
            default_modes,
            background: DynamicRGB {
                default: Some(RGB::new(1, 2, 3)),
                override_color: None,
            },
            foreground: DynamicRGB {
                default: None,
                override_color: Some(RGB::new(4, 5, 6)),
            },
            cursor_color: DynamicRGB {
                default: Some(RGB::new(7, 8, 9)),
                override_color: Some(RGB::new(10, 11, 12)),
            },
            max_scrollback_bytes: None,
            max_scrollback_rows: Some(0x0102_0304_0506_0708),
        }
    }

    #[test]
    fn terminal_mode_bit_layout() {
        let mut raw = Vec::new();
        test_header().encode(&mut raw).unwrap();
        let modes_offset = 39;
        let current = u64::from_le_bytes(raw[modes_offset..modes_offset + 8].try_into().unwrap());
        assert_eq!(1, current);
        let saved =
            u64::from_le_bytes(raw[modes_offset + 8..modes_offset + 16].try_into().unwrap());
        assert_eq!(1u64 << 41, saved);
        let default = u64::from_le_bytes(
            raw[modes_offset + 16..modes_offset + 24]
                .try_into()
                .unwrap(),
        );
        assert_eq!((1u64 << 0) | (1u64 << 41), default);
    }

    #[test]
    fn terminal_header_golden_encoding_and_decoding() {
        let mut encoded = Vec::new();
        test_header().encode(&mut encoded).unwrap();
        let reference = fixture::parse(include_str!("testdata/terminal-header-v1.hex"));
        fixture::expect_equal("terminal-header-v1.hex", &reference, &encoded);
        assert_eq!(Header::LEN, reference.len());

        let mut reader = io::Reader::new(&reference);
        assert_eq!(test_header(), Header::decode(&mut reader).unwrap());

        for len in 0..Header::LEN {
            let mut reader = io::Reader::new(&reference[..len]);
            assert_eq!(Err(Error::EndOfStream), Header::decode(&mut reader));
        }
    }

    #[test]
    fn terminal_header_encoding_rejects_noncanonical_values() {
        let mut invalid = test_header();
        invalid.columns = 0;
        let mut encoded = Vec::new();
        assert_eq!(Err(Error::InvalidDimensions), invalid.encode(&mut encoded));
        assert!(encoded.is_empty());

        invalid = test_header();
        invalid.max_scrollback_bytes = Some(u64::MAX);
        let mut encoded = Vec::new();
        assert_eq!(
            Err(Error::InvalidScrollbackLimit),
            invalid.encode(&mut encoded)
        );
        assert!(encoded.is_empty());
    }

    #[test]
    fn terminal_header_decoding_rejects_structural_values() {
        let reference = fixture::parse(include_str!("testdata/terminal-header-v1.hex"));

        let mut invalid = reference.clone();
        invalid[0] = 0;
        invalid[1] = 0;
        let mut reader = io::Reader::new(&invalid);
        assert_eq!(Err(Error::InvalidDimensions), Header::decode(&mut reader));

        let mut invalid = reference;
        invalid[23] = 3;
        let mut reader = io::Reader::new(&invalid);
        assert_eq!(Err(Error::InvalidScreenCount), Header::decode(&mut reader));
    }

    #[test]
    fn terminal_header_decoding_normalizes_semantic_values() {
        let reference = fixture::parse(include_str!("testdata/terminal-header-v1.hex"));
        let mut fixture_bytes = reference;

        fixture_bytes[20] = 2;
        fixture_bytes[21] = 2;
        fixture_bytes[22] = 0;
        fixture_bytes[29] = 2;
        fixture_bytes[30] = 4;
        fixture_bytes[31] = 3;
        fixture_bytes[32] = 3;
        fixture_bytes[33] = 2;
        fixture_bytes[34] = 5;
        fixture_bytes[35] = 5;
        fixture_bytes[36] = 3;
        fixture_bytes[37] = 34;
        fixture_bytes[38] = 2;
        fixture_bytes[44] = 4;
        fixture_bytes[63] = 2;
        fixture_bytes[68] = 1;
        fixture_bytes[72] = 0xAA;
        fixture_bytes[14] = 0x04;
        fixture_bytes[15] = 0x03;
        fixture_bytes[25] = 0x00;
        fixture_bytes[26] = 0xD8;
        fixture_bytes[27] = 0x00;
        fixture_bytes[28] = 0x00;

        let mut reader = io::Reader::new(&fixture_bytes);
        let decoded = Header::decode(&mut reader).unwrap();
        assert_eq!(ansi::StatusDisplay::Main, decoded.status_display);
        assert_eq!(ScreenKey::Primary, decoded.active_screen_key);
        assert_eq!(0, decoded.scrolling_region_top);
        assert_eq!(test_header().rows - 1, decoded.scrolling_region_bottom);
        assert_eq!(
            test_header().scrolling_region_left,
            decoded.scrolling_region_left
        );
        assert_eq!(
            test_header().scrolling_region_right,
            decoded.scrolling_region_right
        );
        assert_eq!(None, decoded.previous_codepoint);
        assert!(decoded.cursor_is_default);
        assert_eq!(screen::CursorStyle::Block, decoded.cursor_default_style);
        assert_eq!(None, decoded.cursor_default_blink);
        assert_eq!(semantic_prompt::Redraw::True, decoded.shell_redraw);
        assert!(!decoded.modify_other_keys_2);
        assert_eq!(mouse::Event::None, decoded.mouse_event);
        assert_eq!(mouse::Format::X10, decoded.mouse_format);
        assert_eq!(MouseShiftCapture::Null, decoded.mouse_shift_capture);
        assert_eq!(mouse::Shape::Text, decoded.mouse_shape);
        assert!(!decoded.password_input);
        assert!(decoded.current_modes.get(Mode::DisableKeyboard));
        assert_eq!(DynamicRGB::UNSET, decoded.background);
        assert_eq!(None, decoded.foreground.default);
        assert_eq!(Some(RGB::new(4, 5, 6)), decoded.foreground.override_color);

        let mut invalid_horizontal =
            fixture::parse(include_str!("testdata/terminal-header-v1.hex"));
        invalid_horizontal[18] = 0x02;
        invalid_horizontal[19] = 0x01;
        let mut reader = io::Reader::new(&invalid_horizontal);
        let horizontal = Header::decode(&mut reader).unwrap();
        assert_eq!(
            test_header().scrolling_region_top,
            horizontal.scrolling_region_top
        );
        assert_eq!(
            test_header().scrolling_region_bottom,
            horizontal.scrolling_region_bottom
        );
        assert_eq!(0, horizontal.scrolling_region_left);
        assert_eq!(test_header().columns - 1, horizontal.scrolling_region_right);

        let mut missing_active = fixture::parse(include_str!("testdata/terminal-header-v1.hex"));
        missing_active[23] = 1;
        let mut reader = io::Reader::new(&missing_active);
        assert_eq!(
            ScreenKey::Primary,
            Header::decode(&mut reader).unwrap().active_screen_key
        );
    }

    #[test]
    fn terminal_payload_round_trip() {
        let header = test_header();
        let mut tabstops = Tabstops::init(usize::from(header.columns), 0);
        tabstops.set(0);
        tabstops.set(8);
        tabstops.set(usize::from(header.columns) - 1);

        let mut palette = DynamicPalette::new_builtin();
        palette.set(0, RGB::new(1, 2, 3));
        palette.set(255, RGB::new(4, 5, 6));

        let mut destination = Vec::new();
        encode_payload(
            header,
            &tabstops,
            &palette,
            b"file:///tmp/example",
            b"snapshot title",
            &mut destination,
        )
        .unwrap();

        let bytes = &destination;
        let tabstop_len = usize::from(header.columns).div_ceil(8);
        assert_eq!(0x01, bytes[Header::LEN]);
        assert_eq!(0x01, bytes[Header::LEN + 1]);
        assert_eq!(0x02, bytes[Header::LEN + tabstop_len - 1]);
        let palette_mask_offset = Header::LEN + tabstop_len + 256 * 3;
        assert_eq!(0x01, bytes[palette_mask_offset]);
        assert_eq!(0x80, bytes[palette_mask_offset + 31]);

        let mut reader = io::Reader::new(bytes);
        let decoded = decode_payload(&mut reader).unwrap();
        assert_eq!(header, decoded.header);
        for column in 0..usize::from(header.columns) {
            assert_eq!(tabstops.get(column), decoded.tabstops.get(column));
        }
        assert_eq!(palette.original(), decoded.palette.original());
        assert_eq!(palette.current, decoded.palette.current);
        assert_eq!(palette.mask(), decoded.palette.mask());
        assert_eq!(b"file:///tmp/example", &decoded.pwd[..]);
        assert_eq!(b"snapshot title", &decoded.title[..]);
    }

    #[test]
    fn terminal_payload_rejects_noncanonical_state() {
        let header = test_header();
        let mut tabstops = Tabstops::init(usize::from(header.columns) - 1, 0);
        let mut palette = DynamicPalette::new_builtin();
        let mut encoded = Vec::new();
        assert_eq!(
            Err(Error::InvalidTabStops),
            encode_payload(header, &tabstops, &palette, b"", b"", &mut encoded)
        );
        assert!(encoded.is_empty());

        tabstops = Tabstops::init(usize::from(header.columns), 0);
        palette.current[7] = RGB::new(1, 2, 3);
        let mut encoded = Vec::new();
        assert_eq!(
            Err(Error::InvalidPalette),
            encode_payload(header, &tabstops, &palette, b"", b"", &mut encoded)
        );
        assert!(encoded.is_empty());
    }

    #[test]
    fn terminal_payload_ignores_tab_stop_padding() {
        let header = test_header();
        let tabstops = Tabstops::init(usize::from(header.columns), 0);
        let mut palette = DynamicPalette::new_builtin();
        palette.set(1, RGB::new(1, 2, 3));

        let mut destination = Vec::new();
        encode_payload(
            header,
            &tabstops,
            &palette,
            b"pwd",
            b"title",
            &mut destination,
        )
        .unwrap();

        let tabstop_len = usize::from(header.columns).div_ceil(8);
        let last_tabstop = Header::LEN + tabstop_len - 1;
        let mut invalid = destination;
        invalid[last_tabstop] |= 1 << 7;
        let mut reader = io::Reader::new(&invalid);
        let decoded = decode_payload(&mut reader).unwrap();
        for column in 0..usize::from(header.columns) {
            assert_eq!(tabstops.get(column), decoded.tabstops.get(column));
        }
    }

    #[test]
    fn terminal_record_encodes_native_terminal_state() {
        let mut terminal = Terminal::init(TerminalOptions {
            cols: 10,
            rows: 3,
            max_scrollback_bytes: Some(12_345),
            max_scrollback_lines: Some(67),
            ..TerminalOptions::default()
        })
        .unwrap();

        terminal.width_px = 800;
        terminal.height_px = 600;
        terminal.scrolling_region = ScrollingRegion {
            top: 1,
            bottom: 2,
            left: 2,
            right: 8,
        };
        terminal.status_display = ansi::StatusDisplay::StatusLine;
        terminal.previous_char = Some(u32::from('X'));
        terminal.cursor = crate::terminal::terminal::Cursor {
            is_default: false,
            default_style: screen::CursorStyle::Underline,
            default_blink: Some(true),
        };
        terminal.flags.shell_redraws_prompt = semantic_prompt::Redraw::Last;
        terminal.flags.modify_other_keys_2 = true;
        terminal.set_mouse_event(mouse::Event::Button);
        terminal.set_mouse_format(mouse::Format::Sgr);
        terminal.flags.mouse_shift_capture = MouseShiftCapture::True;
        terminal.flags.password_input = true;
        terminal.mouse_shape = mouse::Shape::Pointer;
        terminal.modes.values.set(Mode::DisableKeyboard, true);
        terminal.modes.saved.set(Mode::InBandSizeReports, true);
        terminal.modes.default.set(Mode::BracketedPaste, true);
        terminal.colors.background = DynamicRGB {
            default: Some(RGB::new(1, 2, 3)),
            override_color: Some(RGB::new(4, 5, 6)),
        };
        terminal.colors.palette.set(7, RGB::new(7, 8, 9));
        terminal.tabstops.reset(0);
        terminal.tabstops.set(1);
        terminal.tabstops.set(9);
        terminal.set_pwd(b"file:///tmp/native");
        terminal.set_title(b"native title");

        let mut destination = Vec::new();
        let mut stream = record::Writer::new(&mut destination);
        encode(&terminal, &mut stream).unwrap();
        drop(stream);

        let mut reader = record::Reader::new(&destination);
        let header = reader.next_header().unwrap();
        let restored = decode(header, reader.payload()).unwrap();

        assert_eq!(10, restored.cols);
        assert_eq!(3, restored.rows);
        assert_eq!(800, restored.width_px);
        assert_eq!(600, restored.height_px);
        assert_eq!(terminal.scrolling_region, restored.scrolling_region);
        assert_eq!(terminal.status_display, restored.status_display);
        assert_eq!(ScreenKey::Primary, restored.screens.active_key());
        assert!(restored.screens.get(ScreenKey::Alternate).is_none());
        assert_eq!(Some(u32::from('X')), restored.previous_char);
        assert_eq!(terminal.cursor, restored.cursor);
        assert_eq!(
            terminal.flags.shell_redraws_prompt,
            restored.flags.shell_redraws_prompt
        );
        assert_eq!(
            terminal.flags.modify_other_keys_2,
            restored.flags.modify_other_keys_2
        );
        assert_eq!(terminal.flags.mouse_event, restored.flags.mouse_event);
        assert_eq!(terminal.flags.mouse_format, restored.flags.mouse_format);
        assert_eq!(
            terminal.flags.mouse_shift_capture,
            restored.flags.mouse_shift_capture
        );
        assert_eq!(terminal.flags.password_input, restored.flags.password_input);
        assert_eq!(terminal.mouse_shape, restored.mouse_shape);
        assert_eq!(terminal.modes, restored.modes);
        assert_eq!(terminal.colors.background, restored.colors.background);
        assert_eq!(terminal.colors.foreground, restored.colors.foreground);
        assert_eq!(terminal.colors.cursor, restored.colors.cursor);
        assert_eq!(
            terminal.colors.palette.current,
            restored.colors.palette.current
        );
        assert_eq!(
            terminal.colors.palette.original(),
            restored.colors.palette.original()
        );
        assert!(restored.tabstops.get(1));
        assert!(restored.tabstops.get(9));
        assert_eq!(Some(&b"file:///tmp/native"[..]), restored.get_pwd());
        assert_eq!(Some(&b"native title"[..]), restored.get_title());
    }

    #[test]
    fn terminal_record_normalizes_mouse_bits_to_effective_flags() {
        for (event, format) in [
            (mouse::Event::Any, mouse::Format::SgrPixels),
            (mouse::Event::None, mouse::Format::X10),
        ] {
            let mut terminal = Terminal::init(TerminalOptions::default()).unwrap();
            terminal.flags.mouse_event = event;
            terminal.flags.mouse_format = format;
            terminal.modes.set(Mode::MouseEventNormal, true);
            terminal.modes.set(Mode::MouseFormatUtf8, true);

            let mut destination = Vec::new();
            let mut stream = record::Writer::new(&mut destination);
            encode(&terminal, &mut stream).unwrap();
            drop(stream);
            let mut reader = record::Reader::new(&destination);
            let header = reader.next_header().unwrap();
            let restored = decode(header, reader.payload()).unwrap();

            assert_eq!(event, restored.flags.mouse_event);
            assert_eq!(format, restored.flags.mouse_format);
            for mode in modes::MOUSE_EVENT_MODES {
                assert_eq!(
                    mode == Mode::MouseEventAny && event == mouse::Event::Any,
                    restored.modes.get(mode)
                );
            }
            for mode in modes::MOUSE_FORMAT_MODES {
                assert_eq!(
                    mode == Mode::MouseFormatSgrPixels && format == mouse::Format::SgrPixels,
                    restored.modes.get(mode)
                );
            }
        }
    }

    #[test]
    fn terminal_record_does_not_encode_title_stack() {
        let mut terminal = Terminal::init(TerminalOptions {
            cols: 10,
            rows: 3,
            ..TerminalOptions::default()
        })
        .unwrap();
        terminal.set_title(b"outer");
        terminal.push_title(0, true);
        terminal.set_title(b"inner");

        let mut destination = Vec::new();
        let mut stream = record::Writer::new(&mut destination);
        encode(&terminal, &mut stream).unwrap();
        drop(stream);

        let mut reader = record::Reader::new(&destination);
        let header = reader.next_header().unwrap();
        let mut restored = decode(header, reader.payload()).unwrap();

        // The TERMINAL payload is unchanged, so the in-memory stack is not
        // restored. The current title still round-trips.
        assert_eq!(Some(&b"inner"[..]), restored.get_title());
        assert!(!restored.pop_title(0, true));
        assert_eq!(Some(&b"inner"[..]), restored.get_title());
    }

    #[test]
    fn terminal_record_declares_an_initialized_alternate_screen() {
        let mut terminal = Terminal::init(TerminalOptions {
            cols: 10,
            rows: 3,
            ..TerminalOptions::default()
        })
        .unwrap();
        assert!(terminal.switch_screen(ScreenKey::Alternate));

        let mut destination = Vec::new();
        let mut stream = record::Writer::new(&mut destination);
        encode(&terminal, &mut stream).unwrap();
        drop(stream);

        let mut reader = record::Reader::new(&destination);
        let header = reader.next_header().unwrap();
        let restored = decode(header, reader.payload()).unwrap();

        let primary = restored.screens.get(ScreenKey::Primary).unwrap();
        let alternate = restored.screens.get(ScreenKey::Alternate).unwrap();
        assert_eq!(ScreenKey::Alternate, restored.screens.active_key());
        assert!(std::ptr::eq(alternate, restored.screens.active()));
        assert!(!std::ptr::eq(primary, alternate));
        assert_eq!(10, alternate.pages.cols);
        assert_eq!(3, alternate.pages.rows);
        assert!(alternate.no_scrollback);
    }

    #[test]
    fn terminal_payload_failure_emits_no_incomplete_record() {
        let mut terminal = Terminal::init(TerminalOptions {
            cols: 10,
            rows: 3,
            ..TerminalOptions::default()
        })
        .unwrap();

        let mut destination = b"prefix".to_vec();
        let mut stream = record::Writer::new(&mut destination);
        terminal.colors.palette.current[7] = RGB::new(1, 2, 3);
        assert_eq!(Err(Error::InvalidPalette), encode(&terminal, &mut stream));
        assert_eq!(b"prefix", &destination[..]);
    }

    #[test]
    fn terminal_record_decoding_rejects_malformed_input_transactionally() {
        let mut wrong_tag = Vec::new();
        let mut stream = record::Writer::new(&mut wrong_tag);
        stream.begin(Tag::SCREEN);
        stream.finish().unwrap();
        drop(stream);
        let mut reader = record::Reader::new(&wrong_tag);
        let header = reader.next_header().unwrap();
        assert!(matches!(
            decode(header, reader.payload()),
            Err(Error::UnexpectedRecordTag)
        ));

        let mut terminal = Terminal::init(TerminalOptions {
            cols: 10,
            rows: 3,
            ..TerminalOptions::default()
        })
        .unwrap();
        terminal.set_pwd(b"pwd");
        terminal.set_title(b"title");
        let mut encoded = Vec::new();
        let mut stream = record::Writer::new(&mut encoded);
        encode(&terminal, &mut stream).unwrap();
        drop(stream);

        for len in 0..encoded.len() {
            let mut reader = record::Reader::new(&encoded[..len]);
            let Ok(header) = reader.next_header() else {
                continue;
            };
            assert!(decode(header, reader.payload()).is_err());
        }
    }
}
