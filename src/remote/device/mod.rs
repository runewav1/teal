//! TPM-backed device profiles. Password login creates the first profile;
//! subsequent connections use mTLS and renew fresh QUIC credentials.

use std::fs;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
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
mod registry;
mod server;

pub(crate) use address::{DEFAULT_PORT, profile_name};
pub(crate) use bootstrap::FirstContact;
pub(crate) use keys::{create, delete, validate};
pub(crate) use registry::DeviceInfo;
pub(crate) use server::Listener;
#[cfg(test)]
pub(crate) use server::bind_pair;

pub(crate) const LIFETIME: Duration = Duration::from_secs(3600);
const LOGIN: u8 = 2;
const BOOTSTRAP: u8 = 3;

pub(crate) fn has_profile(name: &str) -> Result<bool> {
    Profile::exists(name)
}

pub(crate) fn prepare_host() -> Result<()> {
    keys::ensure_key(keys::HOST).context("prepare host TPM identity")?;
    // Validate signing access in the interactive session before daemonizing.
    keys::open(keys::HOST).context("open host TPM identity")?;
    Ok(())
}

pub(crate) fn check(name: &str) -> Result<SocketAddr> {
    let profile = Profile::load(name)?;
    let peer = profile.connect()?;
    let result = peer.check();
    peer.close();
    result.context("no authenticated QUIC reply; check the service version and UDP firewall")?;
    Ok(profile.address)
}

fn directory() -> Result<PathBuf> {
    Ok(quic::Store::at(quic::Store::local()?.0.join("devices"))?.0)
}

fn profile_path(name: &str) -> Result<PathBuf> {
    validate(name)?;
    Ok(directory()?.join(format!("profile-{name}.json")))
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct Profile {
    pub(super) name: String,
    address: SocketAddr,
    certificate: Vec<u8>,
    server: Vec<u8>,
}

impl Profile {
    pub(super) fn exists(name: &str) -> Result<bool> {
        Ok(profile_path(name)?.try_exists()?)
    }

    pub(crate) fn save(&self) -> Result<()> {
        validate(&self.name)?;
        let mut file = tempfile::NamedTempFile::new_in(directory()?)?;
        serde_json::to_writer(&mut file, self)?;
        file.as_file().sync_all()?;
        file.persist(profile_path(&self.name)?)?;
        Ok(())
    }

    pub(super) fn load(name: &str) -> Result<Self> {
        let profile: Self = serde_json::from_slice(
            &fs::read(profile_path(name)?).context("device profile unavailable")?,
        )?;
        ensure!(
            profile.name == name && name != keys::HOST,
            "wrong device profile"
        );
        Ok(profile)
    }

    pub(super) fn connect(&self) -> Result<quic::Connected> {
        let _lock = keys::lock(&self.name)?;
        let identity = keys::open(&self.name)?;
        ensure!(
            identity.peer().as_der() == self.certificate,
            "device identity changed"
        );
        let device = Client::direct(identity, Peer::from_der(&self.server)?)?;
        let address = self.address.to_string();
        let credentials = runtime()?
            .block_on(login(&address, &device, None))
            .context("device login failed; check TCP reachability and enrollment")?;
        let peer = quic::Client::new(&address, credentials)
            .connect()
            .context("QUIC connection failed; check UDP reachability")?;
        peer.schedule_renewal(quic::Renewal::Device(Box::new(device)), LIFETIME)?;
        Ok(peer)
    }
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

pub(crate) fn forget(name: &str) -> Result<()> {
    let _lock = keys::lock(name)?;
    Ok(fs::remove_file(profile_path(name)?)?)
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
