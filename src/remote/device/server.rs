//! Password enrollment and device login share one listener. Management is local.

use std::fmt::Write;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use sshake::enrollment::{BootstrapAcceptor, ClientName, DeviceAcceptor};
use sshake::{Device, Service};
use tokio::io::AsyncReadExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::timeout;

use super::{
    BOOTSTRAP, LIFETIME, LOGIN, quic,
    registry::{Registry, device_id},
    runtime,
};
use crate::session::SessionEvents;

#[cfg(test)]
mod tests;

type Verify = fn(&str, &str) -> Result<()>;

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
    result
}

pub(crate) struct Listener {
    registry: Arc<Registry>,
    task: JoinHandle<()>,
    endpoint: Arc<Mutex<Option<quic::Listener>>>,
}

impl Listener {
    pub(crate) fn bind(address: SocketAddr, events: SessionEvents) -> Result<Self> {
        ensure!(
            address.port() != 0 && !address.ip().is_unspecified(),
            "specify a local IP and nonzero port"
        );
        Self::start(address, events, Registry::open()?, super::auth::verify)
    }

    fn start(
        address: SocketAddr,
        events: SessionEvents,
        registry: Registry,
        verify: Verify,
    ) -> Result<Self> {
        let registry = Arc::new(registry);
        let acceptor = DeviceAcceptor::new(&registry.service)?;
        let bootstrap = BootstrapAcceptor::new(&registry.service)?;
        let (tcp, quic) = bind_pair(address, events, &registry.service)?;
        let endpoint = Arc::new(Mutex::new(Some(quic)));
        let task = runtime()?.spawn(serve(
            tcp,
            acceptor,
            bootstrap,
            verify,
            registry.clone(),
            endpoint.clone(),
        ));
        Ok(Self {
            registry,
            task,
            endpoint,
        })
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
            ["list"] => format_devices(self.registry.device_rows()?),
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
                    self.endpoint.lock().unwrap().take();
                    self.task.abort();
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

impl Drop for Listener {
    fn drop(&mut self) {
        self.task.abort();
        self.endpoint.lock().unwrap().take();
    }
}

const SHORT_ID: usize = 8;
const FULL_ID: usize = 32;

fn format_devices(mut rows: Vec<(String, &str, String)>) -> Result<String> {
    if rows.is_empty() {
        return Ok(String::new());
    }
    rows.sort_unstable();
    let collision = rows
        .windows(2)
        .any(|pair| pair[0].0[..SHORT_ID] == pair[1].0[..SHORT_ID]);
    let width = if collision { FULL_ID } else { SHORT_ID };
    let mut output = format!("{:<width$}  {:<9}  USER@HOST\n", "ID", "STATUS");
    for (id, state, label) in rows {
        writeln!(output, "{}  {state:<9}  {label}", &id[..width])?;
    }
    Ok(output)
}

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
                    eprintln!("teal: device registry failed; stopping listener: {result:?}");
                    break;
                }
            }
            incoming = listener.accept(), if tasks.len() < 16 => {
                let Ok((stream, _)) = incoming else { break };
                let registry = registry.clone();
                let acceptor = acceptor.clone();
                let bootstrap = bootstrap.clone();

                tasks.spawn(async move {
                    if let Ok(label) = authorize(stream, &acceptor, &bootstrap, verify).await {
                        tokio::task::spawn_blocking(move || {
                            registry.save()?;
                            if let Some((device, name)) = label {
                                registry.update_label(&device, Some(name.hostname()));
                            }
                            anyhow::Ok(())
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
    verify: Verify,
) -> Result<Option<(Device, ClientName)>> {
    match timeout(Duration::from_secs(5), stream.read_u8()).await?? {
        BOOTSTRAP => {
            let (_, device, name) = bootstrap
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
            Ok(Some((device, name)))
        }
        LOGIN => {
            // Prepared grants remain staged until QUIC proves the old binding.
            acceptor
                .accept_with_renewal(stream, LIFETIME, quic::bootstrap::TRANSITION)
                .await?;
            Ok(None)
        }
        _ => bail!("unknown device protocol"),
    }
}
