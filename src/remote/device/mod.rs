//! TPM-backed device profiles. Password login creates the first profile;
//! subsequent connections use mTLS and renew fresh QUIC credentials.

use std::fs;
use std::io::{BufRead, Write};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use data_encoding::BASE64URL_NOPAD;
use serde::{Deserialize, Serialize};
use sshake::enrollment::{self, BootstrapError};
use sshake::{Client, Peer};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio::time::timeout;
use zeroize::Zeroizing;

use super::{quic, runtime};

mod address;
mod auth;
mod keys;
mod registry;
mod server;

pub(crate) use address::{Destination, profile_name, resolve};
pub(crate) use keys::{create, delete, validate};
pub(crate) use server::Listener;

pub(crate) const LIFETIME: Duration = Duration::from_secs(3600);
const JOIN: u8 = 1;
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

pub(crate) fn open_bootstrap(address: SocketAddr) -> Result<TcpStream> {
    runtime()?.block_on(async {
        timeout(Duration::from_secs(3), async {
            let mut stream = TcpStream::connect(address).await?;
            stream.write_u8(BOOTSTRAP).await?;
            Ok::<_, anyhow::Error>(stream)
        })
        .await
        .context("timed out connecting to device service")?
    })
}

pub(crate) fn bootstrap_interactive(destination: &Destination, stream: TcpStream) -> Result<()> {
    let label = destination.label.clone();
    let address = destination.address;
    let username = destination.username.clone();
    bootstrap_stream(
        destination,
        stream,
        |peer| confirm_host(&label, address, peer),
        |_| {
            let prompt = format!("{username}@{label}'s password: ");
            rpassword::prompt_password(prompt)
                .map(Zeroizing::new)
                .map_err(BootstrapError::Io)
        },
    )
}

pub(crate) fn bootstrap_stream(
    destination: &Destination,
    stream: TcpStream,
    confirm_host: impl FnOnce(&Peer) -> bool,
    password: impl FnOnce(&str) -> Result<Zeroizing<String>, BootstrapError>,
) -> Result<()> {
    let name = destination.profile.as_str();
    validate(name)?;
    ensure!(
        name != keys::HOST,
        "the host key cannot have a device profile"
    );
    keys::ensure_key(name).context("prepare viewer TPM identity")?;
    let _lock = keys::lock(name)?;
    let identity = keys::open(name)?;
    let certificate = identity.peer().as_der().to_vec();
    let host = runtime()?
        .block_on(enrollment::bootstrap(
            stream,
            identity,
            &destination.username,
            confirm_host,
            password,
        ))
        .map_err(|error| match error {
            BootstrapError::Denied => anyhow::anyhow!("authentication failed"),
            BootstrapError::HostRejected => anyhow::anyhow!("host key verification failed"),
            other => anyhow::Error::new(other),
        })?;
    let profile = Profile {
        name: name.into(),
        address: destination.address,
        certificate,
        server: host.as_der().to_vec(),
    };
    profile.save()?;
    Ok(())
}

fn confirm_host(label: &str, address: SocketAddr, peer: &Peer) -> bool {
    let fingerprint = BASE64URL_NOPAD.encode(peer.id().as_bytes());
    eprintln!("The authenticity of host '{label} ({address})' can't be established.");
    eprintln!("Host key fingerprint is SHA256:{fingerprint}.");
    eprint!("Are you sure you want to continue connecting (yes/no)? ");
    let _ = std::io::stderr().flush();
    let mut answer = String::new();
    if std::io::stdin().lock().read_line(&mut answer).is_err() {
        return false;
    }
    answer.trim().eq_ignore_ascii_case("yes")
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
    let client = runtime()?
        .block_on(enrollment::join(tcp, identity, code, Default::default()))
        .context("enrollment failed; check the invitation, host pin and five-minute expiry")?;
    let profile = Profile {
        name: name.into(),
        address,
        certificate,
        server: client.server().as_der().to_vec(),
    };
    profile.save()?;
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
