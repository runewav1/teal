//! Interactive first contact. Only failure to reach the listener allows SSH fallback.

use std::io::{BufRead, Write};
use std::net::SocketAddr;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use data_encoding::{BASE64URL_NOPAD, HEXLOWER};
use sshake::{
    Peer,
    enrollment::{self, BootstrapError},
};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio::time::timeout;
use zeroize::Zeroizing;

use super::{
    AccessError, BOOTSTRAP, Profile,
    address::{self, Destination},
    auth, keys, profile, runtime,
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
            |username| prompt(username, &label),
        )
    }

    pub(super) fn enroll(
        self,
        name: &str,
        confirm_host: impl FnOnce(&Peer) -> bool,
        password: impl FnOnce(&str) -> Result<Zeroizing<String>, BootstrapError>,
    ) -> Result<()> {
        let _guard = keys::lifecycle()?;
        let key = profile::enrollment_key(name)?;
        let fresh = keys::peer(&key)?.is_none();
        keys::ensure_key(&key).context("prepare client TPM identity")?;
        self.register(name, &key, fresh, confirm_host, password)
    }

    fn register(
        self,
        name: &str,
        key: &str,
        fresh: bool,
        confirm_host: impl FnOnce(&Peer) -> bool,
        password: impl FnOnce(&str) -> Result<Zeroizing<String>, BootstrapError>,
    ) -> Result<()> {
        let Self {
            destination,
            mut stream,
        } = self;
        let identity = keys::open(key)?;
        let certificate = identity.peer().as_der().to_vec();
        let local = auth::local_name()?;
        let result = runtime()?.block_on(async {
            stream.write_u8(BOOTSTRAP).await?;
            enrollment::bootstrap(
                stream,
                identity,
                &destination.username,
                &local,
                confirm_host,
                password,
            )
            .await
        });
        let enrollment = match result {
            Ok(enrollment) => enrollment,
            Err(error) => {
                // A lost acknowledgement can leave an enrollment on the host.
                // Only roll back a newly created key on definite rejection.
                if fresh && matches!(error, BootstrapError::Denied | BootstrapError::HostRejected) {
                    let id = HEXLOWER.encode(&Peer::from_der(&certificate)?.key_fingerprint()?);
                    keys::delete(key, &id).context("could not remove unused client key")?;
                }
                return Err(match error {
                    BootstrapError::Suspended => AccessError::Suspended.into(),
                    BootstrapError::Retired => anyhow::anyhow!(
                        "key is retired; use `teal +ssh --devices keys` to remove the unused key before enrolling again"
                    ),
                    other => other.into(),
                });
            }
        };
        Profile {
            name: name.into(),
            key: key.into(),
            alias: destination.label,
            account: destination.username,
            id: HEXLOWER.encode(&enrollment.id.to_bytes()),
            user: enrollment.name.user().into(),
            hostname: enrollment.name.hostname().into(),
            address: destination.address,
            certificate,
            server: enrollment.host.as_der().to_vec(),
        }
        .save()
    }
}

impl Profile {
    pub(crate) fn reset(&self) -> Result<()> {
        self.reset_with(|username| prompt(username, &self.alias))
    }

    pub(super) fn reset_with(
        &self,
        password: impl FnOnce(&str) -> Result<Zeroizing<String>, BootstrapError>,
    ) -> Result<()> {
        let _guard = keys::lifecycle()?;
        ensure!(
            Profile::load(&self.name)? == *self,
            "profile changed; list devices again"
        );
        let device = self.client()?;
        let status = runtime()?.block_on(super::status(&self.address.to_string(), &device))?;
        match status {
            enrollment::DeviceStatus::Active(_) => {
                anyhow::bail!("device is still enrolled; revoke it on the host before resetting")
            }
            enrollment::DeviceStatus::Suspended(_) => return Err(AccessError::Suspended.into()),
            enrollment::DeviceStatus::Unknown | enrollment::DeviceStatus::Retired => {}
        }
        drop(device);
        let contact = FirstContact {
            stream: runtime()?.block_on(timeout_connect(self.address))?,
            destination: Destination {
                username: self.account.clone(),
                address: self.address,
                label: self.alias.clone(),
            },
        };
        let mut bytes = [0; 16];
        getrandom::fill(&mut bytes).map_err(|_| anyhow::anyhow!("random source unavailable"))?;
        let key = format!("{}.{}", self.name, HEXLOWER.encode(&bytes));
        keys::create(&key, &[])?;
        contact.register(
            &self.name,
            &key,
            true,
            |peer| peer.as_der() == self.server,
            password,
        )?;
        // The new profile has been atomically published. A failed cleanup
        // must not roll a working enrollment back to a spent key.
        if let Err(error) = keys::delete(&self.key, &self.key_id()?) {
            warn!("enrolled, but could not remove the previous key: {error:#}");
        }
        Ok(())
    }
}

fn prompt(username: &str, label: &str) -> Result<Zeroizing<String>, BootstrapError> {
    rpassword::prompt_password(format!("{username}@{label}'s password: "))
        .map(Zeroizing::new)
        .map_err(BootstrapError::Io)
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
