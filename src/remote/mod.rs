//! Persistent terminal sessions and their remote transports.

pub mod attachments;
pub(crate) mod prompt;
pub(crate) mod ssh;

pub use attachments::ssh::Connection;
