//! Lifecycle commands for the local headless PTY owner.

use std::collections::BTreeMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::ops::Bound::{Excluded, Unbounded};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::attachment::{PtyId, Selection};
use crate::config::Config;
use crate::control::{self, Server};
use crate::session::{DaemonPaneEvent, Session, SessionEvent, SessionEvents};

const READY: &str = "ready\n";

pub(super) fn run(args: &[String]) -> Result<u8> {
    match super::args::command_args(args).as_slice() {
        ["start"] => start()?,
        ["status"] => match control::request_daemon("status")? {
            Some(status) => println!("{status}"),
            None => {
                println!("Teal service is not running");
                return Ok(1);
            }
        },
        ["stop"] => {
            control::request_daemon("stop")?.context("Teal service is not running")?;
        }
        ["new"] => println!("{}", daemon_request("new")?),
        ["list"] => list()?,
        ["rename", id, name] => {
            let id = id.parse::<PtyId>()?;
            validate_name(name)?;
            daemon_request(&format!("rename\n{id}\n{name}"))?;
        }
        ["--run-child"] => run_child()?,
        #[cfg(unix)]
        ["bridge"] => control::bridge_daemon(Selection::Existing(None))?,
        #[cfg(unix)]
        ["bridge", "--id", id] => control::bridge_daemon(Selection::Existing(Some(id.parse()?)))?,
        #[cfg(unix)]
        ["bridge", "--new-if-busy"] => control::bridge_daemon(Selection::NewIfBusy)?,
        ["connect", host] => return connect(host, None),
        ["connect", host, "--id", id] => return connect(host, Some(id.parse()?)),
        _ => bail!(
            "usage: teal +service <start|status|stop|new|list|rename ID NAME|connect HOST [--id ID]>"
        ),
    }
    Ok(0)
}

fn daemon_request(command: &str) -> Result<String> {
    control::request_daemon(command)?.context("Teal service is not running")
}

fn validate_name(name: &str) -> Result<()> {
    anyhow::ensure!(
        !name.trim().is_empty() && name.len() <= 96 && !name.chars().any(char::is_control),
        "a PTY name must contain 1–96 bytes and no control characters"
    );
    Ok(())
}

fn list() -> Result<()> {
    let mut cursor = String::new();
    loop {
        let page = daemon_request(&format!("list\n{cursor}"))?;
        let (next, rows) = page.split_once('\n').context("invalid PTY list reply")?;
        print!("{rows}");
        if next.is_empty() {
            break;
        }
        cursor = next.to_owned();
    }
    Ok(())
}

