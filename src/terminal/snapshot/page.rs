//! PAGE record payload encoding.
//!
//! This is a port of `src/terminal/snapshot/page.zig`.
//!
//! One PAGE is a fully self-contained set of rows and columns: dimensions,
//! non-default styles, unique hyperlinks, cells, and grapheme suffixes. Page
//! dimensions may differ from the terminal's, for example with lazy reflow.
//!
//! | Offset | Size | Field                              |
//! | -----: | ---: | :--------------------------------- |
//! |      0 |    2 | Logical columns (`u16`)            |
//! |      2 |    2 | Logical rows (`u16`)               |
//! |      4 |    2 | Non-default style count (`u16`)    |
//! |      6 |    2 | Unique hyperlink count (`u16`)     |
//! |      8 |    2 | Style capacity hint (`u16`)        |
//! |     10 |    2 | Hyperlink capacity bytes (`u16`)   |
//! |     12 |    4 | Grapheme capacity bytes (`u32`)    |
//! |     16 |    4 | String capacity bytes (`u32`)      |
//!
//! Then come `style_count` style entries, `hyperlink_count` hyperlink
//! entries, and the grid from [`super::grid`].
//!
//! # Divergence from Ghostty
//!
//! Upstream decodes directly into an already-allocated page and can stage a
//! large payload into one buffer. This port parses the fixed header first to
//! expose the required capacity, then decodes the remaining body from the
//! record's payload slice.

use super::grid;
use super::hyperlink;
use super::io;
use super::record::{self, Tag};
use super::style;
use super::{Error, Result};
use crate::terminal::hyperlink::{PageEntryId, SET_ITEM_SIZE};
use crate::terminal::page::{Capacity, Page, PageError};
use crate::terminal::size::MAX_PAGE_SIZE;

const HYPERLINK_ITEM_SIZE: usize = SET_ITEM_SIZE;
const HYPERLINK_CELL_MULTIPLIER: usize = crate::terminal::page::HYPERLINK_CELL_MULTIPLIER;
const MAX_HINTED_HYPERLINK_ITEMS: usize = u16::MAX as usize / HYPERLINK_ITEM_SIZE;

/// The most map cells the hint can express without saturating.
pub const MAX_HINTED_HYPERLINK_CELLS: usize =
    MAX_HINTED_HYPERLINK_ITEMS * HYPERLINK_CELL_MULTIPLIER;

/// The fixed dimensions, table counts, and allocation hints at the start of a
/// PAGE payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    /// Number of logical cells in every encoded row.
    pub columns: u16,
    /// Number of logical rows encoded after the tables.
    pub rows: u16,
    /// Number of non-default style entries following the header.
    pub style_count: u16,
    /// Number of unique hyperlink entries following the style table.
    pub hyperlink_count: u16,
    /// Suggested capacity for the native non-default style set.
    pub style_capacity: u16,
    /// Suggested native hyperlink storage capacity in bytes.
    pub hyperlink_capacity_bytes: u16,
    /// Suggested native grapheme storage capacity in bytes.
    pub grapheme_capacity_bytes: u32,
    /// Suggested native string storage capacity in bytes.
    pub string_capacity_bytes: u32,
}

impl Header {
    /// Number of bytes in the fixed header.
    pub const LEN: usize = 20;

    /// Encode the fixed PAGE payload header.
    pub fn encode(self, out: &mut Vec<u8>) {
        io::write_int(out, self.columns);
        io::write_int(out, self.rows);
        io::write_int(out, self.style_count);
        io::write_int(out, self.hyperlink_count);
        io::write_int(out, self.style_capacity);
        io::write_int(out, self.hyperlink_capacity_bytes);
        io::write_int(out, self.grapheme_capacity_bytes);
        io::write_int(out, self.string_capacity_bytes);
    }

    /// Decode the fixed PAGE payload header.
    pub fn decode(reader: &mut io::Reader<'_>) -> Result<Self> {
        Ok(Self {
            columns: reader.read_int::<u16>()?,
            rows: reader.read_int::<u16>()?,
            style_count: reader.read_int::<u16>()?,
            hyperlink_count: reader.read_int::<u16>()?,
            style_capacity: reader.read_int::<u16>()?,
            hyperlink_capacity_bytes: reader.read_int::<u16>()?,
            grapheme_capacity_bytes: reader.read_int::<u32>()?,
            string_capacity_bytes: reader.read_int::<u32>()?,
        })
    }

    /// Initialize a header from the current contents of a native page.
    pub fn from_page(page: &Page) -> Self {
        Self {
            columns: page.size.cols,
            rows: page.size.rows,
            style_count: page.styles.count() as u16,
            hyperlink_count: page.hyperlink_set.count() as u16,
            style_capacity: page.capacity.styles,
            hyperlink_capacity_bytes: hyperlink_capacity_bytes(page.capacity),
            grapheme_capacity_bytes: page.capacity.grapheme_bytes,
            string_capacity_bytes: page.capacity.string_bytes,
        }
    }

    /// Validate native allocation requirements and produce the page capacity.
    pub fn page_capacity(self) -> Result<Capacity> {
        if self.columns == 0 || self.rows == 0 {
            return Err(Error::InvalidDimensions);
        }

        let hyperlink_items = usize::from(self.hyperlink_capacity_bytes) / HYPERLINK_ITEM_SIZE;
        let hyperlink_cells = if hyperlink_items >= MAX_HINTED_HYPERLINK_ITEMS {
            usize::from(self.columns) * usize::from(self.rows)
        } else {
            hyperlink_items * HYPERLINK_CELL_MULTIPLIER
        };
        let capacity = Capacity {
            cols: self.columns,
            rows: self.rows,
            styles: self.style_capacity,
            hyperlink_bytes: self.hyperlink_capacity_bytes,
            hyperlink_cells: hyperlink_cells.min(u16::MAX as usize) as u16,
            grapheme_bytes: self.grapheme_capacity_bytes,
            string_bytes: self.string_capacity_bytes,
        };

        if Page::layout(capacity).total_size > MAX_PAGE_SIZE as usize {
            return Err(Error::PageTooLarge);
        }
        Ok(capacity)
    }
}

fn hyperlink_capacity_bytes(capacity: Capacity) -> u16 {
    let items_for_cells = usize::from(capacity.hyperlink_cells).div_ceil(HYPERLINK_CELL_MULTIPLIER);
    let bytes = usize::from(capacity.hyperlink_bytes).max(items_for_cells * HYPERLINK_ITEM_SIZE);
    bytes.min(u16::MAX as usize) as u16
}

