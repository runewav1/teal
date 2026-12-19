//! Lifecycle commands for the local headless PTY owner.

use std::collections::BTreeMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::ops::Bound::{Excluded, Unbounded};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};

use crate::attachment::{PtyId, Selection, SessionName};
use crate::config::Config;
use crate::control::{self, Server};
use crate::session::{ServicePaneEvent, Session, SessionEvent, SessionEvents};

const READY: &str = "ready\n";
mod sessions;
use sessions::Sessions;

struct QuicBinding {
    listener: crate::remote::quic::Listener,
    authorizer: crate::remote::quic::Authorizer,
    _lock: Option<std::fs::File>,
}

fn bootstrap_quic(
    binding: &mut Option<QuicBinding>,
    address: std::net::SocketAddr,
    token: &str,
    events: SessionEvents,
    store: &crate::remote::quic::Store,
) -> Result<String> {
    let cert = crate::remote::quic::identity::decode(token)?;
    let identity = store.identity()?;
    if let Some(binding) = binding.as_ref() {
        binding.authorizer.authorize(cert);
    } else {
        let authorizer = crate::remote::quic::Authorizer::default();
        authorizer.authorize(cert);
        let listener =
            crate::remote::quic::Listener::bind(address, events, &identity, authorizer.clone())?;
        *binding = Some(QuicBinding {
            listener,
            authorizer,
            _lock: None,
        });
    }
    let binding = binding.as_ref().expect("QUIC binding exists");
    Ok(format!(
        "{}\n{}",
        binding.listener.address()?,
        identity.token()
    ))
}

pub(super) fn run(args: &[String]) -> Result<u8> {
    use crate::remote::quic::Store;
    match super::args::command_args(args).as_slice() {
        ["identity"] => println!("{}", Store::local()?.public()?),
        ["authorize", token] => println!("{}", Store::local()?.authorize(token)?),
        ["authorized"] => {
            for id in Store::local()?.authorized()? {
                println!("{id}");
            }
        }
        ["revoke", id] => Store::local()?.revoke(id)?,
        ["trust", address, token] => Store::local()?.trust(address, token)?,
        ["untrust", address] => Store::local()?.untrust(address)?,
        ["listen", address] => {
            let address: std::net::SocketAddr = address.parse().context("expected IP:PORT")?;
            let store = Store::local()?;
            anyhow::ensure!(
                !store.authorized()?.is_empty(),
                "authorize at least one client before listening"
            );
            start()?;
            println!("{}", service_request(&format!("listen\n{address}"))?);
        }
        ["unlisten"] => {
            service_request("unlisten")?;
        }
        ["start"] => println!("{}", start()?),
        ["status"] => match control::request_service("status")? {
            Some(status) => println!("{status}"),
            None => {
                println!("Teal service is not running");
                return Ok(1);
            }
        },
        ["stop"] => {
            control::request_service("stop")?.context("Teal service is not running")?;
        }
        ["new"] => println!("{}", service_request("new")?),
        ["list"] => list_service(true)?,
        ["kill", "*"] => {
            service_request("kill-all")?;
        }
        ["kill", "--", name] => {
            let name: SessionName = name.parse()?;
            service_request(&format!("kill\n{name}"))?;
        }
        ["kill", name] if !name.starts_with('-') => {
            let name: SessionName = name.parse()?;
            service_request(&format!("kill\n{name}"))?;
        }
        ["--run-child"] => run_child()?,
        ["__bootstrap"] => bootstrap_remote()?,
        ["__list"] => list_service(false)?,
        ["__kill"] => kill_remote()?,
        #[cfg(unix)]
        ["bridge"] => return bridge(Selection::Existing(None)),
        #[cfg(unix)]
        ["bridge", "--id", id] => {
            return bridge(Selection::Existing(Some(id.parse()?)));
        }
        #[cfg(unix)]
        ["bridge", "--new-if-busy"] => return bridge(Selection::NewIfBusy),
        ["connect", host] => return connect(host, None),
        ["connect", host, "--id", id] => return connect(host, Some(id.parse()?)),
        [] => bail!("usage: teal +service COMMAND (see teal +service --help)"),
        [command, ..] => match usage(command) {
            Some(usage) => bail!("usage: {usage}"),
            None => bail!("unknown +service command `{command}` (see teal +service --help)"),
        },
    }
    Ok(0)
}

