//! Only the OS credential store selects the current registry generation.
//! Device labels are reported display metadata and carry no trust.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context, Result, ensure};
use data_encoding::HEXLOWER;
use keyring::Entry;
use serde::{Deserialize, Serialize};
use sshake::enrollment::DeviceName;
use sshake::{Device, DeviceId, RegistrySnapshot, Service};

use super::{directory, keys};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Label {
    user: String,
    hostname: String,
}

type Labels = BTreeMap<String, Label>;
const LABELS_FILE: &str = "labels.json";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct DeviceInfo {
    pub id: String,
    pub status: String,
    pub account: String,
    pub user: Option<String>,
    pub hostname: Option<String>,
    pub fingerprint: String,
}

pub(super) fn device_id(id: DeviceId) -> String {
    HEXLOWER.encode(&id.to_bytes())
}

fn rows(devices: Vec<Device>, labels: &Labels, connected: &HashSet<DeviceId>) -> Vec<DeviceInfo> {
    let mut rows: Vec<_> = devices
        .into_iter()
        .map(|device| {
            let id = device_id(device.id());
            let label = labels.get(&id);
            let status = if device.is_suspended() {
                "suspended"
            } else if connected.contains(&device.id()) {
                "connected"
            } else {
                "enrolled"
            };
            DeviceInfo {
                user: label.map(|label| label.user.clone()),
                hostname: label.map(|label| label.hostname.clone()),
                fingerprint: HEXLOWER.encode(device.credential().as_bytes()),
                id,
                status: status.to_owned(),
                account: device.principal().account().to_owned(),
            }
        })
        .collect();
    rows.sort_unstable_by(|a, b| a.id.cmp(&b.id));
    rows
}

pub(super) struct Registry {
    pub service: Service,
    pin: Entry,
    path: PathBuf,
    current: Mutex<Option<[u8; 32]>>,
    labels: Mutex<Labels>,
    _lock: fs::File,
}

impl Registry {
    pub fn open() -> Result<Self> {
        keys::ensure_key(keys::HOST).context("prepare host TPM identity")?;
        let lock = keys::lock(keys::HOST)?;
        let identity = keys::open(keys::HOST)?;
        let id = HEXLOWER.encode(identity.peer().id().as_bytes());
        let pin = Entry::new("teal.registry.v1", &id)?;
        let path = directory()?.join(format!("registry-{id}"));
        Self::load(identity, pin, path, lock)
    }

    fn load(identity: sshake::Identity, pin: Entry, path: PathBuf, lock: fs::File) -> Result<Self> {
        let (service, current) = match pin.get_secret() {
            Ok(bytes) => {
                let expected = bytes
                    .as_slice()
                    .try_into()
                    .context("invalid registry fingerprint")?;
                let bytes =
                    fs::read(generation(&path, &expected)).context("read pinned registry")?;
                (Service::restore(identity, &bytes, expected)?, expected)
            }
            Err(keyring::Error::NoEntry) if !path.try_exists()? => {
                fs::create_dir(&path)?;
                let service = Service::new(identity);
                let current = publish(&service, &path, &pin)?;
                (service, current)
            }
            Err(error) => return Err(error.into()),
        };
        let labels = load_labels(&path).unwrap_or_else(|error| {
            warn!("ignoring unreadable device labels: {error}");
            Labels::new()
        });
        Ok(Self {
            service,
            path,
            pin,
            current: Mutex::new(Some(current)),
            labels: Mutex::new(labels),
            _lock: lock,
        })
    }

    #[cfg(test)]
    pub(super) fn temporary(path: PathBuf) -> Result<Self> {
        let lock = tempfile::tempfile()?;
        Self::load(sshake::Identity::generate()?, mock_entry(), path, lock)
    }

    pub fn healthy(&self) -> bool {
        self.current.lock().unwrap().is_some()
    }

    pub fn save(&self) -> Result<()> {
        // Take the snapshot under the writer lock so an older completion can
        // never overwrite a newer revocation. Disable admission on failure.
        let mut current = self.current.lock().unwrap();
        let previous = current
            .take()
            .context("registry unavailable; stop the listener")?;
        let next = publish(&self.service, &self.path, &self.pin)?;
        *current = Some(next);
        if previous != next {
            let _ = fs::remove_file(generation(&self.path, &previous));
        }
        Ok(())
    }

