//! SSH channels carry a single binary attachment in each direction.

use std::io::{Read, Write};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use super::attachments::{Selection, ssh::AttachError};
use crate::config::app::SshBackend;
use crate::remote::prompt::Prompt;
use anyhow::{Context, Result};

mod auth;
mod embedded;
mod target;
mod trust;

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

/// Binary diagnostic CLI. Keep stdout free of prompts and bootstrap messages.
pub(crate) fn relay(host: &str, selection: Selection) -> Result<u8> {
    let Transport {
        process,
        mut input,
        mut output,
    } = Transport::open(host, selection, SshBackend::Embedded, Prompt::Terminal)?;
    std::thread::Builder::new()
        .name("teal-ssh-stdin".into())
        .spawn(move || {
            let _ = std::io::copy(&mut std::io::stdin().lock(), &mut input);
        })?;
    let mut stdout = std::io::stdout().lock();
    let mut buffer = [0; 64 * 1024];
    loop {
        let n = output.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        stdout.write_all(&buffer[..n])?;
        stdout.flush()?;
    }
    let Guard::Embedded(channel) = &process.0 else {
        unreachable!()
    };
    let status = channel
        .status()
        .context("SSH closed without an exit status")?;
    if status != 0 {
        eprintln!("teal: {}", exit_error(Some(status)));
    }
    Ok(u8::try_from(status).unwrap_or(1))
}

pub(crate) struct Transport {
    pub process: Process,
    pub input: Writer,
    pub output: Reader,
}

impl Transport {
    pub(crate) fn open(
        host: &str,
        selection: Selection,
        backend: SshBackend,
        prompt: Prompt,
    ) -> Result<Self> {
        match backend {
            SshBackend::OpenSsh => Self::system(command(host, selection)?),
            SshBackend::Embedded => {
                validate(host)?;
                embedded::open(host, bootstrap(selection), prompt)
            }
        }
    }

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
            process: Process(Guard::System(child)),
        })
    }
}

/// Dropping this guard disconnects the viewer, leaving the remote PTY alive.
pub struct Process(Guard);

enum Guard {
    System(Child),
    Embedded(embedded::Channel),
}

impl Process {
    pub(crate) fn startup_error(&mut self, grace: Duration) -> std::io::Result<AttachError> {
        // EOF can precede the SSH exit status, or a stuck child may close
        // stdout without exiting at all.
        let child = match &mut self.0 {
            Guard::System(child) => child,
            Guard::Embedded(channel) => return Ok(exit_error(channel.status())),
        };
        let deadline = Instant::now() + grace;
        loop {
            if let Some(status) = child.try_wait()? {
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
        if let Guard::System(child) = &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}
