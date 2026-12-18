//! OpenSSH transport for an interactive attachment.

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, Weak, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

use super::{self as attachment, Selection, ViewerRequest};
use crate::session::{SessionEvent, SessionEvents, TerminalUpdate};
use crate::terminal::terminal::Resize;
use crate::termio::{self, Termio};

const START_FAILED: i32 = 125;
const MISSING_TEAL: i32 = 127;

/// Only local, fixed strings may be rendered directly into the invoking pane.
#[derive(Debug, PartialEq)]
pub(crate) enum AttachError {
    MissingTeal,
    StartFailed,
    TimedOut,
    InvalidSnapshot,
    Closed,
}

impl std::fmt::Display for AttachError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::MissingTeal => "teal is not installed on the remote (or is inaccessible via ssh)",
            Self::StartFailed => "Could not start or contact the remote Teal service; run `teal +service start` on the target for details",
            Self::TimedOut => "SSH attachment timed out; check authentication and `teal +service status` on the target",
            Self::InvalidSnapshot => "Invalid Teal snapshot; check Teal versions and make sure remote shell startup scripts write nothing to stdout",
            Self::Closed => "SSH closed before Teal sent a snapshot; check authentication and `teal +service status` on the target",
        })
    }
}

impl std::error::Error for AttachError {}

// OpenSSH joins the remote arguments into a command for the login shell.
// Keep session names outside the script, as positional parameters to sh.
// `start` probes the service first and waits for readiness on a cold start.
// Only the bridge may read stdin or write to the binary stdout stream.
fn bootstrap() -> String {
    let missing = AttachError::MissingTeal;
    format!(
        "/bin/sh -c 'bin=$(command -v teal); \
         [ -f \"$bin\" ] && [ -x \"$bin\" ] || {{ echo \"{missing}\" >&2; exit {MISSING_TEAL}; }}; \
         \"$bin\" +service start </dev/null >/dev/null || exit {START_FAILED}; \
         exec \"$bin\" +service bridge \"$@\"' teal"
    )
}

/// Build the OpenSSH command shared by the diagnostic CLI and GUI viewer.
pub(crate) fn command(host: &str, selection: Selection) -> Result<Command> {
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
        &bootstrap(),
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
        Self::open_command(command(host, selection)?)
            .with_context(|| format!("could not attach to the Teal service on {host}"))
    }

    fn open_command(command: Command) -> Result<Self> {
        // Allow time for interactive authentication, service startup and the
        // ready snapshot. History transfer and live sessions have no deadline.
        Self::open_with_timeout(command, Duration::from_secs(120))
    }

    fn open_with_timeout(mut command: Command, timeout: Duration) -> Result<Self> {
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
        // ChildStdout has no portable read timeout. On timeout Process::drop
        // kills and reaps ssh, releasing the blocked reader.
        let stdout = process.0.stdout.take().expect("ssh stdout is piped");
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("teal-ssh-handshake".into())
            .spawn(move || {
                let _ = tx.send(read_handshake(stdout));
            })
            .context("failed to start SSH handshake reader")?;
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
                anyhow::bail!("SSH handshake reader stopped")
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

fn read_handshake(stdout: ChildStdout) -> Result<Option<(Vec<u8>, Updates)>> {
    let mut reader = BufReader::with_capacity(64 * 1024, stdout);
    if reader
        .fill_buf()
        .context("failed to read from SSH")?
        .is_empty()
    {
        return Ok(None);
    }
    let (snapshot, interleaved) = attachment::read_snapshot_prefix_with_mode(&mut reader)
        .context(AttachError::InvalidSnapshot)?;
    Ok(Some((snapshot, Updates(reader, interleaved))))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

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
    start) echo "Teal service running"; exit "${START_STATUS:-0}" ;;
    bridge) shift 2; printf '%s\n' "$@" ;;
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
        assert_eq!(output.stdout, format!("--id\n{name}\n").as_bytes());

        let mut shell = remote(dir.path(), Selection::NewIfBusy);
        assert_eq!(shell.output().unwrap().stdout, b"--new-if-busy\n");
        let failed = shell.env("START_STATUS", "42").output().unwrap();
        assert_eq!(failed.status.code(), Some(START_FAILED));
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

impl Process {
    // EOF can precede delivery of the SSH exit status, or a stuck child
    // may close stdout without exiting at all.
    fn startup_error(&mut self, grace: Duration) -> std::io::Result<AttachError> {
        let deadline = Instant::now() + grace;
        loop {
            if let Some(status) = self.0.try_wait()? {
                return Ok(match status.code() {
                    Some(MISSING_TEAL) => AttachError::MissingTeal,
                    Some(START_FAILED) => AttachError::StartFailed,
                    _ => AttachError::Closed,
                });
            }
            if Instant::now() >= deadline {
                return Ok(AttachError::TimedOut);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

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
pub struct Updates(BufReader<ChildStdout>, bool);

impl Updates {
    pub(crate) fn spawn_reader(
        mut self,
        termio: Weak<Mutex<Termio>>,
        wake: impl Fn() + Send + 'static,
        events: SessionEvents,
        closed: Arc<AtomicU8>,
    ) -> Result<()> {
        std::thread::Builder::new()
            .name("teal-ssh-reader".into())
            .spawn(move || {
                let result = self.apply_to_viewer(termio, wake);
                closed.store(if result.is_ok() { 1 } else { 2 }, Ordering::Release);
                if let Err(error) = result {
                    events.send_event(SessionEvent::Error(error.to_string()));
                }
                events.send_event(SessionEvent::Closed);
            })
            .context("failed to start SSH attachment reader")?;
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
            let source: &mut dyn std::io::Read = if self.1 {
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
        while let Some(update) = self.read()? {
            apply_live_update(&termio, &wake, update)?;
        }
        Ok(())
    }

    /// Read the history payload that follows the ready snapshot prefix.
    pub fn read_history(&mut self) -> std::io::Result<Vec<u8>> {
        if self.1 {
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
    update: TerminalUpdate,
) -> std::io::Result<()> {
    let Some(handle) = termio.upgrade() else {
        return Ok(());
    };
    let mut termio = termio::lock(&handle);
    match update {
        TerminalUpdate::Output(bytes) => termio.feed(&bytes),
        TerminalUpdate::Resize(size) => termio.resize_viewer(size).map_err(|error| {
            std::io::Error::other(format!("invalid SSH terminal resize: {error:?}"))
        })?,
    }
    drop(termio);
    wake();
    Ok(())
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
