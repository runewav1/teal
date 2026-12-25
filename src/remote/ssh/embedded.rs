//! One authenticated SSH connection can carry independent viewer channels.

use std::io::{self, Read, Write};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use anyhow::{Context, Result};
use bytes::Bytes;
use russh::{ChannelMsg, ChannelReadHalf, ChannelWriteHalf, client, compression};
use tokio::runtime::Handle;
use tokio::sync::{Mutex as AsyncMutex, watch};

use super::{
    AttachError, Guard, MAX_RESPONSE, Process, Prompt, Transport, auth, target::Target,
    trust::Verify,
};

use crate::remote::runtime;

pub(crate) struct Session {
    pub(crate) target: Arc<Target>,
    client: AsyncMutex<Option<client::Handle<Verify>>>,
}

impl Session {
    pub(crate) async fn prepare_renewal(
        target: Arc<Target>,
        token: String,
    ) -> Result<(String, String)> {
        // Never open a renewal channel on an already authenticated SSH session.
        let fresh = Self {
            target,
            client: AsyncMutex::new(None),
        };
        let command = super::service_command("__bootstrap");
        let input = format!("{token}\n");
        let response = fresh
            .request(command, input.as_bytes(), Prompt::Background)
            .await?;
        parse_bootstrap_response(&response, &fresh.target.host)
    }

    pub(crate) fn connected(&self) -> bool {
        self.client
            .try_lock()
            .map_or(true, |slot| slot.as_ref().is_some_and(|c| !c.is_closed()))
    }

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

    async fn open_channel(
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

    async fn request(&self, command: String, input: &[u8], prompt: Prompt) -> Result<Vec<u8>> {
        let mut channel = self.open_channel(command, prompt).await?;
        loop {
            match channel.wait().await {
                Some(ChannelMsg::Success) => break,
                Some(ChannelMsg::WindowAdjusted { .. }) => continue,
                _ => anyhow::bail!("SSH command rejected"),
            }
        }
        channel.data_bytes(input.to_vec()).await?;
        channel.eof().await?;
        let mut response = Vec::new();
        let mut stderr = Vec::new();
        let mut status = None;
        while let Some(message) = channel.wait().await {
            match message {
                ChannelMsg::Data { data } => {
                    anyhow::ensure!(
                        response.len().saturating_add(data.len()) <= MAX_RESPONSE,
                        "SSH response is too large"
                    );
                    response.extend_from_slice(&data);
                }
                ChannelMsg::ExtendedData { data, ext: 1 } => {
                    let remaining = super::MAX_DIAGNOSTIC - stderr.len();
                    stderr.extend_from_slice(&data[..data.len().min(remaining)]);
                }
                ChannelMsg::ExitStatus { exit_status } if status.is_none() => {
                    status = Some(exit_status as i32)
                }
                ChannelMsg::Failure
                | ChannelMsg::ExitSignal { .. }
                | ChannelMsg::ExitStatus { .. } => anyhow::bail!("SSH command failed"),
                ChannelMsg::Close => {
                    super::check_status(status, &stderr)?;
                    return Ok(response);
                }
                _ => {}
            }
        }
        anyhow::bail!("SSH session ended before channel close")
    }
}

#[cfg(test)]
fn open_target(target: Target, command: String, prompt: Prompt) -> Result<Transport> {
    transport(Session::acquire(target), command, prompt)
}

pub(super) fn transport(
    session: Arc<Session>,
    command: String,
    prompt: Prompt,
) -> Result<Transport> {
    let rt = runtime()?;
    let channel = rt
        .block_on(async {
            tokio::time::timeout(
                Duration::from_secs(120),
                session.open_channel(command, prompt),
            )
            .await
        })
        .map_err(|_| AttachError::TimedOut)??;
    wrap_channel(session, channel)
}

fn wrap_channel(session: Arc<Session>, channel: russh::Channel<client::Msg>) -> Result<Transport> {
    let rt = runtime()?;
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
        process: Process::ssh(Guard::Embedded(Channel {
            handle,
            write,
            cancel,
            exit,
            _session: session,
        })),
    })
}

pub(super) fn management_session(host: &str) -> Result<Arc<Session>> {
    let target = Target::load(host).context(AttachError::Unsupported)?;
    Ok(Session::acquire(target))
}

pub(super) fn run_request(
    session: &Arc<Session>,
    command: String,
    input: &[u8],
    prompt: Prompt,
) -> Result<Vec<u8>> {
    let rt = runtime()?;
    rt.block_on(async {
        tokio::time::timeout(
            Duration::from_secs(120),
            session.request(command, input, prompt),
        )
        .await
    })
    .map_err(|_| AttachError::TimedOut)?
}

pub(super) fn bootstrap(
    session: &Arc<Session>,
    command: String,
    client_token: &str,
    prompt: Prompt,
) -> Result<(String, String)> {
    let mut input = client_token.as_bytes().to_vec();
    input.push(b'\n');
    let response = run_request(session, command, &input, prompt)?;
    parse_bootstrap_response(&response, &session.target.host)
}

pub(crate) fn parse_bootstrap_response(response: &[u8], host: &str) -> Result<(String, String)> {
    let text = std::str::from_utf8(response).context("invalid bootstrap response")?;
    let mut lines = text.trim_end().lines();
    let bound: std::net::SocketAddr = lines
        .next()
        .context("missing QUIC address")?
        .trim()
        .parse()
        .context("invalid QUIC address")?;
    let server = lines
        .next()
        .context("missing server identity")?
        .trim()
        .to_owned();
    anyhow::ensure!(lines.next().is_none(), "unexpected bootstrap response");
    let address = if bound.ip().is_unspecified() {
        if host.contains(':') {
            format!("[{host}]:{}", bound.port())
        } else {
            format!("{host}:{}", bound.port())
        }
    } else {
        bound.to_string()
    };
    Ok((address, server))
}

#[cfg(test)]
mod tests;

/// Keep the isolated benchmark service alive only while its SSH channel is open.
#[cfg(test)]
pub(crate) fn benchmark_host(host: &str, command: String) -> Result<(Transport, String)> {
    super::validate(host)?;
    let target = Target::load(host)?;
    let hostname = target.host.clone();
    Ok((open_target(target, command, Prompt::Terminal)?, hostname))
}

type SendHalf = Arc<ChannelWriteHalf<client::Msg>>;

pub(crate) struct Channel {
    handle: Handle,
    write: SendHalf,
    cancel: watch::Sender<()>,
    exit: std::sync::mpsc::Receiver<i32>,
    _session: Arc<Session>,
}

impl Channel {
    pub(super) fn transfer(&self) -> crate::remote::transport::OpenTransfer {
        let session = self._session.clone();
        Arc::new(move |direction| {
            let channel = runtime()?.block_on(async {
                tokio::time::timeout(Duration::from_secs(30), async {
                    let slot = session.client.lock().await;
                    let client = slot.as_ref().context("SSH connection closed")?;
                    let channel = client.channel_open_session().await?;
                    drop(slot);
                    channel
                        .exec(true, super::service_command(direction.subcommand()))
                        .await?;
                    anyhow::Ok(channel)
                })
                .await
            })??;
            wrap_channel(session.clone(), channel)
        })
    }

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

impl crate::remote::transport::RequestWriter for Input {}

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
        // A remote attachment can finish stdin while stdout is still draining.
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
