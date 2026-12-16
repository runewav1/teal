//! HISTORY record payload encoding.
//!
//! This is a port of `src/terminal/snapshot/history.zig`.
//!
//! One HISTORY record describes the complete history for a previously encoded
//! screen. It is followed immediately by `page_count` complete PAGE records
//! ordered newest to oldest.
//!
//! | Offset | Size | Field                  |
//! | -----: | ---: | :--------------------- |
//! |      0 |    2 | Screen key (`u16`)     |
//! |      2 |    4 | Page count (`u32`)     |

use super::io;
use super::kitty;
use super::page;
use super::record::{self, Tag};
use super::{Error, Result, ScreenKey, screen_key_code, screen_key_from_code};
use crate::terminal::page::Page;
use crate::terminal::pagelist::{AllocationLocation, FinalizeOptions};
use crate::terminal::screen::Screen;

/// The complete fixed payload of one HISTORY record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    /// Identifies the previously encoded screen that owns this history.
    pub key: ScreenKey,
    /// Number of complete PAGE records immediately following this record.
    pub page_count: u32,
}

impl Header {
    /// Number of bytes in the fixed payload.
    pub const LEN: usize = 6;

    /// Encode the fixed HISTORY payload.
    pub fn encode(self, out: &mut Vec<u8>) {
        io::write_int(out, screen_key_code(self.key));
        io::write_int(out, self.page_count);
    }

    /// Decode and validate the fixed HISTORY payload.
    pub fn decode(reader: &mut io::Reader<'_>) -> Result<Self> {
        let key = screen_key_from_code(reader.read_int::<u16>()?).ok_or(Error::InvalidKey)?;
        Ok(Self {
            key,
            page_count: reader.read_int::<u32>()?,
        })
    }
}

/// Encode one screen's HISTORY and its complete historical pages.
pub fn encode(
    screen: &mut Screen,
    key: ScreenKey,
    destination: &mut record::Writer<'_>,
    mut kitty_plan: Option<&mut kitty::Plan>,
) -> Result<()> {
    let first = screen
        .pages
        .get_top_left(crate::terminal::point::Tag::Active)
        .node;
    let first = screen.pages.node(first).prev();

    let mut page_count = 0usize;
    let mut node = first;
    while let Some(current) = node {
        page_count += 1;
        node = screen.pages.node(current).prev();
    }

    let header = Header {
        key,
        page_count: u32::try_from(page_count).map_err(|_| Error::PageCountOverflow)?,
    };
    {
        let payload = destination.begin(Tag::HISTORY);
        header.encode(payload);
        destination.finish()?;
    }

    let mut scratch = crate::terminal::pagelist::PageScratch::default();
    let mut node = first;
    while let Some(current) = node {
        let source = screen.pages.node(current);
        node = source.prev();
        let page = scratch.read(source).map_err(|_| Error::OutOfMemory)?;
        page::encode(page, destination)?;
        if let Some(plan) = &mut kitty_plan {
            plan.encode_page_placements(current, destination)?;
        }
    }
    Ok(())
}

/// Options for restoring history PAGE records.
#[derive(Debug, Clone, Copy, Default)]
pub struct DecodeOptions {
    /// Compress each page right after it is added to the screen.
    pub compress: bool,
}

/// Restore the next history PAGE record and prepend it to the native screen.
pub fn decode_page(
    reader: &mut record::Reader<'_>,
    record_header: record::Header,
    screen: &mut Screen,
    options: DecodeOptions,
) -> Result<usize> {
    let decoder = page::Decoder::init(record_header, reader.payload())?;
    let mut allocation = screen
        .pages
        .allocate_page(decoder.capacity())
        .map_err(Error::from)?;
    decoder.decode(allocation.page())?;

    let rows = usize::from(allocation.page().size.rows);
    let contains_prompt = has_semantic_prompt(allocation.page());
    allocation
        .finalize(
            AllocationLocation::Prepend,
            FinalizeOptions {
                compress: options.compress,
            },
        )
        .map_err(Error::from)?;
    if contains_prompt {
        screen.semantic_prompt.seen = true;
    }
    Ok(rows)
}

/// A decoded HISTORY manifest ready to restore its following PAGE records.
#[derive(Debug, Clone, Copy)]
pub struct Decoder {
    /// The decoded manifest.
    pub header: Header,
}

