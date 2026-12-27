//! Persistent service identity. Viewer keys stay in memory.
//!
//! The identity file lives in the user's private Teal config directory. Only
//! the certificate leaves the machine; the private key stays on disk.

use std::fs;
use std::io::{ErrorKind, Write};
use std::path::PathBuf;

use anyhow::{Context, Result, ensure};
use data_encoding::BASE64URL_NOPAD;
use sshake::{Peer, ServiceIdentity};
use zeroize::Zeroizing;

pub(crate) struct Store(pub(crate) PathBuf);

impl Store {
    pub(crate) fn local() -> Result<Self> {
        let root =
            crate::config::file::config_dir().context("Teal config directory unavailable")?;
        Self::at(root.join("remote"))
    }

    pub(crate) fn at(dir: PathBuf) -> Result<Self> {
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&dir)?;
        let meta = fs::symlink_metadata(&dir)?;
        ensure!(meta.is_dir(), "invalid remote identity directory");
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            // SAFETY: geteuid has no preconditions.
            ensure!(
                meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o077 == 0,
                "expected a private, user-owned directory: {}",
                dir.display()
            );
        }
        Ok(Self(dir))
    }

    pub(crate) fn identity(&self) -> Result<ServiceIdentity> {
        let path = self.0.join("service-sshake");
        if !path.try_exists()? {
            let identity = ServiceIdentity::generate()?;
            // Publish the certificate and PKCS#8 key together. Concurrent
            // creators always read back the winner, never replace an identity.
            let mut file = tempfile::NamedTempFile::new_in(&self.0)?;
            writeln!(file, "{}", BASE64URL_NOPAD.encode(identity.peer().as_der()))?;
            file.write_all(identity.secret_pkcs8())?;
            file.as_file().sync_all()?;
            if let Err(err) = file.persist_noclobber(&path)
                && err.error.kind() != ErrorKind::AlreadyExists
            {
                return Err(err.into());
            }
        }
        let data = Zeroizing::new(fs::read(&path)?);
        let end = data
            .iter()
            .position(|&b| b == b'\n')
            .context("invalid Teal identity")?;
        let cert = Peer::from_der(&BASE64URL_NOPAD.decode(&data[..end])?)?;
        Ok(ServiceIdentity::from_pkcs8(cert, &data[end + 1..])?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_is_created_once_and_reused() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::at(dir.path().join("store"))?;
        let first = store.identity()?;
        let second = store.identity()?;
        assert_eq!(first.peer().id(), second.peer().id());
        Ok(())
    }
}
