//! Loopback only: an ephemeral SSH server, with no dependency on sshd or user keys.

use super::*;
use russh::{
    ChannelId,
    keys::{Algorithm, PrivateKey},
    server,
};
use std::sync::atomic::{AtomicUsize, Ordering};

struct Echo {
    key: russh::keys::PublicKey,
    bootstrap: bool,
    service: sshake::Service,
    address: std::net::SocketAddr,
    requests: Arc<AtomicUsize>,
}

impl server::Handler for Echo {
    type Error = russh::Error;

    async fn auth_publickey(
        &mut self,
        user: &str,
        key: server::VerifiedPublicKey<'_>,
    ) -> Result<server::Auth, Self::Error> {
        Ok(
            if user == "tester" && key.public_key.key_data() == self.key.key_data() {
                server::Auth::Accept
            } else {
                server::Auth::reject()
            },
        )
    }

    async fn channel_open_session(
        &mut self,
        _: russh::Channel<server::Msg>,
        reply: server::ChannelOpenHandle,
        _: &mut server::Session,
    ) -> Result<(), Self::Error> {
        reply.accept().await;
        Ok(())
    }

    async fn exec_request(
        &mut self,
        id: ChannelId,
        command: &[u8],
        session: &mut server::Session,
    ) -> Result<(), Self::Error> {
        session.channel_success(id)?;
        if command.windows(10).any(|part| part == b"__sessions") {
            session.extended_data(
                id,
                1,
                Bytes::from_static(b"Error: unknown service request\n"),
            )?;
            session.exit_status_request(id, 1)?;
            session.eof(id)?;
            session.close(id)?;
        } else if command == b"missing" {
            session.eof(id)?;
            session.exit_status_request(id, 127)?;
            session.close(id)?;
        } else if command
            .windows(b"__bootstrap".len())
            .any(|window| window == b"__bootstrap")
        {
            self.bootstrap = true;
            self.requests.fetch_add(1, Ordering::SeqCst);
        } else {
            session.data(id, Bytes::copy_from_slice(command))?;
        }
        Ok(())
    }

    async fn data(
        &mut self,
        id: ChannelId,
        data: &[u8],
        session: &mut server::Session,
    ) -> Result<(), Self::Error> {
        if self.bootstrap {
            let token = std::str::from_utf8(data).unwrap().trim();
            let reply = crate::remote::quic::bootstrap::accept(
                &self.service,
                token,
                Some(Duration::from_secs(600)),
            )
            .unwrap();
            session.data(id, Bytes::from(format!("{}\n{reply}\n", self.address)))?;
            session.eof(id)?;
            session.exit_status_request(id, 0)?;
            session.close(id)?;
        } else {
            session.data(id, Bytes::copy_from_slice(data))?;
        }
        Ok(())
    }
}

