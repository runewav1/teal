//! Native transport for mutually authorized Teal installations.

mod client;
pub(crate) mod identity;
pub(crate) use client::{Channel, open};
mod server;
mod stream;
mod tls;
pub(crate) use server::Listener;

// The peer certificate is pinned independently for each destination. This
// fixed SAN is only a protocol identifier, never a public DNS trust anchor.
const SERVER_NAME: &str = "teal.invalid";
