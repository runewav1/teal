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