fn usage(command: &str) -> Option<&'static str> {
    Some(match command {
        "identity" => "teal +service identity",
        "authorize" => "teal +service authorize CLIENT_IDENTITY",
        "authorized" => "teal +service authorized",
        "revoke" => "teal +service revoke FINGERPRINT",
        "trust" => "teal +service trust HOST:PORT SERVER_IDENTITY",
        "untrust" => "teal +service untrust HOST:PORT",
        "listen" => "teal +service listen IP:PORT",
        "unlisten" => "teal +service unlisten",
        "start" => "teal +service start",
        "status" => "teal +service status",
        "stop" => "teal +service stop",
        "new" => "teal +service new",
        "list" => "teal +service list",
        "kill" => "teal +service kill NAME | *",
        "connect" => "teal +service connect HOST [--id NAME]",
        #[cfg(unix)]
        "bridge" => "teal +service bridge [--id NAME | --new-if-busy]",
        "--run-child" => "teal +service --run-child",
        _ => return None,
    })
}

// Hidden SSH bootstrap entry point: reads the client's public identity from
// stdin and prints the bound QUIC address and server identity on stdout.
fn bootstrap_remote() -> Result<()> {
    let mut input = String::new();
    io::stdin().lock().take(4097).read_to_string(&mut input)?;
    ensure!(input.len() <= 4096, "bootstrap request is too large");
    let token = input.trim();
    ensure!(!token.is_empty(), "missing client identity");
    crate::remote::quic::identity::decode(token)?;
    let _ = start()?;
    let reply = service_request(&format!(
        "quic-bootstrap\n{}\n{token}",
        bootstrap_bind_address()
    ))?;
    println!("{reply}");
    Ok(())
}

fn bootstrap_bind_address() -> std::net::SocketAddr {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

    // Bind on the same address family the SSH connection arrived over.
    let ipv6 = std::env::var("SSH_CONNECTION")
        .ok()
        .and_then(|value| {
            value
                .split_whitespace()
                .nth(2)
                .and_then(|value| value.parse::<IpAddr>().ok())
        })
        .is_some_and(|ip| ip.is_ipv6());
    if ipv6 {
        SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0)
    } else {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0)
    }
}

fn kill_remote() -> Result<()> {
    let mut input = String::new();
    io::stdin().lock().take(258).read_to_string(&mut input)?;
    ensure!(input.len() <= 257, "session target is too long");
    let target = input.trim_end_matches(['\r', '\n']);
    ensure!(!target.is_empty(), "missing session target");
    if target == "*" {
        service_request("kill-all")?;
    } else {
        let name: SessionName = target.parse()?;
        service_request(&format!("kill\n{name}"))?;
    }
    Ok(())
}

#[cfg(unix)]
fn bridge(selection: Selection) -> Result<u8> {
    use crate::remote::attachments::unix;
    // Only an absent endpoint permits startup. A rejected attach (e.g. an
    // unknown session name) must never start a second service or be replayed.
    let stream = match unix::connect(&selection)? {
        Some(stream) => stream,
        None => {
            if let Err(err) = start() {
                eprintln!("teal: {err:#}");
                return Ok(crate::remote::ssh::START_FAILED);
            }
            unix::connect(&selection)?.context("Teal service exited during startup")?
        }
    };
    unix::bridge(stream)?;
    Ok(0)
}

fn service_request(command: &str) -> Result<String> {
    control::request_service(command)?.context("Teal service is not running")
}

fn list_service(require_running: bool) -> Result<()> {
    let mut cursor = String::new();
    loop {
        let page = match control::request_service(&format!("list\n{cursor}"))? {
            Some(page) => page,
            None if require_running => bail!("Teal service is not running"),
            None => return Ok(()),
        };
        let (next, rows) = page.split_once('\n').context("invalid PTY list reply")?;
        print!("{rows}");
        if next.is_empty() {
            break;
        }
        cursor = next.to_owned();
    }
    Ok(())
}

