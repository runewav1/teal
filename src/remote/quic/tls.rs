//! Mutual TLS 1.3, with no system roots, anonymous clients, or early data.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, ensure};
use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use rustls::{RootCertStore, server::WebPkiClientVerifier};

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

fn roots(peers: &[Cert]) -> Result<RootCertStore> {
    ensure!(
        !peers.is_empty(),
        "authorize at least one client before listening"
    );
    let mut roots = RootCertStore::empty();
    for cert in peers {
        roots.add(cert.clone())?;
    }
    Ok(roots)
}

// In addition to chain and signature verification, require the exact paired
// leaf. A paired key must not be able to delegate access to another identity.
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
    config
        .max_concurrent_uni_streams(0u32.into())
        .max_concurrent_bidi_streams(streams.into())
        .datagram_receive_buffer_size(None)
        .max_idle_timeout(Some(Duration::from_secs(45).try_into().unwrap()));
    if streams == 0 {
        config.keep_alive_interval(Some(Duration::from_secs(15)));
    }
    Arc::new(config)
}

pub(super) fn server(identity: Identity, clients: &[Cert]) -> Result<quinn::ServerConfig> {
    let provider = provider();
    let verifier =
        WebPkiClientVerifier::builder_with_provider(Arc::new(roots(clients)?), provider.clone())
            .build()?;
    let mut tls = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_client_cert_verifier(verifier)
        .with_single_cert(vec![identity.cert], identity.key)?;
    tls.alpn_protocols = vec![ALPN.to_vec()];
    tls.send_tls13_tickets = 0;
    let mut server = quinn::ServerConfig::with_crypto(Arc::new(QuicServerConfig::try_from(tls)?));
    server.transport_config(transport(16)).max_incoming(32);
    Ok(server)
}

pub(super) fn client(identity: Identity, server: &Cert) -> Result<quinn::ClientConfig> {
    let mut tls = rustls::ClientConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_root_certificates(roots(std::slice::from_ref(server))?)
        .with_client_auth_cert(vec![identity.cert], identity.key)?;
    tls.alpn_protocols = vec![ALPN.to_vec()];
    let mut client = quinn::ClientConfig::new(Arc::new(QuicClientConfig::try_from(tls)?));
    client.transport_config(transport(0));
    Ok(client)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::quic::{SERVER_NAME, identity::Store};

    async fn handshake(host: &Store, peer: &Store, pin: Cert) -> Result<()> {
        let allowed = host.clients()?;
        let server =
            quinn::Endpoint::server(server(host.identity()?, &allowed)?, "127.0.0.1:0".parse()?)?;
        let client_endpoint = quinn::Endpoint::client("127.0.0.1:0".parse()?)?;
        let connecting = client_endpoint.connect_with(
            client(peer.identity()?, &pin)?,
            server.local_addr()?,
            SERVER_NAME,
        )?;
        let (outbound, inbound) = tokio::try_join!(
            async {
                let conn = connecting.await?;
                check_peer(&conn, &[pin])?;
                Ok::<_, anyhow::Error>(conn)
            },
            async {
                let conn = server.accept().await.unwrap().await?;
                check_peer(&conn, &allowed)?;
                Ok::<_, anyhow::Error>(conn)
            },
        )?;
        drop((outbound, inbound));
        Ok(())
    }

    #[test]
    fn both_peers_must_be_paired() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let a = Store::at(dir.path().join("a"))?;
        let b = Store::at(dir.path().join("b"))?;
        let c = Store::at(dir.path().join("c"))?;
        assert!(server(a.identity()?, &[]).is_err());
        a.authorize(&b.public()?)?;
        crate::remote::runtime()?.block_on(async {
            tokio::time::timeout(Duration::from_secs(10), async {
                handshake(&a, &b, a.identity()?.cert).await?;
                assert!(handshake(&a, &c, a.identity()?.cert).await.is_err());
                assert!(handshake(&a, &b, c.identity()?.cert).await.is_err());
                Ok::<_, anyhow::Error>(())
            })
            .await?
        })
    }
}
