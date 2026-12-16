//! OpenSSH transport for an interactive attachment.

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Stdio};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};

use crate::attachment::{self, ViewerRequest};
use crate::session::TerminalUpdate;
use crate::terminal::terminal::Resize;

/// One OpenSSH process and the two halves of its attachment stream.
pub struct Connection {
    pub process: Process,
    pub input: Input,
    pub updates: Updates,
    pub snapshot: Vec<u8>,
}

impl Connection {
    /// Start OpenSSH and wait for the remote terminal snapshot. Call on a
    /// worker: authentication and snapshot receipt can block.
    pub fn open(host: &str, id: Option<attachment::SessionName>) -> Result<Self> {
        let selection = id.map_or(attachment::Selection::NewIfBusy, |id| {
            attachment::Selection::Existing(Some(id))
        });
        Self::open_command(attachment::ssh_command(host, selection)?)
            .with_context(|| format!("could not attach to the Teal service on {host}"))
    }

    fn open_command(mut command: std::process::Command) -> Result<Self> {
        // An SSH viewer uses pipes. OpenSSH must not allocate a separate
        // console window when the GUI itself was launched without a console.
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            use windows::Win32::System::Console::GetConsoleCP;
            use windows::Win32::System::Threading::CREATE_NO_WINDOW;
            // SAFETY: This only queries the calling process's console.
            if unsafe { GetConsoleCP() } == 0 {
                command.creation_flags(CREATE_NO_WINDOW.0);
            }
        }
        let mut process = Process(
            command
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .context("failed to start system ssh")?,
        );
        let input = Input(process.0.stdin.take().expect("ssh stdin is piped"));
        let mut updates = Updates(BufReader::with_capacity(
            64 * 1024,
            process.0.stdout.take().expect("ssh stdout is piped"),
        ));
        anyhow::ensure!(
            !updates
                .0
                .fill_buf()
                .context("failed to read from SSH")?
                .is_empty(),
            "SSH closed before Teal sent a snapshot; check the SSH error above and run `teal +service status` on the target"
        );
        let snapshot = attachment::read_snapshot_prefix(&mut updates.0)
            .context("failed to read the terminal snapshot")?;
        Ok(Self {
            process,
            input,
            updates,
            snapshot,
        })
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn subprocess_without_snapshot_reports_attachment_failure() {
        let mut command = std::process::Command::new("/bin/sh");
        command.args(["-c", "exit 1"]);
        let error = Connection::open_command(command).err().unwrap();
        assert!(error.to_string().contains("teal +service status"));
    }

    #[test]
    fn subprocess_attachment_exchanges_frames_and_closes_on_drop() {
        let mut command = std::process::Command::new("/bin/sh");
        // Stand in for SSH: send a split snapshot, then echo the binary input
        // frames unchanged so either direction can be decoded by the test.
        command.args([
            "-c",
            r"printf 'TEALATT2\001\000\000\000s\001\000\000\000h'; exec cat",
        ]);
        let Connection {
            process,
            mut input,
            mut updates,
            snapshot,
        } = Connection::open_command(command).unwrap();
        assert_eq!(snapshot, b"s");
        assert_eq!(updates.read_history().unwrap(), b"h");
        input.write_all(b"hello").unwrap();
        assert!(matches!(
            updates.read().unwrap(),
            Some(TerminalUpdate::Output(bytes)) if &*bytes == b"hello"
        ));
        let size = Resize {
            cols: 100,
            rows: 30,
            cell_size_px: None,
        };
        input.resize(size).unwrap();
        assert!(matches!(
            updates.read().unwrap(),
            Some(TerminalUpdate::Resize(actual)) if actual == size
        ));
        drop(process);
        assert!(updates.read().unwrap().is_none());
    }
}

/// Dropping the attachment closes the local SSH process, not the remote PTY.
pub struct Process(Child);

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The write half, owned by the same worker for input and resize requests.
pub struct Input(ChildStdin);

impl Input {
    pub fn resize(&mut self, size: Resize) -> std::io::Result<()> {
        attachment::write_request(&mut self.0, ViewerRequest::Resize(size))
    }

    pub(crate) fn into_sink(self) -> SshSink {
        SshSink(Arc::new(Mutex::new(self)))
    }
}

impl Write for Input {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        attachment::write_request(&mut self.0, ViewerRequest::Input(bytes.into()))?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

/// The read half. EOF means the viewer is disconnected.
pub struct Updates(BufReader<ChildStdout>);

impl Updates {
    /// Read the history payload that follows the ready snapshot prefix.
    pub fn read_history(&mut self) -> std::io::Result<Vec<u8>> {
        attachment::read_snapshot_history(&mut self.0)
    }

    pub fn read(&mut self) -> std::io::Result<Option<TerminalUpdate>> {
        attachment::read_update(&mut self.0)
    }
}

/// Both handles are used by the same IO worker.
#[derive(Clone)]
pub(crate) struct SshSink(Arc<Mutex<Input>>);

impl Write for SshSink {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().write(bytes)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.0.lock().unwrap().flush()
    }
}

impl crate::io_thread::ResizeSink for SshSink {
    fn resize(&self, size: crate::pty::PtySize) -> Result<()> {
        use crate::terminal::terminal::CellSizePx;
        self.0.lock().unwrap().resize(Resize {
            rows: size.rows,
            cols: size.cols,
            cell_size_px: Some(CellSizePx {
                width: u32::from((size.pixel_width / size.cols).max(1)),
                height: u32::from((size.pixel_height / size.rows).max(1)),
            }),
        })?;
        Ok(())
    }
}
