//! Names are local to Teal. Only a saved ownership record can select a TPM key.

use std::fs::File;

use anyhow::{Context, Result, ensure};
use keyring::Entry;
use sshake::{Identity, Peer, tpm::Key};

use super::directory;

#[cfg(target_os = "linux")]
mod linux;

pub(super) const HOST: &str = "host";

pub(crate) fn validate(name: &str) -> Result<()> {
    ensure!(
        (1..=48).contains(&name.len())
            && name
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'-' | b'_')),
        "use 1–48 lowercase letters, digits, underscores or hyphens"
    );
    Ok(())
}

pub(super) fn lock(name: &str) -> Result<File> {
    validate(name)?;
    let file = File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(directory()?.join(format!("lock-{name}")))?;
    file.try_lock().context("device identity is in use")?;
    Ok(file)
}

fn record(name: &str) -> Result<Entry> {
    validate(name)?;
    Ok(Entry::new("teal.device.v1", name)?)
}

#[cfg(windows)]
fn key_name(name: &str) -> String {
    format!("Teal.Device.v1.{name}")
}

pub(crate) fn create(name: &str, handles: &[&str]) -> Result<sshake::PeerId> {
    provision(name, handles, false)
}

/// An existing credential is authoritative, including when it cannot be
/// opened. Never turn a locked keyring or missing TPM key into a new identity.
pub(super) fn ensure_key(name: &str) -> Result<()> {
    provision(name, &[], true)?;
    Ok(())
}

fn provision(name: &str, handles: &[&str], reuse: bool) -> Result<sshake::PeerId> {
    #[cfg(target_os = "linux")]
    let _handles = lock_handles()?;
    let _lock = lock(name)?;
    let entry = record(name)?;
    match entry.get_secret() {
        Err(keyring::Error::NoEntry) => {}
        Err(error) => return Err(error.into()),
        Ok(data) if reuse => {
            let data = zeroize::Zeroizing::new(data);
            #[cfg(windows)]
            let peer = Peer::from_der(&data)?;
            #[cfg(target_os = "linux")]
            let peer = parts(&data)?.2;
            return Ok(peer.id());
        }
        Ok(_) => anyhow::bail!("Teal key already exists"),
    }
    #[cfg(windows)]
    let identity = {
        ensure!(handles.is_empty(), "Windows keys use names only");
        Key::create(&key_name(name))?.issue()?
    };
    #[cfg(target_os = "linux")]
    let (identity, handle, secret) = {
        let (parent, handle) = linux::select(handles)?;
        let mut secret = zeroize::Zeroizing::new([0; 32]);
        getrandom::fill(&mut *secret).map_err(|_| anyhow::anyhow!("random source unavailable"))?;
        let mut key = Key::create_under(parent, &secret).with_context(|| {
            format!("cannot create a signing key under TPM parent {parent:#010x}")
        })?;
        key.persist(handle).with_context(|| format!("cannot persist TPM key at {handle:#010x}; check owner authorization and available storage"))?;
        (key.issue()?, handle, secret)
    };
    let mut data = zeroize::Zeroizing::new(Vec::new());
    #[cfg(target_os = "linux")]
    {
        data.extend(handle.to_be_bytes());
        data.extend_from_slice(&*secret);
    }
    data.extend_from_slice(identity.peer().as_der());
    if let Err(error) = entry.set_secret(&data) {
        drop(identity);
        delete_matching(name, &data).context("could not save or roll back TPM key")?;
        return Err(error.into());
    }
    Ok(identity.peer().id())
}

#[cfg(target_os = "linux")]
fn parts(data: &[u8]) -> Result<(u32, &[u8; 32], Peer)> {
    let (handle, data) = data
        .split_first_chunk::<4>()
        .context("missing TPM handle")?;
    let (secret, cert) = data
        .split_first_chunk::<32>()
        .context("missing TPM authorization")?;
    Ok((u32::from_be_bytes(*handle), secret, Peer::from_der(cert)?))
}

pub(super) fn open(name: &str) -> Result<Identity> {
    let data = zeroize::Zeroizing::new(record(name)?.get_secret()?);
    #[cfg(windows)]
    let (key, cert) = (Key::open(&key_name(name))?, Peer::from_der(&data)?);
    #[cfg(target_os = "linux")]
    let (key, cert) = {
        let (handle, secret, cert) = parts(&data)?;
        (Key::open(handle, secret)?, cert)
    };
    Ok(key.restore(cert)?)
}

fn delete_matching(_name: &str, data: &[u8]) -> Result<()> {
    #[cfg(windows)]
    Key::delete_matching(&key_name(_name), &Peer::from_der(data)?)?;
    #[cfg(target_os = "linux")]
    {
        let (handle, _, cert) = parts(data)?;
        Key::delete_matching(handle, &cert)?;
    }
    Ok(())
}

pub(crate) fn delete(name: &str) -> Result<()> {
    #[cfg(target_os = "linux")]
    let _handles = lock_handles()?;
    let _lock = lock(name)?;
    ensure!(
        !super::profile_path(name)?.try_exists()?,
        "forget the profile first"
    );
    let entry = record(name)?;
    let data = zeroize::Zeroizing::new(entry.get_secret()?);
    delete_matching(name, &data)?;
    entry.delete_credential()?;
    Ok(())
}

#[cfg(target_os = "linux")]
fn lock_handles() -> Result<File> {
    let file = File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(directory()?.join("persistent-handles.lock"))?;
    file.try_lock()
        .context("another Teal process is changing TPM handles")?;
    Ok(file)
}
