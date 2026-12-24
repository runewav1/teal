//! Cross-platform pseudo-terminal ownership.
//!
//! This is the application-facing wrapper around the vendored `portable-pty`
//! stack. It owns the master side, the child process, and (until taken) the
//! writer, while handing out cloned reader handles for a dedicated output
//! thread.
//!
//! The wrapper is intentionally platform-neutral: ConPTY on Windows and the
//! Unix PTY backend are selected by `portable-pty` at compile time. Terminal
//! identity (for example `TERM`) is the caller's responsibility, because the
//! eventual config layer owns it.

use std::io::{self, Read, Write};
use std::sync::{Arc, Mutex, PoisonError, Weak};

use portable_pty::{Child, ChildKiller, MasterPty, native_pty_system};

pub use portable_pty::{CommandBuilder, ExitStatus, PtySize};

/// Run Teal's GUI-subsystem executable inside an action PTY. On Windows a
/// console process must own ConPTY so Teal can attach to its parent's console.
pub fn session_editor_command(exe: &std::path::Path) -> CommandBuilder {
    #[cfg(windows)]
    let mut command = {
        let mut cmd = CommandBuilder::new("cmd.exe");
        cmd.args(["/d", "/v:off", "/c", "%TEAL_POPUP_EXE%"]);
        cmd.env("TEAL_POPUP_EXE", format!("\"{}\"", exe.display()));
        cmd
    };
    #[cfg(not(windows))]
    let mut command = CommandBuilder::new(exe);
    command.args(["+service", "__edit"]);
    command
}

/// A spawned process attached to a pseudo-terminal.
///
/// The child is killed on drop if it has not already exited, matching the
/// lifetime semantics a terminal surface needs.
pub struct Pty {
    master: Arc<Mutex<Box<dyn MasterPty + Send>>>,
    writer: Option<Box<dyn Write + Send>>,
    child: Box<dyn Child + Send + Sync>,
}

impl Pty {
    /// Open a new PTY and spawn `command` inside it.
    pub fn spawn(command: CommandBuilder, size: PtySize) -> anyhow::Result<Self> {
        let pair = native_pty_system().openpty(size)?;
        // Finish fallible descriptor setup before taking ownership of a child.
        let writer = pair.master.take_writer()?;
        let child = pair.slave.spawn_command(command)?;

        // The child owns the slave after spawning; keeping it open would keep
        // the PTY from reporting EOF when the child exits.
        drop(pair.slave);

        Ok(Self {
            master: Arc::new(Mutex::new(pair.master)),
            writer: Some(writer),
            child,
        })
    }

    /// Open a new PTY and spawn the platform default program.
    ///
    /// On Windows this is `%ComSpec%`; on Unix it is `$SHELL`, falling back to
    /// the password database.
    pub fn spawn_default(size: PtySize) -> anyhow::Result<Self> {
        Self::spawn(CommandBuilder::new_default_prog(), size)
    }

    /// Clone the output side of the PTY.
    ///
    /// Reading blocks until data or EOF. Move the returned handle to a
    /// dedicated reader thread; the PTY can still be resized and its child
    /// waited on from another thread.
    pub fn reader(&self) -> anyhow::Result<Box<dyn Read + Send>> {
        self.master_handle()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .try_clone_reader()
    }

    /// A pollable duplicate of the master shared by both session workers.
    #[cfg(unix)]
    pub(crate) fn poll_handle(&self) -> anyhow::Result<std::fs::File> {
        let master = self
            .master_handle()
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let master: &dyn MasterPty = master.as_ref();
        let master = master
            .downcast_ref::<portable_pty::unix::UnixMasterPty>()
            .ok_or_else(|| anyhow::anyhow!("missing Unix PTY master"))?;
        Ok(master.try_clone_output()?.as_file()?)
    }

    /// A handle the IO thread can use to resize the PTY.
    ///
    /// A resize can borrow the master, but the IO thread must not keep it
    /// alive while blocked in a write that closing the PTY would release.
    pub fn resize_handle(&self) -> PtyResize {
        PtyResize {
            master: Arc::downgrade(&self.master),
        }
    }

