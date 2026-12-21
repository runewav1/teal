//! File drops share the viewer's authenticated attachment. Each frame is
//! independent so input and resizes can pass between chunks. Only the final
//! frame publishes the staged paths to the service's session loop.

use super::{ViewerRequest, connection::RemoteSink, invalid, read_payload, read_tag};
use crate::terminal::kitty::dnd::{MoveEvent, Operations};
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

const FILE: u8 = 4;
const DATA: u8 = 5;
const FINISH: u8 = 6;
const CANCEL: u8 = 7;
const CHUNK: usize = 32 * 1024;
const MAX_FILES: usize = 64;
const MAX_BYTES: usize = 64 * 1024 * 1024;

fn basename(name: &str) -> io::Result<&str> {
    if name.len() > 255
        || name.contains(['/', '\\', ':'])
        || name.chars().any(char::is_control)
        || Path::new(name).file_name().and_then(|n| n.to_str()) != Some(name)
    {
        return Err(invalid("invalid dropped filename"));
    }
    Ok(name)
}

fn send(
    paths: &[PathBuf],
    event: MoveEvent,
    mut frame: impl FnMut(u8, &[u8]) -> io::Result<()>,
) -> io::Result<()> {
    super::check_size(paths.len(), MAX_FILES)?;
    let mut remaining = MAX_BYTES;
    let mut buf = vec![0; CHUNK];
    for path in paths {
        let name = basename(
            path.file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default(),
        )?;
        if !path.is_absolute() || !path.symlink_metadata()?.is_file() {
            return Err(invalid("only regular files can be uploaded"));
        }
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
            options
                .custom_flags(windows::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT.0);
        }
        let mut input = options.open(path)?;
        let meta = input.metadata()?;
        if !meta.is_file() || meta.len() > remaining as u64 {
            return Err(invalid("expected regular files totaling at most 64 MiB"));
        }
        frame(FILE, name.as_bytes())?;
        let mut left = meta.len() as usize;
        remaining -= left;
        while left > 0 {
            let n = left.min(CHUNK);
            input.read_exact(&mut buf[..n])?;
            frame(DATA, &buf[..n])?;
            left -= n;
        }
    }
    let mut position = Vec::with_capacity(16);
    position.extend(event.cell_x.to_le_bytes());
    position.extend(event.cell_y.to_le_bytes());
    position.extend(event.pixel_x.to_le_bytes());
    position.extend(event.pixel_y.to_le_bytes());
    frame(FINISH, &position)
}

/// Only one batch at a time may use a viewer's upload stream.
pub(crate) struct Uploader {
    sink: RemoteSink,
    active: Option<std::thread::JoinHandle<()>>,
}

impl Uploader {
    pub(crate) fn new(sink: RemoteSink) -> Self {
        Self { sink, active: None }
    }

    pub(crate) fn start(&mut self, paths: &[PathBuf], event: MoveEvent) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.active.as_ref().is_none_or(|t| t.is_finished()),
            "another file drop is in progress"
        );
        let paths = paths.to_owned();
        let sink = self.sink.clone();
        self.active = Some(
            std::thread::Builder::new()
                .name("teal-file-drop".into())
                .spawn(move || {
                    if let Err(err) = send(&paths, event, |tag, bytes| sink.file_frame(tag, bytes))
                    {
                        let _ = sink.file_frame(CANCEL, &[]);
                        eprintln!("teal: upload failed: {err}");
                    }
                })?,
        );
        Ok(())
    }
}

#[derive(Debug)]
pub struct Staged {
    dir: tempfile::TempDir,
    pub(crate) paths: Vec<PathBuf>,
    bytes: usize,
    pub(crate) event: MoveEvent,
}

#[derive(Default)]
pub(crate) struct Store(Vec<Arc<Staged>>);

impl Store {
    pub(crate) fn retain(&mut self, batch: Arc<Staged>) -> bool {
        let files: usize = self.0.iter().map(|b| b.paths.len()).sum();
        let bytes: usize = self.0.iter().map(|b| b.bytes).sum();
        if files + batch.paths.len() > 4 * MAX_FILES || bytes + batch.bytes > 4 * MAX_BYTES {
            return false;
        }
        self.0.push(batch);
        true
    }
}

#[derive(Default)]
pub(super) struct Receiver {
    file: Option<File>,
    batch: Option<Staged>,
    failed: bool,
}

