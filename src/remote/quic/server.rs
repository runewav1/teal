//! The network listener admits attachments only. Local service management
//! commands are never dispatched from the network.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::sync::Semaphore;
use tokio::time::timeout;

use super::{
    handoff::{self, Links},
    stream, tls,
};
use crate::remote::{attachments::owner, runtime};
use crate::session::SessionEvents;

const HANDSHAKE: Duration = Duration::from_secs(10);

type Connections = Arc<Mutex<HashMap<[u8; 32], (sshake::PeerId, quinn::Connection, Arc<Links>)>>>;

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
            let routes = Connections::default();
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
                let routes = routes.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    let Ok(Ok(connection)) = timeout(HANDSHAKE, incoming).await else {
                        return;
                    };
                    let _ = serve(&service, connection, routes, events, streams).await;
                });
            }
        });
        Ok(listener)
    }

    pub fn address(&self) -> std::io::Result<SocketAddr> {
        self.endpoint.local_addr()
    }
}

async fn serve(
    service: &sshake::Service,
    connection: quinn::Connection,
    routes: Connections,
    events: SessionEvents,
    streams: Arc<Semaphore>,
) -> Result<()> {
    let binding = handoff::binding(&connection)?;
    let links = match sshake::quic::transition(service, &connection)? {
        Some(transition) => {
            let previous = transition.previous().clone();
            let deadline = transition.deadline();
            let owner_id = previous.client_id();
            let migrate = async {
                let (send, mut recv) = connection.accept_bi().await?;
                let mut key = [0; 32];
                recv.read_exact(&mut key).await?;
                let (owner, old, links) = routes
                    .lock()
                    .unwrap()
                    .get(&key)
                    .cloned()
                    .context("unknown previous connection")?;
                anyhow::ensure!(owner == owner_id, "wrong previous client");
                handoff::migrate(&old, &connection, &links, (send, recv), Some(transition)).await?;
                anyhow::Ok(links)
            };
            tokio::select! {
                biased;
                result = tokio::time::timeout_at(deadline.into(), migrate) => result??,
                _ = previous.invalidated() => anyhow::bail!("previous grant ended"),
            }
        }
        None => Arc::new(Links::default()),
    };
    let registry = routes.clone();
    let result = sshake::quic::serve(service, connection, |connection, grant| async move {
        registry.lock().unwrap().insert(
            binding,
            (grant.client_id(), connection.clone(), links.clone()),
        );
        while let Ok((send, recv)) = connection.accept_bi().await {
            if !grant.is_active() {
                break;
            }
            let Ok(permit) = streams.clone().try_acquire_owned() else {
                continue;
            };
            let events = events.clone();
            let links = links.clone();
            let grant = grant.clone();
            tokio::spawn(async move {
                let _ = attach(send, recv, events, permit, links, grant).await;
            });
        }
    })
    .await;
    routes.lock().unwrap().remove(&binding);
    Ok(result?)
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
    links: Arc<Links>,
    grant: sshake::Authorization,
) -> Result<()> {
    use crate::attachment::state;
    let command = timeout(HANDSHAKE, stream::frame(&mut recv, 512)).await??;
    #[cfg(feature = "tpm")]
    if command == "check" {
        anyhow::ensure!(grant.is_active(), "authorization ended");
        let mut send = send;
        send.write_all(b"ok").await?;
        send.finish()?;
        return Ok(());
    }
    if let Some(direction) = crate::remote::transfer::Direction::parse(&command) {
        // Each direction of a QUIC stream has its own scheduler.
        send.set_priority(stream::TRANSFER)?;
        let (reader, writer, stop) = stream::tracked(&links, send, recv, Some(grant))?;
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
    let (reader, writer, stop) = stream::tracked(&links, send, recv, Some(grant.clone()))?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        anyhow::ensure!(grant.is_active(), "attachment authorization ended");
        owner::serve(reader, writer, || stop.cancel(), events, selection, state)
    })
    .await?
}