fn connect(host: &str, id: Option<PtyId>) -> Result<u8> {
    let mut ssh = crate::attachment::ssh_command(host, Selection::Existing(id))?;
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
    if let Some(status) = control::request_daemon("status")? {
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
        // caller's pipe open for the lifetime of the daemon.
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
    let stdout = child.stdout.take().expect("daemon stdout is piped");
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
            if let Some(status) = control::request_daemon("status")? {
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
        let server = Server::start_daemon(SessionEvents::Headless {
            sender: sender.clone(),
            id: None,
        })?;
        new_pane(&mut panes, &sender, &config)?;
        Ok(server)
    })();
    let _server = match startup {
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
            SessionEvent::DaemonPane(id, event) => match event {
                DaemonPaneEvent::Wakeup => {
                    if let Some(pane) = panes.get_mut(&id) {
                        pane.session.drain_headless();
                    }
                }
                DaemonPaneEvent::Closed => {
                    panes.remove(&id);
                }
                DaemonPaneEvent::Error(error) => eprintln!("teal: PTY {id}: {error}"),
            },
            #[cfg(unix)]
            SessionEvent::Attachment(request) => {
                use crate::attachment::{AttachProgress, OwnerRequest};
                match request {
                    OwnerRequest::Attach {
                        selection,
                        progress,
                    } => {
                        let create = matches!(selection, Selection::NewIfBusy)
                            && (panes.is_empty()
                                || panes.values().any(|pane| pane.session.has_viewer()));
                        let id = match selection {
                            Selection::Existing(id) => select_pane(&panes, id),
                            Selection::NewIfBusy if create => {
                                new_pane(&mut panes, &sender, &config)
                            }
                            Selection::NewIfBusy => select_pane(&panes, None),
                        };
                        let result = id.and_then(|id| {
                            let ready = progress.clone();
                            let mut on_ready = move |bytes| {
                                let _ = ready.send(AttachProgress::Ready(bytes));
                            };
                            let result = panes
                                .get_mut(&id)
                                .unwrap()
                                .session
                                .attach_with_ready(&mut on_ready);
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
                                    } else if let Some(pane) = panes.get_mut(&id) {
                                        pane.session.detach_viewer(&attached.viewer);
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
                            .and_then(|pane| pane.session.apply_viewer_request(&viewer, request));
                        let _ = reply.send(result);
                    }
                    OwnerRequest::Detach { id, viewer } => {
                        if let Some(pane) = panes.get_mut(&id) {
                            pane.session.detach_viewer(&viewer);
                        }
                    }
                }
            }
            SessionEvent::Control(request) if request.expires_at > Instant::now() => {
                let stop = request.command == "stop";
                let result = match request.command.as_str() {
                    "status" => Ok(format!("Teal service running (PID {pid})")),
                    "stop" => Ok(String::new()),
                    "new" => new_pane(&mut panes, &sender, &config).map(|id| id.to_string()),
                    _ => pane_command(&mut panes, &request.command),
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

struct DaemonPane {
    name: String,
    session: Session,
}

fn new_pane(
    panes: &mut BTreeMap<PtyId, DaemonPane>,
    events: &mpsc::Sender<SessionEvent>,
    config: &Config,
) -> Result<PtyId> {
    let id = loop {
        let id = PtyId::generate()?;
        if !panes.contains_key(&id) {
            break id;
        }
    };
    let session = Session::spawn_headless_with_id(80, 24, events.clone(), config, None, Some(id))?;
    panes.insert(
        id,
        DaemonPane {
            name: String::new(),
            session,
        },
    );
    Ok(id)
}

#[cfg(unix)]
fn select_pane(panes: &BTreeMap<PtyId, DaemonPane>, id: Option<PtyId>) -> Result<PtyId> {
    if let Some(id) = id {
        anyhow::ensure!(panes.contains_key(&id), "no running PTY with ID {id}");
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

fn pane_command(panes: &mut BTreeMap<PtyId, DaemonPane>, command: &str) -> Result<String> {
    if let Some(cursor) = command.strip_prefix("list\n") {
        let lower = if cursor.is_empty() {
            Unbounded
        } else {
            Excluded(cursor.parse::<PtyId>()?)
        };
        // Keep each reply under the private control protocol's frame limit.
        const PAGE_SIZE: usize = 100;
        let mut page = panes.range((lower, Unbounded)).peekable();
        let mut rows = String::new();
        let mut last = None;
        for (id, pane) in page.by_ref().take(PAGE_SIZE) {
            use std::fmt::Write as _;
            let _ = writeln!(rows, "{id}\t{}", pane.name);
            last = Some(id);
        }
        let next = if page.peek().is_some() {
            last.unwrap().to_string()
        } else {
            String::new()
        };
        return Ok(format!("{next}\n{rows}"));
    }
    if let Some(rename) = command.strip_prefix("rename\n") {
        let (id, name) = rename
            .split_once('\n')
            .context("expected PTY ID and name")?;
        validate_name(name)?;
        let id = id.parse::<PtyId>()?;
        panes
            .get_mut(&id)
            .with_context(|| format!("no running PTY with ID {id}"))?
            .name = name.to_owned();
        return Ok(String::new());
    }
    bail!("unknown service request")
}
