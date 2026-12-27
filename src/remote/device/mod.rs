//! Explicit TPM profiles. TCP authenticates a fresh QUIC credential per login.

use std::fs;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use sshake::{Client, Peer, enrollment};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio::time::timeout;

use super::{quic, runtime};

mod keys;
mod registry;
mod server;

pub(crate) use keys::{create, delete, validate};
pub(crate) use server::Listener;

pub(crate) const LIFETIME: Duration = Duration::from_secs(3600);
const JOIN: u8 = 1;
const LOGIN: u8 = 2;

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

pub(crate) fn join(name: &str, address: SocketAddr, code: &[u8]) -> Result<()> {
    let path = profile_path(name)?;
    ensure!(
        name != keys::HOST,
        "the host key cannot have a device profile"
    );
    ensure!(
        !path.try_exists()?,
        "profile {name} already exists; choose another name or forget it first"
    );
    let tcp = runtime()?
        .block_on(stream(&address.to_string(), JOIN))
        .context("cannot reach invitation endpoint over TCP")?;
    keys::ensure_key(name).context("prepare viewer TPM identity")?;
    let _lock = keys::lock(name)?;
    ensure!(!path.try_exists()?, "profile already exists");
    let identity = keys::open(name)?;
    let certificate = identity.peer().as_der().to_vec();
    let mut file = tempfile::NamedTempFile::new_in(directory()?)?;
    let client = runtime()?
        .block_on(enrollment::join(tcp, identity, code, Default::default()))
        .context("enrollment failed; check the invitation, host pin and five-minute expiry")?;
    let profile = Profile {
        name: name.into(),
        address,
        certificate,
        server: client.server().as_der().to_vec(),
    };
    serde_json::to_writer(&mut file, &profile)?;
    file.as_file().sync_all()?;
    file.persist_noclobber(path)?;
    Ok(())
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
