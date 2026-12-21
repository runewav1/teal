//! Shared service-side attachment handshake and streaming loop.

use std::io::{self, Read, Write};
use std::sync::mpsc;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};

use super::{self as attachment, AttachProgress, OwnerRequest, PtyId, Selection};
use crate::session::{AttachedTerminal, SessionEvent, SessionEvents, Viewer};

const ATTACH: &str = "attach-v2";
pub(crate) const ATTACH_TIMEOUT: Duration = Duration::from_secs(30);

pub(crate) fn selection(command: &str) -> Result<Option<Selection>> {
    Ok(Some(
        match command
            .strip_prefix(ATTACH)
            .and_then(|s| s.strip_prefix('\n'))
        {
            Some("new-if-busy") => Selection::NewIfBusy,
            Some(name) => Selection::Existing(Some(
                name.strip_prefix("name\n")
                    .context("invalid session selector")?
                    .parse()?,
            )),
            None if command == ATTACH => Selection::Existing(None),
            None => return Ok(None),
        },
    ))
}

fn write_frame(writer: &mut impl Write, message: &[u8]) -> io::Result<()> {
    writer.write_all(&(message.len() as u32).to_le_bytes())?;
    writer.write_all(message)?;
    writer.flush()
}

pub(crate) fn serve(
    reader: impl Read + Send,
    mut stream: impl Write,
    shutdown: impl Fn() + Sync,
    events: SessionEvents,
    selection: Selection,
    state: attachment::state::State,
) -> Result<()> {
    let version = if state.file_drops {
        attachment::FILE_VERSION
    } else {
        attachment::INTERLEAVED_VERSION
    };
    let (progress, responses) = mpsc::channel();
    ensure!(
        events.send_event(SessionEvent::Attachment(OwnerRequest::Attach {
            selection,
            state,
            expires_at: std::time::Instant::now() + ATTACH_TIMEOUT,
            progress,
        })),
        "service is closing"
    );
    let first = responses.recv_timeout(ATTACH_TIMEOUT)?;
    let ready = match first {
        AttachProgress::Ready(ready) => ready,
        AttachProgress::Done(Err(error)) => {
            write_frame(&mut stream, format!("error\n{error}").as_bytes())?;
            return Ok(());
        }
        AttachProgress::Done(Ok(_)) => bail!("terminal snapshot prefix missing"),
    };
    // Even if the viewer disappears during the prefix, collect the completed
    // attachment so its owner gets the matching detach.
    let prefix = write_frame(&mut stream, b"ok\n").and_then(|()| {
        attachment::write_snapshot_prefix_with_version(&mut stream, &ready, version)
    });
    match responses.recv().context("service closed during attach")? {
        AttachProgress::Done(Ok((id, attached))) => {
            if let Err(err) = prefix {
                detach(&events, id, attached.viewer);
                return Err(err.into());
            }
            if attached.ready_len != ready.len() {
                detach(&events, id, attached.viewer);
                bail!("terminal snapshot prefix length mismatch");
            }
            send_history_and_updates(
                reader,
                stream,
                shutdown,
                events,
                id,
                attached,
                version == attachment::FILE_VERSION,
            )
        }
        AttachProgress::Done(Err(error)) => Err(error).context("failed to encode terminal history"),
        AttachProgress::Ready(_) => bail!("duplicate terminal snapshot prefix"),
    }
}

fn detach(events: &SessionEvents, id: PtyId, viewer: Viewer) {
    events.send_event(SessionEvent::Attachment(OwnerRequest::Detach {
        id,
        viewer,
    }));
}

fn send_history_and_updates(
    reader: impl Read + Send,
    mut stream: impl Write,
    shutdown: impl Fn() + Sync,
    events: SessionEvents,
    id: PtyId,
    attached: AttachedTerminal,
    file_drops: bool,
) -> Result<()> {
    let AttachedTerminal {
        viewer,
        snapshot,
        ready_len,
        mut updates,
        cols,
    } = attached;
    let result = (|| -> Result<()> {
        let reader_events = events.clone();
        let reader_viewer = viewer.clone();
        std::thread::scope(|scope| {
            let stop = &shutdown;
            scope.spawn(move || {
                let mut input = io::BufReader::new(reader);
                let mut uploads = attachment::files::Receiver::default();
                let mut next = || {
                    if file_drops {
                        uploads.read(&mut input)
                    } else {
                        attachment::read_request(&mut input)
                    }
                };
                'input: while let Ok(Some(mut request)) = next() {
                    loop {
                        let (reply, response) = mpsc::channel();
                        if !reader_events.send_event(SessionEvent::Attachment(
                            OwnerRequest::Control {
                                id,
                                viewer: reader_viewer.clone(),
                                request,
                                reply,
                            },
                        )) {
                            break 'input;
                        }
                        match response.recv() {
                            Ok(Ok(None)) => break,
                            Ok(Ok(Some((wait, deferred)))) => {
                                wait.wait();
                                request = deferred;
                            }
                            _ => break 'input,
                        }
                    }
                }
                stop();
                detach(&reader_events, id, reader_viewer);
            });
            let result =
                attachment::history::send(&mut stream, &snapshot[ready_len..], cols, &mut updates);
            drop(snapshot);
            let result = result.and_then(|barrier| {
                attachment::send_queued_updates(&mut stream, barrier, &mut updates)
            });
            shutdown();
            result
        })?;
        Ok(())
    })();
    detach(&events, id, viewer);
    result
}

pub(crate) fn command(selection: &Selection) -> String {
    match selection {
        Selection::Existing(None) => ATTACH.to_owned(),
        Selection::Existing(Some(name)) => format!("{ATTACH}\nname\n{name}"),
        Selection::NewIfBusy => format!("{ATTACH}\nnew-if-busy"),
    }
}
