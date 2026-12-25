use std::collections::{BTreeMap, VecDeque};
use std::io;
use std::sync::{Arc, Mutex, Weak};

use anyhow::{Context, Result, ensure};
use quinn::{Connection, RecvStream, SendStream};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard, watch};

const MAX_DRAIN: usize = 16 * 1024 * 1024;
pub(super) const MAX_STREAMS: u32 = 64;

pub(super) struct Incoming {
    stream: RecvStream,
    buffered: VecDeque<u8>,
    grant: Option<sshake::Authorization>,
}

impl Incoming {
    pub fn new(stream: RecvStream, grant: Option<sshake::Authorization>) -> Self {
        Self {
            stream,
            buffered: VecDeque::new(),
            grant,
        }
    }

    pub async fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = if self.buffered.is_empty() {
            self.stream.read(buf).await?.unwrap_or(0)
        } else {
            let n = io::Read::read(&mut self.buffered, buf)?;
            if self.buffered.is_empty() {
                self.buffered = VecDeque::new();
            }
            n
        };
        if self.grant.as_ref().is_some_and(|grant| !grant.is_active()) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(n)
    }
}

#[derive(Clone)]
struct Link {
    send: Weak<AsyncMutex<SendStream>>,
    recv: Weak<AsyncMutex<Incoming>>,
    pause: watch::Sender<bool>,
}

#[derive(Default)]
pub(super) struct Links(Mutex<BTreeMap<u64, Link>>);

impl Links {
    fn live(&self) -> std::sync::MutexGuard<'_, BTreeMap<u64, Link>> {
        let mut links = self.0.lock().unwrap();
        links.retain(|_, link| link.send.strong_count() != 0 || link.recv.strong_count() != 0);
        links
    }

    pub fn register(
        &self,
        id: u64,
        send: &Arc<AsyncMutex<SendStream>>,
        recv: &Arc<AsyncMutex<Incoming>>,
    ) -> Result<watch::Receiver<bool>> {
        let mut links = self.live();
        ensure!(
            links.len() < MAX_STREAMS as usize,
            "too many active streams"
        );
        let (pause, paused) = watch::channel(false);
        links.insert(
            id,
            Link {
                send: Arc::downgrade(send),
                recv: Arc::downgrade(recv),
                pause,
            },
        );
        Ok(paused)
    }
}

struct Pause(watch::Sender<bool>);

impl Pause {
    fn start(link: &Link) -> Self {
        link.pause.send_replace(true);
        Self(link.pause.clone())
    }
}

impl Drop for Pause {
    fn drop(&mut self) {
        self.0.send_replace(false);
    }
}

struct Frozen {
    link: Link,
    send: OwnedMutexGuard<SendStream>,
    recv: OwnedMutexGuard<Incoming>,
    replacement: (SendStream, RecvStream),
}

impl Link {
    async fn lock_writer(&self) -> Result<OwnedMutexGuard<SendStream>> {
        Ok(self
            .send
            .upgrade()
            .context("writer detached")?
            .lock_owned()
            .await)
    }

    async fn freeze(
        self,
        send: OwnedMutexGuard<SendStream>,
        replacement: (SendStream, RecvStream),
    ) -> Result<Frozen> {
        replacement.0.set_priority(send.priority()?)?;
        let recv = self
            .recv
            .upgrade()
            .context("reader detached")?
            .lock_owned()
            .await;
        Ok(Frozen {
            link: self,
            send,
            recv,
            replacement,
        })
    }
}

// Once a FIN is sent the old byte stream cannot resume. Fail closed on a
// broken barrier and let Teal's ordinary snapshot recovery take over.
struct Cutover<'a>(Option<&'a Connection>);

impl Drop for Cutover<'_> {
    fn drop(&mut self) {
        if let Some(old) = self.0 {
            old.close(1u32.into(), b"handoff interrupted");
        }
    }
}

async fn barrier(send: &mut SendStream, recv: &mut RecvStream, phase: u8) -> Result<()> {
    send.write_all(&[phase]).await?;
    expect(recv, phase).await
}

