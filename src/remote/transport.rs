//! Stream halves and the lifetime of one remote viewer.

use std::io::{Read, Write};
use std::time::Duration;

use super::{attachments::connection::AttachError, quic, ssh};

pub(crate) type Reader = Box<dyn Read + Send>;
pub(crate) type Writer = Box<dyn RequestWriter>;

/// Keep requests typed until the transport has made its scheduling decision.
/// SSH has a single ordered channel and needs no extra handling.
pub(crate) trait RequestWriter: Write + Send {
    fn request(&mut self, request: crate::attachment::ViewerRequest<'_>) -> std::io::Result<()> {
        crate::attachment::write_request(self, request)
    }
}

impl RequestWriter for std::process::ChildStdin {}

pub(crate) type OpenTransfer =
    std::sync::Arc<dyn Fn(super::transfer::Direction) -> anyhow::Result<Transport> + Send + Sync>;

pub(crate) struct Transport {
    pub process: Process,
    pub input: Writer,
    pub output: Reader,
}

/// Dropping this guard disconnects the viewer, leaving the remote PTY alive.
pub struct Process(Guard);

enum Guard {
    Ssh(ssh::Guard),
    Native { _channel: quic::Channel },
}

impl Process {
    pub(crate) fn resume(&self) -> Option<super::attachments::Resume> {
        match &self.0 {
            Guard::Native { _channel } => _channel.resume,
            Guard::Ssh(_) => None,
        }
    }

    pub(crate) fn disconnected(&self) -> bool {
        matches!(&self.0, Guard::Native { _channel } if _channel.disconnected())
    }

    pub(crate) fn access_error(&self) -> Option<AttachError> {
        match &self.0 {
            Guard::Native { _channel } => _channel.access_error(),
            Guard::Ssh(_) => None,
        }
    }

    pub(crate) fn transfer(&self, host: &str) -> OpenTransfer {
        match &self.0 {
            Guard::Ssh(guard) => guard.transfer(host),
            Guard::Native { _channel } => _channel.transfer(),
        }
    }

    pub(crate) fn native(channel: quic::Channel) -> Self {
        Self(Guard::Native { _channel: channel })
    }

    pub(crate) fn ssh(guard: ssh::Guard) -> Self {
        Self(Guard::Ssh(guard))
    }

    pub(crate) fn startup_error(&mut self, grace: Duration) -> std::io::Result<AttachError> {
        match &mut self.0 {
            Guard::Ssh(guard) => guard.startup_error(grace),
            Guard::Native { .. } => Ok(AttachError::Native),
        }
    }
}
