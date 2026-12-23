//! Transport-independent streams for a service-owned terminal.
//!
//! An attachment starts with a version marker and the renderable snapshot.
//! TEALATT5 issues a viewer ticket for independent transfer streams.
//! TEALATT3 multiplexes history chunks with ordered output and resize frames;
//! TEALATT2 sends history before any live updates. In the reverse direction,
//! the viewer sends input bytes, resize requests and theme changes. EOF ends the attachment,
//! not the PTY.
//! `connection` handles viewer IO, `owner` serves attachment requests and
//! stdio relay, and `viewer` restores terminal state from this protocol.

use std::io::{self, IoSlice, Read, Write};

use super::transfer;
use crate::session::TerminalUpdate;
use crate::terminal::terminal::{CellSizePx, Resize};

pub mod connection;
pub use connection as ssh;
mod history;
pub(crate) mod owner;
pub(crate) mod queue;
pub mod state;
#[cfg(unix)]
pub(crate) mod unix;
mod viewer;
pub use queue::UpdateReceiver;
pub use viewer::ViewerTerminal;

const VERSION: &[u8; 8] = b"TEALATT2";
const INTERLEAVED_VERSION: &[u8; 8] = b"TEALATT3";
pub(crate) const FILE_VERSION: &[u8; 8] = b"TEALATT5";
pub(crate) const MAX_SNAPSHOT: usize = 128 * 1024 * 1024;
const MAX_OUTPUT: usize = crate::session::PTY_READ_SIZE;
/// Frame tags on the attachment stream in both directions.
const TAG_OUTPUT: u8 = 0;
const TAG_RESIZE: u8 = 1;
const TAG_HISTORY: u8 = 2;
const TAG_THEME: u8 = 3;

/// One encoded snapshot, split at the READY record.
pub struct EncodedSnapshot {
    pub bytes: Vec<u8>,
    pub ready_len: usize,
}

/// A stable identifier for the lifetime of the owning service.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct PtyId(pub(crate) usize);

impl std::fmt::Display for PtyId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::str::FromStr for PtyId {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> anyhow::Result<Self> {
        Ok(Self(value.parse()?))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionName(String);

impl std::fmt::Display for SessionName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::str::FromStr for SessionName {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> anyhow::Result<Self> {
        anyhow::ensure!(
            !value.is_empty()
                && value.trim() == value
                && value.len() <= 256
                && !value.chars().any(char::is_control),
            "expected a session name of 1–256 bytes without surrounding whitespace or control characters"
        );
        Ok(Self(value.to_owned()))
    }
}

#[derive(Debug, Clone)]
pub enum Selection {
    Existing(Option<SessionName>),
    NewIfBusy,
    New,
    Resume(Resume),
}

impl From<Option<SessionName>> for Selection {
    fn from(name: Option<SessionName>) -> Self {
        name.map_or(Self::NewIfBusy, |name| Self::Existing(Some(name)))
    }
}

/// Only the last viewer can resume. The generation changes on replacement
/// even when the new viewer gets the same numeric PTY ID or session name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Resume {
    pub id: PtyId,
    pub generation: u64,
}

impl std::fmt::Display for Resume {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.id, self.generation)
    }
}

impl std::str::FromStr for Resume {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> anyhow::Result<Self> {
        let (id, generation) = value
            .split_once(':')
            .ok_or_else(|| anyhow::anyhow!("invalid viewer handle"))?;
        Ok(Self {
            id: id.parse()?,
            generation: generation.parse()?,
        })
    }
}

/// A request from the controlling viewer.
#[derive(Debug, Clone)]
pub enum ViewerRequest<'a> {
    /// Terminal input bytes, already encoded by the viewer.
    Input(std::borrow::Cow<'a, [u8]>),
    /// Already staged by the attachment reader on the PTY host.
    Files(std::sync::Arc<transfer::Staged>),
    /// Request a new terminal size.
    Resize(Resize),
    Theme(crate::session::Theme),
}

