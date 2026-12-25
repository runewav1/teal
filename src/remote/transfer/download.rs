//! Drag-out uses the source PTY's offer. The viewer supplies only pointer
//! coordinates, never a path to open on the service host.
use super::*;
use crate::drag::{Outcome, Publish, Request};
use crate::terminal::kitty::{
    dnd::{Operation, OwnedItem},
    dnd_source::{self, Offer},
};

const URIS: &[u8] = b"text/uri-list";

impl Uploader {
    pub(crate) fn download(
        &self,
        position: MoveEvent,
        gesture: Weak<()>,
        publish: Publish,
    ) -> Result<()> {
        let (open, ticket) = (self.open.clone(), self.ticket);
        std::thread::Builder::new()
            .name("teal-file-download".into())
            .spawn(move || {
                let result = open(Direction::Download).and_then(|mut stream| {
                    let out = &mut stream.input;
                    let input = &mut Held {
                        inner: &mut stream.output,
                        gesture,
                    };
                    out.write_all(&ticket.0)?;
                    out.flush()?;
                    ack(input)?;
                    write_position(out, position)?;
                    out.flush()?;
                    let (offer, staged) = read_offer(input, out, position)?;
                    let result = match publish(offer, staged) {
                        Outcome::Cancelled => [0, 0],
                        Outcome::Dropped {
                            operation: Operation::None,
                            index,
                        } => [3, index as u8],
                        Outcome::Dropped { operation, index } => [operation as u8, index as u8],
                    };
                    out.write_all(&result)?;
                    out.flush()?;
                    ack(input.inner)
                });
                if let Err(err) = result {
                    eprintln!("teal: drag download failed: {err:#}");
                }
            })?;
        Ok(())
    }
}

// Stop staging as soon as the initiating button or pane is gone.
struct Held<R> {
    inner: R,
    gesture: Weak<()>,
}

impl<R: Read> Read for Held<R> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        if self.gesture.strong_count() == 0 {
            return Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "drag cancelled",
            ));
        }
        self.inner.read(bytes)
    }
}

pub(super) fn serve(
    input: &mut impl Read,
    output: &mut impl Write,
    request: Request,
) -> Result<()> {
    let offer = request.wait()?;
    let result = write_offer(input, output, &offer, || request.active());
    request.finish(result.as_ref().copied().unwrap_or_default());
    result?;
    respond(output, 1)?;
    Ok(())
}

fn write_offer(
    input: &mut impl Read,
    output: &mut impl Write,
    offer: &Offer,
    active: impl Fn() -> bool,
) -> Result<Outcome> {
    output.write_all(&[offer.operations.protocol_value(), offer.items.len() as u8])?;
    for item in &offer.items {
        ensure!(active(), "viewer disconnected");
        output.write_all(&[item.mime.len() as u8])?;
        output.write_all(&item.mime)?;
        if item.mime.eq_ignore_ascii_case(URIS) {
            let paths = crate::drag::paths(&item.data)?;
            send_files(output, input, &paths, &active)?;
        } else {
            output.write_all(&(item.data.len() as u32).to_le_bytes())?;
            for chunk in item.data.chunks(CHUNK) {
                ensure!(active(), "viewer disconnected");
                output.write_all(chunk)?;
                output.flush()?;
            }
        }
    }
    output.flush()?;
    let mut result = [0; 2];
    input.read_exact(&mut result)?;
    ensure!(active(), "viewer disconnected");
    let op = match result[0] {
        0 => return Ok(Outcome::Cancelled),
        3 => Operation::None,
        1 if offer.operations.copy => Operation::Copy,
        2 if offer.operations.r#move => Operation::Move,
        _ => anyhow::bail!("invalid drag outcome"),
    };
    ensure!(
        usize::from(result[1]) < offer.items.len(),
        "invalid drag format"
    );
    Ok(Outcome::Dropped {
        operation: op,
        index: result[1].into(),
    })
}

fn read_offer(
    input: &mut impl Read,
    output: &mut impl Write,
    position: MoveEvent,
) -> Result<(Offer, Option<Staged>)> {
    let mut header = [0; 2];
    input.read_exact(&mut header)?;
    let [flags, count] = header;
    ensure!(
        (1..=3).contains(&flags) && (1..=dnd_source::MAX_TYPES).contains(&usize::from(count)),
        "invalid offer"
    );
    let operations = Operations {
        copy: flags & 1 != 0,
        r#move: flags & 2 != 0,
    };
    let mut items = Vec::new();
    let mut staged = None;
    let mut remaining = dnd_source::LIMIT;
    for _ in 0..count {
        let mut len = [0];
        input.read_exact(&mut len)?;
        let mut mime = vec![0; usize::from(len[0])];
        input.read_exact(&mut mime)?;
        ensure!(dnd_source::valid_mime(&mime), "invalid MIME name");
        let data = if mime.eq_ignore_ascii_case(URIS) {
            ensure!(staged.is_none(), "duplicate URI list");
            let batch = receive_files(input, output, Some(position))?;
            let uris = crate::input::clipboard::file_uris(&batch.paths);
            staged = Some(batch);
            mime = URIS.to_vec();
            uris.into_bytes()
        } else {
            let mut bytes = [0; 4];
            input.read_exact(&mut bytes)?;
            let size = u32::from_le_bytes(bytes) as usize;
            remaining = remaining.checked_sub(size).context("oversized drag data")?;
            let mut data = vec![0; size];
            input.read_exact(&mut data)?;
            data
        };
        items.push(OwnedItem { mime, data });
    }
    Ok((Offer { operations, items }, staged))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completion_requires_current_viewer_and_allowed_operation() {
        let offer = Offer {
            operations: Operations {
                copy: true,
                r#move: false,
            },
            items: vec![OwnedItem {
                mime: b"text/plain".to_vec(),
                data: b"abc".to_vec(),
            }],
        };
        let complete = |reply: [u8; 2], active| {
            write_offer(&mut reply.as_slice(), &mut Vec::new(), &offer, active)
        };
        let active = || true;
        assert!(complete([2, 0], active).is_err());
        assert!(complete([1, 1], active).is_err());
        assert_eq!(complete([0, 0], active).unwrap(), Outcome::Cancelled);
        let mut reply = [1, 0].as_slice();
        let checks = std::cell::Cell::new(0);
        let result = write_offer(&mut reply, &mut Vec::new(), &offer, || {
            checks.set(checks.get() + 1);
            checks.get() < 3
        });
        assert!(reply.is_empty());
        assert!(result.is_err());
    }

    #[test]
    fn released_gesture_stops_reading() {
        let held = Arc::new(());
        let mut input = Held {
            inner: b"ab".as_slice(),
            gesture: Arc::downgrade(&held),
        };
        input.read_exact(&mut [0]).unwrap();
        drop(held);
        assert_eq!(
            input.read_exact(&mut [0]).unwrap_err().kind(),
            io::ErrorKind::ConnectionAborted
        );
        assert_eq!(input.inner, b"b");
    }
}
