//! Share one authenticated connection across active panes at a destination.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::time::timeout;

use super::{
    SERVER_NAME, bootstrap, closed_error,
    handoff::{self, Links},
    stream, tls,
};
use crate::remote::{
    attachments::connection::AttachError,
    attachments::{Selection, owner},
    prompt::InteractionRequired,
    runtime, ssh,
    transport::{Process, Transport},
};

pub(crate) struct Channel {
    pub(crate) resume: Option<crate::attachment::Resume>,
    _stop: stream::Stop,
    peer: Arc<Peer>,
    _timer: super::timer::Resolution,
}

impl Channel {
    pub(crate) fn disconnected(&self) -> bool {
        self.peer.disconnected()
    }

    pub(crate) fn access_error(&self) -> Option<AttachError> {
        self.peer.access_error()
    }

    pub(crate) fn transfer(&self) -> crate::remote::transport::OpenTransfer {
        let peer = self.peer.clone();
        Arc::new(move |direction| runtime()?.block_on(open(&peer, direction.command(), &[])))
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
    pub(crate) fn new(address: &str, identity: sshake::Client) -> Self {
        Self {
            peer: Arc::new(Peer {
                address: address.into(),
                active: tokio::sync::RwLock::new(Active {
                    identity,
                    connection: None,
                }),
                links: Links::default(),
                _timer: super::timer::Resolution::acquire(),
            }),
        }
    }

    pub(crate) fn connect(&self) -> Result<Connected> {
        runtime()?
            .block_on(async { timeout(Duration::from_secs(15), self.peer.connect()).await? })?;
        Ok(Connected {
            peer: self.peer.clone(),
        })
    }

    #[cfg(test)]
    pub(crate) fn attach(&self, selection: Selection, state: &[u8]) -> Result<Transport> {
        self.connect()?.attach(selection, state)
    }

    #[cfg(test)]
    pub(crate) fn stats(&self) -> quinn::ConnectionStats {
        self.peer
            .active
            .blocking_read()
            .connection
            .as_ref()
            .expect("connected client")
            .stats()
    }
}

struct Peer {
    address: String,
    active: tokio::sync::RwLock<Active>,
    links: Links,
    _timer: super::timer::Resolution,
}

struct Active {
    identity: sshake::Client,
    connection: Option<quinn::Connection>,
}

impl Active {
    fn logout(&self) {
        self.identity.logout();
        if let Some(conn) = &self.connection {
            sshake::quic::logout(conn);
        }
    }
}

pub(crate) enum Renewal {
    Ssh(Arc<ssh::Target>),
    Device(Box<sshake::Client>),
}

impl Peer {
    fn disconnected(&self) -> bool {
        let Ok(active) = self.active.try_read() else {
            return false;
        };
        !active.identity.is_logged_out()
            && active
                .connection
                .as_ref()
                .is_none_or(|connection| connection.close_reason().is_some())
    }

    fn access_error(&self) -> Option<AttachError> {
        let active = self.active.try_read().ok()?;
        active.connection.as_ref().and_then(closed_error)
    }

    async fn renew(&self, target: &Renewal) -> Result<Option<Duration>> {
        let (replacement, lifetime) = match target {
            Renewal::Ssh(target) => self.prepare_ssh(target.clone()).await?,
            Renewal::Device(device) => {
                use crate::remote::device;
                let active = self.active.read().await;
                let next = device::login(&self.address, device, Some(&active.identity)).await?;
                (next, Some(device::LIFETIME))
            }
        };
        timeout(bootstrap::TRANSITION, self.replace(replacement)).await??;
        Ok(lifetime)
    }

    async fn prepare_ssh(
        &self,
        target: Arc<ssh::Target>,
    ) -> Result<(sshake::Client, Option<Duration>)> {
        let pending = self.active.read().await.identity.prepare()?;
        let token = bootstrap::encode("prepare", pending.request());
        let (address, response) = timeout(
            Duration::from_secs(90),
            ssh::Session::prepare_renewal(target, token),
        )
        .await??;
        anyhow::ensure!(address == self.address, "remote listener changed");
        let (lifetime, bytes) = bootstrap::response(&response)?;
        Ok((pending.finish_over_ssh(&bytes)?, lifetime))
    }