pub type DeferredRequest = (queue::Backpressure, ViewerRequest<'static>);

/// Progress of an attach request from the service's owner loop.
pub enum AttachProgress {
    Ready(Vec<u8>, Option<Resume>),
    Done(anyhow::Result<(PtyId, crate::session::AttachedTerminal)>),
}

pub type TransferTarget = (
    PtyId,
    crate::session::Viewer,
    std::sync::Arc<transfer::Store>,
);

/// Requests delivered by the private bridge to the service's owner loop.
#[derive(Debug, Clone)]
pub enum OwnerRequest {
    Attach {
        ticket: Option<transfer::Ticket>,
        selection: Selection,
        state: state::State,
        expires_at: std::time::Instant,
        progress: std::sync::mpsc::Sender<AttachProgress>,
    },
    Transfer {
        ticket: transfer::Ticket,
        reply: std::sync::mpsc::Sender<Option<TransferTarget>>,
    },
    Drag {
        id: PtyId,
        viewer: crate::session::Viewer,
        position: crate::terminal::kitty::dnd::MoveEvent,
        reply: std::sync::mpsc::Sender<anyhow::Result<crate::drag::Request>>,
    },
    Control {
        id: PtyId,
        viewer: crate::session::Viewer,
        request: ViewerRequest<'static>,
        reply: std::sync::mpsc::Sender<anyhow::Result<Option<DeferredRequest>>>,
    },
    Detach {
        id: PtyId,
        viewer: crate::session::Viewer,
    },
}

/// Write a viewer request. Split large input into independently bounded frames.
pub fn write_request(mut writer: impl Write, request: ViewerRequest<'_>) -> io::Result<()> {
    match request {
        ViewerRequest::Files(_) => return Err(invalid("files are already staged")),
        ViewerRequest::Input(bytes) => {
            for chunk in bytes.chunks(MAX_OUTPUT) {
                write_bytes(&mut writer, chunk)?;
            }
        }
        ViewerRequest::Resize(size) => write_resize(&mut writer, size)?,
        ViewerRequest::Theme(theme) => write_theme(&mut writer, theme)?,
    }
    writer.flush()
}

/// Read the next viewer request, or `None` on an orderly disconnect.
pub fn read_request(reader: &mut impl Read) -> io::Result<Option<ViewerRequest<'static>>> {
    let Some(tag) = read_tag(reader)? else {
        return Ok(None);
    };
    request_with_tag(reader, tag).map(Some)
}

fn request_with_tag(reader: &mut impl Read, tag: u8) -> io::Result<ViewerRequest<'static>> {
    Ok(match read_update_with_tag(reader, tag)? {
        TerminalUpdate::Output(bytes) => ViewerRequest::Input(bytes.into_vec().into()),
        TerminalUpdate::Resize(size) => ViewerRequest::Resize(size),
        TerminalUpdate::Theme(theme) => ViewerRequest::Theme(theme),
    })
}

/// Send the snapshot and its updates until the viewer or subscription closes.
///
/// The snapshot is split at `ready_len`: renderable state first, then history.
pub fn send(
    mut writer: impl Write,
    snapshot: &[u8],
    ready_len: usize,
    updates: impl IntoIterator<Item = TerminalUpdate>,
) -> io::Result<()> {
    check_size(snapshot.len(), MAX_SNAPSHOT)?;
    if ready_len == 0 || ready_len >= snapshot.len() {
        return Err(invalid("invalid split terminal snapshot"));
    }
    write_snapshot_prefix(&mut writer, &snapshot[..ready_len])?;
    write_snapshot_history(&mut writer, &snapshot[ready_len..])?;
    send_updates(writer, updates)
}

/// Send the renderable prefix through READY.
pub fn write_snapshot_prefix(writer: &mut impl Write, ready: &[u8]) -> io::Result<()> {
    write_snapshot_prefix_with_version(writer, ready, VERSION, None)
}

fn write_snapshot_prefix_with_version(
    writer: &mut impl Write,
    ready: &[u8],
    version: &[u8; 8],
    ticket: Option<transfer::Ticket>,
) -> io::Result<()> {
    check_size(ready.len(), MAX_SNAPSHOT)?;
    writer.write_all(version)?;
    if let Some(ticket) = ticket {
        writer.write_all(&ticket.0)?;
    }
    writer.write_all(&(ready.len() as u32).to_le_bytes())?;
    writer.write_all(ready)?;
    writer.flush()
}

/// Send the scrollback history payload that follows the READY prefix.
pub fn write_snapshot_history(writer: &mut impl Write, history: &[u8]) -> io::Result<()> {
    check_size(history.len(), MAX_SNAPSHOT)?;
    writer.write_all(&(history.len() as u32).to_le_bytes())?;
    writer.write_all(history)?;
    writer.flush()
}

