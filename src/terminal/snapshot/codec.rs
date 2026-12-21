//! Complete terminal snapshot encoding and restoration.
//!
//! This is a port of `src/terminal/snapshot/snapshot.zig`.
//!
//! Encoding validates the continuation first, then writes the envelope,
//! terminal-wide state, every screen and its pages, Kitty graphics storage, the
//! continuation, READY, image payloads, history, and FINISH.
//!
//! Decoding is incremental so a terminal becomes usable at READY:
//! [`Decoder::ready`] restores renderable state, and each [`Decoder::next`]
//! call applies one history page or one image payload.

use super::checkpoint::{self, Kind as CheckpointKind};
use super::continuation;
use super::envelope;
use super::history;
use super::kitty;
use super::page;
use super::record::{self, Header, Tag};
use super::screen;
use super::terminal;
use super::{Error, Result, ScreenKey};
use crate::terminal::terminal::Terminal;

pub use super::continuation::Value as Continuation;

/// Options for encoding one complete snapshot.
#[derive(Debug, Clone, Default)]
pub struct EncodeOptions {
    /// Canonical unfinished stream state at the snapshot cut.
    pub continuation: Continuation,
}

/// Options for restoring one complete snapshot.
#[derive(Debug, Clone, Default)]
pub struct DecodeOptions {
    /// Largest non-ground continuation the decoder may return.
    pub max_continuation_bytes: usize,

    /// Compress each history page as soon as it is restored.
    pub compress_history: bool,

    /// Kitty image storage limit for each restored screen, in bytes.
    ///
    /// `None` keeps the default limit of a new screen. Zero disables Kitty
    /// graphics on the restored terminal.
    pub kitty_image_storage_limit: Option<usize>,
}

/// One decoded Terminal and the bytes needed to resume its stream.
pub struct Decoded {
    /// Present until [`Decoded::to_owned`] transfers it.
    pub terminal: Option<Terminal>,

    /// Replay state for the terminal's VT stream.
    pub continuation: Continuation,

    /// Advisory complete logical history extent for each declared screen.
    pub history_rows: [Option<u64>; 2],

    /// Kitty image counts and pending bytes for each screen.
    pub kitty: [kitty::Counts; 2],
}

impl Decoded {
    /// The advisory history extent for a screen key.
    pub const fn history_rows(&self, key: ScreenKey) -> Option<u64> {
        self.history_rows[key_index(key)]
    }

    /// The Kitty image counts for a screen key.
    pub const fn kitty(&self, key: ScreenKey) -> kitty::Counts {
        self.kitty[key_index(key)]
    }

    /// Transfer the Terminal while retaining the continuation for replay.
    ///
    /// # Panics
    ///
    /// Panics if called more than once.
    pub const fn to_owned(&mut self) -> Terminal {
        self.terminal.take().expect("terminal already transferred")
    }

    /// Release an untransferred Terminal. Owned values are dropped.
    pub fn deinit(self) {}
}

const fn key_index(key: ScreenKey) -> usize {
    match key {
        ScreenKey::Primary => 0,
        ScreenKey::Alternate => 1,
    }
}

/// Encode one complete terminal snapshot into `out`.
pub fn encode(out: &mut Vec<u8>, terminal: &mut Terminal, options: EncodeOptions) -> Result<()> {
    encode_split(out, terminal, options).map(|_| ())
}

/// Encode a complete snapshot and return the byte offset through READY.
///
/// Everything before the offset is the renderable terminal state; the bytes
/// after it are image payloads, scrollback history, and FINISH.
pub fn encode_split(
    out: &mut Vec<u8>,
    terminal: &mut Terminal,
    options: EncodeOptions,
) -> Result<usize> {
    encode_split_with(out, terminal, options, |_| {})
}

/// Like [`encode_split`], delivering a copy of the READY prefix before history
/// is encoded so a viewer can display it while history is still being built.
pub fn encode_split_with(
    out: &mut Vec<u8>,
    terminal: &mut Terminal,
    options: EncodeOptions,
    mut on_ready: impl FnMut(Vec<u8>),
) -> Result<usize> {
    // Continuation errors must not emit even the envelope.
    continuation::validate(&options.continuation)?;

    envelope::encode(out);

    let mut stream = record::Writer::new(out);
    terminal::encode(terminal, &mut stream)?;
    if let Some(id) = terminal.drag_source.id {
        stream.begin(Tag::DRAG_SOURCE).extend(id.to_le_bytes());
        stream.finish()?;
    }

    // Plan each screen's Kitty graphics before writing its records.
    let mut plans: [Option<kitty::Plan>; 2] = [None, None];
    for key in [ScreenKey::Primary, ScreenKey::Alternate] {
        let Some(screen) = terminal.screens.get(key) else {
            continue;
        };
        plans[key_index(key)] = kitty::Plan::init(screen, key);
    }

    for key in [ScreenKey::Primary, ScreenKey::Alternate] {
        let Some(screen) = terminal.screens.get_mut(key) else {
            continue;
        };
        screen::encode(screen, key, &mut stream)?;
        if let Some(plan) = &plans[key_index(key)] {
            plan.encode_storage(&mut stream)?;
        }
    }

    continuation::encode(&options.continuation, &mut stream)?;
    checkpoint::encode(CheckpointKind::Ready, &mut stream)?;
    let ready_len = stream.writer().len();
    on_ready(stream.writer()[..ready_len].to_vec());

    let active = terminal.screens.active_key();
    let other = match active {
        ScreenKey::Primary => ScreenKey::Alternate,
        ScreenKey::Alternate => ScreenKey::Primary,
    };

    if let Some(plan) = &plans[key_index(active)] {
        plan.encode_viewport_payloads(&mut stream)?;
    }

    for key in [ScreenKey::Primary, ScreenKey::Alternate] {
        let Some(screen) = terminal.screens.get_mut(key) else {
            continue;
        };
        history::encode(screen, key, &mut stream, plans[key_index(key)].as_mut())?;
    }

    if let Some(plan) = &plans[key_index(other)] {
        plan.encode_viewport_payloads(&mut stream)?;
    }
    if let Some(plan) = &plans[key_index(active)] {
        plan.encode_remaining_payloads(&mut stream)?;
    }
    if let Some(plan) = &plans[key_index(other)] {
        plan.encode_remaining_payloads(&mut stream)?;
    }

    checkpoint::encode(CheckpointKind::Finish, &mut stream)?;
    Ok(ready_len)
}

/// One record consumed by [`Decoder::next`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Progress {
    /// A history PAGE, together with its Kitty graphics placements.
    Page {
        /// The screen whose HISTORY contained the page.
        key: ScreenKey,
        /// Rows prepended, or zero when the page was consumed but dropped.
        rows: usize,
        /// PAGE records still to come in the same HISTORY.
        remaining: u32,
    },

    /// The pixels of a Kitty graphics image or animation frame.
    Image {
        /// The screen the image is on.
        key: ScreenKey,
        /// The image the pixels are for.
        image_id: u32,
        /// The frame number as the Kitty protocol counts it.
        frame: u32,
        /// Attached bytes, or zero when the pixels were dropped.
        bytes: usize,
    },
}

struct Sequence {
    key: ScreenKey,
    remaining: u32,
    apply: bool,
}

struct HistoryState {
    generations: [Option<usize>; 2],
    history_revisions: [u64; 2],
    routed: [bool; 2],
    pending: usize,
    current: Option<Sequence>,
    cols: u16,
    page_options: history::DecodeOptions,
    kitty_generations: [Option<u64>; 2],
    pending_header: Option<Header>,
    pending_error: Option<Error>,
}

enum State {
    Start,
    History(HistoryState),
    Finished,
    Failed,
}

/// Incrementally restore one snapshot.
pub struct Decoder<'a> {
    reader: record::Reader<'a>,
    base: usize,
    state: State,
}

impl<'a> Decoder<'a> {
    /// Create a decoder over one snapshot.
    pub const fn init(source: &'a [u8]) -> Self {
        Self {
            reader: record::Reader::new(source),
            base: 0,
            state: State::Start,
        }
    }

    /// The current byte offset in the source.
    pub const fn position(&self) -> usize {
        self.base + self.reader.position()
    }

    /// Decode through READY and return renderable state.
    pub fn ready(&mut self, options: DecodeOptions) -> Result<Decoded> {
        assert!(matches!(self.state, State::Start));
        self.ready_impl(options)
    }

