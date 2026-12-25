//! Opt-in end-to-end QUIC benchmark. See BENCHMARK.md for measurement boundaries.

use std::io::{BufRead, BufReader, Read, Write};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};

use super::{
    Connection,
    attachments::{Selection, state::State},
    quic, ssh,
};
use crate::session::{Session, SessionEvent, SessionEvents};

const MIB: usize = 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(30);
const PINGS: usize = 200;
const TRANSFERS: usize = 7;
const SCRIPT: &str = include_str!("host.py");

fn supervisor() -> String {
    format!(
        "import sys; source=sys.stdin.buffer.read({}); exec(source)",
        SCRIPT.len()
    )
}

struct Viewer {
    session: Session,
    events: mpsc::Receiver<SessionEvent>,
    sequence: usize,
}

impl Viewer {
    fn wait(&mut self, expected: &str) -> Result<()> {
        let deadline = Instant::now() + TIMEOUT;
        while self.session.title().as_deref() != Some(expected) {
            let event = self
                .events
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .with_context(|| format!("waiting for {expected}"))?;
            ensure!(
                matches!(event, SessionEvent::Wakeup),
                "waiting for {expected}: {event:?}"
            );
            self.session.drain_headless();
        }
        Ok(())
    }

    fn sample(&mut self, input: &[u8]) -> Result<Duration> {
        self.sequence += 1;
        let expected = format!("ack-{}", self.sequence);
        let start = Instant::now();
        self.session.write_input(input)?;
        self.wait(&expected)?;
        Ok(start.elapsed())
    }
}

#[test]
#[ignore = "requires TEAL_BENCH_HOST, remote teal and python3"]
fn remote_pty() -> Result<()> {
    let host =
        std::env::var("TEAL_BENCH_HOST").context("set TEAL_BENCH_HOST to an SSH destination")?;
    let command = format!("python3 -c '{}'", supervisor());
    let (mut ssh, hostname) = ssh::benchmark_host(&host, command)?;
    run(&host, &hostname, &mut ssh.input, ssh.output)
}

#[cfg(unix)]
#[test]
#[ignore = "requires local teal and python3"]
fn loopback_pty() -> Result<()> {
    use std::process::{Command, Stdio};

    let mut child = Command::new("python3")
        .arg("-c")
        .arg(supervisor())
        .env_remove("SSH_CONNECTION")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let result = run(
        "loopback",
        "127.0.0.1",
        child.stdin.take().unwrap(),
        child.stdout.take().unwrap(),
    );
    // Closing stdin tells the supervisor to reap the isolated service, even on error.
    let status = child.wait()?;
    result?;
    ensure!(
        status.success(),
        "benchmark supervisor exited with {status}"
    );
    Ok(())
}

fn run(host: &str, hostname: &str, mut input: impl Write, output: impl Read) -> Result<()> {
    let pending = sshake::Pending::new()?;
    input.write_all(SCRIPT.as_bytes())?;
    writeln!(
        input,
        "{}",
        quic::bootstrap::encode("pair", pending.request())
    )?;
    input.flush()?;
    let mut reader = BufReader::new(output.take(4096));
    let mut response = String::new();
    for _ in 0..2 {
        ensure!(
            reader.read_line(&mut response)? > 0,
            "benchmark bootstrap failed; check python3 and teal"
        );
    }
    let (address, server) = ssh::parse_bootstrap_response(response.as_bytes(), hostname)?;
    // Deliberately bypass SSH fallback: an unreachable UDP endpoint must fail the run.
    let client = quic::Client::new(
        &address,
        pending.finish_over_ssh(&quic::bootstrap::response(&server)?.1)?,
    );
    let config = crate::config::Config::default();
    let state = State::new((120, 40, 9, 18), &config);
    let transport = client.attach(Selection::NewIfBusy, &state.frame()?)?;
    let connection = Connection::handshake(transport, TIMEOUT)?;
    let (sender, events) = mpsc::channel();
    let session = Session::from_remote(
        connection,
        host,
        &config,
        state.theme,
        SessionEvents::Headless { sender, id: None },
    )?;
    let mut viewer = Viewer {
        session,
        events,
        sequence: 0,
    };
    viewer.wait("ack-0")?;

    let mut upload = vec![b'u'];
    let mut line = [b'x'; 64];
    line[62..].copy_from_slice(b"\r\n");
    upload.extend(line.repeat(MIB / line.len()));
    for _ in 0..10 {
        viewer.sample(b"p")?;
    }
    let mut ping = [Duration::ZERO; PINGS];
    for sample in &mut ping {
        *sample = viewer.sample(b"p")?;
    }
    let rtt = client.stats().path.rtt;
    viewer.sample(&upload)?;
    viewer.sample(b"d")?;
    let mut up = [Duration::ZERO; TRANSFERS];
    let mut down = [Duration::ZERO; TRANSFERS];
    for (u, d) in up.iter_mut().zip(&mut down) {
        *u = viewer.sample(&upload)?;
        *d = viewer.sample(b"d")?;
    }
    ping.sort_unstable();
    up.sort_unstable();
    down.sort_unstable();
    let percentile = |p: usize| ping[(PINGS * p).div_ceil(100) - 1].as_secs_f64() * 1000.;
    let path = client.stats().path;
    println!(
        "host={host} transport=quic grid=120x40 samples={PINGS} \
        p50_ms={:.3} p95_ms={:.3} p99_ms={:.3} bulk_samples={TRANSFERS} bytes={MIB} \
        upload_MiB_s={:.2} download_MiB_s={:.2} quic_rtt_ms={:.3} client_lost={} client_sent={}",
        percentile(50),
        percentile(95),
        percentile(99),
        1. / up[TRANSFERS / 2].as_secs_f64(),
        1. / down[TRANSFERS / 2].as_secs_f64(),
        rtt.as_secs_f64() * 1000.,
        path.lost_packets,
        path.sent_packets
    );
    Ok(())
}
