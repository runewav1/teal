use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Instant;

use anyhow::{Context, Result, bail, ensure};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_FILE_NOT_FOUND, ERROR_NO_DATA, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED,
    HANDLE, HLOCAL, LocalFree, WAIT_OBJECT_0, WAIT_TIMEOUT, WIN32_ERROR,
};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows::Win32::Storage::FileSystem::{
    FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, PIPE_ACCESS_DUPLEX, ReadFile,
    SECURITY_IDENTIFICATION, WriteFile,
};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeServerProcessId,
    PIPE_REJECT_REMOTE_CLIENTS, WaitNamedPipeW,
};
use windows::Win32::System::Threading::{CreateEventW, ResetEvent, WaitForSingleObject};
use windows::core::{PCWSTR, w};
use winit::event_loop::EventLoopProxy;

use super::{MAX_REPLY, MAX_REQUEST, TIMEOUT, dispatch, parse_response};
use crate::session::{SessionEvent, SessionEvents};

fn action_address(pid: u32) -> String {
    format!(r"\\.\pipe\teal-action-v1-{pid}")
}

fn user_address(endpoint: &str) -> String {
    // Named pipes share one machine-wide namespace. Mixing a hash of the
    // per-user profile path into the name prevents one Windows user from
    // colliding with another user's resident endpoint; the owner-only DACL
    // below remains the access-control boundary.
    let value = ["USERPROFILE", "HOME", "USERNAME"]
        .into_iter()
        .find_map(std::env::var_os)
        .unwrap_or_default();
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in value.as_encoded_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!(r"\\.\pipe\teal-{endpoint}-v1-{hash:016x}")
}

fn open_pipe(address: &str) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(FILE_FLAG_OVERLAPPED.0)
        .security_qos_flags(SECURITY_IDENTIFICATION.0)
        .open(address)
}

fn is_win32(error: &windows::core::Error, code: WIN32_ERROR) -> bool {
    WIN32_ERROR::from_error(error) == Some(code)
}

fn remaining_ms(deadline: Instant) -> Option<u32> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        None
    } else {
        Some(remaining.as_millis().clamp(1, u128::from(u32::MAX)) as u32)
    }
}

struct Event(HANDLE);

impl Event {
    fn new() -> Result<Self> {
        // SAFETY: The event has no name, inherits no handle, and starts unsignaled.
        let handle = unsafe { CreateEventW(None, false, false, None)? };
        Ok(Self(handle))
    }
}

