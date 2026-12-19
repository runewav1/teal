//! Adapt Quinn streams to Teal's synchronous, backpressured attachment IO.
//! Cancellation is per stream: disconnecting a pane leaves its siblings alone.

use std::io::{self, IoSlice, Read, Write};
use tokio::runtime::Handle;
use tokio::sync::watch;

pub(super) struct Reader(Handle, quinn::RecvStream, watch::Receiver<()>);
pub(super) struct Writer {
    handle: Handle,
    stream: quinn::SendStream,
    cancelled: watch::Receiver<()>,
    pending: Vec<u8>,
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

pub(super) fn split(send: quinn::SendStream, recv: quinn::RecvStream) -> (Reader, Writer, Stop) {
    let (cancel, cancelled) = watch::channel(());
    let handle = Handle::current();
    (
        Reader(handle.clone(), recv, cancelled.clone()),
        Writer {
            handle,
            stream: send,
            cancelled,
            pending: Vec::new(),
        },
        Stop(cancel),
    )
}

impl Read for Reader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.block_on(async {
            tokio::select! {
                biased;
                _ = self.2.changed() => Ok(0),
                read = self.1.read(buf) => Ok(read?.unwrap_or(0)),
            }
        })
    }
}

impl Write for Writer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.pending.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn write_vectored(&mut self, bufs: &[IoSlice<'_>]) -> io::Result<usize> {
        let mut total = 0;
        for buf in bufs {
            self.pending.extend_from_slice(buf);
            total += buf.len();
        }
        Ok(total)
    }

    /// Commit buffered bytes as one stream write so a frame header and its
    /// payload reach Quinn together instead of as separate stream writes.
    fn flush(&mut self) -> io::Result<()> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let mut data = std::mem::take(&mut self.pending);
        let result: io::Result<()> = self.handle.block_on(async {
            tokio::select! {
                biased;
                _ = self.cancelled.changed() => Err(io::ErrorKind::BrokenPipe.into()),
                written = self.stream.write_all(&data) => written.map_err(io::Error::from),
            }
        });
        data.clear();
        self.pending = data;
        result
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
