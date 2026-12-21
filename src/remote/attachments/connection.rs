//! Restore and stream a viewer over a remote transport.

use std::io::{BufRead, BufReader, Write};
#[cfg(all(test, unix))]
use std::process::Command;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, Weak, mpsc};
use std::time::Duration;

use anyhow::{Context, Result};

use super::{self as attachment, ViewerRequest};
use crate::config::app::SshBackend;
use crate::remote::prompt::Prompt;
pub use crate::remote::transport::Process;
use crate::remote::transport::{Reader, Transport, Writer};
use crate::session::{SessionEvent, SessionEvents, TerminalUpdate};
use crate::terminal::terminal::Resize;
use crate::termio::{self, Termio};

/// Only local, fixed strings may be rendered directly into the invoking pane.
#[derive(Debug, PartialEq)]
pub(crate) enum AttachError {
    Native,
    MissingTeal,
    StartFailed,
    TimedOut,
    InvalidSnapshot,
    HostKey,
    Authentication,
    Unsupported,
    Unreachable,
    Closed,
}

impl std::fmt::Display for AttachError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Native => "Teal connection failed. Check the address, session name and listener.",
            Self::MissingTeal => "teal is not installed on the remote (or is inaccessible via ssh)",
            Self::StartFailed => "Could not start or contact the remote Teal service; check the target Teal installation",
            Self::TimedOut => "SSH connection timed out; check authentication and the remote host",
            Self::InvalidSnapshot => "Invalid Teal snapshot; check Teal versions and make sure remote shell startup scripts write nothing to stdout",
            Self::HostKey => "SSH host key verification failed. Verify the server fingerprint and known_hosts entry.",
            Self::Authentication => "SSH authentication failed. Check your key, agent or credentials.",
            Self::Unsupported => "Unsupported SSH configuration. Set ssh-backend = openssh to use system SSH.",
            Self::Unreachable => "Could not connect to the SSH server. Check the host, port and network.",
            Self::Closed => "SSH closed before Teal sent a snapshot; check authentication and the target service",
        })
    }
}

impl std::error::Error for AttachError {}

fn fatal_ssh_error(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<AttachError>(),
        Some(
            AttachError::HostKey
                | AttachError::Authentication
                | AttachError::Unsupported
                | AttachError::Unreachable
                | AttachError::TimedOut
        )
    )
}

/// One viewer and the two halves of its attachment stream.
pub struct Connection {
    pub process: Process,
    pub input: Input,
    pub updates: Updates,
    pub snapshot: Vec<u8>,
}

impl Connection {
    /// Connect and wait for the remote terminal snapshot. Call on a
    /// worker: authentication and snapshot receipt can block.
    pub fn open(host: &str, id: Option<attachment::SessionName>) -> Result<Self> {
        let state = attachment::state::State::new((80, 24, 1, 1), &Default::default());
        Self::open_with_backend(host, id, SshBackend::default(), Prompt::Terminal, &state)
    }

    pub(crate) fn open_with_backend(
        host: &str,
        id: Option<attachment::SessionName>,
        backend: SshBackend,
        prompt: Prompt,
        state: &attachment::state::State,
    ) -> Result<Self> {
        let frame = state.frame()?;
        let selection = id.map_or(attachment::Selection::NewIfBusy, |id| {
            attachment::Selection::Existing(Some(id))
        });
        let start = std::time::Instant::now();
        let timeout = Duration::from_secs(120);
        let result = match backend {
            SshBackend::Embedded => {
                Self::open_embedded(host, &selection, prompt, start, timeout, &frame)
            }
            SshBackend::OpenSsh => {
                Self::attach_ssh(host, selection, backend, prompt, start, timeout, &frame)
            }
        };
        result.with_context(|| format!("could not attach to the Teal service on {host}"))
    }

