//! Mutual TLS 1.3, with no system roots, anonymous clients, or early data.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, ensure};
use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use rustls::crypto::{verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{
    CertificateError, DigitallySignedStruct, DistinguishedName, Error, RootCertStore,
    SignatureScheme,
};

use super::authorizer::Authorizer;
use super::identity::{Cert, Identity};

const ALPN: &[u8] = b"teal-attach/1";

// Use the same provider as Quinn and the embedded SSH client on all targets.
#[expect(
    deprecated,
    reason = "ring supports classical TLS 1.3 but not hybrid post-quantum groups"
)]
fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

struct ClientVerifier {
    clients: Authorizer,
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl std::fmt::Debug for ClientVerifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClientVerifier")
            .field("clients", &self.clients)
            .finish_non_exhaustive()
    }
}

impl ClientCertVerifier for ClientVerifier {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> Result<ClientCertVerified, Error> {
        if !intermediates.is_empty() || !self.clients.contains(end_entity.as_ref()) {
            return Err(Error::InvalidCertificate(CertificateError::UnknownIssuer));
        }
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, Error> {
        verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, Error> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

fn roots(cert: &Cert) -> Result<RootCertStore> {
    let mut roots = RootCertStore::empty();
    roots.add(cert.clone())?;
    Ok(roots)
}

// In addition to signature verification, require the exact authorized leaf.
// An authorized key must not be able to delegate access to another identity.
pub(super) fn check_peer(connection: &quinn::Connection, allowed: &[Cert]) -> Result<()> {
    let chain = connection
        .peer_identity()
        .and_then(|id| id.downcast::<Vec<Cert>>().ok());
    ensure!(
        chain
            .as_ref()
            .and_then(|c| c.first())
            .is_some_and(|cert| allowed.contains(cert)),
        "unrecognized Teal peer certificate"
    );
    Ok(())
}

fn transport(streams: u32) -> Arc<quinn::TransportConfig> {
    let mut config = quinn::TransportConfig::default();
    // An isolated lost keystroke has no following packets to reveal the loss.
    // Shorten the ACK-delay component of Quinn's probe timeout on supporting
    // peers. Keep ACKs every other packet and immediate ACKs on reordering.
    let mut acks = quinn::AckFrequencyConfig::default();
    acks.max_ack_delay(Some(Duration::from_millis(1)))
        .reordering_threshold(1u32.into());
    config
        .ack_frequency_config(Some(acks))
        .max_concurrent_uni_streams(0u32.into())
        .max_concurrent_bidi_streams(streams.into())
        .datagram_receive_buffer_size(None)
        .max_idle_timeout(Some(Duration::from_secs(45).try_into().unwrap()));
    if streams == 0 {
        config.keep_alive_interval(Some(Duration::from_secs(15)));
    }
    Arc::new(config)
}

pub(super) fn server(identity: &Identity, clients: &Authorizer) -> Result<quinn::ServerConfig> {
    ensure!(
        !clients.is_empty(),
        "authorize at least one client before listening"
    );
    let provider = provider();
    let verifier = Arc::new(ClientVerifier {
        clients: clients.clone(),
        provider: provider.clone(),
    });
    let mut tls = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_client_cert_verifier(verifier)
        .with_single_cert(vec![identity.cert.clone()], identity.key.clone_key())?;
    tls.alpn_protocols = vec![ALPN.to_vec()];
    tls.send_tls13_tickets = 0;
    let mut server = quinn::ServerConfig::with_crypto(Arc::new(QuicServerConfig::try_from(tls)?));
    server.transport_config(transport(16)).max_incoming(32);
    Ok(server)
}

pub(super) fn client(identity: &Identity, server: &Cert) -> Result<quinn::ClientConfig> {
    let mut tls = rustls::ClientConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_root_certificates(roots(server)?)
        .with_client_auth_cert(vec![identity.cert.clone()], identity.key.clone_key())?;
    tls.alpn_protocols = vec![ALPN.to_vec()];
    let mut client = quinn::ClientConfig::new(Arc::new(QuicClientConfig::try_from(tls)?));
    client.transport_config(transport(0));
    Ok(client)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::quic::{SERVER_NAME, Store};

    async fn handshake_at(server: &quinn::Endpoint, peer: &Identity, pin: &Cert) -> Result<()> {
        let client_endpoint = quinn::Endpoint::client("127.0.0.1:0".parse()?)?;
        let connecting =
            client_endpoint.connect_with(client(peer, pin)?, server.local_addr()?, SERVER_NAME)?;
        let (outbound, inbound) = tokio::try_join!(
            async {
                let conn = connecting.await?;
                check_peer(&conn, std::slice::from_ref(pin))?;
                Ok::<_, anyhow::Error>(conn)
            },
            async {
                let conn = server.accept().await.unwrap().await?;
                Ok::<_, anyhow::Error>(conn)
            },
        )?;
        drop((outbound, inbound));
        Ok(())
    }

    async fn handshake(
        host: &Identity,
        peer: &Identity,
        pin: &Cert,
        allowed: Authorizer,
    ) -> Result<()> {
        let server = quinn::Endpoint::server(server(host, &allowed)?, "127.0.0.1:0".parse()?)?;
        handshake_at(&server, peer, pin).await
    }

    #[test]
    fn both_peers_must_be_authorized() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let a = Store::at(dir.path().join("a"))?;
        let b = Store::at(dir.path().join("b"))?;
        let c = Store::at(dir.path().join("c"))?;
        let host = a.identity()?;
        let peer = b.identity()?;
        let other = c.identity()?;
        assert!(server(&host, &Authorizer::default()).is_err());
        let allowed = Authorizer::default();
        allowed.authorize(peer.cert.clone());
        crate::remote::runtime()?.block_on(async {
            tokio::time::timeout(Duration::from_secs(10), async {
                handshake(&host, &peer, &host.cert, allowed.clone()).await?;
                assert!(
                    handshake(&host, &other, &host.cert, allowed.clone())
                        .await
                        .is_err()
                );
                assert!(
                    handshake(&host, &peer, &other.cert, allowed.clone())
                        .await
                        .is_err()
                );
                Ok::<_, anyhow::Error>(())
            })
            .await?
        })
    }

    #[test]
    fn authorizer_updates_apply_without_rebinding() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let a = Store::at(dir.path().join("a"))?;
        let b = Store::at(dir.path().join("b"))?;
        let c = Store::at(dir.path().join("c"))?;
        let host = a.identity()?;
        let peer = b.identity()?;
        let added = c.identity()?;
        let allowed = Authorizer::default();
        allowed.authorize(peer.cert.clone());
        crate::remote::runtime()?.block_on(async {
            tokio::time::timeout(Duration::from_secs(10), async {
                let endpoint =
                    quinn::Endpoint::server(server(&host, &allowed)?, "127.0.0.1:0".parse()?)?;
                handshake_at(&endpoint, &peer, &host.cert).await?;
                assert!(handshake_at(&endpoint, &added, &host.cert).await.is_err());
                allowed.authorize(added.cert.clone());
                handshake_at(&endpoint, &added, &host.cert).await?;
                Ok::<_, anyhow::Error>(())
            })
            .await?
        })
    }
}
