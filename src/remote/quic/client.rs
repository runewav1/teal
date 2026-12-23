//! Share one authenticated connection across active panes at a destination.

use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::time::timeout;

use super::{
    SERVER_NAME,
    identity::{Cert, Identity},
    stream, tls,
};
use crate::remote::{
    attachments::{Selection, owner},
    runtime,
    transport::{Process, Transport},
};

pub(crate) struct Channel {
    pub(crate) resume: Option<crate::attachment::Resume>,
    _stop: stream::Stop,
    _peer: Arc<Peer>,
    connection: quinn::Connection,
    _timer: super::timer::Resolution,
}

impl Channel {
    pub(crate) fn disconnected(&self) -> bool {
        self.connection.close_reason().is_some()
    }

    pub(crate) fn transfer(&self) -> crate::remote::transport::OpenTransfer {
        let peer = self._peer.clone();
        let connection = self.connection.clone();
        Arc::new(move |direction| {
            runtime()?.block_on(open(&peer, &connection, direction.command(), &[]))
        })
    }
}

/// One destination, local identity, and pinned server certificate.
///
/// Connections are shared across panes that target the same peers; attaching
/// opens an independent stream for each pane.
#[derive(Clone)]
pub(crate) struct Client {
    peer: Arc<Peer>,
}

impl Client {
    pub(crate) fn new(address: &str, identity: Identity, server: Cert) -> Self {
        Self {
            peer: Peer::shared(address, identity, server),
        }
    }

    pub(crate) fn connect(&self) -> Result<Connected> {
        let connection = runtime()?
            .block_on(async { timeout(Duration::from_secs(15), self.peer.connect()).await? })?;
        Ok(Connected {
            peer: self.peer.clone(),
            connection,
        })
    }

    #[cfg(test)]
    pub(crate) fn attach(&self, selection: Selection, state: &[u8]) -> Result<Transport> {
        self.connect()?.attach(selection, state)
    }

    #[cfg(test)]
    pub(crate) fn stats(&self) -> quinn::ConnectionStats {
        self.peer
            .connection
            .blocking_lock()
            .as_ref()
            .expect("connected client")
            .stats()
    }
}

struct Peer {
    address: String,
    server: Cert,
    identity: Identity,
    connection: tokio::sync::Mutex<Option<quinn::Connection>>,
    _timer: super::timer::Resolution,
}

impl Peer {
    fn shared(address: &str, identity: Identity, server: Cert) -> Arc<Self> {
        static POOL: Mutex<Vec<Weak<Peer>>> = Mutex::new(Vec::new());
        let mut pool = POOL
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        pool.retain(|p| p.strong_count() != 0);
        if let Some(peer) = pool.iter().filter_map(Weak::upgrade).find(|p| {
            p.address == address && p.server == server && p.identity.cert == identity.cert
        }) {
            return peer;
        }
        let peer = Arc::new(Self {
            address: address.into(),
            server,
            identity,
            connection: tokio::sync::Mutex::new(None),
            _timer: super::timer::Resolution::acquire(),
        });
        pool.push(Arc::downgrade(&peer));
        peer
    }

    async fn connect(&self) -> Result<quinn::Connection> {
        let mut slot = self.connection.lock().await;
        if let Some(conn) = slot.as_ref().filter(|c| c.close_reason().is_none()) {
            return Ok(conn.clone());
        }
        let config = tls::client(&self.identity, &self.server)?;
        let mut last = None;
        for addr in tokio::net::lookup_host(&self.address).await? {
            let bind = if addr.is_ipv4() {
                "0.0.0.0:0"
            } else {
                "[::]:0"
            };
            let attempt = async {
                let endpoint = quinn::Endpoint::client(bind.parse()?)?;
                let conn = endpoint
                    .connect_with(config.clone(), addr, SERVER_NAME)?
                    .await?;
                tls::check_peer(&conn, std::slice::from_ref(&self.server))?;
                Ok::<_, anyhow::Error>(conn)
            };
            match timeout(Duration::from_secs(5), attempt).await {
                Ok(Ok(conn)) => {
                    *slot = Some(conn.clone());
                    return Ok(conn);
                }
                Ok(Err(err)) => last = Some(err),
                Err(err) => last = Some(err.into()),
            }
        }
        Err(last.unwrap_or_else(|| anyhow::anyhow!("no addresses for Teal host")))
    }
}

