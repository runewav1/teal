//! The network listener admits attachments only. Local service management
//! commands are never dispatched from the network.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::sync::Semaphore;
use tokio::time::timeout;

use super::{stream, tls};
use crate::remote::{attachments::owner, runtime};
use crate::session::SessionEvents;

const HANDSHAKE: Duration = Duration::from_secs(10);

/// Accepts QUIC attachments for the per-user service.
pub(crate) struct Listener {
    endpoint: quinn::Endpoint,
    _timer: super::timer::Resolution,
}

impl Listener {
    pub(crate) fn bind(
        address: SocketAddr,
        events: SessionEvents,
        service: sshake::Service,
    ) -> Result<Self> {
        let config = tls::server(&service)?;
        let _enter = runtime()?.enter();
        let endpoint = quinn::Endpoint::server(config, address)?;
        let listener = Self {
            endpoint: endpoint.clone(),
            _timer: super::timer::Resolution::acquire(),
        };
        tokio::spawn(async move {
            let connections = Arc::new(Semaphore::new(16));
            let streams = Arc::new(Semaphore::new(128));
            while let Some(incoming) = endpoint.accept().await {
                if !incoming.remote_address_validated() {
                    let _ = incoming.retry();
                    continue;
                }
                let Ok(permit) = connections.clone().try_acquire_owned() else {
                    incoming.refuse();
                    continue;
                };
                let events = events.clone();
                let streams = streams.clone();
                let service = service.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    let Ok(Ok(connection)) = timeout(HANDSHAKE, incoming).await else {
                        return;
                    };
                    let _ =
                        sshake::quic::serve(&service, connection, |connection, grant| async move {
                            while let Ok((send, recv)) = connection.accept_bi().await {
                                if !grant.is_active() {
                                    break;
                                }
                                let Ok(permit) = streams.clone().try_acquire_owned() else {
                                    continue;
                                };
                                let events = events.clone();
                                tokio::spawn(async move {
                                    let _ = attach(send, recv, events, permit).await;
                                });
                            }
                        })
                        .await;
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
    use crate::attachment::state;
    let command = timeout(HANDSHAKE, stream::frame(&mut recv, 512)).await??;
    if let Some(direction) = crate::remote::transfer::Direction::parse(&command) {
        // Each direction of a QUIC stream has its own scheduler.
        send.set_priority(stream::TRANSFER)?;
        let (reader, writer, stop) = stream::split(send, recv);
        return tokio::task::spawn_blocking(move || {
            let _guard = (permit, stop);
            crate::remote::transfer::serve(
                direction,
                reader.with_timeout(Duration::from_secs(120)),
                writer,
                events,
            )
        })
        .await?;
    }
    let (selection, state) = timeout(HANDSHAKE, async {
        let selection = owner::selection(&command)?.context("expected an attachment request")?;
        let mut len = [0; 2];
        recv.read_exact(&mut len).await?;
        let len = usize::from(u16::from_le_bytes(len));
        anyhow::ensure!(len <= state::LIMIT, "oversize viewer state");
        let mut bytes = vec![0; len];
        recv.read_exact(&mut bytes).await?;
        anyhow::Ok((selection, state::State::decode(&bytes)?))
    })
    .await??;
    let (reader, writer, stop) = stream::split(send, recv);
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        owner::serve(reader, writer, || stop.cancel(), events, selection, state)
    })
    .await?
}