impl Receiver {
    pub(super) fn read(
        &mut self,
        reader: &mut impl Read,
    ) -> io::Result<Option<ViewerRequest<'static>>> {
        while let Some(tag) = read_tag(reader)? {
            if !matches!(tag, FILE | DATA | FINISH | CANCEL) {
                return super::request_with_tag(reader, tag).map(Some);
            }
            let mut len = [0; 2];
            reader.read_exact(&mut len)?;
            if tag == CANCEL {
                if len != [0, 0] {
                    return Err(invalid("invalid file drop cancellation"));
                }
                *self = Self::default();
                continue;
            }
            let bytes = read_payload(reader, u16::from_le_bytes(len).into(), CHUNK)?;
            match tag {
                FINISH => {
                    self.file = None;
                    let pending = std::mem::take(self);
                    if let Some(mut batch) = pending.batch
                        && bytes.len() == 16
                    {
                        batch.event.cell_x = u32::from_le_bytes(bytes[0..4].try_into().unwrap());
                        batch.event.cell_y = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
                        batch.event.pixel_x =
                            i32::from_le_bytes(bytes[8..12].try_into().unwrap()).max(0);
                        batch.event.pixel_y =
                            i32::from_le_bytes(bytes[12..16].try_into().unwrap()).max(0);
                        return Ok(Some(ViewerRequest::Files(Arc::new(batch))));
                    }
                }
                _ if self.failed => {}
                _ => {
                    if let Err(err) = self.append(tag, &bytes) {
                        // Drain the failed batch without losing the attached shell.
                        *self = Self {
                            failed: true,
                            ..Default::default()
                        };
                        eprintln!("teal: could not stage file drop: {err}");
                    }
                }
            }
        }
        Ok(None)
    }

    fn append(&mut self, tag: u8, bytes: &[u8]) -> io::Result<()> {
        if tag == DATA {
            let batch = self
                .batch
                .as_mut()
                .ok_or_else(|| invalid("missing filename"))?;
            batch.bytes += bytes.len();
            super::check_size(batch.bytes, MAX_BYTES)?;
            return self.file.as_mut().unwrap().write_all(bytes);
        }
        let name = basename(std::str::from_utf8(bytes).map_err(|_| invalid("invalid filename"))?)?;
        if self.batch.is_none() {
            let mut builder = tempfile::Builder::new();
            builder.prefix("teal-drop-");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                builder.permissions(std::fs::Permissions::from_mode(0o700));
            }
            self.batch = Some(Staged {
                dir: builder.tempdir()?,
                paths: Vec::new(),
                bytes: 0,
                event: MoveEvent {
                    cell_x: 0,
                    cell_y: 0,
                    pixel_x: 0,
                    pixel_y: 0,
                    operations: Operations {
                        copy: true,
                        ..Default::default()
                    },
                },
            });
        }
        let batch = self.batch.as_mut().unwrap();
        super::check_size(batch.paths.len() + 1, MAX_FILES)?;
        // Separate directories preserve duplicate basenames without overwriting.
        let parent = batch.dir.path().join(batch.paths.len().to_string());
        std::fs::create_dir(&parent)?;
        let path = parent.join(name);
        self.file = Some(File::create_new(&path)?);
        batch.paths.push(path);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::attachment::{write_request, write_tagged_bytes};

    fn position() -> MoveEvent {
        MoveEvent {
            cell_x: 2,
            cell_y: 4,
            pixel_x: 21,
            pixel_y: 80,
            operations: Operations {
                copy: true,
                ..Default::default()
            },
        }
    }

    #[test]
    fn staged_batch_preserves_binary_data_and_interleaved_input() -> io::Result<()> {
        let source = tempfile::tempdir()?;
        let path = source.path().join("hello '日本語'.png");
        let empty = source.path().join("empty");
        let data = vec![0xff; CHUNK + 7];
        std::fs::write(&path, &data)?;
        std::fs::write(&empty, [])?;
        let mut wire = Vec::new();
        let mut interrupt = true;
        send(
            &[path.clone(), empty, path.clone()],
            position(),
            |tag, bytes| {
                write_tagged_bytes(&mut wire, tag, bytes)?;
                if tag == DATA && interrupt {
                    interrupt = false;
                    write_request(&mut wire, ViewerRequest::Input(b"key"[..].into()))?;
                }
                Ok(())
            },
        )?;
        let mut receiver = Receiver::default();
        let mut stream = wire.as_slice();
        assert!(
            matches!(receiver.read(&mut stream)?, Some(ViewerRequest::Input(key)) if key.as_ref() == b"key")
        );
        let Some(ViewerRequest::Files(batch)) = receiver.read(&mut stream)? else {
            panic!()
        };
        assert_eq!(batch.event, position());
        assert_eq!(batch.paths.len(), 3);
        assert_ne!(batch.paths[0], batch.paths[2]);
        assert_eq!(batch.paths[0].file_name(), path.file_name());
        assert_eq!(std::fs::read(&batch.paths[0])?, data);
        assert_eq!(std::fs::metadata(&batch.paths[1])?.len(), 0);
        let staged = batch.paths[2].clone();
        let mut store = Store::default();
        assert!(store.retain(batch));
        assert_eq!(std::fs::read(&staged)?, data);
        drop(store);
        assert!(!staged.exists());
        Ok(())
    }

    #[test]
    fn unsafe_and_cancelled_drops_do_not_publish_or_break_input() -> io::Result<()> {
        for name in [
            "", ".", "..", "../x", "a\\b", "/tmp/x", "a:b", "a\nb", "\x1b",
        ] {
            assert!(basename(name).is_err());
        }
        let mut wire = Vec::new();
        for (tag, data) in [
            (FILE, &b"ok"[..]),
            (CANCEL, b""),
            (FILE, b"../bad"),
            (DATA, b"abc"),
            (FINISH, &[0; 16]),
        ] {
            write_tagged_bytes(&mut wire, tag, data)?;
        }
        write_request(&mut wire, ViewerRequest::Input(b"x"[..].into()))?;
        let mut receiver = Receiver::default();
        assert!(matches!(
            receiver.read(&mut wire.as_slice())?,
            Some(ViewerRequest::Input(_))
        ));
        assert!(receiver.batch.is_none());
        Ok(())
    }
}
