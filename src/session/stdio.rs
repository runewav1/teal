//! Action processes with raw byte streams and no operating-system terminal.

use std::io;
use std::process::{Child, ChildStdin, Command, Stdio};

use anyhow::{Context, Result};

use crate::io_thread::ResizeSink;
use crate::pty::{CommandBuilder, ExitStatus, PtySize};

pub(super) struct Process(Child);

pub(super) fn spawn(
    builder: CommandBuilder,
    size: PtySize,
) -> Result<(Process, io::PipeReader, ChildStdin)> {
    let (program, args) = builder
        .get_argv()
        .split_first()
        .context("missing action command")?;
    let mut command = Command::new(program);
    command
        .args(args)
        .env_clear()
        .envs(builder.iter_full_env_as_str());
    if let Some(dir) = builder.get_cwd() {
        command.current_dir(dir);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use windows::Win32::System::Threading::CREATE_NO_WINDOW;
        command.creation_flags(CREATE_NO_WINDOW.0);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    // Share one pipe so diagnostics appear in order with normal output.
    let (reader, output) = io::pipe()?;
    let mut child = Process(
        command
            .env("COLUMNS", size.cols.to_string())
            .env("LINES", size.rows.to_string())
            .stdin(Stdio::piped())
            .stdout(output.try_clone()?)
            .stderr(output)
            .spawn()?,
    );
    let input = child.0.stdin.take().context("missing action stdin")?;
    Ok((child, reader, input))
}

impl Process {
    pub(super) fn id(&self) -> u32 {
        self.0.id()
    }

    pub(super) fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        Ok(self.0.try_wait()?.map(Into::into))
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        if self.0.kill().is_ok() {
            let _ = self.0.wait();
        }
    }
}

// Teal still resizes the emulator. Pipes have no kernel terminal size;
// actions can query the current grid through `+api --self context`.
pub(super) struct NoResize;

impl ResizeSink for NoResize {
    fn resize(&self, _: PtySize) -> Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::*;
    use std::io::{IsTerminal, Write};

    #[test]
    fn stdio_roundtrip() -> Result<()> {
        const CHILD: &str = "TEAL_STDIO_TEST_CHILD";
        if std::env::var_os(CHILD).is_some() {
            assert!(!io::stdin().is_terminal());
            assert!(!io::stdout().is_terminal());
            assert_eq!(std::env::var("COLUMNS")?, "80");
            assert_eq!(std::env::var("LINES")?, "24");
            // Ask the emulator for its cursor position over the same stream
            // that supplies keyboard input. No line discipline or echo.
            print!("\x1b[2J\x1b[3;4H\x1b[6n");
            io::stdout().flush()?;
            let mut reply = [0; 6];
            io::stdin().read_exact(&mut reply)?;
            assert_eq!(&reply, b"\x1b[3;4R");
            eprint!("\x1b[32m日本語\x1b[0m");
            print!("\x1b]2;ready\x07");
            io::stdout().flush()?;
            io::stdin().read_exact(&mut reply[..1])?;
            assert_eq!(reply[0], b'q');
            return Ok(());
        }
        let mut command = CommandBuilder::new(std::env::current_exe()?);
        command.args([
            "--exact",
            "session::stdio::tests::stdio_roundtrip",
            "--nocapture",
        ]);
        command.env(CHILD, "1");
        let config = Config::default();
        let (sender, receiver) = std::sync::mpsc::channel();
        let mut session = Session::spawn_inner(
            80,
            24,
            1,
            1,
            SessionEvents::Headless { sender, id: None },
            terminal_options(&config),
            command,
            Surface::Stdio,
            #[cfg(windows)]
            false,
            Some(&config),
        )?;
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut sent = false;
        loop {
            receiver.recv_timeout(deadline.saturating_duration_since(Instant::now()))?;
            session.drain_headless();
            if let Some(status) = session.try_wait()? {
                assert!(
                    sent && status.success(),
                    "{}",
                    session.capture_text(Capture::Region(Tag::Screen), true, false)?
                );
                return Ok(());
            }
            if !sent && session.title().as_deref() == Some("ready") {
                assert_eq!(
                    session
                        .capture_text(Capture::Region(Tag::Screen), true, false)?
                        .trim(),
                    "日本語"
                );
                session.resize(100, 30)?;
                session.write_input(b"q")?;
                sent = true;
            }
        }
    }
}