fn connect(host: &str, id: Option<SessionName>) -> Result<u8> {
    if Config::load().app.ssh_backend == crate::config::app::SshBackend::Embedded {
        return crate::remote::ssh::relay(host, Selection::Existing(id));
    }
    let mut ssh = crate::remote::ssh::command(host, Selection::Existing(id))?;
    // On Unix, replace the launcher so signals and exit status go directly to
    // OpenSSH, and terminating the viewer's child can't orphan a wrapper.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        Err(ssh.exec()).context("failed to launch system ssh")
    }
    #[cfg(not(unix))]
    {
        let status = ssh.status().context("failed to run system ssh")?;
        Ok(status
            .code()
            .and_then(|code| u8::try_from(code).ok())
            .unwrap_or(1))
    }
}

// The owner can be busy encoding another viewer's snapshot for longer
// than the control timeout. Only retry the read-only probe, and only start
// a new process when the endpoint is actually absent.
fn startup_status() -> Result<Option<String>> {
    control::request_service("status").or_else(|err| {
        if err
            .downcast_ref::<io::Error>()
            .is_some_and(|e| e.kind() == io::ErrorKind::TimedOut)
        {
            control::request_service("status")
        } else {
            Err(err)
        }
    })
}

fn start() -> Result<String> {
    if let Some(status) = startup_status()? {
        return Ok(status);
    }

    let mut command = Command::new(std::env::current_exe()?);
    command
        .args(["+service", "--run-child"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: setsid changes only the child's process session and is safe
        // to call between fork and exec.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use windows::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};
        use windows::Win32::System::Console::{
            GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
        };
        use windows::Win32::System::Threading::DETACHED_PROCESS;

        // Command supplies new stdio handles, but CreateProcess can also
        // inherit the launcher's original redirected handles. Don't keep a
        // caller's pipe open for the lifetime of the service.
        for slot in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
            // SAFETY: The handles are borrowed from this process; clearing
            // inheritability does not close them or change local IO.
            unsafe {
                if let Ok(handle) = GetStdHandle(slot)
                    && !handle.is_invalid()
                {
                    SetHandleInformation(handle, HANDLE_FLAG_INHERIT.0, Default::default())?;
                }
            }
        }
        command.creation_flags(DETACHED_PROCESS.0);
    }
    let mut child = command
        .spawn()
        .context("failed to launch the Teal service")?;
    let stdout = child.stdout.take().expect("service stdout is piped");
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let mut message = String::new();
        let result = BufReader::new(stdout)
            .take(4096)
            .read_line(&mut message)
            .map(|_| message);
        let _ = sender.send(result);
    });
    match receiver.recv_timeout(Duration::from_secs(10)) {
        Ok(Ok(message)) if message == READY => {
            Ok(format!("Teal service running (PID {})", child.id()))
        }
        outcome => {
            let _ = child.kill();
            let _ = child.wait();
            // A concurrent launcher may have claimed the same endpoint first.
            if let Some(status) = startup_status()? {
                Ok(status)
            } else {
                match outcome {
                    Ok(Ok(message)) if !message.is_empty() => bail!("{}", message.trim_end()),
                    _ => bail!("Teal service failed to report readiness: {outcome:?}"),
                }
            }
        }
    }
}