    fn master_handle(&self) -> &Mutex<Box<dyn MasterPty + Send>> {
        &self.master
    }

    /// Write to the PTY input.
    ///
    /// Fails with [`io::ErrorKind::BrokenPipe`] once the writer has been taken.
    pub fn write_all(&mut self, buf: &[u8]) -> io::Result<()> {
        match self.writer.as_mut() {
            Some(writer) => writer.write_all(buf),
            None => Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "pty writer has already been taken",
            )),
        }
    }

    /// Flush the PTY input.
    pub fn flush(&mut self) -> io::Result<()> {
        match self.writer.as_mut() {
            Some(writer) => writer.flush(),
            None => Ok(()),
        }
    }

    /// Take ownership of the writer, for example to move it to an input thread.
    ///
    /// Dropping the returned writer sends EOF to the child.
    pub fn take_writer(&mut self) -> Option<Box<dyn Write + Send>> {
        self.writer.take()
    }

    /// Resize the PTY. This delivers `SIGWINCH` on Unix and resizes ConPTY on
    /// Windows.
    pub fn resize(&self, size: PtySize) -> anyhow::Result<()> {
        self.resize_handle().apply(size)
    }

    /// The size currently known to the PTY backend.
    pub fn size(&self) -> anyhow::Result<PtySize> {
        self.resize_handle().query()
    }

    /// Poll the child without blocking.
    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        self.child.try_wait()
    }

    /// Wait for the child to exit.
    pub fn wait(&mut self) -> io::Result<ExitStatus> {
        self.child.wait()
    }

    /// Terminate the child.
    pub fn kill(&mut self) -> io::Result<()> {
        self.child.kill()
    }

    /// The operating-system process id, if available.
    pub fn process_id(&self) -> Option<u32> {
        self.child.process_id()
    }

    /// Clone a handle that can kill the child from another thread.
    pub fn killer(&self) -> Box<dyn ChildKiller + Send + Sync> {
        self.child.clone_killer()
    }
}

/// A `Send` handle for resizing a PTY from another thread.
///
/// The terminal IO thread can resize the master while its owning PTY is alive.
#[derive(Clone)]
pub struct PtyResize {
    master: Weak<Mutex<Box<dyn MasterPty + Send>>>,
}

impl PtyResize {
    /// Apply a new size to the child's terminal.
    pub fn apply(&self, size: PtySize) -> anyhow::Result<()> {
        self.master
            .upgrade()
            .ok_or_else(|| anyhow::anyhow!("the PTY is closed"))?
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .resize(size)?;
        Ok(())
    }

    /// The size currently known to the PTY backend.
    pub fn query(&self) -> anyhow::Result<PtySize> {
        self.master
            .upgrade()
            .ok_or_else(|| anyhow::anyhow!("the PTY is closed"))?
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get_size()
    }
}

impl Drop for Pty {
    fn drop(&mut self) {
        // The vendored children do not terminate the process on drop. A
        // terminal closing must not leave the shell running.
        if matches!(self.child.try_wait(), Ok(None)) && self.child.kill().is_ok() {
            // On Unix the hangup grace period can end in SIGKILL. That path
            // only signals the child; the exit watcher deliberately uses
            // WNOWAIT, so the PTY must reap it before losing the handle.
            #[cfg(unix)]
            let _ = self.child.wait();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resize_handle_does_not_keep_pty_open() -> anyhow::Result<()> {
        #[cfg(windows)]
        let command = CommandBuilder::new("cmd.exe");
        #[cfg(unix)]
        let command = CommandBuilder::new("/bin/sh");
        let size = PtySize {
            rows: 24,
            cols: 80,
            ..PtySize::default()
        };
        let pty = Pty::spawn(command, size)?;
        let resize = pty.resize_handle();
        assert_eq!(resize.query()?.cols, size.cols);
        drop(pty);
        assert!(resize.query().is_err());
        Ok(())
    }
}
