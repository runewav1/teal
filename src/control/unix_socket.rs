use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread::JoinHandle;

use anyhow::{Context, Result, bail, ensure};
use winit::event_loop::EventLoopProxy;

use super::{MAX_REPLY, MAX_REQUEST, TIMEOUT, dispatch, parse_response};
use crate::attachment::{self, OwnerRequest, Selection};
use crate::session::{SessionEvent, SessionEvents};

const ATTACH: &str = "attach-v1";
const ATTACH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

const MAX_ACTION_SOCKET: &str = "action-v1-4294967295.sock";
// Stay below the shortest common `sun_path` limit (104 bytes on macOS),
// including the trailing NUL.
const MAX_SOCKET_PATH: usize = 100;

fn action_name(pid: u32) -> String {
    format!("action-v1-{pid}.sock")
}

fn current_uid() -> u32 {
    // SAFETY: `geteuid` has no preconditions.
    unsafe { libc::geteuid() as u32 }
}

fn socket_path_fits(dir: &Path, name: &str) -> bool {
    dir.as_os_str().as_encoded_bytes().len() + 1 + name.len() + 1 <= MAX_SOCKET_PATH
}

fn runtime_dir_path() -> Result<PathBuf> {
    let uid = current_uid();
    if let Some(dir) = std::env::var_os("TEAL_RUNTIME_DIR") {
        let path = PathBuf::from(dir);
        ensure!(
            path.is_absolute(),
            "TEAL_RUNTIME_DIR must be an absolute path"
        );
        ensure!(
            socket_path_fits(&path, MAX_ACTION_SOCKET),
            "TEAL_RUNTIME_DIR is too long for a Unix socket"
        );
        return Ok(path);
    }

    if let Some(xdg) = std::env::var_os("XDG_RUNTIME_DIR") {
        let base = PathBuf::from(xdg);
        if base.is_absolute() {
            let path = base.join("teal");
            if socket_path_fits(&path, MAX_ACTION_SOCKET) {
                return Ok(path);
            }
        }
    }

    let base = std::env::var_os("TMPDIR")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    let path = base.join(format!("teal-{uid}"));
    ensure!(
        socket_path_fits(&path, MAX_ACTION_SOCKET),
        "runtime directory path is too long for a Unix socket: {}",
        path.display()
    );
    Ok(path)
}

fn validate_private_dir(path: &Path, meta: &fs::Metadata) -> Result<()> {
    ensure!(
        meta.file_type().is_dir(),
        "runtime path is not a directory: {}",
        path.display()
    );
    ensure!(
        meta.uid() == current_uid(),
        "runtime directory is not owned by the current user: {}",
        path.display()
    );
    ensure!(
        meta.mode() & 0o077 == 0,
        "runtime directory is not private: {}",
        path.display()
    );
    Ok(())
}

fn ensure_private_dir(path: &Path) -> Result<()> {
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
        Err(err) => return Err(err.into()),
    }
    validate_private_dir(path, &fs::symlink_metadata(path)?)
}

