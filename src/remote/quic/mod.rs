//! Native transport for mutually authorized Teal installations.

#[cfg(test)]
mod benchmark;
pub(crate) mod bootstrap;
mod client;
mod server;
mod store;
mod stream;
mod timer;
mod tls;

pub(crate) use client::{Channel, Client, Connected};
pub(crate) use server::Listener;
pub(crate) use store::Store;

use sshake::SERVER_NAME;