impl Decoder {
    /// Decode the self-contained HISTORY manifest.
    pub fn init(record_header: record::Header, payload: &[u8]) -> Result<Self> {
        if record_header.tag != Tag::HISTORY {
            return Err(Error::UnexpectedRecordTag);
        }
        let mut reader = io::Reader::new(payload);
        let header = Header::decode(&mut reader)?;
        if !reader.is_empty() {
            return Err(Error::PayloadNotExhausted);
        }
        Ok(Self { header })
    }

    /// Restore the declared PAGE records into the selected native screen.
    pub fn decode(
        self,
        reader: &mut record::Reader<'_>,
        screen: &mut Screen,
        options: DecodeOptions,
    ) -> Result<()> {
        let active_top = screen
            .pages
            .get_top_left(crate::terminal::point::Tag::Active);
        let screen_top = screen
            .pages
            .get_top_left(crate::terminal::point::Tag::Screen);
        if screen_top.node != active_top.node {
            return Err(Error::ExistingHistory);
        }

        for _ in 0..self.header.page_count {
            let header = reader.next_header()?;
            let _ = decode_page(reader, header, screen, options)?;
        }

        screen.pages.assert_integrity();
        screen.assert_integrity();
        Ok(())
    }
}

/// Restore one HISTORY and its declared PAGE records into a native Screen.
pub fn decode(
    reader: &mut record::Reader<'_>,
    record_header: record::Header,
    expected_key: ScreenKey,
    screen: &mut Screen,
    options: DecodeOptions,
) -> Result<()> {
    let decoder = Decoder::init(record_header, reader.payload())?;
    if decoder.header.key != expected_key {
        return Err(Error::UnexpectedScreenKey);
    }
    decoder.decode(reader, screen, options)
}

