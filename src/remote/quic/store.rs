//! Persistent Teal identity and legacy manual pairing state.
//!
//! The identity file lives in the user's private Teal config directory. The
//! `clients` and `servers` directories hold manually authorized peers until the
//! SSH bootstrap path replaces them.

use std::fs;
use std::io::{ErrorKind, Write};
use std::path::PathBuf;

use anyhow::{Context, Result, ensure};
use data_encoding::{BASE64URL_NOPAD, HEXLOWER};
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use zeroize::Zeroizing;

use super::identity::{Cert, Identity, decode, fingerprint, fingerprint_bytes};

pub(crate) struct Store(PathBuf);

impl Store {
    pub fn local() -> Result<Self> {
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

    pub(crate) fn identity(&self) -> Result<Identity> {
        let path = self.0.join("identity");
        if !path.try_exists()? {
            let identity = Identity::generate()?;
            // Publish the certificate and PKCS#8 key together. Concurrent
            // creators always read back the winner, never replace an identity.
            let mut file = tempfile::NamedTempFile::new_in(&self.0)?;
            writeln!(file, "{}", BASE64URL_NOPAD.encode(identity.cert.as_ref()))?;
            file.write_all(identity.key.secret_der())?;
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
        let cert = CertificateDer::from(BASE64URL_NOPAD.decode(&data[..end])?);
        let key = PrivateKeyDer::try_from(data[end + 1..].to_vec()).map_err(anyhow::Error::msg)?;
        Ok(Identity { cert, key })
    }

    pub fn public(&self) -> Result<String> {
        Ok(self.identity()?.token())
    }

    pub fn authorize(&self, token: &str) -> Result<String> {
        let _lock = self.lock_clients()?;
        let cert = decode(token)?;
        let id = fingerprint(&cert);
        self.insert("clients", &id, &cert)?;
        Ok(id)
    }

    pub fn revoke(&self, id: &str) -> Result<()> {
        let _lock = self.lock_clients()?;
        ensure!(
            id.len() == 64 && HEXLOWER.decode(id.as_bytes()).is_ok(),
            "invalid client fingerprint"
        );
        fs::remove_file(self.0.join("clients").join(id)).context("cannot revoke client")?;
        Ok(())
    }

    // The listener holds this lock for its lifetime. A successful revocation
    // must never leave an old TLS verifier accepting the revoked identity.
    pub(crate) fn lock_clients(&self) -> Result<fs::File> {
        let lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.0.join("clients.lock"))?;
        lock.try_lock()
            .context("client list in use; run `teal +service unlisten` first")?;
        Ok(lock)
    }

    pub(crate) fn clients(&self) -> Result<Vec<Cert>> {
        let dir = self.0.join("clients");
        if !dir.try_exists()? {
            return Ok(Vec::new());
        }
        let mut certs = Vec::new();
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let cert = Cert::from(fs::read(entry.path())?);
            ensure!(
                entry.file_name() == fingerprint(&cert).as_str(),
                "invalid client certificate file"
            );
            certs.push(cert);
        }
        Ok(certs)
    }

    pub fn authorized(&self) -> Result<Vec<String>> {
        let mut ids: Vec<_> = self.clients()?.iter().map(fingerprint).collect();
        ids.sort();
        Ok(ids)
    }

    pub fn trust(&self, address: &str, token: &str) -> Result<()> {
        self.insert("servers", &server_id(address)?, &decode(token)?)
            .context(
                "different server already pinned; verify the change before using +service untrust",
            )
    }

    pub fn untrust(&self, address: &str) -> Result<()> {
        fs::remove_file(self.0.join("servers").join(server_id(address)?))?;
        Ok(())
    }

    pub(crate) fn server(&self, address: &str) -> Result<Cert> {
        let path = self.0.join("servers").join(server_id(address)?);
        Ok(Cert::from(fs::read(path).with_context(|| {
            format!("run `teal +service trust {address} SERVER_IDENTITY` first")
        })?))
    }

    fn insert(&self, directory: &str, name: &str, cert: &Cert) -> Result<()> {
        let dir = self.0.join(directory);
        fs::create_dir_all(&dir)?;
        let path = dir.join(name);
        let mut file = tempfile::NamedTempFile::new_in(&self.0)?;
        file.write_all(cert.as_ref())?;
        match file.persist_noclobber(&path) {
            Ok(_) => Ok(()),
            Err(err)
                if err.error.kind() == ErrorKind::AlreadyExists
                    && fs::read(path)? == cert.as_ref() =>
            {
                Ok(())
            }
            Err(err) => Err(err.into()),
        }
    }
}

fn server_id(address: &str) -> Result<String> {
    let (host, port) = address.rsplit_once(':').context("expected HOST:PORT")?;
    ensure!(
        !host.is_empty()
            && !address.chars().any(|c| c.is_control() || c.is_whitespace())
            && port.parse::<u16>().is_ok_and(|p| p != 0),
        "expected HOST:PORT"
    );
    Ok(fingerprint_bytes(address.to_ascii_lowercase().as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trust_is_directional_persistent_and_cannot_be_overwritten() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let a = Store::at(dir.path().join("a"))?;
        let b = Store::at(dir.path().join("b"))?;
        let token = b.public()?;
        assert_eq!(token, b.public()?);
        a.trust("host:1234", &token)?;
        assert!(a.authorized()?.is_empty());
        assert!(a.trust("host:1234", &a.public()?).is_err());
        assert_eq!(a.server("HOST:1234")?.as_ref(), b.identity()?.cert.as_ref());
        assert!(a.server("host:1235").is_err());
        let id = a.authorize(&token)?;
        assert_eq!(a.authorized()?, std::slice::from_ref(&id));
        assert!(a.revoke("../identity").is_err());
        a.revoke(&id)?;
        assert!(a.authorized()?.is_empty());
        a.untrust("host:1234")?;
        assert!(a.server("host:1234").is_err());
        Ok(())
    }
}
