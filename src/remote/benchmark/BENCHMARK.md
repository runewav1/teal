# Remote PTY benchmark

Run from the repository root with a trusted Unix SSH destination. Use a release
build of `teal` on the host and make `teal` and `python3` available to
noninteractive SSH. The client uses Teal's embedded SSH configuration and
host-key verification. UDP must reach the host's ephemeral QUIC port.

```powershell
$env:TEAL_BENCH_HOST = 'user@host'
cargo test --release --lib remote::benchmark::remote_pty -- --ignored --exact --nocapture
```

On Unix, use `export TEAL_BENCH_HOST=user@host` before the same Cargo command.
The test is ignored by default. It uploads `host.py` over SSH and starts a
private service with temporary sockets, identity, config and session names.
The SSH channel supervises cleanup. Only QUIC carries measurements; a failed
QUIC attachment fails the test. Each run uses one fresh 120×40 PTY in raw mode.

## QUIC stream control

```sh
cargo test --release --lib remote::quic::benchmark::loopback_stream -- --ignored --exact --nocapture
```

This runs both peers in one process on loopback using Teal's TLS configuration,
runtime and synchronous stream adapters. It requires no SSH, Python or installed
service. After 10 warmups it times 200 one-byte round trips. For each flush
size (4 KiB and the PTY read size), it reports the median of seven 4 MiB
transfers after one warmup. The receiver checks every byte before replying.
The timings exclude connection setup, attachment framing and terminal processing.
Use this to compare adapter changes on the same machine; it shares one runtime
between peers and cannot predict WAN throughput.

## QUIC input under contention

```sh
cargo test --release --lib remote::quic::benchmark::loaded_input -- --ignored --exact --nocapture
```

This compares equal stream priorities with Teal's scheduling on separate
loopback connections. Continuous bulk traffic simulates another pane pasting
and a simultaneous file download. After ten warmups the viewer alternates
100 ordinary keys and 100 Ctrl+C requests. The peer echoes each input byte.
The reported round trips include viewer framing and QUIC scheduling in both
directions. They exclude the PTY, process signal handling and rendering.
Compare repeated runs on an idle machine; this is a latency probe, not a
guarantee of how quickly a remote program will stop.

## Isolated input loss

```sh
cargo test --release --lib remote::quic::benchmark::lost_interrupt -- --ignored --exact --nocapture
```

A loopback UDP relay drops the next viewer datagram after a quiet interval
before each of 21 Ctrl+C frames. No further input is sent until the peer
receives that frame. This measures delivery through QUIC loss recovery,
excluding owner dispatch, PTY and rendering. The relay sees packet direction
only, so unrelated QUIC control traffic can occasionally consume a drop.

The benchmark holds the same 1 ms timer resolution as a live QUIC peer or
listener. On Windows, Tokio's timed parking follows the system timer tick:
without that request a 5 ms wait takes about 15.6 ms unless another program
already raised resolution. The transport also requests a 1 ms maximum ACK
delay while retaining the default acknowledgement threshold and immediate
ACKs on reordering. Running this test beside other processes can change the
baseline; release-mode comparisons are the meaningful ones.

## Service-host control

On the Unix service host, with the same `teal` and `python3` on `PATH`, run:

```sh
cargo test --release --lib remote::benchmark::loopback_pty -- --ignored --exact --nocapture
```

Alternatively, build with `cargo test --release --lib --no-run` on a compatible
machine and copy the reported test executable to the host. Run it directly
with `--ignored --exact remote::benchmark::loopback_pty --nocapture`. The
Python peer is embedded in the executable.

This runs the same viewer, QUIC handshake, service, PTY and workload over
`127.0.0.1`, without SSH or a physical network in the data path. The viewer
now shares CPU and memory with the service. Use this to check whether the host
can sustain the workload locally; subtracting loopback latency from a remote
run does not isolate network delay.

## What the numbers mean

- **p50/p95/p99 (ms):** 200 sequential one-byte requests after 10 warmups.
  The client starts its clock before `Session::write_input` and stops when
  its terminal parser has applied the remote program's numbered OSC title
  reply. This includes both IO paths, the PTY, the Python peer and the viewer
  wakeup. It excludes SSH, attachment, snapshot startup and screen rendering.
- **Upload/download (MiB/s):** median of seven transfers in each direction
  after one warmup pair. Each payload is 1 MiB of 64-byte lines including CRLF.
  Upload ends after the peer verifies the bytes and replies. Download ends
  after the viewer parses the reply following all output. These are
  application rates including one round trip, terminal parsing and scrollback.
- **QUIC RTT (ms):** Quinn's smoothed estimate after the small requests.
  `client_lost` and `client_sent` are cumulative client-side packet counts
  through the bulk transfers. They do not measure server-side loss.

## Comparing changes

Record client and host revisions or binary hashes, build profiles and network
path. Run one test at a time, with no competing builds or transfers. Repeat
at least three times per host and compare the median and spread of each metric
against the same host. Alternate baseline and candidate runs when possible.
Rebuild the host binary for service-side changes.

Keep LAN and long-distance results separate. A 1 MiB request on a 100 ms path
is limited to at most 10 MiB/s just by the reply delay. Use the same workload
on a higher-RTT path before drawing conclusions about WAN performance. This
test does not measure sustained link capacity, one-way delay or mixed traffic.

## Initial LAN baseline

Windows release client, Linux x86-64 release hosts, Python 3.14.10. Three
alternating runs per host with the initial harness and no transport changes.
Hosts are identified by the first 12 hex digits of the `teal` binary SHA-256.
All times are milliseconds; rates are MiB/s. No client packet loss was reported.

| Host binary | Run | p50 | p95 | p99 | Upload | Download | QUIC RTT |
|---|---:|---:|---:|---:|---:|---:|---:|
| `386974ad7bee` | 1 | 1.352 | 1.825 | 2.590 | 53.99 | 29.42 | 1.176 |
| `5b4bec62e6f5` | 1 | 2.489 | 12.698 | 24.353 | 7.20 | 0.73 | 2.033 |
| `386974ad7bee` | 2 | 1.336 | 1.970 | 2.413 | 48.69 | 29.55 | 1.172 |
| `5b4bec62e6f5` | 2 | 1.982 | 17.052 | 36.516 | 2.72 | 0.43 | 14.342 |
| `386974ad7bee` | 3 | 1.301 | 1.776 | 2.198 | 51.01 | 29.35 | 1.165 |
| `5b4bec62e6f5` | 3 | 4.448 | 46.009 | 74.787 | 7.43 | 0.30 | 5.982 |

## Loopback comparison

Medians of three new release runs per path, using the same service binaries
as above. The remote viewer ran on Windows over Ethernet and direct Tailscale;
the loopback viewer ran on each Linux host. Rates are from the viewer's perspective.

| Service host | Path | p50 ms | p95 ms | Upload MiB/s | Download MiB/s |
|---|---|---:|---:|---:|---:|
| `386974ad7bee` | Loopback | 0.133 | 0.142 | 137.46 | 29.80 |
| `386974ad7bee` | Ethernet | 1.376 | 1.771 | 49.55 | 28.70 |
| `5b4bec62e6f5` | Loopback | 0.280 | 0.382 | 76.06 | 26.10 |
| `5b4bec62e6f5` | Wi-Fi | 10.416 | 45.885 | 6.71 | 1.54 |

In separate diagnostic runs, Linux's host-wide UDP `RcvbufErrors` counter
in `/proc/net/snmp` increased by 15 and 146 respectively during loopback,
and stayed flat during both remote runs. Loopback can expose local queue
pressure that does not occur at the remote transfer rate.