pub(crate) struct Connected {
    peer: Arc<Peer>,
    connection: quinn::Connection,
}

impl Connected {
    pub(crate) fn close(&self) {
        self.connection.close(0u32.into(), b"client exiting");
    }

    pub(crate) fn alive(&self) -> bool {
        self.connection.close_reason().is_none()
    }

    pub(crate) fn attach(&self, selection: Selection, state: &[u8]) -> Result<Transport> {
        runtime()?.block_on(open(
            &self.peer,
            &self.connection,
            &owner::command(&selection),
            state,
        ))
    }
}

async fn open(
    peer: &Arc<Peer>,
    conn: &quinn::Connection,
    command: &str,
    state: &[u8],
) -> Result<Transport> {
    timeout(owner::ATTACH_TIMEOUT, async {
        let (mut send, mut recv) = conn.open_bi().await?;
        if crate::remote::transfer::Direction::parse(command).is_some() {
            send.set_priority(stream::TRANSFER)?;
        }
        let mut request = Vec::with_capacity(4 + command.len() + state.len());
        request.extend((command.len() as u32).to_le_bytes());
        request.extend(command.as_bytes());
        request.extend(state);
        send.write_chunk(request.into()).await?;
        let reply = stream::frame(&mut recv, 4096).await?;
        let handle = reply
            .strip_prefix("ok\n")
            .with_context(|| format!("Teal attachment rejected: {reply:?}"))?;
        let resume = (!handle.is_empty()).then(|| handle.parse()).transpose()?;
        let (reader, writer, stop) = stream::split(send, recv);
        Ok(Transport {
            input: Box::new(writer),
            output: Box::new(reader),
            process: Process::native(Channel {
                resume,
                _stop: stop,
                _peer: peer.clone(),
                connection: conn.clone(),
                _timer: super::timer::Resolution::acquire(),
            }),
        })
    })
    .await
    .context("Teal attachment timed out")?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::attachment::{self, AttachProgress, OwnerRequest, PtyId, ViewerRequest};
    use crate::remote::quic::{Authorizer, Listener, Store};
    use crate::session::{Session, SessionEvent, SessionEvents};
    use std::sync::mpsc;

    #[test]
    fn panes_share_a_connection_and_detach_independently() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let host = Store::at(dir.path().join("host"))?;
        let host_identity = host.identity()?;
        let viewer = Store::at(dir.path().join("client"))?;
        let viewer_identity = viewer.identity()?;
        let allowed = Authorizer::default();
        allowed.authorize(viewer_identity.cert.clone());
        let (sender, events) = mpsc::channel();
        let listener = Listener::bind(
            "127.0.0.1:0".parse()?,
            SessionEvents::Headless {
                sender: sender.clone(),
                id: None,
            },
            &host_identity,
            allowed,
        )?;
        let address = listener.address()?.to_string();
        let client = Client::new(&address, viewer_identity, host_identity.cert.clone());
        let peer = client.peer.clone();
        let next = || -> Result<_> {
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            loop {
                if let SessionEvent::Attachment(request) = events
                    .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))?
                {
                    return Ok(request);
                }
            }
        };
        let spawn = || {
            let command = if cfg!(windows) {
                vec!["cmd.exe".into(), "/d".into(), "/q".into()]
            } else {
                vec!["/bin/sh".into()]
            };
            Session::spawn_headless(80, 24, sender.clone(), &Default::default(), Some(&command))
        };
        let connect = |session: &mut Session, id, selection: Selection| -> Result<_> {
            let expected = owner::command(&selection);
            let mut config = crate::config::Config::default();
            config.colors.background = crate::terminal::color::RGB::new(240, 245, id as u8);
            config.colors.selection_background =
                Some(crate::terminal::color::TerminalColor::CellForeground);
            let mut expected_state = attachment::state::State::new((122, 38, 9, 17), &config);
            expected_state.resumable = true;
            let handle = attachment::Resume {
                id: PtyId(id),
                generation: 42,
            };
            let (transport, ticket, target) = std::thread::scope(|scope| -> Result<_> {
                let frame = expected_state.frame()?;
                let client = &client;
                let task = scope.spawn(move || client.attach(selection, &frame));
                let (progress, state, ticket) = loop {
                    match next()? {
                        OwnerRequest::Attach {
                            ticket,
                            progress,
                            selection,
                            state,
                            ..
                        } => {
                            assert_eq!(owner::command(&selection), expected);
                            assert_eq!(state, expected_state);
                            break (progress, state, ticket.unwrap());
                        }
                        OwnerRequest::Detach { id: PtyId(1), .. } => continue,
                        _ => anyhow::bail!("expected attach"),
                    }
                };
                let attached = session.deliver_attachment(
                    Some(&state),
                    |ready| {
                        progress
                            .send(AttachProgress::Ready(ready, Some(handle)))
                            .unwrap()
                    },
                    Ok,
                )?;
                let target = attached.viewer.clone();
                progress
                    .send(AttachProgress::Done(Ok((PtyId(id), attached))))
                    .unwrap();
                Ok((task.join().unwrap()?, ticket, target))
            })?;
            let viewer = crate::remote::Connection::handshake(transport, Duration::from_secs(5))?;
            assert_eq!(viewer.process.resume(), Some(handle));
            let replica = attachment::ViewerTerminal::restore_ready(&viewer.snapshot)?;
            let terminal = replica.terminal();
            assert_eq!(session.drag_registered(), terminal.drag_source.registered());
            assert_eq!((terminal.cols, terminal.rows), (122, 38));
            assert_eq!(
                terminal.colors.background.default,
                Some(config.colors.background)
            );
            assert_eq!(
                terminal.colors.selection_background.default,
                config.colors.selection_background
            );
            assert_eq!((terminal.width_px, terminal.height_px), (122 * 9, 38 * 17));
            Ok((viewer, ticket, target))
        };
        let mut one = spawn()?;
        let mut two = spawn()?;
        let first = connect(&mut one, 1, Selection::NewIfBusy)?;
        let connection = || {
            peer.connection
                .blocking_lock()
                .as_ref()
                .unwrap()
                .stable_id()
        };
        let original = connection();
        two.feed_output(b"\x1b]72;t=o:x=1:i=4\x1b\\");
        let (mut second, expected_ticket, target) = connect(&mut two, 2, Selection::NewIfBusy)?;
        assert_eq!(original, connection());
        drop(first);
        let OwnerRequest::Detach {
            id: PtyId(1),
            viewer,
        } = next()?
        else {
            anyhow::bail!("expected first pane to detach")
        };
        one.detach_viewer(&viewer);
        // Both halves of the first attachment report detach. The second
        // notification can race any subsequent operation on the other pane.
        let next = || loop {
            match next()? {
                OwnerRequest::Detach { id: PtyId(1), .. } => continue,
                request => break anyhow::Ok(request),
            }
        };
        let bytes = b"\x00\xffhello";
        std::io::Write::write_all(&mut second.input, bytes)?;
        let OwnerRequest::Control {
            id: PtyId(2),
            request: ViewerRequest::Input(input),
            reply,
            ..
        } = next()?
        else {
            anyhow::bail!("expected input on second stream")
        };
        assert_eq!(&*input, bytes);
        reply.send(Ok(None)).unwrap();
        assert!(!one.has_viewer());
        let source = dir.path().join("drop file.bin");
        std::fs::write(&source, bytes)?;
        let mut uploader = second.updates.uploader(&second.process, "unused").unwrap();
        uploader.start(
            &[source],
            Some(crate::terminal::kitty::dnd::MoveEvent {
                cell_x: 1,
                cell_y: 2,
                pixel_x: 9,
                pixel_y: 34,
                operations: crate::terminal::kitty::dnd::Operations {
                    copy: true,
                    ..Default::default()
                },
            }),
        )?;
        let OwnerRequest::Transfer {
            ticket,
            reply: permit,
        } = next()?
        else {
            anyhow::bail!("expected transfer on independent stream")
        };
        assert_eq!(ticket, expected_ticket);
        // Hold the upload handshake open while input uses the original stream.
        let sequence = [b"typing".as_slice(), &[b'x'; 4096], b"\x03", b"next"];
        for bytes in sequence {
            std::io::Write::write_all(&mut second.input, bytes)?;
        }
        for expected in sequence {
            let OwnerRequest::Control {
                id: PtyId(2),
                request: ViewerRequest::Input(input),
                reply,
                ..
            } = next()?
            else {
                anyhow::bail!("upload blocked terminal input")
            };
            assert_eq!(input.as_ref(), expected);
            reply.send(Ok(None)).unwrap();
        }
        permit
            .send(Some((PtyId(2), target, two.file_store())))
            .unwrap();
        let OwnerRequest::Control {
            id: PtyId(2),
            viewer,
            request: ViewerRequest::Files(batch),
            reply,
        } = next()?
        else {
            anyhow::bail!("expected a file drop on the second stream")
        };
        let staged = batch.paths[0].clone();
        two.apply_viewer_request(&viewer, ViewerRequest::Files(batch))?;
        reply.send(Ok(None)).unwrap();
        assert_eq!(std::fs::read(&staged)?, bytes);
        // Export the same file back through a separate stream. Only the
        // source PTY knows the staged path.
        let held = Arc::new(());
        let (send, receive) = mpsc::channel();
        let position = crate::terminal::kitty::dnd::MoveEvent {
            cell_x: 1,
            cell_y: 2,
            pixel_x: 9,
            pixel_y: 34,
            operations: Default::default(),
        };
        uploader.download(
            position,
            Arc::downgrade(&held),
            Box::new(move |offer, batch| {
                send.send((offer, batch)).unwrap();
                crate::drag::Outcome::confirmed(crate::terminal::kitty::dnd::Operation::Copy, 0)
            }),
        )?;
        let OwnerRequest::Transfer { ticket, reply } = next()? else {
            anyhow::bail!("expected download handshake")
        };
        assert_eq!(ticket, expected_ticket);
        reply
            .send(Some((PtyId(2), viewer, two.file_store())))
            .unwrap();
        let OwnerRequest::Drag {
            viewer,
            position,
            reply,
            ..
        } = next()?
        else {
            anyhow::bail!("expected source gesture")
        };
        reply
            .send(two.start_viewer_source(&viewer, position))
            .unwrap();
        let uri = crate::input::clipboard::file_uris(&[staged]);
        let payload = data_encoding::BASE64_NOPAD.encode(uri.as_bytes());
        two.feed_output(format!("\x1b]72;t=o:o=1;text/uri-list\x1b\\\x1b]72;t=p;{payload}\x1b\\\x1b]72;t=p\x1b\\\x1b]72;t=P:x=-1\x1b\\").as_bytes());
        let (offer, batch) = receive.recv_timeout(Duration::from_secs(5))?;
        let batch = batch.unwrap();
        assert_eq!(std::fs::read(&batch.paths[0])?, bytes);
        assert_ne!(offer.items[0].data, uri.as_bytes());
        assert_eq!(crate::drag::paths(&offer.items[0].data)?, batch.paths);
        assert_eq!(original, connection());
        let (resumed, _, _) = connect(
            &mut one,
            1,
            Selection::Resume(attachment::Resume {
                id: PtyId(1),
                generation: 42,
            }),
        )?;
        assert!(one.has_viewer());
        let (sender, signals) = mpsc::channel();
        let config = crate::config::Config::default();
        let mut replica = Session::from_remote(
            resumed,
            "demo",
            &config,
            crate::session::Theme::from_config(&config),
            SessionEvents::Headless { sender, id: None },
        )?;
        assert!(replica.disconnected().is_none());
        drop(uploader);
        drop(listener);
        while !matches!(
            signals.recv_timeout(Duration::from_secs(5))?,
            SessionEvent::Closed
        ) {}
        assert!(replica.try_wait()?.is_none());
        assert_eq!(replica.begin_reconnect(false).unwrap().id, PtyId(1));
        assert!(replica.begin_reconnect(false).is_none());
        assert!(replica.begin_reconnect(true).is_some());
        replica.end_disconnected_viewer();
        assert!(replica.try_wait()?.is_some());
        while !matches!(next()?, OwnerRequest::Detach { id: PtyId(2), .. }) {}
        Ok(())
    }
}
