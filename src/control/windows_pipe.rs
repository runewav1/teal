use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use windows::Win32::Foundation::{
    ERROR_NO_DATA, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, HANDLE, HLOCAL, LocalFree,
};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows::Win32::Storage::FileSystem::{
    FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_DUPLEX, SECURITY_IDENTIFICATION,
};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeServerProcessId,
    PIPE_REJECT_REMOTE_CLIENTS, PeekNamedPipe, WaitNamedPipeW,
};
use windows::core::{HRESULT, PCWSTR, w};
use winit::event_loop::EventLoopProxy;

use super::{MAX_REQUEST, PID_ENV, Request};
use crate::session::SessionEvent;

const MAX_REPLY: usize = 16 * 1024;
const TIMEOUT: Duration = Duration::from_secs(2);

fn address(pid: u32) -> String {
    format!(r"\\.\pipe\teal-action-v1-{pid}")
}

fn open(pid: u32) -> std::io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .security_qos_flags(SECURITY_IDENTIFICATION.0)
        .open(address(pid))
}

pub(super) fn request(pid: Option<u32>, command: &str) -> Result<String> {
    let pid = pid
        .or_else(|| std::env::var(PID_ENV).ok()?.parse().ok())
        .context("run from a Teal pane or specify --pid=<Teal process ID>")?;
    let mut pipe = connect(pid).with_context(|| format!("cannot connect to Teal process {pid}"))?;
    let mut server_pid = 0;
    // SAFETY: The file owns a live pipe handle; server_pid is writable.
    unsafe { GetNamedPipeServerProcessId(HANDLE(pipe.as_raw_handle()), &mut server_pid)? };
    ensure!(
        pid == server_pid,
        "the action pipe belongs to a different process"
    );
    write_frame(&mut pipe, command.as_bytes())?;
    let response = read_frame(&mut pipe, MAX_REPLY)?;
    match response.split_once('\n') {
        Some(("ok", output)) => Ok(output.to_owned()),
        Some(("error", message)) => bail!("{message}"),
        _ => bail!("invalid reply from Teal"),
    }
}

fn connect(pid: u32) -> std::io::Result<File> {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        match open(pid) {
            Err(err) if err.raw_os_error() == Some(ERROR_PIPE_BUSY.0 as i32) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                let millis = remaining.as_millis() as u32;
                if millis == 0 {
                    return Err(err);
                }
                let name: Vec<u16> = address(pid).encode_utf16().chain([0]).collect();
                // SAFETY: name is NUL-terminated and lives through the call.
                if !unsafe { WaitNamedPipeW(PCWSTR(name.as_ptr()), millis) }.as_bool() {
                    return Err(std::io::Error::last_os_error());
                }
            }
            result => return result,
        }
    }
}

