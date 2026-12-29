//! Interactive first contact. Only failure to reach the listener allows SSH fallback.

use std::io::{BufRead, Write};
use std::net::SocketAddr;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use data_encoding::BASE64URL_NOPAD;
use sshake::{
    Peer,
    enrollment::{self, BootstrapError},
};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio::time::timeout;
use zeroize::Zeroizing;

use super::{
    BOOTSTRAP, Profile,
    address::{self, Destination},
    keys, runtime, validate,
};

pub(crate) struct FirstContact {
    destination: Destination,
    stream: TcpStream,
}

impl FirstContact {
    pub(crate) fn connect(host: &str) -> Result<Self> {
        let destination = address::resolve(host)?;
        let stream = runtime()?
            .block_on(timeout_connect(destination.address))
            .with_context(|| format!("cannot reach device service for {host}"))?;
        Ok(Self {
            destination,
            stream,
        })
    }

    pub(crate) fn authenticate(self, name: &str) -> Result<()> {
        let label = self.destination.label.clone();
        let address = self.destination.address;
        self.enroll(
            name,
            |peer| confirm_host(&label, address, peer),
            |username| {
                rpassword::prompt_password(format!("{username}@{label}'s password: "))
                    .map(Zeroizing::new)
                    .map_err(BootstrapError::Io)
            },
        )
    }

    pub(super) fn enroll(
        self,
        name: &str,
        confirm_host: impl FnOnce(&Peer) -> bool,
        password: impl FnOnce(&str) -> Result<Zeroizing<String>, BootstrapError>,
    ) -> Result<()> {
        let Self {
            destination,
            mut stream,
        } = self;
        runtime()?.block_on(stream.write_u8(BOOTSTRAP))?;
        validate(name)?;
        ensure!(
            name != keys::HOST,
            "the host key cannot have a device profile"
        );
        keys::ensure_key(name).context("prepare viewer TPM identity")?;
        let _lock = keys::lock(name)?;
        ensure!(!Profile::exists(name)?, "device profile already exists");
        let identity = keys::open(name)?;
        let certificate = identity.peer().as_der().to_vec();
        let hostname = gethostname::gethostname();
        let host = runtime()?
            .block_on(enrollment::bootstrap(
                stream,
                identity,
                &destination.username,
                hostname
                    .to_str()
                    .context("computer hostname is not UTF-8")?,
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
        profile.save()
    }
}

async fn timeout_connect(address: SocketAddr) -> Result<TcpStream> {
    Ok(timeout(Duration::from_secs(3), TcpStream::connect(address)).await??)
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
