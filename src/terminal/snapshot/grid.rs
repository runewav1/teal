//! Grid (rows, cells, and grapheme suffixes) encoding.
//!
//! This is a port of `src/terminal/snapshot/grid.zig`.
//!
//! A grid contains the rows and cells of a terminal page. Its dimensions come
//! from the containing record. The encoder writes exactly `rows` row records
//! followed by one grapheme suffix section.
//!
//! ## Row
//!
//! | Offset | Size              | Field                      |
//! | -----: | ----------------: | :------------------------- |
//! |      0 |                 1 | Row flags                  |
//! |      1 |                 2 | Encoded cell count (`u16`) |
//! |      3 | `width` * `count` | Encoded cells              |
//!
//! Row flag bits 0 and 1 are wrap and wrap continuation, bits 2-3 are the
//! semantic prompt, and bits 4-5 select the encoded cell width (one, two,
//! four, or eight bytes per cell).
//!
//! ## Cell
//!
//! ```text
//!  bit 0 +-------------------------------+
//!        | Content kind (2 bits)         |
//!  bit 2 +-------------------------------+
//!        | Content (24 bits)             |
//! bit 26 +-------------------------------+
//!        | Style ID (16 bits)            |
//! bit 42 +-------------------------------+
//!        | Width kind (2 bits)           |
//! bit 44 +-------------------------------+
//!        | Protected                     |
//! bit 45 +-------------------------------+
//!        | Hyperlink flag                |
//! bit 46 +-------------------------------+
//!        | Semantic content (2 bits)     |
//! bit 48 +-------------------------------+
//!        | Hyperlink ID (16 bits)        |
//! bit 64 +-------------------------------+
//! ```
//!
//! ## Grapheme suffix section
//!
//! A `u32` entry count followed by entries of `u16` row, `u16` column, `u16`
//! codepoint count, and `u32` codepoints.
//!
//! # Divergence from Ghostty
//!
//! Plain codepoint and style bits match the wire layout. Other rows need
//! field-by-field conversion, including hyperlink IDs from a side table.

use super::io;
use super::{Error, Result};
use crate::terminal::hyperlink;
use crate::terminal::page::Page;
use crate::terminal::page::{Cell, ContentTag, GRAPHEME_MAX_LEN, Row, SemanticContent, Wide};
use crate::terminal::size::StyleCountInt;

const KIND_BG_PALETTE: u8 = 2;
const KIND_BG_RGB: u8 = 3;

const KITTY_VIRTUAL_PLACEHOLDER: u32 = 0x10EEEE;

const FLAG_WRAP: u8 = 1 << 0;
const FLAG_WRAP_CONTINUATION: u8 = 1 << 1;
const FLAG_SEMANTIC_SHIFT: u8 = 2;
const FLAG_WIDTH_SHIFT: u8 = 4;

const CELL_WIDTH_MASK: u64 = 0b11 << 42;

/// Decode every row, cell, and grapheme suffix directly into an initialized,
/// empty page.
///
/// Dimensions come from the page's `size`; the grid does not encode them.
pub fn decode(
    page: &mut Page,
    reader: &mut io::Reader<'_>,
    style_remap: &StyleRemap,
    hyperlink_remap: &HyperlinkRemap,
) -> Result<()> {
    for y in 0..usize::from(page.size.rows) {
        let flags = reader.read_u8()?;
        let count = reader.read_int::<u16>()? as usize;

        let width = (flags >> FLAG_WIDTH_SHIFT) & 0b11;
        let row_ptr = page.get_row(y);

        if flags != 0 || count != 0 {
            let semantic_prompt = match (flags >> FLAG_SEMANTIC_SHIFT) & 0b11 {
                0 => crate::terminal::page::SemanticPrompt::None,
                1 => crate::terminal::page::SemanticPrompt::Prompt,
                2 => crate::terminal::page::SemanticPrompt::PromptContinuation,
                _ => crate::terminal::page::SemanticPrompt::None,
            };
            // SAFETY: `page` owns this row.
            let row = unsafe { &mut *row_ptr };
            row.set_wrap(flags & FLAG_WRAP != 0);
            row.set_wrap_continuation(flags & FLAG_WRAP_CONTINUATION != 0);
            row.set_semantic_prompt(semantic_prompt);
        }

        // The raw pointer leaves `page` available for the style and hyperlink
        // side tables while the cells are written. `cells_ptr_mut` bounds
        // checks the row; `count` is checked against the returned length.
        let (cells, cells_len) = page.cells_ptr_mut(y);
        if count > cells_len {
            return Err(Error::InvalidRowCellCount);
        }
        if count == 0 {
            continue;
        }

        match width {
            0 | 1 => {
                // SAFETY: `count <= cells_len`, the pointer belongs to this
                // page's row, and the page is not otherwise used here.
                let cells = unsafe { std::slice::from_raw_parts_mut(cells, count) };
                decode_narrow_cells(width, reader, cells)?;
            }
            2 => decode_word_cells(
                2,
                page,
                row_ptr,
                cells,
                cells_len,
                count,
                reader,
                style_remap,
                hyperlink_remap,
            )?,
            _ => {
                decode_word_cells(
                    8,
                    page,
                    row_ptr,
                    cells,
                    cells_len,
                    count,
                    reader,
                    style_remap,
                    hyperlink_remap,
                )?;
                // The implicit cell after a short row is narrow, which resolves
                // a trailing wide marker exactly like an explicit neighbor.
                // SAFETY: as above; the pointer is still valid for the row.
                let cells = unsafe { std::slice::from_raw_parts_mut(cells, cells_len) };
                if count < cells_len && cells[count - 1].wide() == Wide::Wide {
                    cells[count - 1].set_wide(Wide::Narrow);
                }
            }
        }
    }

    decode_graphemes(page, reader)
}

