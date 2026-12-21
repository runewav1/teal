//! Unix service socket and SSH stdio relay.

use std::fs::File;
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;

use super::{Selection, owner};
use crate::session::SessionEvents;
use anyhow::Result;
pub(crate) use owner::selection;

pub(crate) fn spawn(
    mut stream: UnixStream,
    events: SessionEvents,
    selection: Selection,
) -> Result<()> {
    let state = super::state::State::read(&mut stream)?;
    stream.set_read_timeout(None)?;
    stream.set_write_timeout(None)?;
    std::thread::Builder::new()
        .name("teal-attach".into())
        .spawn(move || {
            let shutdown = || {
                let _ = stream.shutdown(Shutdown::Both);
            };
            let _ = owner::serve(&stream, &stream, shutdown, events, selection, state);
        })?;
    Ok(())
}

pub(crate) fn connect(selection: &Selection, frame: &[u8]) -> Result<Option<UnixStream>> {
    crate::control::open_service_attachment(
        &owner::command(selection),
        frame,
        owner::ATTACH_TIMEOUT,
    )
}

pub(crate) fn bridge(mut stream: UnixStream) -> Result<()> {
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