fn has_semantic_prompt(page: &Page) -> bool {
    for y in 0..usize::from(page.size.rows) {
        let row = page.get_row(y);
        // SAFETY: `page` owns this row and its cells.
        if unsafe { (*row).semantic_prompt() } != crate::terminal::page::SemanticPrompt::None {
            return true;
        }
        let cells = unsafe { page.get_cells(row) };
        for cell in cells {
            if cell.semantic_content() == crate::terminal::page::SemanticContent::Prompt {
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::pagelist;
    use crate::terminal::point::Tag as PointTag;
    use crate::terminal::screen::{self, Screen};
    use crate::terminal::snapshot::fixture;
    use crate::terminal::snapshot::record;
    use crate::terminal::snapshot::screen as snapshot_screen;

    #[test]
    fn history_header_golden_encoding_and_decoding() {
        let expected = Header {
            key: ScreenKey::Alternate,
            page_count: 0x0102_0304,
        };
        let mut encoded = Vec::new();
        expected.encode(&mut encoded);
        let reference = fixture::parse(include_str!("testdata/history-header-v1.hex"));
        fixture::expect_equal("history-header-v1.hex", &reference, &encoded);
        assert_eq!(Header::LEN, reference.len());

        let mut reader = io::Reader::new(&reference);
        assert_eq!(expected, Header::decode(&mut reader).unwrap());
        for len in 0..Header::LEN {
            let mut reader = io::Reader::new(&reference[..len]);
            assert_eq!(Err(Error::EndOfStream), Header::decode(&mut reader));
        }

        let mut invalid = reference;
        invalid[0] = 2;
        let mut reader = io::Reader::new(&invalid);
        assert_eq!(Err(Error::InvalidKey), Header::decode(&mut reader));
    }

    #[test]
    fn history_encodes_newest_first_and_restores_complete_history() {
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

        let mut source_screen = Screen::init(screen::Options {
            cols: 80,
            rows: screen_rows,
            max_scrollback_bytes: None,
            max_scrollback_lines: None,
        })
        .unwrap();
        source_screen.cursor_absolute(0, screen_rows - 1);
        while source_screen.pages.total_pages() < 4 {
            source_screen.test_write_string("\n").unwrap();
        }

        let active_top = source_screen.pages.get_top_left(PointTag::Active);
        let newest_history = source_screen.pages.node(active_top.node).prev().unwrap();
        let oldest_history = source_screen.pages.node(newest_history).prev().unwrap();
        assert_eq!(
            source_screen.pages.get_top_left(PointTag::Screen).node,
            oldest_history
        );
        assert_eq!(None, source_screen.pages.node(oldest_history).prev());

        unsafe {
            let oldest = source_screen
                .pages
                .page(oldest_history)
                .get_row_and_cell(0, 0);
            (*oldest.cell).set_codepoint(u32::from('A'));
            (*oldest.cell).set_semantic_content(crate::terminal::page::SemanticContent::Prompt);
            let newest = source_screen
                .pages
                .page(newest_history)
                .get_row_and_cell(0, 0);
            (*newest.cell).set_codepoint(u32::from('B'));
        }

        let mut destination = Vec::new();
        let mut stream = record::Writer::new(&mut destination);
        snapshot_screen::encode(&mut source_screen, ScreenKey::Primary, &mut stream).unwrap();
        let history_offset = stream.writer().len();

        let _ = source_screen
            .pages
            .compress(pagelist::CompressionMode::Full);
        let oldest_storage = source_screen.pages.node(oldest_history).storage();
        let newest_storage = source_screen.pages.node(newest_history).storage();
        encode(&mut source_screen, ScreenKey::Primary, &mut stream, None).unwrap();
        assert_eq!(
            oldest_storage,
            source_screen.pages.node(oldest_history).storage()
        );
        assert_eq!(
            newest_storage,
            source_screen.pages.node(newest_history).storage()
        );
        drop(stream);

        let mut history_source = record::Reader::new(&destination[history_offset..]);
        let header = history_source.next_header().unwrap();
        assert_eq!(Tag::HISTORY, header.tag);
        let mut payload = io::Reader::new(history_source.payload());
        let manifest = Header::decode(&mut payload).unwrap();
        assert_eq!(ScreenKey::Primary, manifest.key);
        assert_eq!(2, manifest.page_count);

        let page_header = history_source.next_header().unwrap();
        let decoded_newest = page::decode(page_header, history_source.payload()).unwrap();
        unsafe {
            assert_eq!(
                u32::from('B'),
                (*decoded_newest.get_row_and_cell(0, 0).cell).codepoint()
            );
        }
        let page_header = history_source.next_header().unwrap();
        let decoded_oldest = page::decode(page_header, history_source.payload()).unwrap();
        unsafe {
            assert_eq!(
                u32::from('A'),
                (*decoded_oldest.get_row_and_cell(0, 0).cell).codepoint()
            );
        }

        // Restore SCREEN, then prepend HISTORY.
        let mut restore_source = record::Reader::new(&destination);
        let screen_header = restore_source.next_header().unwrap();
        let mut decoded_screen = snapshot_screen::decode(
            &mut restore_source,
            screen_header,
            screen::Options {
                cols: 80,
                rows: screen_rows,
                max_scrollback_bytes: None,
                max_scrollback_lines: None,
            },
        )
        .unwrap();
        assert!(history_offset > 0);
        assert_eq!(
            (source_screen.pages.total_rows() - usize::from(source_screen.pages.rows)) as u64,
            decoded_screen.history_rows
        );
        assert!(!decoded_screen.screen.semantic_prompt.seen);
        let history_header = restore_source.next_header().unwrap();
        decode(
            &mut restore_source,
            history_header,
            ScreenKey::Primary,
            &mut decoded_screen.screen,
            DecodeOptions::default(),
        )
        .unwrap();
        assert_eq!(
            source_screen.pages.total_pages(),
            decoded_screen.screen.pages.total_pages()
        );
        let restored_oldest = decoded_screen
            .screen
            .pages
            .get_top_left(PointTag::Screen)
            .node;
        unsafe {
            assert_eq!(
                u32::from('A'),
                (*decoded_screen
                    .screen
                    .pages
                    .page(restored_oldest)
                    .get_row_and_cell(0, 0)
                    .cell)
                    .codepoint()
            );
        }
        let restored_next = decoded_screen
            .screen
            .pages
            .node(restored_oldest)
            .next()
            .unwrap();
        unsafe {
            assert_eq!(
                u32::from('B'),
                (*decoded_screen
                    .screen
                    .pages
                    .page(restored_next)
                    .get_row_and_cell(0, 0)
                    .cell)
                    .codepoint()
            );
        }
        assert!(decoded_screen.screen.semantic_prompt.seen);

        // Reuse a writable copy for failure-path checks.
        let encoded = destination.clone();
        let first_page_offset = history_offset + record::Header::LEN + Header::LEN;
        let first_payload_len = u32::from_le_bytes(
            encoded[first_page_offset + 2..first_page_offset + 6]
                .try_into()
                .unwrap(),
        );
        let second_page_offset =
            first_page_offset + record::Header::LEN + first_payload_len as usize;

        let mut truncated_reader = record::Reader::new(&encoded[..second_page_offset - 1]);
        let screen_header = truncated_reader.next_header().unwrap();
        let mut truncated = snapshot_screen::decode(
            &mut truncated_reader,
            screen_header,
            screen::Options {
                cols: 80,
                rows: screen_rows,
                max_scrollback_bytes: None,
                max_scrollback_lines: None,
            },
        )
        .unwrap();
        let truncated_pages = truncated.screen.pages.total_pages();
        let truncated_first = truncated.screen.pages.get_top_left(PointTag::Screen).node;
        let history_header = truncated_reader.next_header().unwrap();
        assert!(
            decode(
                &mut truncated_reader,
                history_header,
                ScreenKey::Primary,
                &mut truncated.screen,
                DecodeOptions::default()
            )
            .is_err()
        );
        assert_eq!(truncated_pages, truncated.screen.pages.total_pages());
        assert_eq!(
            truncated_first,
            truncated.screen.pages.get_top_left(PointTag::Screen).node
        );

        let mut partial_encoded = encoded.clone();
        partial_encoded[second_page_offset..second_page_offset + 2]
            .copy_from_slice(&Tag::SCREEN.value().to_le_bytes());
        let mut partial_reader = record::Reader::new(&partial_encoded);
        let screen_header = partial_reader.next_header().unwrap();
        let mut partial = snapshot_screen::decode(
            &mut partial_reader,
            screen_header,
            screen::Options {
                cols: 80,
                rows: screen_rows,
                max_scrollback_bytes: None,
                max_scrollback_lines: None,
            },
        )
        .unwrap();
        let partial_pages = partial.screen.pages.total_pages();
        let history_header = partial_reader.next_header().unwrap();
        assert_eq!(
            Err(Error::InvalidChecksum),
            decode(
                &mut partial_reader,
                history_header,
                ScreenKey::Primary,
                &mut partial.screen,
                DecodeOptions::default()
            )
        );
        assert_eq!(partial_pages + 1, partial.screen.pages.total_pages());
        let partial_top = partial.screen.pages.get_top_left(PointTag::Screen).node;
        unsafe {
            assert_eq!(
                u32::from('B'),
                (*partial
                    .screen
                    .pages
                    .page(partial_top)
                    .get_row_and_cell(0, 0)
                    .cell)
                    .codepoint()
            );
        }
        assert!(!partial.screen.semantic_prompt.seen);
    }

    #[test]
    fn history_decode_compresses_history_pages_when_requested() {
        let screen_options = screen::Options {
            cols: 80,
            rows: 24,
            max_scrollback_bytes: None,
            max_scrollback_lines: None,
        };
        let mut source_screen = Screen::init(screen_options).unwrap();
        let mut line = 0usize;
        while source_screen.pages.total_pages() < 5 {
            source_screen
                .test_write_string(&format!("line {line}\n"))
                .unwrap();
            line += 1;
        }
        let expected = source_screen.dump_string_all(PointTag::Screen, false);

        let mut destination = Vec::new();
        let mut stream = record::Writer::new(&mut destination);
        snapshot_screen::encode(&mut source_screen, ScreenKey::Primary, &mut stream).unwrap();
        encode(&mut source_screen, ScreenKey::Primary, &mut stream, None).unwrap();
        drop(stream);

        for compress in [false, true] {
            let mut restore_source = record::Reader::new(&destination);
            let screen_header = restore_source.next_header().unwrap();
            let mut decoded =
                snapshot_screen::decode(&mut restore_source, screen_header, screen_options)
                    .unwrap();
            let history_header = restore_source.next_header().unwrap();
            decode(
                &mut restore_source,
                history_header,
                ScreenKey::Primary,
                &mut decoded.screen,
                DecodeOptions { compress },
            )
            .unwrap();
            assert_eq!(
                source_screen.pages.total_pages(),
                decoded.screen.pages.total_pages()
            );

            let active = decoded.screen.pages.get_top_left(PointTag::Active).node;
            let mut history_pages = 0usize;
            let mut current = decoded.screen.pages.first();
            while let Some(node) = current {
                if node == active {
                    break;
                }
                history_pages += 1;
                let expected = if compress {
                    pagelist::Storage::Compressed
                } else {
                    pagelist::Storage::Resident
                };
                assert_eq!(expected, decoded.screen.pages.node(node).storage());
                current = decoded.screen.pages.node(node).next();
            }
            assert!(history_pages >= 3);
            // Re-encoding multiple cold pages must preserve both their bytes
            // and residency when the decompression buffer is reused.
            let mut roundtrip = Vec::new();
            let mut writer = record::Writer::new(&mut roundtrip);
            snapshot_screen::encode(&mut decoded.screen, ScreenKey::Primary, &mut writer).unwrap();
            encode(&mut decoded.screen, ScreenKey::Primary, &mut writer, None).unwrap();
            assert_eq!(roundtrip, destination);
            let mut current = Some(active);
            while let Some(node) = current {
                assert_eq!(
                    pagelist::Storage::Resident,
                    decoded.screen.pages.node(node).storage()
                );
                current = decoded.screen.pages.node(node).next();
            }
            assert_eq!(
                if compress { history_pages } else { 0 },
                decoded.screen.pages.memory_stats().compressed_pages
            );

            let actual = decoded.screen.dump_string_all(PointTag::Screen, false);
            assert_eq!(expected, actual);
        }
    }

    #[test]
    fn history_encodes_and_restores_an_empty_sequence() {
        let mut screen = Screen::init(screen::Options {
            cols: 2,
            rows: 2,
            max_scrollback_bytes: None,
            max_scrollback_lines: None,
        })
        .unwrap();
        let mut destination = Vec::new();
        let mut stream = record::Writer::new(&mut destination);
        encode(&mut screen, ScreenKey::Primary, &mut stream, None).unwrap();
        drop(stream);

        let mut inspect = record::Reader::new(&destination);
        let _header = inspect.next_header().unwrap();
        let mut payload = io::Reader::new(inspect.payload());
        let manifest = Header::decode(&mut payload).unwrap();
        assert_eq!(0, manifest.page_count);

        let initial_first = screen.pages.get_top_left(PointTag::Screen).node;
        let mut source = record::Reader::new(&destination);
        let header = source.next_header().unwrap();
        decode(
            &mut source,
            header,
            ScreenKey::Primary,
            &mut screen,
            DecodeOptions { compress: true },
        )
        .unwrap();
        assert_eq!(0, screen.pages.memory_stats().compressed_pages);
        assert_eq!(
            initial_first,
            screen.pages.get_top_left(PointTag::Screen).node
        );
    }

    #[test]
    fn history_rejects_invalid_routing_and_incomplete_sequences() {
        let mut screen = Screen::init(screen::Options {
            cols: 2,
            rows: 2,
            max_scrollback_bytes: None,
            max_scrollback_lines: None,
        })
        .unwrap();

        let cases = [
            (
                Header {
                    key: ScreenKey::Alternate,
                    page_count: 0,
                },
                Error::UnexpectedScreenKey,
            ),
            (
                Header {
                    key: ScreenKey::Primary,
                    page_count: 1,
                },
                Error::EndOfStream,
            ),
        ];
        for (header, expected) in cases {
            let mut destination = Vec::new();
            let mut stream = record::Writer::new(&mut destination);
            let payload = stream.begin(Tag::HISTORY);
            header.encode(payload);
            stream.finish().unwrap();
            drop(stream);

            let mut source = record::Reader::new(&destination);
            let record_header = source.next_header().unwrap();
            assert_eq!(
                Err(expected),
                decode(
                    &mut source,
                    record_header,
                    ScreenKey::Primary,
                    &mut screen,
                    DecodeOptions::default()
                )
            );
        }
    }
}
