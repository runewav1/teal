//! Native transport for mutually authorized Teal installations.

mod authorizer;
#[cfg(test)]
mod benchmark;
mod client;
pub(crate) mod identity;
mod server;
mod store;
mod stream;
mod timer;
mod tls;

pub(crate) use authorizer::Authorizer;
pub(crate) use client::{Channel, Client, Connected};
pub(crate) use server::Listener;
pub(crate) use store::Store;

// The peer certificate is pinned independently for each destination. This
// fixed SAN is only a protocol identifier, never a public DNS trust anchor.
const SERVER_NAME: &str = "teal.invalid";
