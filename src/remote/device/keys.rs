//! Names are local to Teal. Only a saved ownership record can select a TPM key.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use data_encoding::HEXLOWER;
use keyring::Entry;
use serde::Serialize;
use sshake::{Identity, Peer, tpm::Key};
use zeroize::Zeroizing;

use super::directory;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(test)]
mod tests;

pub(super) const HOST: &str = "host";

const SERVICE: &str = "teal.device.v1";
const LIFECYCLE_LOCK: &str = "lifecycle.lock";
const KEY_LOCK_PREFIX: &str = "lock-";

#[cfg(windows)]
const BACKEND: &str = "windows-cng";
#[cfg(target_os = "linux")]
const BACKEND: &str = "linux-tpm";

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct KeyInfo {
    /// Full lowercase hex SHA-256 of the certificate's subject public key.
    pub id: String,
    pub name: String,
    pub backend: String,
    pub locator: String,
    pub status: String,
}

pub(super) fn validate(name: &str) -> Result<()> {
    ensure!(
        (1..=48).contains(&name.len())
            && name
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'-' | b'_')),
        "use 1–48 lowercase letters, digits, underscores or hyphens"
    );
    Ok(())
}

// A replacement has a distinct persistent key while its profile is being
// switched. The separator cannot occur in a profile or manually chosen name.
pub(super) fn owner(key: &str) -> Result<&str> {
    let Some((name, suffix)) = key.split_once('.') else {
        validate(key)?;
        return Ok(key);
    };
    validate(name)?;
    ensure!(
        name != HOST && suffix.len() == 32 && HEXLOWER.decode(suffix.as_bytes()).is_ok(),
        "invalid replacement key"
    );
    Ok(name)
}

fn lock_file(file: &Path) -> Result<File> {
    Ok(File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(file)?)
}

pub(super) fn lock(name: &str) -> Result<File> {
    owner(name)?;
    let file = lock_file(&directory()?.join(format!("{KEY_LOCK_PREFIX}{name}")))?;
    file.try_lock().context("device identity is in use")?;
    Ok(file)
}

/// Serializes profile and key changes across Teal processes. Callers acquire
/// this externally; key operations do not acquire it themselves.
pub(super) fn lifecycle() -> Result<File> {
    let file = lock_file(&directory()?.join(LIFECYCLE_LOCK))?;
    file.try_lock()
        .context("another Teal process is changing device profiles or keys")?;
    Ok(file)
}

fn record(name: &str) -> Result<Entry> {
    owner(name)?;
    Ok(Entry::new(SERVICE, name)?)
}

#[cfg(windows)]
fn key_name(name: &str) -> String {
    format!("Teal.Device.v1.{name}")
}

struct Record {
    peer: Peer,
    #[cfg(target_os = "linux")]
    handle: u32,
    #[cfg(target_os = "linux")]
    secret: Zeroizing<[u8; 32]>,
}

impl Record {
    fn parse(data: &[u8]) -> Result<Self> {
        #[cfg(windows)]
        {
            Ok(Self {
                peer: Peer::from_der(data)?,
            })
        }
        #[cfg(target_os = "linux")]
        {
            let (handle, data) = data
                .split_first_chunk::<4>()
                .context("missing TPM handle")?;
            let (secret, cert) = data
                .split_first_chunk::<32>()
                .context("missing TPM authorization")?;
            Ok(Self {
                handle: u32::from_be_bytes(*handle),
                secret: Zeroizing::new(*secret),
                peer: Peer::from_der(cert)?,
            })
        }
    }

    #[cfg(windows)]
    fn locator(&self, name: &str) -> String {
        key_name(name)
    }

    #[cfg(target_os = "linux")]
    fn locator(&self, _name: &str) -> String {
        format!("{:#010x}", self.handle)
    }
}

