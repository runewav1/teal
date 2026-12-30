//! Password enrollment and device login share one listener. Management is local.

use std::collections::HashSet;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use sshake::enrollment::{BootstrapAcceptor, DeviceAcceptor, DeviceName, StatusAcceptor};
use sshake::{Device, Service};
use tokio::io::AsyncReadExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::timeout;

use super::{
    BOOTSTRAP, LIFETIME, LOGIN, STATUS, quic,
    registry::{Registry, device_id},
    runtime,
};
use crate::session::SessionEvents;

#[cfg(test)]
mod tests;

type Verify = fn(&str, &str) -> Result<String>;

enum Accepted {
    Login,
    Enrollment(Device, DeviceName),
    Status,
}

pub(crate) fn bind_pair(
    address: SocketAddr,
    events: SessionEvents,
    service: &Service,
) -> Result<(TcpListener, quic::Listener)> {
    // An ephemeral TCP port may already be reserved for UDP on Windows.
    let bind = || -> Result<_> {
        let tcp = runtime()?.block_on(TcpListener::bind(address))?;
        let quic = quic::Listener::bind(tcp.local_addr()?, events.clone(), service.clone())?;
        Ok((tcp, quic))
    };
    let mut result = bind();
    if address.port() == 0 {
        for _ in 1..32 {
            if result.is_ok() {
                break;
            }
            result = bind();
        }
    }
    result.with_context(|| format!("cannot bind device listener on {address}"))
}

struct Binding {
    address: SocketAddr,
    task: JoinHandle<()>,
    endpoint: Arc<Mutex<Option<quic::Listener>>>,
}

impl Binding {
    fn stop(&self) {
        self.task.abort();
        self.endpoint.lock().unwrap().take();
    }
}

impl Drop for Binding {
    fn drop(&mut self) {
        self.stop();
    }
}

pub(crate) struct Listener {
    registry: Arc<Registry>,
    verify: Verify,
    bindings: Vec<Binding>,
}

impl Listener {
    pub(crate) fn bind(addresses: &[SocketAddr], events: SessionEvents) -> Result<Self> {
        validate(addresses, false)?;
        Self::start(addresses, events, Registry::open()?, super::auth::verify)
    }

    fn start(
        addresses: &[SocketAddr],
        events: SessionEvents,
        registry: Registry,
        verify: Verify,
    ) -> Result<Self> {
        validate(addresses, true)?;
        let registry = Arc::new(registry);
        let mut bindings = Vec::with_capacity(addresses.len());
        for &address in addresses {
            bindings.push(Self::bind_one(&registry, address, events.clone(), verify)?);
        }
        Ok(Self {
            registry,
            verify,
            bindings,
        })
    }

    fn bind_one(
        registry: &Arc<Registry>,
        address: SocketAddr,
        events: SessionEvents,
        verify: Verify,
    ) -> Result<Binding> {
        let acceptor = DeviceAcceptor::new(&registry.service)?;
        let bootstrap = BootstrapAcceptor::new(&registry.service, super::auth::local_name()?)?;
        let status = StatusAcceptor::new(&registry.service)?;
        let (tcp, quic) = bind_pair(address, events, &registry.service)?;
        let address = tcp.local_addr()?;
        let endpoint = Arc::new(Mutex::new(Some(quic)));
        let task = runtime()?.spawn(serve(
            tcp,
            acceptor,
            bootstrap,
            status,
            verify,
            registry.clone(),
            endpoint.clone(),
        ));
        Ok(Binding {
            address,
            task,
            endpoint,
        })
    }

    pub(crate) fn add(&mut self, addresses: &[SocketAddr], events: SessionEvents) -> Result<()> {
        self.add_inner(addresses, events, false)
    }

    #[cfg(test)]
    fn add_ephemeral(&mut self, addresses: &[SocketAddr], events: SessionEvents) -> Result<()> {
        self.add_inner(addresses, events, true)
    }

    fn add_inner(
        &mut self,
        addresses: &[SocketAddr],
        events: SessionEvents,
        ephemeral: bool,
    ) -> Result<()> {
        validate(addresses, ephemeral)?;
        self.ensure_running()?;
        let mut additions = Vec::new();
        for &address in addresses {
            let bound = address.port() != 0
                && self
                    .bindings
                    .iter()
                    .chain(additions.iter())
                    .any(|binding| binding.address == address);
            if bound {
                continue;
            }
            additions.push(Self::bind_one(
                &self.registry,
                address,
                events.clone(),
                self.verify,
            )?);
        }
        self.bindings.extend(additions);
        Ok(())
    }

    pub(crate) fn addresses(&self) -> Result<Vec<SocketAddr>> {
        self.ensure_running()?;
        Ok(self
            .bindings
            .iter()
            .map(|binding| binding.address)
            .collect())
    }

    fn ensure_running(&self) -> Result<()> {
        ensure!(
            self.registry.healthy()
                && !self.bindings.is_empty()
                && self.bindings.iter().all(|binding| {
                    !binding.task.is_finished() && binding.endpoint.lock().unwrap().is_some()
                }),
            "device listener stopped"
        );
        Ok(())
    }