fn run_child() -> Result<()> {
    let (sender, receiver) = mpsc::channel();
    let config = Config::load();
    let mut panes = BTreeMap::new();
    let startup = (|| -> Result<_> {
        let server = Server::start_service(SessionEvents::Headless {
            sender: sender.clone(),
            id: None,
        })?;
        let mut sessions = Sessions::for_host()?;
        sessions.retain_live(|_| false)?;
        new_pane(&mut panes, &sender, &config, &mut sessions)?;
        Ok((server, sessions))
    })();
    let (_server, mut sessions) = match startup {
        Ok(startup) => startup,
        Err(error) => {
            println!("Teal service startup failed: {error:#}");
            return Err(error);
        }
    };
    {
        let mut stdout = io::stdout().lock();
        stdout.write_all(READY.as_bytes())?;
        stdout.flush()?;
    }
    let pid = std::process::id();
    let mut quic: Option<QuicBinding> = None;
    let mut shutdowns = Vec::new();
    for event in receiver {
        match event {
            SessionEvent::ServicePane(id, event) => match event {
                ServicePaneEvent::Wakeup => {
                    if let Some(session) = panes.get_mut(&id) {
                        session.drain_headless();
                    }
                }
                ServicePaneEvent::Closed => {
                    if close_pane(&mut panes, id) {
                        remove_inactive_names(&panes, &sessions);
                    }
                }
                ServicePaneEvent::Error(error) => eprintln!("teal: PTY {id}: {error}"),
            },
            SessionEvent::Attachment(request) => {
                use crate::attachment::{AttachProgress, OwnerRequest};
                match request {
                    OwnerRequest::Attach {
                        selection,
                        expires_at,
                        progress,
                    } => {
                        if Instant::now() >= expires_at {
                            continue;
                        }
                        reap_exited(&mut panes, &sessions);
                        let create = matches!(&selection, Selection::NewIfBusy)
                            && (panes.is_empty() || panes.values().any(Session::has_viewer));
                        let id = match selection {
                            Selection::Existing(name) => select_pane(&panes, &sessions, name),
                            Selection::NewIfBusy if create => {
                                new_pane(&mut panes, &sender, &config, &mut sessions)
                            }
                            // No attached viewer: resume the most recently
                            // allocated surviving session when no name was given.
                            Selection::NewIfBusy => Ok(*panes.last_key_value().unwrap().0),
                        };
                        let result = id.and_then(|id| {
                            let result = panes.get_mut(&id).unwrap().deliver_attachment(
                                |bytes| {
                                    let _ = progress.send(AttachProgress::Ready(bytes));
                                },
                                |attached| {
                                    let max = crate::attachment::MAX_SNAPSHOT;
                                    anyhow::ensure!(
                                        attached.ready_len <= max
                                            && attached.snapshot.len() - attached.ready_len <= max,
                                        "terminal snapshot exceeds attachment limits"
                                    );
                                    progress
                                        .send(AttachProgress::Done(Ok((id, attached))))
                                        .map_err(|_| {
                                            anyhow::anyhow!("attachment worker disconnected")
                                        })
                                },
                            );
                            if result.is_err() && create {
                                close_pane(&mut panes, id);
                                remove_inactive_names(&panes, &sessions);
                            }
                            result
                        });
                        if let Err(error) = result {
                            let _ = progress.send(AttachProgress::Done(Err(error)));
                        }
                    }
                    OwnerRequest::Control {
                        id,
                        viewer,
                        request,
                        reply,
                    } => {
                        let result = panes
                            .get_mut(&id)
                            .context("the remote PTY has exited")
                            .and_then(|session| session.try_viewer_request(&viewer, &request));
                        let _ = reply.send(result);
                    }
                    OwnerRequest::Detach { id, viewer } => {
                        if let Some(session) = panes.get_mut(&id) {
                            session.detach_viewer(&viewer);
                        }
                    }
                }
            }
            SessionEvent::Control(request) if request.expires_at > Instant::now() => {
                shutdowns.retain(|thread: &std::thread::JoinHandle<()>| !thread.is_finished());
                let stop = request.command == "stop";
                let result = match request.command.as_str() {
                    "status" => (|| {
                        let mut status = format!("Teal service running (PID {pid})");
                        if let Some(binding) = &quic {
                            status.push_str(&format!(
                                "; QUIC listening on {}",
                                binding.listener.address()?
                            ));
                        }
                        Ok(status)
                    })(),
                    "unlisten" => {
                        quic = None;
                        Ok(String::new())
                    }
                    command if command.starts_with("listen\n") => (|| {
                        anyhow::ensure!(
                            quic.is_none(),
                            "already listening; run `teal +service unlisten` first"
                        );
                        let events = SessionEvents::Headless {
                            sender: sender.clone(),
                            id: None,
                        };
                        let store = crate::remote::quic::Store::local()?;
                        let lock = store.lock_clients()?;
                        let authorizer = crate::remote::quic::Authorizer::new(store.clients()?);
                        let listener = crate::remote::quic::Listener::bind(
                            command[7..].parse()?,
                            events,
                            &store.identity()?,
                            authorizer.clone(),
                        )?;
                        let message = format!("QUIC listening on {}", listener.address()?);
                        quic = Some(QuicBinding {
                            listener,
                            authorizer,
                            _lock: Some(lock),
                        });
                        Ok(message)
                    })(),
                    // Internal bootstrap over SSH: "<address>\n<client identity>".
                    // Returns "<bound address>\n<server identity>".
                    command if command.starts_with("quic-bootstrap\n") => (|| {
                        let mut lines = command.splitn(3, '\n');
                        let _ = lines.next();
                        let address: std::net::SocketAddr = lines
                            .next()
                            .context("missing bind address")?
                            .parse()
                            .context("expected IP:PORT")?;
                        let token = lines.next().context("missing client identity")?;
                        let events = SessionEvents::Headless {
                            sender: sender.clone(),
                            id: None,
                        };
                        let store = crate::remote::quic::Store::local()?;
                        bootstrap_quic(&mut quic, address, token, events, &store)
                    })(),
                    "stop" => Ok(String::new()),
                    "new" => new_pane(&mut panes, &sender, &config, &mut sessions)
                        .map(|id| sessions.default_name(id)),
                    _ => pane_command(&mut panes, &sessions, &mut shutdowns, &request.command),
                };
                if request.reply.send(result).is_ok() && stop {
                    break;
                }
            }
            _ => {}
        }
    }
    drop(quic);
    close_all(&mut panes);
    for thread in shutdowns {
        let _ = thread.join();
    }
    sessions.retain_live(|_| false)?;
    Ok(())
}

