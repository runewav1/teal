//! SSH channels carry a single binary attachment in each direction.

use std::io::{Read, Write};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use super::attachments::{Selection, ssh::AttachError};
use anyhow::{Context, Result};

pub(crate) const START_FAILED: u8 = 125;
const MISSING_TEAL: i32 = 127;

pub(crate) fn validate(host: &str) -> Result<()> {
    anyhow::ensure!(
        !host.is_empty()
            && !host.starts_with('-')
            && !host.chars().any(|c| c.is_whitespace() || c.is_control()),
        "expected an SSH host alias or user@host"
    );
    Ok(())
}

// Both clients send this exact command to the remote login shell. Session
// names must remain positional arguments outside the fixed bootstrap script.
fn bootstrap(selection: Selection) -> String {
    let missing = AttachError::MissingTeal;
    let mut script = format!(
        "/bin/sh -c 'bin=$(command -v teal); \
         [ -f \"$bin\" ] && [ -x \"$bin\" ] || {{ echo \"{missing}\" >&2; exit {MISSING_TEAL}; }}; \
         exec \"$bin\" +service bridge \"$@\"' teal"
    );
    match selection {
        Selection::Existing(Some(name)) => {
            script.push_str(" --id '");
            script.push_str(&name.to_string().replace('\'', "'\\''"));
            script.push('\'');
        }
        Selection::Existing(None) => {}
        Selection::NewIfBusy => script.push_str(" --new-if-busy"),
    }
    script
}

pub(crate) fn command(host: &str, selection: Selection) -> Result<Command> {
    validate(host)?;
    let mut ssh = Command::new("ssh");
    ssh.args([
        "-T",
        "-C",
        "-o",
        "RemoteCommand=none",
        "--",
        host,
        &bootstrap(selection),
    ]);
    Ok(ssh)
}

pub(crate) type Reader = Box<dyn Read + Send>;
pub(crate) type Writer = Box<dyn Write + Send>;

pub(crate) struct Transport {
    pub process: Process,
    pub input: Writer,
    pub output: Reader,
}

impl Transport {
    pub(crate) fn system(mut command: Command) -> Result<Self> {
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
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .context("failed to start system ssh")?;
        Ok(Self {
            input: Box::new(child.stdin.take().expect("ssh stdin is piped")),
            output: Box::new(child.stdout.take().expect("ssh stdout is piped")),
            process: Process(child),
        })
    }
}

/// Dropping this guard disconnects the viewer, leaving the remote PTY alive.
pub struct Process(Child);

impl Process {
    pub(crate) fn startup_error(&mut self, grace: Duration) -> std::io::Result<AttachError> {
        // EOF can precede the SSH exit status, or a stuck child may close
        // stdout without exiting at all.
        let deadline = Instant::now() + grace;
        loop {
            if let Some(status) = self.0.try_wait()? {
                return Ok(exit_error(status.code()));
            }
            if Instant::now() >= deadline {
                return Ok(AttachError::TimedOut);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

fn exit_error(code: Option<i32>) -> AttachError {
    match code {
        Some(MISSING_TEAL) => AttachError::MissingTeal,
        Some(code) if code == i32::from(START_FAILED) => AttachError::StartFailed,
        _ => AttachError::Closed,
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
