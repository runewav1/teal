//! Resolve a shell drop on the transfer worker. Terminal reports describe
//! prompt state, but only the kernel supplies the destination directory.
use super::*;
use crate::session::Viewer;
use crate::terminal::{page::SemanticContent, screen_set::Key};
use crate::termio::{self, Termio};
use rustix::fs::{CWD, RenameFlags, renameat_with};
use std::fs;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::sync::Mutex;

pub(super) struct Shell {
    pid: u32,
    terminal: Weak<Mutex<Termio>>,
}

impl Store {
    pub(crate) fn for_pty(pty: &crate::pty::Pty, terminal: &Arc<Mutex<Termio>>) -> Self {
        let mut store = Self::default();
        store.shell = pty.process_id().map(|pid| Shell {
            pid,
            terminal: Arc::downgrade(terminal),
        });
        store
    }
}

pub(super) struct Destination<'a> {
    shell: &'a Shell,
    viewer: &'a Viewer,
    dir: File,
    pub(super) path: PathBuf,
}

impl Shell {
    pub(super) fn destination<'a>(&'a self, viewer: &'a Viewer) -> Option<Destination<'a>> {
        {
            let terminal = self.terminal.upgrade()?;
            let state = termio::lock(&terminal);
            let screens = &state.terminal().screens;
            // Row markings can outlive OSC 133;C. Only use current cursor state.
            if !state.has_viewer(viewer)
                || screens.active_key() != Key::Primary
                || !matches!(
                    screens.active().cursor.semantic_content,
                    SemanticContent::Input | SemanticContent::Prompt
                )
            {
                return None;
            }
        }
        // /proc/PID/stat fields 5 and 8: process group and foreground group.
        // The parenthesized command name may itself contain spaces or ')'.
        let stat = fs::read_to_string(format!("/proc/{}/stat", self.pid)).ok()?;
        let mut fields = stat.rsplit_once(')')?.1.split_whitespace();
        let group = fields.nth(2)?.parse::<u32>().ok()?;
        if group != self.pid || fields.nth(2)?.parse::<u32>().ok()? != group {
            return None;
        }
        let dir = File::open(format!("/proc/{}/cwd", self.pid)).ok()?;
        // A different user must not be able to substitute our staging directory.
        let metadata = dir.metadata().ok()?;
        // SAFETY: geteuid only reads the calling process's effective uid.
        let uid = unsafe { libc::geteuid() };
        let trusted_owner = metadata.uid() == 0 || metadata.uid() == uid;
        let shared = metadata.mode() & 0o022 != 0 && metadata.mode() & 0o1000 == 0;
        if !trusted_owner || shared {
            return None;
        }
        let path = fs::read_link(fd_path(&dir)).ok()?;
        if !path.is_absolute() || path.to_str()?.chars().any(char::is_control) {
            return None;
        }
        Some(Destination {
            shell: self,
            viewer,
            dir,
            path,
        })
    }
}

fn fd_path(dir: &File) -> PathBuf {
    format!("/proc/self/fd/{}", dir.as_raw_fd()).into()
}

impl Destination<'_> {
    pub(super) fn stage(&self) -> io::Result<TempDir> {
        tempfile::Builder::new()
            .prefix(".teal-")
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(fd_path(&self.dir))
    }

    pub(super) fn publish(&self, files: &mut [Arc<StagedFile>]) -> Result<()> {
        let current = self
            .shell
            .destination(self.viewer)
            .context("shell prompt changed")?;
        let before = self.dir.metadata()?;
        let after = current.dir.metadata()?;
        ensure!(
            self.path == current.path && before.dev() == after.dev() && before.ino() == after.ino(),
            "shell directory changed"
        );
        for entry in files {
            if entry.dir.is_none() {
                continue;
            }
            let file = Arc::get_mut(entry).context("shared pending upload")?;
            let name = &file.key().context("missing upload key")?.name;
            let path = self.path.join(publish_file(&self.dir, &file.path, name)?);
            file.published(path)?;
        }
        Ok(())
    }
}

fn publish_file(dir: &File, source: &Path, name: &str) -> Result<String> {
    let path = Path::new(name);
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .context("invalid filename")?;
    let suffix = &name[stem.len()..];
    let mut candidate = name.to_owned();
    for index in 1..=10_000 {
        match renameat_with(CWD, source, dir, candidate.as_str(), RenameFlags::NOREPLACE) {
            Ok(()) => return Ok(candidate),
            Err(rustix::io::Errno::EXIST) => {
                let tail = format!(" ({index}){suffix}");
                let room = 255usize.saturating_sub(tail.len());
                candidate = if room == 0 {
                    format!("upload ({index})")
                } else {
                    format!("{}{tail}", &stem[..stem.floor_char_boundary(room)])
                };
            }
            Err(err) => return Err(io::Error::from(err).into()),
        }
    }
    bail!("too many filename collisions")
}
