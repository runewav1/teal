//! Lifecycle commands for the local headless PTY owner.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::config::Config;
use crate::control::{self, Server};
use crate::session::{Session, SessionEvent, SessionEvents};

const READY: &str = "ready\n";

pub(super) fn run(args: &[String]) -> Result<u8> {
    match super::args::command_args(args).as_slice() {
        ["start"] => start()?,
        ["status"] => match control::request_daemon("status")? {
            Some(status) => println!("{status}"),
            None => {
                println!("Teal daemon is not running");
                return Ok(1);
            }
        },
        ["stop"] => {
            control::request_daemon("stop")?.context("Teal daemon is not running")?;
        }
        ["--run-child"] => run_child()?,
        #[cfg(unix)]
        ["bridge"] => control::bridge_daemon()?,
        ["connect", host] => return connect(host),
        _ => bail!("usage: teal +daemon <start|status|stop|connect HOST>"),
    }
    Ok(0)
}

fn connect(host: &str) -> Result<u8> {
    anyhow::ensure!(
        !host.is_empty() && !host.starts_with('-') && !host.chars().any(char::is_whitespace),
        "expected an SSH host alias or user@host"
    );
    let mut ssh = Command::new("ssh");
    ssh.args([
        "-T",
        "-o",
        "RemoteCommand=none",
        "--",
        host,
        "teal",
        "+daemon",
        "bridge",
    ]);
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
        .args(["+daemon", "--run-child"])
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
        .context("failed to launch the Teal daemon")?;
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
            println!("Teal daemon running (PID {})", child.id());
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
                    _ => bail!("Teal daemon failed to report readiness: {outcome:?}"),
                }
            }
        }
    }
    Ok(())
}

fn run_child() -> Result<()> {
    let (sender, receiver) = mpsc::channel();
    let startup = (|| -> Result<_> {
        let server = Server::start_daemon(SessionEvents::Headless(sender.clone()))?;
        let session = Session::spawn_headless(80, 24, sender, &Config::load(), None)?;
        Ok((server, session))
    })();
    let (_server, mut session) = match startup {
        Ok(startup) => startup,
        Err(error) => {
            println!("Teal daemon startup failed: {error:#}");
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
            SessionEvent::Wakeup => {
                session.drain();
            }
            SessionEvent::Closed => break,
            #[cfg(unix)]
            SessionEvent::Attachment(request) => {
                use crate::attachment::OwnerRequest;
                match request {
                    OwnerRequest::Attach(reply) => {
                        if let Err(mpsc::SendError(Ok(attached))) = reply.send(session.attach()) {
                            session.detach_viewer(&attached.viewer);
                        }
                    }
                    OwnerRequest::Control {
                        viewer,
                        request,
                        reply,
                    } => {
                        let _ = reply.send(session.apply_viewer_request(&viewer, request));
                    }
                    OwnerRequest::Detach(viewer) => session.detach_viewer(&viewer),
                }
            }
            SessionEvent::Error(error) => bail!("{error}"),
            SessionEvent::Control(request) if request.expires_at > Instant::now() => {
                let stop = request.command == "stop";
                let result = match request.command.as_str() {
                    "status" => Ok(format!("Teal daemon running (PID {pid})")),
                    "stop" => Ok(String::new()),
                    _ => Err(anyhow::anyhow!("unknown daemon request")),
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