    fn alive(&self) -> bool {
        self.active.try_read().map_or(true, |slot| {
            slot.connection
                .as_ref()
                .is_some_and(|conn| conn.close_reason().is_none())
        })
    }

    async fn connect(&self) -> Result<()> {
        let mut slot = self.active.write().await;
        if slot.connection.is_none() {
            slot.connection = Some(self.dial(&slot.identity).await?);
        }
        Ok(())
    }

    async fn replace(&self, identity: sshake::Client) -> Result<()> {
        let next = self.dial(&identity).await?;
        let mut slot = self.active.write().await;
        anyhow::ensure!(!slot.identity.is_logged_out(), "login ended during renewal");
        let old = slot.connection.as_ref().context("no active connection")?;
        let (mut send, recv) = next.open_bi().await?;
        send.write_all(&handoff::binding(old)?).await?;
        handoff::migrate(old, &next, &self.links, (send, recv), None).await?;
        *slot = Active {
            identity,
            connection: Some(next),
        };
        Ok(())
    }

    async fn dial(&self, identity: &sshake::Client) -> Result<quinn::Connection> {
        let config = tls::client(identity)?;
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
                anyhow::ensure!(
                    sshake::quic::peer_id(&conn) == Some(identity.server().id()),
                    "service identity mismatch"
                );
                Ok::<_, anyhow::Error>(conn)
            };
            match timeout(Duration::from_secs(5), attempt).await {
                Ok(Ok(conn)) => return Ok(conn),
                Ok(Err(err)) => last = Some(err),
                Err(err) => last = Some(err.into()),
            }
        }
        Err(last.unwrap_or_else(|| anyhow::anyhow!("no addresses for Teal host")))
    }
}

pub(crate) struct Connected {
    peer: Arc<Peer>,
}

impl Connected {
    #[cfg(test)]
    pub(crate) async fn renew_now(&self, target: Arc<ssh::Target>) -> Result<Option<Duration>> {
        self.peer.renew(&Renewal::Ssh(target)).await
    }

    pub(crate) fn schedule_renewal(&self, target: Renewal, mut lifetime: Duration) -> Result<()> {
        let peer = Arc::downgrade(&self.peer);
        runtime()?.spawn(async move {
            loop {
                let margin = (lifetime / 4).min(Duration::from_secs(900));
                // Release the TPM signer promptly on disconnect or logout.
                let Some(active) = peer.upgrade() else { return };
                let Some(connection) = active.active.read().await.connection.clone() else {
                    return;
                };
                drop(active);
                tokio::select! {
                    _ = connection.closed() => return,
                    _ = tokio::time::sleep(lifetime - margin) => {}
                }
                drop(connection);
                let Some(peer) = peer.upgrade().filter(|p| p.alive()) else {
                    return;
                };
                let deadline = tokio::time::Instant::now() + margin;
                let mut retry = Duration::from_secs(5);
                loop {
                    match peer.renew(&target).await {
                        Ok(Some(next)) => {
                            lifetime = next;
                            break;
                        }
                        Ok(None) => return,
                        // A live terminal must never collect passwords or MFA answers.
                        Err(err) if err.is::<InteractionRequired>() => return,
                        Err(err)
                            if matches!(
                                err.root_cause().downcast_ref::<AttachError>(),
                                Some(AttachError::Authentication)
                            ) || err.downcast_ref::<AttachError>()
                                == Some(&AttachError::HostKey) =>
                        {
                            peer.active.read().await.logout();
                            return;
                        }
                        Err(_) => {
                            if !peer.alive() || tokio::time::Instant::now() + retry >= deadline {
                                return;
                            }
                            tokio::time::sleep(retry).await;
                            retry = (retry * 2).min(Duration::from_secs(60));
                        }
                    }
                }
            }
        });
        Ok(())
    }

    pub(crate) fn close(&self) {
        self.peer.active.blocking_read().logout();
    }

