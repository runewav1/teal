//! SCREEN record payload encoding.
//!
//! This is a port of `src/terminal/snapshot/screen.zig`.
//!
//! One SCREEN record holds the live state for one screen. It is followed by
//! `page_count` complete PAGE records ordered oldest to newest. The final
//! `rows` rows of those pages are the active area; the first page may contain
//! an incidental history prefix.
//!
//! The fixed header is 53 bytes. An optional 23-byte saved cursor follows it,
//! then a variable cursor hyperlink whose first byte is zero for none.
//!
//! # Divergence from Ghostty
//!
//! The native Kitty keyboard stack has private slots. Encoding captures the
//! current flags into slot zero with index zero; decoding applies those flags
//! to the native stack. The stack index and other entries are not preserved.

use super::hyperlink;
use super::io;
use super::page;
use super::record::{self, Tag};
use super::style;
use super::{Error, Result, ScreenKey, screen_key_code, screen_key_from_code};
use crate::terminal::ansi;
use crate::terminal::charsets;
use crate::terminal::hyperlink::Hyperlink;
use crate::terminal::kitty::key::{FlagStack, Flags as NativeFlags, SetMode};
use crate::terminal::page::SemanticContent;
use crate::terminal::pagelist::{self, Pin};
use crate::terminal::point::{Point, Tag as PointTag};
use crate::terminal::screen::{self, CharsetState, Cursor, SavedCursor, Screen};
use crate::terminal::style::Style;

/// The semantic-click state of a screen.
pub use crate::terminal::screen::SemanticClick;

/// Flags encoded after the cursor's visual shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CursorFlags {
    pub pending_wrap: bool,
    pub protected: bool,
    pub semantic_content: SemanticContent,
    pub semantic_content_clear_eol: bool,
}

impl CursorFlags {
    const fn from_cursor(cursor: &Cursor) -> Self {
        Self {
            pending_wrap: cursor.pending_wrap,
            protected: cursor.protected,
            semantic_content: cursor.semantic_content,
            semantic_content_clear_eol: cursor.semantic_content_clear_eol,
        }
    }

    const fn encode(self) -> u8 {
        let mut raw = 0u8;
        if self.pending_wrap {
            raw |= 1 << 0;
        }
        if self.protected {
            raw |= 1 << 1;
        }
        raw |= (self.semantic_content as u8) << 2;
        if self.semantic_content_clear_eol {
            raw |= 1 << 4;
        }
        raw
    }

    /// Decode the cursor flag registry, normalizing unknown semantic state.
    pub const fn decode(raw: u8) -> Self {
        Self {
            pending_wrap: raw & 1 != 0,
            protected: raw & 2 != 0,
            semantic_content: match (raw >> 2) & 0b11 {
                1 => SemanticContent::Input,
                2 => SemanticContent::Prompt,
                _ => SemanticContent::Output,
            },
            semantic_content_clear_eol: raw & (1 << 4) != 0,
        }
    }
}

const fn charset_code(value: charsets::Charset) -> u16 {
    match value {
        charsets::Charset::Utf8 => 0,
        charsets::Charset::Ascii => 1,
        charsets::Charset::British => 2,
        charsets::Charset::DecSpecial => 3,
    }
}

const fn charset_from_code(raw: u16) -> charsets::Charset {
    match raw {
        1 => charsets::Charset::Ascii,
        2 => charsets::Charset::British,
        3 => charsets::Charset::DecSpecial,
        _ => charsets::Charset::Utf8,
    }
}

const fn slot_code(value: charsets::Slots) -> u16 {
    match value {
        charsets::Slots::G0 => 0,
        charsets::Slots::G1 => 1,
        charsets::Slots::G2 => 2,
        charsets::Slots::G3 => 3,
    }
}

const fn slot_from_code(raw: u16) -> Option<charsets::Slots> {
    match raw {
        0 => Some(charsets::Slots::G0),
        1 => Some(charsets::Slots::G1),
        2 => Some(charsets::Slots::G2),
        3 => Some(charsets::Slots::G3),
        _ => None,
    }
}

const fn encode_charset_state(value: CharsetState) -> u16 {
    let mut raw = 0u16;
    raw |= charset_code(value.charsets.get(charsets::Slots::G0));
    raw |= charset_code(value.charsets.get(charsets::Slots::G1)) << 2;
    raw |= charset_code(value.charsets.get(charsets::Slots::G2)) << 4;
    raw |= charset_code(value.charsets.get(charsets::Slots::G3)) << 6;
    raw |= slot_code(value.gl) << 8;
    raw |= slot_code(value.gr) << 10;
    if let Some(slot) = value.single_shift {
        raw |= (slot_code(slot) + 1) << 12;
    }
    raw
}

fn decode_charset_state(raw: u16) -> CharsetState {
    let mut result = CharsetState::default();
    result.gl = slot_from_code((raw >> 8) & 0b11).unwrap_or(result.gl);
    result.gr = slot_from_code((raw >> 10) & 0b11).unwrap_or(result.gr);
    result.single_shift = {
        let shift = (raw >> 12) & 0b111;
        if shift == 0 {
            None
        } else {
            slot_from_code(shift - 1)
        }
    };
    result
        .charsets
        .set(charsets::Slots::G0, charset_from_code(raw & 0b11));
    result
        .charsets
        .set(charsets::Slots::G1, charset_from_code((raw >> 2) & 0b11));
    result
        .charsets
        .set(charsets::Slots::G2, charset_from_code((raw >> 4) & 0b11));
    result
        .charsets
        .set(charsets::Slots::G3, charset_from_code((raw >> 6) & 0b11));
    result
}

/// One byte in the fixed Kitty keyboard flag stack.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct KittyFlags {
    pub disambiguate: bool,
    pub report_events: bool,
    pub report_alternates: bool,
    pub report_all: bool,
    pub report_associated: bool,
}

impl KittyFlags {
    const fn from_native(value: NativeFlags) -> Self {
        Self {
            disambiguate: value.disambiguate,
            report_events: value.report_events,
            report_alternates: value.report_alternates,
            report_all: value.report_all,
            report_associated: value.report_associated,
        }
    }

    const fn native(self) -> NativeFlags {
        NativeFlags {
            disambiguate: self.disambiguate,
            report_events: self.report_events,
            report_alternates: self.report_alternates,
            report_all: self.report_all,
            report_associated: self.report_associated,
        }
    }

    const fn encode(self) -> u8 {
        (self.disambiguate as u8)
            | ((self.report_events as u8) << 1)
            | ((self.report_alternates as u8) << 2)
            | ((self.report_all as u8) << 3)
            | ((self.report_associated as u8) << 4)
    }

    const fn decode(raw: u8) -> Self {
        Self {
            disambiguate: raw & 1 != 0,
            report_events: raw & 2 != 0,
            report_alternates: raw & 4 != 0,
            report_all: raw & 8 != 0,
            report_associated: raw & 16 != 0,
        }
    }
}

/// The complete fixed-size Kitty keyboard stack.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct KittyKeyboard {
    pub index: u8,
    pub flags: [KittyFlags; 8],
}

impl KittyKeyboard {
    fn from_native(value: FlagStack) -> Self {
        Self {
            index: 0,
            flags: std::array::from_fn(|index| {
                if index == 0 {
                    KittyFlags::from_native(value.current())
                } else {
                    KittyFlags::default()
                }
            }),
        }
    }