/// Send ordered live output and resize updates.
pub fn send_updates(
    mut writer: impl Write,
    updates: impl IntoIterator<Item = TerminalUpdate>,
) -> io::Result<()> {
    for update in updates {
        write_update(&mut writer, update)?;
    }
    Ok(())
}

/// Send queued updates, flushing only when no update is immediately
/// available. Waiting happens only for the first update of a batch, so
/// coalescing bursts adds no latency.
pub(crate) fn send_queued_updates(
    mut writer: impl Write,
    barrier: Option<TerminalUpdate>,
    updates: &mut UpdateReceiver,
) -> io::Result<()> {
    const MAX_BATCH_UPDATES: usize = 16;
    const MAX_BATCH_BYTES: usize = 256 * 1024;
    let mut first = barrier;
    loop {
        let Some(mut update) = first.take().or_else(|| updates.next()) else {
            return Ok(());
        };
        let mut batch_bytes = 0;
        for count in 0..MAX_BATCH_UPDATES {
            batch_bytes += encoded_update_len(&update);
            encode_update(&mut writer, update)?;
            if count + 1 == MAX_BATCH_UPDATES || batch_bytes >= MAX_BATCH_BYTES {
                break;
            }
            let Some(next) = updates.try_next() else {
                break;
            };
            update = next;
        }
        writer.flush()?;
    }
}

fn encoded_update_len(update: &TerminalUpdate) -> usize {
    match update {
        TerminalUpdate::Output(bytes) => bytes.len() + 3,
        TerminalUpdate::Resize(_) => 14,
        TerminalUpdate::Theme(_) => state::LIMIT + 3,
    }
}

fn write_update(writer: &mut impl Write, update: TerminalUpdate) -> io::Result<()> {
    encode_update(writer, update)?;
    writer.flush()
}

fn encode_update(writer: &mut impl Write, update: TerminalUpdate) -> io::Result<()> {
    match update {
        TerminalUpdate::Output(bytes) => write_bytes(writer, &bytes),
        TerminalUpdate::Resize(size) => write_resize(writer, size),
        TerminalUpdate::Theme(theme) => write_theme(writer, theme),
    }
}

fn write_theme(writer: &mut impl Write, theme: crate::session::Theme) -> io::Result<()> {
    let bytes = state::State {
        theme,
        ..Default::default()
    }
    .encode()?;
    write_tagged_bytes(writer, TAG_THEME, &bytes)
}

fn write_bytes(writer: &mut impl Write, bytes: &[u8]) -> io::Result<()> {
    check_size(bytes.len(), MAX_OUTPUT)?;
    write_tagged_bytes(writer, TAG_OUTPUT, bytes)
}

