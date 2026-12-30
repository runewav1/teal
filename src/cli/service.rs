//! Lifecycle commands for the local headless PTY owner.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::ops::Bound::{Excluded, Unbounded};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};

#[cfg(unix)]
use crate::attachment::Selection;
use crate::attachment::{PtyId, SessionName};
use crate::config::Config;
use crate::control::{self, Server};
use crate::session::{ServicePaneEvent, Session, SessionEvent, SessionEvents};

const READY: &str = "ready\n";
mod sessions;
use sessions::{Pane, Panes};

struct QuicBinding {
    listener: crate::remote::quic::Listener,
    service: sshake::Service,
}

fn bootstrap_quic(
    binding: &mut Option<QuicBinding>,
    address: std::net::SocketAddr,
    token: &str,
    events: SessionEvents,
    store: &crate::remote::quic::Store,
    lifetime: Option<Duration>,
) -> Result<String> {
    let response = if let Some(binding) = binding.as_ref() {
        crate::remote::quic::bootstrap::accept(&binding.service, token, lifetime)?
    } else {
        let service = sshake::Service::new(store.identity()?);
        let response = crate::remote::quic::bootstrap::accept(&service, token, lifetime)?;
        let listener = crate::remote::quic::Listener::bind(address, events, service.clone())?;
        *binding = Some(QuicBinding { listener, service });
        response
    };
    let binding = binding.as_ref().expect("QUIC binding exists");
    Ok(format!("{}\n{}", binding.listener.address()?, response))
}

pub(super) fn run(args: &[&str]) -> Result<u8> {
    match args {
        ["--run-child"] => run_owner(&[])?,
        ["edit"] => super::edit_sessions::run(None)?,
        ["__edit"] => super::edit_sessions::popup()?,
        ["__bootstrap"] => bootstrap_remote()?,
        ["__list"] => list_service()?,
        ["__sessions"] => print!("{}", describe_sessions()?),
        ["__rename"] => {
            let mut input = String::new();
            io::stdin()
                .lock()
                .take(control::MAX_REQUEST as u64 + 1)
                .read_to_string(&mut input)?;
            print!("{}", rename_sessions(&input)?);
        }
        ["__kill"] => kill_remote()?,
        ["__stop"] => {
            // An absent service is already stopped. Never bootstrap it here.
            control::request_service("stop")?;
        }
        #[cfg(unix)]
        [command @ ("__upload-v3" | "__download")] => {
            use crate::remote::transfer::Direction;
            let direction = if *command == "__upload-v3" {
                Direction::Upload
            } else {
                Direction::Download
            };
            let stream = crate::control::open_service_attachment(
                direction.command(),
                &[],
                crate::attachment::owner::ATTACH_TIMEOUT,
            )?
            .context("Teal service is not running")?;
            crate::attachment::unix::bridge(stream)?;
            return Ok(0);
        }
        #[cfg(unix)]
        ["bridge", "--v2"] => return bridge(Selection::Existing(None)),
        #[cfg(unix)]
        ["bridge", "--v2", "--id", id] => {
            return bridge(Selection::Existing(Some(id.parse()?)));
        }
        #[cfg(unix)]
        ["bridge", "--v2", "--new-if-busy"] => return bridge(Selection::NewIfBusy),
        #[cfg(unix)]
        ["bridge", "--v2", "--resume", handle] => {
            return bridge(Selection::Resume(handle.parse()?));
        }
        [] => bail!("usage: teal +service"),
        [command, ..] => bail!("unknown +service command `{command}`"),
    }
    Ok(0)
}

// Hidden SSH bootstrap entry point: reads the client's public identity from
// stdin and prints the bound QUIC address and server identity on stdout.
fn bootstrap_remote() -> Result<()> {
    let mut input = String::new();
    io::stdin().lock().take(4097).read_to_string(&mut input)?;
    ensure!(input.len() <= 4096, "bootstrap request is too large");
    let token = input.trim();
    ensure!(!token.is_empty(), "missing client identity");
    ensure!(
        token.starts_with("sshake1:") && !token.contains(['\r', '\n']),
        "unsupported bootstrap protocol"
    );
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
    let frame = crate::attachment::state::State::read(&mut io::stdin().lock())?.frame()?;
    // Only an absent endpoint permits startup. A rejected attach (e.g. an
    // unknown session name) must never start a second service or be replayed.
    let stream = match unix::connect(&selection, &frame)? {
        Some(stream) => stream,
        None => {
            if let Err(err) = start() {
                eprintln!("teal: {err:#}");
                return Ok(crate::remote::ssh::START_FAILED);
            }
            unix::connect(&selection, &frame)?.context("Teal service exited during startup")?
        }
    };
    unix::bridge(stream)?;
    Ok(0)
}

