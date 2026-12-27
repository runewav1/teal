//! Local owner commands control trust. Network clients can only redeem a
//! short-lived invitation or prove possession of an enrolled key.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use data_encoding::{BASE64URL_NOPAD, HEXLOWER};
use sshake::enrollment::{BootstrapAcceptor, DeviceAcceptor, Invitation, MAX_WINDOW};
use sshake::{Device, Expiration, Service};
use tokio::io::AsyncReadExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::timeout;

use super::{BOOTSTRAP, JOIN, LIFETIME, LOGIN, quic, registry::Registry, runtime};
use crate::session::SessionEvents;

#[cfg(test)]
mod tests;

#[derive(Default)]
struct Invitations(Mutex<Option<Arc<Invitation>>>);

impl Invitations {
    fn set(&self, next: Option<Invitation>) {
        let mut slot = self.0.lock().unwrap();
        if let Some(old) = slot.take() {
            old.cancel();
        }
        *slot = next.map(Arc::new);
    }

    fn current(&self) -> Result<Arc<Invitation>> {
        self.0.lock().unwrap().clone().context("no invitation")
    }
}

type Verify = Arc<dyn Fn(&str, &str) -> Result<()> + Send + Sync>;

pub(crate) struct Listener {
    registry: Arc<Registry>,
    invitations: Arc<Invitations>,
    task: JoinHandle<()>,
    endpoint: Arc<Mutex<Option<quic::Listener>>>,
}

impl Listener {
    pub(crate) fn bind(address: SocketAddr, events: SessionEvents) -> Result<Self> {
        ensure!(
            address.port() != 0 && !address.ip().is_unspecified(),
            "specify a local IP and nonzero port"
        );
        Self::start(
            address,
            events,
            Registry::open()?,
            Arc::new(super::auth::verify),
        )
    }

    fn start(
        address: SocketAddr,
        events: SessionEvents,
        registry: Registry,
        verify: Verify,
    ) -> Result<Self> {
        let registry = Arc::new(registry);
        let invitations = Arc::new(Invitations::default());
        let acceptor = DeviceAcceptor::new(&registry.service)?;
        let bootstrap = BootstrapAcceptor::new(&registry.service)?;
        let attempts = if address.port() == 0 { 32 } else { 1 };
        let mut last = None;
        let mut bound = None;
        for _ in 0..attempts {
            let tcp = match runtime()?.block_on(TcpListener::bind(address)) {
                Ok(tcp) => tcp,
                Err(error) => {
                    last = Some(error.into());
                    continue;
                }
            };
            match quic::Listener::bind(tcp.local_addr()?, events.clone(), registry.service.clone())
            {
                Ok(quic) => {
                    bound = Some((tcp, quic));
                    break;
                }
                Err(error) => last = Some(error),
            }
        }
        let (tcp, quic) = bound.ok_or_else(|| {
            last.unwrap_or_else(|| anyhow::anyhow!("could not bind device listener"))
        })?;
        let endpoint = Arc::new(Mutex::new(Some(quic)));
        let task = runtime()?.spawn(serve(
            tcp,
            acceptor,
            bootstrap,
            verify,
            registry.clone(),
            invitations.clone(),
            endpoint.clone(),
        ));
        Ok(Self {
            registry,
            invitations,
            task,
            endpoint,
        })
    }

    #[cfg(test)]
    fn start_with_verify(
        address: SocketAddr,
        events: SessionEvents,
        registry: Registry,
        verify: impl Fn(&str, &str) -> Result<()> + Send + Sync + 'static,
    ) -> Result<Self> {
        Self::start(address, events, registry, Arc::new(verify))
    }

    pub(crate) fn address(&self) -> Result<SocketAddr> {
        Ok(self
            .endpoint
            .lock()
            .unwrap()
            .as_ref()
            .context("device listener stopped")?
            .address()?)
    }