impl Drop for Event {
    fn drop(&mut self) {
        // SAFETY: This event is owned exclusively by `self`.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

fn wait_event(event: &Event, deadline: Option<Instant>) -> Result<bool> {
    let millis = match deadline {
        None => u32::MAX,
        Some(deadline) => match remaining_ms(deadline) {
            Some(millis) => millis,
            None => return Ok(false),
        },
    };
    // SAFETY: The event handle is valid for the lifetime of `Event`.
    let result = unsafe { WaitForSingleObject(event.0, millis) };
    if result == WAIT_OBJECT_0 {
        Ok(true)
    } else if result == WAIT_TIMEOUT {
        Ok(false)
    } else {
        Err(io::Error::last_os_error().into())
    }
}

fn cancel_overlapped(handle: HANDLE, overlapped: &OVERLAPPED) {
    // SAFETY: `overlapped` belongs to a pending I/O on `handle`. Waiting for
    // completion before returning keeps the stack-allocated OVERLAPPED valid.
    unsafe {
        let _ = CancelIoEx(handle, Some(overlapped));
        let mut ignored = 0;
        let _ = GetOverlappedResult(handle, overlapped, &mut ignored, true);
    }
}

fn read_once(pipe: &File, event: &Event, buffer: &mut [u8], deadline: Instant) -> Result<usize> {
    // SAFETY: `pipe` owns a live handle and the overlapped operation completes
    // (or is cancelled and drained) before this function returns.
    unsafe { ResetEvent(event.0)? };
    let handle = HANDLE(pipe.as_raw_handle());
    let mut overlapped = OVERLAPPED {
        hEvent: event.0,
        ..Default::default()
    };
    let result = unsafe { ReadFile(handle, Some(buffer), None, Some(&mut overlapped)) };
    match result {
        Ok(()) => {
            let mut bytes = 0u32;
            // SAFETY: The operation completed synchronously on this OVERLAPPED.
            unsafe { GetOverlappedResult(handle, &overlapped, &mut bytes, false)? };
            Ok(bytes as usize)
        }
        Err(err) if is_win32(&err, windows::Win32::Foundation::ERROR_IO_PENDING) => {
            if !wait_event(event, Some(deadline))? {
                cancel_overlapped(handle, &overlapped);
                bail!("action pipe timed out");
            }
            let mut bytes = 0u32;
            // SAFETY: The event signaled completion of this OVERLAPPED.
            unsafe { GetOverlappedResult(handle, &overlapped, &mut bytes, false)? };
            Ok(bytes as usize)
        }
        Err(err) => Err(err.into()),
    }
}

fn write_once(pipe: &File, event: &Event, buffer: &[u8], deadline: Instant) -> Result<usize> {
    // SAFETY: Same lifetime argument as `read_once`.
    unsafe { ResetEvent(event.0)? };
    let handle = HANDLE(pipe.as_raw_handle());
    let mut overlapped = OVERLAPPED {
        hEvent: event.0,
        ..Default::default()
    };
    let result = unsafe { WriteFile(handle, Some(buffer), None, Some(&mut overlapped)) };
    match result {
        Ok(()) => {
            let mut bytes = 0u32;
            // SAFETY: The operation completed synchronously on this OVERLAPPED.
            unsafe { GetOverlappedResult(handle, &overlapped, &mut bytes, false)? };
            Ok(bytes as usize)
        }
        Err(err) if is_win32(&err, windows::Win32::Foundation::ERROR_IO_PENDING) => {
            if !wait_event(event, Some(deadline))? {
                cancel_overlapped(handle, &overlapped);
                bail!("action pipe timed out");
            }
            let mut bytes = 0u32;
            // SAFETY: The event signaled completion of this OVERLAPPED.
            unsafe { GetOverlappedResult(handle, &overlapped, &mut bytes, false)? };
            Ok(bytes as usize)
        }
        Err(err) => Err(err.into()),
    }
}

fn read_exact_until(
    pipe: &File,
    event: &Event,
    mut buffer: &mut [u8],
    deadline: Instant,
) -> Result<()> {
    while !buffer.is_empty() {
        let count = read_once(pipe, event, buffer, deadline)?;
        ensure!(count != 0, "action pipe closed");
        buffer = &mut buffer[count..];
    }
    Ok(())
}

fn write_all_until(pipe: &File, event: &Event, mut buffer: &[u8], deadline: Instant) -> Result<()> {
    while !buffer.is_empty() {
        let count = write_once(pipe, event, buffer, deadline)?;
        ensure!(count != 0, "action pipe closed");
        buffer = &buffer[count..];
    }
    Ok(())
}

fn read_frame(pipe: &File, event: &Event, max: usize) -> Result<String> {
    let deadline = Instant::now() + TIMEOUT;
    let mut header = [0; 4];
    read_exact_until(pipe, event, &mut header, deadline)?;
    let length = u32::from_le_bytes(header) as usize;
    ensure!(length <= max, "action message is too long");
    let mut data = vec![0; length];
    read_exact_until(pipe, event, &mut data, deadline)?;
    Ok(String::from_utf8(data)?)
}

fn write_frame(pipe: &File, event: &Event, data: &[u8]) -> Result<()> {
    let deadline = Instant::now() + TIMEOUT;
    write_all_until(pipe, event, &(data.len() as u32).to_le_bytes(), deadline)?;
    write_all_until(pipe, event, data, deadline)
}

fn connect_name(address: &str, deadline: Instant) -> io::Result<Option<File>> {
    loop {
        match open_pipe(address) {
            Ok(pipe) => return Ok(Some(pipe)),
            Err(err) if err.raw_os_error() == Some(ERROR_PIPE_BUSY.0 as i32) => {
                let Some(millis) = remaining_ms(deadline) else {
                    return Err(err);
                };
                let name: Vec<u16> = address.encode_utf16().chain([0]).collect();
                // SAFETY: `name` is NUL-terminated and outlives the call.
                if !unsafe { WaitNamedPipeW(PCWSTR(name.as_ptr()), millis) }.as_bool() {
                    let err = io::Error::last_os_error();
                    if err.raw_os_error() == Some(ERROR_FILE_NOT_FOUND.0 as i32) {
                        return Ok(None);
                    }
                    return Err(err);
                }
            }
            Err(err)
                if err.kind() == io::ErrorKind::NotFound
                    || err.raw_os_error() == Some(ERROR_FILE_NOT_FOUND.0 as i32) =>
            {
                return Ok(None);
            }
            Err(err) => return Err(err),
        }
    }
}

fn exchange(pipe: &File, command: &str) -> Result<String> {
    let event = Event::new()?;
    write_frame(pipe, &event, command.as_bytes())?;
    let response = read_frame(pipe, &event, MAX_REPLY)?;
    parse_response(response)
}

pub(super) fn request_pid(pid: u32, command: &str) -> Result<String> {
    let address = action_address(pid);
    let deadline = Instant::now() + TIMEOUT;
    let pipe = match connect_name(&address, deadline)
        .with_context(|| format!("cannot connect to Teal process {pid}"))?
    {
        Some(pipe) => pipe,
        None => bail!("cannot connect to Teal process {pid}"),
    };
    let mut server_pid = 0;
    // SAFETY: `pipe` owns a live channel handle; `server_pid` is writable.
    unsafe { GetNamedPipeServerProcessId(HANDLE(pipe.as_raw_handle()), &mut server_pid)? };
    ensure!(
        pid == server_pid,
        "the action pipe belongs to a different process"
    );
    exchange(&pipe, command)
}

pub(super) fn request_resident(command: &str) -> Result<Option<String>> {
    request_named("control", command)
}

pub(super) fn request_service(command: &str) -> Result<Option<String>> {
    request_named("service", command)
}

fn request_named(endpoint: &str, command: &str) -> Result<Option<String>> {
    let address = user_address(endpoint);
    let deadline = Instant::now() + TIMEOUT;
    let pipe = match connect_name(&address, deadline)
        .with_context(|| "cannot connect to the running Teal instance")?
    {
        Some(pipe) => pipe,
        None => return Ok(None),
    };
    exchange(&pipe, command).map(Some)
}

fn create_pipe(name: &str) -> Result<File> {
    let wide: Vec<u16> = name.encode_utf16().chain([0]).collect();
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // SAFETY: The strings and attributes are valid for these calls. The
    // system-allocated descriptor is freed after the pipe copies it.
    let pipe = unsafe {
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
            PCWSTR(wide.as_ptr()),
            PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE | FILE_FLAG_OVERLAPPED,
            PIPE_REJECT_REMOTE_CLIENTS,
            1,
            16 * 1024 + 4,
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
    Ok(pipe)
}

struct Listener {
    stopped: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    wake: String,
}

impl Listener {
    fn start(pipe: File, address: String, proxy: SessionEvents) -> Result<Self> {
        let stopped = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&stopped);
        let thread_name = if address.contains("teal-control-") {
            "teal-cli-resident"
        } else {
            "teal-cli"
        };
        let worker = std::thread::Builder::new()
            .name(thread_name.into())
            .spawn(move || serve_loop(pipe, stop, proxy))?;
        Ok(Self {
            stopped,
            worker: Some(worker),
            wake: address,
        })
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        // Wake a worker blocked waiting for the next connection.
        let _ = open_pipe(&self.wake);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

pub(crate) struct Server {
    _listener: Listener,
    resident: Option<Listener>,
}

impl Server {
    pub(crate) fn claimed_resident(&self) -> bool {
        self.resident.is_some()
    }

    pub(crate) fn start(proxy: EventLoopProxy<SessionEvent>, claim_resident: bool) -> Result<Self> {
        let proxy = SessionEvents::Window(proxy);
        let action_name = action_address(std::process::id());
        let action_pipe = create_pipe(&action_name)?;
        let listener = Listener::start(action_pipe, action_name, proxy.clone())?;

        // A second GUI instance still has per-PID control, but the already
        // running resident keeps the well-known endpoint.
        let resident = if claim_resident {
            let name = user_address("control");
            create_pipe(&name)
                .ok()
                .and_then(|pipe| Listener::start(pipe, name, proxy).ok())
        } else {
            None
        };

        Ok(Self {
            _listener: listener,
            resident,
        })
    }

    pub(crate) fn start_service(events: SessionEvents) -> Result<Self> {
        let address = user_address("service");
        let pipe = create_pipe(&address).context("could not claim the Teal service endpoint")?;
        Ok(Self {
            _listener: Listener::start(pipe, address, events)?,
            resident: None,
        })
    }
}

fn serve_loop(pipe: File, stopped: Arc<AtomicBool>, proxy: SessionEvents) {
    let handle = HANDLE(pipe.as_raw_handle());
    let event = match Event::new() {
        Ok(event) => event,
        Err(_) => return,
    };
    while !stopped.load(Ordering::Acquire) {
        match accept_connection(&event, handle) {
            Ok(true) => {
                if stopped.load(Ordering::Acquire) {
                    // SAFETY: `pipe` still owns the handle.
                    let _ = unsafe { DisconnectNamedPipe(handle) };
                    break;
                }
                let _ = serve(&pipe, &event, &proxy);
                // SAFETY: Same live pipe handle; disconnect only drops the peer.
                let _ = unsafe { DisconnectNamedPipe(handle) };
            }
            Ok(false) => {
                // A client closed before the server accepted it.
                // SAFETY: Same live pipe handle.
                let _ = unsafe { DisconnectNamedPipe(handle) };
            }
            Err(_) => break,
        }
    }
}

fn accept_connection(event: &Event, handle: HANDLE) -> Result<bool> {
    // SAFETY: `handle` belongs to the live pipe; `overlapped` stays valid until the
    // operation completes or is drained below.
    unsafe { ResetEvent(event.0)? };
    let mut overlapped = OVERLAPPED {
        hEvent: event.0,
        ..Default::default()
    };
    match unsafe { ConnectNamedPipe(handle, Some(&mut overlapped)) } {
        Ok(()) => Ok(true),
        Err(err) if is_win32(&err, ERROR_PIPE_CONNECTED) => Ok(true),
        Err(err) if is_win32(&err, ERROR_NO_DATA) => Ok(false),
        Err(err) if is_win32(&err, windows::Win32::Foundation::ERROR_IO_PENDING) => {
            if !wait_event(event, None)? {
                cancel_overlapped(handle, &overlapped);
                return Ok(false);
            }
            let mut bytes = 0u32;
            match unsafe { GetOverlappedResult(handle, &overlapped, &mut bytes, false) } {
                Ok(()) => Ok(true),
                Err(err) if is_win32(&err, ERROR_PIPE_CONNECTED) => Ok(true),
                Err(err) if is_win32(&err, ERROR_NO_DATA) => Ok(false),
                Err(err) => Err(err.into()),
            }
        }
        Err(err) => Err(err.into()),
    }
}

fn serve(pipe: &File, event: &Event, proxy: &SessionEvents) -> Result<()> {
    let command = read_frame(pipe, event, MAX_REQUEST)?;
    let reply = dispatch(proxy, command)?;
    write_frame(pipe, event, reply.as_bytes())?;

    // `DisconnectNamedPipe` discards unread buffered output. Wait for the
    // client to close its end (which it does after reading the reply) instead
    // of busy-polling the pipe. The timeout bounds an unresponsive peer.
    let deadline = Instant::now() + TIMEOUT;
    let mut byte = [0u8; 1];
    while read_once(pipe, event, &mut byte, deadline).is_ok() {}
    Ok(())
}
