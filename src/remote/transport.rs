//! Stream halves and the lifetime of one remote viewer.

use std::io::{Read, Write};
use std::time::Duration;

use super::{attachments::connection::AttachError, quic, ssh};

pub(crate) type Reader = Box<dyn Read + Send>;
pub(crate) type Writer = Box<dyn Write + Send>;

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
    pub(crate) fn native(channel: quic::Channel) -> Self {
        Self(Guard::Native { _channel: channel })
    }

    pub(crate) fn ssh(guard: ssh::Guard) -> Self {
        Self(Guard::Ssh(guard))
    }

    pub(crate) fn ssh_guard(&self) -> Option<&ssh::Guard> {
        match &self.0 {
            Guard::Ssh(guard) => Some(guard),
            Guard::Native { .. } => None,
        }
    }

    pub(crate) fn startup_error(&mut self, grace: Duration) -> std::io::Result<AttachError> {
        match &mut self.0 {
            Guard::Ssh(guard) => guard.startup_error(grace),
            Guard::Native { .. } => Ok(AttachError::Native),
        }
    }
}
