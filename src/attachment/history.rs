//! Scheduled history transfer. TEALATT3 retains the snapshot suffix length
//! but divides its bytes into frames that share the live update stream.

#[cfg(unix)]
use std::io::Write;
use std::io::{self, Read};

use super::{invalid, read_update_with_tag};
use crate::session::TerminalUpdate;

const HISTORY_CHUNK: u8 = 2;
const CHUNK_BYTES: usize = 16 * 1024;

/// Expose only history bytes to the snapshot reader, dispatching live frames
/// in arrival order while it waits for the rest of a record.
pub(super) struct HistoryStream<'a, R, F> {
    pub(super) source: &'a mut R,
    pub(super) update: F,
    pub(super) remaining: usize,
    pub(super) chunk_remaining: usize,
}

impl<R: Read, F: FnMut(TerminalUpdate) -> io::Result<()>> Read for HistoryStream<'_, R, F> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() || self.remaining == 0 {
            return Ok(0);
        }
        while self.chunk_remaining == 0 {
            let mut tag = [0];
            self.source.read_exact(&mut tag)?;
            if tag[0] == HISTORY_CHUNK {
                let mut length = [0; 2];
                self.source.read_exact(&mut length)?;
                let length = usize::from(u16::from_le_bytes(length));
                if length == 0 || length > CHUNK_BYTES || length > self.remaining {
                    return Err(invalid("invalid terminal history chunk length"));
                }
                self.chunk_remaining = length;
            } else {
                (self.update)(read_update_with_tag(self.source, tag[0])?)?;
            }
        }
        let count = out.len().min(self.chunk_remaining);
        let count = self.source.read(&mut out[..count])?;
        self.chunk_remaining -= count;
        self.remaining -= count;
        Ok(count)
    }
}

/// Send history in bounded chunks, giving queued output and same-width resizes
/// a turn between chunks. A width change must reflow the complete history, so
/// it and subsequent updates form an ordering barrier until history finishes.
#[cfg(unix)]
pub(super) fn send(
    writer: &mut impl Write,
    history: &[u8],
    cols: u16,
    updates: &mut super::UpdateReceiver,
) -> io::Result<Option<TerminalUpdate>> {
    super::check_size(history.len(), super::MAX_SNAPSHOT)?;
    writer.write_all(&(history.len() as u32).to_le_bytes())?;
    writer.flush()?;
    let mut barrier = None;
    for chunk in history.chunks(CHUNK_BYTES) {
        if barrier.is_none() {
            // A busy PTY cannot indefinitely starve history.
            for _ in 0..4 {
                let Some(update) = updates.try_next() else {
                    break;
                };
                if matches!(&update, TerminalUpdate::Resize(size) if size.cols != cols) {
                    barrier = Some(update);
                    break;
                }
                super::write_update(writer, update)?;
            }
        }
        super::write_tagged_bytes(writer, HISTORY_CHUNK, chunk)?;
        writer.flush()?;
    }
    Ok(barrier)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::terminal::terminal::Resize;

    #[test]
    fn live_output_passes_history_chunks_but_cannot_pass_a_width_change() {
        let (sender, mut updates) = super::super::queue::channel(4);
        let resize = Resize {
            cols: 90,
            rows: 24,
            cell_size_px: None,
        };
        sender.push(|| TerminalUpdate::Output(Box::from(&b"early"[..])));
        sender.push(|| TerminalUpdate::Resize(resize));
        sender.push(|| TerminalUpdate::Output(Box::from(&b"late"[..])));
        drop(sender);
        let history = vec![b'h'; CHUNK_BYTES + 1];
        let mut wire = Vec::new();
        let barrier = send(&mut wire, &history, 80, &mut updates).unwrap();
        super::super::send_updates(&mut wire, barrier.into_iter().chain(updates)).unwrap();

        let mut source = wire.as_slice();
        let length = super::super::read_history_length(&mut source).unwrap();
        let mut early = Vec::new();
        let mut received = Vec::new();
        HistoryStream {
            source: &mut source,
            update: |update| {
                early.push(update);
                Ok(())
            },
            remaining: length,
            chunk_remaining: 0,
        }
        .read_to_end(&mut received)
        .unwrap();
        assert_eq!(received, history);
        assert!(matches!(&early[..], [TerminalUpdate::Output(bytes)] if &**bytes == b"early"));
        assert!(matches!(
            super::super::read_update(&mut source).unwrap(),
            Some(TerminalUpdate::Resize(actual)) if actual == resize
        ));
        assert!(matches!(
            super::super::read_update(&mut source).unwrap(),
            Some(TerminalUpdate::Output(bytes)) if &*bytes == b"late"
        ));
    }
}