fn decode_narrow_cells(width: u8, reader: &mut io::Reader<'_>, cells: &mut [Cell]) -> Result<()> {
    if width == 0 {
        let bytes = reader.read_exact(cells.len())?;
        for (cell, &byte) in cells.iter_mut().zip(bytes) {
            *cell = Cell::init(u32::from(byte));
        }
    } else {
        let bytes = reader.read_exact(cells.len() * 2)?;
        let (pairs, _) = bytes.as_chunks::<2>();
        for (cell, pair) in cells.iter_mut().zip(pairs) {
            let cp = u16::from_le_bytes(*pair);
            *cell = Cell::init(if (0xD800..=0xDFFF).contains(&cp) {
                0xFFFD
            } else {
                u32::from(cp)
            });
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn decode_word_cells(
    width: u8,
    page: &mut Page,
    row: *mut Row,
    cells: *mut Cell,
    cells_len: usize,
    count: usize,
    reader: &mut io::Reader<'_>,
    style_remap: &StyleRemap,
    hyperlink_remap: &HyperlinkRemap,
) -> Result<()> {
    assert!(count <= cells_len);
    if width == 2 {
        let words = reader.read_exact(count * 4)?.as_chunks::<4>().0;
        // Common colored output: one style across an entire Latin-1 run.
        // Require every other field to be clear before skipping validation.
        let style = u32::from_le_bytes(words[0]) & (0x3f << 26);
        if words
            .iter()
            .all(|&word| u32::from_le_bytes(word) & !(0xff << 2) == style)
        {
            let native = if style == 0 {
                0
            } else {
                style_remap.get((style >> 26) as u16)
            };
            if native != 0 {
                // SAFETY: the remap points into this page's live style set;
                // count came from the u16 row header.
                unsafe {
                    page.styles.use_multiple(page.memory, native, count as u16);
                    (*row).set_styled(true);
                }
            }
            // SAFETY: the caller checked the row bounds. No page metadata is
            // accessed while this cell slice is live.
            let dest = unsafe { std::slice::from_raw_parts_mut(cells, count) };
            for (cell, &word) in dest.iter_mut().zip(words) {
                *cell = Cell::init((u32::from_le_bytes(word) >> 2) & 0xff);
                cell.set_style_id(native);
            }
        } else {
            for (x, &word) in words.iter().enumerate() {
                let bits = u64::from(u32::from_le_bytes(word));
                apply_cell(page, row, cells, x, bits, style_remap, hyperlink_remap);
            }
        }
        return Ok(());
    }
    let mut row_or = 0u64;
    let words = reader.read_exact(count * 8)?.as_chunks::<8>().0;
    for (x, &word) in words.iter().enumerate() {
        let bits = u64::from_le_bytes(word);
        row_or |= bits;
        apply_cell(page, row, cells, x, bits, style_remap, hyperlink_remap);
    }
    if row_or & CELL_WIDTH_MASK != 0 {
        // SAFETY: `count <= cells_len` and the pointer belongs to this page's
        // row for the duration of the call.
        let cells = unsafe { std::slice::from_raw_parts_mut(cells, cells_len) };
        for x in 0..count {
            normalize_wide(row, cells, x);
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn apply_cell(
    page: &mut Page,
    row: *mut Row,
    cells: *mut Cell,
    x: usize,
    bits: u64,
    style_remap: &StyleRemap,
    hyperlink_remap: &HyperlinkRemap,
) {
    // SAFETY: the caller guarantees `x` is within the row's cell array.
    let cell_ptr = unsafe { cells.add(x) };
    let mut cell = Cell::default();
    if bits == 0 {
        unsafe { *cell_ptr = cell };
        return;
    }

    let kind = (bits & 0b11) as u8;
    let content = ((bits >> 2) & 0xFF_FFFF) as u32;
    let style_id = ((bits >> 26) & 0xFFFF) as u16;
    let width = ((bits >> 42) & 0b11) as u8;
    let protected = (bits >> 44) & 1 != 0;
    let semantic = ((bits >> 46) & 0b11) as u8;
    let link_encoded = ((bits >> 48) & 0xFFFF) as u16;

    match kind {
        KIND_BG_PALETTE => cell.set_content_palette(content as u8),
        KIND_BG_RGB => {
            cell.set_content_rgb(crate::terminal::page::CellRgb {
                r: content as u8,
                g: (content >> 8) as u8,
                b: (content >> 16) as u8,
            });
        }
        _ => {
            let cp = if valid_scalar(content) {
                content
            } else {
                0xFFFD
            };
            cell.set_codepoint(cp);
            if cp == KITTY_VIRTUAL_PLACEHOLDER {
                // SAFETY: `row` belongs to `page`.
                unsafe { (*row).set_kitty_virtual_placeholder(true) };
            }
        }
    }

    cell.set_wide(match width {
        1 => Wide::Wide,
        2 => Wide::SpacerTail,
        3 => Wide::SpacerHead,
        _ => Wide::Narrow,
    });
    cell.set_protected(protected);
    cell.set_semantic_content(match semantic {
        1 => SemanticContent::Input,
        2 => SemanticContent::Prompt,
        _ => SemanticContent::Output,
    });

    if style_id != 0 {
        let native = style_remap.get(style_id);
        if native != 0 {
            cell.set_style_id(native);
            // SAFETY: `page` owns its style set and this ID.
            unsafe { page.styles.use_ref(page.memory, native) };
            // SAFETY: `row` belongs to `page`.
            unsafe { (*row).set_styled(true) };
        }
    }

    // SAFETY: `cell_ptr` is a valid, initialized cell in this page's row.
    unsafe { *cell_ptr = cell };

    if link_encoded != 0 {
        let link = hyperlink_remap.get(link_encoded);
        if link != 0 {
            // SAFETY: `page` owns its hyperlink set and this ID.
            unsafe { page.hyperlink_set.use_ref(page.memory, link) };
            // SAFETY: `row` and `cell_ptr` belong to `page`.
            if unsafe { page.set_hyperlink(row, cell_ptr, link) }.is_err() {
                unsafe { page.hyperlink_set.release(page.memory, link) };
            }
        }
    }
}

fn normalize_wide(row: *const Row, cells: &mut [Cell], x: usize) {
    if x > 0 && cells[x - 1].wide() == Wide::Wide && cells[x].wide() != Wide::SpacerTail {
        cells[x - 1].set_wide(Wide::Narrow);
    }

    match cells[x].wide() {
        Wide::Narrow => {}
        Wide::Wide => {
            if x + 1 == cells.len() {
                cells[x].set_wide(Wide::Narrow);
            }
        }
        Wide::SpacerTail => {
            if x == 0 || cells[x - 1].wide() != Wide::Wide {
                cells[x].set_wide(Wide::Narrow);
            }
        }
        Wide::SpacerHead => {
            // SAFETY: `row` belongs to the page holding the cells.
            let wrap = unsafe { (*row).wrap() };
            if x + 1 != cells.len() || !wrap {
                cells[x].set_wide(Wide::Narrow);
            }
        }
    }
}

fn decode_graphemes(page: &mut Page, reader: &mut io::Reader<'_>) -> Result<()> {
    let entries = reader.read_int::<u32>()?;
    for _ in 0..entries {
        let y = reader.read_int::<u16>()?;
        let x = reader.read_int::<u16>()?;
        let cp_count = reader.read_int::<u16>()? as usize;

        let target = if usize::from(y) >= usize::from(page.size.rows)
            || usize::from(x) >= usize::from(page.size.cols)
        {
            None
        } else {
            let rac = page.get_row_and_cell(usize::from(x), usize::from(y));
            // SAFETY: the coordinates were checked and `page` owns the cell.
            if unsafe {
                (*rac.cell).content_tag() != ContentTag::Codepoint || (*rac.cell).codepoint() == 0
            } {
                None
            } else {
                Some(rac)
            }
        };

        let Some(rac) = target else {
            reader.discard(cp_count * 4)?;
            continue;
        };

        let mut codepoints = Vec::with_capacity(cp_count.min(GRAPHEME_MAX_LEN));
        let mut meta_words = 0usize;
        for index in 0..cp_count {
            let cp = reader.read_int::<u32>()?;
            if index == 0 && cp == crate::terminal::text_sizing::TEXT_BLOCK_META_MARKER {
                codepoints.push(cp);
                meta_words = crate::terminal::text_sizing::TEXT_BLOCK_META_WORDS.saturating_sub(1);
                continue;
            }
            if meta_words > 0 {
                codepoints.push(cp);
                meta_words -= 1;
                continue;
            }
            if cp != 0 && valid_scalar(cp) && codepoints.len() < GRAPHEME_MAX_LEN {
                codepoints.push(cp);
            }
        }
        if codepoints.is_empty() {
            continue;
        }

        // SAFETY: the row and cell belong to `page`.
        if unsafe { page.set_graphemes(rac.row, rac.cell, &codepoints) }.is_err()
            && unsafe { (*rac.cell).has_grapheme() }
        {
            unsafe { page.clear_grapheme(rac.cell) };
            unsafe { page.update_row_grapheme_flag(rac.row) };
        }
    }
    Ok(())
}

fn valid_scalar(cp: u32) -> bool {
    cp <= 0x10FFFF && !(0xD800..=0xDFFF).contains(&cp)
}

/// Optional trailing section preserving OSC 66 cell bits that the compact
/// grid encoding does not have room for.
const TEXT_BLOCK_MAGIC: u32 = 0x5442_4c4b;

/// Append text-block cell bits when a page contains any OSC 66 cells.
pub fn encode_text_blocks(page: &Page, out: &mut Vec<u8>) {
    let mut count = 0u32;
    for y in 0..usize::from(page.size.rows) {
        let cells = page.get_cells_at(y);
        count += cells.iter().filter(|cell| cell.is_text_block()).count() as u32;
    }
    if count == 0 {
        return;
    }
    io::write_int(out, TEXT_BLOCK_MAGIC);
    io::write_int(out, count);
    for y in 0..usize::from(page.size.rows) {
        let cells = page.get_cells_at(y);
        for (x, cell) in cells.iter().enumerate() {
            if !cell.is_text_block() {
                continue;
            }
            let bits = (cell.bits() >> 48) as u16;
            let width = ((cell.bits() >> 23) & 7) as u32;
            let natural = u32::from(cell.text_block_natural());
            let flags = u32::from(bits) | (width << 16) | (natural << 19);
            io::write_int(out, x as u16);
            io::write_int(out, y as u16);
            io::write_int(out, flags);
        }
    }
}

/// Restore a trailing text-block section written by
/// [`encode_text_blocks`].
pub fn decode_text_blocks(page: &mut Page, reader: &mut io::Reader<'_>) -> Result<()> {
    if reader.remaining() < 4 || reader.read_int::<u32>()? != TEXT_BLOCK_MAGIC {
        return Ok(());
    }
    let count = reader.read_int::<u32>()? as usize;
    for _ in 0..count {
        let x = usize::from(reader.read_int::<u16>()?);
        let y = usize::from(reader.read_int::<u16>()?);
        let flags = reader.read_int::<u32>()?;
        if x >= usize::from(page.size.cols) || y >= usize::from(page.size.rows) {
            continue;
        }
        let rac = page.get_row_and_cell(x, y);
        // SAFETY: the coordinates were checked and the cell belongs to this
        // page.
        let mut bits = unsafe { (*rac.cell).bits() };
        bits &= !((0xFFFFu64 << 48) | (7u64 << 23) | (1u64 << 42));
        bits |= (u64::from(flags & 0xFFFF) << 48)
            | (u64::from((flags >> 16) & 7) << 23)
            | (u64::from((flags >> 19) & 1) << 42);
        unsafe { *rac.cell = Cell::from_bits(bits) };
        unsafe { (*rac.row).set_dirty(true) };
    }
    Ok(())
}

/// Encode every row, cell, and grapheme suffix directly from a page.
pub fn encode(page: &Page, out: &mut Vec<u8>) -> Result<()> {
    encode_rows(page, out).map(|_| ())
}

/// Return whether a PAGE needs the optional OSC 66 section.
pub(super) fn encode_rows(page: &Page, out: &mut Vec<u8>) -> Result<bool> {
    const _: () =
        assert!(Cell::MASK_CODEPOINT == 0x1F_FFFF << 2 && Cell::MASK_STYLE_ID == 0xFFFF << 26);
    let links = page.hyperlink_count() != 0;
    let mut words = Vec::new();
    let mut page_bits = 0;
    for y in 0..usize::from(page.size.rows) {
        let row_ptr = page.get_row(y);
        // SAFETY: `page` owns the row and its cells.
        let row = unsafe { &*row_ptr };
        let cells = unsafe { page.get_cells(row_ptr) };

        let mut count = cells.len();
        while count > 0
            && cells[count - 1].is_zero()
            && !(links && cell_has_hyperlink(page, &cells[count - 1]))
        {
            count -= 1;
        }

        let cells = &cells[..count];
        let raw = cells.iter().fold(0, |bits, cell| bits | cell.bits());
        page_bits |= raw;
        let plain = !links && raw & !(Cell::MASK_CODEPOINT | Cell::MASK_STYLE_ID) == 0;
        let mut word_or = raw;
        if !plain {
            words.clear();
            words.reserve(count);
            word_or = 0;
            for cell in cells {
                let link = if links {
                    // SAFETY: the cell belongs to this page.
                    unsafe { page.lookup_hyperlink(cell) }.unwrap_or(0)
                } else {
                    0
                };
                let word = cell_bits(*cell, link);
                words.push(word);
                word_or |= word;
            }
            if word_or & CELL_WIDTH_MASK != 0 {
                validate_wide_row(row, cells)?;
            }
        }
        let width = select_width(word_or);

        let mut flags = 0u8;
        if row.wrap() {
            flags |= FLAG_WRAP;
        }
        if row.wrap_continuation() {
            flags |= FLAG_WRAP_CONTINUATION;
        }
        flags |= (row.semantic_prompt() as u8) << FLAG_SEMANTIC_SHIFT;
        flags |= width << FLAG_WIDTH_SHIFT;

        out.reserve(3 + (count << width));
        out.push(flags);
        io::write_int(out, count as u16);

        if plain {
            encode_words(out, width, cells.iter().map(|cell| cell.bits()));
        } else {
            encode_words(out, width, words.iter().copied());
        }
    }

    encode_graphemes(page, out)?;
    Ok(page_bits & Cell::MASK_TEXT_BLOCK != 0)
}

fn encode_words(out: &mut Vec<u8>, width: u8, words: impl Iterator<Item = u64>) {
    match width {
        0 => out.extend(words.map(|word| (word >> 2) as u8)),
        1 => out.extend(words.flat_map(|word| ((word >> 2) as u16).to_le_bytes())),
        2 => out.extend(words.flat_map(|word| (word as u32).to_le_bytes())),
        _ => out.extend(words.flat_map(u64::to_le_bytes)),
    }
}

fn cell_has_hyperlink(page: &Page, cell: &Cell) -> bool {
    // SAFETY: `cell` belongs to `page`.
    unsafe { page.lookup_hyperlink(cell as *const Cell) }.is_some()
}

fn validate_wide_row(row: &Row, cells: &[Cell]) -> Result<()> {
    for (x, cell) in cells.iter().enumerate() {
        match cell.wide() {
            Wide::Narrow => {}
            Wide::Wide => {
                if x + 1 == cells.len() || cells[x + 1].wide() != Wide::SpacerTail {
                    return Err(Error::InvalidWideCell);
                }
            }
            Wide::SpacerTail => {
                if x == 0 || cells[x - 1].wide() != Wide::Wide {
                    return Err(Error::InvalidWideCell);
                }
            }
            Wide::SpacerHead => {
                if x + 1 != cells.len() || !row.wrap() {
                    return Err(Error::InvalidWideCell);
                }
            }
        }
    }
    Ok(())
}

const fn select_width(word_or: u64) -> u8 {
    if word_or & !(0xFFu64 << 2) == 0 {
        0
    } else if word_or & !(0xFFFFu64 << 2) == 0 {
        1
    } else if word_or & !(0xFFFF_FFFFu64) == 0 {
        2
    } else {
        3
    }
}

fn cell_bits(cell: Cell, link_id: hyperlink::Id) -> u64 {
    let kind = cell.content_tag() as u64;
    let content = match cell.content_tag() {
        ContentTag::Codepoint | ContentTag::CodepointGrapheme => u64::from(cell.codepoint()),
        ContentTag::BgColorPalette => u64::from(cell.content_palette()),
        ContentTag::BgColorRgb => {
            let rgb = cell.content_rgb();
            u64::from(rgb.r) | (u64::from(rgb.g) << 8) | (u64::from(rgb.b) << 16)
        }
    };

    kind | (content << 2)
        | (u64::from(cell.style_id()) << 26)
        | ((cell.wide() as u64) << 42)
        | (u64::from(cell.is_protected()) << 44)
        | (u64::from(link_id != 0) << 45)
        | ((cell.semantic_content() as u64) << 46)
        | (u64::from(link_id) << 48)
}

fn encode_graphemes(page: &Page, out: &mut Vec<u8>) -> Result<()> {
    let entries = page.grapheme_count();
    io::write_int(out, entries as u32);
    if entries == 0 {
        return Ok(());
    }

    let mut emitted = 0usize;
    for y in 0..usize::from(page.size.rows) {
        let row_ptr = page.get_row(y);
        // SAFETY: `page` owns the row and cells.
        let row = unsafe { &*row_ptr };
        if !row.grapheme() {
            continue;
        }
        let cells = unsafe { page.get_cells(row_ptr) };
        for (x, cell) in cells.iter().enumerate() {
            if !cell.has_grapheme() {
                continue;
            }
            let cps = unsafe { page.lookup_grapheme_raw(cell as *const Cell) }
                .expect("grapheme cell has an entry");
            if cps.len() > u16::MAX as usize {
                return Err(Error::TooManyGraphemes);
            }
            emitted += 1;
            io::write_int(out, y as u16);
            io::write_int(out, x as u16);
            io::write_int(out, cps.len() as u16);
            for cp in cps {
                io::write_int(out, *cp);
            }
        }
    }
    assert_eq!(emitted, entries);
    Ok(())
}

/// Maps encoded style table IDs to page-assigned style IDs.
#[derive(Debug, Clone)]
pub struct Remap {
    entries: Vec<u16>,
    seen: Vec<bool>,
}

impl Remap {
    /// One slot for every possible encoded ID.
    pub const CAPACITY: usize = StyleCountInt::MAX as usize + 1;

    /// An empty remap: every lookup returns zero and allocates nothing.
    pub const fn empty() -> Self {
        Self {
            entries: Vec::new(),
            seen: Vec::new(),
        }
    }

    /// Allocate lazily: a page often has only one or two low-numbered IDs.
    pub fn new() -> Self {
        Self::empty()
    }

    /// Record one encoded-to-native mapping.
    pub fn put(&mut self, encoded: u16, native: u16) {
        let index = usize::from(encoded);
        if index >= self.entries.len() {
            self.entries.resize(index + 1, 0);
            self.seen.resize(index + 1, false);
        }
        assert!(!self.seen[index]);
        self.entries[index] = native;
        self.seen[index] = true;
    }

    /// Whether the encoded ID already has an entry.
    pub fn contains(&self, encoded: u16) -> bool {
        self.seen
            .get(usize::from(encoded))
            .copied()
            .unwrap_or(false)
    }

    /// The native ID for an encoded ID, or zero when unmapped.
    pub fn get(&self, encoded: u16) -> u16 {
        self.entries.get(usize::from(encoded)).copied().unwrap_or(0)
    }

    /// Iterate over every encoded ID that has an entry.
    pub fn seen_ids(&self) -> impl Iterator<Item = u16> + '_ {
        self.seen
            .iter()
            .enumerate()
            .filter(|(_, seen)| **seen)
            .map(|(id, _)| id as u16)
    }
}

impl Default for Remap {
    fn default() -> Self {
        Self::empty()
    }
}

/// Maps encoded style table IDs to page-assigned style IDs.
pub type StyleRemap = Remap;

/// Maps encoded hyperlink table IDs to page-assigned hyperlink IDs.
pub type HyperlinkRemap = Remap;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::page::{Capacity, Page};
    use crate::terminal::snapshot::fixture;
    use crate::terminal::style::Style;

    #[test]
    fn cell_wire_layout_registry() {
        // The wire layout uses kind bits 0-1 and content from bit 2.
        let word = cell_bits(Cell::init(u32::from('A')), 0);
        assert_eq!(u64::from('A') << 2, word & 0xFFFF_FFFC);
    }

    #[test]
    fn encoded_cell_width_transport_registry() {
        // Truncation and masks follow directly from the wire layout.
        assert_eq!(0x3FC, 0xFFu64 << 2);
        assert_eq!(0x3FFFC, 0xFFFFu64 << 2);
        assert_eq!(0xFFFF_FFFF, 0xFFFF_FFFFu64);
        assert_eq!(0, select_width(0));
        assert_eq!(0, select_width(0xFFu64 << 2));
        assert_eq!(1, select_width(0x100u64 << 2));
        assert_eq!(1, select_width(0xFFFFu64 << 2));
        assert_eq!(2, select_width(0x1_0000u64 << 2));
        assert_eq!(2, select_width(7 | (2u64 << 2)));
        assert_eq!(2, select_width(u64::from('a') << 2 | (63u64 << 26)));
        assert_eq!(3, select_width(u64::from('a') << 2 | (64u64 << 26)));
        assert_eq!(3, select_width(1u64 << 42));
        assert_eq!(3, select_width(1u64 << 44));
        assert_eq!(3, select_width(1u64 << 46));
        assert_eq!(3, select_width(1u64 << 48));
    }

    #[test]
    fn grid_golden_encoding_and_decoding() {
        let capacity = Capacity {
            cols: 3,
            rows: 4,
            styles: 0,
            hyperlink_bytes: 0,
            hyperlink_cells: 0,
            grapheme_bytes: 64,
            string_bytes: 0,
        };
        let mut source = Page::init(capacity).unwrap();

        let wide = source.get_row_and_cell(0, 0);
        unsafe { (*wide.row).set_semantic_prompt(crate::terminal::page::SemanticPrompt::Prompt) };
        unsafe {
            (*wide.cell).set_codepoint(u32::from('A'));
            (*wide.cell).set_wide(Wide::Wide);
            (*wide.cell).set_protected(true);
            (*wide.cell).set_semantic_content(SemanticContent::Prompt);
        }

        let tail = source.get_row_and_cell(1, 0);
        unsafe {
            (*tail.cell).set_wide(Wide::SpacerTail);
            (*tail.cell).set_semantic_content(SemanticContent::Input);
        }

        let grapheme = source.get_row_and_cell(2, 0);
        unsafe {
            (*grapheme.cell).set_codepoint(u32::from('x'));
            source
                .set_graphemes(grapheme.row, grapheme.cell, &[0x0301, 0x0302])
                .unwrap();
        }

        let palette = source.get_row_and_cell(0, 1);
        unsafe { (*palette.cell).set_content_palette(7) };

        let rgb = source.get_row_and_cell(1, 1);
        unsafe {
            (*rgb.cell).set_content_rgb(crate::terminal::page::CellRgb {
                r: 0xaa,
                g: 0xbb,
                b: 0xcc,
            });
            (*rgb.cell).set_protected(true);
        }

        let head = source.get_row_and_cell(2, 1);
        unsafe {
            (*head.cell).set_wide(Wide::SpacerHead);
            (*head.row).set_wrap(true);
            (*head.row).set_wrap_continuation(true);
            (*head.row)
                .set_semantic_prompt(crate::terminal::page::SemanticPrompt::PromptContinuation);
        }

        unsafe {
            (*source.get_row_and_cell(0, 2).cell).set_codepoint(u32::from('h'));
            (*source.get_row_and_cell(2, 2).cell).set_codepoint(u32::from('i'));
            (*source.get_row_and_cell(0, 3).cell).set_codepoint(0x0416);
            (*source.get_row_and_cell(1, 3).cell).set_codepoint(u32::from('!'));
        }

        let mut encoded = Vec::new();
        encode(&source, &mut encoded).unwrap();
        let reference = fixture::parse(include_str!("testdata/grid-v1.hex"));
        fixture::expect_equal("grid-v1.hex", &reference, &encoded);

        let mut destination = Page::init(capacity).unwrap();
        let style_remap = StyleRemap::new();
        let hyperlink_remap = HyperlinkRemap::new();
        let mut reader = io::Reader::new(&reference);
        decode(
            &mut destination,
            &mut reader,
            &style_remap,
            &hyperlink_remap,
        )
        .unwrap();
        destination.verify_integrity().unwrap();

        let decoded_wide = destination.get_row_and_cell(0, 0);
        unsafe {
            assert_eq!(u32::from('A'), (*decoded_wide.cell).codepoint());
            assert_eq!(Wide::Wide, (*decoded_wide.cell).wide());
            assert!((*decoded_wide.cell).is_protected());
            assert_eq!(
                SemanticContent::Prompt,
                (*decoded_wide.cell).semantic_content()
            );
            assert_eq!(
                crate::terminal::page::SemanticPrompt::Prompt,
                (*decoded_wide.row).semantic_prompt()
            );
        }

        unsafe {
            assert_eq!(
                Wide::SpacerTail,
                (*destination.get_row_and_cell(1, 0).cell).wide()
            );
            assert_eq!(
                SemanticContent::Input,
                (*destination.get_row_and_cell(1, 0).cell).semantic_content()
            );
        }

        unsafe {
            let decoded_grapheme = destination.get_row_and_cell(2, 0);
            assert_eq!(
                &[0x0301, 0x0302][..],
                destination.lookup_grapheme(decoded_grapheme.cell).unwrap()
            );
        }

        unsafe {
            let decoded_palette = destination.get_row_and_cell(0, 1);
            assert_eq!(
                ContentTag::BgColorPalette,
                (*decoded_palette.cell).content_tag()
            );
            assert_eq!(7, (*decoded_palette.cell).content_palette());
        }

        unsafe {
            let decoded_rgb = destination.get_row_and_cell(1, 1);
            assert_eq!(ContentTag::BgColorRgb, (*decoded_rgb.cell).content_tag());
            assert_eq!(
                crate::terminal::page::CellRgb {
                    r: 0xaa,
                    g: 0xbb,
                    b: 0xcc
                },
                (*decoded_rgb.cell).content_rgb()
            );
            assert!((*decoded_rgb.cell).is_protected());
        }

        unsafe {
            let decoded_head = destination.get_row_and_cell(2, 1);
            assert_eq!(Wide::SpacerHead, (*decoded_head.cell).wide());
            assert!((*decoded_head.row).wrap());
            assert!((*decoded_head.row).wrap_continuation());
            assert_eq!(
                crate::terminal::page::SemanticPrompt::PromptContinuation,
                (*decoded_head.row).semantic_prompt()
            );
        }

        unsafe {
            assert_eq!(
                u32::from('h'),
                (*destination.get_row_and_cell(0, 2).cell).codepoint()
            );
            assert!((*destination.get_row_and_cell(1, 2).cell).is_zero());
            assert_eq!(
                u32::from('i'),
                (*destination.get_row_and_cell(2, 2).cell).codepoint()
            );
            assert_eq!(
                0x0416,
                (*destination.get_row_and_cell(0, 3).cell).codepoint()
            );
            assert_eq!(
                u32::from('!'),
                (*destination.get_row_and_cell(1, 3).cell).codepoint()
            );
        }

        let mut reencoded = Vec::new();
        encode(&destination, &mut reencoded).unwrap();
        assert_eq!(reference, reencoded);
    }

    #[test]
    fn grid_elides_trailing_default_cells() {
        let page = Page::init(Capacity {
            cols: 80,
            rows: 3,
            ..Capacity::default()
        })
        .unwrap();

        unsafe {
            (*page.get_row_and_cell(2, 1).cell).set_codepoint(u32::from('b'));
            (*page.get_row_and_cell(0, 1).cell).set_codepoint(u32::from('a'));
            (*page.get_row_and_cell(4, 2).cell).set_protected(true);
        }

        let mut encoded = Vec::new();
        encode(&page, &mut encoded).unwrap();
        assert_eq!(3 + (3 + 3) + (3 + 5 * 8) + 4, encoded.len());

        let mut destination = Page::init(Capacity {
            cols: 80,
            rows: 3,
            ..Capacity::default()
        })
        .unwrap();
        let style_remap = StyleRemap::new();
        let hyperlink_remap = HyperlinkRemap::new();
        let mut reader = io::Reader::new(&encoded);
        decode(
            &mut destination,
            &mut reader,
            &style_remap,
            &hyperlink_remap,
        )
        .unwrap();
        destination.verify_integrity().unwrap();

        unsafe {
            assert_eq!(
                u32::from('a'),
                (*destination.get_row_and_cell(0, 1).cell).codepoint()
            );
            assert_eq!(
                u32::from('b'),
                (*destination.get_row_and_cell(2, 1).cell).codepoint()
            );
            assert!((*destination.get_row_and_cell(4, 2).cell).is_protected());
            assert!((*destination.get_row_and_cell(79, 1).cell).is_zero());
        }
    }

    #[test]
    fn grid_rejects_a_row_cell_count_above_the_column_count() {
        let mut page = Page::init(Capacity {
            cols: 2,
            rows: 1,
            ..Capacity::default()
        })
        .unwrap();
        let style_remap = StyleRemap::new();
        let hyperlink_remap = HyperlinkRemap::new();

        let mut payload = Vec::new();
        payload.push(0); // width one, no flags
        io::write_int(&mut payload, 3u16);
        for _ in 0..3 {
            io::write_int(&mut payload, 0u64);
        }
        io::write_int(&mut payload, 0u32);

        let mut reader = io::Reader::new(&payload);
        assert_eq!(
            Err(Error::InvalidRowCellCount),
            decode(&mut page, &mut reader, &style_remap, &hyperlink_remap)
        );
    }

    #[test]
    fn grid_normalizes_incomplete_wide_cells() {
        for columns in [1u16, 2] {
            let capacity = Capacity {
                cols: columns,
                rows: 1,
                ..Capacity::default()
            };
            let mut payload = Vec::new();
            payload.push(3 << FLAG_WIDTH_SHIFT);
            io::write_int(&mut payload, columns);
            io::write_int(&mut payload, (u64::from('A') << 2) | (1u64 << 42));
            if columns > 1 {
                io::write_int(&mut payload, u64::from('B') << 2);
            }
            io::write_int(&mut payload, 0u32);

            let mut destination = Page::init(capacity).unwrap();
            let style_remap = StyleRemap::new();
            let hyperlink_remap = HyperlinkRemap::new();
            let mut reader = io::Reader::new(&payload);
            decode(
                &mut destination,
                &mut reader,
                &style_remap,
                &hyperlink_remap,
            )
            .unwrap();
            destination.verify_integrity().unwrap();

            unsafe {
                assert_eq!(
                    u32::from('A'),
                    (*destination.get_row_and_cell(0, 0).cell).codepoint()
                );
                assert_eq!(
                    Wide::Narrow,
                    (*destination.get_row_and_cell(0, 0).cell).wide()
                );
                if columns > 1 {
                    assert_eq!(
                        u32::from('B'),
                        (*destination.get_row_and_cell(1, 0).cell).codepoint()
                    );
                    assert_eq!(
                        Wide::Narrow,
                        (*destination.get_row_and_cell(1, 0).cell).wide()
                    );
                }
            }
        }

        // A wide marker whose spacer tail was elided by a short count is
        // normalized, and trailing cells stay default.
        let mut page = Page::init(Capacity {
            cols: 4,
            rows: 1,
            ..Capacity::default()
        })
        .unwrap();
        let mut payload = Vec::new();
        payload.push(3 << FLAG_WIDTH_SHIFT);
        io::write_int(&mut payload, 1u16);
        io::write_int(&mut payload, (u64::from('W') << 2) | (1u64 << 42));
        io::write_int(&mut payload, 0u32);
        let style_remap = StyleRemap::new();
        let hyperlink_remap = HyperlinkRemap::new();
        let mut reader = io::Reader::new(&payload);
        decode(&mut page, &mut reader, &style_remap, &hyperlink_remap).unwrap();
        page.verify_integrity().unwrap();
        unsafe {
            assert_eq!(Wide::Narrow, (*page.get_row_and_cell(0, 0).cell).wide());
            assert!((*page.get_row_and_cell(1, 0).cell).is_zero());
        }
    }

    #[test]
    fn grid_normalizes_reserved_cell_values() {
        let mut page = Page::init(Capacity {
            cols: 3,
            rows: 1,
            ..Capacity::default()
        })
        .unwrap();
        let style_remap = StyleRemap::new();
        let hyperlink_remap = HyperlinkRemap::new();

        let mut payload = Vec::new();
        payload.push(0xFD);
        io::write_int(&mut payload, 3u16);
        io::write_int(&mut payload, (0xD800u64 << 2) | (3u64 << 46));
        io::write_int(&mut payload, 2 | (0xFFFF07u64 << 2));
        io::write_int(
            &mut payload,
            u64::from('x') << 2 | (5u64 << 26) | (1u64 << 45) | (9u64 << 48),
        );
        io::write_int(&mut payload, 0u32);

        let mut reader = io::Reader::new(&payload);
        decode(&mut page, &mut reader, &style_remap, &hyperlink_remap).unwrap();
        page.verify_integrity().unwrap();

        unsafe {
            let first = page.get_row_and_cell(0, 0);
            assert!((*first.row).wrap());
            assert_eq!(
                crate::terminal::page::SemanticPrompt::None,
                (*first.row).semantic_prompt()
            );
            assert_eq!(0xFFFD, (*first.cell).codepoint());
            assert_eq!(SemanticContent::Output, (*first.cell).semantic_content());

            let second = page.get_row_and_cell(1, 0);
            assert_eq!(ContentTag::BgColorPalette, (*second.cell).content_tag());
            assert_eq!(7, (*second.cell).content_palette());

            let third = page.get_row_and_cell(2, 0);
            assert_eq!(u32::from('x'), (*third.cell).codepoint());
            assert_eq!(0, (*third.cell).style_id());
            assert!(!(*third.cell).is_hyperlink());
            assert_eq!(None, page.lookup_hyperlink(third.cell));
        }
    }

    #[test]
    fn grid_drops_undeliverable_grapheme_entries() {
        let mut page = Page::init(Capacity {
            cols: 4,
            rows: 1,
            grapheme_bytes: 64,
            ..Capacity::default()
        })
        .unwrap();
        let style_remap = StyleRemap::new();
        let hyperlink_remap = HyperlinkRemap::new();

        let mut payload = Vec::new();
        payload.push(3 << FLAG_WIDTH_SHIFT);
        io::write_int(&mut payload, 4u16);
        io::write_int(&mut payload, 1 | (u64::from('x') << 2));
        io::write_int(&mut payload, 1 | (u64::from('y') << 2));
        io::write_int(&mut payload, 2 | (7u64 << 2));
        io::write_int(&mut payload, 0u64);
        io::write_int(&mut payload, 5u32);
        // Valid entry with one invalid scalar dropped.
        io::write_int(&mut payload, 0u16);
        io::write_int(&mut payload, 0u16);
        io::write_int(&mut payload, 4u16);
        io::write_int(&mut payload, 0x0301u32);
        io::write_int(&mut payload, 0u32);
        io::write_int(&mut payload, 0xD800u32);
        io::write_int(&mut payload, 0x0302u32);
        // Duplicate entry.
        io::write_int(&mut payload, 0u16);
        io::write_int(&mut payload, 0u16);
        io::write_int(&mut payload, 1u16);
        io::write_int(&mut payload, 0x0303u32);
        // Background cell target.
        io::write_int(&mut payload, 0u16);
        io::write_int(&mut payload, 2u16);
        io::write_int(&mut payload, 1u16);
        io::write_int(&mut payload, 0x0301u32);
        // Empty cell target.
        io::write_int(&mut payload, 0u16);
        io::write_int(&mut payload, 3u16);
        io::write_int(&mut payload, 1u16);
        io::write_int(&mut payload, 0x0301u32);
        // Out-of-grid target.
        io::write_int(&mut payload, 7u16);
        io::write_int(&mut payload, 0u16);
        io::write_int(&mut payload, 1u16);
        io::write_int(&mut payload, 0x0301u32);

        let mut reader = io::Reader::new(&payload);
        decode(&mut page, &mut reader, &style_remap, &hyperlink_remap).unwrap();
        page.verify_integrity().unwrap();

        unsafe {
            let first = page.get_row_and_cell(0, 0);
            assert_eq!(
                &[0x0301, 0x0302][..],
                page.lookup_grapheme(first.cell).unwrap()
            );
            let second = page.get_row_and_cell(1, 0).cell;
            assert_eq!(u32::from('y'), (*second).codepoint());
            assert!(!(*second).has_grapheme());
            assert!(!(*page.get_row_and_cell(2, 0).cell).has_grapheme());
            assert!(!(*page.get_row_and_cell(3, 0).cell).has_grapheme());
        }
    }

    #[test]
    fn grid_drops_a_complete_grapheme_when_capacity_fails_mid_cluster() {
        // Ghostty's test forces a failure at a specific allocator chunk while a
        // longer suffix is still live. Rust's bitmap allocator has the same
        // all-or-nothing suffix rule but different chunk rounding, so this port
        // uses a zero-capacity page to exercise the same drop path.
        let mut page = Page::init(Capacity {
            cols: 1,
            rows: 1,
            grapheme_bytes: 0,
            ..Capacity::default()
        })
        .unwrap();
        let style_remap = StyleRemap::new();
        let hyperlink_remap = HyperlinkRemap::new();

        let mut payload = Vec::new();
        payload.push(3 << FLAG_WIDTH_SHIFT);
        io::write_int(&mut payload, 1u16);
        io::write_int(&mut payload, 1 | (u64::from('x') << 2));
        io::write_int(&mut payload, 1u32);
        io::write_int(&mut payload, 0u16);
        io::write_int(&mut payload, 0u16);
        io::write_int(&mut payload, 3u16);
        io::write_int(&mut payload, 0x0301u32);
        io::write_int(&mut payload, 0x0302u32);
        io::write_int(&mut payload, 0x0303u32);

        let mut reader = io::Reader::new(&payload);
        decode(&mut page, &mut reader, &style_remap, &hyperlink_remap).unwrap();
        page.verify_integrity().unwrap();

        unsafe {
            let cell = page.get_row_and_cell(0, 0);
            assert_eq!(u32::from('x'), (*cell.cell).codepoint());
            assert!(!(*cell.cell).has_grapheme());
            assert_eq!(0, page.grapheme_count());
        }
    }

    #[test]
    fn uniform_styled_row_remaps_and_counts_every_reference() {
        let mut page = Page::init(Capacity {
            cols: 3,
            rows: 1,
            styles: 8,
            ..Capacity::default()
        })
        .unwrap();
        let bold = Style::from_bits(0).with_attribute(crate::terminal::sgr::Attribute::Bold);
        let native = unsafe { page.styles.add(page.memory, bold).unwrap() };
        let mut remap = StyleRemap::new();
        remap.put(63, native);
        let mut bytes = vec![2 << FLAG_WIDTH_SHIFT, 3, 0];
        for cp in [0u32, 65, 255] {
            io::write_int(&mut bytes, (63 << 26) | (cp << 2));
        }
        io::write_int(&mut bytes, 0u32);
        decode(
            &mut page,
            &mut io::Reader::new(&bytes),
            &remap,
            &HyperlinkRemap::empty(),
        )
        .unwrap();
        assert!(unsafe { (*page.get_row(0)).styled() });
        assert_eq!(unsafe { page.styles.ref_count(page.memory, native) }, 4);
        for (cell, cp) in page.get_cells_at(0).iter().zip([0, 65, 255]) {
            assert_eq!(cell.style_id(), native);
            assert_eq!(cell.codepoint(), cp);
        }
    }

    #[test]
    fn grid_encodes_rows_at_their_narrowest_width() {
        let mut page = Page::init(Capacity {
            cols: 2,
            rows: 4,
            styles: 8,
            ..Capacity::default()
        })
        .unwrap();

        unsafe {
            (*page.get_row_and_cell(0, 0).cell).set_codepoint(u32::from('A'));
            (*page.get_row_and_cell(1, 0).cell).set_codepoint(0xFF);
            (*page.get_row_and_cell(0, 1).cell).set_codepoint(0x0100);
        }

        let style_id = unsafe {
            page.styles
                .add(
                    page.memory,
                    Style::from_bits(0).with_attribute(crate::terminal::sgr::Attribute::Bold),
                )
                .unwrap()
        };
        assert!(style_id <= 63);
        unsafe {
            let styled = page.get_row_and_cell(0, 2);
            (*styled.cell).set_codepoint(u32::from('s'));
            (*styled.cell).set_style_id(style_id);
            (*styled.row).set_styled(true);
            (*page.get_row_and_cell(1, 2).cell).set_content_palette(7);
            (*page.get_row_and_cell(0, 3).cell).set_protected(true);
        }

        let mut encoded = Vec::new();
        encode(&page, &mut encoded).unwrap();
        assert_eq!((3 + 2) + (3 + 2) + (3 + 2 * 4) + (3 + 8) + 4, encoded.len());
        assert_eq!(0 << 4, encoded[0] & 0x30);
        assert_eq!(1 << 4, encoded[5] & 0x30);
        assert_eq!(2 << 4, encoded[10] & 0x30);
        assert_eq!(3 << 4, encoded[21] & 0x30);

        let mut destination = Page::init(Capacity {
            cols: 2,
            rows: 4,
            styles: 8,
            ..Capacity::default()
        })
        .unwrap();
        let mut style_remap = StyleRemap::new();
        let hyperlink_remap = HyperlinkRemap::new();
        let native_style = unsafe {
            destination
                .styles
                .add(
                    destination.memory,
                    Style::from_bits(0).with_attribute(crate::terminal::sgr::Attribute::Bold),
                )
                .unwrap()
        };
        style_remap.put(style_id, native_style);

        let mut reader = io::Reader::new(&encoded);
        decode(
            &mut destination,
            &mut reader,
            &style_remap,
            &hyperlink_remap,
        )
        .unwrap();
        destination.verify_integrity().unwrap();

        unsafe {
            assert_eq!(
                u32::from('A'),
                (*destination.get_row_and_cell(0, 0).cell).codepoint()
            );
            assert_eq!(0xFF, (*destination.get_row_and_cell(1, 0).cell).codepoint());
            assert_eq!(
                0x0100,
                (*destination.get_row_and_cell(0, 1).cell).codepoint()
            );
            let styled = destination.get_row_and_cell(0, 2);
            assert_eq!(u32::from('s'), (*styled.cell).codepoint());
            assert_eq!(native_style, (*styled.cell).style_id());
            assert!((*styled.row).styled());
            assert_eq!(
                7,
                (*destination.get_row_and_cell(1, 2).cell).content_palette()
            );
            assert!((*destination.get_row_and_cell(0, 3).cell).is_protected());
        }
    }

    #[test]
    fn grid_decodes_non_canonical_cell_widths() {
        let mut page = Page::init(Capacity {
            cols: 2,
            rows: 1,
            ..Capacity::default()
        })
        .unwrap();
        let style_remap = StyleRemap::new();
        let hyperlink_remap = HyperlinkRemap::new();

        let mut payload = Vec::new();
        payload.push(3 << FLAG_WIDTH_SHIFT);
        io::write_int(&mut payload, 2u16);
        io::write_int(&mut payload, u64::from('o') << 2);
        io::write_int(&mut payload, u64::from('k') << 2);
        io::write_int(&mut payload, 0u32);

        let mut reader = io::Reader::new(&payload);
        decode(&mut page, &mut reader, &style_remap, &hyperlink_remap).unwrap();
        page.verify_integrity().unwrap();
        unsafe {
            assert_eq!(
                u32::from('o'),
                (*page.get_row_and_cell(0, 0).cell).codepoint()
            );
            assert_eq!(
                u32::from('k'),
                (*page.get_row_and_cell(1, 0).cell).codepoint()
            );
        }

        let mut reencoded = Vec::new();
        encode(&page, &mut reencoded).unwrap();
        assert_eq!(3 + 2 + 4, reencoded.len());
    }

    #[test]
    fn grid_normalizes_surrogates_in_two_byte_cells() {
        let mut page = Page::init(Capacity {
            cols: 2,
            rows: 1,
            ..Capacity::default()
        })
        .unwrap();
        let style_remap = StyleRemap::new();
        let hyperlink_remap = HyperlinkRemap::new();

        let mut payload = Vec::new();
        payload.push(1 << FLAG_WIDTH_SHIFT);
        io::write_int(&mut payload, 2u16);
        io::write_int(&mut payload, 0xD800u16);
        io::write_int(&mut payload, 0x0416u16);
        io::write_int(&mut payload, 0u32);

        let mut reader = io::Reader::new(&payload);
        decode(&mut page, &mut reader, &style_remap, &hyperlink_remap).unwrap();
        page.verify_integrity().unwrap();
        unsafe {
            assert_eq!(0xFFFD, (*page.get_row_and_cell(0, 0).cell).codepoint());
            assert_eq!(0x0416, (*page.get_row_and_cell(1, 0).cell).codepoint());
        }
    }

    #[test]
    fn grid_four_byte_cells_run_full_normalization() {
        let mut page = Page::init(Capacity {
            cols: 3,
            rows: 1,
            styles: 8,
            ..Capacity::default()
        })
        .unwrap();
        let style_remap = StyleRemap::new();
        let hyperlink_remap = HyperlinkRemap::new();

        let mut payload = Vec::new();
        payload.push(2 << FLAG_WIDTH_SHIFT);
        io::write_int(&mut payload, 3u16);
        io::write_int(&mut payload, KITTY_VIRTUAL_PLACEHOLDER << 2);
        io::write_int(&mut payload, (u64::from('x') << 2 | (63u64 << 26)) as u32);
        io::write_int(&mut payload, (2 | (0xFFFF07u64 << 2)) as u32);
        io::write_int(&mut payload, 0u32);

        let mut reader = io::Reader::new(&payload);
        decode(&mut page, &mut reader, &style_remap, &hyperlink_remap).unwrap();
        page.verify_integrity().unwrap();

        unsafe {
            let first = page.get_row_and_cell(0, 0);
            assert_eq!(KITTY_VIRTUAL_PLACEHOLDER, (*first.cell).codepoint());
            assert!((*first.row).kitty_virtual_placeholder());

            let second = page.get_row_and_cell(1, 0);
            assert_eq!(u32::from('x'), (*second.cell).codepoint());
            assert_eq!(0, (*second.cell).style_id());

            let third = page.get_row_and_cell(2, 0);
            assert_eq!(ContentTag::BgColorPalette, (*third.cell).content_tag());
            assert_eq!(7, (*third.cell).content_palette());
        }
    }
}