    pub fn devices(&self, connected: &HashSet<DeviceId>) -> Result<Vec<DeviceInfo>> {
        let devices = self.service.devices()?;
        let labels = self.labels.lock().unwrap();
        Ok(rows(devices, &labels, connected))
    }

    // A delayed enrollment must not restore a revoked device's label.
    pub fn update_label(&self, device: &Device, name: Option<&DeviceName>) {
        let mut labels = self.labels.lock().unwrap();
        let id = device_id(device.id());
        let label = name
            .filter(|_| device.is_active() || device.is_suspended())
            .map(|name| Label {
                user: name.user().into(),
                hostname: name.hostname().into(),
            });
        if labels.get(&id) == label.as_ref() {
            return;
        }
        if let Some(label) = label {
            labels.insert(id, label);
        } else {
            labels.remove(&id);
        }
        if let Err(error) = write_labels(&self.path, &labels) {
            warn!("cannot save device labels: {error}");
        }
    }
}

pub(crate) fn offline_clients() -> Result<Vec<DeviceInfo>> {
    let dir = directory()?;
    if !dir.join("lock-host").try_exists()? {
        return Ok(Vec::new());
    }
    let Some(peer) = keys::peer(keys::HOST)? else {
        return Ok(Vec::new());
    };
    let host_id = HEXLOWER.encode(peer.id().as_bytes());
    let pin = Entry::new("teal.registry.v1", &host_id)?;
    let expected = match pin.get_secret() {
        Ok(bytes) => bytes
            .as_slice()
            .try_into()
            .context("invalid registry fingerprint")?,
        Err(keyring::Error::NoEntry) => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let path = dir.join(format!("registry-{host_id}"));
    let bytes = fs::read(generation(&path, &expected)).context("read pinned registry")?;
    let devices = RegistrySnapshot::inspect(peer.id(), &bytes, expected)?;
    let labels = load_labels(&path).unwrap_or_else(|error| {
        warn!("ignoring unreadable device labels: {error}");
        Labels::new()
    });
    Ok(rows(devices, &labels, &HashSet::new()))
}

fn load_labels(path: &Path) -> Result<Labels> {
    let file = path.join(LABELS_FILE);
    if !file.try_exists()? {
        return Ok(Labels::new());
    }
    let mut labels: Labels = serde_json::from_slice(&fs::read(file)?)?;
    // The file is outside the pinned snapshot. Revalidate every untrusted
    // display field before exposing it.
    labels.retain(|id, label| valid_id(id) && valid_label(label));
    Ok(labels)
}

fn valid_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn valid_label(label: &Label) -> bool {
    DeviceName::new(label.user.as_str(), label.hostname.as_str()).is_ok()
}

fn write_labels(path: &Path, labels: &Labels) -> Result<()> {
    let mut file = tempfile::NamedTempFile::new_in(path)?;
    file.write_all(&serde_json::to_vec(labels)?)?;
    file.as_file().sync_all()?;
    file.persist(path.join(LABELS_FILE))?;
    Ok(())
}

fn generation(path: &Path, fingerprint: &[u8; 32]) -> PathBuf {
    path.join(HEXLOWER.encode(fingerprint))
}

// Commit by changing the trusted pin only after the new file is durable.
// Never replace a file that another process may still have open on Windows.
fn publish(service: &Service, path: &Path, pin: &Entry) -> Result<[u8; 32]> {
    let snapshot = service.snapshot()?;
    let fingerprint = snapshot.fingerprint();
    let target = generation(path, &fingerprint);
    match fs::File::create_new(&target) {
        Ok(mut file) => {
            file.write_all(snapshot.as_bytes())
                .context("write registry generation")?;
            file.sync_all().context("sync registry generation")?;
            #[cfg(unix)]
            fs::File::open(path)?.sync_all()?;
        }
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            ensure!(
                fs::read(&target)? == snapshot.as_bytes(),
                "conflicting registry generation"
            );
        }
        Err(err) => return Err(err).context("create registry generation"),
    }
    pin.set_secret(&fingerprint)
        .context("commit registry fingerprint")?;
    Ok(fingerprint)
}

