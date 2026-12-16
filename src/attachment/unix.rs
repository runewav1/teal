//! Unix service attachment handshake and SSH stdio relay.

use std::fs::File;
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::sync::mpsc;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};

use super::{self as attachment, AttachProgress, OwnerRequest, PtyId, Selection};
use crate::control::{open_service_attachment, write_frame};
use crate::session::{AttachedTerminal, SessionEvent, SessionEvents, Viewer};

const ATTACH: &str = "attach-v1";
const ATTACH_TIMEOUT: Duration = Duration::from_secs(30);

pub(crate) fn selection(command: &str) -> Result<Option<Selection>> {
    Ok(Some(match command.strip_prefix("attach-v1\n") {
        Some("new-if-busy") => Selection::NewIfBusy,
        Some(name) => Selection::Existing(Some(
            name.strip_prefix("name\n")
                .context("invalid session selector")?
                .parse()?,
        )),
        None if command == ATTACH => Selection::Existing(None),
        None => return Ok(None),
    }))
}

/// Transfer an accepted control socket to the attachment worker.
pub(crate) fn spawn(stream: UnixStream, events: SessionEvents, selection: Selection) -> Result<()> {
    std::thread::Builder::new()
        .name("teal-attach".into())
        .spawn(move || {
            let _ = serve_attachment(stream, events, selection);
        })?;
    Ok(())
}

fn serve_attachment(
    mut stream: UnixStream,
    events: SessionEvents,
    selection: Selection,
) -> Result<()> {
    let (progress, responses) = mpsc::channel();
    ensure!(
        events.send_event(SessionEvent::Attachment(OwnerRequest::Attach {
            selection,
            expires_at: std::time::Instant::now() + ATTACH_TIMEOUT,
            progress,
        })),
        "service is closing"
    );
    let first = responses.recv_timeout(ATTACH_TIMEOUT)?;
    match first {
        AttachProgress::Done(Err(error)) => {
            write_frame(&mut stream, format!("error\n{error}").as_bytes())?;
            Ok(())
        }
        AttachProgress::Done(Ok((id, attached))) => {
            // Fallback if no prefix event arrived separately.
            let setup = (|| -> Result<()> {
                begin_stream(&mut stream)?;
                if attached.ready_len == 0 || attached.ready_len >= attached.snapshot.len() {
                    bail!("invalid split terminal snapshot");
                }
                attachment::write_snapshot_prefix_with_version(
                    &mut stream,
                    &attached.snapshot[..attached.ready_len],
                    attachment::INTERLEAVED_VERSION,
                )?;
                Ok(())
            })();
            if let Err(error) = setup {
                detach(&events, id, attached.viewer);
                return Err(error);
            }
            send_history_and_updates(stream, events, id, attached)
        }
        AttachProgress::Ready(ready) => {
            begin_stream(&mut stream)?;
            attachment::write_snapshot_prefix_with_version(
                &mut stream,
                &ready,
                attachment::INTERLEAVED_VERSION,
            )?;
            match responses.recv().context("service closed during attach")? {
                AttachProgress::Done(Ok((id, attached))) => {
                    if attached.ready_len != ready.len() {
                        detach(&events, id, attached.viewer);
                        bail!("terminal snapshot prefix length mismatch");
                    }
                    send_history_and_updates(stream, events, id, attached)
                }
                AttachProgress::Done(Err(error)) => {
                    Err(error).context("failed to encode terminal history")
                }
                AttachProgress::Ready(_) => bail!("duplicate terminal snapshot prefix"),
            }
        }
    }
}

fn begin_stream(stream: &mut UnixStream) -> Result<()> {
    // The control handshake has short timeouts; an attachment instead relies
    // on backpressure and socket closure.
    stream.set_read_timeout(None)?;
    stream.set_write_timeout(None)?;
    write_frame(stream, b"ok\n")
}

fn detach(events: &SessionEvents, id: PtyId, viewer: Viewer) {
    events.send_event(SessionEvent::Attachment(OwnerRequest::Detach {
        id,
        viewer,
    }));
}

fn send_history_and_updates(
    mut stream: UnixStream,
    events: SessionEvents,
    id: PtyId,
    attached: AttachedTerminal,
) -> Result<()> {
    let AttachedTerminal {
        viewer,
        snapshot,
        ready_len,
        mut updates,
        cols,
    } = attached;
    let result = (|| -> Result<()> {
        let reader = stream.try_clone()?;
        reader.set_read_timeout(None)?;
        reader.set_write_timeout(None)?;
        let reader_events = events.clone();
        let reader_viewer = viewer.clone();
        std::thread::scope(|scope| {
            scope.spawn(move || {
                let mut input = io::BufReader::new(&reader);
                'input: while let Ok(Some(mut request)) = attachment::read_request(&mut input) {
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
                            Ok(Ok(Some((wait, size)))) => {
                                wait.wait();
                                request = attachment::ViewerRequest::Resize(size);
                            }
                            _ => break 'input,
                        }
                    }
                }
                let _ = reader.shutdown(Shutdown::Both);
                detach(&reader_events, id, reader_viewer);
            });
            let result =
                attachment::history::send(&mut stream, &snapshot[ready_len..], cols, &mut updates);
            drop(snapshot);
            let result = result.and_then(|barrier| {
                attachment::send_updates(&mut stream, barrier.into_iter().chain(updates))
            });
            let _ = stream.shutdown(Shutdown::Both);
            result
        })?;
        Ok(())
    })();
    detach(&events, id, viewer);
    result
}

pub(crate) fn bridge(selection: Selection) -> Result<()> {
    let command = match selection {
        Selection::Existing(None) => ATTACH.to_owned(),
        Selection::Existing(Some(name)) => format!("{ATTACH}\nname\n{name}"),
        Selection::NewIfBusy => format!("{ATTACH}\nnew-if-busy"),
    };
    let mut stream = open_service_attachment(&command, ATTACH_TIMEOUT)?;
    let mut writer = stream.try_clone()?;
    std::thread::Builder::new()
        .name("teal-bridge-input".into())
        .spawn(move || {
            let _ = io::copy(&mut io::stdin().lock(), &mut writer);
            let _ = writer.shutdown(Shutdown::Write);
        })?;
    // The attachment is binary. Skip Rust stdout's line buffering here.
    let mut stdout = File::from(io::stdout().as_fd().try_clone_to_owned()?);
    let mut buffer = [0; 64 * 1024];
    loop {
        let count = stream.read(&mut buffer)?;
        if count == 0 {
            return Ok(());
        }
        stdout.write_all(&buffer[..count])?;
    }
}
