//! Local CLI control of a running GUI.

use anyhow::{Result, ensure};

pub(crate) const MAX_REQUEST: usize = 4096;

pub(crate) fn request(pid: Option<u32>, command: &str) -> Result<String> {
    ensure!(command.len() <= MAX_REQUEST, "action request is too long");
    #[cfg(windows)]
    return windows_pipe::request(pid, command);
    #[cfg(not(windows))]
    {
        let _ = pid;
        anyhow::bail!("live action control is only available on Windows");
    }
}

#[cfg(windows)]
pub(crate) const PID_ENV: &str = "TEAL_PID";

#[cfg(windows)]
#[derive(Debug, Clone)]
pub struct Request {
    pub(crate) command: String,
    pub(crate) reply: std::sync::mpsc::Sender<Result<String>>,
    pub(crate) expires_at: std::time::Instant,
}

#[cfg(windows)]
mod windows_pipe;

#[cfg(windows)]
pub(crate) use windows_pipe::Server;
