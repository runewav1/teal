//! Only the OS credential store selects the current registry generation.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context, Result, ensure};
use data_encoding::HEXLOWER;
use keyring::Entry;
use sshake::Service;

use super::{directory, keys};

pub(super) struct Registry {
    pub service: Service,
    pin: Entry,
    path: PathBuf,
    current: Mutex<Option<[u8; 32]>>,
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
        Ok(Self {
            service,
            path,
            pin,
            current: Mutex::new(Some(current)),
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
        fs::write(
            generation(&path, &registry.current.lock().unwrap().unwrap()),
            previous,
        )?;
        assert!(Registry::load(identity, registry.pin, path, tempfile::tempfile()?).is_err());
        Ok(())
    }
}