    pub(crate) fn alive(&self) -> bool {
        self.peer.alive()
    }

    pub(crate) fn check(&self) -> Result<()> {
        self.check_with_timeout(Duration::from_secs(5))
    }

    pub(crate) fn check_with_timeout(&self, limit: Duration) -> Result<()> {
        runtime()?.block_on(async {
            let active = self
                .peer
                .active
                .try_read()
                .context("connection is renewing")?;
            let conn = active.connection.clone().context("no active connection")?;
            drop(active);
            let conn = &conn;
            if let Some(error) = closed_error(conn) {
                return Err(error.into());
            }
            let result = timeout(limit, async {
                let (mut send, mut recv) = conn.open_bi().await?;
                send.write_all(b"\x05\0\0\0check").await?;
                send.finish()?;
                anyhow::ensure!(recv.read_to_end(2).await? == b"ok", "invalid service reply");
                anyhow::Ok(())
            })
            .await;
            if let Some(error) = closed_error(conn) {
                return Err(error.into());
            }
            result.map_err(|_| anyhow::anyhow!("Teal connection check timed out"))?
        })
    }

    pub(crate) fn attach(&self, selection: Selection, state: &[u8]) -> Result<Transport> {
        runtime()?.block_on(open(&self.peer, &owner::command(&selection), state))
    }
}

