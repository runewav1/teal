//! Dynamic set of client certificates authorized to attach.

use std::sync::{Arc, RwLock, RwLockReadGuard};

use super::identity::Cert;

#[derive(Clone, Debug, Default)]
pub(crate) struct Authorizer {
    certs: Arc<RwLock<Vec<Cert>>>,
}

impl Authorizer {
    pub(crate) fn new(certs: impl IntoIterator<Item = Cert>) -> Self {
        Self {
            certs: Arc::new(RwLock::new(certs.into_iter().collect())),
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.read().is_empty()
    }

    pub(crate) fn contains(&self, cert: &[u8]) -> bool {
        self.read().iter().any(|allowed| allowed.as_ref() == cert)
    }

    fn read(&self) -> RwLockReadGuard<'_, Vec<Cert>> {
        self.certs
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::quic::identity::Identity;

    #[test]
    fn tracks_authorized_certificates_exactly() -> anyhow::Result<()> {
        let client = Identity::generate()?;
        let other = Identity::generate()?;
        let authorizer = Authorizer::new([client.cert.clone()]);
        assert!(!authorizer.is_empty());
        assert!(authorizer.contains(client.cert.as_ref()));
        assert!(!authorizer.contains(other.cert.as_ref()));
        assert!(Authorizer::default().is_empty());
        Ok(())
    }
}
