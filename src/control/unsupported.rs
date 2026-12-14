use anyhow::{Result, bail};
use winit::event_loop::EventLoopProxy;

use crate::session::SessionEvent;

pub(super) fn request_pid(_pid: u32, _command: &str) -> Result<String> {
    bail!("live control is not supported on this platform")
}

pub(super) fn request_resident(_command: &str) -> Result<Option<String>> {
    bail!("live control is not supported on this platform")
}

pub(crate) struct Server;

impl Server {
    pub(crate) fn start(_proxy: EventLoopProxy<SessionEvent>) -> Result<Self> {
        bail!("live control is not supported on this platform")
    }
}