async fn open(peer: &Arc<Peer>, command: &str, state: &[u8]) -> Result<Transport> {
    use crate::remote::transfer::Direction;
    let active = peer.active.read().await;
    let conn = active.connection.as_ref().context("no active connection")?;
    if let Some(error) = closed_error(conn) {
        return Err(error.into());
    }
    let result = timeout(owner::ATTACH_TIMEOUT, async {
        let (mut send, mut recv) = conn.open_bi().await?;
        let transfer = Direction::parse(command);
        if transfer.is_some() {
            send.set_priority(stream::TRANSFER)?;
        }
        let mut request = Vec::with_capacity(4 + command.len() + state.len());
        request.extend((command.len() as u32).to_le_bytes());
        request.extend(command.as_bytes());
        request.extend(state);
        let upload = transfer == Some(Direction::Upload);
        let resume = if upload {
            None
        } else {
            send.write_all(&request).await?;
            let reply = stream::frame(&mut recv, 4096).await?;
            let handle = reply
                .strip_prefix("ok\n")
                .with_context(|| format!("Teal attachment rejected: {reply:?}"))?;
            (!handle.is_empty()).then(|| handle.parse()).transpose()?
        };
        let (reader, mut writer, stop) = stream::tracked(&peer.links, send, recv, None)?;
        if upload {
            // Flush the command alongside the viewer ticket and manifest.
            std::io::Write::write_all(&mut writer, &request)?;
        }
        Ok(Transport {
            input: Box::new(writer),
            output: Box::new(reader),
            process: Process::native(Channel {
                resume,
                _stop: stop,
                peer: peer.clone(),
                _timer: super::timer::Resolution::acquire(),
            }),
        })
    })
    .await;
    if let Some(error) = closed_error(conn) {
        return Err(error.into());
    }
    result.context("Teal attachment timed out")?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::attachment::{self, AttachProgress, OwnerRequest, PtyId, ViewerRequest};
    use crate::remote::quic::{Listener, Store};
    use crate::session::{Session, SessionEvent, SessionEvents};
    use std::collections::HashSet;
    use std::sync::mpsc;

    #[test]
    fn panes_share_a_connection_and_detach_independently() -> Result<()> {
        exercise_panes(false)
    }

    #[test]
    fn device_renewal_migrates_live_panes_and_transfers() -> Result<()> {
        exercise_panes(true)
    }

    #[test]
    fn suspended_device_closes_tracked_connection_with_actionable_error() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let host = Store::at(dir.path().join("host"))?;
        let service = sshake::Service::new(host.identity()?);
        let (sender, _events) = mpsc::channel();
        let sink = SessionEvents::Headless { sender, id: None };
        let address = "127.0.0.1:0".parse()?;
        let (tcp, listener) = crate::remote::device::bind_pair(address, sink, &service)?;
        let address = listener.address()?.to_string();
        let Renewal::Device(device) = crate::remote::device::test_login(&service, tcp)? else {
            anyhow::bail!("expected device renewal")
        };
        let credentials =
            runtime()?.block_on(crate::remote::device::login(&address, &device, None))?;
        let device_id = service.devices()?[0].id();
        let client = Client::new(&address, credentials);
        let connected = client.connect()?;
        let wait = || -> Result<()> {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while listener.connected_devices() != HashSet::from([device_id]) {
                anyhow::ensure!(
                    std::time::Instant::now() < deadline,
                    "device connection missing"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
            Ok(())
        };
        wait()?;
        assert!(service.suspend_device(device_id));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while connected.alive() {
            anyhow::ensure!(
                std::time::Instant::now() < deadline,
                "connection remained alive"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        while !listener.connected_devices().is_empty() {
            anyhow::ensure!(
                std::time::Instant::now() < deadline,
                "device connection remained tracked"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(client.peer.disconnected());
        assert_eq!(client.peer.access_error(), Some(AttachError::Suspended));
        let error = connected.check().unwrap_err();
        assert_eq!(
            error.downcast_ref::<AttachError>(),
            Some(&AttachError::Suspended)
        );
        Ok(())
    }

    fn exercise_panes(device_login: bool) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let host = Store::at(dir.path().join("host"))?;
        let host_identity = host.identity()?;
        let service = sshake::Service::new(host_identity);
        let (sender, events) = mpsc::channel();
        let address = "127.0.0.1:0".parse()?;
        let sink = SessionEvents::Headless {
            sender: sender.clone(),
            id: None,
        };
        let (tcp, listener) = if device_login {
            let (tcp, listener) = crate::remote::device::bind_pair(address, sink, &service)?;
            (Some(tcp), listener)
        } else {
            (None, Listener::bind(address, sink, service.clone())?)
        };
        let address = listener.address()?.to_string();
        let renewal = tcp
            .map(|tcp| crate::remote::device::test_login(&service, tcp))
            .transpose()?;
        let ssh_login = || -> Result<_> {
            let pending = sshake::Pending::new()?;
            let (_, response) =
                service.accept_over_ssh("owner", pending.request(), Duration::from_secs(300))?;
            Ok(pending.finish_over_ssh(&response)?)
        };
        let viewer_identity = match &renewal {
            Some(Renewal::Device(device)) => {
                runtime()?.block_on(crate::remote::device::login(&address, device, None))?
            }
            _ => ssh_login()?,
        };
        let client = Client::new(&address, viewer_identity);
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
        if device_login {
            let id = service.devices()?[0].id();
            assert_eq!(listener.connected_devices(), HashSet::from([id]));
        } else {
            assert!(listener.connected_devices().is_empty());
        }
        let connection = || {
            peer.active
                .blocking_read()
                .connection
                .as_ref()
                .unwrap()
                .stable_id()
        };
        let original = connection();
        two.feed_output(b"\x1b]72;t=o:x=1:i=4\x1b\\");
        let (mut second, expected_ticket, target) = connect(&mut two, 2, Selection::NewIfBusy)?;
        assert_eq!(original, connection());
        let rotate = || -> Result<()> {
            if let Some(renewal) = &renewal {
                runtime()?.block_on(peer.renew(renewal))?;
                return Ok(());
            }
            let pending = peer.active.blocking_read().identity.prepare()?;
            let response = service.prepare_over_ssh(
                "owner",
                pending.request(),
                Duration::from_secs(300),
                bootstrap::TRANSITION,
            )?;
            let replacement = pending.finish_over_ssh(&response)?;
            runtime()?.block_on(async {
                timeout(Duration::from_secs(5), peer.replace(replacement)).await?
            })
        };
        rotate()?;
        assert_ne!(original, connection());
        let original = connection();
        assert!(one.has_viewer() && two.has_viewer());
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
        // Rotate again with a live transfer and a detached sibling.
        rotate()?;
        assert_ne!(original, connection());
        let original = connection();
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