fn existing_runtime_dir() -> Result<Option<PathBuf>> {
    let path = runtime_dir_path()?;
    match fs::symlink_metadata(&path) {
        Ok(meta) => {
            validate_private_dir(&path, &meta)?;
            Ok(Some(path))
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}

fn bind_listener(path: &Path) -> Result<UnixListener> {
    let listener = UnixListener::bind(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

fn try_lock_resident(path: &Path) -> Result<Option<File>> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    // SAFETY: `file` owns a valid descriptor for the duration of the call.
    let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if result == 0 {
        return Ok(Some(file));
    }
    let err = io::Error::last_os_error();
    let would_block = matches!(
        err.raw_os_error(),
        Some(code) if code == libc::EWOULDBLOCK || code == libc::EAGAIN
    );
    if would_block {
        Ok(None)
    } else {
        Err(err.into())
    }
}

fn timeout_error(err: io::Error, what: &str) -> anyhow::Error {
    if matches!(
        err.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    ) {
        anyhow::anyhow!("{what} timed out")
    } else {
        err.into()
    }
}

fn read_exact_stream(stream: &mut UnixStream, mut buffer: &mut [u8]) -> Result<()> {
    while !buffer.is_empty() {
        match stream.read(buffer) {
            Ok(0) => bail!("action socket closed"),
            Ok(count) => buffer = &mut buffer[count..],
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => return Err(timeout_error(err, "action socket")),
        }
    }
    Ok(())
}

fn write_all_stream(stream: &mut UnixStream, mut buffer: &[u8]) -> Result<()> {
    while !buffer.is_empty() {
        match stream.write(buffer) {
            Ok(0) => bail!("action socket closed"),
            Ok(count) => buffer = &buffer[count..],
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => return Err(timeout_error(err, "action socket")),
        }
    }
    Ok(())
}

fn read_frame(stream: &mut UnixStream, max: usize) -> Result<String> {
    let mut header = [0; 4];
    read_exact_stream(stream, &mut header)?;
    let length = u32::from_le_bytes(header) as usize;
    ensure!(length <= max, "action message is too long");
    let mut data = vec![0; length];
    read_exact_stream(stream, &mut data)?;
    Ok(String::from_utf8(data)?)
}

fn write_frame(stream: &mut UnixStream, data: &[u8]) -> Result<()> {
    write_all_stream(stream, &(data.len() as u32).to_le_bytes())?;
    write_all_stream(stream, data)
}

fn configure_stream(stream: &UnixStream) -> Result<()> {
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    Ok(())
}

fn exchange(stream: &mut UnixStream, command: &str) -> Result<String> {
    configure_stream(stream)?;
    write_frame(stream, command.as_bytes())?;
    let response = read_frame(stream, MAX_REPLY)?;
    parse_response(response)
}

pub(super) fn request_pid(pid: u32, command: &str) -> Result<String> {
    let Some(dir) = existing_runtime_dir()? else {
        bail!("cannot connect to Teal process {pid}");
    };
    let path = dir.join(action_name(pid));
    let mut stream = UnixStream::connect(&path)
        .with_context(|| format!("cannot connect to Teal process {pid}"))?;
    exchange(&mut stream, command)
}

pub(super) fn request_resident(command: &str) -> Result<Option<String>> {
    request_named("resident.sock", command)
}

const SERVICE_SOCKET: &str = "service.sock";

pub(super) fn request_service(command: &str) -> Result<Option<String>> {
    request_named(SERVICE_SOCKET, command)
}

fn request_named(name: &str, command: &str) -> Result<Option<String>> {
    let Some(dir) = existing_runtime_dir()? else {
        return Ok(None);
    };
    let path = dir.join(name);
    let mut stream = match UnixStream::connect(&path) {
        Ok(stream) => stream,
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) =>
        {
            return Ok(None);
        }
        Err(err) => return Err(err).context("cannot connect to the running Teal instance"),
    };
    exchange(&mut stream, command).map(Some)
}

struct Worker {
    stopped: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    wake: PathBuf,
    socket_path: PathBuf,
}

impl Worker {
    fn spawn(
        listener: UnixListener,
        proxy: SessionEvents,
        thread_name: &str,
        socket_path: PathBuf,
    ) -> Result<Self> {
        let stopped = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&stopped);
        let service = socket_path
            .file_name()
            .is_some_and(|name| name == SERVICE_SOCKET);
        let worker = match std::thread::Builder::new()
            .name(thread_name.into())
            .spawn(move || accept_loop(listener, stop, proxy, service))
        {
            Ok(worker) => worker,
            Err(err) => {
                let _ = fs::remove_file(&socket_path);
                return Err(err.into());
            }
        };
        Ok(Self {
            stopped,
            worker: Some(worker),
            wake: socket_path.clone(),
            socket_path,
        })
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        // Wake a worker blocked in accept.
        let _ = UnixStream::connect(&self.wake);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        let _ = fs::remove_file(&self.socket_path);
    }
}

pub(crate) struct Server {
    _workers: Vec<Worker>,
    // Declared last so the resident socket is removed before the lock is
    // released and another process can claim the name.
    _resident_lock: Option<File>,
}

impl Server {
    pub(crate) fn start(proxy: EventLoopProxy<SessionEvent>, claim_resident: bool) -> Result<Self> {
        let proxy = SessionEvents::Window(proxy);
        let dir = runtime_dir_path()?;
        ensure_private_dir(&dir)?;

        let action_path = dir.join(action_name(std::process::id()));
        match fs::remove_file(&action_path) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
        let action_listener = bind_listener(&action_path)
            .with_context(|| format!("could not listen on {}", action_path.display()))?;
        let mut workers = vec![Worker::spawn(
            action_listener,
            proxy.clone(),
            "teal-cli",
            action_path,
        )?];

        let mut resident_lock = None;
        if !claim_resident {
            return Ok(Self {
                _workers: workers,
                _resident_lock: resident_lock,
            });
        }
        let lock_path = dir.join("resident.lock");
        match try_lock_resident(&lock_path) {
            Ok(Some(lock)) => {
                let resident_path = dir.join("resident.sock");
                let result = (|| -> Result<Worker> {
                    match fs::remove_file(&resident_path) {
                        Ok(()) => {}
                        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                        Err(err) => return Err(err.into()),
                    }
                    let listener = bind_listener(&resident_path)?;
                    Worker::spawn(listener, proxy, "teal-cli-resident", resident_path.clone())
                })();
                match result {
                    Ok(worker) => {
                        workers.push(worker);
                        resident_lock = Some(lock);
                    }
                    Err(err) => {
                        eprintln!("teal: could not start resident CLI control: {err:#}");
                    }
                }
            }
            Ok(None) => {}
            Err(err) => {
                eprintln!("teal: could not start resident CLI control: {err:#}");
            }
        }

        Ok(Self {
            _workers: workers,
            _resident_lock: resident_lock,
        })
    }

    pub(crate) fn start_service(events: SessionEvents) -> Result<Self> {
        let dir = runtime_dir_path()?;
        ensure_private_dir(&dir)?;
        let lock = try_lock_resident(&dir.join("service.lock"))?
            .context("another Teal service owns the endpoint")?;
        let path = dir.join(SERVICE_SOCKET);
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
        let listener = bind_listener(&path)?;
        Ok(Self {
            _workers: vec![Worker::spawn(listener, events, "teal-service", path)?],
            _resident_lock: Some(lock),
        })
    }
}

fn accept_loop(
    listener: UnixListener,
    stopped: Arc<AtomicBool>,
    proxy: SessionEvents,
    service: bool,
) {
    while !stopped.load(Ordering::Acquire) {
        let stream = match listener.accept() {
            Ok((stream, _)) => stream,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        if stopped.load(Ordering::Acquire) {
            break;
        }
        let _ = serve(stream, &proxy, service);
    }
}

fn serve(mut stream: UnixStream, proxy: &SessionEvents, service: bool) -> Result<()> {
    configure_stream(&stream)?;
    let command = read_frame(&mut stream, MAX_REQUEST)?;
    let attach_id = command.strip_prefix("attach-v1\n");
    if service && (command == ATTACH || attach_id.is_some()) {
        let selection = match attach_id {
            Some("new-if-busy") => Selection::NewIfBusy,
            None => Selection::Existing(None),
            Some(name) => Selection::Existing(Some(
                name.strip_prefix("name\n")
                    .context("invalid session selector")?
                    .parse()?,
            )),
        };
        let events = proxy.clone();
        std::thread::Builder::new()
            .name("teal-attach".into())
            .spawn(move || {
                let _ = serve_attachment(stream, events, selection);
            })?;
        return Ok(());
    }
    let reply = dispatch(proxy, command)?;
    write_frame(&mut stream, reply.as_bytes())?;
    let _ = stream.flush();
    Ok(())
}

fn serve_attachment(
    mut stream: UnixStream,
    events: SessionEvents,
    selection: Selection,
) -> Result<()> {
    use crate::attachment::AttachProgress;
    let (progress, responses) = mpsc::channel();
    ensure!(
        events.send_event(SessionEvent::Attachment(OwnerRequest::Attach {
            selection,
            progress,
        })),
        "service is closing"
    );
    let first = responses.recv_timeout(ATTACH_TIMEOUT)?;
    match first {
        AttachProgress::Done(Err(error)) => {
            write_frame(&mut stream, format!("error\n{error}").as_bytes())?;
            return Ok(());
        }
        AttachProgress::Done(Ok((id, attached))) => {
            // Fallback if no prefix event arrived separately.
            let setup = (|| -> Result<()> {
                stream.set_read_timeout(None)?;
                stream.set_write_timeout(None)?;
                write_frame(&mut stream, b"ok\n")?;
                if attached.ready_len == 0 || attached.ready_len >= attached.snapshot.len() {
                    bail!("invalid split terminal snapshot");
                }
                attachment::write_snapshot_prefix(
                    &mut stream,
                    &attached.snapshot[..attached.ready_len],
                )?;
                attachment::write_snapshot_history(
                    &mut stream,
                    &attached.snapshot[attached.ready_len..],
                )?;
                Ok(())
            })();
            if let Err(error) = setup {
                detach_attachment(&events, id, attached.viewer);
                return Err(error);
            }
            serve_attached(stream, events, id, attached)
        }
        AttachProgress::Ready(ready) => {
            // The control handshake has short socket timeouts; a viewer stream
            // is long-lived and relies on backpressure and socket closure.
            stream.set_read_timeout(None)?;
            stream.set_write_timeout(None)?;
            write_frame(&mut stream, b"ok\n")?;
            attachment::write_snapshot_prefix(&mut stream, &ready)?;
            let done = responses.recv().context("service closed during attach")?;
            match done {
                AttachProgress::Done(Ok((id, attached))) => {
                    if attached.ready_len != ready.len() {
                        detach_attachment(&events, id, attached.viewer);
                        bail!("terminal snapshot prefix length mismatch");
                    }
                    if let Err(error) = attachment::write_snapshot_history(
                        &mut stream,
                        &attached.snapshot[attached.ready_len..],
                    ) {
                        detach_attachment(&events, id, attached.viewer);
                        return Err(error.into());
                    }
                    serve_attached(stream, events, id, attached)
                }
                AttachProgress::Done(Err(error)) => {
                    Err(error).context("failed to encode terminal history")
                }
                AttachProgress::Ready(_) => bail!("duplicate terminal snapshot prefix"),
            }
        }
    }
}

fn detach_attachment(
    events: &SessionEvents,
    id: crate::attachment::PtyId,
    viewer: crate::session::Viewer,
) {
    events.send_event(SessionEvent::Attachment(OwnerRequest::Detach {
        id,
        viewer,
    }));
}

fn serve_attached(
    mut stream: UnixStream,
    events: SessionEvents,
    id: crate::attachment::PtyId,
    attached: crate::session::AttachedTerminal,
) -> Result<()> {
    let result = (|| -> Result<()> {
        let mut reader = stream.try_clone()?;
        reader.set_read_timeout(None)?;
        reader.set_write_timeout(None)?;
        let reader_events = events.clone();
        let viewer = attached.viewer.clone();
        std::thread::scope(|scope| {
            scope.spawn(move || {
                while let Ok(Some(request)) = attachment::read_request(&mut reader) {
                    let (reply, response) = mpsc::channel();
                    if !reader_events.send_event(SessionEvent::Attachment(OwnerRequest::Control {
                        id,
                        viewer: viewer.clone(),
                        request,
                        reply,
                    })) || !matches!(response.recv(), Ok(Ok(())))
                    {
                        break;
                    }
                }
                let _ = reader.shutdown(Shutdown::Both);
                reader_events.send_event(SessionEvent::Attachment(OwnerRequest::Detach {
                    id,
                    viewer,
                }));
            });
            let result = attachment::send_updates(&mut stream, attached.updates);
            let _ = stream.shutdown(Shutdown::Both);
            result
        })?;
        Ok(())
    })();
    detach_attachment(&events, id, attached.viewer);
    result
}

pub(crate) fn bridge_service(selection: Selection) -> Result<()> {
    const NOT_RUNNING: &str = "Teal service is not running; run `teal +service start` on this host";
    let dir = existing_runtime_dir()?.context(NOT_RUNNING)?;
    let mut stream = match UnixStream::connect(dir.join(SERVICE_SOCKET)) {
        Ok(stream) => stream,
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) =>
        {
            anyhow::bail!(NOT_RUNNING);
        }
        Err(err) => return Err(err).context("cannot connect to the Teal service"),
    };
    configure_stream(&stream)?;
    stream.set_read_timeout(Some(ATTACH_TIMEOUT))?;
    let command = match selection {
        Selection::Existing(None) => ATTACH.to_owned(),
        Selection::Existing(Some(name)) => format!("{ATTACH}\nname\n{name}"),
        Selection::NewIfBusy => format!("{ATTACH}\nnew-if-busy"),
    };
    write_frame(&mut stream, command.as_bytes())?;
    parse_response(read_frame(&mut stream, MAX_REPLY)?)?;
    stream.set_read_timeout(None)?;
    stream.set_write_timeout(None)?;
    let mut writer = stream.try_clone()?;
    std::thread::Builder::new()
        .name("teal-bridge-input".into())
        .spawn(move || {
            let _ = io::copy(&mut io::stdin().lock(), &mut writer);
            let _ = writer.shutdown(Shutdown::Write);
        })?;
    // The attachment is binary. Skip Rust stdout's line buffering here.
    let mut stdout = File::from(io::stdout().as_fd().try_clone_to_owned()?);
    let mut buffer = [0; 64 * 1024];
    loop {
        let count = stream.read(&mut buffer)?;
        if count == 0 {
            return Ok(());
        }
        stdout.write_all(&buffer[..count])?;
    }
}
