//! Adapt Quinn streams to Teal's synchronous, backpressured attachment IO.
//! Cancellation is per stream: disconnecting a pane leaves its siblings alone.

use std::io::{self, IoSlice, Read, Write};
use std::sync::Arc;
use tokio::runtime::Handle;
use tokio::sync::{Mutex, watch};

use super::handoff::{Incoming, Links};

use crate::attachment::{self, ViewerRequest};

// Quinn serves higher numbers first. Terminal output and bulk input share
// the default priority; short interactive requests outrank other panes' pastes.
pub(super) const TRANSFER: i32 = -1;
const NORMAL: i32 = 0;
const INTERACTIVE: i32 = 1;
const INTERRUPT: i32 = 2;

fn priority(request: &ViewerRequest<'_>) -> i32 {
    match request {
        ViewerRequest::Input(bytes) => match bytes.as_ref() {
            // ETX, CSI u and modifyOtherKeys. Never interpret a byte inside
            // a paste as an interrupt or change the terminal's key encoding.
            b"\x03" | b"\x1b[99;5u" | b"\x1b[99;5:1u" | b"\x1b[27;5;99~" => INTERRUPT,
            bytes if bytes.len() <= 64 => INTERACTIVE,
            _ => NORMAL,
        },
        ViewerRequest::Resize(_) | ViewerRequest::Theme(_) => INTERACTIVE,
        ViewerRequest::Files(_) => NORMAL,
    }
}

pub(super) struct Reader {
    handle: Handle,
    stream: Arc<Mutex<Incoming>>,
    pause: watch::Receiver<bool>,
    cancelled: watch::Receiver<()>,
    timeout: Option<std::time::Duration>,
}
pub(super) struct Writer {
    handle: Handle,
    stream: Arc<Mutex<quinn::SendStream>>,
    cancelled: watch::Receiver<()>,
    pending: Vec<u8>,
    request_priority: i32,
    priority_change: Option<i32>,
}

pub(super) struct Stop(watch::Sender<()>);

impl Stop {
    pub fn cancel(&self) {
        let _ = self.0.send(());
    }
}

impl Drop for Stop {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[cfg(test)]
pub(super) fn split(send: quinn::SendStream, recv: quinn::RecvStream) -> (Reader, Writer, Stop) {
    tracked(&Links::default(), send, recv, None).unwrap()
}

pub(super) fn tracked(
    links: &Links,
    send: quinn::SendStream,
    recv: quinn::RecvStream,
    grant: Option<sshake::Authorization>,
) -> anyhow::Result<(Reader, Writer, Stop)> {
    let (cancel, cancelled) = watch::channel(());
    let id = send.id().index();
    let send = Arc::new(Mutex::new(send));
    let recv = Arc::new(Mutex::new(Incoming::new(recv, grant)));
    let pause = links.register(id, &send, &recv)?;
    let handle = Handle::current();
    Ok((
        Reader {
            handle: handle.clone(),
            stream: recv,
            pause,
            cancelled: cancelled.clone(),
            timeout: None,
        },
        Writer {
            handle,
            stream: send,
            cancelled,
            pending: Vec::new(),
            request_priority: NORMAL,
            priority_change: None,
        },
        Stop(cancel),
    ))
}

impl Reader {
    pub(super) fn with_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }
}

impl Read for Reader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let read = async {
            loop {
                // A handoff must interrupt even an idle reader to take the lock.
                if *self.pause.borrow_and_update() {
                    let _ = self.pause.changed().await;
                    continue;
                }
                let mut stream = self.stream.lock().await;
                tokio::select! {
                    biased;
                    Ok(()) = self.pause.changed() => continue,
                    result = stream.read(buf) => return result,
                }
            }
        };
        self.handle.block_on(async {
            let cancellable = async {
                tokio::select! {
                    biased;
                    _ = self.cancelled.changed() => Ok(0),
                    result = read => result,
                }
            };
            match self.timeout {
                Some(timeout) => tokio::time::timeout(timeout, cancellable)
                    .await
                    .map_err(|_| io::ErrorKind::TimedOut)?,
                None => cancellable.await,
            }
        })
    }
}

impl crate::remote::transport::RequestWriter for Writer {
    fn request(&mut self, request: ViewerRequest<'_>) -> io::Result<()> {
        // Stay on the pane's reliable stream: Ctrl+C must never overtake a
        // command, split a paste, or be replayed on a subsequent command.
        let next = priority(&request);
        self.priority_change = (next != self.request_priority).then_some(next);
        attachment::write_request(self, request)
    }
}

impl Write for Writer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.pending.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn write_vectored(&mut self, bufs: &[IoSlice<'_>]) -> io::Result<usize> {
        self.pending.write_vectored(bufs)
    }

    /// Commit buffered bytes as one stream write so a frame header and its
    /// payload reach Quinn together instead of as separate stream writes.
    fn flush(&mut self) -> io::Result<()> {
        if self.pending.is_empty() {
            return Ok(());
        }
        // Quinn can retain the batch for retransmission without copying it.
        let data = std::mem::take(&mut self.pending).into();
        self.handle.block_on(async {
            tokio::select! {
                biased;
                _ = self.cancelled.changed() => Err(io::ErrorKind::BrokenPipe.into()),
                written = async {
                    let mut stream = self.stream.lock().await;
                    if let Some(next) = self.priority_change.take() {
                        stream.set_priority(next).map_err(|_| io::ErrorKind::BrokenPipe)?;
                        self.request_priority = next;
                    }
                    stream.write_chunk(data).await.map_err(io::Error::from)
                } => written,
            }
        })
    }
}

/// Only the initial selector and reply use length-prefixed UTF-8. The rest
/// of the stream carries the same binary protocol as an SSH attachment.
pub(super) async fn frame(recv: &mut quinn::RecvStream, max: usize) -> anyhow::Result<String> {
    let mut length = [0; 4];
    recv.read_exact(&mut length).await?;
    let len = u32::from_le_bytes(length) as usize;
    anyhow::ensure!(len <= max, "oversize attachment handshake");
    let mut data = vec![0; len];
    recv.read_exact(&mut data).await?;
    Ok(String::from_utf8(data)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prioritize_standalone_interrupts_and_short_input() {
        let input = |bytes: &[u8]| priority(&ViewerRequest::Input(bytes.into()));
        for ctrl_c in [
            b"\x03".as_slice(),
            b"\x1b[99;5u",
            b"\x1b[99;5:1u",
            b"\x1b[27;5;99~",
        ] {
            assert_eq!(input(ctrl_c), INTERRUPT);
        }
        for key in [b"x".as_slice(), b"\x1b[A", b"\x1b[99;5:3u", b"a\x03b"] {
            assert_eq!(input(key), INTERACTIVE);
        }
        assert_eq!(input(&[3; 4096]), NORMAL);
    }
}