fn service_request(command: &str) -> Result<String> {
    control::request_service(command)?.context("Teal service is not running")
}

pub(super) fn describe_sessions() -> Result<String> {
    let mut output = String::new();
    pages("describe", |rows| {
        output.push_str(rows);
        ensure!(
            output.len() <= crate::remote::ssh::MAX_RESPONSE,
            "session list is too large"
        );
        Ok(())
    })?;
    Ok(output)
}

pub(super) fn rename_sessions(input: &str) -> Result<String> {
    let request = format!("rename\n{input}");
    ensure!(
        request.len() <= control::MAX_REQUEST,
        "too many renames in one edit"
    );
    service_request(&request)
}

fn list_service() -> Result<()> {
    pages("list", |rows| {
        print!("{rows}");
        Ok(())
    })
}

fn pages(command: &str, mut emit: impl FnMut(&str) -> Result<()>) -> Result<()> {
    let mut cursor = String::new();
    loop {
        let Some(page) = control::request_service(&format!("{command}\n{cursor}"))? else {
            return Ok(());
        };
        let (next, rows) = page.split_once('\n').context("invalid PTY list reply")?;
        emit(rows)?;
        if next.is_empty() {
            break;
        }
        cursor = next.to_owned();
    }
    Ok(())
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

pub(super) fn start() -> Result<String> {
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

pub(super) fn run_owner(addresses: &[std::net::SocketAddr]) -> Result<()> {
    let (sender, receiver) = mpsc::channel();
    let config = Config::load();
    // Wait for the first viewer's grid before starting a shell.
    let mut panes = Panes::new();
    let mut last_id = 0;
    let _server = match Server::start_service(SessionEvents::Headless {
        sender: sender.clone(),
        id: None,
    }) {
        Ok(startup) => startup,
        Err(error) => {
            println!("Teal service startup failed: {error:#}");
            return Err(error);
        }
    };
    let mut devices = if addresses.is_empty() {
        None
    } else {
        Some(crate::remote::device::Listener::bind(
            addresses,
            SessionEvents::Headless {
                sender: sender.clone(),
                id: None,
            },
        )?)
    };
    if let Some(listener) = &devices {
        for address in listener.addresses()? {
            eprintln!("Listening on {address} (TCP and UDP)");
        }
    }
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
                    if let Some(pane) = panes.get_mut(&id) {
                        pane.session.drain_headless();
                    }
                }
                ServicePaneEvent::Closed => {
                    close_pane(&mut panes, id);
                }
                ServicePaneEvent::Error(error) => eprintln!("teal: PTY {id}: {error}"),
            },
            SessionEvent::Attachment(request) => {
                use crate::attachment::{AttachProgress, OwnerRequest};
                match request {
                    OwnerRequest::Attach {
                        ticket,
                        selection,
                        state,
                        expires_at,
                        progress,
                    } => {
                        if Instant::now() >= expires_at {
                            continue;
                        }
                        let Some(grid) = state.grid else {
                            let _ = progress.send(AttachProgress::Done(Err(anyhow::anyhow!(
                                "missing client geometry"
                            ))));
                            continue;
                        };
                        reap_exited(&mut panes);
                        let result = sessions::resolve(&panes, selection).and_then(|existing| {
                            let id = match existing {
                                Some(id) => id,
                                None => new_pane(
                                    &mut panes,
                                    &sender,
                                    &config,
                                    &mut last_id,
                                    grid,
                                    &state,
                                )?,
                            };
                            let result = panes.get_mut(&id).unwrap().attach(
                                id,
                                existing.is_some(),
                                &state,
                                ticket,
                                &progress,
                            );
                            if result.is_err() && existing.is_none() {
                                close_pane(&mut panes, id);
                            }
                            result
                        });
                        if let Err(error) = result {
                            let _ = progress.send(AttachProgress::Done(Err(error)));
                        }
                    }
                    OwnerRequest::Transfer { ticket, reply } => {
                        let target = panes.iter().find_map(|(&id, pane)| {
                            let (key, viewer) = pane.transfer.as_ref()?;
                            (*key == ticket && pane.session.has_viewer())
                                .then(|| (id, viewer.clone(), pane.session.file_store()))
                        });
                        let _ = reply.send(target);
                    }
                    OwnerRequest::Drag {
                        id,
                        viewer,
                        position,
                        reply,
                    } => {
                        let request = panes
                            .get(&id)
                            .context("session closed")
                            .and_then(|pane| pane.session.start_viewer_source(&viewer, position));
                        let _ = reply.send(request);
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
                            .and_then(|pane| pane.control(&viewer, &request))
                            .map(|wait| wait.map(|wait| (wait, request)));
                        let _ = reply.send(result);
                    }
                    OwnerRequest::Detach { id, viewer } => {
                        if panes
                            .get_mut(&id)
                            .is_some_and(|pane| pane.discard_on_detach(&viewer))
                        {
                            close_pane(&mut panes, id);
                        }
                    }
                }
            }
            SessionEvent::Control(request) if request.expires_at > Instant::now() => {
                shutdowns.retain(|thread: &std::thread::JoinHandle<()>| !thread.is_finished());
                let stop = request.command == "stop";
                let stop = stop || (devices.is_some() && request.command == "device\nstop");
                let result = match request.command.as_str() {
                    "device\nstop" if devices.is_some() => Ok(String::new()),
                    "device\naddress" if devices.is_none() => Ok(String::new()),
                    "device\naddress" => Ok(serde_json::to_string(
                        &devices.as_ref().expect("listener exists").addresses()?,
                    )?),
                    "device\nclients" if devices.is_none() => Ok(String::new()),
                    command if command.starts_with("device\nlisten ") => (|| {
                        let addresses = command["device\nlisten ".len()..]
                            .split_ascii_whitespace()
                            .map(|address| {
                                address
                                    .parse::<std::net::SocketAddr>()
                                    .context("expected IP:PORT")
                            })
                            .collect::<Result<Vec<_>>>()?;
                        ensure!(!addresses.is_empty(), "missing listen address");
                        let events = SessionEvents::Headless {
                            sender: sender.clone(),
                            id: None,
                        };
                        if let Some(listener) = &mut devices {
                            listener.add(&addresses, events)?;
                        } else {
                            devices =
                                Some(crate::remote::device::Listener::bind(&addresses, events)?);
                        }
                        Ok(serde_json::to_string(
                            &devices.as_ref().expect("listener exists").addresses()?,
                        )?)
                    })(),
                    command if command.starts_with("device\n") => devices
                        .as_ref()
                        .context("device listener disabled")
                        .and_then(|listener| match &command[7..] {
                            "clients" => Ok(serde_json::to_string(&listener.devices()?)?),
                            other => listener.command(other),
                        }),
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
                        let lifetime = config
                            .app
                            .ssh_authorization_lifetime
                            .map(|d| Duration::from_millis(d.as_millis()));
                        bootstrap_quic(&mut quic, address, token, events, &store, lifetime)
                    })(),
                    "stop" => Ok(String::new()),
                    command if command.starts_with(crate::api::PREFIX) => (|| {
                        let query =
                            crate::api::Query::decode(&command[crate::api::PREFIX.len()..])?;
                        let owner = crate::api::private::Owner::new(
                            None,
                            false,
                            || {
                                panes
                                    .iter()
                                    .map(|(id, pane)| {
                                        crate::api::private::TerminalRef::new(
                                            format!("pty:{id}"),
                                            &pane.session,
                                            None,
                                            Some(pane.name.to_string()),
                                            None,
                                        )
                                    })
                                    .collect()
                            },
                            Vec::<String>::new,
                        );
                        query.resolve(&owner, &mut None)
                    })(),
                    _ => pane_command(&mut panes, &mut shutdowns, &request.command),
                };
                if request.reply.send(result).is_ok() && stop {
                    break;
                }
            }
            _ => {}
        }
    }
    drop(quic);
    drop(devices);
    close_all(&mut panes);
    for thread in shutdowns {
        let _ = thread.join();
    }
    Ok(())
}