fn stored(entry: &Entry, name: &str) -> Result<Option<Record>> {
    match entry.get_secret() {
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(error) => Err(error.into()),
        Ok(data) => {
            let data = Zeroizing::new(data);
            Record::parse(&data)
                .map(Some)
                .with_context(|| format!("invalid ownership record for key `{name}`"))
        }
    }
}

fn peer_from_entry(entry: &Entry, name: &str) -> Result<Option<Peer>> {
    Ok(stored(entry, name)?.map(|record| record.peer))
}

/// Read the saved certificate without opening or signing with its TPM key.
pub(super) fn peer(name: &str) -> Result<Option<Peer>> {
    let entry = record(name)?;
    peer_from_entry(&entry, name)
}

fn parse_fingerprint(expected: &str) -> Result<[u8; 32]> {
    ensure!(
        expected.len() == 64
            && expected
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)),
        "expected a full lowercase key fingerprint"
    );
    HEXLOWER
        .decode(expected.as_bytes())
        .context("invalid key fingerprint")?
        .try_into()
        .map_err(|_| anyhow::anyhow!("invalid key fingerprint"))
}

fn verify_expected(record: &Record, expected: &str) -> Result<()> {
    let expected = parse_fingerprint(expected)?;
    let actual = record.peer.key_fingerprint()?;
    ensure!(actual == expected, "key fingerprint does not match");
    Ok(())
}

#[cfg(windows)]
fn open_key(name: &str, _record: &Record) -> std::result::Result<Key, sshake::Error> {
    Key::open(&key_name(name))
}

#[cfg(target_os = "linux")]
fn open_key(_name: &str, record: &Record) -> std::result::Result<Key, sshake::Error> {
    Key::open(record.handle, &record.secret)
}

#[cfg(windows)]
fn remove_key(name: &str, record: &Record) -> std::result::Result<(), sshake::Error> {
    Key::delete_matching(&key_name(name), &record.peer)
}

#[cfg(target_os = "linux")]
fn remove_key(_name: &str, record: &Record) -> std::result::Result<(), sshake::Error> {
    Key::delete_matching(record.handle, &record.peer)
}

fn is_missing(error: &sshake::Error) -> bool {
    let message = error.to_string();
    #[cfg(windows)]
    {
        // NTE_BAD_KEYSET from NCryptOpenKey.
        message.contains("0x80090016") || message.contains("Keyset does not exist")
    }
    #[cfg(target_os = "linux")]
    {
        message.contains("key unavailable: no key at")
    }
}

enum Probe {
    Opened([u8; 32]),
    Missing,
    Unavailable,
}

fn classify(expected: [u8; 32], probe: Probe) -> &'static str {
    match probe {
        Probe::Opened(actual) if actual == expected => "available",
        Probe::Opened(_) => "mismatch",
        Probe::Missing => "missing",
        Probe::Unavailable => "unavailable",
    }
}

fn probe_key(name: &str, record: &Record) -> Probe {
    match open_key(name, record) {
        Ok(key) => match key.key_fingerprint() {
            Ok(actual) => Probe::Opened(actual),
            Err(_) => Probe::Unavailable,
        },
        Err(error) if is_missing(&error) => Probe::Missing,
        Err(_) => Probe::Unavailable,
    }
}

fn key_names(dir: &Path) -> Result<BTreeSet<String>> {
    let mut names = BTreeSet::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let file = entry.file_name();
        let Some(file) = file.to_str() else {
            continue;
        };
        let Some(name) = file.strip_prefix(KEY_LOCK_PREFIX) else {
            continue;
        };
        if owner(name).is_ok() {
            names.insert(name.to_owned());
        }
    }
    Ok(names)
}

