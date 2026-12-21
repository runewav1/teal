//! One independent bidirectional stream per drop. A viewer ticket selects
//! the PTY, never a name or a destination path supplied by the sender.
//! After the ticket and position, each entry is (u8 name length, UTF-8
//! basename, u64 byte count, raw bytes). A zero name length commits the batch.

use super::{OwnerRequest, ViewerRequest, owner};
use crate::remote::transport::OpenTransfer;
use crate::session::{SessionEvent, SessionEvents};
use crate::terminal::kitty::dnd::{MoveEvent, Operations};
use anyhow::{Context, Result, ensure};
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak, mpsc};

mod download;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Direction {
    Upload,
    Download,
}

impl Direction {
    pub(crate) fn command(self) -> &'static str {
        match self {
            Self::Upload => "upload-v1",
            Self::Download => "download-v1",
        }
    }
    pub(crate) fn parse(command: &str) -> Option<Self> {
        [Self::Upload, Self::Download]
            .into_iter()
            .find(|d| d.command() == command)
    }
    pub(crate) fn subcommand(self) -> &'static str {
        match self {
            Self::Upload => "__upload",
            Self::Download => "__download",
        }
    }
}
const CHUNK: usize = 64 * 1024;
// Bound metadata and the eventual terminal input, independently of file sizes.
const MAX_FILES: usize = 64;
// Leave worker capacity for terminal attachments even during bulk uploads.
static TRANSFERS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(8);

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Ticket(pub(super) [u8; 16]);

impl std::fmt::Debug for Ticket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Ticket(..)")
    }
}

impl Ticket {
    pub(super) fn new() -> Result<Self> {
        let mut bytes = [0; 16];
        getrandom::fill(&mut bytes)
            .map_err(|e| anyhow::anyhow!("cannot issue viewer ticket: {e}"))?;
        Ok(Self(bytes))
    }

    pub(super) fn read(reader: &mut impl Read) -> io::Result<Self> {
        let mut bytes = [0; 16];
        reader.read_exact(&mut bytes)?;
        Ok(Self(bytes))
    }
}

fn basename(name: &str) -> Result<&str> {
    ensure!(
        name.len() <= 255
            && !name.contains(['/', '\\'])
            && !name.chars().any(char::is_control)
            && !(cfg!(windows) && name.contains(':'))
            && Path::new(name).file_name().and_then(|n| n.to_str()) == Some(name),
        "invalid dropped filename"
    );
    Ok(name)
}

fn source(path: &Path) -> Result<File> {
    ensure!(
        path.is_absolute() && path.symlink_metadata()?.is_file(),
        "only regular files can be transferred"
    );
    let mut options = File::options();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(windows::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT.0);
    }
    let file = options.open(path)?;
    ensure!(file.metadata()?.is_file(), "expected a regular file");
    Ok(file)
}

pub(crate) struct Uploader {
    open: OpenTransfer,
    ticket: Ticket,
    alive: Arc<()>,
    active: Option<std::thread::JoinHandle<()>>,
}

impl Uploader {
    pub(crate) fn new(ticket: Ticket, open: OpenTransfer) -> Self {
        Self {
            ticket,
            open,
            alive: Arc::new(()),
            active: None,
        }
    }

    pub(crate) fn start(&mut self, paths: &[PathBuf], event: Option<MoveEvent>) -> Result<()> {
        ensure!(
            self.active.as_ref().is_none_or(|t| t.is_finished()),
            "another file drop is in progress"
        );
        ensure!(
            (1..=MAX_FILES).contains(&paths.len()),
            "drop 1 to {MAX_FILES} files at a time"
        );
        let (open, ticket, alive) = (self.open.clone(), self.ticket, Arc::downgrade(&self.alive));
        let paths = paths.to_owned();
        self.active = Some(
            std::thread::Builder::new()
                .name("teal-file-drop".into())
                .spawn(move || {
                    let result = open(Direction::Upload).and_then(|mut stream| {
                        send(
                            &mut stream.input,
                            &mut stream.output,
                            ticket,
                            &paths,
                            event,
                            alive,
                        )
                    });
                    if let Err(err) = result {
                        crate::drag::upload_error(&err);
                    }
                })?,
        );
        Ok(())
    }
}

fn ack(reader: &mut impl Read) -> Result<()> {
    let mut code = [0];
    reader
        .read_exact(&mut code)
        .context("host closed the transfer")?;
    match code[0] {
        1 => Ok(()),
        2 => anyhow::bail!("insufficient space on the host"),
        _ => anyhow::bail!("host rejected the file drop"),
    }
}