async fn expect(recv: &mut RecvStream, phase: u8) -> Result<()> {
    let mut ack = [0];
    recv.read_exact(&mut ack).await?;
    ensure!(ack == [phase], "unexpected handoff phase");
    Ok(())
}

pub(super) fn binding(connection: &Connection) -> Result<[u8; 32]> {
    let mut binding = [0; 32];
    connection
        .export_keying_material(&mut binding, b"EXPORTER-teal-handoff-v1", b"")
        .map_err(|_| anyhow::anyhow!("connection binding unavailable"))?;
    Ok(binding)
}

pub(super) async fn migrate(
    old: &Connection,
    next: &Connection,
    links: &Links,
    mut control: (SendStream, RecvStream),
    transition: Option<sshake::Transition>,
) -> Result<()> {
    let server = transition.is_some();
    let (tx, rx) = &mut control;
    let current = links.live().clone();
    let count = current.len() as u8;
    tx.write_all(&[count]).await?;
    // Send stream IDs alongside the count exchange. The server checks the
    // count first so a missing stream cannot stall accept_bi on a mismatch.
    if server {
        expect(rx, count).await?;
    }
    let mut replacements = Vec::with_capacity(current.len());
    for (id, link) in current {
        let streams = if server {
            let (send, mut recv) = next.accept_bi().await?;
            let mut marker = [0; 8];
            recv.read_exact(&mut marker).await?;
            ensure!(u64::from_be_bytes(marker) == id, "stream set changed");
            (send, recv)
        } else {
            let (mut send, recv) = next.open_bi().await?;
            send.write_all(&id.to_be_bytes()).await?;
            (send, recv)
        };
        replacements.push((link, streams));
    }
    if !server {
        expect(rx, count).await?;
    }
    // Keep readers running until every in-flight write has flow-control credit.
    let mut writers = Vec::with_capacity(replacements.len());
    for (link, streams) in replacements {
        writers.push((link.lock_writer().await?, link, streams));
    }
    barrier(tx, rx, 0xef).await?;
    // Wake every idle reader before waiting for any one worker to yield.
    let _pauses: Vec<_> = writers
        .iter()
        .map(|(_, link, _)| Pause::start(link))
        .collect();
    let mut frozen = Vec::with_capacity(writers.len());
    for (send, link, streams) in writers {
        frozen.push(link.freeze(send, streams).await?);
    }
    // Both ends have stopped writing and interrupted any idle readers.
    barrier(tx, rx, 0xf0).await?;
    let mut cutover = Cutover(Some(old));
    for stream in &mut frozen {
        stream.send.finish()?;
    }
    let mut budget = MAX_DRAIN;
    for stream in &mut frozen {
        budget = budget
            .checked_sub(stream.recv.buffered.len())
            .context("handoff backlog exceeded")?;
        let tail = stream.recv.stream.read_to_end(budget).await?;
        budget -= tail.len();
        if stream.recv.buffered.is_empty() {
            stream.recv.buffered = tail.into();
        } else {
            stream.recv.buffered.extend(tail);
        }
    }
    // FIN in each direction establishes an exact byte boundary, including
    // partial frames. Buffered bytes are consumed before the new stream.
    barrier(tx, rx, 0xf1).await?;
    if let Some(transition) = transition {
        let grant = transition.commit()?;
        for stream in &mut frozen {
            stream.recv.grant = Some(grant.clone());
        }
        tx.write_all(&[0xf2]).await?;
    } else {
        expect(rx, 0xf2).await?;
    }
    let mut updated = BTreeMap::new();
    for mut stream in frozen {
        updated.insert(stream.replacement.0.id().index(), stream.link);
        *stream.send = stream.replacement.0;
        stream.recv.stream = stream.replacement.1;
    }
    *links.0.lock().unwrap() = updated;
    cutover.0 = None;
    Ok(())
}

#[cfg(test)]
mod tests;