#[cfg(test)]
fn mock_entry() -> Entry {
    Entry {
        inner: keyring_core::Entry::new_with_credential(std::sync::Arc::new(
            keyring_core::mock::Cred {
                specifiers: ("teal.registry.v1".to_string(), "test".to_string()),
                inner: Default::default(),
            },
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_reject_control_characters_and_invalid_fields() -> Result<()> {
        let dir = tempfile::tempdir()?;
        fs::write(
            dir.path().join(LABELS_FILE),
            r#"{
                "0123456789abcdef0123456789abcdef": {"user":"alice","hostname":"pc"},
                "ffffffffffffffffffffffffffffffff": {"user":"bad\nuser","hostname":"pc"},
                "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee": {"user":"alice","hostname":"bad host"},
                "dddddddddddddddddddddddddddddddd": {"user":"alice","hostname":"bad@host"},
                "not-an-id": {"user":"alice","hostname":"pc"}
            }"#,
        )?;
        let labels = load_labels(dir.path())?;
        assert_eq!(labels.len(), 1);
        assert_eq!(
            labels["0123456789abcdef0123456789abcdef"],
            Label {
                user: "alice".into(),
                hostname: "pc".into(),
            }
        );
        Ok(())
    }

    #[test]
    fn persisted_suspension_and_rollback_check() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("snapshot");
        let identity = sshake::Identity::generate()?;
        let pin = mock_entry();
        let registry = Registry::load(identity.clone(), pin, path.clone(), tempfile::tempfile()?)?;
        let client = sshake::Identity::generate()?;
        let device =
            registry
                .service
                .remember("owner", client.peer(), sshake::Expiration::Never)?;
        let rows = registry.devices(&HashSet::new())?;
        assert_eq!(rows[0].status, "enrolled");
        assert_eq!(rows[0].account, "owner");
        assert!(rows[0].user.is_none());
        assert_eq!(
            rows[0].fingerprint,
            HEXLOWER.encode(client.peer().id().as_bytes())
        );
        let connected = HashSet::from([device.id()]);
        assert_eq!(registry.devices(&connected)?[0].status, "connected");
        let label = DeviceName::new("viewer", "laptop")?;
        registry.update_label(&device, Some(&label));
        registry.save()?;
        let previous = fs::read(generation(
            &path,
            &registry.current.lock().unwrap().unwrap(),
        ))?;
        assert!(registry.service.suspend_device(device.id()));
        registry.save()?;
        let registry = Registry::load(
            identity.clone(),
            registry.pin,
            path.clone(),
            tempfile::tempfile()?,
        )?;
        let rows = registry.devices(&HashSet::new())?;
        assert_eq!(rows[0].status, "suspended");
        assert_eq!(rows[0].user.as_deref(), Some("viewer"));
        assert_eq!(rows[0].hostname.as_deref(), Some("laptop"));
        fs::write(
            generation(&path, &registry.current.lock().unwrap().unwrap()),
            previous,
        )?;
        assert!(Registry::load(identity, registry.pin, path, tempfile::tempfile()?).is_err());
        Ok(())
    }

    #[test]
    fn offline_inspection_requires_the_trusted_pin() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("snapshot");
        let registry = Registry::load(
            sshake::Identity::generate()?,
            mock_entry(),
            path,
            tempfile::tempfile()?,
        )?;
        let client = sshake::Identity::generate()?;
        let device =
            registry
                .service
                .remember("alice", client.peer(), sshake::Expiration::Never)?;
        let snapshot = registry.service.snapshot()?;
        let inspected = RegistrySnapshot::inspect(
            registry.service.peer().id(),
            snapshot.as_bytes(),
            snapshot.fingerprint(),
        )?;
        assert_eq!(inspected.len(), 1);
        assert_eq!(inspected[0].id(), device.id());
        assert!(
            RegistrySnapshot::inspect(registry.service.peer().id(), snapshot.as_bytes(), [0; 32],)
                .is_err()
        );
        Ok(())
    }
}
