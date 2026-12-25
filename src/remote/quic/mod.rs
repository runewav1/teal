//! Native transport for SSH-authorized Teal clients.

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

pub(crate) use client::{Channel, Client, Connected};
pub(crate) use server::Listener;
pub(crate) use store::Store;

use sshake::SERVER_NAME;