    fn apply_to_native(self, stack: &mut FlagStack) {
        let index = usize::from(self.index).min(7);
        stack.set(SetMode::Set, self.flags[index].native());
    }
}

/// The optional fixed-size saved cursor state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SavedCursorSnapshot {
    pub x: u16,
    pub y: u16,
    pub pen: Style,
    pub flags: SavedCursorFlags,
    pub charset: CharsetState,
}

/// Flags encoded with an optional saved cursor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SavedCursorFlags {
    pub protected: bool,
    pub pending_wrap: bool,
    pub origin: bool,
}

impl SavedCursorFlags {
    const fn encode(self) -> u8 {
        (self.protected as u8) | ((self.pending_wrap as u8) << 1) | ((self.origin as u8) << 2)
    }

    const fn decode(raw: u8) -> Self {
        Self {
            protected: raw & 1 != 0,
            pending_wrap: raw & 2 != 0,
            origin: raw & 4 != 0,
        }
    }
}

impl SavedCursorSnapshot {
    /// Number of bytes in the fixed saved cursor.
    pub const LEN: usize = 23;

    const fn from_native(value: &SavedCursor) -> Self {
        Self {
            x: value.x,
            y: value.y,
            pen: value.style,
            flags: SavedCursorFlags {
                protected: value.protected,
                pending_wrap: value.pending_wrap,
                origin: value.origin,
            },
            charset: value.charset,
        }
    }

    fn to_native(self, cols: u16, rows: u16) -> SavedCursor {
        let x = self.x.min(cols - 1);
        SavedCursor {
            x,
            y: self.y.min(rows - 1),
            style: self.pen,
            protected: self.flags.protected,
            pending_wrap: self.flags.pending_wrap && x == cols - 1,
            origin: self.flags.origin,
            charset: self.charset,
        }
    }

    /// Encode one optional saved cursor value.
    pub fn encode(self, out: &mut Vec<u8>) {
        io::write_int(out, self.x);
        io::write_int(out, self.y);
        style::encode(self.pen, out);
        out.push(self.flags.encode());
        io::write_int(out, encode_charset_state(self.charset));
    }

    /// Decode and validate one optional saved cursor value.
    pub fn decode(reader: &mut io::Reader<'_>) -> Result<Self> {
        Ok(Self {
            x: reader.read_int::<u16>()?,
            y: reader.read_int::<u16>()?,
            pen: style::decode_or_null(reader)?.unwrap_or_default(),
            flags: SavedCursorFlags::decode(reader.read_u8()?),
            charset: decode_charset_state(reader.read_int::<u16>()?),
        })
    }
}

/// The fixed fields at the start of every SCREEN payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    pub key: ScreenKey,
    pub page_count: u16,
    pub history_rows: u64,
    pub cursor_x: u16,
    pub cursor_y: u16,
    pub cursor_style: screen::CursorStyle,
    pub cursor_flags: CursorFlags,
    pub cursor_pen: Style,
    pub hyperlink_implicit_id: u32,
    pub charset: CharsetState,
    pub protected_mode: ansi::ProtectedMode,
    pub kitty_keyboard: KittyKeyboard,
    pub semantic_click: SemanticClick,
    pub saved_cursor_present: bool,
}

impl Header {
    /// Number of bytes in the fixed header.
    pub const LEN: usize = 53;

    /// Initialize the fixed header from one native screen.
    pub fn from_screen(screen: &Screen, key: ScreenKey, page_count: u16) -> Self {
        Self {
            key,
            page_count,
            history_rows: (screen.pages.total_rows() - usize::from(screen.pages.rows)) as u64,
            cursor_x: screen.cursor.x,
            cursor_y: screen.cursor.y,
            cursor_style: screen.cursor.cursor_style,
            cursor_flags: CursorFlags::from_cursor(&screen.cursor),
            cursor_pen: screen.cursor.style,
            hyperlink_implicit_id: screen.cursor.hyperlink_implicit_id,
            charset: screen.charset,
            protected_mode: screen.protected_mode,
            kitty_keyboard: KittyKeyboard::from_native(screen.kitty_keyboard),
            semantic_click: screen.semantic_prompt.click,
            saved_cursor_present: screen.saved_cursor.is_some(),
        }
    }

    /// Encode the fixed SCREEN payload header.
    pub fn encode(self, out: &mut Vec<u8>) {
        io::write_int(out, screen_key_code(self.key));
        io::write_int(out, self.page_count);
        io::write_int(out, self.history_rows);
        io::write_int(out, self.cursor_x);
        io::write_int(out, self.cursor_y);

        out.push(self.cursor_style as u8);
        out.push(self.cursor_flags.encode());
        style::encode(self.cursor_pen, out);
        io::write_int(out, self.hyperlink_implicit_id);

        io::write_int(out, encode_charset_state(self.charset));
        out.push(self.protected_mode as u8);

        out.push(self.kitty_keyboard.index);
        for flags in self.kitty_keyboard.flags {
            out.push(flags.encode());
        }
        let (kind, value) = match self.semantic_click {
            screen::SemanticClick::None => (0u8, 0u8),
            screen::SemanticClick::ClickEvents(value) => (
                1,
                match value {
                    crate::terminal::osc::semantic_prompt::ClickEvents::Absolute => 0,
                    crate::terminal::osc::semantic_prompt::ClickEvents::Relative => 1,
                },
            ),
            screen::SemanticClick::Cl(value) => (
                2,
                match value {
                    crate::terminal::osc::semantic_prompt::Click::Line => 0,
                    crate::terminal::osc::semantic_prompt::Click::Multiple => 1,
                    crate::terminal::osc::semantic_prompt::Click::ConservativeVertical => 2,
                    crate::terminal::osc::semantic_prompt::Click::SmartVertical => 3,
                },
            ),
        };
        out.push(kind);
        out.push(value);
        out.push(u8::from(self.saved_cursor_present));
        debug_assert_eq!(Self::LEN, out.len());
    }

    /// Decode the fixed SCREEN payload header.
    pub fn decode(reader: &mut io::Reader<'_>) -> Result<Self> {
        let key = screen_key_from_code(reader.read_int::<u16>()?).ok_or(Error::InvalidKey)?;
        let page_count = reader.read_int::<u16>()?;
        let history_rows = reader.read_int::<u64>()?;
        let cursor_x = reader.read_int::<u16>()?;
        let cursor_y = reader.read_int::<u16>()?;

        let cursor_style = match reader.read_u8()? {
            0 => screen::CursorStyle::Bar,
            1 => screen::CursorStyle::Block,
            2 => screen::CursorStyle::Underline,
            3 => screen::CursorStyle::BlockHollow,
            _ => screen::CursorStyle::Block,
        };
        let cursor_flags = CursorFlags::decode(reader.read_u8()?);
        let cursor_pen = style::decode_or_null(reader)?.unwrap_or_default();
        let hyperlink_implicit_id = reader.read_int::<u32>()?;

        let charset = decode_charset_state(reader.read_int::<u16>()?);
        let protected_mode = match reader.read_u8()? {
            1 => ansi::ProtectedMode::Iso,
            2 => ansi::ProtectedMode::Dec,
            _ => ansi::ProtectedMode::Off,
        };

        let index_raw = reader.read_u8()?;
        let index = if index_raw < 8 { index_raw } else { 0 };
        let mut flags = [KittyFlags::default(); 8];
        for entry in &mut flags {
            *entry = KittyFlags::decode(reader.read_u8()?);
        }

        let kind = reader.read_u8()?;
        let value = reader.read_u8()?;
        let semantic_click = match kind {
            1 => click_events_from_code(value)
                .map(screen::SemanticClick::ClickEvents)
                .unwrap_or(screen::SemanticClick::None),
            2 => click_from_code(value)
                .map(screen::SemanticClick::Cl)
                .unwrap_or(screen::SemanticClick::None),
            _ => screen::SemanticClick::None,
        };
        let saved_cursor_present = reader.read_u8()? != 0;

        Ok(Self {
            key,
            page_count,
            history_rows,
            cursor_x,
            cursor_y,
            cursor_style,
            cursor_flags,
            cursor_pen,
            hyperlink_implicit_id,
            charset,
            protected_mode,
            kitty_keyboard: KittyKeyboard { index, flags },
            semantic_click,
            saved_cursor_present,
        })
    }
}