fn close_pane(panes: &mut Panes, id: PtyId) {
    if let Some(pane) = panes.remove(&id) {
        pane.session.close_viewer();
    }
}

fn close_all(panes: &mut Panes) {
    for pane in panes.values() {
        pane.session.close_viewer();
    }
    panes.clear();
}

fn reap_exited(panes: &mut Panes) {
    panes.retain(|_, Pane { session, .. }| {
        if session.try_wait().is_ok_and(|status| status.is_some()) {
            session.close_viewer();
            false
        } else {
            true
        }
    });
}

fn new_pane(
    panes: &mut Panes,
    events: &mpsc::Sender<SessionEvent>,
    config: &Config,
    last_id: &mut usize,
    grid: crate::attachment::state::Grid,
    state: &crate::attachment::state::State,
) -> Result<PtyId> {
    let id = sessions::allocate(last_id, panes)?;
    let cwd = state
        .cwd
        .as_deref()
        .map(std::path::Path::new)
        .filter(|path| crate::terminal::pwd::is_spawnable_cwd(path));
    let session = Session::spawn_headless_with_id(
        grid,
        events.clone(),
        config,
        None,
        Some(id),
        Some(&state.theme),
        cwd,
    )?;
    panes.insert(id, Pane::new(id, session)?);
    Ok(id)
}