    fn stop(&self) {
        for binding in &self.bindings {
            binding.stop();
        }
    }

    pub(crate) fn devices(&self) -> Result<Vec<super::DeviceInfo>> {
        self.ensure_running()?;
        let mut connected = HashSet::new();
        for binding in &self.bindings {
            let endpoint = binding.endpoint.lock().unwrap();
            connected.extend(
                endpoint
                    .as_ref()
                    .context("device listener stopped")?
                    .connected_devices(),
            );
        }
        self.registry.devices(&connected)
    }

    pub(crate) fn command(&self, command: &str) -> Result<String> {
        self.ensure_running()?;
        let service = &self.registry.service;
        let args: Vec<_> = command.split_ascii_whitespace().collect();
        match args.as_slice() {
            [operation, target] => {
                let device = find(service, target)?;
                let id = device.id();
                let changed = match *operation {
                    "suspend" => service.suspend_device(id),
                    "resume" => service.resume_device(id),
                    "revoke" => service.revoke_device(id),
                    _ => bail!("unknown device operation"),
                };
                ensure!(changed, "device state unchanged");
                if let Err(error) = self.registry.save() {
                    self.stop();
                    return Err(error);
                }
                if *operation == "revoke" {
                    self.registry.update_label(&device, None);
                }
                Ok(String::new())
            }
            _ => bail!("invalid device command"),
        }
    }
}

fn validate(addresses: &[SocketAddr], ephemeral: bool) -> Result<()> {
    ensure!(!addresses.is_empty(), "specify at least one listen address");
    for address in addresses {
        ensure!(
            (ephemeral || address.port() != 0)
                && !address.ip().is_unspecified()
                && !address.ip().is_multicast(),
            "specify a local IP and nonzero port"
        );
    }
    Ok(())
}

const FULL_ID: usize = 32;

fn find(service: &Service, target: &str) -> Result<Device> {
    ensure!(
        (4..=FULL_ID).contains(&target.len()) && target.bytes().all(|b| b.is_ascii_hexdigit()),
        "use 4 to 32 hex digits of the device id"
    );
    let target = target.to_ascii_lowercase();
    let mut matches = service
        .devices()?
        .into_iter()
        .filter(|device| device_id(device.id()).starts_with(&target));
    let device = matches.next().context("unknown device")?;
    ensure!(
        matches.next().is_none(),
        "ambiguous device id; use a longer prefix from `teal +ssh --devices`"
    );
    Ok(device)
}

async fn serve(
    listener: TcpListener,
    acceptor: DeviceAcceptor,
    bootstrap: BootstrapAcceptor,
    status: StatusAcceptor,
    verify: Verify,
    registry: Arc<Registry>,
    endpoint: Arc<Mutex<Option<quic::Listener>>>,
) {
    let mut tasks = JoinSet::new();
    loop {
        tokio::select! {
            biased;
            Some(result) = tasks.join_next(), if !tasks.is_empty() => {
                if !matches!(result, Ok(Ok(()))) {
                    warn!("device registry failed; stopping listener: {result:?}");
                    break;
                }
            }
            incoming = listener.accept(), if tasks.len() < 16 => {
                let Ok((stream, _)) = incoming else { break };
                let registry = registry.clone();
                let acceptor = acceptor.clone();
                let bootstrap = bootstrap.clone();
                let status = status.clone();

                tasks.spawn(async move {
                    if let Ok(accepted) =
                        authorize(stream, &acceptor, &bootstrap, &status, verify).await
                    {
                        tokio::task::spawn_blocking(move || match accepted {
                            Accepted::Status => Ok(()),
                            Accepted::Login => registry.save(),
                            Accepted::Enrollment(device, name) => {
                                registry.save()?;
                                registry.update_label(&device, Some(&name));
                                anyhow::Ok(())
                            }
                        })
                        .await??;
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
    status: &StatusAcceptor,
    verify: Verify,
) -> Result<Accepted> {
    match timeout(Duration::from_secs(5), stream.read_u8()).await?? {
        BOOTSTRAP => {
            let (_, device, name) = bootstrap
                .accept(stream, move |username, password| async move {
                    let result =
                        tokio::task::spawn_blocking(move || verify(&username, password.as_str()))
                            .await;
                    match result {
                        Ok(Ok(account)) => Ok(account),
                        _ => Err(sshake::Error::Denied),
                    }
                })
                .await?;
            Ok(Accepted::Enrollment(device, name))
        }
        LOGIN => {
            // Prepared grants remain staged until QUIC proves the old binding.
            acceptor
                .accept_with_renewal(stream, LIFETIME, quic::bootstrap::TRANSITION)
                .await?;
            Ok(Accepted::Login)
        }
        STATUS => {
            status.accept(stream).await?;
            Ok(Accepted::Status)
        }
        _ => bail!("unknown device protocol"),
    }
}
