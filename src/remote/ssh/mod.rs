//! SSH channels carry a single binary attachment in each direction.

use std::io::Write;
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

#[cfg(test)]
pub(crate) use embedded::{benchmark_host, parse_bootstrap_response};

pub(crate) const START_FAILED: u8 = 125;
pub(crate) const MAX_RESPONSE: usize = 64 * 1024;
const MAX_DIAGNOSTIC: usize = 2048;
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
    let mut script = service_command("bridge --v2");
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

/// Keep the authenticated client alive between fetching a list and saving it.
pub(crate) struct Management<'a> {
    host: &'a str,
    session: Option<Arc<embedded::Session>>,
}

impl<'a> Management<'a> {
    pub fn new(host: &'a str, backend: SshBackend) -> Result<Self> {
        validate(host)?;
        let session = match backend {
            SshBackend::Embedded => Some(embedded::management_session(host)?),
            SshBackend::OpenSsh => None,
        };
        Ok(Self { host, session })
    }

    pub fn request(&self, subcommand: &'static str, input: &[u8]) -> Result<Vec<u8>> {
        let command = service_command(subcommand);
        let result = match &self.session {
            Some(session) => embedded::run_request(session, command, input, Prompt::Terminal),
            None => system_request(self.host, &command, input),
        };
        if matches!(subcommand, "__sessions" | "__rename")
            && let Err(error) = &result
            && let Some(failure) = error.downcast_ref::<CommandFailure>()
        {
            if failure.detail.contains("unknown service request") {
                anyhow::bail!(
                    "The running Teal service on {} is too old to edit sessions. \
                     Check `teal +ssh {} --list` and save any work before running \
                     `teal +ssh {} --stop` (ends all sessions). Reconnect to start the updated service.",
                    self.host,
                    self.host,
                    self.host
                );
            }
            if failure.detail.contains("unknown +service command") {
                anyhow::bail!("Update Teal on {} to edit sessions.", self.host);
            }
        }
        result
    }
}

#[derive(Debug)]
struct CommandFailure {
    status: Option<i32>,
    detail: String,
}

impl std::fmt::Display for CommandFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.status {
            Some(code) => write!(f, "SSH command exited with status {code}")?,
            None => f.write_str("SSH command closed without an exit status")?,
        }
        if !self.detail.is_empty() {
            write!(f, ": {}", self.detail)?;
        }
        Ok(())
    }
}

impl std::error::Error for CommandFailure {}

fn check_status(status: Option<i32>, stderr: &[u8]) -> Result<()> {
    if status == Some(0) {
        return Ok(());
    }
    // Remote diagnostics may be printed directly in an action terminal.
    let detail = String::from_utf8_lossy(&stderr[..stderr.len().min(MAX_DIAGNOSTIC)])
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .replace(char::is_control, "");
    Err(CommandFailure { status, detail }.into())
}

fn system_request(host: &str, script: &str, input: &[u8]) -> Result<Vec<u8>> {
    let mut command = ssh_command(host, script)?;
    configure_no_window(&mut command);
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("failed to start system ssh")?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(input)?;
    }
    let output = child
        .wait_with_output()
        .context("failed to wait for system ssh")?;
    check_status(output.status.code(), &output.stderr)?;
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
    pub(crate) fn transfer(&self, host: &str) -> super::transport::OpenTransfer {
        match self {
            Self::Embedded(channel) => channel.transfer(),
            Self::System(_) => {
                let host = host.to_owned();
                Arc::new(move |direction| {
                    let script = service_command(direction.subcommand());
                    validate(&host)?;
                    let mut command = Command::new("ssh");
                    command.args([
                        "-T",
                        "-o",
                        "BatchMode=yes",
                        "-o",
                        "RemoteCommand=none",
                        "--",
                        &host,
                        &script,
                    ]);
                    Transport::system(command)
                })
            }
        }
    }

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