    fn open_embedded(
        host: &str,
        selection: &attachment::Selection,
        prompt: Prompt,
        start: std::time::Instant,
        timeout: Duration,
        frame: &[u8],
    ) -> Result<Self> {
        let store = crate::remote::quic::Store::local()?;
        let identity = store.identity()?;
        let bootstrap =
            match crate::remote::ssh::bootstrap_quic(host, &identity.token(), prompt.clone()) {
                Ok(bootstrap) => bootstrap,
                Err(error) if fatal_ssh_error(&error) => return Err(error),
                Err(_) => {
                    return Self::attach_ssh(
                        host,
                        selection.clone(),
                        SshBackend::Embedded,
                        prompt,
                        start,
                        timeout,
                        frame,
                    );
                }
            };
        let quic = crate::remote::quic::identity::decode(&bootstrap.server).and_then(|server| {
            let client = crate::remote::quic::Client::new(&bootstrap.address, identity, server);
            let transport = client.attach(selection.clone(), frame)?;
            Self::handshake(transport, timeout.saturating_sub(start.elapsed()))
        });
        match quic {
            Ok(connection) => Ok(connection),
            Err(_) => bootstrap.open_ssh(selection.clone()).and_then(|transport| {
                Self::ssh_handshake(transport, frame, timeout.saturating_sub(start.elapsed()))
            }),
        }
    }

    fn attach_ssh(
        host: &str,
        selection: attachment::Selection,
        backend: SshBackend,
        prompt: Prompt,
        start: std::time::Instant,
        timeout: Duration,
        frame: &[u8],
    ) -> Result<Self> {
        let transport = Transport::open(host, selection, backend, prompt)?;
        Self::ssh_handshake(transport, frame, timeout.saturating_sub(start.elapsed()))
    }

    fn ssh_handshake(mut transport: Transport, frame: &[u8], timeout: Duration) -> Result<Self> {
        if transport
            .input
            .write_all(frame)
            .and_then(|_| transport.input.flush())
            .is_err()
        {
            return Err(transport
                .process
                .startup_error(timeout.min(Duration::from_secs(1)))?
                .into());
        }
        Self::handshake(transport, timeout)
    }

    #[cfg(all(test, unix))]
    fn open_command(command: Command) -> Result<Self> {
        // Allow time for interactive authentication, service startup and the
        // ready snapshot. History transfer and live sessions have no deadline.
        Self::open_with_timeout(command, Duration::from_secs(120))
    }

    #[cfg(all(test, unix))]
    fn open_with_timeout(command: Command, timeout: Duration) -> Result<Self> {
        Self::handshake(Transport::system(command)?, timeout)
    }

    pub(crate) fn handshake(
        Transport {
            mut process,
            input,
            output,
        }: Transport,
        timeout: Duration,
    ) -> Result<Self> {
        let input = Input(input);
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("teal-remote-handshake".into())
            .spawn(move || {
                let _ = tx.send(read_handshake(output));
            })
            .context("failed to start remote handshake reader")?;
        let (snapshot, updates) = match rx.recv_timeout(timeout) {
            Ok(Ok(Some(ready))) => ready,
            Ok(Ok(None)) => {
                drop(input);
                return Err(process
                    .startup_error(timeout.min(Duration::from_secs(1)))?
                    .into());
            }
            Ok(Err(error)) => return Err(error),
            Err(mpsc::RecvTimeoutError::Timeout) => anyhow::bail!(AttachError::TimedOut),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                anyhow::bail!("remote handshake reader stopped")
            }
        };
        Ok(Self {
            process,
            input,
            updates,
            snapshot,
        })
    }
}

fn read_handshake(stdout: Reader) -> Result<Option<(Vec<u8>, Updates)>> {
    let mut reader = BufReader::with_capacity(64 * 1024, stdout);
    if reader
        .fill_buf()
        .context("failed to read remote snapshot")?
        .is_empty()
    {
        return Ok(None);
    }
    let (snapshot, version) = attachment::read_snapshot_prefix_with_mode(&mut reader)
        .context(AttachError::InvalidSnapshot)?;
    Ok(Some((snapshot, Updates(reader, version))))
}

#[cfg(all(test, unix))]
mod tests {
    use super::attachment::Selection;
    use super::*;
    use crate::remote::ssh::{START_FAILED, command};
    use std::process::Stdio;
    use std::time::Instant;

    // Reproduce sshd's login-shell invocation without a network or credentials.
    fn remote(path: &std::path::Path, selection: Selection) -> Command {
        let ssh = command("test-host", selection).unwrap();
        let script = ssh
            .get_args()
            .skip_while(|arg| *arg != "test-host")
            .skip(1)
            .map(|arg| arg.to_str().unwrap())
            .collect::<Vec<_>>()
            .join(" ");
        let mut shell = Command::new("/bin/sh");
        shell.env("PATH", path).args(["-c", &script]);
        shell
    }