const fn click_events_from_code(
    raw: u8,
) -> Option<crate::terminal::osc::semantic_prompt::ClickEvents> {
    match raw {
        0 => Some(crate::terminal::osc::semantic_prompt::ClickEvents::Absolute),
        1 => Some(crate::terminal::osc::semantic_prompt::ClickEvents::Relative),
        _ => None,
    }
}

const fn click_from_code(raw: u8) -> Option<crate::terminal::osc::semantic_prompt::Click> {
    match raw {
        0 => Some(crate::terminal::osc::semantic_prompt::Click::Line),
        1 => Some(crate::terminal::osc::semantic_prompt::Click::Multiple),
        2 => Some(crate::terminal::osc::semantic_prompt::Click::ConservativeVertical),
        3 => Some(crate::terminal::osc::semantic_prompt::Click::SmartVertical),
        _ => None,
    }
}

/// One decoded SCREEN sequence and the native screen keyed by its header.
pub struct Decoded {
    pub key: ScreenKey,
    pub history_rows: u64,
    pub screen: Screen,
}

/// Encode one SCREEN and its minimal suffix of complete native pages.
pub fn encode(
    screen: &mut Screen,
    key: ScreenKey,
    destination: &mut record::Writer<'_>,
) -> Result<()> {
    let first = screen.pages.get_top_left(PointTag::Active).node;
    let mut page_count = 0usize;
    let mut node = Some(first);
    while let Some(current) = node {
        page_count += 1;
        node = screen.pages.node(current).next();
    }
    let encoded_page_count = u16::try_from(page_count).map_err(|_| Error::PageCountOverflow)?;

    {
        let payload = destination.begin(Tag::SCREEN);
        if let Err(err) = encode_payload(screen, key, encoded_page_count, payload) {
            destination.cancel();
            return Err(err);
        }
        destination.finish()?;
    }

    let mut node = Some(first);
    while let Some(current) = node {
        node = screen.pages.node(current).next();
        let preserved = screen
            .pages
            .page_preserving_state(current)
            .map_err(|_| Error::OutOfMemory)?;
        {
            let page = preserved.page(&mut screen.pages);
            page::encode(page, destination)?;
        }
    }
    Ok(())
}

fn encode_payload(
    screen: &Screen,
    key: ScreenKey,
    page_count: u16,
    out: &mut Vec<u8>,
) -> Result<()> {
    Header::from_screen(screen, key, page_count).encode(out);
    if let Some(saved) = &screen.saved_cursor {
        SavedCursorSnapshot::from_native(saved).encode(out);
    }
    match &screen.cursor.hyperlink {
        Some(link) => hyperlink::encode(link, out)?,
        None => out.push(0),
    }
    Ok(())
}

/// Errors possible while restoring one SCREEN sequence.
pub fn decode(
    reader: &mut record::Reader<'_>,
    record_header: record::Header,
    options: screen::Options,
) -> Result<Decoded> {
    if record_header.tag != Tag::SCREEN {
        return Err(Error::UnexpectedRecordTag);
    }
    let mut payload = io::Reader::new(reader.payload());
    let header = Header::decode(&mut payload)?;
    let saved_cursor = if header.saved_cursor_present {
        Some(SavedCursorSnapshot::decode(&mut payload)?)
    } else {
        None
    };
    let cursor_hyperlink = decode_cursor_hyperlink(&mut payload)?;
    if !payload.is_empty() {
        return Err(Error::PayloadNotExhausted);
    }

    if header.page_count == 0 {
        return Err(Error::InvalidPageCount);
    }
    if options.cols == 0 || options.rows == 0 {
        return Err(Error::InvalidDimensions);
    }

    let page_options = pagelist::Options {
        cols: options.cols,
        rows: options.rows,
        max_size: if header.key == ScreenKey::Alternate {
            Some(0)
        } else {
            options.max_scrollback_bytes
        },
        max_lines: if header.key == ScreenKey::Alternate {
            Some(0)
        } else {
            options.max_scrollback_lines
        },
    };
    let mut builder = pagelist::Builder::init(page_options).map_err(Error::from)?;

    for index in 0..header.page_count {
        let page_header = reader.next_header()?;
        let decoder = page::Decoder::init(page_header, reader.payload())?;
        let capacity = decoder.capacity();
        let capacity = if index == header.page_count - 1 {
            pagelist::PageList::fill_pooled(capacity)
        } else {
            capacity
        };
        let node = builder.allocate_page(capacity).map_err(Error::from)?;
        decoder.decode(builder.page(node))?;
    }
    let mut pages = builder.finish().map_err(Error::from)?;

    let y = header.cursor_y.min(options.rows - 1);
    let row_pin = pages
        .pin(Point::Active(crate::terminal::point::Coordinate {
            x: 0,
            y: u32::from(y),
        }))
        .expect("active row exists");
    let x = header
        .cursor_x
        .min((pages.node(row_pin.node).cols() - 1) as u16);
    let pin = pages.track_pin(Pin::at(row_pin.node, x, row_pin.y));

    let mut cursor = Cursor::new(pin);
    cursor.x = x;
    cursor.y = y;
    cursor.cursor_style = header.cursor_style;
    cursor.pending_wrap =
        header.cursor_flags.pending_wrap && x == (pages.node(row_pin.node).cols() - 1) as u16;
    cursor.protected = header.cursor_flags.protected;
    cursor.style = header.cursor_pen;
    cursor.hyperlink_implicit_id = header.hyperlink_implicit_id;
    cursor.semantic_content = header.cursor_flags.semantic_content;
    cursor.semantic_content_clear_eol = header.cursor_flags.semantic_content_clear_eol;

    let mut kitty_keyboard = FlagStack::default();
    header.kitty_keyboard.apply_to_native(&mut kitty_keyboard);

    let mut result = Screen {
        history_revision: 0,
        pages,
        no_scrollback: header.key == ScreenKey::Alternate
            || options.max_scrollback_bytes == Some(0),
        cursor,
        saved_cursor: saved_cursor.map(|saved| saved.to_native(options.cols, options.rows)),
        selection: None,
        charset: header.charset,
        protected_mode: header.protected_mode,
        kitty_keyboard,
        kitty_images: Default::default(),
        semantic_prompt: screen::SemanticPrompt {
            seen: false,
            click: header.semantic_click,
        },
        dirty: Default::default(),
    };
    result
        .manual_style_update()
        .map_err(|_| Error::OutOfMemory)?;

    if let Some(value) = cursor_hyperlink {
        match &value.id {
            crate::terminal::hyperlink::HyperlinkId::Explicit(id) => {
                result
                    .start_hyperlink(&value.uri, Some(id))
                    .map_err(|_| Error::OutOfMemory)?;
            }
            crate::terminal::hyperlink::HyperlinkId::Implicit(id) => {
                let id = *id;
                result.cursor.hyperlink_implicit_id = id;
                result
                    .start_hyperlink(&value.uri, None)
                    .map_err(|_| Error::OutOfMemory)?;
                result.cursor.hyperlink_implicit_id = header.hyperlink_implicit_id;
            }
        }
    }

    result.semantic_prompt.seen = semantic_prompt_seen(&mut result);
    result.pages.assert_integrity();
    result.assert_integrity();

    Ok(Decoded {
        key: header.key,
        history_rows: header.history_rows,
        screen: result,
    })
}