fn write_tagged_bytes(writer: &mut impl Write, tag: u8, bytes: &[u8]) -> io::Result<()> {
    let [low, high] = (bytes.len() as u16).to_le_bytes();
    let header = [tag, low, high];
    let mut slices = [IoSlice::new(&header), IoSlice::new(bytes)];
    let mut remaining = &mut slices[..];
    while !remaining.is_empty() {
        match writer.write_vectored(remaining) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(written) => IoSlice::advance_slices(&mut remaining, written),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

fn write_resize(writer: &mut impl Write, size: Resize) -> io::Result<()> {
    check_resize(size)?;
    let mut frame = [0; 14];
    frame[0] = TAG_RESIZE;
    frame[1..3].copy_from_slice(&size.cols.to_le_bytes());
    frame[3..5].copy_from_slice(&size.rows.to_le_bytes());
    if let Some(cell) = size.cell_size_px {
        frame[5] = 1;
        frame[6..10].copy_from_slice(&cell.width.to_le_bytes());
        frame[10..14].copy_from_slice(&cell.height.to_le_bytes());
    }
    writer.write_all(&frame)
}

/// Read the renderable snapshot prefix through READY.
///
/// The history payload follows on the same stream; read it with
/// [`read_snapshot_history`] before consuming updates.
pub fn read_snapshot_prefix(reader: &mut impl Read) -> io::Result<Vec<u8>> {
    let (ready, mode) = read_snapshot_prefix_with_mode(reader)?;
    if mode.interleaved {
        return Err(invalid("expected a non-interleaved attachment"));
    }
    Ok(ready)
}

struct Mode {
    interleaved: bool,
    ticket: Option<transfer::Ticket>,
}

fn read_snapshot_prefix_with_mode(reader: &mut impl Read) -> io::Result<(Vec<u8>, Mode)> {
    let mut version = [0; VERSION.len()];
    reader.read_exact(&mut version)?;
    if &version != VERSION && &version != INTERLEAVED_VERSION && &version != FILE_VERSION {
        return Err(invalid("unsupported Teal attachment version"));
    }
    let ticket = if &version == FILE_VERSION {
        Some(transfer::Ticket::read(reader)?)
    } else {
        None
    };
    let mut length = [0; 4];
    reader.read_exact(&mut length)?;
    Ok((
        read_payload(reader, u32::from_le_bytes(length) as usize, MAX_SNAPSHOT)?,
        Mode {
            interleaved: &version != VERSION,
            ticket,
        },
    ))
}

/// Read the scrollback history payload that follows the READY prefix.
pub fn read_snapshot_history(reader: &mut impl Read) -> io::Result<Vec<u8>> {
    let length = read_history_length(reader)?;
    read_payload(reader, length, MAX_SNAPSHOT)
}

fn read_history_length(reader: &mut impl Read) -> io::Result<usize> {
    let mut length = [0; 4];
    reader.read_exact(&mut length)?;
    let length = u32::from_le_bytes(length) as usize;
    check_size(length, MAX_SNAPSHOT)?;
    Ok(length)
}

/// Read one update, returning `None` on EOF between frames.
pub fn read_update(reader: &mut impl Read) -> io::Result<Option<TerminalUpdate>> {
    read_tag(reader)?
        .map(|tag| read_update_with_tag(reader, tag))
        .transpose()
}

fn read_tag(reader: &mut impl Read) -> io::Result<Option<u8>> {
    let mut tag = [0];
    loop {
        match reader.read(&mut tag) {
            Ok(0) => return Ok(None),
            Ok(_) => return Ok(Some(tag[0])),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
}

fn read_update_with_tag(reader: &mut impl Read, tag: u8) -> io::Result<TerminalUpdate> {
    if tag != TAG_OUTPUT {
        return read_control(reader, tag);
    }
    let mut bytes = vec![0; read_output_length(reader)?];
    reader.read_exact(&mut bytes)?;
    Ok(TerminalUpdate::Output(bytes.into_boxed_slice()))
}

fn read_output_length(reader: &mut impl Read) -> io::Result<usize> {
    let mut length = [0; 2];
    reader.read_exact(&mut length)?;
    let length = usize::from(u16::from_le_bytes(length));
    check_size(length, MAX_OUTPUT)?;
    Ok(length)
}

/// Borrow complete output frames directly. Assemble fragmented frames in
/// reusable storage before the viewer takes its terminal lock.
fn read_live<R: Read>(
    reader: &mut io::BufReader<R>,
    mut apply: impl FnMut(TerminalUpdate<&[u8]>) -> io::Result<()>,
) -> io::Result<()> {
    use io::BufRead;
    let mut scratch = Vec::new();
    while let Some(tag) = read_tag(reader)? {
        if tag != TAG_OUTPUT {
            apply(read_control(reader, tag)?)?;
            continue;
        }
        let len = read_output_length(reader)?;
        if let Some(bytes) = reader.buffer().get(..len) {
            apply(TerminalUpdate::Output(bytes))?;
            reader.consume(len);
        } else {
            if scratch.len() < len {
                scratch.resize(len, 0);
            }
            reader.read_exact(&mut scratch[..len])?;
            apply(TerminalUpdate::Output(&scratch[..len]))?;
        }
    }
    Ok(())
}

fn read_control<T>(reader: &mut impl Read, tag: u8) -> io::Result<TerminalUpdate<T>> {
    let update = match tag {
        TAG_RESIZE => {
            let mut frame = [0; 13];
            reader.read_exact(&mut frame)?;
            let cell_size_px = match frame[4] {
                0 => None,
                1 => Some(CellSizePx {
                    width: u32::from_le_bytes(frame[5..9].try_into().unwrap()),
                    height: u32::from_le_bytes(frame[9..13].try_into().unwrap()),
                }),
                _ => return Err(invalid("invalid resize pixel geometry flag")),
            };
            let size = Resize {
                cols: u16::from_le_bytes([frame[0], frame[1]]),
                rows: u16::from_le_bytes([frame[2], frame[3]]),
                cell_size_px,
            };
            check_resize(size)?;
            TerminalUpdate::Resize(size)
        }
        TAG_THEME => {
            let state = state::State::read(reader)?;
            if state.grid.is_some() {
                return Err(invalid("unexpected geometry in theme update"));
            }
            TerminalUpdate::Theme(state.theme)
        }
        _ => return Err(invalid("unknown Teal attachment update")),
    };
    Ok(update)
}

fn check_resize(size: Resize) -> io::Result<()> {
    if size.cols == 0
        || size.rows == 0
        || size
            .cell_size_px
            .is_some_and(|cell| cell.width == 0 || cell.height == 0)
    {
        return Err(invalid("invalid Teal attachment resize"));
    }
    Ok(())
}

fn read_payload(reader: &mut impl Read, length: usize, max: usize) -> io::Result<Vec<u8>> {
    check_size(length, max)?;
    let mut bytes = vec![0; length];
    reader.read_exact(&mut bytes)?;
    Ok(bytes)
}

fn check_size(length: usize, max: usize) -> io::Result<()> {
    if length == 0 || length > max {
        return Err(invalid("invalid Teal attachment payload length"));
    }
    Ok(())
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn theme_deltas_only_send_changed_groups() {
        use crate::session::Theme;
        let mut config = crate::config::Config::default();
        let initial = Theme::from_config(&config);
        assert!(initial.changes_since(&initial).is_none());
        config.cursor.blink = Some(true);
        let next = Theme::from_config(&config);
        let delta = next.changes_since(&initial).unwrap();
        let mut frame = Vec::new();
        write_request(&mut frame, ViewerRequest::Theme(delta.clone())).unwrap();
        assert_eq!(frame.len(), 8);
        let Some(ViewerRequest::Theme(decoded)) = read_request(&mut frame.as_slice()).unwrap()
        else {
            panic!("expected a theme request")
        };
        assert_eq!(decoded, delta);
        let mut echo = Vec::new();
        send_updates(&mut echo, [TerminalUpdate::Theme(decoded)]).unwrap();
        assert_eq!(echo, frame);

        let mut invalid = vec![TAG_THEME];
        invalid.extend(state::State::new((80, 24, 7, 16), &config).frame().unwrap());
        assert!(read_request(&mut invalid.as_slice()).is_err());
    }

    #[test]
    fn live_frames_preserve_order_across_buffer_boundaries() {
        let mut stream = Vec::new();
        write_bytes(&mut stream, b"before").unwrap();
        write_resize(
            &mut stream,
            Resize {
                cols: 80,
                rows: 24,
                cell_size_px: None,
            },
        )
        .unwrap();
        write_bytes(&mut stream, b"after").unwrap();
        for capacity in 1..=stream.len() {
            let mut reader = io::BufReader::with_capacity(capacity, stream.as_slice());
            let mut seen = Vec::new();
            read_live(&mut reader, |frame| {
                match frame {
                    TerminalUpdate::Output(bytes) => seen.extend_from_slice(bytes),
                    TerminalUpdate::Resize(size) => {
                        assert_eq!((size.cols, size.rows), (80, 24));
                        seen.push(b'|');
                    }
                    TerminalUpdate::Theme(_) => panic!("unexpected theme"),
                }
                Ok(())
            })
            .unwrap();
            assert_eq!(seen, b"before|after");
        }
    }

    #[test]
    fn live_output_borrows_buffered_bytes_and_rejects_incomplete_frames() {
        let mut reader = io::BufReader::new(&b"\0\x03\0abc\0\x02\0z"[..]);
        use io::BufRead;
        let payload = reader.fill_buf().unwrap()[3..].as_ptr();
        let mut count = 0;
        let err = read_live(&mut reader, |frame| {
            let TerminalUpdate::Output(bytes) = frame else {
                panic!("expected output")
            };
            assert_eq!(bytes.as_ptr(), payload);
            count += 1;
            Ok(())
        })
        .unwrap_err();
        assert_eq!(count, 1);
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn queued_updates_share_one_flush_and_preserve_order() {
        struct CountingWriter {
            bytes: Vec<u8>,
            flushes: usize,
        }
        impl Write for CountingWriter {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.bytes.extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                self.flushes += 1;
                Ok(())
            }
        }

        let (sender, mut updates) = queue::channel(8);
        sender.push(|| TerminalUpdate::Output(Box::from(&b"one"[..])));
        sender.push(|| TerminalUpdate::Output(Box::from(&b"two"[..])));
        drop(sender);
        let barrier = Resize {
            cols: 90,
            rows: 30,
            cell_size_px: None,
        };
        let mut writer = CountingWriter {
            bytes: Vec::new(),
            flushes: 0,
        };
        send_queued_updates(
            &mut writer,
            Some(TerminalUpdate::Resize(barrier)),
            &mut updates,
        )
        .unwrap();
        assert_eq!(writer.flushes, 1);
        let mut source = writer.bytes.as_slice();
        assert!(matches!(
            read_update(&mut source).unwrap(),
            Some(TerminalUpdate::Resize(actual)) if actual == barrier
        ));
        assert!(matches!(
            read_update(&mut source).unwrap(),
            Some(TerminalUpdate::Output(bytes)) if &*bytes == b"one"
        ));
        assert!(matches!(
            read_update(&mut source).unwrap(),
            Some(TerminalUpdate::Output(bytes)) if &*bytes == b"two"
        ));
        assert!(read_update(&mut source).unwrap().is_none());
    }

    #[test]
    fn large_output_survives_partial_writes() {
        struct ShortWriter(Vec<u8>);
        impl Write for ShortWriter {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                let count = bytes.len().min(17);
                self.0.extend_from_slice(&bytes[..count]);
                Ok(count)
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let payload: Vec<u8> = (0..MAX_OUTPUT).map(|i| (i * 31) as u8).collect();
        let mut writer = ShortWriter(Vec::new());
        write_bytes(&mut writer, &payload).unwrap();
        let mut reader = writer.0.as_slice();
        let Some(TerminalUpdate::Output(decoded)) = read_update(&mut reader).unwrap() else {
            panic!("expected output");
        };
        assert_eq!(&*decoded, payload);
        assert!(read_update(&mut reader).unwrap().is_none());
    }

    #[test]
    fn viewer_requests_preserve_input_across_frame_boundaries() {
        let input: Vec<u8> = (0..MAX_OUTPUT + 19).map(|i| i as u8).collect();
        let size = Resize {
            cols: 120,
            rows: 40,
            cell_size_px: None,
        };
        let mut bytes = Vec::new();
        write_request(&mut bytes, ViewerRequest::Input(input.as_slice().into())).unwrap();
        write_request(&mut bytes, ViewerRequest::Resize(size)).unwrap();
        let mut reader = bytes.as_slice();
        for expected in input.chunks(MAX_OUTPUT) {
            assert!(matches!(
                read_request(&mut reader).unwrap(),
                Some(ViewerRequest::Input(bytes)) if bytes.as_ref() == expected
            ));
        }
        assert!(matches!(
            read_request(&mut reader).unwrap(),
            Some(ViewerRequest::Resize(actual)) if actual == size
        ));
        assert!(read_request(&mut reader).unwrap().is_none());
        assert!(write_request(&mut bytes, ViewerRequest::Resize(Resize::default())).is_err());
    }

    #[test]
    fn snapshot_and_updates_round_trip_in_order() {
        let (sender, updates) = std::sync::mpsc::channel();
        let size = Resize {
            cols: 80,
            rows: 24,
            cell_size_px: Some(CellSizePx {
                width: 8,
                height: 16,
            }),
        };
        sender.send(TerminalUpdate::Resize(size)).unwrap();
        let output = b"\x1b[31mhello\xff";
        sender
            .send(TerminalUpdate::Output(output[..].into()))
            .unwrap();
        drop(sender);

        let mut bytes = Vec::new();
        send(&mut bytes, b"readyhistory", 5, updates).unwrap();
        let mut reader = bytes.as_slice();
        assert_eq!(read_snapshot_prefix(&mut reader).unwrap(), b"ready");
        assert_eq!(read_snapshot_history(&mut reader).unwrap(), b"history");
        assert!(
            matches!(read_update(&mut reader).unwrap(), Some(TerminalUpdate::Resize(value)) if value == size)
        );
        assert!(
            matches!(read_update(&mut reader).unwrap(), Some(TerminalUpdate::Output(value)) if &*value == output)
        );
        assert!(read_update(&mut reader).unwrap().is_none());
        assert_eq!(
            read_update(&mut &[0, 2, 0, b'x'][..]).unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof,
        );
        assert_eq!(
            read_update(&mut &[0, 0xff, 0xff][..]).unwrap_err().kind(),
            io::ErrorKind::InvalidData,
        );
    }
}