fn close_pane(panes: &mut BTreeMap<PtyId, Session>, id: PtyId) -> bool {
    if let Some(session) = panes.remove(&id) {
        session.close_viewer();
        true
    } else {
        false
    }
}

fn close_all(panes: &mut BTreeMap<PtyId, Session>) {
    for session in panes.values() {
        session.close_viewer();
    }
    panes.clear();
}

fn remove_inactive_names(panes: &BTreeMap<PtyId, Session>, sessions: &Sessions) {
    if let Err(error) = sessions.retain_live(|id| panes.contains_key(&id)) {
        eprintln!("teal: could not remove exited session names: {error:#}");
    }
}

fn reap_exited(panes: &mut BTreeMap<PtyId, Session>, sessions: &Sessions) {
    let before = panes.len();
    panes.retain(|_, session| {
        if session.try_wait().is_ok_and(|status| status.is_some()) {
            session.close_viewer();
            false
        } else {
            true
        }
    });
    if panes.len() != before {
        remove_inactive_names(panes, sessions);
    }
}

fn new_pane(
    panes: &mut BTreeMap<PtyId, Session>,
    events: &mpsc::Sender<SessionEvent>,
    config: &Config,
    sessions: &mut Sessions,
) -> Result<PtyId> {
    let id = sessions.allocate()?;
    let session = Session::spawn_headless_with_id(80, 24, events.clone(), config, None, Some(id))
        .inspect_err(|_| remove_inactive_names(panes, sessions))?;
    panes.insert(id, session);
    Ok(id)
}

fn select_pane(
    panes: &BTreeMap<PtyId, Session>,
    sessions: &Sessions,
    name: Option<SessionName>,
) -> Result<PtyId> {
    if let Some(name) = name {
        let name = name.to_string();
        if let Some(id) = sessions.canonical_id(&name) {
            anyhow::ensure!(panes.contains_key(&id), "no running session named {name}");
            return Ok(id);
        }
        let text = sessions.read()?;
        let lines = sessions.lines(&text)?;
        let mut matches = panes
            .keys()
            .copied()
            .filter(|&id| sessions.name_at(&lines, id) == name);
        let id = matches
            .next()
            .with_context(|| format!("no running session named {name}"))?;
        anyhow::ensure!(
            matches.next().is_none(),
            "multiple running sessions named {name}"
        );
        return Ok(id);
    }
    match panes.len() {
        0 => bail!("the service has no running PTYs; run `teal +service new` on the target"),
        1 => Ok(*panes.first_key_value().unwrap().0),
        _ => bail!(
            "multiple PTYs are running; list them with `teal +service list` on the target and specify --id"
        ),
    }
}