fn send(
    out: &mut impl Write,
    reply: &mut impl Read,
    ticket: Ticket,
    paths: &[PathBuf],
    event: Option<MoveEvent>,
    alive: Weak<()>,
) -> Result<()> {
    out.write_all(&ticket.0)?;
    out.flush()?;
    ack(reply)?;
    if let Some(event) = event {
        write_position(out, event)?;
    } else {
        // Clipboard pastes have no pointer. Reserve an impossible position
        // in upload-v1 so a paste never synthesizes a Kitty drop at (0, 0).
        out.write_all(&PASTE_POSITION)?;
    }
    send_files(out, reply, paths, || alive.strong_count() != 0)?;
    ack(reply)
}

fn write_position(out: &mut impl Write, event: MoveEvent) -> io::Result<()> {
    out.write_all(&event.cell_x.to_le_bytes())?;
    out.write_all(&event.cell_y.to_le_bytes())?;
    out.write_all(&event.pixel_x.to_le_bytes())?;
    out.write_all(&event.pixel_y.to_le_bytes())?;
    out.flush()
}

fn send_files(
    out: &mut impl Write,
    reply: &mut impl Read,
    paths: &[PathBuf],
    active: impl Fn() -> bool,
) -> Result<()> {
    ensure!((1..=MAX_FILES).contains(&paths.len()), "invalid file count");
    let mut buf = vec![0; CHUNK];
    for path in paths {
        let name = basename(
            path.file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default(),
        )?;
        let mut file = source(path)?;
        let mut left = file.metadata()?.len();
        out.write_all(&[name.len() as u8])?;
        out.write_all(name.as_bytes())?;
        out.write_all(&left.to_le_bytes())?;
        out.flush()?;
        ack(reply)?;
        while left > 0 {
            ensure!(active(), "viewer closed");
            let n = left.min(CHUNK as u64) as usize;
            file.read_exact(&mut buf[..n])?;
            out.write_all(&buf[..n])?;
            // The QUIC writer batches writes until flush.
            out.flush()?;
            left -= n as u64;
        }
    }
    ensure!(active(), "viewer closed");
    out.write_all(&[0])?;
    out.flush()?;
    Ok(())
}

#[derive(Debug)]
pub struct Staged {
    _dir: tempfile::TempDir,
    pub(crate) paths: Vec<PathBuf>,
    pub(crate) event: Option<MoveEvent>,
}

fn respond(writer: &mut impl Write, code: u8) -> io::Result<()> {
    writer.write_all(&[code])?;
    writer.flush()
}

#[cfg(unix)]
fn available(file: &File) -> io::Result<u64> {
    use std::os::fd::AsRawFd;
    let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: file owns a live descriptor and success initializes stat.
    let stat = unsafe {
        if libc::fstatvfs(file.as_raw_fd(), stat.as_mut_ptr()) != 0 {
            return Err(io::Error::last_os_error());
        }
        stat.assume_init()
    };
    #[allow(clippy::unnecessary_cast)]
    Ok((stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64))
}

// Zero cells and negative pixels. Older upload-v1 readers clamp this to
// the origin, preserving their normal drop behavior.
const PASTE_POSITION: [u8; 16] = [
    0, 0, 0, 0, 0, 0, 0, 0, 255, 255, 255, 255, 255, 255, 255, 255,
];

fn receive(input: &mut impl Read, reply: &mut impl Write) -> Result<Staged> {
    let event = read_position(input)?;
    receive_files(input, reply, event)
}

fn read_position(input: &mut impl Read) -> io::Result<Option<MoveEvent>> {
    let mut position = [0; 16];
    input.read_exact(&mut position)?;
    if position == PASTE_POSITION {
        return Ok(None);
    }
    Ok(Some(MoveEvent {
        cell_x: u32::from_le_bytes(position[..4].try_into().unwrap()),
        cell_y: u32::from_le_bytes(position[4..8].try_into().unwrap()),
        pixel_x: i32::from_le_bytes(position[8..12].try_into().unwrap()).max(0),
        pixel_y: i32::from_le_bytes(position[12..].try_into().unwrap()).max(0),
        operations: Operations {
            copy: true,
            ..Default::default()
        },
    }))
}

