//! Lifecycle commands for the local headless PTY owner.

use std::collections::BTreeMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::ops::Bound::{Excluded, Unbounded};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::attachment::{PtyId, Selection, SessionName};
use crate::config::Config;
use crate::control::{self, Server};
use crate::session::{ServicePaneEvent, Session, SessionEvent, SessionEvents};

const READY: &str = "ready\n";
mod sessions;
use sessions::Sessions;

pub(super) fn run(args: &[String]) -> Result<u8> {
    match super::args::command_args(args).as_slice() {
        ["start"] => start()?,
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
        ["list"] => list()?,
        ["--run-child"] => run_child()?,
        #[cfg(unix)]
        ["bridge"] => crate::attachment::unix::bridge(Selection::Existing(None))?,
        #[cfg(unix)]
        ["bridge", "--id", id] => {
            crate::attachment::unix::bridge(Selection::Existing(Some(id.parse()?)))?
        }
        #[cfg(unix)]
        ["bridge", "--new-if-busy"] => crate::attachment::unix::bridge(Selection::NewIfBusy)?,
        ["connect", host] => return connect(host, None),
        ["connect", host, "--id", id] => return connect(host, Some(id.parse()?)),
        _ => bail!("usage: teal +service <start|status|stop|new|list|connect HOST [--id NAME]>"),
    }
    Ok(0)
}

fn service_request(command: &str) -> Result<String> {
    control::request_service(command)?.context("Teal service is not running")
}

fn list() -> Result<()> {
    let mut cursor = String::new();
    loop {
        let page = service_request(&format!("list\n{cursor}"))?;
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
    let mut ssh = crate::attachment::ssh::command(host, Selection::Existing(id))?;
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

fn start() -> Result<()> {
    if let Some(status) = control::request_service("status")? {
        println!("{status}");
        return Ok(());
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
            println!("Teal service running (PID {})", child.id());
        }
        outcome => {
            let _ = child.kill();
            let _ = child.wait();
            // A concurrent launcher may have claimed the same endpoint first.
            if let Some(status) = control::request_service("status")? {
                println!("{status}");
            } else {
                match outcome {
                    Ok(Ok(message)) if !message.is_empty() => bail!("{}", message.trim_end()),
                    _ => bail!("Teal service failed to report readiness: {outcome:?}"),
                }
            }
        }
    }
    Ok(())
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
    for event in receiver {
        match event {
            SessionEvent::ServicePane(id, event) => match event {
                ServicePaneEvent::Wakeup => {
                    if let Some(session) = panes.get_mut(&id) {
                        session.drain_headless();
                    }
                }
                ServicePaneEvent::Closed => {
                    panes.remove(&id);
                }
                ServicePaneEvent::Error(error) => eprintln!("teal: PTY {id}: {error}"),
            },
            #[cfg(unix)]
            SessionEvent::Attachment(request) => {
                use crate::attachment::{AttachProgress, OwnerRequest};
                match request {
                    OwnerRequest::Attach {
                        selection,
                        progress,
                    } => {
                        let create = matches!(&selection, Selection::NewIfBusy)
                            && (panes.is_empty() || panes.values().any(Session::has_viewer));
                        let id = match selection {
                            Selection::Existing(name) => select_pane(&panes, &sessions, name),
                            Selection::NewIfBusy if create => {
                                new_pane(&mut panes, &sender, &config, &mut sessions)
                            }
                            Selection::NewIfBusy => select_pane(&panes, &sessions, None),
                        };
                        let result = id.and_then(|id| {
                            let ready = progress.clone();
                            let mut on_ready = move |bytes| {
                                let _ = ready.send(AttachProgress::Ready(bytes));
                            };
                            let result =
                                panes.get_mut(&id).unwrap().attach_with_ready(&mut on_ready);
                            if result.is_err() && create {
                                panes.remove(&id);
                            }
                            result.map(|attached| (id, attached))
                        });
                        match result {
                            Ok((id, attached)) => {
                                if let Err(mpsc::SendError(AttachProgress::Done(Ok((
                                    id,
                                    attached,
                                ))))) = progress.send(AttachProgress::Done(Ok((id, attached))))
                                {
                                    if create {
                                        panes.remove(&id);
                                    } else if let Some(session) = panes.get_mut(&id) {
                                        session.detach_viewer(&attached.viewer);
                                    }
                                }
                            }
                            Err(error) => {
                                let _ = progress.send(AttachProgress::Done(Err(error)));
                            }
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
                            .and_then(|session| session.apply_viewer_request(&viewer, request));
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
                let stop = request.command == "stop";
                let result = match request.command.as_str() {
                    "status" => Ok(format!("Teal service running (PID {pid})")),
                    "stop" => Ok(String::new()),
                    "new" => new_pane(&mut panes, &sender, &config, &mut sessions)
                        .map(|id| sessions.default_name(id)),
                    _ => pane_command(&panes, &sessions, &request.command),
                };
                if request.reply.send(result).is_ok() && stop {
                    break;
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn new_pane(
    panes: &mut BTreeMap<PtyId, Session>,
    events: &mpsc::Sender<SessionEvent>,
    config: &Config,
    sessions: &mut Sessions,
) -> Result<PtyId> {
    let id = sessions.allocate()?;
    let session = Session::spawn_headless_with_id(80, 24, events.clone(), config, None, Some(id))?;
    panes.insert(id, session);
    Ok(id)
}

#[cfg(unix)]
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
        let lines: Vec<_> = text.lines().collect();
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
    panes: &BTreeMap<PtyId, Session>,
    sessions: &Sessions,
    command: &str,
) -> Result<String> {
    if let Some(cursor) = command.strip_prefix("list\n") {
        let lower = if cursor.is_empty() {
            Unbounded
        } else {
            Excluded(cursor.parse::<PtyId>()?)
        };
        // Keep each reply under the private control protocol's frame limit.
        const PAGE_SIZE: usize = 48;
        let text = sessions.read()?;
        let lines: Vec<_> = text.lines().collect();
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