fn pane_command(
    panes: &mut BTreeMap<PtyId, Session>,
    sessions: &Sessions,
    shutdowns: &mut Vec<std::thread::JoinHandle<()>>,
    command: &str,
) -> Result<String> {
    reap_exited(panes, sessions);
    if command == "kill-all" {
        let mut closing = std::mem::take(panes);
        // A child can take time to shut down. Don't hold the control queue
        // while a large batch of PTYs is being destroyed.
        if !closing.is_empty() {
            shutdowns.push(
                std::thread::Builder::new()
                    .name("teal-service-kill-all".into())
                    .spawn(move || close_all(&mut closing))
                    .context("could not start session teardown")?,
            );
        }
        remove_inactive_names(panes, sessions);
        return Ok(String::new());
    }
    if let Some(name) = command.strip_prefix("kill\n") {
        let id = select_pane(panes, sessions, Some(name.parse()?))?;
        close_pane(panes, id);
        remove_inactive_names(panes, sessions);
        return Ok(String::new());
    }
    if let Some(cursor) = command.strip_prefix("list\n") {
        let lower = if cursor.is_empty() {
            Unbounded
        } else {
            Excluded(cursor.parse::<PtyId>()?)
        };
        // Keep each reply under the private control protocol's frame limit.
        const PAGE_SIZE: usize = 48;
        let text = sessions.read()?;
        // If lines were deleted, list stable IDs until the file is repaired.
        let lines = sessions.lines(&text).unwrap_or_default();
        let mut page = panes.range((lower, Unbounded)).peekable();
        let mut rows = String::new();
        let mut last = None;
        for (id, _) in page.by_ref().take(PAGE_SIZE) {
            use std::fmt::Write as _;
            let _ = writeln!(rows, "{}", sessions.name_at(&lines, *id));
            last = Some(id);
        }
        let next = if page.peek().is_some() {
            last.unwrap().to_string()
        } else {
            String::new()
        };
        return Ok(format!("{next}\n{rows}"));
    }
    bail!("unknown service request")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(raw: &str) -> Vec<String> {
        raw.split_whitespace().map(str::to_owned).collect()
    }

    #[test]
    fn missing_arguments_report_subcommand_usage() {
        for (raw, expected) in [
            ("+service listen", "usage: teal +service listen IP:PORT"),
            (
                "+service authorize",
                "usage: teal +service authorize CLIENT_IDENTITY",
            ),
            (
                "+service trust host:1",
                "usage: teal +service trust HOST:PORT SERVER_IDENTITY",
            ),
            ("+service kill", "usage: teal +service kill NAME | *"),
        ] {
            assert_eq!(run(&words(raw)).unwrap_err().to_string(), expected);
        }
    }

    #[test]
    fn unknown_service_commands_are_named() {
        assert_eq!(
            run(&words("+service frobnicate")).unwrap_err().to_string(),
            "unknown +service command `frobnicate` (see teal +service --help)"
        );
    }

    #[test]
    fn listen_rejects_invalid_addresses_before_starting_service() {
        let error = run(&words("+service listen 4433")).unwrap_err();
        assert!(format!("{error:#}").contains("expected IP:PORT"));
    }

    #[test]
    fn bootstrap_authorizes_clients_and_reuses_the_listener() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let host = crate::remote::quic::Store::at(dir.path().join("host"))?;
        let first = crate::remote::quic::Store::at(dir.path().join("first"))?;
        let second = crate::remote::quic::Store::at(dir.path().join("second"))?;

        let (sender, _events) = mpsc::channel();
        let events = || SessionEvents::Headless {
            sender: sender.clone(),
            id: None,
        };
        let mut binding = None;
        let response = bootstrap_quic(
            &mut binding,
            "127.0.0.1:0".parse()?,
            &first.public()?,
            events(),
            &host,
        )?;
        let (address, server_token) = response
            .split_once('\n')
            .context("missing server identity")?;
        assert!(address.parse::<std::net::SocketAddr>().is_ok());
        assert_eq!(server_token, host.public()?);
        assert!(
            binding
                .as_ref()
                .expect("listener bound")
                .authorizer
                .contains(crate::remote::quic::identity::decode(&first.public()?)?.as_ref())
        );

        let again = bootstrap_quic(
            &mut binding,
            "127.0.0.1:0".parse()?,
            &second.public()?,
            events(),
            &host,
        )?;
        let (again_address, again_token) =
            again.split_once('\n').context("missing server identity")?;
        assert_eq!(again_address, address);
        assert_eq!(again_token, server_token);
        assert!(
            binding
                .as_ref()
                .expect("listener bound")
                .authorizer
                .contains(crate::remote::quic::identity::decode(&second.public()?)?.as_ref())
        );
        Ok(())
    }
}
