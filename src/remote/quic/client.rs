//! Share one authenticated connection across active panes at a destination.

use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use tokio::time::timeout;

use super::{
    SERVER_NAME,
    identity::{Cert, Store},
    stream, tls,
};
use crate::remote::{
    attachments::{Selection, owner},
    runtime,
    transport::{Process, Transport},
};

pub(crate) struct Channel {
    _stop: stream::Stop,
    _peer: Arc<Peer>,
}

struct Peer {
    address: String,
    pin: Cert,
    identity: Cert,
    connection: tokio::sync::Mutex<Option<quinn::Connection>>,
}

impl Peer {
    fn shared(address: &str, pin: Cert, identity: Cert) -> Arc<Self> {
        static POOL: Mutex<Vec<Weak<Peer>>> = Mutex::new(Vec::new());
        let mut pool = POOL
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        pool.retain(|p| p.strong_count() != 0);
        if let Some(peer) = pool
            .iter()
            .filter_map(Weak::upgrade)
            .find(|p| p.address == address && p.pin == pin && p.identity == identity)
        {
            return peer;
        }
        let peer = Arc::new(Self {
            address: address.into(),
            pin,
            identity,
            connection: tokio::sync::Mutex::new(None),
        });
        pool.push(Arc::downgrade(&peer));
        peer
    }

    async fn connect(&self, identity: super::identity::Identity) -> Result<quinn::Connection> {
        let mut slot = self.connection.lock().await;
        if let Some(conn) = slot.as_ref().filter(|c| c.close_reason().is_none()) {
            return Ok(conn.clone());
        }
        let config = tls::client(identity, &self.pin)?;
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
                tls::check_peer(&conn, std::slice::from_ref(&self.pin))?;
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

pub(crate) fn open(address: &str, selection: Selection) -> Result<Transport> {
    attach(&Store::local()?, address, selection)
}

fn attach(store: &Store, address: &str, selection: Selection) -> Result<Transport> {
    let identity = store.identity()?;
    let peer = Peer::shared(address, store.server(address)?, identity.cert.clone());
    runtime()?.block_on(async {
        let conn = timeout(Duration::from_secs(15), peer.connect(identity)).await??;
        timeout(owner::ATTACH_TIMEOUT, async {
            let (mut send, mut recv) = conn.open_bi().await?;
            let command = owner::command(&selection);
            send.write_all(&(command.len() as u32).to_le_bytes())
                .await?;
            send.write_all(command.as_bytes()).await?;
            let reply = stream::frame(&mut recv, 4096).await?;
            ensure!(reply == "ok\n", "Teal attachment rejected: {reply:?}");
            let (reader, writer, stop) = stream::split(send, recv);
            Ok(Transport {
                input: Box::new(writer),
                output: Box::new(reader),
                process: Process::native(Channel {
                    _stop: stop,
                    _peer: peer,
                }),
            })
        })
        .await
        .context("Teal attachment timed out")?
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::attachment::{self, AttachProgress, OwnerRequest, PtyId, ViewerRequest};
    use crate::remote::quic::Listener;
    use crate::session::{Session, SessionEvent, SessionEvents};
    use std::sync::mpsc;

    #[test]
    fn panes_share_a_connection_and_detach_independently() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let host = Store::at(dir.path().join("host"))?;
        let client = Store::at(dir.path().join("client"))?;
        let fingerprint = host.authorize(&client.public()?)?;
        let (sender, events) = mpsc::channel();
        let listener = Listener::bind(
            "127.0.0.1:0".parse()?,
            SessionEvents::Headless {
                sender: sender.clone(),
                id: None,
            },
            &host,
        )?;
        assert!(host.revoke(&fingerprint).is_err());
        let address = listener.address()?.to_string();
        client.trust(&address, &host.public()?)?;
        let peer = Peer::shared(&address, client.server(&address)?, client.identity()?.cert);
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
            let transport = std::thread::scope(|scope| -> Result<_> {
                let task = scope.spawn(|| attach(&client, &address, selection));
                let progress = loop {
                    match next()? {
                        OwnerRequest::Attach {
                            progress,
                            selection,
                            ..
                        } => {
                            assert_eq!(owner::command(&selection), expected);
                            break progress;
                        }
                        OwnerRequest::Detach { id: PtyId(1), .. } => continue,
                        _ => anyhow::bail!("expected attach"),
                    }
                };
                let attached = session.attach_with_ready(|ready| {
                    progress.send(AttachProgress::Ready(ready)).unwrap()
                })?;
                progress
                    .send(AttachProgress::Done(Ok((PtyId(id), attached))))
                    .unwrap();
                task.join().unwrap()
            })?;
            let viewer = crate::remote::Connection::handshake(transport, Duration::from_secs(5))?;
            attachment::ViewerTerminal::restore_ready(&viewer.snapshot)?;
            Ok(viewer)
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
        let mut second = connect(&mut two, 2, Selection::NewIfBusy)?;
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
        let bytes = b"\x00\xffhello";
        std::io::Write::write_all(&mut second.input, bytes)?;
        loop {
            match next()? {
                OwnerRequest::Detach { id: PtyId(1), .. } => continue,
                OwnerRequest::Control {
                    id: PtyId(2),
                    request: ViewerRequest::Input(input),
                    reply,
                    ..
                } => {
                    assert_eq!(&*input, bytes);
                    reply.send(Ok(None)).unwrap();
                    break;
                }
                _ => anyhow::bail!("expected input on second stream"),
            }
        }
        assert!(!one.has_viewer());
        let _resumed = connect(&mut one, 1, Selection::Existing(Some("first".parse()?)))?;
        assert!(one.has_viewer());
        drop(listener);
        host.revoke(&fingerprint)?;
        while !matches!(next()?, OwnerRequest::Detach { id: PtyId(2), .. }) {}
        Ok(())
    }
}
