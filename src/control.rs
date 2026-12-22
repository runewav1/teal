//! Local CLI control of a running GUI.
//!
//! Every process serves a private per-PID endpoint used by `+action`,
//! `+list-actions --available`, and `+quit` from a pane. The first
//! GUI process additionally claims a per-user resident endpoint so a plain
//! `teal` launch can reopen the resident workspace and `+quit --no-persist` can
//! exit it. Both endpoints use the same framing and dispatch path.

use std::sync::mpsc;
use std::time::{Duration, Instant};

use crate::session::{SessionEvent, SessionEvents};
use anyhow::{Context, Result, bail, ensure};

pub(crate) const MAX_REQUEST: usize = 4096;
pub(crate) const MAX_REPLY: usize = 16 * 1024 * 1024;
pub(crate) const TIMEOUT: Duration = Duration::from_secs(2);
const CONTROL_TIMEOUT: &str = "control request timed out";

/// Set in every pane's environment so commands can target their owning GUI.
pub(crate) const PID_ENV: &str = "TEAL_PID";

/// A command-line client requested an action or a live control command.
#[derive(Debug, Clone)]
pub struct Request {
    pub(crate) command: String,
    pub(crate) reply: mpsc::Sender<Result<String>>,
    pub(crate) expires_at: Instant,
}

/// Send a framed command to a specific Teal process.
pub(crate) fn request(pid: Option<u32>, command: &str) -> Result<String> {
    ensure!(command.len() <= MAX_REQUEST, "action request is too long");
    let pid = pid
        .or_else(environment_pid)
        .context("run from a Teal pane or specify --pid=<Teal process ID>")?;
    platform::request_pid(pid, command)
}

/// Send a command to the process selected by `--pid`, then `TEAL_PID`, then the
/// discovered resident instance.
pub(crate) fn request_or_resident(pid: Option<u32>, command: &str) -> Result<String> {
    ensure!(command.len() <= MAX_REQUEST, "action request is too long");
    if let Some(pid) = pid.or_else(environment_pid) {
        return platform::request_pid(pid, command);
    }
    match platform::request_resident(command)? {
        Some(output) => Ok(output),
        None => bail!("no running Teal instance"),
    }
}

/// Send a command to the resident instance, returning `None` when none exists.
pub(crate) fn request_resident(command: &str) -> Result<Option<String>> {
    ensure!(command.len() <= MAX_REQUEST, "action request is too long");
    platform::request_resident(command)
}

pub(crate) fn request_service(command: &str) -> Result<Option<String>> {
    platform::request_service(command)
}

fn environment_pid() -> Option<u32> {
    std::env::var(PID_ENV).ok()?.parse().ok()
}

/// Deliver a request to the owner and format the framed reply.
pub(super) fn dispatch(events: &SessionEvents, command: String) -> Result<String> {
    let (reply, response) = mpsc::channel();
    let expires_at = Instant::now() + TIMEOUT;
    ensure!(
        events.send_event(SessionEvent::Control(Request {
            command,
            reply,
            expires_at,
        })),
        "Teal is closing"
    );
    let reply = match response.recv_timeout(TIMEOUT) {
        Ok(Ok(output)) => format!("ok\n{output}"),
        Ok(Err(err)) => format!("error\n{err}"),
        Err(_) => format!("error\n{CONTROL_TIMEOUT}"),
    };
    if reply.len() > MAX_REPLY {
        return Ok("error\ncontrol reply too large; select fewer fields".into());
    }
    Ok(reply)
}

/// Parse a framed `ok`/`error` reply from the server.
pub(super) fn parse_response(response: String) -> Result<String> {
    match response.split_once('\n') {
        Some(("ok", output)) => Ok(output.to_owned()),
        Some(("error", CONTROL_TIMEOUT)) => {
            Err(std::io::Error::new(std::io::ErrorKind::TimedOut, CONTROL_TIMEOUT).into())
        }
        Some(("error", message)) => bail!("{message}"),
        _ => bail!("invalid reply from Teal"),
    }
}

#[cfg(windows)]
mod windows_pipe;

#[cfg(windows)]
pub(crate) use windows_pipe::Server;

#[cfg(unix)]
mod unix_socket;

#[cfg(unix)]
pub(crate) use unix_socket::Server;

#[cfg(unix)]
pub(crate) use unix_socket::open_service_attachment;

#[cfg(windows)]
use windows_pipe as platform;

#[cfg(unix)]
use unix_socket as platform;

#[cfg(not(any(windows, unix)))]
mod unsupported;

#[cfg(not(any(windows, unix)))]
pub(crate) use unsupported::Server;

#[cfg(not(any(windows, unix)))]
use unsupported as platform;