/// Encode one complete PAGE record from a native page.
pub fn encode(page: &Page, destination: &mut record::Writer<'_>) -> Result<()> {
    let payload = destination.begin(Tag::PAGE);
    if let Err(err) = encode_payload(page, payload) {
        destination.cancel();
        return Err(err);
    }
    destination.finish()
}

/// Encode a PAGE payload directly from a native page.
pub fn encode_payload(page: &Page, out: &mut Vec<u8>) -> Result<()> {
    Header::from_page(page).encode(out);

    // Sparse styles.
    // SAFETY: the iterator borrows this page's style set.
    let styles = unsafe { page.styles.iterator(page.memory) };
    for entry in styles {
        io::write_int(out, entry.id);
        style::encode(*entry.value, out);
    }

    // Sparse hyperlinks.
    // SAFETY: the iterator borrows this page's hyperlink set.
    let hyperlinks = unsafe { page.hyperlink_set.iterator(page.memory) };
    for entry in hyperlinks {
        io::write_int(out, entry.id);
        let entry = entry.value;
        let id = match entry.id {
            PageEntryId::Implicit(value) => {
                crate::terminal::hyperlink::HyperlinkId::Implicit(value)
            }
            PageEntryId::Explicit(slice) => {
                // SAFETY: the slice lives in this page's string allocator.
                let bytes = unsafe { slice.slice(page.memory) };
                crate::terminal::hyperlink::HyperlinkId::Explicit(bytes.to_vec())
            }
        };
        // SAFETY: the URI lives in this page's string allocator.
        let uri = unsafe { entry.uri.slice(page.memory) }.to_vec();
        let value = crate::terminal::hyperlink::Hyperlink { id, uri };
        hyperlink::encode(&value, out)?;
    }

    grid::encode(page, out)?;
    grid::encode_text_blocks(page, out);
    Ok(())
}

/// One decoded PAGE record and the capacity a destination must provide.
pub struct Decoder<'a> {
    header: Header,
    body: &'a [u8],
}

impl<'a> Decoder<'a> {
    /// Begin decoding one PAGE record.
    pub fn init(record_header: record::Header, payload: &'a [u8]) -> Result<Self> {
        if record_header.tag != Tag::PAGE {
            return Err(Error::UnexpectedRecordTag);
        }
        let mut reader = io::Reader::new(payload);
        let header = Header::decode(&mut reader)?;
        let _ = header.page_capacity()?;
        Ok(Self {
            header,
            body: &payload[Header::LEN..],
        })
    }

    /// Return the exact native capacity advertised by the PAGE header.
    pub fn capacity(&self) -> Capacity {
        self.header.page_capacity().expect("validated in init")
    }

    /// Decode the remaining payload into caller-owned native page storage.
    pub fn decode(&self, destination: &mut Page) -> Result<()> {
        let expected = self.capacity();
        if destination.capacity.rows < expected.rows
            || destination.capacity.cols != expected.cols
            || destination.capacity.styles != expected.styles
            || destination.capacity.hyperlink_bytes != expected.hyperlink_bytes
            || destination.capacity.hyperlink_cells != expected.hyperlink_cells
            || destination.capacity.grapheme_bytes != expected.grapheme_bytes
            || destination.capacity.string_bytes != expected.string_bytes
        {
            return Err(Error::InvalidDestinationCapacity);
        }

        destination.size.cols = self.header.columns;
        destination.size.rows = self.header.rows;

        let mut reader = io::Reader::new(self.body);
        decode_payload_body(&mut reader, destination, self.header)?;
        if !reader.is_empty() {
            return Err(Error::PayloadNotExhausted);
        }
        Ok(())
    }
}

/// Decode one complete PAGE record into a fresh native page.
pub fn decode(record_header: record::Header, payload: &[u8]) -> Result<Page> {
    let decoder = Decoder::init(record_header, payload)?;
    let mut page = Page::init(decoder.capacity()).map_err(map_page_error)?;
    if let Err(err) = decoder.decode(&mut page) {
        page.deinit();
        return Err(err);
    }
    Ok(page)
}

/// Consume one PAGE record without decoding its contents.
pub fn discard(record_header: record::Header, _payload: &[u8]) -> Result<()> {
    if record_header.tag != Tag::PAGE {
        return Err(Error::UnexpectedRecordTag);
    }
    Ok(())
}

fn decode_payload_body(reader: &mut io::Reader<'_>, page: &mut Page, header: Header) -> Result<()> {
    let mut style_remap = if header.style_count > 0 {
        grid::StyleRemap::new()
    } else {
        grid::StyleRemap::empty()
    };
    let mut hyperlink_remap = if header.hyperlink_count > 0 {
        grid::HyperlinkRemap::new()
    } else {
        grid::HyperlinkRemap::empty()
    };

    // Styles.
    for _ in 0..header.style_count {
        let encoded_id = reader.read_int::<u16>()?;
        let value = style::decode_or_null(reader)?;

        if encoded_id == 0 || style_remap.contains(encoded_id) {
            continue;
        }

        let native_id = match value {
            Some(value) if !value.is_default() => unsafe {
                page.styles.add(page.memory, value).unwrap_or(0)
            },
            _ => 0,
        };
        style_remap.put(encoded_id, native_id);
    }

    // Hyperlinks.
    for _ in 0..header.hyperlink_count {
        let encoded_id = reader.read_int::<u16>()?;
        let decoded_id = hyperlink::decode_page(page, reader)?;

        if encoded_id == 0 || hyperlink_remap.contains(encoded_id) {
            if decoded_id != 0 {
                // SAFETY: the ID came from this page's hyperlink set.
                unsafe { page.hyperlink_set.release(page.memory, decoded_id) };
            }
            continue;
        }
        hyperlink_remap.put(encoded_id, decoded_id);
    }

    // Rows and cells.
    grid::decode(page, reader, &style_remap, &hyperlink_remap)?;
    if !reader.is_empty() {
        grid::decode_text_blocks(page, reader)?;
    }

    // Surrender the temporary table references. Each accepted entry took one
    // reference through `add`/`insert_hyperlink`; cells took their own.
    for encoded_id in style_remap.seen_ids() {
        let id = style_remap.get(encoded_id);
        if id != 0 {
            // SAFETY: the ID belongs to this page.
            unsafe { page.styles.release(page.memory, id) };
        }
    }
    for encoded_id in hyperlink_remap.seen_ids() {
        let id = hyperlink_remap.get(encoded_id);
        if id != 0 {
            // SAFETY: the ID belongs to this page.
            unsafe { page.hyperlink_set.release(page.memory, id) };
        }
    }

    Ok(())
}

