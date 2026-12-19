//! Installation identities and public certificate tokens.
//!
//! Only the certificate leaves the local store; the private key never does.

use anyhow::{Context, Result, ensure};
use data_encoding::BASE64URL_NOPAD;
use rcgen::{CertificateParams, KeyPair, PKCS_ED25519};
use rustls::pki_types::{CertificateDer, PrivateKeyDer};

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

    pub(crate) fn token(&self) -> String {
        encode(&self.cert)
    }
}

fn encode(cert: &Cert) -> String {
    format!("teal1:{}", BASE64URL_NOPAD.encode(cert.as_ref()))
}

pub(crate) fn decode(token: &str) -> Result<Cert> {
    ensure!(token.len() <= 2048, "oversize Teal identity");
    let text = token
        .strip_prefix("teal1:")
        .context("expected a teal1: public identity")?;
    let cert = Cert::from(BASE64URL_NOPAD.decode(text.as_bytes())?);
    rustls::RootCertStore::empty().add(cert.clone())?;
    Ok(cert)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_round_trip() -> Result<()> {
        let identity = Identity::generate()?;
        let token = identity.token();
        assert!(token.starts_with("teal1:"));
        assert_eq!(decode(&token)?, identity.cert);
        assert!(decode("teal1:not-base64").is_err());
        Ok(())
    }
}