fn receive_files(
    input: &mut impl Read,
    reply: &mut impl Write,
    event: Option<MoveEvent>,
) -> Result<Staged> {
    let mut builder = tempfile::Builder::new();
    builder.prefix("teal-drop-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    let dir = builder.tempdir()?;
    let mut paths = Vec::new();
    loop {
        let mut len = [0];
        input.read_exact(&mut len)?;
        if len[0] == 0 {
            ensure!(!paths.is_empty(), "empty file drop");
            return Ok(Staged {
                _dir: dir,
                paths,
                event,
            });
        }
        ensure!(paths.len() < MAX_FILES, "too many files in drop");
        let mut name = vec![0; usize::from(len[0])];
        input.read_exact(&mut name)?;
        let name = basename(std::str::from_utf8(&name)?)?;
        let mut size = [0; 8];
        input.read_exact(&mut size)?;
        let size = u64::from_le_bytes(size);
        // Separate directories preserve duplicate basenames without overwriting.
        let parent = dir.path().join(paths.len().to_string());
        std::fs::create_dir(&parent)?;
        let path = parent.join(name);
        let mut file = File::create_new(&path)?;
        #[cfg(unix)]
        if size > available(&file)? {
            respond(reply, 2)?;
            anyhow::bail!("insufficient disk space");
        }
        respond(reply, 1)?;
        ensure!(
            io::copy(&mut input.take(size), &mut file)? == size,
            "truncated file"
        );
        paths.push(path);
    }
}

pub(crate) fn serve(
    direction: Direction,
    mut input: impl Read,
    mut output: impl Write,
    events: SessionEvents,
) -> Result<()> {
    let _permit = TRANSFERS
        .try_acquire()
        .context("too many simultaneous transfers")?;
    owner::write_frame(&mut output, b"ok\n")?;
    let ticket = Ticket::read(&mut input)?;
    let (reply, response) = mpsc::channel();
    ensure!(
        events.send_event(SessionEvent::Attachment(OwnerRequest::Transfer {
            ticket,
            reply
        })),
        "service closed"
    );
    let (id, viewer) = response
        .recv_timeout(owner::ATTACH_TIMEOUT)?
        .context("viewer disconnected")?;
    respond(&mut output, 1)?;
    if direction == Direction::Download {
        let position = read_position(&mut input)?.context("drag requires a pointer position")?;
        let (reply, response) = mpsc::channel();
        ensure!(
            events.send_event(SessionEvent::Attachment(OwnerRequest::Drag {
                id,
                viewer,
                position,
                reply
            })),
            "service closed"
        );
        let request = response.recv_timeout(owner::ATTACH_TIMEOUT)??;
        return download::serve(&mut input, &mut output, request);
    }
    let batch = receive(&mut input, &mut output)?;
    let (reply, response) = mpsc::channel();
    ensure!(
        events.send_event(SessionEvent::Attachment(OwnerRequest::Control {
            id,
            viewer,
            request: ViewerRequest::Files(Arc::new(batch)),
            reply,
        })),
        "service closed"
    );
    ensure!(
        response.recv_timeout(owner::ATTACH_TIMEOUT)??.is_none(),
        "unexpected deferred drop"
    );
    respond(&mut output, 1)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn remote_staged_paths_use_bracketed_paste_when_enabled() -> Result<()> {
        use crate::attachment::ViewerRequest;
        use crate::session::Session;
        use std::time::{Duration, Instant};

        let source = tempfile::tempdir()?;
        let path = source.path().join("photo 日本.png");
        let drop_event = MoveEvent {
            cell_x: 1,
            cell_y: 2,
            pixel_x: 9,
            pixel_y: 34,
            operations: Operations {
                copy: true,
                ..Default::default()
            },
        };
        for (event, bracketed) in [(None, true), (Some(drop_event), true), (None, false)] {
            let capture = tempfile::tempdir()?;
            let input = capture.path().join("pty-input");
            let mut text = format!("'{}'", path.display());
            if event.is_some() {
                text.push(' ');
            }
            let expected = if bracketed {
                format!("\x1b[200~{text}\x1b[201~")
            } else {
                text
            };
            let script = format!(
                "stty raw -echo; head -c {} > '{}'",
                expected.len(),
                input.display()
            );
            let (sender, _receiver) = mpsc::channel();
            let mut session = Session::spawn_headless(
                80,
                24,
                sender,
                &Default::default(),
                Some(&["/bin/sh".into(), "-c".into(), script]),
            )?;
            let attached = session.attach()?;
            let deadline = Instant::now() + Duration::from_secs(5);
            while !input.exists() {
                anyhow::ensure!(Instant::now() < deadline, "child did not start");
                std::thread::sleep(Duration::from_millis(10));
            }
            if bracketed {
                session.feed_output(b"\x1b[?2004h");
            }
            let staged_dir = tempfile::tempdir()?;
            let batch = Arc::new(Staged {
                _dir: staged_dir,
                paths: vec![path.clone()],
                event,
            });
            session.apply_viewer_request(&attached.viewer, ViewerRequest::Files(batch))?;
            while input.metadata()?.len() < expected.len() as u64 {
                anyhow::ensure!(Instant::now() < deadline, "paste did not reach the PTY");
                std::thread::sleep(Duration::from_millis(10));
            }
            assert_eq!(std::fs::read(&input)?, expected.as_bytes());
        }
        Ok(())
    }

    #[test]
    fn clipboard_upload_preserves_files_without_a_drop_target() -> Result<()> {
        let source = tempfile::tempdir()?;
        let path = source.path().join("report '日本語'.bin");
        std::fs::write(&path, b"\0\xff")?;
        let ticket = Ticket::new()?;
        let mut wire = Vec::new();
        let alive = Arc::new(());
        send(
            &mut wire,
            &mut &[1; 3][..],
            ticket,
            std::slice::from_ref(&path),
            None,
            Arc::downgrade(&alive),
        )?;
        let mut input = wire.as_slice();
        assert_eq!(Ticket::read(&mut input)?, ticket);
        let batch = receive(&mut input, &mut io::sink())?;
        assert_eq!(batch.event, None);
        assert_ne!(batch.paths[0], path);
        assert_eq!(batch.paths[0].file_name(), path.file_name());
        assert_eq!(std::fs::read(&batch.paths[0])?, b"\0\xff");
        Ok(())
    }

    #[test]
    fn arbitrary_binary_files_keep_names_and_lifetime() -> Result<()> {
        let source = tempfile::tempdir()?;
        let path = source.path().join("hello '日本語'.unknown");
        let empty = source.path().join("no-extension");
        let data: Vec<_> = (0..=255u8).cycle().take(CHUNK + 7).collect();
        std::fs::write(&path, &data)?;
        std::fs::write(&empty, [])?;
        let event = MoveEvent {
            cell_x: 2,
            cell_y: 4,
            pixel_x: 21,
            pixel_y: 80,
            operations: Operations {
                copy: true,
                ..Default::default()
            },
        };
        let ticket = Ticket::new()?;
        let mut wire = Vec::new();
        let alive = Arc::new(());
        send(
            &mut wire,
            &mut &[1; 5][..],
            ticket,
            &[path.clone(), empty, path.clone()],
            Some(event),
            Arc::downgrade(&alive),
        )?;
        let mut input = wire.as_slice();
        assert_eq!(Ticket::read(&mut input)?, ticket);
        let batch = receive(&mut input, &mut io::sink())?;
        assert_eq!(batch.event, Some(event));
        assert_eq!(batch.paths.len(), 3);
        assert_ne!(batch.paths[0], batch.paths[2]);
        assert_eq!(batch.paths[0].file_name(), path.file_name());
        assert_eq!(std::fs::read(&batch.paths[0])?, data);
        assert_eq!(std::fs::metadata(&batch.paths[1])?.len(), 0);
        let staged = batch.paths[2].clone();
        assert_eq!(std::fs::read(&staged)?, data);
        drop(batch);
        assert!(!staged.exists());
        assert!(receive(&mut &wire[16..wire.len() - 1], &mut io::sink()).is_err());
        Ok(())
    }

    #[test]
    fn unsafe_names_and_incomplete_files_are_rejected() {
        for name in ["", ".", "..", "../x", "a\\b", "/tmp/x", "a\nb", "\x1b"] {
            assert!(basename(name).is_err());
        }
        let mut wire = vec![0; 16];
        wire.extend(b"\x01a");
        wire.extend(10u64.to_le_bytes());
        wire.extend(b"short");
        assert!(receive(&mut wire.as_slice(), &mut io::sink()).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn oversized_declared_file_is_rejected_before_reading_contents() {
        let mut wire = vec![0; 16];
        wire.extend(b"\x01a");
        wire.extend(u64::MAX.to_le_bytes());
        let mut reply = Vec::new();
        assert!(receive(&mut wire.as_slice(), &mut reply).is_err());
        assert_eq!(reply, [2]);
    }
}
