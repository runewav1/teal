//! The network listener admits attachments only. Local service management
//! commands are never dispatched from the network.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::sync::Semaphore;
use tokio::time::timeout;

use super::{identity::Store, stream, tls};
use crate::remote::{attachments::owner, runtime};
use crate::session::SessionEvents;

const HANDSHAKE: Duration = Duration::from_secs(10);

pub(crate) struct Listener {
    endpoint: quinn::Endpoint,
    _clients: std::fs::File,
}

impl Listener {
    pub fn bind(address: SocketAddr, events: SessionEvents, store: &Store) -> Result<Self> {
        let lock = store.lock_clients()?;
        let clients = Arc::new(store.clients()?);
        let config = tls::server(store.identity()?, &clients)?;
        let _enter = runtime()?.enter();
        let endpoint = quinn::Endpoint::server(config, address)?;
        let listener = Self {
            endpoint: endpoint.clone(),
            _clients: lock,
        };
        tokio::spawn(async move {
            let connections = Arc::new(Semaphore::new(16));
            let streams = Arc::new(Semaphore::new(32));
            while let Some(incoming) = endpoint.accept().await {
                if !incoming.remote_address_validated() {
                    let _ = incoming.retry();
                    continue;
                }
                let Ok(permit) = connections.clone().try_acquire_owned() else {
                    incoming.refuse();
                    continue;
                };
                let clients = clients.clone();
                let events = events.clone();
                let streams = streams.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    let Ok(Ok(connection)) = timeout(HANDSHAKE, incoming).await else {
                        return;
                    };
                    if tls::check_peer(&connection, &clients).is_err() {
                        connection.close(1u32.into(), b"unpaired");
                        return;
                    }
                    while let Ok((send, recv)) = connection.accept_bi().await {
                        let Ok(permit) = streams.clone().try_acquire_owned() else {
                            continue;
                        };
                        let events = events.clone();
                        tokio::spawn(async move {
                            let _ = attach(send, recv, events, permit).await;
                        });
                    }
                });
            }
        });
        Ok(listener)
    }

    pub fn address(&self) -> std::io::Result<SocketAddr> {
        self.endpoint.local_addr()
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.endpoint.close(0u32.into(), b"listener stopped");
    }
}

async fn attach(
    send: quinn::SendStream,
    mut recv: quinn::RecvStream,
    events: SessionEvents,
    permit: tokio::sync::OwnedSemaphorePermit,
) -> Result<()> {
    let command = timeout(HANDSHAKE, stream::frame(&mut recv, 512)).await??;
    let selection = owner::selection(&command)?.context("expected an attachment request")?;
    let (reader, writer, stop) = stream::split(send, recv);
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        owner::serve(reader, writer, || stop.cancel(), events, selection)
    })
    .await?
}