    /// Decode one history page or image payload.
    ///
    /// Returns `Ok(None)` once FINISH is validated.
    pub fn next(&mut self, terminal: &mut Terminal) -> Result<Option<Progress>> {
        let State::History(state) = &mut self.state else {
            return match self.state {
                State::Start => Err(Error::DecoderNotReady),
                State::Failed => Err(Error::DecoderFailed),
                State::Finished => Ok(None),
                State::History(_) => unreachable!(),
            };
        };

        let result = state.next(&mut self.reader, terminal, false);
        match &result {
            Ok(None) => self.state = State::Finished,
            Err(_) => self.state = State::Failed,
            Ok(Some(_)) => {}
        }
        result
    }
}

impl HistoryState {
    fn from_terminal(terminal: &Terminal, options: DecodeOptions) -> Self {
        let mut generations = [None; 2];
        let mut history_revisions = [0; 2];
        let mut kitty_generations = [None; 2];
        let mut pending = 0;
        for key in [ScreenKey::Primary, ScreenKey::Alternate] {
            let Some(screen) = terminal.screens.get(key) else {
                continue;
            };
            generations[key_index(key)] = Some(terminal.screens.generation(key));
            history_revisions[key_index(key)] = screen.history_revision;
            kitty_generations[key_index(key)] = Some(screen.kitty_images.generation);
            pending += 1;
        }
        Self {
            generations,
            history_revisions,
            routed: [false; 2],
            pending,
            current: None,
            cols: terminal.cols,
            page_options: history::DecodeOptions {
                compress: options.compress_history,
            },
            kitty_generations,
            pending_header: None,
            pending_error: None,
        }
    }

    fn take_header(&mut self, reader: &mut record::Reader<'_>) -> Result<Header> {
        if let Some(err) = self.pending_error {
            return Err(err);
        }
        if let Some(header) = self.pending_header.take() {
            return Ok(header);
        }
        reader.next_header()
    }

    fn next(
        &mut self,
        reader: &mut record::Reader<'_>,
        terminal: &mut Terminal,
        complete_unit: bool,
    ) -> Result<Option<Progress>> {
        loop {
            let header = self.take_header(reader)?;
            let payload = reader.payload();

            if header.tag == Tag::KITTY_IMAGE_PAYLOAD {
                return self.next_payload(reader, terminal, header);
            }

            let page_info = if let Some(sequence) = &mut self.current {
                if sequence.remaining > 0 {
                    Some(sequence.key)
                } else {
                    self.current = None;
                    None
                }
            } else {
                None
            };
            if let Some(key) = page_info {
                return self.next_page(reader, terminal, key, header, payload, complete_unit);
            }

            if self.pending == 0 {
                checkpoint::decode(CheckpointKind::Finish, header, payload)?;
                return Ok(None);
            }

            self.pending -= 1;
            let manifest = history::Decoder::init(header, payload)?;
            let key = manifest.header.key;
            if self.generations[key_index(key)].is_none() {
                return Err(Error::UnexpectedHistoryKey);
            }
            if self.routed[key_index(key)] {
                return Err(Error::DuplicateHistory);
            }
            self.routed[key_index(key)] = true;
            self.current = Some(Sequence {
                key,
                remaining: manifest.header.page_count,
                apply: true,
            });
        }
    }

    fn next_payload(
        &self,
        reader: &mut record::Reader<'_>,
        terminal: &mut Terminal,
        header: Header,
    ) -> Result<Option<Progress>> {
        let key = {
            // The payload record's key is part of its fixed header. Decode it
            // once to route the target; `decode_payload` reads it again, which
            // keeps the public codec self-contained.
            let mut payload_reader = super::io::Reader::new(reader.payload());
            super::screen_key_from_code(payload_reader.read_int::<u16>()?)
                .ok_or(Error::UnexpectedKittyKey)?
        };
        if self.generations[key_index(key)].is_none() {
            return Err(Error::UnexpectedKittyKey);
        }

        let target = {
            let generation_matches = terminal.screens.generation(key)
                == self.generations[key_index(key)].unwrap_or(usize::MAX);
            match (
                terminal.screens.get_mut(key),
                self.kitty_generations[key_index(key)],
            ) {
                (Some(screen), Some(kitty_generation)) if generation_matches => {
                    Some((screen, kitty_generation))
                }
                _ => None,
            }
        };
        let payload = kitty::decode_payload(reader, header, target)?;
        Ok(Some(Progress::Image {
            key: payload.key,
            image_id: payload.image_id,
            frame: payload.frame,
            bytes: payload.bytes,
        }))
    }

    fn next_page(
        &mut self,
        reader: &mut record::Reader<'_>,
        terminal: &mut Terminal,
        key: ScreenKey,
        header: Header,
        payload: &[u8],
        complete_unit: bool,
    ) -> Result<Option<Progress>> {
        let sequence = self.current.as_mut().expect("current sequence");
        let destination_exists = sequence.apply
            && terminal.cols == self.cols
            && terminal.screens.generation(key)
                == self.generations[key_index(key)].unwrap_or(usize::MAX)
            && terminal.screens.get(key).is_some_and(|screen| {
                screen.history_revision == self.history_revisions[key_index(key)]
            });

        sequence.remaining -= 1;
        let rows = if destination_exists {
            let screen = terminal.screens.get_mut(key).expect("declared screen");
            match history::decode_page(reader, header, screen, self.page_options) {
                Ok(rows) => rows,
                Err(Error::MaxSizeExceeded | Error::MaxLinesExceeded) => {
                    sequence.apply = false;
                    0
                }
                Err(err) => return Err(err),
            }
        } else {
            sequence.apply = false;
            page::discard(header, payload)?;
            0
        };

        let progress = Progress::Page {
            key,
            rows,
            remaining: sequence.remaining,
        };

        if complete_unit && reader.position() == reader.source().len() {
            return Ok(Some(progress));
        }

        let following = match reader.next_header() {
            Ok(header) => header,
            Err(err) => {
                self.pending_error = Some(err);
                return Ok(Some(progress));
            }
        };
        if following.tag == Tag::KITTY_IMAGE_PAGE_PLACEMENTS {
            let target = if rows > 0 {
                terminal
                    .screens
                    .get_mut(key)
                    .map(|screen| kitty::PageTarget {
                        page: screen.pages.first().expect("restored page"),
                        ready_generation: self.kitty_generations[key_index(key)].unwrap_or(0),
                        screen,
                    })
            } else {
                None
            };
            kitty::decode_page_placements(reader, following, key, target)?;
        } else {
            self.pending_header = Some(following);
        }
        Ok(Some(progress))
    }
}

/// Errors possible while restoring a snapshot that must end at end-of-input.
pub type DecodeExactError = Error;

/// Restore one complete snapshot into a native Terminal and continuation.
pub fn decode(source: &[u8], options: DecodeOptions) -> Result<Decoded> {
    decode_impl(source, options, false)
}

/// Restore one snapshot and require FINISH to be followed by end-of-input.
pub fn decode_exact(source: &[u8], options: DecodeOptions) -> Result<Decoded> {
    decode_impl(source, options, true)
}

/// Apply the bytes after READY to a terminal restored with [`Decoder::ready`].
///
/// The source must end at FINISH with no trailing bytes.
pub fn decode_history(
    source: &[u8],
    terminal: &mut Terminal,
    options: DecodeOptions,
) -> Result<()> {
    let mut decoder = HistoryDecoder::new(source, terminal, options);
    while decoder.next(terminal)?.is_some() {}
    Ok(())
}

/// Restore the portion of a snapshot after READY, one page or image at a time.
pub(crate) struct HistoryDecoder<'a> {
    reader: record::Reader<'a>,
    state: HistoryState,
}

impl<'a> HistoryDecoder<'a> {
    pub(crate) fn new(source: &'a [u8], terminal: &Terminal, options: DecodeOptions) -> Self {
        Self {
            reader: record::Reader::new(source),
            state: HistoryState::from_terminal(terminal, options),
        }
    }

    pub(crate) fn next(&mut self, terminal: &mut Terminal) -> Result<Option<Progress>> {
        let progress = self.state.next(&mut self.reader, terminal, false)?;
        if progress.is_none() && self.reader.position() != self.reader.source().len() {
            return Err(Error::TrailingData);
        }
        Ok(progress)
    }
}

/// Applies complete units read by the streaming history reader. The state
/// refers to the terminal at READY, regardless of when any unit arrives.
pub(crate) struct HistoryStreamDecoder(HistoryState);

impl HistoryStreamDecoder {
    pub(crate) fn new(terminal: &Terminal, options: DecodeOptions) -> Self {
        Self(HistoryState::from_terminal(terminal, options))
    }

    pub(crate) fn apply(&mut self, bytes: &[u8], terminal: &mut Terminal) -> Result<bool> {
        let mut reader = record::Reader::new(bytes);
        let progress = self.0.next(&mut reader, terminal, true)?;
        if reader.position() != bytes.len() || self.0.pending_header.is_some() {
            return Err(Error::TrailingData);
        }
        Ok(progress.is_some())
    }
}

