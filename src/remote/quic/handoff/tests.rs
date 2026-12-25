use std::io::{Read, Write};
use std::time::Duration;

use super::*;
use crate::remote::quic::{SERVER_NAME, stream, tls};

#[tokio::test]
async fn rotate_at_stream_limit() -> Result<()> {
    tokio::time::timeout(Duration::from_secs(5), rotate(MAX_STREAMS as usize)).await??;
    Ok(())
}

/// Measure only the stream switch, after pairing and both TLS handshakes.
#[test]
#[ignore = "loopback QUIC credential rotation benchmark"]
fn rotation_latency() -> Result<()> {
    let _timer = crate::remote::quic::timer::Resolution::acquire();
    crate::remote::runtime()?.block_on(async {
        for count in [1, 16] {
            let mut samples = [Duration::ZERO; 51];
            for elapsed in &mut samples {
                *elapsed = tokio::time::timeout(Duration::from_secs(5), rotate(count)).await??;
            }
            samples.sort_unstable();
            println!(
                "handoff streams={count} p50={:?} p95={:?}",
                samples[25], samples[48]
            );
        }
        Ok(())
    })
}

async fn rotate(count: usize) -> Result<Duration> {
    let host = sshake::Service::new(sshake::ServiceIdentity::generate()?);
    let ttl = Duration::from_secs(300);
    let pending = sshake::Pending::new()?;
    let (grant, response) = host.accept_over_ssh("owner", pending.request(), ttl)?;
    let client = pending.finish_over_ssh(&response)?;
    let addr = "127.0.0.1:0".parse()?;
    let server = quinn::Endpoint::server(tls::server(&host)?, addr)?;
    let endpoint = quinn::Endpoint::client(addr)?;
    let (a, b) = connect(&endpoint, &server, &client).await?;
    let local = Links::default();
    let remote = Links::default();
    let mut streams = Vec::with_capacity(count * 2);
    for _ in 0..count {
        let (mut send, recv) = a.open_bi().await?;
        send.write_all(b"!").await?;
        let (reply, mut input) = b.accept_bi().await?;
        input.read_exact(&mut [0]).await?;
        streams.push(stream::tracked(&local, send, recv, None)?);
        streams.push(stream::tracked(&remote, reply, input, Some(grant.clone()))?);
    }
    if count == MAX_STREAMS as usize {
        let (send, recv) = a.open_bi().await?;
        assert!(stream::tracked(&local, send, recv, None).is_err());
    }
    let pending = client.prepare()?;
    let reply = host.prepare_over_ssh("owner", pending.request(), ttl, Duration::from_secs(5))?;
    let next = pending.finish_over_ssh(&reply)?;
    let (c, d) = connect(&endpoint, &server, &next).await?;
    let transition = sshake::quic::transition(&host, &d)?.unwrap();
    let start = std::time::Instant::now();
    tokio::try_join!(
        async { migrate(&a, &c, &local, c.open_bi().await?, None).await },
        async { migrate(&b, &d, &remote, d.accept_bi().await?, Some(transition)).await }
    )?;
    let elapsed = start.elapsed();
    assert!(!grant.is_active() && host.is_authorized(next.id()));
    Ok(elapsed)
}

async fn connect(
    endpoint: &quinn::Endpoint,
    service: &quinn::Endpoint,
    client: &sshake::Client,
) -> Result<(Connection, Connection)> {
    let connecting =
        endpoint.connect_with(tls::client(client)?, service.local_addr()?, SERVER_NAME)?;
    Ok(tokio::try_join!(connecting, async {
        service.accept().await.unwrap().await
    })?)
}

#[tokio::test]
async fn unread_tails_precede_new_bytes_in_both_directions() -> Result<()> {
    tokio::time::timeout(Duration::from_secs(10), async {
        let host = sshake::Service::new(sshake::ServiceIdentity::generate()?);
        let ttl = Duration::from_secs(300);
        let pending = sshake::Pending::new()?;
        let (grant, response) = host.accept_over_ssh("owner", pending.request(), ttl)?;
        let client = pending.finish_over_ssh(&response)?;
        let addr = "127.0.0.1:0".parse()?;
        let server = quinn::Endpoint::server(tls::server(&host)?, addr)?;
        let endpoint = quinn::Endpoint::client(addr)?;
        let (a, b) = connect(&endpoint, &server, &client).await?;
        let (mut send, mut recv) = a.open_bi().await?;
        let input = b"\x1b[200~paste\r\n".repeat(1024);
        let output = b"\x1b[31mstatus\x1b[m\r\n".repeat(4096);
        send.write_all(&input).await?;
        let (mut reply, mut incoming) = b.accept_bi().await?;
        reply.write_all(&output).await?;
        recv.read_exact(&mut [0; 4]).await?;
        incoming.read_exact(&mut [0; 3]).await?;
        let local = Links::default();
        let remote = Links::default();
        let (mut reader, mut writer, _local) = stream::tracked(&local, send, recv, None)?;
        let (mut requests, mut updates, _remote) =
            stream::tracked(&remote, reply, incoming, Some(grant.clone()))?;
        // A stream-set mismatch must cancel the provisional grant before FIN.
        let cancelled = client.prepare()?;
        let reply =
            host.prepare_over_ssh("owner", cancelled.request(), ttl, Duration::from_secs(5))?;
        let staged = cancelled.finish_over_ssh(&reply)?;
        let (x, y) = connect(&endpoint, &server, &staged).await?;
        let transition = sshake::quic::transition(&host, &y)?.unwrap();
        let empty = Links::default();
        let (left, right) = tokio::join!(
            async { migrate(&a, &x, &empty, x.open_bi().await?, None).await },
            async { migrate(&b, &y, &remote, y.accept_bi().await?, Some(transition)).await }
        );
        assert!(left.is_err() && right.is_err());
        assert!(grant.is_active() && !host.is_authorized(staged.id()));
        assert!(a.close_reason().is_none() && b.close_reason().is_none());

        let pending = client.prepare()?;
        let reply =
            host.prepare_over_ssh("owner", pending.request(), ttl, Duration::from_secs(5))?;
        let next = pending.finish_over_ssh(&reply)?;
        let (c, d) = connect(&endpoint, &server, &next).await?;
        let transition = sshake::quic::transition(&host, &d)?.unwrap();
        tokio::try_join!(
            async { migrate(&a, &c, &local, c.open_bi().await?, None).await },
            async { migrate(&b, &d, &remote, d.accept_bi().await?, Some(transition)).await }
        )?;
        assert!(!grant.is_active());
        assert!(host.is_authorized(next.id()));
        tokio::task::spawn_blocking(move || -> Result<()> {
            writer.write_all(b"\x1b[201~\x03")?;
            writer.flush()?;
            updates.write_all(b"done")?;
            updates.flush()?;
            for (reader, expected) in [
                (&mut reader, [&output[4..], b"done"].concat()),
                (&mut requests, [&input[3..], b"\x1b[201~\x03"].concat()),
            ] {
                let mut actual = vec![0; expected.len()];
                reader.read_exact(&mut actual)?;
                assert_eq!(actual, expected);
            }
            Ok(())
        })
        .await??;
        anyhow::Ok(())
    })
    .await?
}