pub(crate) struct Server {
    stopped: Arc<AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl Server {
    pub(crate) fn start(proxy: EventLoopProxy<SessionEvent>) -> Result<Self> {
        let pid = std::process::id();
        let name: Vec<u16> = address(pid).encode_utf16().chain([0]).collect();
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        // SAFETY: The strings and attributes are valid for these calls. The
        // system-allocated descriptor is freed after the pipe copies it.
        let mut pipe = unsafe {
            // The pipe is accessible by its owner only, and only locally.
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                w!("D:P(A;;GA;;;OW)"),
                SDDL_REVISION_1,
                &mut descriptor,
                None,
            )?;
            let attributes = SECURITY_ATTRIBUTES {
                nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: descriptor.0,
                bInheritHandle: false.into(),
            };
            let handle = CreateNamedPipeW(
                PCWSTR(name.as_ptr()),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE,
                PIPE_REJECT_REMOTE_CLIENTS,
                1,
                (MAX_REPLY + 4) as u32,
                (MAX_REQUEST + 4) as u32,
                0,
                Some(&attributes),
            );
            let error = handle.is_invalid().then(std::io::Error::last_os_error);
            let _ = LocalFree(Some(HLOCAL(descriptor.0)));
            if let Some(error) = error {
                return Err(error.into());
            }
            File::from_raw_handle(handle.0)
        };
        let stopped = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&stopped);
        let worker = std::thread::Builder::new()
            .name("teal-cli".into())
            .spawn(move || {
                let handle = HANDLE(pipe.as_raw_handle());
                while !stop.load(Ordering::Acquire) {
                    // SAFETY: pipe owns this handle for the entire worker life.
                    let connected = unsafe { ConnectNamedPipe(handle, None) };
                    if let Err(err) = connected
                        && err.code() != HRESULT::from_components(1, 7, ERROR_PIPE_CONNECTED.0)
                    {
                        if err.code() == HRESULT::from_components(1, 7, ERROR_NO_DATA.0) {
                            // A client closed its end before the server accepted it.
                            // SAFETY: pipe still owns the handle.
                            let _ = unsafe { DisconnectNamedPipe(handle) };
                            continue;
                        }
                        break;
                    }
                    if !stop.load(Ordering::Acquire) {
                        let _ = serve(&mut pipe, &proxy);
                    }
                    // SAFETY: Same live pipe handle; disconnect only drops the peer.
                    let _ = unsafe { DisconnectNamedPipe(handle) };
                }
            })?;
        Ok(Self {
            stopped,
            worker: Some(worker),
        })
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        // Wake a worker blocked waiting for the next connection.
        let _ = open(std::process::id());
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn serve(pipe: &mut File, proxy: &EventLoopProxy<SessionEvent>) -> Result<()> {
    let command = read_frame(pipe, MAX_REQUEST)?;
    let (reply, response) = mpsc::channel();
    let expires_at = Instant::now() + TIMEOUT;
    proxy
        .send_event(SessionEvent::Control(Request {
            command,
            reply,
            expires_at,
        }))
        .map_err(|_| anyhow::anyhow!("Teal is closing"))?;
    let reply = match response.recv_timeout(TIMEOUT)? {
        Ok(output) => format!("ok\n{output}"),
        Err(err) => format!("error\n{err}"),
    };
    ensure!(reply.len() <= MAX_REPLY, "action reply is too long");
    write_frame(pipe, reply.as_bytes())?;

    // DisconnectNamedPipe discards buffered output. Let the client read its
    // reply and close first, without blocking indefinitely in FlushFileBuffers.
    let deadline = Instant::now() + TIMEOUT;
    while Instant::now() < deadline && available(pipe).is_ok() {
        std::thread::sleep(Duration::from_millis(2));
    }
    Ok(())
}

fn available(pipe: &File) -> Result<u32> {
    let mut bytes = 0;
    // SAFETY: pipe owns a live handle, and bytes is initialized and writable.
    unsafe {
        PeekNamedPipe(
            HANDLE(pipe.as_raw_handle()),
            None,
            0,
            None,
            Some(&mut bytes),
            None,
        )?;
    }
    Ok(bytes)
}

fn read_frame(pipe: &mut File, max: usize) -> Result<String> {
    let deadline = Instant::now() + TIMEOUT;
    let wait_for = |pipe: &File, count: usize| -> Result<()> {
        while (available(pipe)? as usize) < count {
            ensure!(Instant::now() < deadline, "action pipe timed out");
            std::thread::sleep(Duration::from_millis(2));
        }
        Ok(())
    };
    let mut header = [0; 4];
    wait_for(pipe, header.len())?;
    pipe.read_exact(&mut header)?;
    let length = u32::from_le_bytes(header) as usize;
    ensure!(length <= max, "action message is too long");
    wait_for(pipe, length)?;
    let mut data = vec![0; length];
    pipe.read_exact(&mut data)?;
    Ok(String::from_utf8(data)?)
}

fn write_frame(pipe: &mut File, data: &[u8]) -> Result<()> {
    pipe.write_all(&(data.len() as u32).to_le_bytes())?;
    pipe.write_all(data)?;
    Ok(())
}
