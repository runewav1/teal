//! Transport-independent streams for a service-owned terminal.
//!
//! An attachment starts with a version marker and the live snapshot, followed
//! by ordered output and resize frames. In the reverse direction, the viewer
//! sends input bytes and resize requests. EOF ends the attachment, not the PTY.

use std::io::{self, IoSlice, Read, Write};
use std::process::Command;

use crate::session::TerminalUpdate;
use crate::terminal::terminal::{CellSizePx, Resize, Terminal};
use crate::terminal::{snapshot, stream, stream_terminal};

pub(crate) mod queue;
pub use queue::UpdateReceiver;

const VERSION: &[u8; 8] = b"TEALATT2";
const MAX_SNAPSHOT: usize = 128 * 1024 * 1024;
const MAX_OUTPUT: usize = crate::session::PTY_READ_SIZE;

/// One encoded snapshot, split at the READY record.
pub struct EncodedSnapshot {
    pub bytes: Vec<u8>,
    pub ready_len: usize,
}

/// The session's one-based slot in the host's session list.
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
}

/// Build the OpenSSH command shared by the diagnostic CLI and GUI viewer.
pub(crate) fn ssh_command(host: &str, selection: Selection) -> anyhow::Result<Command> {
    anyhow::ensure!(
        !host.is_empty() && !host.starts_with('-') && !host.chars().any(char::is_whitespace),
        "expected an SSH host alias or user@host"
    );
    let mut ssh = Command::new("ssh");
    ssh.args([
        "-T",
        // Scrollback snapshots contain repeated cell data. Compress the
        // attachment stream so history clears sooner and live output can follow.
        "-C",
        "-o",
        "RemoteCommand=none",
        "--",
        host,
        "teal",
        "+service",
        "bridge",
    ]);
    match selection {
        Selection::Existing(Some(name)) => {
            // OpenSSH passes the remote command through the login shell.
            let name = name.to_string();
            let quoted = format!("'{}'", name.replace('\'', "'\\''"));
            ssh.args(["--id", &quoted]);
        }
        Selection::Existing(None) => {}
        Selection::NewIfBusy => {
            ssh.arg("--new-if-busy");
        }
    }
    Ok(ssh)
}

/// Read-only replica of the service's terminal for presentation and input
/// encoding. Only the service's parser has a PTY reply hook.
pub struct ViewerTerminal {
    // The handler points into the boxed terminal, so the stream drops first.
    stream: stream_terminal::Stream,
    terminal: Box<Terminal>,
}

fn snapshot_decode_options() -> snapshot::DecodeOptions {
    snapshot::DecodeOptions {
        max_continuation_bytes: crate::termio::ATTACH_CONTINUATION_LIMIT,
        compress_history: true,
        ..Default::default()
    }
}

impl ViewerTerminal {
    fn from_decoded(mut decoded: snapshot::Decoded) -> Self {
        let continuation = decoded.continuation.bytes().to_vec();
        let mut terminal = Box::new(decoded.to_owned());
        // SAFETY: the terminal is boxed and outlives the stream.
        let handler = unsafe { terminal.vt_handler() };
        let mut options = stream::Options::new(handler);
        options.allocator = true;
        let mut stream = stream_terminal::Stream::new(options);
        stream.next_slice_with(&continuation, &mut terminal);
        Self { stream, terminal }
    }

    /// Restore the complete snapshot and replay its unfinished parser sequence.
    pub fn restore(bytes: &[u8]) -> anyhow::Result<Self> {
        let decoded = snapshot::decode_exact(bytes, snapshot_decode_options())
            .map_err(|error| anyhow::anyhow!("invalid terminal attachment snapshot: {error:?}"))?;
        Ok(Self::from_decoded(decoded))
    }

    /// Restore the renderable prefix through READY before scrollback arrives.
    pub fn restore_ready(bytes: &[u8]) -> anyhow::Result<Self> {
        let mut decoder = snapshot::Decoder::init(bytes);
        let decoded = decoder
            .ready(snapshot_decode_options())
            .map_err(|error| anyhow::anyhow!("invalid terminal attachment snapshot: {error:?}"))?;
        Ok(Self::from_decoded(decoded))
    }

    /// Apply the history payload that follows the READY prefix.
    pub fn apply_history(&mut self, bytes: &[u8]) -> anyhow::Result<()> {
        snapshot::decode_history(bytes, &mut self.terminal, snapshot_decode_options())
            .map_err(|error| anyhow::anyhow!("invalid terminal attachment history: {error:?}"))
    }

    /// Apply an update in the order it arrived from the owner.
    pub fn apply(&mut self, update: TerminalUpdate) -> anyhow::Result<()> {
        match update {
            TerminalUpdate::Output(bytes) => {
                self.stream.next_slice_with(&bytes, &mut self.terminal);
            }
            TerminalUpdate::Resize(size) => {
                self.stream
                    .handler_mut()
                    .rebind_terminal(&mut self.terminal);
                self.stream.handler.resize(size).map_err(|error| {
                    anyhow::anyhow!("invalid terminal attachment resize: {error:?}")
                })?;
            }
        }
        Ok(())
    }