#[test]
fn verifies_host_and_shares_only_the_authenticated_connection() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let open_target = |target, command| super::open_target(target, command, Prompt::Terminal);
    let rt = runtime()?;
    let socket = rt.block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))?;
    let port = socket.local_addr()?.port();
    let target = || {
        let mut t = Target::resolve(
            "tester@127.0.0.1",
            dir.path(),
            ssh2_config::SshConfig::default(),
        )
        .unwrap();
        t.port = port;
        t.options.batch_mode = Some(true);
        t.options.identity_agent = Some("none".into());
        t
    };
    use crate::remote::{client as manager, quic};
    let host = quic::Store::at(dir.path().join("server"))?.identity()?;
    let service = sshake::Service::new(host);
    let (sender, _events) = std::sync::mpsc::channel();
    let listener = quic::Listener::bind(
        "127.0.0.1:0".parse()?,
        crate::session::SessionEvents::Headless { sender, id: None },
        service.clone(),
    )?;
    let address = listener.address()?;
    let requests = Arc::new(AtomicUsize::new(0));
    let counter = requests.clone();
    let make_echo = move |public| Echo {
        key: public,
        bootstrap: false,
        service: service.clone(),
        address,
        requests: counter.clone(),
    };
    let host_key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519)?;
    let identity = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519)?;
    let public = identity.public_key().clone();
    let known = format!(
        "[127.0.0.1]:{port} {}\n",
        host_key.public_key().to_openssh()?
    );
    let mut config = server::Config::default();
    config.keys = vec![host_key];
    config.auth_rejection_time = Duration::ZERO;
    config.auth_rejection_time_initial = Some(Duration::ZERO);
    let config = Arc::new(config);
    let connections = Arc::new(AtomicUsize::new(0));
    let count = connections.clone();
    let server = rt.spawn(async move {
        while let Ok((stream, _)) = socket.accept().await {
            count.fetch_add(1, Ordering::SeqCst);
            let config = config.clone();
            let handler = make_echo(public.clone());
            tokio::spawn(async move {
                if let Ok(session) = server::run_stream(config, stream, handler).await {
                    let _ = session.await;
                }
            });
        }
    });
    let path = target().known_hosts;
    std::fs::create_dir_all(path.parent().unwrap())?;
    identity.write_openssh_file(&target().keys[0], Default::default())?;
    assert!(open_target(target(), "unknown".into()).is_err());
    std::fs::write(&path, &known)?;
    let mut first = open_target(target(), "one".into())?;
    let mut second = open_target(target(), "two".into())?;
    let mut buf = [0; 3];
    first.output.read_exact(&mut buf)?;
    assert_eq!(&buf, b"one");
    drop(first);
    second.output.read_exact(&mut buf)?;
    assert_eq!(&buf, b"two");
    let slices = [io::IoSlice::new(b"\0"), io::IoSlice::new(b"\xff\x01")];
    assert_eq!(second.input.write_vectored(&slices)?, 3);
    second.output.read_exact(&mut buf)?;
    assert_eq!(buf, [0, 255, 1]);
    let mut missing = open_target(target(), "missing".into())?;
    assert_eq!(missing.output.read(&mut buf)?, 0);
    assert_eq!(
        missing.process.startup_error(Duration::ZERO)?,
        AttachError::MissingTeal
    );
    assert_eq!(connections.load(Ordering::SeqCst), 2);
    let management = crate::remote::ssh::Management {
        host: "demo",
        session: Some(Session::acquire(target())),
    };
    let error = management
        .request("__sessions", &[])
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("too old") && error.contains("ends all sessions"),
        "{error}"
    );
    drop(management);
    drop((missing, second));

    let connect = || -> Result<_> {
        Ok(manager::connect(
            Session::acquire(target()),
            Prompt::Terminal,
        )?)
    };
    let before = connections.load(Ordering::SeqCst);
    std::thread::scope(|scope| -> Result<()> {
        let tasks: Vec<_> = (0..8).map(|_| scope.spawn(connect)).collect();
        let first = connect()?;
        assert!(matches!(&*first, manager::Route::Native(_)));
        for task in tasks {
            assert!(Arc::ptr_eq(&first, &task.join().unwrap()?));
        }
        Ok(())
    })?;
    // No viewer or SSH channel survives the scope.
    assert!(matches!(&*connect()?, manager::Route::Native(_)));
    assert_eq!(connections.load(Ordering::SeqCst), before + 1);
    assert_eq!(requests.load(Ordering::SeqCst), 1);
    let route = connect()?;
    let manager::Route::Native(peer) = route.as_ref() else {
        anyhow::bail!("expected a live QUIC connection")
    };
    assert_eq!(
        rt.block_on(peer.renew_now(Arc::new(target())))?,
        Some(Duration::from_secs(600))
    );
    assert!(peer.alive());
    assert!(Arc::ptr_eq(&route, &connect()?));
    assert_eq!(requests.load(Ordering::SeqCst), 2);
    assert_eq!(connections.load(Ordering::SeqCst), before + 2);
    peer.close();
    assert!(!Arc::ptr_eq(&route, &connect()?));
    assert_eq!(requests.load(Ordering::SeqCst), 3);
    assert_eq!(connections.load(Ordering::SeqCst), before + 3);

    let other = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519)?;
    std::fs::write(
        path,
        format!("[127.0.0.1]:{port} {}\n", other.public_key().to_openssh()?),
    )?;
    assert!(open_target(target(), "changed".into()).is_err());
    server.abort();
    Ok(())
}

#[test]
fn parses_bootstrap_responses() -> Result<()> {
    let (address, server) = parse_bootstrap_response(b"0.0.0.0:4433\nteal1:server\n", "host")?;
    assert_eq!(address, "host:4433");
    assert_eq!(server, "teal1:server");

    let (address, server) = parse_bootstrap_response(b"127.0.0.1:4433\nteal1:server\n", "host")?;
    assert_eq!(address, "127.0.0.1:4433");
    assert_eq!(server, "teal1:server");

    let (address, _) = parse_bootstrap_response(b"[::]:4433\nteal1:server\n", "2001:db8::1")?;
    assert_eq!(address, "[2001:db8::1]:4433");

    assert!(parse_bootstrap_response(b"host:4433\n", "host").is_err());
    assert!(parse_bootstrap_response(b"127.0.0.1:4433\nteal1:server\nextra\n", "host").is_err());
    assert!(parse_bootstrap_response(b"not-an-address\nteal1:server\n", "host").is_err());
    Ok(())
}
