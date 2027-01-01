use anyhow::{Result, bail};
use winit::event_loop::EventLoopProxy;

use crate::session::SessionEvent;
use crate::session::SessionEvents;

pub(super) fn request_service(_command: &str) -> Result<Option<String>> {
    anyhow::bail!("Teal service control is unsupported on this platform")
}

pub(super) fn request_pid(_pid: u32, _command: &str) -> Result<String> {
    bail!("live control is not supported on this platform")
}

pub(super) fn request_resident(_command: &str) -> Result<Option<String>> {
    bail!("live control is not supported on this platform")
}

pub(crate) struct Server;

impl Server {
    pub(crate) fn start_service(_events: SessionEvents) -> Result<Self> {
        anyhow::bail!("Teal service control is unsupported on this platform")
    }

    pub(crate) fn start(
        _proxy: EventLoopProxy<SessionEvent>,
        _claim_resident: bool,
    ) -> Result<Self> {
        bail!("live control is not supported on this platform")
    }

    pub(crate) fn claimed_resident(&self) -> bool {
        false
    }
}