fn semantic_prompt_seen(screen: &mut Screen) -> bool {
    if screen.cursor.semantic_content != SemanticContent::Output {
        return true;
    }

    let mut node = Some(screen.pages.get_top_left(PointTag::Screen).node);
    while let Some(id) = node {
        let page = screen.pages.page(id);
        for y in 0..usize::from(page.size.rows) {
            let row = page.get_row(y);
            // SAFETY: `page` owns this row and its cells.
            if unsafe { (*row).semantic_prompt() } != crate::terminal::page::SemanticPrompt::None {
                return true;
            }
            let cells = unsafe { page.get_cells(row) };
            for cell in cells {
                if cell.semantic_content() == SemanticContent::Prompt {
                    return true;
                }
            }
        }
        node = screen.pages.node(id).next();
    }
    false
}

fn decode_cursor_hyperlink(reader: &mut io::Reader<'_>) -> Result<Option<Hyperlink>> {
    match reader.peek_u8()? {
        0 => {
            reader.read_u8()?;
            Ok(None)
        }
        _ => match hyperlink::decode(reader) {
            Ok(value) => Ok(Some(value)),
            Err(Error::EndOfStream) => {
                let remaining = reader.remaining();
                reader.discard(remaining)?;
                Ok(None)
            }
            Err(Error::InvalidKind | Error::InvalidUri | Error::InvalidExplicitId) => {
                let remaining = reader.remaining();
                reader.discard(remaining)?;
                Ok(None)
            }
            Err(err) => Err(err),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::snapshot::fixture;
    use crate::terminal::snapshot::record;

    fn test_charset_state() -> CharsetState {
        let mut result = CharsetState {
            gl: charsets::Slots::G1,
            gr: charsets::Slots::G3,
            single_shift: Some(charsets::Slots::G2),
            ..CharsetState::default()
        };
        result
            .charsets
            .set(charsets::Slots::G0, charsets::Charset::Utf8);
        result
            .charsets
            .set(charsets::Slots::G1, charsets::Charset::Ascii);
        result
            .charsets
            .set(charsets::Slots::G2, charsets::Charset::British);
        result
            .charsets
            .set(charsets::Slots::G3, charsets::Charset::DecSpecial);
        result
    }

    fn test_header() -> Header {
        let mut pen = Style::default();
        pen.set_fg_color(crate::terminal::style::Color::NONE);
        pen.set_bg_color(crate::terminal::style::Color::palette(0x7f));
        pen.set_underline_color(crate::terminal::style::Color::rgb(
            crate::terminal::color::RGB::new(0x12, 0x34, 0x56),
        ));
        pen.set_bold(true);
        pen.set_italic(true);
        pen.set_faint(true);
        pen.set_blink(true);
        pen.set_inverse(true);
        pen.set_invisible(true);
        pen.set_strikethrough(true);
        pen.set_overline(true);
        pen.set_underline(crate::terminal::sgr::Underline::Curly);

        Header {
            key: ScreenKey::Alternate,
            page_count: 0x0203,
            history_rows: 0x0102_0304_0506_0708,
            cursor_x: 0x0405,
            cursor_y: 0x0607,
            cursor_style: screen::CursorStyle::BlockHollow,
            cursor_flags: CursorFlags {
                pending_wrap: true,
                protected: false,
                semantic_content: SemanticContent::Prompt,
                semantic_content_clear_eol: true,
            },
            cursor_pen: pen,
            hyperlink_implicit_id: 0x0a0b_0c0d,
            charset: test_charset_state(),
            protected_mode: ansi::ProtectedMode::Dec,
            kitty_keyboard: KittyKeyboard {
                index: 7,
                flags: [
                    KittyFlags {
                        disambiguate: true,
                        ..KittyFlags::default()
                    },
                    KittyFlags {
                        report_events: true,
                        ..KittyFlags::default()
                    },
                    KittyFlags {
                        report_alternates: true,
                        ..KittyFlags::default()
                    },
                    KittyFlags {
                        report_all: true,
                        ..KittyFlags::default()
                    },
                    KittyFlags {
                        report_associated: true,
                        ..KittyFlags::default()
                    },
                    KittyFlags {
                        disambiguate: true,
                        report_events: true,
                        report_alternates: true,
                        report_all: true,
                        report_associated: true,
                    },
                    KittyFlags::default(),
                    KittyFlags {
                        disambiguate: true,
                        report_associated: true,
                        ..KittyFlags::default()
                    },
                ],
            },
            semantic_click: screen::SemanticClick::Cl(
                crate::terminal::osc::semantic_prompt::Click::SmartVertical,
            ),
            saved_cursor_present: true,
        }
    }

    fn test_saved_cursor() -> SavedCursorSnapshot {
        SavedCursorSnapshot {
            x: 0x0102,
            y: 0x0304,
            pen: Style::default(),
            flags: SavedCursorFlags {
                protected: true,
                pending_wrap: true,
                origin: true,
            },
            charset: test_charset_state(),
        }
    }

    #[test]
    fn screen_header_golden_encoding_and_decoding() {
        let mut encoded = Vec::new();
        test_header().encode(&mut encoded);
        let reference = fixture::parse(include_str!("testdata/screen-header-v1.hex"));
        fixture::expect_equal("screen-header-v1.hex", &reference, &encoded);
        assert_eq!(Header::LEN, reference.len());

        let mut reader = io::Reader::new(&reference);
        assert_eq!(test_header(), Header::decode(&mut reader).unwrap());
    }

    #[test]
    fn native_enum_values_used_by_the_screen_format() {
        assert_eq!(0, ScreenKey::Primary as usize);
        assert_eq!(1, ScreenKey::Alternate as usize);
        for (expected, value) in [
            screen::CursorStyle::Bar,
            screen::CursorStyle::Block,
            screen::CursorStyle::Underline,
            screen::CursorStyle::BlockHollow,
        ]
        .into_iter()
        .enumerate()
        {
            assert_eq!(expected, value as usize);
        }
        for (expected, value) in [
            SemanticContent::Output,
            SemanticContent::Input,
            SemanticContent::Prompt,
        ]
        .into_iter()
        .enumerate()
        {
            assert_eq!(expected, value as usize);
        }
        for (expected, value) in [
            charsets::Charset::Utf8,
            charsets::Charset::Ascii,
            charsets::Charset::British,
            charsets::Charset::DecSpecial,
        ]
        .into_iter()
        .enumerate()
        {
            assert_eq!(expected, value as usize);
        }
        for (expected, value) in [
            charsets::Slots::G0,
            charsets::Slots::G1,
            charsets::Slots::G2,
            charsets::Slots::G3,
        ]
        .into_iter()
        .enumerate()
        {
            assert_eq!(expected, value as usize);
        }
        for (expected, value) in [
            ansi::ProtectedMode::Off,
            ansi::ProtectedMode::Iso,
            ansi::ProtectedMode::Dec,
        ]
        .into_iter()
        .enumerate()
        {
            assert_eq!(expected, value as usize);
        }
    }

    #[test]
    fn cursor_kitty_and_saved_cursor_flag_bit_layouts() {
        let cases = [
            (
                CursorFlags {
                    pending_wrap: true,
                    ..Default::default()
                },
                1 << 0,
            ),
            (
                CursorFlags {
                    protected: true,
                    ..Default::default()
                },
                1 << 1,
            ),
            (
                CursorFlags {
                    semantic_content: SemanticContent::Input,
                    ..Default::default()
                },
                1 << 2,
            ),
            (
                CursorFlags {
                    semantic_content: SemanticContent::Prompt,
                    ..Default::default()
                },
                2 << 2,
            ),
            (
                CursorFlags {
                    semantic_content_clear_eol: true,
                    ..Default::default()
                },
                1 << 4,
            ),
        ];
        for (value, expected) in cases {
            assert_eq!(expected, value.encode());
        }

        let kitty_cases = [
            (
                KittyFlags {
                    disambiguate: true,
                    ..Default::default()
                },
                1 << 0,
            ),
            (
                KittyFlags {
                    report_events: true,
                    ..Default::default()
                },
                1 << 1,
            ),
            (
                KittyFlags {
                    report_alternates: true,
                    ..Default::default()
                },
                1 << 2,
            ),
            (
                KittyFlags {
                    report_all: true,
                    ..Default::default()
                },
                1 << 3,
            ),
            (
                KittyFlags {
                    report_associated: true,
                    ..Default::default()
                },
                1 << 4,
            ),
        ];
        for (value, expected) in kitty_cases {
            assert_eq!(expected, value.encode());
        }

        let saved_cases = [
            (
                SavedCursorFlags {
                    protected: true,
                    ..Default::default()
                },
                1 << 0,
            ),
            (
                SavedCursorFlags {
                    pending_wrap: true,
                    ..Default::default()
                },
                1 << 1,
            ),
            (
                SavedCursorFlags {
                    origin: true,
                    ..Default::default()
                },
                1 << 2,
            ),
        ];
        for (value, expected) in saved_cases {
            assert_eq!(expected, value.encode());
        }
    }

    #[test]
    fn header_encoding_accepts_canonical_state() {
        // Every canonical header value validates by construction. This keeps a
        // place for the upstream invalid-padding checks, which Rust's typed
        // representations cannot express.
        let mut encoded = Vec::new();
        test_header().encode(&mut encoded);
        assert_eq!(Header::LEN, encoded.len());
    }

    #[test]
    fn header_decoding_rejects_structural_values() {
        let mut invalid = [0u8; Header::LEN];
        invalid[0] = 2;
        let mut reader = io::Reader::new(&invalid);
        assert_eq!(Err(Error::InvalidKey), Header::decode(&mut reader));
    }

    #[test]
    fn header_decoding_normalizes_unknown_semantic_values() {
        let mut fixture_bytes = [0u8; Header::LEN];
        fixture_bytes[16] = 4;
        fixture_bytes[17] = 0xFF;
        fixture_bytes[18] = 3;
        fixture_bytes[39] = 0xD0;
        fixture_bytes[40] = 3;
        fixture_bytes[41] = 8;
        fixture_bytes[42..50].fill(0xFF);
        fixture_bytes[50] = 3;
        fixture_bytes[51] = 0xFF;
        fixture_bytes[52] = 2;

        let mut reader = io::Reader::new(&fixture_bytes);
        let decoded = Header::decode(&mut reader).unwrap();
        assert_eq!(screen::CursorStyle::Block, decoded.cursor_style);
        assert!(decoded.cursor_pen.is_default());
        assert!(decoded.cursor_flags.pending_wrap);
        assert!(decoded.cursor_flags.protected);
        assert_eq!(
            SemanticContent::Output,
            decoded.cursor_flags.semantic_content
        );
        assert!(decoded.cursor_flags.semantic_content_clear_eol);
        assert_eq!(None, decoded.charset.single_shift);
        assert_eq!(charsets::Slots::G0, decoded.charset.gr);
        assert_eq!(ansi::ProtectedMode::Off, decoded.protected_mode);
        assert_eq!(0, decoded.kitty_keyboard.index);
        for flags in decoded.kitty_keyboard.flags {
            assert!(flags.disambiguate);
            assert!(flags.report_events);
            assert!(flags.report_alternates);
            assert!(flags.report_all);
            assert!(flags.report_associated);
        }
        assert_eq!(screen::SemanticClick::None, decoded.semantic_click);
        assert!(decoded.saved_cursor_present);

        for (kind, value) in [(0u8, 1u8), (1, 2), (2, 4)] {
            let mut semantic_fixture = [0u8; Header::LEN];
            semantic_fixture[50] = kind;
            semantic_fixture[51] = value;
            let mut reader = io::Reader::new(&semantic_fixture);
            let decoded = Header::decode(&mut reader).unwrap();
            assert_eq!(screen::SemanticClick::None, decoded.semantic_click);
        }
    }

    #[test]
    fn header_decoding_rejects_every_truncation() {
        let reference = fixture::parse(include_str!("testdata/screen-header-v1.hex"));
        for len in 0..Header::LEN {
            let mut reader = io::Reader::new(&reference[..len]);
            assert_eq!(Err(Error::EndOfStream), Header::decode(&mut reader));
        }
    }

    #[test]
    fn native_screen_payload_omits_absent_optional_state() {
        let screen = Screen::init(screen::Options {
            cols: 2,
            rows: 2,
            max_scrollback_bytes: Some(0),
            max_scrollback_lines: None,
        })
        .unwrap();
        let mut encoded = Vec::new();
        encode_payload(&screen, ScreenKey::Primary, 1, &mut encoded).unwrap();
        assert_eq!(Header::LEN + 1, encoded.len());

        let mut reader = io::Reader::new(&encoded);
        let header = Header::decode(&mut reader).unwrap();
        assert_eq!(ScreenKey::Primary, header.key);
        assert_eq!(1, header.page_count);
        assert_eq!(0, header.history_rows);
        assert!(!header.saved_cursor_present);
        assert_eq!(None, decode_cursor_hyperlink(&mut reader).unwrap());
    }

    #[test]
    fn saved_cursor_golden_encoding_and_decoding() {
        let mut encoded = Vec::new();
        test_saved_cursor().encode(&mut encoded);
        let reference = fixture::parse(include_str!("testdata/screen-saved-cursor-v1.hex"));
        fixture::expect_equal("screen-saved-cursor-v1.hex", &reference, &encoded);
        assert_eq!(SavedCursorSnapshot::LEN, reference.len());

        let mut reader = io::Reader::new(&reference);
        assert_eq!(
            test_saved_cursor(),
            SavedCursorSnapshot::decode(&mut reader).unwrap()
        );
    }

    #[test]
    fn saved_cursor_decoding_normalizes_invalid_state() {
        let mut invalid = [0u8; SavedCursorSnapshot::LEN];
        invalid[4] = 3;
        invalid[20] = 0xF9;
        invalid[22] = 0xD0;
        let mut reader = io::Reader::new(&invalid);
        let decoded = SavedCursorSnapshot::decode(&mut reader).unwrap();
        assert!(decoded.pen.is_default());
        assert!(decoded.flags.protected);
        assert!(!decoded.flags.pending_wrap);
        assert!(!decoded.flags.origin);
        assert_eq!(None, decoded.charset.single_shift);
        assert_eq!(charsets::Slots::G0, decoded.charset.gr);
    }

    #[test]
    fn saved_cursor_decoding_rejects_every_truncation() {
        let reference = fixture::parse(include_str!("testdata/screen-saved-cursor-v1.hex"));
        for len in 0..SavedCursorSnapshot::LEN {
            let mut reader = io::Reader::new(&reference[..len]);
            assert_eq!(
                Err(Error::EndOfStream),
                SavedCursorSnapshot::decode(&mut reader)
            );
        }
    }

    #[test]
    fn cursor_hyperlink_null_encoding_and_decoding() {
        let none_encoded = vec![0u8];
        let mut reader = io::Reader::new(&none_encoded);
        assert_eq!(None, decode_cursor_hyperlink(&mut reader).unwrap());
    }

    #[test]
    fn framed_native_screen_and_page_sequence() {
        let mut screen = Screen::init(screen::Options {
            cols: 8,
            rows: 8,
            max_scrollback_bytes: Some(0),
            max_scrollback_lines: None,
        })
        .unwrap();

        screen.cursor_absolute(7, 6);
        screen.cursor.cursor_style = screen::CursorStyle::BlockHollow;
        screen.cursor.pending_wrap = true;
        screen.cursor.protected = false;
        screen.cursor.semantic_content = SemanticContent::Prompt;
        screen.cursor.semantic_content_clear_eol = true;
        screen.cursor.style = test_header().cursor_pen;
        screen.cursor.hyperlink_implicit_id = 0x0a0b_0c0d;
        screen.charset = test_charset_state();
        screen.protected_mode = ansi::ProtectedMode::Dec;
        screen.kitty_keyboard.set(SetMode::Set, NativeFlags::TRUE);
        screen.semantic_prompt = screen::SemanticPrompt {
            seen: true,
            click: screen::SemanticClick::Cl(
                crate::terminal::osc::semantic_prompt::Click::SmartVertical,
            ),
        };
        screen.saved_cursor = Some(SavedCursor {
            x: 0x0102,
            y: 0x0304,
            style: Style::default(),
            protected: true,
            pending_wrap: true,
            origin: true,
            charset: test_charset_state(),
        });
        screen.start_hyperlink(b"cursor-uri", None).unwrap();

        let mut destination = b"prefix".to_vec();
        let mut stream = record::Writer::new(&mut destination);
        encode(&mut screen, ScreenKey::Alternate, &mut stream).unwrap();
        drop(stream);
        assert_eq!(b"prefix", &destination[..6]);

        let mut reader = record::Reader::new(&destination[6..]);
        let header = reader.next_header().unwrap();
        let decoded = decode(
            &mut reader,
            header,
            screen::Options {
                cols: 8,
                rows: 8,
                max_scrollback_bytes: Some(0),
                max_scrollback_lines: None,
            },
        )
        .unwrap();
        assert_eq!(ScreenKey::Alternate, decoded.key);
        let restored = &decoded.screen;

        assert!(restored.no_scrollback);
        assert_eq!(7, restored.cursor.x);
        assert_eq!(6, restored.cursor.y);
        assert_eq!(
            screen::CursorStyle::BlockHollow,
            restored.cursor.cursor_style
        );
        assert!(restored.cursor.pending_wrap);
        assert_eq!(SemanticContent::Prompt, restored.cursor.semantic_content);
        assert_eq!(test_header().cursor_pen, restored.cursor.style);
        assert_ne!(0, restored.cursor.style_id);
        assert_eq!(0x0a0b_0c0e, restored.cursor.hyperlink_implicit_id);
        let restored_hyperlink = restored.cursor.hyperlink.as_ref().unwrap();
        assert_eq!(b"cursor-uri", &restored_hyperlink.uri[..]);
        match &restored_hyperlink.id {
            crate::terminal::hyperlink::HyperlinkId::Implicit(id) => {
                assert_eq!(0x0a0b_0c0d, *id)
            }
            crate::terminal::hyperlink::HyperlinkId::Explicit(_) => panic!("expected implicit"),
        }

        let restored_saved = restored.saved_cursor.unwrap();
        assert_eq!(7, restored_saved.x);
        assert_eq!(7, restored_saved.y);
        assert!(restored_saved.protected);
        assert!(restored_saved.pending_wrap);
        assert!(restored_saved.origin);
        assert_eq!(
            charsets::Charset::Ascii,
            restored.charset.charsets.get(charsets::Slots::G1)
        );
        assert_eq!(ansi::ProtectedMode::Dec, restored.protected_mode);
        assert!(restored.semantic_prompt.seen);
        assert_eq!(
            screen::SemanticClick::Cl(crate::terminal::osc::semantic_prompt::Click::SmartVertical),
            restored.semantic_prompt.click
        );
        assert_eq!(NativeFlags::TRUE, restored.kitty_keyboard.current());

        // Restored page-local cursor IDs are immediately usable.
        let mut restored = decoded.screen;
        restored.test_write_string("Z").unwrap();
        let written = restored
            .pages
            .get_cell(Point::Active(crate::terminal::point::Coordinate {
                x: 0,
                y: 7,
            }))
            .unwrap();
        assert_eq!(u32::from('Z'), unsafe { (*written.cell).codepoint() });
        assert_eq!(restored.cursor.style_id, unsafe {
            (*written.cell).style_id()
        });
        assert_eq!(restored.cursor.hyperlink_id, {
            let page = restored.pages.page(written.node);
            unsafe { page.lookup_hyperlink(written.cell) }.unwrap()
        });
        assert_eq!(SemanticContent::Prompt, unsafe {
            (*written.cell).semantic_content()
        });
    }

    #[test]
    fn screen_encodes_the_minimal_complete_page_active_suffix() {
        let probe = Screen::init(screen::Options {
            cols: 80,
            rows: 1,
            max_scrollback_bytes: Some(0),
            max_scrollback_lines: None,
        })
        .unwrap();
        let page_rows = probe
            .pages
            .node(probe.pages.first().unwrap())
            .capacity()
            .rows;
        let screen_rows = page_rows + 1;

        let mut screen = Screen::init(screen::Options {
            cols: 80,
            rows: screen_rows,
            max_scrollback_bytes: None,
            max_scrollback_lines: None,
        })
        .unwrap();
        screen.cursor_absolute(0, screen_rows - 1);
        for _ in 0..screen_rows {
            screen.test_write_string("\n").unwrap();
        }
        assert_eq!(3, screen.pages.total_pages());

        let active_top = screen.pages.get_top_left(PointTag::Active);
        let historical = screen.pages.get_top_left(PointTag::Screen).node;
        let mixed = screen.pages.node(historical).next().unwrap();
        let newest = screen.pages.node(mixed).next().unwrap();
        assert_eq!(mixed, active_top.node);
        assert_eq!(1, active_top.y);
        assert_eq!(None, screen.pages.node(newest).next());

        for (node, marker) in [(historical, 'A'), (mixed, 'B'), (newest, 'C')] {
            let page = screen.pages.page(node);
            let rac = page.get_row_and_cell(0, 0);
            unsafe {
                (*rac.cell).set_codepoint(u32::from(marker));
                (*rac.row).set_blank(false);
            }
        }

        let mut destination = Vec::new();
        let mut stream = record::Writer::new(&mut destination);
        encode(&mut screen, ScreenKey::Primary, &mut stream).unwrap();
        drop(stream);

        let mut reader = record::Reader::new(&destination);
        let record_header = reader.next_header().unwrap();
        assert_eq!(Tag::SCREEN, record_header.tag);
        let mut payload = io::Reader::new(reader.payload());
        let header = Header::decode(&mut payload).unwrap();
        assert_eq!(ScreenKey::Primary, header.key);
        assert_eq!(2, header.page_count);
        assert_eq!(
            (screen.pages.total_rows() - usize::from(screen.pages.rows)) as u64,
            header.history_rows
        );
        assert!(!header.saved_cursor_present);
        assert_eq!(None, decode_cursor_hyperlink(&mut payload).unwrap());

        let decoded_mixed_header = reader.next_header().unwrap();
        let decoded_mixed = page::decode(decoded_mixed_header, reader.payload()).unwrap();
        unsafe {
            assert_eq!(
                u32::from('B'),
                (*decoded_mixed.get_row_and_cell(0, 0).cell).codepoint()
            );
        }
        let decoded_newest_header = reader.next_header().unwrap();
        let decoded_newest = page::decode(decoded_newest_header, reader.payload()).unwrap();
        unsafe {
            assert_eq!(
                u32::from('C'),
                (*decoded_newest.get_row_and_cell(0, 0).cell).codepoint()
            );
        }

        let mut reader = record::Reader::new(&destination);
        let header = reader.next_header().unwrap();
        let mut decoded = decode(
            &mut reader,
            header,
            screen::Options {
                cols: 80,
                rows: screen_rows,
                max_scrollback_bytes: None,
                max_scrollback_lines: None,
            },
        )
        .unwrap();
        assert_eq!(2, decoded.screen.pages.total_pages());
        let restored_top = decoded.screen.pages.get_top_left(PointTag::Active);
        assert_eq!(1, restored_top.y);
        let top_id = decoded.screen.pages.get_top_left(PointTag::Screen).node;
        unsafe {
            assert_eq!(
                u32::from('B'),
                (*decoded
                    .screen
                    .pages
                    .page(top_id)
                    .get_row_and_cell(0, 0)
                    .cell)
                    .codepoint()
            );
        }
        let next_id = decoded.screen.pages.node(top_id).next().unwrap();
        unsafe {
            assert_eq!(
                u32::from('C'),
                (*decoded
                    .screen
                    .pages
                    .page(next_id)
                    .get_row_and_cell(0, 0)
                    .cell)
                    .codepoint()
            );
        }
    }

    #[test]
    fn screen_restoration_normalizes_invalid_cursor_positions() {
        let mut screen = Screen::init(screen::Options {
            cols: 2,
            rows: 2,
            max_scrollback_bytes: Some(0),
            max_scrollback_lines: None,
        })
        .unwrap();

        let cases = [
            (u16::MAX, u16::MAX, true, 1, 1, true),
            (0, 0, true, 0, 0, false),
        ];

        for (x, y, pending_wrap, expected_x, expected_y, expected_pending_wrap) in cases {
            let mut destination = Vec::new();
            let mut stream = record::Writer::new(&mut destination);

            let mut header = Header::from_screen(&screen, ScreenKey::Primary, 1);
            header.cursor_x = x;
            header.cursor_y = y;
            header.cursor_flags.pending_wrap = pending_wrap;
            header.saved_cursor_present = false;
            let payload = stream.begin(Tag::SCREEN);
            header.encode(payload);
            payload.push(0);
            stream.finish().unwrap();
            let page = screen
                .pages
                .page(screen.pages.get_top_left(PointTag::Active).node);
            page::encode(page, &mut stream).unwrap();
            drop(stream);

            let mut reader = record::Reader::new(&destination);
            let header = reader.next_header().unwrap();
            let decoded = decode(
                &mut reader,
                header,
                screen::Options {
                    cols: 2,
                    rows: 2,
                    max_scrollback_bytes: Some(0),
                    max_scrollback_lines: None,
                },
            )
            .unwrap();
            assert_eq!(expected_x, decoded.screen.cursor.x);
            assert_eq!(expected_y, decoded.screen.cursor.y);
            assert_eq!(expected_pending_wrap, decoded.screen.cursor.pending_wrap);
        }
    }

    #[test]
    fn screen_validates_pending_wrap_against_a_mixed_width_cursor_page() {
        let screen = Screen::init(screen::Options {
            cols: 8,
            rows: 1,
            max_scrollback_bytes: Some(0),
            max_scrollback_lines: None,
        })
        .unwrap();
        let mut narrow_page = crate::terminal::page::Page::init(crate::terminal::page::Capacity {
            cols: 4,
            rows: 1,
            ..Default::default()
        })
        .unwrap();

        let mut destination = Vec::new();
        let mut stream = record::Writer::new(&mut destination);
        let mut header = Header::from_screen(&screen, ScreenKey::Primary, 1);
        header.cursor_x = 3;
        header.cursor_y = 0;
        header.cursor_flags.pending_wrap = true;
        header.saved_cursor_present = false;
        let payload = stream.begin(Tag::SCREEN);
        header.encode(payload);
        payload.push(0);
        stream.finish().unwrap();
        page::encode(&narrow_page, &mut stream).unwrap();
        drop(stream);

        let mut reader = record::Reader::new(&destination);
        let header = reader.next_header().unwrap();
        let decoded = decode(
            &mut reader,
            header,
            screen::Options {
                cols: 8,
                rows: 1,
                max_scrollback_bytes: Some(0),
                max_scrollback_lines: None,
            },
        )
        .unwrap();
        let pin = decoded
            .screen
            .pages
            .tracked_pin(decoded.screen.cursor.page_pin);
        assert_eq!(4, decoded.screen.pages.node(pin.node).cols());
        assert_eq!(3, decoded.screen.cursor.x);
        assert!(decoded.screen.cursor.pending_wrap);
        narrow_page.deinit();
    }

    #[test]
    fn screen_clamps_a_decoded_saved_cursor_to_terminal_dimensions() {
        let mut screen = Screen::init(screen::Options {
            cols: 2,
            rows: 2,
            max_scrollback_bytes: Some(0),
            max_scrollback_lines: None,
        })
        .unwrap();
        let mut destination = Vec::new();
        let mut stream = record::Writer::new(&mut destination);
        let mut header = Header::from_screen(&screen, ScreenKey::Primary, 1);
        header.saved_cursor_present = true;
        let payload = stream.begin(Tag::SCREEN);
        header.encode(payload);
        SavedCursorSnapshot {
            x: u16::MAX,
            y: u16::MAX,
            pen: Style::default(),
            flags: SavedCursorFlags {
                pending_wrap: true,
                ..Default::default()
            },
            charset: CharsetState::default(),
        }
        .encode(payload);
        payload.push(0);
        stream.finish().unwrap();
        let active = screen.pages.get_top_left(PointTag::Active).node;
        page::encode(screen.pages.page(active), &mut stream).unwrap();
        drop(stream);

        let mut reader = record::Reader::new(&destination);
        let header = reader.next_header().unwrap();
        let decoded = decode(
            &mut reader,
            header,
            screen::Options {
                cols: 2,
                rows: 2,
                max_scrollback_bytes: Some(0),
                max_scrollback_lines: None,
            },
        )
        .unwrap();
        let saved = decoded.screen.saved_cursor.unwrap();
        assert_eq!(1, saved.x);
        assert_eq!(1, saved.y);
        assert!(saved.pending_wrap);
    }

    #[test]
    fn screen_restoration_rejects_invalid_and_incomplete_sequences() {
        let mut screen = Screen::init(screen::Options {
            cols: 2,
            rows: 2,
            max_scrollback_bytes: Some(0),
            max_scrollback_lines: None,
        })
        .unwrap();
        let mut destination = Vec::new();
        let mut stream = record::Writer::new(&mut destination);
        encode(&mut screen, ScreenKey::Primary, &mut stream).unwrap();
        drop(stream);

        for len in 0..destination.len() {
            let mut reader = record::Reader::new(&destination[..len]);
            let Ok(header) = reader.next_header() else {
                continue;
            };
            assert!(
                decode(
                    &mut reader,
                    header,
                    screen::Options {
                        cols: 2,
                        rows: 2,
                        max_scrollback_bytes: Some(0),
                        max_scrollback_lines: None,
                    }
                )
                .is_err()
            );
        }

        let mut empty = Vec::new();
        let mut stream = record::Writer::new(&mut empty);
        let payload = stream.begin(Tag::SCREEN);
        Header::from_screen(&screen, ScreenKey::Primary, 0).encode(payload);
        payload.push(0);
        stream.finish().unwrap();
        drop(stream);
        let mut reader = record::Reader::new(&empty);
        let header = reader.next_header().unwrap();
        assert_eq!(
            Err(Error::InvalidPageCount),
            decode(
                &mut reader,
                header,
                screen::Options {
                    cols: 2,
                    rows: 2,
                    max_scrollback_bytes: Some(0),
                    max_scrollback_lines: None,
                }
            )
            .map(|_| ())
        );
    }

    #[test]
    fn screen_decode_ignores_an_invalid_cursor_hyperlink() {
        let mut screen = Screen::init(screen::Options {
            cols: 1,
            rows: 1,
            max_scrollback_bytes: Some(0),
            max_scrollback_lines: None,
        })
        .unwrap();
        let mut destination = Vec::new();
        let mut stream = record::Writer::new(&mut destination);
        let mut header = test_header();
        header.key = ScreenKey::Primary;
        header.page_count = 1;
        header.cursor_x = 0;
        header.cursor_y = 0;
        header.cursor_flags.pending_wrap = false;
        header.saved_cursor_present = false;
        let payload = stream.begin(Tag::SCREEN);
        header.encode(payload);
        payload.push(1);
        io::write_int(payload, 1u32);
        io::write_int(payload, 0u32);
        stream.finish().unwrap();
        let active = screen.pages.get_top_left(PointTag::Active).node;
        page::encode(screen.pages.page(active), &mut stream).unwrap();
        drop(stream);

        let mut reader = record::Reader::new(&destination);
        let header = reader.next_header().unwrap();
        let decoded = decode(
            &mut reader,
            header,
            screen::Options {
                cols: 1,
                rows: 1,
                max_scrollback_bytes: None,
                max_scrollback_lines: None,
            },
        )
        .unwrap();
        assert_eq!(None, decoded.screen.cursor.hyperlink);
    }

    #[test]
    fn screen_decode_ignores_a_page_with_an_empty_hyperlink_uri() {
        let mut destination = Vec::new();
        let mut stream = record::Writer::new(&mut destination);
        let screen = Screen::init(screen::Options {
            cols: 1,
            rows: 1,
            max_scrollback_bytes: Some(0),
            max_scrollback_lines: None,
        })
        .unwrap();
        let mut header = Header::from_screen(&screen, ScreenKey::Primary, 1);
        header.cursor_x = 0;
        header.cursor_y = 0;
        header.cursor_flags.pending_wrap = false;
        header.saved_cursor_present = false;
        let payload = stream.begin(Tag::SCREEN);
        header.encode(payload);
        payload.push(0);
        stream.finish().unwrap();

        let page_header = page::Header {
            columns: 1,
            rows: 1,
            style_count: 0,
            hyperlink_count: 1,
            style_capacity: 16,
            hyperlink_capacity_bytes: 512,
            grapheme_capacity_bytes: 0,
            string_capacity_bytes: 0,
        };
        let page_payload = stream.begin(Tag::PAGE);
        page_header.encode(page_payload);
        io::write_int(page_payload, 1u16);
        page_payload.push(1);
        io::write_int(page_payload, 1u32);
        io::write_int(page_payload, 0u32);
        page_payload.push(3 << 4);
        io::write_int(page_payload, 1u16);
        io::write_int(
            page_payload,
            u64::from('A') << 2 | (1u64 << 45) | (1u64 << 48),
        );
        io::write_int(page_payload, 0u32);
        stream.finish().unwrap();
        drop(stream);

        let mut reader = record::Reader::new(&destination);
        let header = reader.next_header().unwrap();
        let mut decoded = decode(
            &mut reader,
            header,
            screen::Options {
                cols: 1,
                rows: 1,
                max_scrollback_bytes: None,
                max_scrollback_lines: None,
            },
        )
        .unwrap();
        let pin = decoded
            .screen
            .pages
            .tracked_pin(decoded.screen.cursor.page_pin);
        let rac = decoded.screen.pages.pin_row_and_cell(pin);
        unsafe {
            assert_eq!(u32::from('A'), (*rac.cell).codepoint());
            assert!(!(*rac.cell).is_hyperlink());
        }
        decoded
            .screen
            .resize(screen::Resize {
                cols: 2,
                rows: 1,
                reflow: false,
                pull_scrollback: true,
            })
            .unwrap();
    }

    #[test]
    fn screen_resizes_a_decoded_max_width_page_to_a_narrow_width() {
        let screen = Screen::init(screen::Options {
            cols: 8,
            rows: 1,
            max_scrollback_bytes: Some(0),
            max_scrollback_lines: None,
        })
        .unwrap();
        let wide_page = crate::terminal::page::Page::init(crate::terminal::page::Capacity {
            cols: u16::MAX,
            rows: 215,
            ..Default::default()
        })
        .unwrap();
        let mut destination = Vec::new();
        let mut stream = record::Writer::new(&mut destination);
        let mut header = Header::from_screen(&screen, ScreenKey::Primary, 1);
        header.cursor_x = 0;
        header.cursor_y = 0;
        header.saved_cursor_present = false;
        let payload = stream.begin(Tag::SCREEN);
        header.encode(payload);
        payload.push(0);
        stream.finish().unwrap();
        page::encode(&wide_page, &mut stream).unwrap();
        drop(stream);

        let mut reader = record::Reader::new(&destination);
        let header = reader.next_header().unwrap();
        let mut decoded = decode(
            &mut reader,
            header,
            screen::Options {
                cols: 8,
                rows: 1,
                max_scrollback_bytes: Some(0),
                max_scrollback_lines: None,
            },
        )
        .unwrap();
        decoded
            .screen
            .resize(screen::Resize {
                cols: 2,
                rows: 1,
                reflow: false,
                pull_scrollback: true,
            })
            .unwrap();
        wid_page_cleanup(wide_page);
    }

    fn wid_page_cleanup(mut page: crate::terminal::page::Page) {
        page.deinit();
    }
}
