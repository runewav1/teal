//! Kitty OSC 72 source. Only a gesture can arm an offer. The PTY parser
//! assembles bounded representations; native drag loops run outside its lock.

use super::dnd::{
    Chunking, EventType as Type, Metadata, MoveEvent, Operation, Operations, OwnedItem,
};
use super::dnd_response::{self, Encoding, Errno, ErrorKind, RequestKeys};
use crate::terminal::osc::{Terminator, parsers::kitty_dnd_protocol::OSC};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

pub(crate) const LIMIT: usize = 64 * 1024 * 1024;
pub(crate) const MAX_TYPES: usize = 64;
pub(crate) const TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Default)]
pub(crate) struct Source {
    pub(in crate::terminal) id: Option<u32>,
    pending: Option<Box<Pending>>,
}

#[derive(Debug)]
struct Pending {
    deadline: Instant,
    tx: Sender<Offer>,
    chunks: Chunking,
    names: Vec<u8>,
    operations: Operations,
    items: Vec<OwnedItem>,
    complete: Vec<bool>,
    bytes: usize,
    started: bool,
}

#[derive(Debug)]
pub(crate) struct Offer {
    pub operations: Operations,
    pub items: Vec<OwnedItem>,
}

pub(crate) fn message(id: u32, header: &str, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    dnd_response::encode(
        &mut out,
        header.as_bytes(),
        id,
        payload,
        Encoding::Plain,
        Terminator::St,
    );
    out
}

pub(crate) fn finish(id: u32, dropped: Option<(Operation, usize)>) -> Vec<u8> {
    let Some((op, index)) = dropped else {
        return message(id, "t=e:x=4:y=1", b"");
    };
    let mut out = message(id, &format!("t=e:x=1:y={index}"), b"");
    if op != Operation::None {
        out.extend(message(id, &format!("t=e:x=2:o={}", op as u8), b""));
    }
    out.extend(message(id, "t=e:x=3", b""));
    let end = match op {
        Operation::None => "t=e:x=4:y=0",
        Operation::Copy => "t=e:x=4:y=0:o=1",
        Operation::Move => "t=e:x=4:y=0:o=2",
    };
    out.extend(message(id, end, b""));
    out
}

impl Source {
    pub(crate) fn registered(&self) -> bool {
        self.id.is_some()
    }

    pub(crate) fn begin(&mut self, pos: MoveEvent) -> Option<(u32, Vec<u8>, Receiver<Offer>)> {
        let id = self.id?;
        let (tx, rx) = mpsc::channel();
        self.pending = Some(Box::new(Pending {
            deadline: Instant::now() + TIMEOUT,
            tx,
            chunks: Default::default(),
            names: Vec::new(),
            operations: Default::default(),
            items: Vec::new(),
            complete: Vec::new(),
            bytes: 0,
            started: false,
        }));
        let request = format!(
            "t=o:x={}:y={}:X={}:Y={}",
            pos.cell_x, pos.cell_y, pos.pixel_x, pos.pixel_y
        );
        Some((id, message(id, &request, b""), rx))
    }

    pub(crate) fn cancel(&mut self) {
        self.pending = None;
    }

    /// Once OK has been sent, the client is waiting for a terminal event
    /// even if it has not finished answering the data requests.
    pub(crate) fn release(&mut self) -> Option<Vec<u8>> {
        let pending = self.pending.take()?;
        let id = self.id?;
        pending.started.then(|| finish(id, None))
    }

    pub(crate) fn expire(&mut self) -> Option<Vec<u8>> {
        if Instant::now() < self.pending.as_ref()?.deadline {
            return None;
        }
        self.release()
    }

    pub(crate) fn command(&mut self, osc: &OSC, out: &mut Vec<u8>) -> bool {
        let Some(raw) = Metadata::parse(&osc.metadata) else {
            return false;
        };
        if raw.r#type == Some(Type::Offer) && matches!(raw.cell_x, 1 | 2) {
            self.id = (raw.cell_x == 1).then_some(raw.client_id);
            self.cancel();
            return true;
        }
        if let Some(cancelled) = self.expire() {
            out.extend(cancelled);
        }
        let Some(p) = self.pending.as_mut() else {
            return false;
        };
        if !matches!(
            raw.r#type,
            Some(Type::Offer | Type::Present | Type::StartDrag | Type::DragEvent | Type::DragError)
        ) && !(raw.r#type.is_none() && p.chunks.active)
        {
            return false;
        }
        let id = self.id.unwrap_or_default();
        if raw.client_id != 0 && raw.client_id != id {
            return false;
        }
        let meta = p.chunks.apply(raw);
        let payload = osc.payload.as_deref().unwrap_or_default();
        if meta.r#type == Some(Type::DragError) {
            self.cancel();
            return true;
        }
        match p.consume(meta, payload, id, out) {
            Ok(true) => {
                let pending = self.pending.take().unwrap();
                let _ = pending.tx.send(Offer {
                    operations: pending.operations,
                    items: pending.items,
                });
            }
            Ok(false) => {}
            Err(errno) => {
                self.cancel();
                dnd_response::encode_error(
                    out,
                    ErrorKind::Drag,
                    RequestKeys::default(),
                    id,
                    errno,
                    b"",
                    osc.terminator,
                );
            }
        }
        true
    }
}

