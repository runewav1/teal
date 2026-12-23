//! Loopback control for the synchronous stream adapters, without a PTY.

use std::io::{Read, Write};
use std::time::{Duration, Instant};

use anyhow::{Result, ensure};
use tokio::time::timeout;

use super::{Authorizer, SERVER_NAME, identity::Identity, stream, tls};
use crate::remote::runtime;
use crate::remote::transport::RequestWriter;

const MIB: usize = 1024 * 1024;
const SAMPLES: usize = 7;
const PINGS: usize = 200;
const WARMUP: usize = 10;
const CHUNKS: [usize; 2] = [4096, crate::session::PTY_READ_SIZE];

async fn connect() -> Result<(quinn::Connection, quinn::Connection)> {
    let host = Identity::generate()?;
    let peer = Identity::generate()?;
    let allowed = Authorizer::default();
    allowed.authorize(peer.cert.clone());
    let addr = "127.0.0.1:0".parse()?;
    let server = quinn::Endpoint::server(tls::server(&host, &allowed)?, addr)?;
    let client = quinn::Endpoint::client(addr)?;
    let outbound = client.connect_with(
        tls::client(&peer, &host.cert)?,
        server.local_addr()?,
        SERVER_NAME,
    )?;
    let (tx, rx) = tokio::try_join!(outbound, async { server.accept().await.unwrap().await })?;
    tls::check_peer(&tx, &[host.cert])?;
    Ok((tx, rx))
}

/// Race a pane against a second pane pasting and a concurrent file download.
/// Compare the previous equal-priority scheduler on the same runtime.
#[test]
#[ignore = "release-mode QUIC input latency under load"]
fn loaded_input() -> Result<()> {
    for scheduled in [false, true] {
        runtime()?.block_on(async {
            timeout(Duration::from_secs(30), loaded_roundtrips(scheduled)).await?
        })?;
    }
    Ok(())
}

async fn loaded_roundtrips(scheduled: bool) -> Result<()> {
    use crate::attachment::{ViewerRequest, write_request};
    let (client, server) = connect().await?;
    let (mut input, response) = client.open_bi().await?;
    input.write_all(b"!").await?;
    let (mut echo, mut requests) = server.accept_bi().await?;
    requests.read_exact(&mut [0]).await?;
    let (mut paste, download) = client.open_bi().await?;
    paste.write_all(b"!").await?;
    let (file, mut incoming) = server.accept_bi().await?;
    incoming.read_exact(&mut [0]).await?;
    if scheduled {
        file.set_priority(stream::TRANSFER)?;
    }
    let mut load = tokio::task::JoinSet::new();
    for (mut send, mut recv) in [(paste, incoming), (file, download)] {
        load.spawn(async move {
            let chunk = vec![0; 65536];
            while send.write_all(&chunk).await.is_ok() {}
        });
        // Require both competing streams to be moving before starting.
        recv.read_exact(&mut [0; 4096]).await?;
        load.spawn(async move { while let Ok(Some(_)) = recv.read_chunk(65536, true).await {} });
    }
    let (mut replies, mut sender, _stop) = stream::split(input, response);
    let samples = tokio::task::spawn_blocking(move || -> Result<_> {
        let mut times = [Duration::ZERO; PINGS];
        for i in 0..WARMUP + PINGS {
            let key = if i % 2 == 0 { b'x' } else { 3 };
            let bytes = [key];
            let request = ViewerRequest::Input(bytes.as_slice().into());
            let start = Instant::now();
            if scheduled {
                sender.request(request)?;
            } else {
                write_request(&mut sender, request)?;
            }
            let mut ack = [0];
            replies.read_exact(&mut ack)?;
            ensure!(ack == bytes, "incorrect input echo");
            if i >= WARMUP {
                times[i - WARMUP] = start.elapsed();
            }
        }
        Ok(times)
    });
    for _ in 0..WARMUP + PINGS {
        let mut frame = [0; 4];
        requests.read_exact(&mut frame).await?;
        echo.write_all(&frame[3..]).await?;
    }
    let times = samples.await??;
    for (offset, label) in ["key", "ctrl-c"].into_iter().enumerate() {
        let mut values: Vec<_> = times.iter().skip(offset).step_by(2).collect();
        values.sort_unstable();
        println!(
            "scheduled={scheduled} {label} p50={:?} p95={:?} p99={:?}",
            values[49], values[94], values[98]
        );
    }
    Ok(())
}

#[test]
#[ignore = "release-mode QUIC transport benchmark"]
fn loopback_stream() -> Result<()> {
    let rt = runtime()?;
    let setup = async {
        let (client, server) = connect().await?;
        let (mut send, recv) = client.open_bi().await?;
        // The peer sees a new bidirectional stream only after its first write.
        send.write_all(b"!").await?;
        let (ack, mut incoming) = server.accept_bi().await?;
        incoming.read_exact(&mut [0]).await?;
        anyhow::Ok((stream::split(send, recv), stream::split(ack, incoming)))
    };
    rt.block_on(async {
        let ((replies, sender, _client_stop), (receiver, ack, _server_stop)) =
            timeout(Duration::from_secs(10), setup).await??;
        // Dropping both stop handles unblocks the workers on timeout.
        let task = tokio::task::spawn_blocking(move || measure(replies, sender, receiver, ack));
        timeout(Duration::from_secs(60), task).await??
    })
}

fn measure(
    mut replies: stream::Reader,
    mut sender: stream::Writer,
    mut receiver: stream::Reader,
    mut ack: stream::Writer,
) -> Result<()> {
    let payload: Vec<_> = (0..4 * MIB).map(|i| (i ^ (i >> 12)) as u8).collect();
    let mut received = vec![0; payload.len()];
    let mut marker = [0];
    let payload = &payload;
    std::thread::scope(move |scope| -> Result<()> {
        let reader = scope.spawn(move || -> Result<_> {
            for (len, count) in [
                (1, PINGS + WARMUP),
                (payload.len(), CHUNKS.len() * (SAMPLES + 1)),
            ] {
                for _ in 0..count {
                    receiver.read_exact(&mut received[..len])?;
                    ensure!(received[..len] == payload[..len], "stream payload mismatch");
                    ack.write_all(b"+")?;
                    ack.flush()?;
                }
            }
            // Keep the peer alive until the final acknowledgment arrives.
            Ok(ack)
        });
        let mut sample = |data: &[u8], chunk| -> Result<Duration> {
            let start = Instant::now();
            for bytes in data.chunks(chunk) {
                sender.write_all(bytes)?;
                sender.flush()?;
            }
            replies.read_exact(&mut marker)?;
            ensure!(marker == *b"+");
            Ok(start.elapsed())
        };
        let mut ping = [Duration::ZERO; PINGS];
        for _ in 0..WARMUP {
            sample(&payload[..1], 1)?;
        }
        for time in &mut ping {
            *time = sample(&payload[..1], 1)?;
        }
        ping.sort_unstable();
        println!(
            "quic loopback p50={:?} p95={:?} p99={:?}",
            ping[99], ping[189], ping[197]
        );
        for chunk in CHUNKS {
            sample(payload, chunk)?;
            let mut times = [Duration::ZERO; SAMPLES];
            for time in &mut times {
                *time = sample(payload, chunk)?;
            }
            times.sort_unstable();
            let rate = payload.len() as f64 / MIB as f64 / times[SAMPLES / 2].as_secs_f64();
            println!("flush_bytes={chunk} MiB/s={rate:.2}");
        }
        reader.join().unwrap()?;
        Ok(())
    })
}