    /// Terminal state used to encode viewer input.
    pub fn terminal(&self) -> &Terminal {
        &self.terminal
    }

    /// Refresh a renderer's viewport from the replica.
    pub fn update_render_state(&mut self, state: &mut crate::terminal::render::RenderState) {
        state.update(&mut self.terminal);
    }

    pub(crate) fn into_parts(self) -> (stream_terminal::Stream, Box<Terminal>) {
        (self.stream, self.terminal)
    }
}

/// A request from the controlling viewer.
#[derive(Debug, Clone)]
pub enum ViewerRequest<'a> {
    /// Terminal input bytes, already encoded by the viewer.
    Input(std::borrow::Cow<'a, [u8]>),
    /// Request a new terminal size.
    Resize(Resize),
}

/// Progress of an attach request from the service's owner loop.
#[cfg(unix)]
pub enum AttachProgress {
    Ready(Vec<u8>),
    Done(anyhow::Result<(PtyId, crate::session::AttachedTerminal)>),
}

/// Requests delivered by the private bridge to the service's owner loop.
#[cfg(unix)]
#[derive(Debug, Clone)]
pub enum OwnerRequest {
    Attach {
        selection: Selection,
        progress: std::sync::mpsc::Sender<AttachProgress>,
    },
    Control {
        id: PtyId,
        viewer: crate::session::Viewer,
        request: ViewerRequest<'static>,
        reply: std::sync::mpsc::Sender<anyhow::Result<()>>,
    },
    Detach {
        id: PtyId,
        viewer: crate::session::Viewer,
    },
}

/// Write a viewer request. Split large input into independently bounded frames.
pub fn write_request(mut writer: impl Write, request: ViewerRequest<'_>) -> io::Result<()> {
    match request {
        ViewerRequest::Input(bytes) => {
            for chunk in bytes.chunks(MAX_OUTPUT) {
                write_bytes(&mut writer, chunk)?;
            }
        }
        ViewerRequest::Resize(size) => write_resize(&mut writer, size)?,
    }
    writer.flush()
}

/// Read the next viewer request, or `None` on an orderly disconnect.
pub fn read_request(reader: &mut impl Read) -> io::Result<Option<ViewerRequest<'static>>> {
    Ok(read_update(reader)?.map(|frame| match frame {
        TerminalUpdate::Output(bytes) => ViewerRequest::Input(bytes.into_vec().into()),
        TerminalUpdate::Resize(size) => ViewerRequest::Resize(size),
    }))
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
    check_size(ready.len(), MAX_SNAPSHOT)?;
    writer.write_all(VERSION)?;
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
        match update {
            TerminalUpdate::Output(bytes) => write_bytes(&mut writer, &bytes)?,
            TerminalUpdate::Resize(size) => write_resize(&mut writer, size)?,
        }
        writer.flush()?;
    }
    Ok(())
}

fn write_bytes(writer: &mut impl Write, bytes: &[u8]) -> io::Result<()> {
    check_size(bytes.len(), MAX_OUTPUT)?;
    let [low, high] = (bytes.len() as u16).to_le_bytes();
    let header = [0, low, high];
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
    frame[0] = 1;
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
    let mut version = [0; VERSION.len()];
    reader.read_exact(&mut version)?;
    if &version != VERSION {
        return Err(invalid("unsupported Teal attachment version"));
    }
    let mut length = [0; 4];
    reader.read_exact(&mut length)?;
    read_payload(reader, u32::from_le_bytes(length) as usize, MAX_SNAPSHOT)
}

/// Read the scrollback history payload that follows the READY prefix.
pub fn read_snapshot_history(reader: &mut impl Read) -> io::Result<Vec<u8>> {
    let mut length = [0; 4];
    reader.read_exact(&mut length)?;
    read_payload(reader, u32::from_le_bytes(length) as usize, MAX_SNAPSHOT)
}

/// Read one update, returning `None` on EOF between frames.
pub fn read_update(reader: &mut impl Read) -> io::Result<Option<TerminalUpdate>> {
    let mut tag = [0];
    loop {
        match reader.read(&mut tag) {
            Ok(0) => return Ok(None),
            Ok(_) => break,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    let update = match tag[0] {
        0 => {
            let mut length = [0; 2];
            reader.read_exact(&mut length)?;
            let bytes = read_payload(reader, usize::from(u16::from_le_bytes(length)), MAX_OUTPUT)?;
            TerminalUpdate::Output(bytes.into_boxed_slice())
        }
        1 => {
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
        _ => return Err(invalid("unknown Teal attachment update")),
    };
    Ok(Some(update))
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