    pub(crate) fn command(&self, command: &str) -> Result<String> {
        ensure!(
            self.registry.healthy() && !self.task.is_finished(),
            "device listener stopped"
        );
        let service = &self.registry.service;
        let args: Vec<_> = command.split_ascii_whitespace().collect();
        match args.as_slice() {
            ["address"] => Ok(self.address()?.to_string()),
            ["list"] => {
                let mut output = String::new();
                for device in service.devices()? {
                    let state = if device.is_suspended() {
                        "suspended"
                    } else {
                        "active"
                    };
                    output.push_str(&format!(
                        "{} {state} {}\n",
                        id(&device),
                        HEXLOWER.encode(device.credential().as_bytes())
                    ));
                }
                Ok(output)
            }
            ["invite"] | ["replace", _] => {
                let (invitation, code) = if let Some(target) = args.get(1) {
                    service.invite_replacement(&find(service, target)?, MAX_WINDOW)?
                } else {
                    service.invite("owner", MAX_WINDOW, Expiration::Never)?
                };
                self.invitations.set(Some(invitation));
                Ok(BASE64URL_NOPAD.encode(code.as_bytes()))
            }
            ["cancel"] => {
                self.invitations.set(None);
                Ok(String::new())
            }
            [operation, target] => {
                let id = find(service, target)?.id();
                let changed = match *operation {
                    "suspend" => service.suspend_device(id),
                    "resume" => service.resume_device(id),
                    "revoke" => service.revoke_device(id),
                    _ => bail!("unknown device operation"),
                };
                ensure!(changed, "device state unchanged");
                self.invitations.set(None);
                if let Err(error) = self.registry.save() {
                    self.endpoint.lock().unwrap().take();
                    self.task.abort();
                    return Err(error);
                }
                Ok(String::new())
            }
            _ => bail!("invalid device command"),
        }
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.invitations.set(None);
        self.task.abort();
        self.endpoint.lock().unwrap().take();
    }
}

fn id(device: &Device) -> String {
    HEXLOWER.encode(&device.id().to_bytes())
}

fn find(service: &Service, target: &str) -> Result<Device> {
    service
        .devices()?
        .into_iter()
        .find(|device| id(device) == target)
        .context("unknown device")
}

async fn serve(
    listener: TcpListener,
    acceptor: DeviceAcceptor,
    bootstrap: BootstrapAcceptor,
    verify: Verify,
    registry: Arc<Registry>,
    invitations: Arc<Invitations>,
    endpoint: Arc<Mutex<Option<quic::Listener>>>,
) {
    let mut tasks = JoinSet::new();
    loop {
        tokio::select! {
            biased;
            Some(result) = tasks.join_next(), if !tasks.is_empty() => {
                if !matches!(result, Ok(Ok(()))) {
                    eprintln!("teal: device registry failed; stopping listener: {result:?}");
                    break;
                }
            }
            incoming = listener.accept(), if tasks.len() < 16 => {
                let Ok((stream, _)) = incoming else { break };
                let registry = registry.clone();
                let invitations = invitations.clone();
                let acceptor = acceptor.clone();
                let bootstrap = bootstrap.clone();
                let verify = verify.clone();
                tasks.spawn(async move {
                    if authorize(stream, &acceptor, &bootstrap, &verify, &invitations)
                        .await
                        .is_ok()
                    {
                        tokio::task::spawn_blocking(move || registry.save()).await??;
                    }
                    anyhow::Ok(())
                });
            }
        }
    }
    endpoint.lock().unwrap().take();
}

async fn authorize(
    mut stream: TcpStream,
    acceptor: &DeviceAcceptor,
    bootstrap: &BootstrapAcceptor,
    verify: &Verify,
    invitations: &Invitations,
) -> Result<()> {
    match timeout(Duration::from_secs(5), stream.read_u8()).await?? {
        BOOTSTRAP => {
            let verify = verify.clone();
            bootstrap
                .accept(stream, move |username, password| async move {
                    let result =
                        tokio::task::spawn_blocking(move || verify(&username, password.as_str()))
                            .await;
                    match result {
                        Ok(Ok(())) => Ok("owner".to_owned()),
                        _ => Err(sshake::Error::Denied),
                    }
                })
                .await?;
        }
        JOIN => {
            let invite = invitations.current()?;
            let candidate = invite.accept(stream).await?;
            if candidate.replacing().is_some() {
                candidate.replace().await?;
            } else {
                candidate.remember().await?;
            }
        }
        LOGIN => {
            // Prepared grants remain staged until QUIC proves the old binding.
            acceptor
                .accept_with_renewal(stream, LIFETIME, quic::bootstrap::TRANSITION)
                .await?;
        }
        _ => bail!("unknown device protocol"),
    }
    Ok(())
}
