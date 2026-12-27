//! Only the OS credential store selects the current registry generation.

use std::fs;
use std::io::Write;
use std::path::PathBuf;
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
    healthy: Mutex<bool>,
    _lock: fs::File,
}

impl Registry {
    pub fn open() -> Result<Self> {
        let lock = keys::lock(keys::HOST)?;
        let identity = keys::open(keys::HOST)?;
        let id = HEXLOWER.encode(identity.peer().id().as_bytes());
        let pin = Entry::new("teal.registry.v1", &id)?;
        let path = directory()?.join(format!("registry-{id}"));
        Self::load(identity, pin, path, lock)
    }

    fn load(identity: sshake::Identity, pin: Entry, path: PathBuf, lock: fs::File) -> Result<Self> {
        let service = match pin.get_secret() {
            Ok(bytes) => {
                let expected = bytes
                    .as_slice()
                    .try_into()
                    .context("invalid registry fingerprint")?;
                Service::restore(identity, &fs::read(&path)?, expected)?
            }
            Err(keyring::Error::NoEntry) if !path.try_exists()? => Service::new(identity),
            Err(error) => return Err(error.into()),
        };
        let registry = Self {
            service,
            path,
            pin,
            healthy: Mutex::new(true),
            _lock: lock,
        };
        if !registry.path.try_exists()? {
            registry.save()?;
        }
        Ok(registry)
    }

    #[cfg(test)]
    pub(super) fn temporary(path: PathBuf) -> Result<Self> {
        let lock = tempfile::tempfile()?;
        let pin = Entry::new_with_credential(Box::<keyring::mock::MockCredential>::default());
        Self::load(sshake::Identity::generate()?, pin, path, lock)
    }

    pub fn healthy(&self) -> bool {
        *self.healthy.lock().unwrap()
    }

    pub fn save(&self) -> Result<()> {
        // Take the snapshot under the writer lock so an older completion can
        // never overwrite a newer revocation. A torn update fails closed.
        let mut healthy = self.healthy.lock().unwrap();
        ensure!(*healthy, "registry unavailable; stop the listener");
        *healthy = false;
        let snapshot = self.service.snapshot()?;
        let mut file = tempfile::NamedTempFile::new_in(self.path.parent().unwrap())?;
        file.write_all(snapshot.as_bytes())?;
        file.as_file().sync_all()?;
        file.persist(&self.path)?;
        self.pin.set_secret(&snapshot.fingerprint())?;
        *healthy = true;
        Ok(())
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
        let pin = Entry::new_with_credential(Box::<keyring::mock::MockCredential>::default());
        let registry = Registry::load(identity.clone(), pin, path.clone(), tempfile::tempfile()?)?;
        let viewer = sshake::Identity::generate()?;
        let device =
            registry
                .service
                .remember("owner", viewer.peer(), sshake::Expiration::Never)?;
        registry.save()?;
        let previous = fs::read(&path)?;
        assert!(registry.service.suspend_device(device.id()));
        registry.save()?;
        let registry = Registry::load(
            identity.clone(),
            registry.pin,
            path.clone(),
            tempfile::tempfile()?,
        )?;
        assert!(registry.service.devices()?[0].is_suspended());
        fs::write(&path, previous)?;
        assert!(Registry::load(identity, registry.pin, path, tempfile::tempfile()?).is_err());
        Ok(())
    }
}
