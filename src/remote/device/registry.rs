//! Only the OS credential store selects the current registry generation.
//! Device labels are display metadata and carry no trust.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context, Result, ensure};
use data_encoding::HEXLOWER;
use keyring::Entry;
use serde::Serialize;
use sshake::{Device, DeviceId, Service};

use super::{directory, keys};

type Hostnames = BTreeMap<String, String>;
const LABELS_FILE: &str = "labels.json";

#[derive(Serialize)]
pub(crate) struct DeviceInfo {
    pub id: String,
    pub status: &'static str,
    pub account: String,
    pub hostname: Option<String>,
}

pub(super) fn device_id(id: DeviceId) -> String {
    HEXLOWER.encode(&id.to_bytes())
}

pub(super) struct Registry {
    pub service: Service,
    pin: Entry,
    path: PathBuf,
    current: Mutex<Option<[u8; 32]>>,
    labels: Mutex<Hostnames>,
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
            eprintln!("teal: ignoring unreadable device labels: {error}");
            Hostnames::new()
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

    pub fn devices(&self) -> Result<Vec<DeviceInfo>> {
        let devices = self.service.devices()?;
        let labels = self.labels.lock().unwrap();
        let mut rows = Vec::with_capacity(devices.len());
        for device in devices {
            let id = device_id(device.id());
            rows.push(DeviceInfo {
                hostname: labels.get(&id).cloned(),
                id,
                status: if device.is_suspended() {
                    "suspended"
                } else {
                    "active"
                },
                account: device.principal().account().into(),
            });
        }
        drop(labels);
        rows.sort_unstable_by(|a, b| a.id.cmp(&b.id));
        Ok(rows)
    }

    // A delayed enrollment must not restore a revoked device's label.
    pub fn update_label(&self, device: &Device, hostname: Option<&str>) {
        let mut labels = self.labels.lock().unwrap();
        let id = device_id(device.id());
        let hostname = hostname.filter(|_| device.is_active() || device.is_suspended());
        if labels.get(&id).map(String::as_str) == hostname {
            return;
        }
        if let Some(host) = hostname {
            labels.insert(id, host.into());
        } else {
            labels.remove(&id);
        }
        if let Err(error) = write_labels(&self.path, &labels) {
            eprintln!("teal: cannot save device labels: {error}");
        }
    }
}

fn load_labels(path: &Path) -> Result<Hostnames> {
    let file = path.join(LABELS_FILE);
    if !file.try_exists()? {
        return Ok(Hostnames::new());
    }
    let mut labels: Hostnames = serde_json::from_slice(&fs::read(file)?)?;
    // The file is outside the pinned snapshot. Keep terminal controls out of list output.
    labels.retain(|_, host| {
        (1..=255).contains(&host.len())
            && !host
                .chars()
                .any(|c| c.is_control() || c.is_whitespace() || c == '@')
    });
    Ok(labels)
}

fn write_labels(path: &Path, labels: &Hostnames) -> Result<()> {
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
    fn labels_reject_control_characters() -> Result<()> {
        let dir = tempfile::tempdir()?;
        fs::write(dir.path().join(LABELS_FILE), r#"{"id":"bad\nrow"}"#)?;
        assert!(load_labels(dir.path())?.is_empty());
        Ok(())
    }

    #[test]
    fn persisted_suspension_and_rollback_check() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("snapshot");
        let identity = sshake::Identity::generate()?;
        let pin = mock_entry();
        let registry = Registry::load(identity.clone(), pin, path.clone(), tempfile::tempfile()?)?;
        let viewer = sshake::Identity::generate()?;
        let device =
            registry
                .service
                .remember("owner", viewer.peer(), sshake::Expiration::Never)?;
        assert!(registry.devices()?[0].hostname.is_none());
        registry.update_label(&device, Some("viewer"));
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
        assert!(registry.service.devices()?[0].is_suspended());
        assert_eq!(registry.devices()?[0].hostname.as_deref(), Some("viewer"));
        fs::write(
            generation(&path, &registry.current.lock().unwrap().unwrap()),
            previous,
        )?;
        assert!(Registry::load(identity, registry.pin, path, tempfile::tempfile()?).is_err());
        Ok(())
    }
}
