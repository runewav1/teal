//! SSH channels carry a single binary attachment in each direction.

use std::io::{Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::attachments::{Selection, connection::AttachError};
use super::transport::{Process, Transport};
use crate::config::app::SshBackend;
use crate::remote::prompt::Prompt;
use anyhow::{Context, Result, ensure};

mod auth;
mod embedded;
mod target;
mod trust;

pub(crate) const START_FAILED: u8 = 125;
pub(crate) const MAX_RESPONSE: usize = 64 * 1024;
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
// names must remain positional arguments outside the fixed script.
fn service_command(subcommand: &str) -> String {
    let missing = AttachError::MissingTeal;
    format!(
        "/bin/sh -c 'bin=$(command -v teal); \
         [ -f \"$bin\" ] && [ -x \"$bin\" ] || {{ echo \"{missing}\" >&2; exit {MISSING_TEAL}; }}; \
         exec \"$bin\" +service {subcommand} \"$@\"' teal"
    )
}

fn bridge_command(selection: Selection) -> String {
    let mut script = service_command("bridge");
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

fn ssh_command(host: &str, script: &str) -> Result<Command> {
    validate(host)?;
    let mut ssh = Command::new("ssh");
    ssh.args(["-T", "-C", "-o", "RemoteCommand=none", "--", host, script]);
    Ok(ssh)
}

pub(crate) fn command(host: &str, selection: Selection) -> Result<Command> {
    ssh_command(host, &bridge_command(selection))
}

pub(crate) fn request(
    host: &str,
    subcommand: &str,
    input: &[u8],
    backend: SshBackend,
    prompt: Prompt,
) -> Result<Vec<u8>> {
    validate(host)?;
    let command = service_command(subcommand);
    match backend {
        SshBackend::Embedded => embedded::request(host, command, input, prompt),
        SshBackend::OpenSsh => system_request(host, &command, input),
    }
}

fn system_request(host: &str, script: &str, input: &[u8]) -> Result<Vec<u8>> {
    let mut command = ssh_command(host, script)?;
    configure_no_window(&mut command);
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("failed to start system ssh")?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(input)?;
    }
    let output = child
        .wait_with_output()
        .context("failed to wait for system ssh")?;
    ensure!(
        output.status.success(),
        "SSH command failed with {}",
        output.status
    );
    ensure!(
        output.stdout.len() <= MAX_RESPONSE,
        "SSH response is too large"
    );
    Ok(output.stdout)
}

pub(crate) struct Bootstrap {
    pub(crate) address: String,
    pub(crate) server: String,
    session: Arc<embedded::Session>,
    prompt: Prompt,
}

impl Bootstrap {
    pub(crate) fn open_ssh(self, selection: Selection) -> Result<Transport> {
        embedded::transport(self.session, bridge_command(selection), self.prompt)
    }
}

pub(crate) fn bootstrap_quic(host: &str, client_token: &str, prompt: Prompt) -> Result<Bootstrap> {
    validate(host)?;
    let raw = embedded::bootstrap_quic(host, service_command("__bootstrap"), client_token, prompt)?;
    Ok(Bootstrap {
        address: raw.address,
        server: raw.server,
        session: raw.session,
        prompt: raw.prompt,
    })
}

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
    let Some(Guard::Embedded(channel)) = process.ssh_guard() else {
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
                embedded::open(host, bridge_command(selection), prompt)
            }
        }
    }

    pub(crate) fn system(mut command: Command) -> Result<Self> {
        configure_no_window(&mut command);
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .context("failed to start system ssh")?;
        Ok(Self {
            input: Box::new(child.stdin.take().expect("ssh stdin is piped")),
            output: Box::new(child.stdout.take().expect("ssh stdout is piped")),
            process: Process::ssh(Guard::System(child)),
        })
    }
}

fn configure_no_window(_command: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use windows::Win32::System::Console::GetConsoleCP;
        use windows::Win32::System::Threading::CREATE_NO_WINDOW;
        // SAFETY: This only queries the calling process's console.
        if unsafe { GetConsoleCP() } == 0 {
            _command.creation_flags(CREATE_NO_WINDOW.0);
        }
    }
}

pub(crate) enum Guard {
    System(Child),
    Embedded(embedded::Channel),
}

impl Guard {
    pub(crate) fn startup_error(&mut self, grace: Duration) -> std::io::Result<AttachError> {
        // EOF can precede the SSH exit status, or a stuck child may close
        // stdout without exiting at all.
        let child = match self {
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

impl Drop for Guard {
    fn drop(&mut self) {
        if let Guard::System(child) = self {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}
