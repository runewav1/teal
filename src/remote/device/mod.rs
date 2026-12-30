//! TPM-backed device profiles. Password login creates the first profile;
//! subsequent connections use mTLS and renew fresh QUIC credentials.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use sshake::enrollment;
use sshake::{Client, Peer};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio::time::timeout;

use super::{quic, runtime};

mod address;
mod auth;
mod bootstrap;
mod keys;
mod profile;
mod registry;
mod server;

pub(crate) use address::{DEFAULT_PORT, profile_name};
pub(crate) use bootstrap::FirstContact;
pub(crate) use keys::KeyInfo;
pub(crate) use profile::{Profile, create, delete, forget, inventory, profiles};
pub(crate) use registry::{DeviceInfo, offline_clients};
pub(crate) use server::Listener;
#[cfg(test)]
pub(crate) use server::bind_pair;

pub(crate) const LIFETIME: Duration = Duration::from_secs(3600);
const LOGIN: u8 = 2;
const BOOTSTRAP: u8 = 3;
const STATUS: u8 = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AccessError {
    Suspended,
    Retired,
    Unknown,
}

impl std::fmt::Display for AccessError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Suspended => "device access is suspended; ask the host to resume it",
            Self::Retired => {
                "this key is retired; run `teal +ssh --devices reset <host>` to enroll again"
            }
            Self::Unknown => "the host has no enrollment for this device",
        })
    }
}

impl std::error::Error for AccessError {}

pub(crate) fn has_profile(name: &str) -> Result<bool> {
    Ok(Profile::saved(name)?.is_some())
}

pub(crate) fn prepare_host() -> Result<()> {
    keys::ensure_key(keys::HOST).context("prepare host TPM identity")?;
    // Validate signing access in the interactive session before daemonizing.
    keys::open(keys::HOST).context("open host TPM identity")?;
    Ok(())
}

pub(crate) fn check(name: &str) -> Result<SocketAddr> {
    let profile = Profile::load(name)?;
    let peer = profile.establish(false)?;
    let result = peer.check();
    peer.close();
    result.context("no authenticated QUIC reply; check the service version and UDP firewall")?;
    Ok(profile.address)
}

fn directory() -> Result<PathBuf> {
    Ok(quic::Store::at(quic::Store::local()?.0.join("devices"))?.0)
}

impl Profile {
    fn client(&self) -> Result<Client> {
        let _lock = keys::lock(&self.key)?;
        let identity = keys::open(&self.key).context("cannot open client TPM key")?;
        ensure!(
            identity.peer().as_der() == self.certificate,
            "device identity changed"
        );
        Ok(Client::direct(identity, Peer::from_der(&self.server)?)?)
    }

    pub(super) fn connect(&self) -> Result<quic::Connected> {
        self.establish(true)
    }

    fn establish(&self, renew: bool) -> Result<quic::Connected> {
        let device = self.client()?;
        let address = self.address.to_string();
        let credentials = runtime()?.block_on(async {
            let stream = stream(&address, LOGIN)
                .await
                .context("cannot reach device service")?;
            match enrollment::login(stream, &device).await {
                Ok(credentials) => Ok(credentials),
                Err(error) => {
                    // Never infer a revoked credential from a failed handshake.
                    if let Ok(status) = status(&address, &device).await {
                        match status {
                            enrollment::DeviceStatus::Suspended(_) => {
                                return Err(AccessError::Suspended.into());
                            }
                            enrollment::DeviceStatus::Retired => {
                                return Err(AccessError::Retired.into());
                            }
                            enrollment::DeviceStatus::Unknown => {
                                return Err(AccessError::Unknown.into());
                            }
                            enrollment::DeviceStatus::Active(_) => {}
                        }
                    }
                    Err(anyhow::Error::new(error).context("device login failed"))
                }
            }
        })?;
        let peer = quic::Client::new(&address, credentials)
            .connect()
            .context("QUIC connection failed; check UDP reachability")?;
        if renew {
            peer.schedule_renewal(quic::Renewal::Device(Box::new(device)), LIFETIME)?;
        }
        Ok(peer)
    }
}

async fn status(address: &str, device: &Client) -> Result<enrollment::DeviceStatus> {
    let stream = stream(address, STATUS).await?;
    Ok(enrollment::status(stream, device).await?)
}

async fn stream(address: &str, kind: u8) -> Result<TcpStream> {
    let mut stream = timeout(Duration::from_secs(10), TcpStream::connect(address)).await??;
    stream.write_u8(kind).await?;
    Ok(stream)
}

pub(super) async fn login(
    address: &str,
    device: &Client,
    current: Option<&Client>,
) -> Result<Client> {
    let stream = stream(address, LOGIN).await?;
    Ok(match current {
        Some(current) => enrollment::prepare(stream, device, current).await?,
        None => enrollment::login(stream, device).await?,
    })
}

#[cfg(test)]
pub(super) fn test_login(
    service: &sshake::Service,
    tcp: tokio::net::TcpListener,
) -> Result<quic::Renewal> {
    let identity = sshake::Identity::generate()?;
    service.remember("owner", identity.peer(), sshake::Expiration::Never)?;
    let device = Client::direct(identity, service.peer().clone())?;
    let acceptor = enrollment::DeviceAcceptor::new(service)?;
    runtime()?.spawn(async move {
        // Initial login and two staged rotations.
        for _ in 0..3 {
            let (mut stream, _) = tcp.accept().await.unwrap();
            use tokio::io::AsyncReadExt;
            assert_eq!(stream.read_u8().await.unwrap(), LOGIN);
            acceptor
                .accept_with_renewal(stream, LIFETIME, quic::bootstrap::TRANSITION)
                .await
                .unwrap();
        }
    });
    Ok(quic::Renewal::Device(Box::new(device)))
}
