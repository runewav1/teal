//! Installation identities and public certificate tokens.
//!
//! Only the certificate leaves the local store; the private key never does.

use anyhow::{Context, Result, ensure};
use data_encoding::{BASE64URL_NOPAD, HEXLOWER};
use rcgen::{CertificateParams, KeyPair, PKCS_ED25519};
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use sha2::{Digest, Sha256};

use super::SERVER_NAME;

pub(crate) type Cert = CertificateDer<'static>;

pub(crate) struct Identity {
    pub(super) cert: Cert,
    pub(super) key: PrivateKeyDer<'static>,
}

impl Identity {
    pub(super) fn generate() -> Result<Self> {
        let key = KeyPair::generate_for(&PKCS_ED25519)?;
        let cert = CertificateParams::new(vec![SERVER_NAME.into()])?.self_signed(&key)?;
        Ok(Self {
            cert: cert.der().clone(),
            key: PrivateKeyDer::try_from(key.serialize_der()).map_err(anyhow::Error::msg)?,
        })
    }

    pub(super) fn token(&self) -> String {
        encode(&self.cert)
    }
}

fn encode(cert: &Cert) -> String {
    format!("teal1:{}", BASE64URL_NOPAD.encode(cert.as_ref()))
}

pub(super) fn decode(token: &str) -> Result<Cert> {
    ensure!(token.len() <= 2048, "oversize Teal identity");
    let text = token
        .strip_prefix("teal1:")
        .context("expected a teal1: public identity")?;
    let cert = Cert::from(BASE64URL_NOPAD.decode(text.as_bytes())?);
    rustls::RootCertStore::empty().add(cert.clone())?;
    Ok(cert)
}

pub(super) fn fingerprint(cert: &Cert) -> String {
    fingerprint_bytes(cert.as_ref())
}

pub(super) fn fingerprint_bytes(bytes: &[u8]) -> String {
    HEXLOWER.encode(&Sha256::digest(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_round_trip_and_fingerprint_the_certificate() -> Result<()> {
        let identity = Identity::generate()?;
        let token = identity.token();
        assert!(token.starts_with("teal1:"));
        assert_eq!(decode(&token)?, identity.cert);
        assert_eq!(fingerprint(&identity.cert).len(), 64);
        assert!(decode("teal1:not-base64").is_err());
        Ok(())
    }
}