/// Discover owned key records through retained per-key lock files. Lock names
/// without authoritative keyring records are ignored.
pub(super) fn inventory() -> Result<Vec<KeyInfo>> {
    let dir = directory()?;
    let mut keys = Vec::new();
    for name in key_names(&dir)? {
        let entry = record(&name)?;
        let Some(record) = stored(&entry, &name)? else {
            continue;
        };
        let expected = record.peer.key_fingerprint()?;
        let status = classify(expected, probe_key(&name, &record));
        keys.push(KeyInfo {
            id: HEXLOWER.encode(&expected),
            locator: record.locator(&name),
            name,
            backend: BACKEND.into(),
            status: status.into(),
        });
    }
    Ok(keys)
}

pub(super) fn create(name: &str, handles: &[&str]) -> Result<Peer> {
    provision(name, handles, false)
}

/// An existing credential is authoritative, including when it cannot be
/// opened. Never turn a locked keyring or missing TPM key into a new identity.
pub(super) fn ensure_key(name: &str) -> Result<()> {
    provision(name, &[], true)?;
    Ok(())
}

fn provision(name: &str, handles: &[&str], reuse: bool) -> Result<Peer> {
    #[cfg(target_os = "linux")]
    let _handles = lock_handles()?;
    let _lock = lock(name)?;
    let entry = record(name)?;
    match stored(&entry, name)? {
        Some(record) if reuse => return Ok(record.peer),
        Some(_) => bail!("Teal key already exists"),
        None => {}
    }
    #[cfg(windows)]
    let identity = {
        ensure!(handles.is_empty(), "Windows keys use names only");
        Key::create(&key_name(name))?.issue()?
    };
    #[cfg(target_os = "linux")]
    let (identity, handle, secret) = {
        let (parent, handle) = linux::select(handles)?;
        let mut secret = Zeroizing::new([0; 32]);
        getrandom::fill(&mut *secret).map_err(|_| anyhow::anyhow!("random source unavailable"))?;
        let mut key = Key::create_under(parent, &secret).with_context(|| {
            format!("cannot create a signing key under TPM parent {parent:#010x}")
        })?;
        key.persist(handle).with_context(|| {
            format!(
                "cannot persist TPM key at {handle:#010x}; check owner authorization and available storage"
            )
        })?;
        (key.issue()?, handle, secret)
    };
    let mut data = Zeroizing::new(Vec::new());
    #[cfg(target_os = "linux")]
    {
        data.extend(handle.to_be_bytes());
        data.extend_from_slice(&*secret);
    }
    data.extend_from_slice(identity.peer().as_der());
    if let Err(error) = entry.set_secret(&data) {
        drop(identity);
        let record = Record::parse(&data).context("invalid provisioned key record")?;
        drop_key(name, &record).context("could not save or roll back TPM key")?;
        return Err(error.into());
    }
    Ok(identity.peer().clone())
}

fn drop_key(name: &str, record: &Record) -> Result<()> {
    match remove_key(name, record) {
        Ok(()) => Ok(()),
        Err(error) if is_missing(&error) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

pub(super) fn open(name: &str) -> Result<Identity> {
    let entry = record(name)?;
    let record = stored(&entry, name)?.context("missing key ownership record")?;
    let key = open_key(name, &record)?;
    Ok(key.restore(record.peer)?)
}

/// Delete only the key whose public key fingerprint matches `expected`. A
/// backend key that is already missing is treated as removed; unavailable or
/// mismatched backend keys are never evicted.
pub(super) fn delete(name: &str, expected: &str) -> Result<()> {
    #[cfg(target_os = "linux")]
    let _handles = lock_handles()?;
    let _lock = lock(name)?;
    let entry = record(name)?;
    let record = stored(&entry, name)?.context("missing key ownership record")?;
    verify_expected(&record, expected)?;
    drop_key(name, &record)?;
    entry.delete_credential()?;
    Ok(())
}

#[cfg(target_os = "linux")]
fn lock_handles() -> Result<File> {
    let file = lock_file(&directory()?.join("persistent-handles.lock"))?;
    file.try_lock()
        .context("another Teal process is changing TPM handles")?;
    Ok(file)
}