fn decode_impl(source: &[u8], options: DecodeOptions, exact: bool) -> Result<Decoded> {
    let mut decoder = Decoder::init(source);
    let mut decoded = decoder.ready_impl(options)?;
    {
        let terminal = decoded.terminal.as_mut().expect("terminal present");
        while decoder.next(terminal)?.is_some() {}
    }
    if exact && decoder.position() != source.len() {
        return Err(Error::TrailingData);
    }
    Ok(decoded)
}

impl<'a> Decoder<'a> {
    fn ready_impl(&mut self, options: DecodeOptions) -> Result<Decoded> {
        let mut envelope_reader = super::io::Reader::new(self.reader.source());
        envelope::decode(&mut envelope_reader)?;
        // Re-create the record reader after the envelope.
        let after_envelope = &self.reader.source()[envelope::ENCODED_LEN..];
        self.reader = record::Reader::new(after_envelope);
        self.base = envelope::ENCODED_LEN;
        self.state = State::Failed;

        let terminal_header = self.reader.next_header()?;
        let mut result = terminal::decode(terminal_header, self.reader.payload())?;

        let screen_count = usize::from(
            result.screens.get(ScreenKey::Primary).is_some() as u8
                + result.screens.get(ScreenKey::Alternate).is_some() as u8,
        );
        let screen_options = crate::terminal::screen::Options {
            cols: result.cols,
            rows: result.rows,
            max_scrollback_bytes: None,
            max_scrollback_lines: None,
        };

        let mut routed = [false; 2];
        let mut history_rows = [None; 2];
        let mut header = self.reader.next_header()?;
        if header.tag == Tag::DRAG_SOURCE {
            let bytes = self
                .reader
                .payload()
                .try_into()
                .map_err(|_| Error::PayloadNotExhausted)?;
            result.drag_source.id = Some(u32::from_le_bytes(bytes));
            header = self.reader.next_header()?;
        }
        for _ in 0..screen_count {
            let decoded = screen::decode(&mut self.reader, header, screen_options)?;
            let key = decoded.key;
            if result.screens.get(key).is_none() {
                return Err(Error::UnexpectedScreenKey);
            }
            if routed[key_index(key)] {
                return Err(Error::DuplicateScreen);
            }
            routed[key_index(key)] = true;
            history_rows[key_index(key)] = Some(decoded.history_rows);

            let slot = result.screens.get_mut(key).expect("declared screen");
            *slot = decoded.screen;
            if let Some(limit) = options.kitty_image_storage_limit {
                slot.set_kitty_image_limit(limit);
            }

            header = self.reader.next_header()?;
            if header.tag == Tag::KITTY_IMAGE_STORAGE {
                let slot = result.screens.get_mut(key).expect("declared screen");
                kitty::decode_storage(&mut self.reader, header, key, slot)?;
                if let Some(limit) = options.kitty_image_storage_limit {
                    slot.set_kitty_image_limit(limit);
                }
                header = self.reader.next_header()?;
            }
        }

        let decoded_continuation =
            continuation::decode(&mut self.reader, header, options.max_continuation_bytes)?;
        let header = self.reader.next_header()?;
        checkpoint::decode(CheckpointKind::Ready, header, self.reader.payload())?;

        let mut generations = [None; 2];
        let mut kitty_generations = [None; 2];
        let mut kitty_counts = [kitty::Counts::default(); 2];
        for key in [ScreenKey::Primary, ScreenKey::Alternate] {
            let Some(screen) = result.screens.get(key) else {
                continue;
            };
            generations[key_index(key)] = Some(result.screens.generation(key));
            kitty_generations[key_index(key)] = Some(screen.kitty_images.generation);
            kitty_counts[key_index(key)] = kitty::Counts::init(&screen.kitty_images);
        }

        self.state = State::History(HistoryState {
            history_revisions: [0; 2],
            generations,
            routed: [false; 2],
            pending: screen_count,
            current: None,
            cols: result.cols,
            page_options: history::DecodeOptions {
                compress: options.compress_history,
            },
            kitty_generations,
            pending_header: None,
            pending_error: None,
        });

        Ok(Decoded {
            terminal: Some(result),
            continuation: decoded_continuation,
            history_rows,
            kitty: kitty_counts,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::csi;
    use crate::terminal::kitty::graphics_image::Image;
    use crate::terminal::kitty::graphics_storage::{ImageStorage, Location, Placement};
    use crate::terminal::pagelist::{self, Builder, Pin};
    use crate::terminal::point::{Coordinate, Point, Tag as PointTag};
    use crate::terminal::screen::{self, Cursor, Screen};
    use crate::terminal::snapshot::checkpoint;
    use crate::terminal::snapshot::envelope;
    use crate::terminal::snapshot::fixture;
    use crate::terminal::snapshot::history;
    use crate::terminal::snapshot::page;
    use crate::terminal::snapshot::screen as snapshot_screen;
    use crate::terminal::snapshot::terminal as snapshot_terminal;
    use crate::terminal::stream;
    use crate::terminal::stream_terminal;
    use crate::terminal::terminal::Options as TerminalOptions;

    fn test_terminal(cols: u16, rows: u16) -> Terminal {
        Terminal::init(TerminalOptions {
            cols,
            rows,
            max_scrollback_bytes: None,
            max_scrollback_lines: None,
            ..TerminalOptions::default()
        })
        .unwrap()
    }

    fn test_encode_options() -> EncodeOptions {
        EncodeOptions {
            continuation: Continuation::Ground,
        }
    }

    fn test_decode_options() -> DecodeOptions {
        DecodeOptions {
            max_continuation_bytes: 1024,
            ..DecodeOptions::default()
        }
    }

    fn encode_terminal(terminal: &mut Terminal, options: EncodeOptions) -> Vec<u8> {
        let mut out = Vec::new();
        encode(&mut out, terminal, options).unwrap();
        out
    }

    fn decode_bytes(bytes: &[u8], options: DecodeOptions) -> Decoded {
        decode(bytes, options).unwrap()
    }

    #[test]
    #[ignore = "release snapshot benchmark"]
    fn benchmark_snapshot_roundtrip() {
        use std::time::Instant;
        for styled in [false, true] {
            let mut t = test_terminal(120, 40);
            if styled {
                t.set_attribute(crate::terminal::sgr::Attribute::Bold)
                    .unwrap();
            }
            for i in 0..40_000 {
                t.print_slice_ascii(&[b'a' + (i % 26) as u8; 116]).unwrap();
                t.carriage_return();
                t.linefeed().unwrap();
            }
            let options = DecodeOptions {
                compress_history: true,
                ..test_decode_options()
            };
            let seed = encode_terminal(&mut t, test_encode_options());
            drop(t);
            let mut cold = decode_bytes(&seed, options.clone()).to_owned();
            let mut enc = Vec::new();
            let mut dec = Vec::new();
            for _ in 0..11 {
                let start = Instant::now();
                let bytes = encode_terminal(&mut cold, test_encode_options());
                enc.push(start.elapsed());
                let start = Instant::now();
                let restored = decode_bytes(&bytes, options.clone());
                dec.push(start.elapsed());
                std::hint::black_box(restored);
            }
            enc.sort();
            dec.sort();
            eprintln!(
                "styled={styled} bytes={} checksum={:x} encode={:?} decode={:?}",
                seed.len(),
                record::Crc32c::hash(&seed),
                enc[5],
                dec[5]
            );
        }
    }

    type PageSpec = (u16, u16, Option<(u32, u32, char)>);

    fn replacement_screen(
        cols: u16,
        rows: u16,
        pages: &[PageSpec],
        active_rows: u16,
        active_mark: char,
    ) -> Screen {
        let mut builder = Builder::init(pagelist::Options {
            cols,
            rows,
            max_size: None,
            max_lines: None,
        })
        .unwrap();
        for &(page_cols, page_rows, mark) in pages {
            let node = builder
                .allocate_page(crate::terminal::page::Capacity {
                    cols: page_cols,
                    rows: page_rows,
                    ..Default::default()
                })
                .unwrap();
            let page = builder.page(node);
            page.size.cols = page_cols;
            page.size.rows = page_rows;
            if let Some((x, y, cp)) = mark {
                unsafe {
                    (*page.get_row_and_cell(x as usize, y as usize).cell)
                        .set_codepoint(u32::from(cp));
                }
            }
        }
        let active_node = builder
            .allocate_page(crate::terminal::page::Capacity {
                cols: 2,
                rows: active_rows,
                ..Default::default()
            })
            .unwrap();
        {
            let page = builder.page(active_node);
            page.size.cols = 2;
            page.size.rows = active_rows;
            unsafe {
                (*page.get_row_and_cell(0, 0).cell).set_codepoint(u32::from(active_mark));
            }
        }
        let mut pages = builder.finish().unwrap();
        let top = pages.get_top_left(PointTag::Active);
        let pin = pages.track_pin(Pin::at(top.node, top.x, top.y));
        let mut cursor = Cursor::new(pin);
        cursor.x = top.x;
        cursor.y = top.y;
        let mut screen = Screen {
            history_revision: 0,
            pages,
            no_scrollback: false,
            cursor,
            saved_cursor: None,
            selection: None,
            charset: Default::default(),
            protected_mode: crate::terminal::ansi::ProtectedMode::Off,
            kitty_keyboard: Default::default(),
            kitty_images: ImageStorage::default(),
            semantic_prompt: screen::SemanticPrompt::DISABLED,
            dirty: Default::default(),
        };
        screen
            .kitty_images
            .set_limit(&mut screen.pages, screen::DEFAULT_KITTY_IMAGE_STORAGE_LIMIT);
        screen
    }

    fn test_history_terminal(history_pages: u8) -> Terminal {
        let mut terminal = test_terminal(2, 3);
        let mut marks = Vec::new();
        for index in 0..history_pages {
            let cp = char::from(b'A' + index);
            let mut replaced = replacement_screen(
                2,
                3,
                &[(2, 2, Some((0, 0, cp)))],
                if index + 1 == history_pages { 3 } else { 2 },
                char::from(b'A' + index + 1),
            );
            replaced.pages.deinit();
        }
        // Build the full replacement once: every historical page plus the
        // active page.
        let mut builder = Builder::init(pagelist::Options {
            cols: 2,
            rows: 3,
            max_size: None,
            max_lines: None,
        })
        .unwrap();
        for index in 0..history_pages {
            let node = builder
                .allocate_page(crate::terminal::page::Capacity {
                    cols: 2,
                    rows: 2,
                    ..Default::default()
                })
                .unwrap();
            let page = builder.page(node);
            page.size.cols = 2;
            page.size.rows = 2;
            unsafe {
                (*page.get_row_and_cell(0, 0).cell)
                    .set_codepoint(u32::from(b'A') + u32::from(index));
            }
            marks.push(index);
        }
        let active_node = builder
            .allocate_page(crate::terminal::page::Capacity {
                cols: 2,
                rows: 3,
                ..Default::default()
            })
            .unwrap();
        {
            let page = builder.page(active_node);
            page.size.cols = 2;
            page.size.rows = 3;
            unsafe {
                (*page.get_row_and_cell(0, 0).cell)
                    .set_codepoint(u32::from(b'A') + u32::from(history_pages));
            }
        }
        let mut pages = builder.finish().unwrap();
        let top = pages.get_top_left(PointTag::Active);
        let pin = pages.track_pin(Pin::at(top.node, top.x, top.y));
        let mut cursor = Cursor::new(pin);
        cursor.x = top.x;
        cursor.y = top.y;
        let replacement = Screen {
            history_revision: 0,
            pages,
            no_scrollback: false,
            cursor,
            saved_cursor: None,
            selection: None,
            charset: Default::default(),
            protected_mode: crate::terminal::ansi::ProtectedMode::Off,
            kitty_keyboard: Default::default(),
            kitty_images: ImageStorage::default(),
            semantic_prompt: screen::SemanticPrompt::DISABLED,
            dirty: Default::default(),
        };
        let primary = terminal.screens.get_mut(ScreenKey::Primary).unwrap();
        let old = std::mem::replace(primary, replacement);
        old.deinit();
        let _ = marks;
        terminal
    }

    fn top_left_codepoint(screen: &mut Screen) -> u32 {
        let id = screen.pages.get_top_left(PointTag::Screen).node;
        let page = screen.pages.page(id);
        unsafe { (*page.get_row_and_cell(0, 0).cell).codepoint() }
    }

    #[test]
    fn complete_snapshot_round_trip_with_history_and_alternate_screen() {
        let mut terminal = test_terminal(2, 3);
        terminal.width_px = 800;
        terminal.height_px = 600;
        terminal
            .colors
            .palette
            .set(7, crate::terminal::color::RGB::new(1, 2, 3));
        terminal
            .modes
            .values
            .set(crate::terminal::modes::Mode::BracketedPaste, true);
        terminal.set_pwd(b"file:///tmp/snapshot");
        terminal.set_title(b"complete snapshot");

        let replacement = replacement_screen(
            2,
            3,
            &[(2, 2, Some((0, 0, 'A'))), (2, 2, Some((0, 0, 'B')))],
            3,
            'C',
        );
        {
            let primary = terminal.screens.get_mut(ScreenKey::Primary).unwrap();
            let old = std::mem::replace(primary, replacement);
            old.deinit();
            let page = primary
                .pages
                .page(primary.pages.get_top_left(PointTag::Active).node);
            unsafe {
                (*page.get_row_and_cell(0, 1).cell).set_codepoint(u32::from('D'));
                (*page.get_row_and_cell(0, 2).cell).set_codepoint(u32::from('E'));
            }
        }
        terminal.switch_screen(ScreenKey::Alternate);
        terminal.print_string(b"alternate").unwrap();

        let encoded = encode_terminal(&mut terminal, test_encode_options());
        let reference = fixture::parse(include_str!("testdata/complete-v1.hex"));
        fixture::expect_equal("complete-v1.hex", &reference, &encoded);

        let mut restored = decode_bytes(&reference, test_decode_options());
        {
            let restored_terminal = restored.terminal.as_mut().unwrap();
            assert_eq!(ScreenKey::Alternate, restored_terminal.screens.active_key());
            assert_eq!(
                Some(&b"file:///tmp/snapshot"[..]),
                restored_terminal.get_pwd()
            );
            assert_eq!(
                Some(&b"complete snapshot"[..]),
                restored_terminal.get_title()
            );
        }

        let mut restored_terminal = restored.to_owned();
        let reencoded = encode_terminal(&mut restored_terminal, test_encode_options());
        assert_eq!(reference, reencoded);
    }

    #[test]
    fn complete_snapshot_restores_a_canonical_stream_continuation() {
        let mut source_terminal = test_terminal(8, 2);
        let mut source_stream = stream_terminal::Stream::new(stream::Options {
            // SAFETY: `source_terminal` lives until `source_stream` is dropped.
            handler: unsafe { stream_terminal::Handler::new(&mut source_terminal) },
            allocator: true,
            continuation_max_bytes: Some(1024),
            osc_unknown_max_bytes: 0,
        });
        source_stream.next_slice(b"A\x1b[31");
        let mut exported = Vec::new();
        source_stream.write_continuation(&mut exported).unwrap();
        assert_eq!(b"\x1b[31", &exported[..]);

        let encoded = encode_terminal(
            &mut source_terminal,
            EncodeOptions {
                continuation: Continuation::Bytes(exported.clone()),
            },
        );
        let mut decoded = decode_bytes(
            &encoded,
            DecodeOptions {
                max_continuation_bytes: 1024,
                ..DecodeOptions::default()
            },
        );
        assert_eq!(Continuation::Bytes(exported.clone()), decoded.continuation);
        let mut restored_terminal = decoded.to_owned();
        let mut restored_stream = stream_terminal::Stream::new(stream::Options {
            // SAFETY: `restored_terminal` lives until the stream is dropped.
            handler: unsafe { stream_terminal::Handler::new(&mut restored_terminal) },
            allocator: true,
            continuation_max_bytes: Some(1024),
            osc_unknown_max_bytes: 0,
        });
        restored_stream.next_slice(decoded.continuation.bytes());
        let mut reexported = Vec::new();
        restored_stream.write_continuation(&mut reexported).unwrap();
        assert_eq!(exported, reexported);

        // `encode_terminal` borrowed the source terminal mutably above, so
        // rebind before resuming the stream.
        source_stream.next_slice_with(b"mB", &mut source_terminal);
        restored_stream.next(b'm');
        restored_stream.next(b'B');
        assert_eq!(
            source_terminal.plain_string(),
            restored_terminal.plain_string()
        );
        assert_eq!(
            source_terminal.screens.active().cursor.style_id,
            restored_terminal.screens.active().cursor.style_id
        );
    }

    #[test]
    fn complete_snapshot_validates_continuation_before_writing() {
        let mut terminal = test_terminal(2, 1);
        let mut destination = b"prefix".to_vec();
        assert_eq!(
            Err(Error::NoPendingState),
            encode(
                &mut destination,
                &mut terminal,
                EncodeOptions {
                    continuation: Continuation::Bytes(b"\x1b[31m".to_vec()),
                }
            )
        );
        assert_eq!(b"prefix", &destination[..]);

        let encoded = encode_terminal(
            &mut terminal,
            EncodeOptions {
                continuation: Continuation::Bytes(b"\x1b[31".to_vec()),
            },
        );
        let decoded = decode_bytes(&encoded, test_decode_options());
        assert_eq!(
            Continuation::Bytes(b"\x1b[31".to_vec()),
            decoded.continuation
        );
    }

    #[test]
    fn complete_snapshot_waits_for_continuation_tracking_recovery() {
        let mut terminal = test_terminal(2, 1);
        let mut stream = stream_terminal::Stream::new(stream::Options {
            // SAFETY: `terminal` lives until the stream is dropped.
            handler: unsafe { stream_terminal::Handler::new(&mut terminal) },
            allocator: true,
            continuation_max_bytes: Some(4),
            osc_unknown_max_bytes: 0,
        });
        stream.next_slice(b"\x1b[123");
        let mut unavailable = Vec::new();
        assert!(stream.write_continuation(&mut unavailable).is_err());

        stream.next_slice(b"\x1b[");
        let mut recovered = Vec::new();
        stream.write_continuation(&mut recovered).unwrap();
        assert_eq!(b"\x1b[", &recovered[..]);
        encode(
            &mut Vec::new(),
            &mut terminal,
            EncodeOptions {
                continuation: Continuation::Bytes(recovered),
            },
        )
        .unwrap();
    }

    #[test]
    fn complete_snapshot_preserves_every_supported_continuation_cut() {
        let corpora: &[&[u8]] = &[
            b"plain \xF0\x9F\x98\x84 utf8",
            b"bad \xE0\xA0\xF0\x9F\x98\x84 utf8",
            b"\x1b[1\x07;2mstyled\x1b[0m",
            b"\x1b]2;window title\x1b\\text",
            b"\x1bP$qm\x1b\\text",
            b"\x1b_Ga=q;payload\x1b\\text",
            b"\x1b_25a1;s\x1b\\text",
            b"\x1b]2;first\x1b\\\x1b_Gsecond",
            b"\x1b[12\x9D2;title\x1b\\text",
            b"\x1b_hello\x9b31mtext",
            b"\x1b_Ga=q\x90$qm\x1b\\text",
            b"\x1b_hello\x9d2;title\x07text",
            b"\x1b[12\x18text\x1b[1\x1Atext",
        ];

        for corpus in corpora {
            for cut in 0..=corpus.len() {
                let mut source_terminal = test_terminal(20, 4);
                let mut source_stream = stream_terminal::Stream::new(stream::Options {
                    // SAFETY: `source_terminal` lives until the stream is dropped.
                    handler: unsafe { stream_terminal::Handler::new(&mut source_terminal) },
                    allocator: true,
                    continuation_max_bytes: Some(4096),
                    osc_unknown_max_bytes: 0,
                });
                source_stream.next_slice(&corpus[..cut]);
                let mut cut_bytes = Vec::new();
                source_stream.write_continuation(&mut cut_bytes).unwrap();
                let cut_continuation = if cut_bytes.is_empty() {
                    Continuation::Ground
                } else {
                    Continuation::Bytes(cut_bytes.clone())
                };

                let encoded = encode_terminal(
                    &mut source_terminal,
                    EncodeOptions {
                        continuation: cut_continuation,
                    },
                );
                let mut decoded = decode_bytes(
                    &encoded,
                    DecodeOptions {
                        max_continuation_bytes: 4096,
                        ..DecodeOptions::default()
                    },
                );
                let mut restored_terminal = decoded.to_owned();
                let mut restored_stream = stream_terminal::Stream::new(stream::Options {
                    // SAFETY: `restored_terminal` lives until the stream is dropped.
                    handler: unsafe { stream_terminal::Handler::new(&mut restored_terminal) },
                    allocator: true,
                    continuation_max_bytes: Some(4096),
                    osc_unknown_max_bytes: 0,
                });
                if let Continuation::Bytes(bytes) = &decoded.continuation {
                    restored_stream.next_slice(bytes);
                }
                let mut reexport = Vec::new();
                restored_stream.write_continuation(&mut reexport).unwrap();
                assert_eq!(cut_bytes, reexport);

                source_stream.next_slice(&corpus[cut..]);
                let mut offset = cut;
                let mut partition = cut.wrapping_add(corpus.len()).wrapping_add(1);
                while offset < corpus.len() {
                    partition = partition
                        .wrapping_mul(1_664_525)
                        .wrapping_add(1_013_904_223);
                    let len = (1 + partition % 7).min(corpus.len() - offset);
                    restored_stream.next_slice(&corpus[offset..offset + len]);
                    offset += len;
                }
                assert_eq!(
                    source_terminal.plain_string(),
                    restored_terminal.plain_string()
                );
            }
        }
    }

    #[test]
    fn complete_snapshot_encoding_streams_from_the_current_position() {
        let mut terminal = test_terminal(2, 1);
        let mut destination = b"prefix".to_vec();
        encode(&mut destination, &mut terminal, test_encode_options()).unwrap();
        assert_eq!(b"prefix", &destination[..6]);
        let mut appended = decode_bytes(&destination[6..], test_decode_options());
        let _ = appended.to_owned();

        terminal.colors.palette.current[7] = crate::terminal::color::RGB::new(1, 2, 3);
        let mut failed = b"prefix".to_vec();
        assert_eq!(
            Err(Error::InvalidPalette),
            encode(&mut failed, &mut terminal, test_encode_options())
        );
        let mut expected_envelope = Vec::new();
        envelope::encode(&mut expected_envelope);
        assert_eq!(&expected_envelope[..], &failed[6..]);
    }

    #[test]
    fn complete_snapshot_rejects_ordering_and_invalid_markers() {
        let mut terminal = test_terminal(2, 1);

        // Old order: SCREEN then READY without CONTINUATION.
        let mut old_order = Vec::new();
        envelope::encode(&mut old_order);
        let mut stream = record::Writer::new(&mut old_order);
        snapshot_terminal::encode(&terminal, &mut stream).unwrap();
        {
            let primary = terminal.screens.get_mut(ScreenKey::Primary).unwrap();
            snapshot_screen::encode(primary, ScreenKey::Primary, &mut stream).unwrap();
        }
        checkpoint::encode(CheckpointKind::Ready, &mut stream).unwrap();
        drop(stream);
        assert_eq!(
            Err(Error::UnexpectedRecordTag),
            decode(&old_order, test_decode_options()).map(|_| ())
        );

        // Duplicate CONTINUATION is rejected where READY is required.
        let mut duplicate = Vec::new();
        envelope::encode(&mut duplicate);
        let mut stream = record::Writer::new(&mut duplicate);
        snapshot_terminal::encode(&terminal, &mut stream).unwrap();
        {
            let primary = terminal.screens.get_mut(ScreenKey::Primary).unwrap();
            snapshot_screen::encode(primary, ScreenKey::Primary, &mut stream).unwrap();
        }
        super::continuation::encode(&Continuation::Ground, &mut stream).unwrap();
        super::continuation::encode(&Continuation::Ground, &mut stream).unwrap();
        drop(stream);
        assert_eq!(
            Err(Error::UnexpectedRecordTag),
            decode(&duplicate, test_decode_options()).map(|_| ())
        );

        // Unknown SCREEN key.
        let mut undeclared = Vec::new();
        envelope::encode(&mut undeclared);
        let mut stream = record::Writer::new(&mut undeclared);
        snapshot_terminal::encode(&terminal, &mut stream).unwrap();
        {
            let primary = terminal.screens.get_mut(ScreenKey::Primary).unwrap();
            snapshot_screen::encode(primary, ScreenKey::Alternate, &mut stream).unwrap();
        }
        drop(stream);
        assert_eq!(
            Err(Error::UnexpectedScreenKey),
            decode(&undeclared, test_decode_options()).map(|_| ())
        );

        // Duplicate SCREEN key.
        terminal.switch_screen(ScreenKey::Alternate);
        let mut duplicate_screen = Vec::new();
        envelope::encode(&mut duplicate_screen);
        let mut stream = record::Writer::new(&mut duplicate_screen);
        snapshot_terminal::encode(&terminal, &mut stream).unwrap();
        {
            let primary = terminal.screens.get_mut(ScreenKey::Primary).unwrap();
            snapshot_screen::encode(primary, ScreenKey::Primary, &mut stream).unwrap();
            snapshot_screen::encode(primary, ScreenKey::Primary, &mut stream).unwrap();
        }
        drop(stream);
        assert_eq!(
            Err(Error::DuplicateScreen),
            decode(&duplicate_screen, test_decode_options()).map(|_| ())
        );
    }

    #[test]
    fn complete_snapshot_skips_unknown_records_in_every_position() {
        let reference = fixture::parse(include_str!("testdata/complete-v1.hex"));
        let mut with_unknown = Vec::new();
        with_unknown.extend_from_slice(&reference[..envelope::ENCODED_LEN]);
        let mut unknown_offsets = Vec::new();
        let mut offset = envelope::ENCODED_LEN;
        let mut itinerary = 0usize;
        while offset < reference.len() {
            let len = u32::from_le_bytes(reference[offset + 2..offset + 6].try_into().unwrap());
            let end = offset + record::Header::LEN + len as usize;
            unknown_offsets.push(with_unknown.len());
            let payload: [u8; 8] = std::array::from_fn(|index| index as u8);
            record::test_write_raw(
                &mut with_unknown,
                0x4000 + itinerary as u16,
                &payload[..itinerary % payload.len()],
            )
            .unwrap();
            with_unknown.extend_from_slice(&reference[offset..end]);
            offset = end;
            itinerary += 1;
        }

        let mut decoded = decode_exact(&with_unknown, test_decode_options()).unwrap();
        let mut reencoded = Vec::new();
        encode(
            &mut reencoded,
            decoded.terminal.as_mut().unwrap(),
            test_encode_options(),
        )
        .unwrap();
        assert_eq!(reference, reencoded);

        for offset in unknown_offsets {
            let mut corrupted = with_unknown.clone();
            let len = u32::from_le_bytes(corrupted[offset + 2..offset + 6].try_into().unwrap());
            corrupted[if len > 0 {
                offset + record::Header::LEN
            } else {
                offset
            }] ^= 1;
            assert_eq!(
                Err(Error::InvalidChecksum),
                decode(&corrupted, test_decode_options()).map(|_| ())
            );
        }
    }

    #[test]
    fn complete_snapshot_leaves_continuation_bytes_unread() {
        let mut terminal = test_terminal(2, 1);
        let mut encoded = encode_terminal(&mut terminal, test_encode_options());
        let snapshot_len = encoded.len();
        encoded.extend_from_slice(b"pty");

        let mut decoder = Decoder::init(&encoded);
        let mut decoded = decoder.ready(test_decode_options()).unwrap();
        {
            let restored = decoded.terminal.as_mut().unwrap();
            while decoder.next(restored).unwrap().is_some() {}
        }
        assert_eq!(&encoded[snapshot_len..], b"pty");

        assert_eq!(
            Err(Error::TrailingData),
            decode_exact(&encoded, test_decode_options()).map(|_| ())
        );
        decode_exact(&encoded[..snapshot_len], test_decode_options()).unwrap();
    }

    #[test]
    fn complete_snapshots_decode_sequentially_from_one_reader() {
        let mut terminal = test_terminal(2, 1);
        let first = encode_terminal(&mut terminal, test_encode_options());
        let second = encode_terminal(&mut terminal, test_encode_options());
        let mut both = first;
        both.extend_from_slice(&second);

        let mut decoder = Decoder::init(&both);
        let mut decoded = decoder.ready(test_decode_options()).unwrap();
        {
            let restored = decoded.terminal.as_mut().unwrap();
            while decoder.next(restored).unwrap().is_some() {}
        }
        let offset = decoder.position();

        let mut second_decoder = Decoder::init(&both[offset..]);
        let mut second_decoded = second_decoder.ready(test_decode_options()).unwrap();
        {
            let restored = second_decoded.terminal.as_mut().unwrap();
            while second_decoder.next(restored).unwrap().is_some() {}
        }
        assert_eq!(both.len(), offset + second_decoder.position());
    }

    #[test]
    fn incremental_decode_restores_a_renderable_terminal_at_ready() {
        let reference = fixture::parse(include_str!("testdata/complete-v1.hex"));
        let mut transport = reference.clone();
        transport.extend_from_slice(b"pty");

        let mut decoder = Decoder::init(&transport);
        let mut decoded = decoder.ready(test_decode_options()).unwrap();
        let mut restored = decoded.to_owned();
        assert_eq!(ScreenKey::Alternate, restored.screens.active_key());
        assert_eq!(Some(&b"complete snapshot"[..]), restored.get_title());

        let primary = restored.screens.get_mut(ScreenKey::Primary).unwrap();
        assert_eq!(3, primary.pages.scrollbar().total);
        assert_eq!(Some(4), decoded.history_rows(ScreenKey::Primary));
        let alternate_total = {
            let alternate = restored.screens.get_mut(ScreenKey::Alternate).unwrap();
            alternate.pages.scrollbar().total
        };
        let alternate_rows = alternate_total - usize::from(restored.rows);
        assert_eq!(
            Some(alternate_rows as u64),
            decoded.history_rows(ScreenKey::Alternate)
        );

        let first = decoder.next(&mut restored).unwrap().unwrap();
        assert_eq!(
            Progress::Page {
                key: ScreenKey::Primary,
                rows: 2,
                remaining: 1
            },
            first
        );
        assert_eq!(
            5,
            restored
                .screens
                .get_mut(ScreenKey::Primary)
                .unwrap()
                .pages
                .scrollbar()
                .total
        );
        assert_eq!(
            u32::from('B'),
            top_left_codepoint(restored.screens.get_mut(ScreenKey::Primary).unwrap())
        );

        let second = decoder.next(&mut restored).unwrap().unwrap();
        assert_eq!(
            Progress::Page {
                key: ScreenKey::Primary,
                rows: 2,
                remaining: 0
            },
            second
        );
        assert_eq!(
            7,
            restored
                .screens
                .get_mut(ScreenKey::Primary)
                .unwrap()
                .pages
                .scrollbar()
                .total
        );
        assert_eq!(
            u32::from('A'),
            top_left_codepoint(restored.screens.get_mut(ScreenKey::Primary).unwrap())
        );

        assert!(decoder.next(&mut restored).unwrap().is_none());
        assert!(decoder.next(&mut restored).unwrap().is_none());
        assert_eq!(&transport[reference.len()..], b"pty");
    }

    #[test]
    fn split_snapshot_restores_history_after_ready() {
        let mut terminal = test_history_terminal(2);
        let mut encoded = Vec::new();
        let ready_len = encode_split(&mut encoded, &mut terminal, test_encode_options()).unwrap();
        assert!(ready_len > 0 && ready_len < encoded.len());

        let mut ready_decoder = Decoder::init(&encoded[..ready_len]);
        let mut decoded = ready_decoder.ready(test_decode_options()).unwrap();
        let mut restored = decoded.to_owned();
        decode_history(&encoded[ready_len..], &mut restored, test_decode_options()).unwrap();

        let mut full_decoded = decode_exact(&encoded, test_decode_options()).unwrap();
        let mut expected = full_decoded.to_owned();
        let expected_total = expected
            .screens
            .get_mut(ScreenKey::Primary)
            .unwrap()
            .pages
            .scrollbar()
            .total;
        let restored_primary = restored.screens.get_mut(ScreenKey::Primary).unwrap();
        assert_eq!(restored_primary.pages.scrollbar().total, expected_total);
        assert_eq!(u32::from('A'), top_left_codepoint(restored_primary));
        assert_eq!(
            encode_terminal(&mut restored, test_encode_options()),
            encode_terminal(&mut expected, test_encode_options())
        );
    }

    #[test]
    fn streamed_history_restores_each_page_before_finish() {
        let mut terminal = test_history_terminal(2);
        let mut encoded = Vec::new();
        let ready_len = encode_split(&mut encoded, &mut terminal, test_encode_options()).unwrap();
        let mut ready = Decoder::init(&encoded[..ready_len]);
        let mut restored = ready.ready(test_decode_options()).unwrap().to_owned();
        let mut decoder = HistoryStreamDecoder::new(&restored, test_decode_options());
        let mut source = &encoded[ready_len..];
        let mut reader = record::HistoryReader::new(source.len());
        let mut unit = Vec::new();

        let rows = |terminal: &mut Terminal| {
            terminal
                .screens
                .get_mut(ScreenKey::Primary)
                .unwrap()
                .pages
                .scrollbar()
                .total
        };
        let initial = rows(&mut restored);
        for expected in [initial + 2, initial + 4] {
            reader.read_unit(&mut source, &mut unit).unwrap();
            assert!(decoder.apply(&unit, &mut restored).unwrap());
            assert_eq!(rows(&mut restored), expected);
            assert!(!reader.is_empty());
        }
        reader.read_unit(&mut source, &mut unit).unwrap();
        assert!(!decoder.apply(&unit, &mut restored).unwrap());
        assert!(reader.is_empty());
        assert!(source.is_empty());
        let mut expected = decode_exact(&encoded, test_decode_options())
            .unwrap()
            .to_owned();
        assert_eq!(
            encode_terminal(&mut restored, test_encode_options()),
            encode_terminal(&mut expected, test_encode_options())
        );
    }

    #[test]
    fn history_clear_discards_pages_still_in_flight() {
        let mut terminal = test_history_terminal(2);
        let mut encoded = Vec::new();
        let ready_len = encode_split(&mut encoded, &mut terminal, test_encode_options()).unwrap();
        let mut ready = Decoder::init(&encoded[..ready_len]);
        let mut restored = ready.ready(test_decode_options()).unwrap().to_owned();
        let mut decoder = HistoryStreamDecoder::new(&restored, test_decode_options());
        let mut source = &encoded[ready_len..];
        let mut reader = record::HistoryReader::new(source.len());
        let mut unit = Vec::new();
        reader.read_unit(&mut source, &mut unit).unwrap();
        assert!(decoder.apply(&unit, &mut restored).unwrap());

        let screen = restored.screens.get_mut(ScreenKey::Primary).unwrap();
        screen.erase_history(None);
        let cleared = screen.pages.scrollbar().total;
        reader.read_unit(&mut source, &mut unit).unwrap();
        assert!(decoder.apply(&unit, &mut restored).unwrap());
        let screen = restored.screens.get_mut(ScreenKey::Primary).unwrap();
        assert_eq!(screen.pages.scrollbar().total, cleared);
    }

    #[test]
    fn incremental_decode_applies_history_below_live_output() {
        let mut terminal = test_history_terminal(2);
        let encoded = encode_terminal(&mut terminal, test_encode_options());
        let mut decoder = Decoder::init(&encoded);
        let mut decoded = decoder.ready(test_decode_options()).unwrap();
        let mut restored = decoded.to_owned();

        // SAFETY: `restored` lives until the stream is dropped.
        let mut live = unsafe { restored.vt_stream() };
        live.next_slice(b"1\r\n2\r\n3\r\n4\r\n5\r\n");
        drop(live);
        let primary = restored.screens.get_mut(ScreenKey::Primary).unwrap();
        let live_total = primary.pages.scrollbar().total;
        assert!(live_total > 3);

        while let Some(progress) = decoder.next(&mut restored).unwrap() {
            match progress {
                Progress::Page { key, rows, .. } => {
                    assert_eq!(ScreenKey::Primary, key);
                    assert_eq!(2, rows);
                }
                Progress::Image { .. } => panic!("unexpected image"),
            }
        }
        let primary = restored.screens.get_mut(ScreenKey::Primary).unwrap();
        assert_eq!(live_total + 4, primary.pages.scrollbar().total);
        assert_eq!(u32::from('A'), top_left_codepoint(primary));
        let newest = primary.pages.get_top_left(PointTag::Screen).node;
        let next = primary.pages.node(newest).next().unwrap();
        let active_page = primary.pages.node(next).next().unwrap();
        unsafe {
            assert_eq!(
                u32::from('A'),
                (*primary.pages.page(newest).get_row_and_cell(0, 0).cell).codepoint()
            );
            assert_eq!(
                u32::from('B'),
                (*primary.pages.page(next).get_row_and_cell(0, 0).cell).codepoint()
            );
            assert_eq!(
                u32::from('1'),
                (*primary.pages.page(active_page).get_row_and_cell(0, 0).cell).codepoint()
            );
        }
    }

    #[test]
    fn incremental_decode_discards_history_after_a_resize() {
        let mut terminal = test_history_terminal(2);
        let encoded = encode_terminal(&mut terminal, test_encode_options());
        let mut decoder = Decoder::init(&encoded);
        let mut decoded = decoder.ready(test_decode_options()).unwrap();
        let mut restored = decoded.to_owned();
        restored
            .resize(crate::terminal::terminal::Resize {
                cols: 3,
                rows: 3,
                cell_size_px: None,
            })
            .unwrap();
        let resized_total = restored
            .screens
            .get_mut(ScreenKey::Primary)
            .unwrap()
            .pages
            .scrollbar()
            .total;
        let mut pages = 0;
        while let Some(progress) = decoder.next(&mut restored).unwrap() {
            match progress {
                Progress::Page { key, rows, .. } => {
                    assert_eq!(ScreenKey::Primary, key);
                    assert_eq!(0, rows);
                    pages += 1;
                }
                Progress::Image { .. } => {}
            }
        }
        assert_eq!(2, pages);
        assert_eq!(
            resized_total,
            restored
                .screens
                .get_mut(ScreenKey::Primary)
                .unwrap()
                .pages
                .scrollbar()
                .total
        );
    }

    #[test]
    fn incremental_decode_failure_leaves_applied_history_usable() {
        let mut terminal = test_history_terminal(2);
        let encoded = encode_terminal(&mut terminal, test_encode_options());
        let mut decoder = Decoder::init(&encoded[..encoded.len() - 1]);
        let mut decoded = decoder.ready(test_decode_options()).unwrap();
        let mut restored = decoded.to_owned();
        for _ in 0..2 {
            let progress = decoder.next(&mut restored).unwrap().unwrap();
            assert!(matches!(progress, Progress::Page { rows: 2, .. }));
        }
        assert_eq!(Err(Error::EndOfStream), decoder.next(&mut restored));
        assert_eq!(Err(Error::DecoderFailed), decoder.next(&mut restored));
        let primary = restored.screens.get_mut(ScreenKey::Primary).unwrap();
        assert_eq!(3, primary.pages.total_pages());
        assert_eq!(u32::from('A'), top_left_codepoint(primary));
        primary.pages.assert_integrity();
    }

    #[test]
    fn complete_snapshot_restore_keeps_writing_into_its_active_page() {
        let mut terminal = test_terminal(80, 24);
        for _ in 0..40 {
            terminal.print_string(b"line\r\n").unwrap();
        }
        let primary = terminal.screens.get(ScreenKey::Primary).unwrap();
        assert_eq!(1, primary.pages.total_pages());
        let original_last = primary.pages.last().unwrap();
        let original_capacity = primary.pages.node(original_last).capacity().rows;
        let _original_page_size = primary.pages.page_size();

        let mut current = terminal;
        for _ in 0..3 {
            let encoded = encode_terminal(&mut current, test_encode_options());
            let mut decoded = decode_bytes(&encoded, test_decode_options());
            current = decoded.to_owned();
            let primary = current.screens.get(ScreenKey::Primary).unwrap();
            assert_eq!(1, primary.pages.total_pages());
            let _last = primary.pages.last().unwrap();
            let _ = original_capacity;
            current.print_string(b"more\r\n").unwrap();
            let primary = current.screens.get(ScreenKey::Primary).unwrap();
            assert_eq!(1, primary.pages.total_pages());
        }
    }

    #[test]
    fn complete_snapshot_restores_semantic_prompt_state_for_an_input_cursor() {
        let mut source_terminal = test_terminal(10, 15);
        for _ in 0..10 {
            source_terminal.print_string(b"x").unwrap();
            source_terminal.carriage_return();
            source_terminal.linefeed().unwrap();
        }
        source_terminal
            .semantic_prompt(crate::terminal::osc::semantic_prompt::Command::new(
                crate::terminal::osc::semantic_prompt::Action::EndPromptStartInput,
            ))
            .unwrap();
        source_terminal.print_string(b"echo hi").unwrap();

        let encoded = encode_terminal(&mut source_terminal, test_encode_options());
        let mut decoded = decode_bytes(&encoded, test_decode_options());
        let mut terminal = decoded.to_owned();
        assert!(terminal.screens.active().semantic_prompt.seen);
        terminal.carriage_return();
        terminal.linefeed().unwrap();
        terminal.print_string(b"more").unwrap();
        terminal.set_cursor_pos(1, 1);
        terminal.erase_display(csi::EraseDisplay::Complete, false);
        let primary = terminal.screens.get(ScreenKey::Primary).unwrap();
        assert!(primary.pages.total_rows() > usize::from(primary.pages.rows));
    }

    #[test]
    fn incremental_decode_discards_history_for_screens_changed_since_ready() {
        let mut terminal = test_terminal(2, 3);
        terminal.switch_screen(ScreenKey::Alternate);
        terminal.print_string(b"alt").unwrap();
        terminal.switch_screen(ScreenKey::Primary);

        // The encoder never produces alternate-screen history, but the format
        // permits it, so the decoder must stay stream-aligned when the pages
        // can no longer be applied. Order independence lets the discarded
        // sequence come first.
        let mut crafted = Vec::new();
        envelope::encode(&mut crafted);
        let mut stream = record::Writer::new(&mut crafted);
        snapshot_terminal::encode(&terminal, &mut stream).unwrap();
        {
            let primary = terminal.screens.get_mut(ScreenKey::Primary).unwrap();
            snapshot_screen::encode(primary, ScreenKey::Primary, &mut stream).unwrap();
            let alternate = terminal.screens.get_mut(ScreenKey::Alternate).unwrap();
            snapshot_screen::encode(alternate, ScreenKey::Alternate, &mut stream).unwrap();
        }
        super::continuation::encode(&Continuation::Ground, &mut stream).unwrap();
        checkpoint::encode(CheckpointKind::Ready, &mut stream).unwrap();
        {
            let payload = stream.begin(Tag::HISTORY);
            history::Header {
                key: ScreenKey::Alternate,
                page_count: 1,
            }
            .encode(payload);
            stream.finish().unwrap();
        }
        {
            let alternate = terminal.screens.get_mut(ScreenKey::Alternate).unwrap();
            let top = alternate.pages.get_top_left(PointTag::Active).node;
            let page = alternate.pages.page(top);
            page::encode(page, &mut stream).unwrap();
        }
        {
            let primary = terminal.screens.get_mut(ScreenKey::Primary).unwrap();
            history::encode(primary, ScreenKey::Primary, &mut stream, None).unwrap();
        }
        checkpoint::encode(CheckpointKind::Finish, &mut stream).unwrap();
        drop(stream);

        // A declared screen that is unchanged accepts crafted history.
        {
            let mut decoder = Decoder::init(&crafted);
            let mut decoded = decoder.ready(test_decode_options()).unwrap();
            let restored = decoded.terminal.as_mut().unwrap();
            let progress = decoder.next(restored).unwrap().unwrap();
            assert_eq!(
                ScreenKey::Alternate,
                match &progress {
                    Progress::Page { key, .. } => *key,
                    Progress::Image { .. } => panic!("unexpected image"),
                }
            );
            match progress {
                Progress::Page { rows, .. } => assert!(rows > 0),
                Progress::Image { .. } => {}
            }
            assert!(decoder.next(restored).unwrap().is_none());
            assert_eq!(
                2,
                restored
                    .screens
                    .get(ScreenKey::Alternate)
                    .unwrap()
                    .pages
                    .total_pages()
            );
        }

        // A screen removed since READY discards its history; FINISH validates.
        {
            let mut decoder = Decoder::init(&crafted);
            let mut decoded = decoder.ready(test_decode_options()).unwrap();
            let restored = decoded.terminal.as_mut().unwrap();
            restored.screens.remove(ScreenKey::Alternate);
            let progress = decoder.next(restored).unwrap().unwrap();
            assert_eq!(
                Progress::Page {
                    key: ScreenKey::Alternate,
                    rows: 0,
                    remaining: 0,
                },
                progress
            );
            assert!(decoder.next(restored).unwrap().is_none());
        }

        // A screen removed and recreated has a new generation.
        {
            let mut decoder = Decoder::init(&crafted);
            let mut decoded = decoder.ready(test_decode_options()).unwrap();
            let restored = decoded.terminal.as_mut().unwrap();
            restored.screens.remove(ScreenKey::Alternate);
            restored.switch_screen(ScreenKey::Alternate);
            let progress = decoder.next(restored).unwrap().unwrap();
            assert_eq!(
                ScreenKey::Alternate,
                match &progress {
                    Progress::Page { key, .. } => *key,
                    Progress::Image { .. } => panic!("unexpected image"),
                }
            );
            match progress {
                Progress::Page { rows, .. } => assert_eq!(0, rows),
                Progress::Image { .. } => {}
            }
            assert!(decoder.next(restored).unwrap().is_none());
            assert_eq!(
                1,
                restored
                    .screens
                    .get(ScreenKey::Alternate)
                    .unwrap()
                    .pages
                    .total_pages()
            );
        }
    }

    #[test]
    fn complete_snapshot_preserves_kitty_virtual_placeholders() {
        let mut terminal = test_terminal(2, 1);
        {
            let screen = terminal.screens.active_mut();
            screen
                .kitty_images
                .add_image(
                    &mut screen.pages,
                    Image {
                        id: 1,
                        ..Image::default()
                    },
                )
                .unwrap();
            screen
                .kitty_images
                .add_placement(
                    &mut screen.pages,
                    1,
                    0,
                    Placement {
                        location: Location::Virtual,
                        columns: 1,
                        rows: 1,
                        ..Placement::default()
                    },
                )
                .unwrap();
        }
        terminal
            .set_attribute(crate::terminal::sgr::Attribute::Fg256(1))
            .unwrap();
        terminal
            .print_string("\u{10EEEE}\u{0305}\u{0305}".as_bytes())
            .unwrap();
        let source_cell = terminal
            .screens
            .active_mut()
            .pages
            .get_cell(Point::Active(Coordinate { x: 0, y: 0 }))
            .unwrap();
        unsafe {
            assert_eq!(0x10EEEE, (*source_cell.cell).codepoint());
            assert!((*source_cell.row).kitty_virtual_placeholder());
        }

        let encoded = encode_terminal(&mut terminal, test_encode_options());
        let mut decoded = decode_bytes(&encoded, test_decode_options());
        let restored = decoded.terminal.as_mut().unwrap();
        let restored_cell = restored
            .screens
            .active_mut()
            .pages
            .get_cell(Point::Active(Coordinate { x: 0, y: 0 }))
            .unwrap();
        unsafe {
            assert_eq!(0x10EEEE, (*restored_cell.cell).codepoint());
            assert!((*restored_cell.cell).has_grapheme());
            assert!((*restored_cell.row).kitty_virtual_placeholder());
        }
        let storage = &restored.screens.active().kitty_images;
        assert_eq!(0, storage.images.len());
        assert_eq!(0, storage.placements.len());
    }

    #[test]
    fn text_sizing_width_survives_snapshot_roundtrip() {
        let mut terminal = test_terminal(10, 3);
        {
            let mut stream = stream_terminal::Stream::new(stream::Options {
                // SAFETY: `terminal` lives until the stream is dropped.
                handler: unsafe { stream_terminal::Handler::new(&mut terminal) },
                allocator: true,
                continuation_max_bytes: None,
                osc_unknown_max_bytes: 0,
            });
            stream.next_slice("\x1b]66;w=3;ab\x07\x1b]66;w=1;👻\x07".as_bytes());
        }
        assert_eq!(4, terminal.screens.active().cursor.x);

        let encoded = encode_terminal(&mut terminal, test_encode_options());
        let mut decoded = decode_bytes(&encoded, test_decode_options());
        let restored = decoded.terminal.as_mut().unwrap();
        assert_eq!(4, restored.screens.active().cursor.x);
        for (x, expected) in [(0, u32::from('a')), (1, 0), (2, 0), (3, u32::from('👻'))] {
            let cell = restored
                .screens
                .active_mut()
                .pages
                .get_cell(Point::Active(Coordinate { x, y: 0 }))
                .unwrap();
            // SAFETY: the cell belongs to the restored active page.
            assert_eq!(expected, unsafe { (*cell.cell).codepoint() });
        }

        let mut restored = decoded.to_owned();
        let reencoded = encode_terminal(&mut restored, test_encode_options());
        assert_eq!(encoded, reencoded);
    }

    #[test]
    fn text_sizing_parts_survive_snapshot_roundtrip() {
        let mut terminal = test_terminal(8, 4);
        {
            let mut stream = stream_terminal::Stream::new(stream::Options {
                // SAFETY: `terminal` lives until the stream is dropped.
                handler: unsafe { stream_terminal::Handler::new(&mut terminal) },
                allocator: true,
                continuation_max_bytes: None,
                osc_unknown_max_bytes: 0,
            });
            stream.next_slice(b"\x1b[2;1H\x1b]66;w=1:s=2:y=1:r=1;A\x07");
        }
        let encoded = encode_terminal(&mut terminal, test_encode_options());
        let mut decoded = decode_bytes(&encoded, test_decode_options());
        let restored = decoded.terminal.as_mut().unwrap();
        for (x, block_x) in [(0u16, 0u16), (1, 1)] {
            let pin = restored
                .screens
                .active_mut()
                .pages
                .pin(Point::Active(Coordinate { x, y: 1 }))
                .unwrap();
            let info = restored
                .screens
                .active_mut()
                .pages
                .text_block_cell_info(pin)
                .unwrap();
            assert_eq!(2, info.layout.scale);
            assert_eq!(1, info.layout.width);
            assert_eq!((block_x, 1), (info.x, info.y));
            assert_eq!(
                Some(crate::terminal::text_sizing::BlockPart {
                    x: 0,
                    y: 1,
                    columns: 2,
                    rows: 1,
                }),
                info.part
            );
        }
    }

    #[test]
    fn incremental_next_reports_invalid_decoder_states() {
        let mut decoder = Decoder::init(b"");
        let mut terminal = test_terminal(1, 1);
        assert_eq!(Err(Error::DecoderNotReady), decoder.next(&mut terminal));
    }
}
