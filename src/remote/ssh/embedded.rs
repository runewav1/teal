//! One authenticated SSH connection can carry independent viewer channels.

use std::io::{self, Read, Write};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use anyhow::{Context, Result};
use bytes::Bytes;
use russh::{ChannelMsg, ChannelReadHalf, ChannelWriteHalf, client, compression};
use tokio::runtime::{Builder, Handle, Runtime};
use tokio::sync::{Mutex as AsyncMutex, watch};

use super::{AttachError, Guard, Process, Prompt, Transport, auth, target::Target, trust::Verify};

// Created only on the first embedded attachment. The renderer and terminal
// workers stay synchronous and never drive an executor.
fn runtime() -> Result<&'static Runtime> {
    static RUNTIME: OnceLock<io::Result<Runtime>> = OnceLock::new();
    RUNTIME
        .get_or_init(|| {
            Builder::new_multi_thread()
                .worker_threads(2)
                .thread_name("teal-ssh")
                .enable_all()
                .build()
        })
        .as_ref()
        .map_err(|err| anyhow::anyhow!("cannot start SSH runtime: {err}"))
}

struct Session {
    target: Arc<Target>,
    client: AsyncMutex<Option<client::Handle<Verify>>>,
}

impl Session {
    // Weak entries keep connections alive only while a viewer owns a channel.
    // Serialize concurrent logins to the same destination, never unrelated hosts.
    fn acquire(target: Target) -> Arc<Self> {
        static POOL: Mutex<Vec<Weak<Session>>> = Mutex::new(Vec::new());
        let mut pool = POOL.lock().unwrap();
        pool.retain(|entry| entry.strong_count() > 0);
        if let Some(session) = pool
            .iter()
            .filter_map(Weak::upgrade)
            .find(|s| *s.target == target)
        {
            return session;
        }
        let session = Arc::new(Self {
            target: Arc::new(target),
            client: AsyncMutex::new(None),
        });
        pool.push(Arc::downgrade(&session));
        session
    }

    async fn channel(
        &self,
        command: String,
        prompt: Prompt,
    ) -> Result<russh::Channel<client::Msg>> {
        let mut slot = self.client.lock().await;
        if slot.as_ref().is_none_or(client::Handle::is_closed) {
            let target = &self.target;
            let mut config = client::Config::default();
            if target.options.compression != Some(false) {
                config.preferred.compression = vec![compression::ZLIB, compression::NONE].into();
            }
            let socket = tokio::net::TcpStream::connect((target.host.as_str(), target.port))
                .await
                .context(AttachError::Unreachable)?;
            socket.set_nodelay(true)?;
            let verify = Verify {
                target: target.clone(),
                prompt: prompt.clone(),
            };
            let mut client = client::connect_stream(Arc::new(config), socket, verify).await?;
            auth::authenticate(&mut client, target, &prompt)
                .await
                .context(AttachError::Authentication)?;
            *slot = Some(client);
        }
        let channel = slot.as_ref().unwrap().channel_open_session().await?;
        drop(slot);
        channel.exec(true, command).await?;
        Ok(channel)
    }
}

pub(super) fn open(host: &str, command: String, prompt: Prompt) -> Result<Transport> {
    let target = Target::load(host).context(AttachError::Unsupported)?;
    open_target(target, command, prompt)
}

fn open_target(target: Target, command: String, prompt: Prompt) -> Result<Transport> {
    let session = Session::acquire(target);
    let rt = runtime()?;
    let channel = rt
        .block_on(async {
            tokio::time::timeout(Duration::from_secs(120), session.channel(command, prompt)).await
        })
        .map_err(|_| AttachError::TimedOut)??;
    let (read, write) = channel.split();
    let (cancel, cancelled) = watch::channel(());
    let (status, exit) = std::sync::mpsc::sync_channel(1);
    let write = Arc::new(write);
    let handle = rt.handle().clone();
    Ok(Transport {
        input: Box::new(Input {
            handle: handle.clone(),
            write: write.clone(),
            cancelled: cancelled.clone(),
        }),
        output: Box::new(Output {
            handle: handle.clone(),
            read,
            pending: Bytes::new(),
            cancelled,
            status,
        }),
        process: Process(Guard::Embedded(Channel {
            handle,
            write,
            cancel,
            exit,
            _session: session,
        })),
    })
}

#[cfg(test)]
mod tests;

type SendHalf = Arc<ChannelWriteHalf<client::Msg>>;

pub(super) struct Channel {
    handle: Handle,
    write: SendHalf,
    cancel: watch::Sender<()>,
    exit: std::sync::mpsc::Receiver<i32>,
    _session: Arc<Session>,
}

impl Channel {
    pub fn status(&self) -> Option<i32> {
        self.exit.try_recv().ok()
    }
}

impl Drop for Channel {
    fn drop(&mut self) {
        let _ = self.cancel.send(());
        let write = self.write.clone();
        self.handle.spawn(async move {
            let _ = write.close().await;
        });
    }
}

struct Input {
    handle: Handle,
    write: SendHalf,
    cancelled: watch::Receiver<()>,
}

impl Input {
    fn send(&mut self, data: Bytes) -> io::Result<usize> {
        let len = data.len();
        if len == 0 {
            return Ok(0);
        }
        self.handle.block_on(async {
            tokio::select! {
                _ = self.cancelled.changed() => Err(io::ErrorKind::BrokenPipe.into()),
                result = self.write.data_bytes(data) =>
                    result.map(|_| len).map_err(io::Error::other),
            }
        })
    }
}

impl Write for Input {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.send(Bytes::copy_from_slice(buf))
    }

    fn write_vectored(&mut self, bufs: &[io::IoSlice<'_>]) -> io::Result<usize> {
        // The attachment encoder supplies the frame header and payload as
        // separate slices. Give russh both in one channel write per keystroke.
        let mut data = Vec::with_capacity(bufs.iter().map(|b| b.len()).sum());
        for buf in bufs {
            data.extend_from_slice(buf);
        }
        self.send(data.into())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for Input {
    fn drop(&mut self) {
        // +service connect can finish stdin while stdout is still draining.
        if !self.cancelled.has_changed().unwrap_or(true) {
            let write = self.write.clone();
            self.handle.spawn(async move {
                let _ = write.eof().await;
            });
        }
    }
}

struct Output {
    handle: Handle,
    read: ChannelReadHalf,
    pending: Bytes,
    cancelled: watch::Receiver<()>,
    status: std::sync::mpsc::SyncSender<i32>,
}

impl Read for Output {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        while self.pending.is_empty() {
            let msg = self.handle.block_on(async {
                tokio::select! {
                    _ = self.cancelled.changed() => None,
                    msg = self.read.wait() => msg,
                }
            });
            match msg {
                Some(ChannelMsg::Data { data }) => self.pending = data,
                Some(ChannelMsg::ExitStatus { exit_status }) => {
                    let _ = self.status.try_send(exit_status as i32);
                }
                Some(ChannelMsg::Failure | ChannelMsg::Close) | None => return Ok(0),
                // sshd may send exit-status after EOF. Extended data (stderr)
                // must never enter the attachment decoder.
                _ => {}
            }
        }
        let n = self.pending.len().min(buf.len());
        buf[..n].copy_from_slice(&self.pending.split_to(n));
        Ok(n)
    }
}
