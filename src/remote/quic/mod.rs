//! QUIC transport shared by SSH and device logins.

#[cfg(test)]
mod benchmark;
pub(crate) mod bootstrap;
mod client;
mod handoff;
mod server;
mod store;
mod stream;
mod timer;
mod tls;

pub(crate) use client::{Channel, Client, Connected, Renewal};
pub(crate) use server::Listener;
pub(crate) use store::Store;

use sshake::SERVER_NAME;

use crate::remote::attachments::connection::AttachError;

pub(super) fn connection_error(error: &quinn::ConnectionError) -> Option<AttachError> {
    match sshake::quic::invalidation(error)? {
        sshake::Invalidation::Revoked => Some(AttachError::Revoked),
        sshake::Invalidation::Suspended => Some(AttachError::Suspended),
        _ => None,
    }
}

pub(super) fn closed_error(connection: &quinn::Connection) -> Option<AttachError> {
    connection
        .close_reason()
        .and_then(|error| connection_error(&error))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn closed(code: u32) -> quinn::ConnectionError {
        quinn::ConnectionError::ApplicationClosed(quinn::ApplicationClose {
            error_code: quinn::VarInt::from_u32(code),
            reason: Default::default(),
        })
    }

    #[test]
    fn only_revocation_and_suspension_are_actionable() {
        assert_eq!(
            connection_error(&closed(0x53534803)),
            Some(AttachError::Revoked)
        );
        assert_eq!(
            connection_error(&closed(0x53534804)),
            Some(AttachError::Suspended)
        );
        for code in [0x53534805, 0x53534806, 0x53534801, 0x53534807, 0] {
            assert_eq!(connection_error(&closed(code)), None);
        }
        assert_eq!(connection_error(&quinn::ConnectionError::TimedOut), None);
    }
}