const fn map_page_error(err: PageError) -> Error {
    match err {
        PageError::OutOfMemory => Error::OutOfMemory,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::hyperlink::{Hyperlink, HyperlinkId};
    use crate::terminal::page::Cell;
    use crate::terminal::page::{Capacity, Page};
    use crate::terminal::snapshot::fixture;
    use crate::terminal::snapshot::record;
    use crate::terminal::style::{Color, Style};

    fn decode_payload(payload: &[u8]) -> Result<Page> {
        let mut reader = io::Reader::new(payload);
        let header = Header::decode(&mut reader)?;
        let capacity = header.page_capacity()?;
        let mut page = Page::init(capacity).map_err(map_page_error)?;
        decode_payload_body(&mut reader, &mut page, header)?;
        Ok(page)
    }

    #[test]
    fn page_header_golden_encoding_and_decoding() {
        let header = Header {
            columns: 0x0102,
            rows: 0x0304,
            style_count: 0x0506,
            hyperlink_count: 0x0708,
            style_capacity: 0x090a,
            hyperlink_capacity_bytes: 0x0b0c,
            grapheme_capacity_bytes: 0x0d0e_0f10,
            string_capacity_bytes: 0x1112_1314,
        };
        let mut buf = Vec::new();
        header.encode(&mut buf);
        let reference = fixture::parse(include_str!("testdata/page-header-v1.hex"));
        fixture::expect_equal("page-header-v1.hex", &reference, &buf);
        assert_eq!(Header::LEN, reference.len());

        let mut reader = io::Reader::new(&reference);
        assert_eq!(header, Header::decode(&mut reader).unwrap());
    }

    #[test]
    fn reject_every_header_truncation() {
        let reference = fixture::parse(include_str!("testdata/page-header-v1.hex"));
        for len in 0..Header::LEN {
            let mut reader = io::Reader::new(&reference[..len]);
            assert_eq!(Err(Error::EndOfStream), Header::decode(&mut reader));
        }
    }

    #[test]
    fn framed_page_encode_and_decode_a_sparse_native_page() {
        let capacity = Capacity {
            cols: 3,
            rows: 2,
            styles: 8,
            hyperlink_bytes: 512,
            hyperlink_cells: 128,
            grapheme_bytes: 128,
            string_bytes: 256,
        };
        let mut page = Page::init(capacity).unwrap();

        let mut bold = Style::default();
        bold.set_bold(true);
        let mut italic = Style::default();
        italic.set_italic(true);
        let mut palette = Style::default();
        palette.set_bg_color(Color::palette(42));

        let style_a = unsafe { page.styles.add(page.memory, bold).unwrap() };
        let dead_style = unsafe { page.styles.add(page.memory, italic).unwrap() };
        let style_b = unsafe { page.styles.add(page.memory, palette).unwrap() };
        unsafe { page.styles.release(page.memory, dead_style) };

        let first = page.get_row_and_cell(0, 0);
        unsafe {
            (*first.cell).set_style_id(style_a);
            (*first.row).set_styled(true);
        }

        let second = page.get_row_and_cell(1, 0);
        unsafe {
            (*second.cell).set_style_id(style_b);
            (*second.row).set_styled(true);
        }

        let third = page.get_row_and_cell(2, 0);
        unsafe {
            page.styles.use_ref(page.memory, style_a);
            (*third.cell).set_style_id(style_a);
            (*third.row).set_styled(true);
        }

        let link_a = page
            .insert_hyperlink(&Hyperlink {
                id: HyperlinkId::Explicit(b"a".to_vec()),
                uri: b"alpha".to_vec(),
            })
            .unwrap();
        let dead_link = page
            .insert_hyperlink(&Hyperlink {
                id: HyperlinkId::Explicit(b"dead-id".to_vec()),
                uri: b"dead-uri".to_vec(),
            })
            .unwrap();
        let link_b = page
            .insert_hyperlink(&Hyperlink {
                id: HyperlinkId::Implicit(0x0102_0304),
                uri: b"beta".to_vec(),
            })
            .unwrap();
        unsafe { page.hyperlink_set.release(page.memory, dead_link) };

        unsafe {
            page.hyperlink_set.use_ref(page.memory, link_a);
            page.set_hyperlink(first.row, first.cell, link_a).unwrap();
            page.set_hyperlink(second.row, second.cell, link_b).unwrap();
            page.set_hyperlink(third.row, third.cell, link_a).unwrap();
        }

        let grapheme = page.get_row_and_cell(0, 1);
        unsafe {
            (*grapheme.cell).set_codepoint(u32::from('x'));
            page.set_graphemes(grapheme.row, grapheme.cell, &[0x0301, 0x0302])
                .unwrap();
        }

        unsafe {
            (*first.cell).set_codepoint(u32::from('A'));
            (*first.cell).set_wide(crate::terminal::page::Wide::Wide);
            (*first.cell).set_protected(true);
            (*first.cell).set_semantic_content(crate::terminal::page::SemanticContent::Prompt);
            (*first.row).set_semantic_prompt(crate::terminal::page::SemanticPrompt::Prompt);

            (*second.cell).set_wide(crate::terminal::page::Wide::SpacerTail);
            (*second.cell).set_semantic_content(crate::terminal::page::SemanticContent::Input);

            (*third.cell).set_content_palette(7);
        }

        let rgb = page.get_row_and_cell(1, 1);
        unsafe {
            (*rgb.cell).set_content_rgb(crate::terminal::page::CellRgb {
                r: 0xaa,
                g: 0xbb,
                b: 0xcc,
            });
            (*rgb.cell).set_protected(true);
        }

        let head = page.get_row_and_cell(2, 1);
        unsafe {
            (*head.cell).set_wide(crate::terminal::page::Wide::SpacerHead);
            (*head.row).set_wrap(true);
            (*head.row).set_wrap_continuation(true);
            (*head.row)
                .set_semantic_prompt(crate::terminal::page::SemanticPrompt::PromptContinuation);
        }

        let header = Header {
            columns: 3,
            rows: 2,
            style_count: 2,
            hyperlink_count: 2,
            style_capacity: 8,
            hyperlink_capacity_bytes: 512,
            grapheme_capacity_bytes: 128,
            string_capacity_bytes: 256,
        };
        assert_eq!(header, Header::from_page(&page));

        let mut encoded = Vec::new();
        encode_payload(&page, &mut encoded).unwrap();
        let reference = fixture::parse(include_str!("testdata/page-v1.hex"));
        fixture::expect_equal("page-v1.hex", &reference, &encoded);

        let decoded = decode_payload(&reference).unwrap();
        decoded.verify_integrity().unwrap();
        assert_eq!(header, Header::from_page(&decoded));

        let mut style_it = unsafe { decoded.styles.iterator(decoded.memory) };
        let decoded_style_a = style_it.next().unwrap();
        assert_eq!(1, decoded_style_a.id);
        assert!(decoded_style_a.value.bold());
        let decoded_style_b = style_it.next().unwrap();
        assert_eq!(2, decoded_style_b.id);
        assert_eq!(Color::palette(42), decoded_style_b.value.bg_color());
        assert!(style_it.next().is_none());
        unsafe {
            assert_eq!(
                2,
                decoded.styles.ref_count(decoded.memory, decoded_style_a.id)
            );
            assert_eq!(
                1,
                decoded.styles.ref_count(decoded.memory, decoded_style_b.id)
            );
        }

        let mut link_it = unsafe { decoded.hyperlink_set.iterator(decoded.memory) };
        let decoded_link_a = link_it.next().unwrap();
        assert_eq!(1, decoded_link_a.id);
        unsafe {
            assert_eq!(b"alpha", decoded_link_a.value.uri.slice(decoded.memory));
        }
        let decoded_link_b = link_it.next().unwrap();
        assert_eq!(2, decoded_link_b.id);
        unsafe {
            assert_eq!(b"beta", decoded_link_b.value.uri.slice(decoded.memory));
        }
        assert!(link_it.next().is_none());

        unsafe {
            let decoded_first = decoded.get_row_and_cell(0, 0);
            assert_eq!(1, (*decoded_first.cell).style_id());
            assert_eq!(Some(1), decoded.lookup_hyperlink(decoded_first.cell));
            let decoded_second = decoded.get_row_and_cell(1, 0);
            assert_eq!(2, (*decoded_second.cell).style_id());
            assert_eq!(Some(2), decoded.lookup_hyperlink(decoded_second.cell));
        }

        let mut reencoded = Vec::new();
        encode_payload(&decoded, &mut reencoded).unwrap();
        assert_ne!(encoded, reencoded);

        let decoded_again = decode_payload(&reencoded).unwrap();
        decoded_again.verify_integrity().unwrap();
        let mut reencoded_again = Vec::new();
        encode_payload(&decoded_again, &mut reencoded_again).unwrap();
        assert_eq!(reencoded, reencoded_again);
    }

    #[test]
    fn page_header_hyperlink_capacity_hint_covers_both_tables() {
        let cases = [
            Capacity {
                cols: 80,
                rows: 24,
                hyperlink_bytes: 2 * HYPERLINK_ITEM_SIZE as u16,
                hyperlink_cells: 1500,
                ..Capacity::default()
            },
            Capacity {
                cols: 80,
                rows: 24,
                hyperlink_bytes: 300 * HYPERLINK_ITEM_SIZE as u16,
                hyperlink_cells: 8,
                ..Capacity::default()
            },
            Capacity {
                cols: 80,
                rows: 24,
                hyperlink_bytes: 0,
                hyperlink_cells: 0,
                ..Capacity::default()
            },
            Capacity {
                cols: 80,
                rows: 24,
                ..Capacity::default()
            },
            Capacity {
                cols: 200,
                rows: 200,
                hyperlink_cells: u16::MAX,
                ..Capacity::default()
            },
            Capacity {
                cols: 200,
                rows: 200,
                hyperlink_cells: (MAX_HINTED_HYPERLINK_CELLS + 1) as u16,
                ..Capacity::default()
            },
        ];
        for capacity in cases {
            let mut page = Page::init(capacity).unwrap();
            let decoded = Header::from_page(&page).page_capacity().unwrap();
            assert!(decoded.hyperlink_bytes >= capacity.hyperlink_bytes);
            let cells = usize::from(capacity.cols) * usize::from(capacity.rows);
            assert!(
                usize::from(decoded.hyperlink_cells)
                    >= usize::from(capacity.hyperlink_cells).min(cells)
            );
            assert_eq!(capacity.styles, decoded.styles);
            assert_eq!(capacity.string_bytes, decoded.string_bytes);
            page.deinit();
        }

        let mut page = Page::init(cases[2]).unwrap();
        let decoded = Header::from_page(&page).page_capacity().unwrap();
        assert_eq!(0, decoded.hyperlink_cells);
        assert_eq!(0, decoded.hyperlink_bytes);
        page.deinit();

        let mut page = Page::init(cases[3]).unwrap();
        assert_eq!(cases[3], Header::from_page(&page).page_capacity().unwrap());
        page.deinit();
    }

    #[test]
    fn framed_page_keeps_every_link_of_a_map_larger_than_the_hint() {
        let cols = 200u16;
        let rows = 150u16;
        let linked = MAX_HINTED_HYPERLINK_CELLS + 1000;
        assert!(linked <= usize::from(cols) * usize::from(rows));
        let mut page = Page::init(Capacity {
            cols,
            rows,
            hyperlink_cells: linked as u16,
            ..Capacity::default()
        })
        .unwrap();
        page.size.cols = cols;
        page.size.rows = rows;

        let id = page
            .insert_hyperlink(&Hyperlink {
                id: HyperlinkId::Implicit(1),
                uri: b"https://example.com/large".to_vec(),
            })
            .unwrap();

        let mut count = 0usize;
        'outer: for y in 0..usize::from(rows) {
            for x in 0..usize::from(cols) {
                if count == linked {
                    break 'outer;
                }
                let rac = page.get_row_and_cell(x, y);
                unsafe {
                    (*rac.cell).set_codepoint(u32::from('L'));
                    if count > 0 {
                        page.hyperlink_set.use_ref(page.memory, id);
                    }
                    page.set_hyperlink(rac.row, rac.cell, id).unwrap();
                }
                count += 1;
            }
        }
        page.verify_integrity().unwrap();
        assert_eq!(linked, page.hyperlink_count());

        let mut encoded = Vec::new();
        encode_payload(&page, &mut encoded).unwrap();
        let decoded = decode_payload(&encoded).unwrap();
        decoded.verify_integrity().unwrap();
        assert_eq!(linked, decoded.hyperlink_count());
        assert!(usize::from(decoded.capacity.hyperlink_cells) >= linked);
    }

    #[test]
    fn framed_page_golden_empty_record() {
        let capacity = Capacity {
            cols: 1,
            rows: 1,
            styles: 0,
            hyperlink_bytes: 0,
            hyperlink_cells: 0,
            grapheme_bytes: 0,
            string_bytes: 0,
        };
        let page = Page::init(capacity).unwrap();

        let mut destination = Vec::new();
        let mut stream = record::Writer::new(&mut destination);
        encode(&page, &mut stream).unwrap();
        drop(stream);
        let reference = fixture::parse(include_str!("testdata/page-empty-record-v1.hex"));
        fixture::expect_equal("page-empty-record-v1.hex", &reference, &destination);

        let mut reader = record::Reader::new(&reference);
        let header = reader.next_header().unwrap();
        let decoded = decode(header, reader.payload()).unwrap();
        assert_eq!(Header::from_page(&page), Header::from_page(&decoded));
    }

    #[test]
    fn framed_page_rejects_incomplete_wide_cells_transactionally() {
        for columns in [1u16, 2] {
            let page = Page::init(Capacity {
                cols: columns,
                rows: 1,
                ..Capacity::default()
            })
            .unwrap();
            unsafe {
                (*page.get_row_and_cell(0, 0).cell).set_codepoint(u32::from('A'));
                (*page.get_row_and_cell(0, 0).cell).set_wide(crate::terminal::page::Wide::Wide);
                if columns > 1 {
                    (*page.get_row_and_cell(1, 0).cell).set_codepoint(u32::from('B'));
                }
            }

            let mut destination = b"prefix".to_vec();
            let mut stream = record::Writer::new(&mut destination);
            assert_eq!(Err(Error::InvalidWideCell), encode(&page, &mut stream));
            assert_eq!(b"prefix", &destination[..]);
        }
    }

    #[test]
    fn framed_page_rejects_a_different_record_tag() {
        let mut wrong_tag = Vec::new();
        record::test_write_raw(&mut wrong_tag, Tag::SCREEN.value(), b"").unwrap();
        let mut reader = record::Reader::new(&wrong_tag);
        let header = reader.next_header().unwrap();
        assert!(matches!(
            decode(header, reader.payload()),
            Err(Error::UnexpectedRecordTag)
        ));
    }

    #[test]
    fn framed_page_preserves_following_bytes() {
        let mut source = fixture::parse(include_str!("testdata/page-empty-record-v1.hex"));
        source.extend_from_slice(b"next");
        let mut reader = record::Reader::new(&source);
        let header = reader.next_header().unwrap();
        let decoded = decode(header, reader.payload()).unwrap();
        assert_eq!(1, decoded.size.cols);
        // The record reader consumed only the framed record.
        assert_eq!(source.len() - 4, reader.position());
    }

    #[test]
    fn decode_sparse_page_rejects_every_truncation() {
        let fixture = fixture::parse(include_str!("testdata/page-v1.hex"));
        for len in 0..fixture.len() {
            assert_eq!(
                Err(Error::EndOfStream),
                decode_payload(&fixture[..len]).map(|_| ())
            );
        }
    }

    #[test]
    fn decode_accepts_unordered_sparse_style_ids_and_ignores_zero() {
        let header = Header {
            columns: 2,
            rows: 1,
            style_count: 2,
            hyperlink_count: 0,
            style_capacity: 8,
            hyperlink_capacity_bytes: 0,
            grapheme_capacity_bytes: 0,
            string_capacity_bytes: 0,
        };

        let mut descending = Vec::new();
        header.encode(&mut descending);
        io::write_int(&mut descending, 3u16);
        let mut bold = Style::default();
        bold.set_bold(true);
        style::encode(bold, &mut descending);
        io::write_int(&mut descending, 2u16);
        let mut italic = Style::default();
        italic.set_italic(true);
        style::encode(italic, &mut descending);
        descending.push(3 << 4);
        io::write_int(&mut descending, 2u16);
        io::write_int(&mut descending, u64::from('A') << 2 | (3u64 << 26));
        io::write_int(&mut descending, u64::from('B') << 2 | (2u64 << 26));
        io::write_int(&mut descending, 0u32);

        let decoded = decode_payload(&descending).unwrap();
        assert_eq!(2, decoded.styles.count());
        unsafe {
            assert_eq!(1, (*decoded.get_row_and_cell(0, 0).cell).style_id());
            assert_eq!(2, (*decoded.get_row_and_cell(1, 0).cell).style_id());
        }

        let one_header = Header {
            columns: 1,
            rows: 1,
            style_count: 1,
            hyperlink_count: 0,
            style_capacity: 8,
            hyperlink_capacity_bytes: 0,
            grapheme_capacity_bytes: 0,
            string_capacity_bytes: 0,
        };
        let mut zero = Vec::new();
        one_header.encode(&mut zero);
        io::write_int(&mut zero, 0u16);
        style::encode(bold, &mut zero);
        let empty = Page::init(Capacity {
            cols: 1,
            rows: 1,
            ..Capacity::default()
        })
        .unwrap();
        grid::encode(&empty, &mut zero).unwrap();

        let decoded_zero = decode_payload(&zero).unwrap();
        assert_eq!(0, decoded_zero.styles.count());
    }

    #[test]
    fn decode_accepts_unordered_sparse_hyperlink_ids() {
        let header = Header {
            columns: 2,
            rows: 1,
            style_count: 0,
            hyperlink_count: 2,
            style_capacity: 0,
            hyperlink_capacity_bytes: 512,
            grapheme_capacity_bytes: 0,
            string_capacity_bytes: 6,
        };

        let first = Hyperlink {
            id: HyperlinkId::Implicit(1),
            uri: b"one".to_vec(),
        };
        let second = Hyperlink {
            id: HyperlinkId::Implicit(2),
            uri: b"two".to_vec(),
        };

        let mut encoded = Vec::new();
        header.encode(&mut encoded);
        io::write_int(&mut encoded, 3u16);
        hyperlink::encode(&first, &mut encoded).unwrap();
        io::write_int(&mut encoded, 2u16);
        hyperlink::encode(&second, &mut encoded).unwrap();
        encoded.push(3 << 4);
        io::write_int(&mut encoded, 2u16);
        io::write_int(
            &mut encoded,
            u64::from('A') << 2 | (1u64 << 45) | (3u64 << 48),
        );
        io::write_int(
            &mut encoded,
            u64::from('B') << 2 | (1u64 << 45) | (2u64 << 48),
        );
        io::write_int(&mut encoded, 0u32);

        let decoded = decode_payload(&encoded).unwrap();
        assert_eq!(2, decoded.hyperlink_count());
        unsafe {
            let first_id = decoded
                .lookup_hyperlink(decoded.get_row_and_cell(0, 0).cell)
                .unwrap();
            let second_id = decoded
                .lookup_hyperlink(decoded.get_row_and_cell(1, 0).cell)
                .unwrap();
            assert_eq!(1, decoded.hyperlink_set.ref_count(decoded.memory, first_id));
            assert_eq!(
                1,
                decoded.hyperlink_set.ref_count(decoded.memory, second_id)
            );
            assert_eq!(
                b"one",
                decoded
                    .hyperlink_set
                    .get(decoded.memory, first_id)
                    .uri
                    .slice(decoded.memory)
            );
            assert_eq!(
                b"two",
                decoded
                    .hyperlink_set
                    .get(decoded.memory, second_id)
                    .uri
                    .slice(decoded.memory)
            );
        }
    }

    #[test]
    fn decode_defaults_missing_sparse_cell_references() {
        let style_header = Header {
            columns: 1,
            rows: 1,
            style_count: 0,
            hyperlink_count: 0,
            style_capacity: 8,
            hyperlink_capacity_bytes: 0,
            grapheme_capacity_bytes: 0,
            string_capacity_bytes: 0,
        };
        let mut style_encoded = Vec::new();
        style_header.encode(&mut style_encoded);
        style_encoded.push(3 << 4);
        io::write_int(&mut style_encoded, 1u16);
        io::write_int(&mut style_encoded, 1u64 << 26);
        io::write_int(&mut style_encoded, 0u32);
        let style_page = decode_payload(&style_encoded).unwrap();
        unsafe {
            assert_eq!(0, (*style_page.get_row_and_cell(0, 0).cell).style_id());
        }

        let hyperlink_header = Header {
            columns: 1,
            rows: 1,
            style_count: 0,
            hyperlink_count: 0,
            style_capacity: 0,
            hyperlink_capacity_bytes: 512,
            grapheme_capacity_bytes: 0,
            string_capacity_bytes: 0,
        };
        let mut hyperlink_encoded = Vec::new();
        hyperlink_header.encode(&mut hyperlink_encoded);
        hyperlink_encoded.push(3 << 4);
        io::write_int(&mut hyperlink_encoded, 1u16);
        io::write_int(&mut hyperlink_encoded, (1u64 << 45) | (1u64 << 48));
        io::write_int(&mut hyperlink_encoded, 0u32);
        let hyperlink_page = decode_payload(&hyperlink_encoded).unwrap();
        unsafe {
            let cell = hyperlink_page.get_row_and_cell(0, 0).cell;
            assert!(!(*cell).is_hyperlink());
            assert_eq!(None, hyperlink_page.lookup_hyperlink(cell));
        }
    }

    #[test]
    fn decode_normalizes_invalid_grid_semantics() {
        let header = Header {
            columns: 3,
            rows: 1,
            style_count: 0,
            hyperlink_count: 0,
            style_capacity: 0,
            hyperlink_capacity_bytes: 0,
            grapheme_capacity_bytes: 0,
            string_capacity_bytes: 0,
        };
        let mut encoded = Vec::new();
        header.encode(&mut encoded);
        encoded.push(0xFD);
        io::write_int(&mut encoded, 3u16);
        io::write_int(&mut encoded, (0xD800u64 << 2) | (3u64 << 46));
        io::write_int(&mut encoded, 1 | (u64::from('x') << 2));
        io::write_int(&mut encoded, 2 | (0xFFFF07u64 << 2));
        io::write_int(&mut encoded, 1u32);
        io::write_int(&mut encoded, 0u16);
        io::write_int(&mut encoded, 1u16);
        io::write_int(&mut encoded, 1u16);
        io::write_int(&mut encoded, 0x0301u32);

        let page = decode_payload(&encoded).unwrap();
        page.verify_integrity().unwrap();
        unsafe {
            let first = page.get_row_and_cell(0, 0);
            assert!((*first.row).wrap());
            assert_eq!(
                crate::terminal::page::SemanticPrompt::None,
                (*first.row).semantic_prompt()
            );
            assert_eq!(0xFFFD, (*first.cell).codepoint());
            assert_eq!(crate::terminal::page::Wide::Narrow, (*first.cell).wide());
            assert_eq!(
                crate::terminal::page::SemanticContent::Output,
                (*first.cell).semantic_content()
            );
            assert!(!(*first.cell).is_protected());
            assert!(!(*first.cell).has_grapheme());

            let second = page.get_row_and_cell(1, 0).cell;
            assert_eq!(u32::from('x'), (*second).codepoint());
            assert!(!(*second).has_grapheme());

            let third = page.get_row_and_cell(2, 0).cell;
            assert_eq!(
                crate::terminal::page::ContentTag::BgColorPalette,
                (*third).content_tag()
            );
            assert_eq!(7, (*third).content_palette());
            assert!(!(*third).has_grapheme());
        }
    }

    #[test]
    fn decode_rejects_capacity_exceeding_maximum_page_size() {
        let cases = [
            Header {
                columns: 80,
                rows: 24,
                style_count: 0,
                hyperlink_count: 0,
                style_capacity: 0,
                hyperlink_capacity_bytes: 0,
                grapheme_capacity_bytes: u32::MAX,
                string_capacity_bytes: 0,
            },
            Header {
                columns: 80,
                rows: 24,
                style_count: 0,
                hyperlink_count: 0,
                style_capacity: 0,
                hyperlink_capacity_bytes: 0,
                grapheme_capacity_bytes: 0,
                string_capacity_bytes: u32::MAX,
            },
            Header {
                columns: 23169,
                rows: 23170,
                style_count: 0,
                hyperlink_count: 0,
                style_capacity: 0,
                hyperlink_capacity_bytes: u16::MAX,
                grapheme_capacity_bytes: 0,
                string_capacity_bytes: 0,
            },
            Header {
                columns: u16::MAX,
                rows: u16::MAX,
                style_count: 0,
                hyperlink_count: 0,
                style_capacity: 0,
                hyperlink_capacity_bytes: 0,
                grapheme_capacity_bytes: 0,
                string_capacity_bytes: 0,
            },
        ];

        for header in cases {
            let mut encoded = Vec::new();
            header.encode(&mut encoded);
            assert_eq!(
                Err(Error::PageTooLarge),
                decode_payload(&encoded).map(|_| ())
            );
        }
    }

    #[test]
    fn decode_validates_dimensions() {
        for header in [
            Header {
                columns: 0,
                rows: 24,
                style_count: 0,
                hyperlink_count: 0,
                style_capacity: 0,
                hyperlink_capacity_bytes: 0,
                grapheme_capacity_bytes: 0,
                string_capacity_bytes: 0,
            },
            Header {
                columns: 80,
                rows: 0,
                style_count: 0,
                hyperlink_count: 0,
                style_capacity: 0,
                hyperlink_capacity_bytes: 0,
                grapheme_capacity_bytes: 0,
                string_capacity_bytes: 0,
            },
        ] {
            let mut encoded = Vec::new();
            header.encode(&mut encoded);
            assert_eq!(
                Err(Error::InvalidDimensions),
                decode_payload(&encoded).map(|_| ())
            );
        }
    }

    #[test]
    fn decode_normalizes_duplicate_default_and_invalid_style_entries() {
        let header = Header {
            columns: 1,
            rows: 1,
            style_count: 2,
            hyperlink_count: 0,
            style_capacity: 16,
            hyperlink_capacity_bytes: 512,
            grapheme_capacity_bytes: 0,
            string_capacity_bytes: 256,
        };
        let mut duplicate_style = Style::default();
        duplicate_style.set_bold(true);

        let mut grid_page = Page::init(Capacity {
            cols: 1,
            rows: 1,
            styles: 8,
            ..Capacity::default()
        })
        .unwrap();
        let mut italic = Style::default();
        italic.set_italic(true);
        let mut palette = Style::default();
        palette.set_bg_color(Color::palette(1));
        let released_a = unsafe { grid_page.styles.add(grid_page.memory, italic).unwrap() };
        let released_b = unsafe { grid_page.styles.add(grid_page.memory, palette).unwrap() };
        let encoded_style_id = unsafe {
            grid_page
                .styles
                .add(grid_page.memory, duplicate_style)
                .unwrap()
        };
        unsafe {
            grid_page.styles.release(grid_page.memory, released_a);
            grid_page.styles.release(grid_page.memory, released_b);
            let cell = grid_page.get_row_and_cell(0, 0);
            (*cell.cell).set_codepoint(u32::from('A'));
            (*cell.cell).set_style_id(encoded_style_id);
            (*cell.row).set_styled(true);
        }
        let mut grid_bytes = Vec::new();
        grid::encode(&grid_page, &mut grid_bytes).unwrap();

        let mut encoded = Vec::new();
        header.encode(&mut encoded);
        io::write_int(&mut encoded, 1u16);
        style::encode(duplicate_style, &mut encoded);
        io::write_int(&mut encoded, encoded_style_id);
        style::encode(duplicate_style, &mut encoded);
        encoded.extend_from_slice(&grid_bytes);

        let duplicate = decode_payload(&encoded).unwrap();
        assert_eq!(1, duplicate.styles.count());
        unsafe {
            let cell = duplicate.get_row_and_cell(0, 0).cell;
            assert!((*cell).style_id() != 0);
            assert!(
                duplicate
                    .styles
                    .get(duplicate.memory, (*cell).style_id())
                    .bold()
            );
        }

        let default_header = Header {
            columns: 1,
            rows: 1,
            style_count: 1,
            hyperlink_count: 0,
            style_capacity: 16,
            hyperlink_capacity_bytes: 0,
            grapheme_capacity_bytes: 0,
            string_capacity_bytes: 0,
        };
        let mut default_encoded = Vec::new();
        default_header.encode(&mut default_encoded);
        io::write_int(&mut default_encoded, encoded_style_id);
        style::encode(Style::default(), &mut default_encoded);
        default_encoded.extend_from_slice(&grid_bytes);
        let default_decoded = decode_payload(&default_encoded).unwrap();
        unsafe {
            assert_eq!(0, (*default_decoded.get_row_and_cell(0, 0).cell).style_id());
        }

        let mut invalid_header = default_header;
        invalid_header.style_capacity = 0;
        let mut invalid_encoded = Vec::new();
        invalid_header.encode(&mut invalid_encoded);
        io::write_int(&mut invalid_encoded, encoded_style_id);
        invalid_encoded.push(3);
        invalid_encoded.resize(invalid_encoded.len() + style::LEN - 1, 0);
        invalid_encoded.extend_from_slice(&grid_bytes);
        let invalid_decoded = decode_payload(&invalid_encoded).unwrap();
        unsafe {
            assert_eq!(0, (*invalid_decoded.get_row_and_cell(0, 0).cell).style_id());
        }
    }

    #[test]
    fn decode_releases_unused_style_table_references() {
        let header = Header {
            columns: 1,
            rows: 1,
            style_count: 1,
            hyperlink_count: 0,
            style_capacity: 8,
            hyperlink_capacity_bytes: 0,
            grapheme_capacity_bytes: 0,
            string_capacity_bytes: 0,
        };
        let empty_page = Page::init(Capacity {
            cols: 1,
            rows: 1,
            ..Capacity::default()
        })
        .unwrap();
        let mut grid_bytes = Vec::new();
        grid::encode(&empty_page, &mut grid_bytes).unwrap();

        let mut encoded = Vec::new();
        header.encode(&mut encoded);
        io::write_int(&mut encoded, 7u16);
        let mut bold = Style::default();
        bold.set_bold(true);
        style::encode(bold, &mut encoded);
        encoded.extend_from_slice(&grid_bytes);

        let decoded = decode_payload(&encoded).unwrap();
        assert_eq!(0, decoded.styles.count());

        let mut canonical = Vec::new();
        encode_payload(&decoded, &mut canonical).unwrap();
        let mut reader = io::Reader::new(&canonical);
        let canonical_header = Header::decode(&mut reader).unwrap();
        assert_eq!(0, canonical_header.style_count);
    }

    #[test]
    fn decode_reuses_duplicate_hyperlinks() {
        let header = Header {
            columns: 1,
            rows: 1,
            style_count: 0,
            hyperlink_count: 2,
            style_capacity: 0,
            hyperlink_capacity_bytes: 512,
            grapheme_capacity_bytes: 0,
            string_capacity_bytes: 16,
        };
        let duplicate = Hyperlink {
            id: HyperlinkId::Explicit(b"id".to_vec()),
            uri: b"uri".to_vec(),
        };

        let mut grid_page = Page::init(Capacity {
            cols: 1,
            rows: 1,
            hyperlink_bytes: 512,
            string_bytes: 64,
            ..Capacity::default()
        })
        .unwrap();
        let released_a = grid_page
            .insert_hyperlink(&Hyperlink {
                id: HyperlinkId::Implicit(1),
                uri: b"one".to_vec(),
            })
            .unwrap();
        let released_b = grid_page
            .insert_hyperlink(&Hyperlink {
                id: HyperlinkId::Implicit(2),
                uri: b"two".to_vec(),
            })
            .unwrap();
        let encoded_id = grid_page
            .insert_hyperlink(&Hyperlink {
                id: HyperlinkId::Implicit(3),
                uri: b"three".to_vec(),
            })
            .unwrap();
        unsafe {
            grid_page
                .hyperlink_set
                .release(grid_page.memory, released_a);
            grid_page
                .hyperlink_set
                .release(grid_page.memory, released_b);
            let cell = grid_page.get_row_and_cell(0, 0);
            (*cell.cell).set_codepoint(u32::from('A'));
            grid_page
                .set_hyperlink(cell.row, cell.cell, encoded_id)
                .unwrap();
        }
        let mut grid_bytes = Vec::new();
        grid::encode(&grid_page, &mut grid_bytes).unwrap();

        let mut encoded = Vec::new();
        header.encode(&mut encoded);
        io::write_int(&mut encoded, 1u16);
        hyperlink::encode(&duplicate, &mut encoded).unwrap();
        io::write_int(&mut encoded, encoded_id);
        hyperlink::encode(&duplicate, &mut encoded).unwrap();
        encoded.extend_from_slice(&grid_bytes);

        let mut decoded = decode_payload(&encoded).unwrap();
        assert_eq!(1, decoded.hyperlink_count());
        unsafe {
            let cell = decoded.get_row_and_cell(0, 0).cell;
            assert!((*cell).is_hyperlink());
            let id = decoded.lookup_hyperlink(cell).unwrap();
            assert_eq!(1, decoded.hyperlink_set.ref_count(decoded.memory, id));
            assert_eq!(
                b"uri",
                decoded
                    .hyperlink_set
                    .get(decoded.memory, id)
                    .uri
                    .slice(decoded.memory)
            );
            decoded.clear_cells(decoded.get_row(0), 0, 1, Cell::default());
        }
        assert_eq!(0, decoded.hyperlink_count());
    }

    #[test]
    fn discard_consumes_exactly_one_page_record() {
        let mut encoded = Vec::new();
        let mut stream = record::Writer::new(&mut encoded);
        stream
            .begin(Tag::PAGE)
            .extend_from_slice(b"undecodable page payload");
        stream.finish().unwrap();
        drop(stream);
        let record_len = encoded.len();
        encoded.extend_from_slice(b"next");

        let mut reader = record::Reader::new(&encoded);
        let header = reader.next_header().unwrap();
        discard(header, reader.payload()).unwrap();
        assert_eq!(b"next", &encoded[reader.position()..]);

        let mut wrong_tag = Vec::new();
        let mut stream = record::Writer::new(&mut wrong_tag);
        stream.begin(Tag::HISTORY).extend_from_slice(b"payload");
        stream.finish().unwrap();
        drop(stream);
        let mut reader = record::Reader::new(&wrong_tag);
        let header = reader.next_header().unwrap();
        assert_eq!(
            Err(Error::UnexpectedRecordTag),
            discard(header, reader.payload())
        );

        let mut corrupted = encoded[..record_len].to_vec();
        let last = corrupted.len() - 1;
        corrupted[last] ^= 1;
        let mut reader = record::Reader::new(&corrupted);
        assert_eq!(Err(Error::InvalidChecksum), reader.next_header());

        let mut reader = record::Reader::new(&encoded[..record_len - 1]);
        assert_eq!(Err(Error::EndOfStream), reader.next_header());
    }

    #[test]
    fn decode_ignores_empty_hyperlink_strings() {
        let header = Header {
            columns: 1,
            rows: 1,
            style_count: 0,
            hyperlink_count: 1,
            style_capacity: 0,
            hyperlink_capacity_bytes: 0,
            grapheme_capacity_bytes: 0,
            string_capacity_bytes: 16,
        };
        let fixtures: [&[u8]; 4] = [
            b"\x01\x01\x00\x00\x00\x00\x00\x00\x00",
            b"\x02\x00\x00\x00\x00\x03\x00\x00\x00uri",
            b"\x02\x02\x00\x00\x00id\x00\x00\x00\x00",
            b"\x01\x01\x00\x00\x00\x03\x00\x00\x00uri",
        ];

        let mut grid_page = Page::init(Capacity {
            cols: 1,
            rows: 1,
            hyperlink_bytes: 256,
            string_bytes: 16,
            ..Capacity::default()
        })
        .unwrap();
        let encoded_id = grid_page
            .insert_hyperlink(&Hyperlink {
                id: HyperlinkId::Implicit(1),
                uri: b"uri".to_vec(),
            })
            .unwrap();
        unsafe {
            let cell = grid_page.get_row_and_cell(0, 0);
            (*cell.cell).set_codepoint(u32::from('A'));
            grid_page
                .set_hyperlink(cell.row, cell.cell, encoded_id)
                .unwrap();
        }
        let mut grid_bytes = Vec::new();
        grid::encode(&grid_page, &mut grid_bytes).unwrap();

        for fixture in fixtures {
            let mut encoded = Vec::new();
            header.encode(&mut encoded);
            io::write_int(&mut encoded, encoded_id);
            encoded.extend_from_slice(fixture);
            encoded.extend_from_slice(&grid_bytes);

            let decoded = decode_payload(&encoded).unwrap();
            assert_eq!(0, decoded.hyperlink_count());
            unsafe {
                let cell = decoded.get_row_and_cell(0, 0).cell;
                assert_eq!(u32::from('A'), (*cell).codepoint());
                assert!(!(*cell).is_hyperlink());
                assert_eq!(None, decoded.lookup_hyperlink(cell));
            }
        }
    }
}