impl Pending {
    fn consume(
        &mut self,
        meta: Metadata,
        data: &[u8],
        id: u32,
        out: &mut Vec<u8>,
    ) -> Result<bool, Errno> {
        match meta.r#type {
            Some(Type::Offer) if self.items.is_empty() && meta.cell_x == 0 => {
                if self.names.len() + data.len() > 16384 {
                    return Err(Errno::Efbig);
                }
                self.names.extend(data);
                if meta.more {
                    return Ok(false);
                }
                if !(1..=3).contains(&meta.operation) {
                    return Err(Errno::Einval);
                }
                self.operations = Operations {
                    copy: meta.operation & 1 != 0,
                    r#move: meta.operation & 2 != 0,
                };
                for mime in self.names.split(|&b| b == b' ').filter(|m| !m.is_empty()) {
                    if !valid_mime(mime) || self.items.iter().any(|i| i.mime == mime) {
                        return Err(Errno::Einval);
                    }
                    if self.items.len() == MAX_TYPES {
                        return Err(Errno::Efbig);
                    }
                    self.items.push(OwnedItem {
                        mime: mime.to_vec(),
                        data: Vec::new(),
                    });
                    self.complete.push(false);
                }
                if self.items.is_empty() {
                    return Err(Errno::Einval);
                }
            }
            Some(Type::Present) if !self.started && meta.cell_x < 0 => {
                // The desktop provides its default drag icon.
            }
            Some(Type::Present | Type::DragEvent) => {
                if self.started != (meta.r#type == Some(Type::DragEvent)) {
                    return Err(Errno::Einval);
                }
                let index = if self.started {
                    meta.cell_y
                } else {
                    meta.cell_x
                } as usize;
                let item = self.items.get_mut(index).ok_or(Errno::Einval)?;
                if self.complete[index] {
                    return Err(Errno::Einval);
                }
                if data.is_empty() && !meta.more {
                    self.complete[index] = true;
                } else {
                    let encoding = if data.ends_with(b"=") {
                        data_encoding::BASE64
                    } else {
                        data_encoding::BASE64_NOPAD
                    };
                    let decoded = encoding.decode(data).map_err(|_| Errno::Einval)?;
                    self.bytes += decoded.len();
                    if self.bytes > LIMIT {
                        return Err(Errno::Efbig);
                    }
                    item.data.extend(decoded);
                }
            }
            Some(Type::StartDrag)
                if !self.started && meta.cell_x == -1 && !self.items.is_empty() =>
            {
                self.started = true;
                out.extend(message(id, "t=E", b"OK"));
                for (index, ready) in self.complete.iter().enumerate() {
                    if !ready {
                        out.extend(message(id, &format!("t=e:x=5:y={index}"), b""));
                    }
                }
            }
            Some(Type::StartDrag) if self.started => {}
            _ => return Err(Errno::Einval),
        }
        Ok(self.started && self.complete.iter().all(|ready| *ready))
    }
}

pub(crate) fn valid_mime(mime: &[u8]) -> bool {
    !mime.is_empty()
        && mime.len() <= 255
        && mime.contains(&b'/')
        && mime.iter().all(u8::is_ascii_graphic)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unconfirmed_drop_never_reports_a_move() {
        assert_eq!(
            finish(0, Some((Operation::None, 1))),
            b"\x1b]72;t=e:x=1:y=1\x1b\\\x1b]72;t=e:x=3\x1b\\\x1b]72;t=e:x=4:y=0\x1b\\"
        );
        assert_eq!(finish(0, None), b"\x1b]72;t=e:x=4:y=1\x1b\\");
    }

    #[test]
    fn invalid_offer_cannot_be_replayed_or_complete_after_release() {
        let mut source = Source::default();
        let command = |source: &mut Source, metadata: &str, payload: &str| {
            let mut output = Vec::new();
            source.command(
                &OSC {
                    metadata: metadata.as_bytes().to_vec(),
                    payload: Some(payload.as_bytes().to_vec()),
                    terminator: Terminator::St,
                },
                &mut output,
            );
            output
        };
        command(&mut source, "t=o:x=1", "");
        let position = MoveEvent {
            cell_x: 0,
            cell_y: 0,
            pixel_x: 0,
            pixel_y: 0,
            operations: Operations::default(),
        };
        let (_, _, rx) = source.begin(position).unwrap();
        command(&mut source, "t=o:o=1", "text/plain");
        assert_eq!(
            command(&mut source, "t=p:x=3", "YWJj"),
            b"\x1b]72;t=E:m=0;EINVAL\x1b\\"
        );
        assert!(rx.recv().is_err());
        let (_, _, rx) = source.begin(position).unwrap();
        source.cancel();
        assert!(rx.recv().is_err());
        assert!(source.registered());
        assert!(source.pending.is_none());
        let (_, _, rx) = source.begin(position).unwrap();
        command(&mut source, "t=o:o=1", "text/plain");
        command(&mut source, "t=P:x=-1", "");
        assert_eq!(source.release().unwrap(), finish(0, None));
        assert!(rx.recv().is_err());
        assert!(source.release().is_none());
    }
}