    #[test]
    fn bootstrap_reports_missing_binary_to_cli_and_viewer() {
        let dir = tempfile::tempdir().unwrap();
        let mut shell = remote(dir.path(), Selection::NewIfBusy);
        let output = shell.output().unwrap();
        assert_eq!(output.status.code(), Some(127));
        assert!(output.stdout.is_empty());
        assert_eq!(
            output.stderr,
            format!("{}\n", AttachError::MissingTeal).as_bytes()
        );
        // Some shells also resolve files that lack execute permission.
        std::fs::write(dir.path().join("teal"), b"").unwrap();
        shell.stderr(Stdio::null());
        assert_eq!(
            Connection::open_command(shell)
                .err()
                .unwrap()
                .downcast::<AttachError>()
                .unwrap(),
            AttachError::MissingTeal
        );
    }

    #[test]
    fn bootstrap_preserves_bridge_arguments_and_stream() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("teal");
        std::fs::write(
            &bin,
            r#"#!/bin/sh
test "$1" = +service || exit 2
case "$2" in
    bridge) shift 2; test -z "$FAIL" || exit 125; printf '%s\n' "$@" ;;
    *) exit 3 ;;
esac
"#,
        )
        .unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o700)).unwrap();
        let name = "user's $(echo injected); $HOME";
        let selection = Selection::Existing(Some(name.parse().unwrap()));
        let output = remote(dir.path(), selection).output().unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, format!("--v2\n--id\n{name}\n").as_bytes());

        let mut shell = remote(dir.path(), Selection::NewIfBusy);
        assert_eq!(shell.output().unwrap().stdout, b"--v2\n--new-if-busy\n");
        let failed = shell.env("FAIL", "1").output().unwrap();
        assert_eq!(failed.status.code(), Some(i32::from(START_FAILED)));
        assert!(failed.stdout.is_empty());
        assert_eq!(
            Connection::open_command(shell)
                .err()
                .unwrap()
                .downcast::<AttachError>()
                .unwrap(),
            AttachError::StartFailed
        );
    }

    #[test]
    fn handshake_bounds_silent_partial_and_closed_streams() {
        for script in [
            "exec sleep 10",
            "printf TEAL; exec sleep 10",
            "exec >&-; exec sleep 10",
        ] {
            let mut command = Command::new("/bin/sh");
            command.args(["-c", script]);
            let start = Instant::now();
            let err = Connection::open_with_timeout(command, Duration::from_millis(100))
                .err()
                .unwrap();
            assert_eq!(
                err.downcast::<AttachError>().unwrap(),
                AttachError::TimedOut
            );
            assert!(start.elapsed() < Duration::from_secs(5));
        }
    }

    #[test]
    fn shell_banner_reports_invalid_snapshot_without_echoing_remote_text() {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "printf 'remote banner\\nTEALATT3'"]);
        let err = Connection::open_command(command).err().unwrap();
        assert_eq!(
            err.downcast_ref::<AttachError>(),
            Some(&AttachError::InvalidSnapshot)
        );
        assert!(!err.to_string().contains("remote banner"));
    }

    #[test]
    fn subprocess_without_snapshot_reports_attachment_failure() {
        let mut command = std::process::Command::new("/bin/sh");
        command.args(["-c", "exit 1"]);
        let error = Connection::open_command(command).err().unwrap();
        assert!(error.to_string().contains("target service"));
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

/// The write half, owned by the same worker for input and resize requests.
pub struct Input(Writer);

impl Input {
    pub fn resize(&mut self, size: Resize) -> std::io::Result<()> {
        attachment::write_request(&mut self.0, ViewerRequest::Resize(size))
    }

    pub(crate) fn into_sink(self) -> RemoteSink {
        RemoteSink(Arc::new(Mutex::new(self)))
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
pub struct Updates(BufReader<Reader>, [u8; 8]);

impl Updates {
    pub(crate) fn supports_file_drops(&self) -> bool {
        &self.1 == attachment::FILE_VERSION
    }

    pub(crate) fn spawn_reader(
        mut self,
        termio: Weak<Mutex<Termio>>,
        wake: impl Fn() + Send + 'static,
        events: SessionEvents,
        closed: Arc<AtomicU8>,
    ) -> Result<()> {
        std::thread::Builder::new()
            .name("teal-remote-reader".into())
            .spawn(move || {
                let result = self.apply_to_viewer(termio, wake);
                closed.store(if result.is_ok() { 1 } else { 2 }, Ordering::Release);
                if let Err(error) = result {
                    events.send_event(SessionEvent::Error(error.to_string()));
                }
                events.send_event(SessionEvent::Closed);
            })
            .context("failed to start remote attachment reader")?;
        Ok(())
    }

    fn apply_to_viewer(&mut self, termio: Weak<Mutex<Termio>>, wake: impl Fn()) -> Result<()> {
        let Some(handle) = termio.upgrade() else {
            return Ok(());
        };
        let mut decoder = termio::lock(&handle).begin_history();
        drop(handle);
        let update = |update| apply_live_update(&termio, &wake, update);
        {
            let length = attachment::read_history_length(&mut self.0)?;
            let mut history = crate::terminal::snapshot::HistoryReader::new(length);
            let mut interleaved = attachment::history::HistoryStream {
                source: &mut self.0,
                update,
                remaining: length,
                chunk_remaining: 0,
            };
            let source: &mut dyn std::io::Read = if &self.1 != attachment::VERSION {
                &mut interleaved
            } else {
                interleaved.source
            };
            let mut unit = Vec::new();
            loop {
                history.read_unit(source, &mut unit)?;
                let Some(handle) = termio.upgrade() else {
                    return Ok(());
                };
                let more = termio::lock(&handle).apply_history_unit(&mut decoder, &unit)?;
                wake();
                if !more {
                    anyhow::ensure!(history.is_empty(), "trailing terminal attachment history");
                    break;
                }
            }
        }
        attachment::read_live(&mut self.0, |update| {
            apply_live_update(&termio, &wake, update)
        })?;
        Ok(())
    }

    /// Read the history payload that follows the ready snapshot prefix.
    pub fn read_history(&mut self) -> std::io::Result<Vec<u8>> {
        if &self.1 != attachment::VERSION {
            return Err(attachment::invalid(
                "history contains interleaved live updates",
            ));
        }
        attachment::read_snapshot_history(&mut self.0)
    }

    pub fn read(&mut self) -> std::io::Result<Option<TerminalUpdate>> {
        attachment::read_update(&mut self.0)
    }
}

fn apply_live_update(
    termio: &Weak<Mutex<Termio>>,
    wake: &impl Fn(),
    update: TerminalUpdate<impl AsRef<[u8]>>,
) -> std::io::Result<()> {
    let Some(handle) = termio.upgrade() else {
        return Ok(());
    };
    let mut termio = termio::lock(&handle);
    match update {
        TerminalUpdate::Theme(theme) => termio.apply_viewer_theme(&theme),
        TerminalUpdate::Output(bytes) => termio.feed(bytes.as_ref()),
        TerminalUpdate::Resize(size) => termio.resize_viewer(size).map_err(|error| {
            std::io::Error::other(format!("invalid remote terminal resize: {error:?}"))
        })?,
    }
    drop(termio);
    wake();
    Ok(())
}

/// Both handles are used by the same IO worker.
#[derive(Clone)]
pub(crate) struct RemoteSink(Arc<Mutex<Input>>);

impl RemoteSink {
    pub(super) fn file_frame(&self, tag: u8, bytes: &[u8]) -> std::io::Result<()> {
        let mut input = self.0.lock().unwrap();
        attachment::write_tagged_bytes(&mut input.0, tag, bytes)?;
        input.flush()
    }
}

impl Write for RemoteSink {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().write(bytes)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.0.lock().unwrap().flush()
    }
}

impl crate::io_thread::ResizeSink for RemoteSink {
    fn theme(&self, theme: crate::session::Theme) -> Result<()> {
        attachment::write_request(&mut self.0.lock().unwrap().0, ViewerRequest::Theme(theme))?;
        Ok(())
    }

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