fn pane_command(
    panes: &mut Panes,
    shutdowns: &mut Vec<std::thread::JoinHandle<()>>,
    command: &str,
) -> Result<String> {
    reap_exited(panes);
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
        return Ok(String::new());
    }
    if let Some(name) = command.strip_prefix("kill\n") {
        let id = sessions::select(panes, Some(name.parse()?))?;
        close_pane(panes, id);
        return Ok(String::new());
    }
    if let Some(input) = command.strip_prefix("rename\n") {
        return Ok(sessions::rename(panes, input)?.to_string());
    }
    if let Some((kind @ ("list" | "describe"), cursor)) = command.split_once('\n') {
        let lower = if cursor.is_empty() {
            Unbounded
        } else {
            Excluded(cursor.parse::<PtyId>()?)
        };
        // Keep each reply under the private control protocol's frame limit.
        const PAGE_SIZE: usize = 40;
        let mut page = panes.range((lower, Unbounded)).peekable();
        let mut rows = String::new();
        let mut last = None;
        for (id, pane) in page.by_ref().take(PAGE_SIZE) {
            use std::fmt::Write as _;
            if kind == "describe" {
                let _ = writeln!(rows, "{}", pane.describe(*id));
            } else {
                let _ = writeln!(rows, "{}", pane.name);
            }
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

    #[test]
    fn unknown_service_commands_are_named() {
        assert_eq!(
            run(&["frobnicate"]).unwrap_err().to_string(),
            "unknown +service command `frobnicate`"
        );
    }

    #[test]
    fn bootstrap_authorizes_clients_and_reuses_the_listener() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let host = crate::remote::quic::Store::at(dir.path().join("host"))?;
        use crate::remote::quic::bootstrap;
        let first = sshake::Pending::new()?;
        let second = sshake::Pending::new()?;

        let (sender, _events) = mpsc::channel();
        let events = || SessionEvents::Headless {
            sender: sender.clone(),
            id: None,
        };
        let first_token = bootstrap::encode("pair", first.request());
        let second_token = bootstrap::encode("pair", second.request());
        let host_id = host.identity()?.peer().id();
        let mut binding = None;
        let response = bootstrap_quic(
            &mut binding,
            "127.0.0.1:0".parse()?,
            &first_token,
            events(),
            &host,
            Some(Duration::from_secs(600)),
        )?;
        let (address, server_token) = response
            .split_once('\n')
            .context("missing server identity")?;
        assert!(address.parse::<std::net::SocketAddr>().is_ok());
        let first = first.finish_over_ssh(&bootstrap::response(server_token)?.1)?;
        assert_eq!(first.server().id(), host_id);
        assert!(binding.as_ref().unwrap().service.is_authorized(first.id()));

        let again = bootstrap_quic(
            &mut binding,
            "127.0.0.1:0".parse()?,
            &second_token,
            events(),
            &host,
            Some(Duration::from_secs(600)),
        )?;
        let (again_address, again_token) =
            again.split_once('\n').context("missing server identity")?;
        assert_eq!(again_address, address);
        let second = second.finish_over_ssh(&bootstrap::response(again_token)?.1)?;
        assert_eq!(second.server().id(), host_id);
        assert!(binding.as_ref().unwrap().service.is_authorized(second.id()));
        Ok(())
    }
}
