//! Terminal IO thread.
//!
//! A port of Ghostty's `src/termio/Thread.zig` plus the write half of
//! `Termio.zig`. This module provides:
//!
//! - a typed mailbox for PTY writes and the terminal handle,
//! - resize coalescing so a drag-resize does not thrash the child's
//!   `SIGWINCH` / ConPTY size updates,
//! - a watchdog that clears synchronized output (mode 2026) after a second so
//!   a stuck program cannot freeze the terminal,
//! - the selection auto-scroll tick timer.
//!
//! # Divergence from Ghostty
//!
//! - The loop is a `std::sync::mpsc` receiver with a deadline timeout instead
//!   of an `xev` completion loop. This keeps the module dependency-free and
//!   every callback is ordinary safe Rust.
//! - A shared byte budget bounds outstanding writes across all producers.
//!   Control messages, including shutdown, bypass the input budget.
//! - Upstream caches DEC linefeed mode in the thread and sends a separate
//!   message when it changes. Here the application resolves the mode when it
//!   queues a write and sends it with the bytes, so a parse that changes the
//!   mode cannot race a write already in flight.
//! - The PTY reader parses on its own thread; upstream polls the PTY
//!   directly. Keeping reads and writes on separate threads lets the reader
//!   drain output while a write is blocked.
//! - Terminal mutations that are not part of parsing (resize, scroll,
//!   selection, config reload) still run on the application thread under the
//!   shared `Termio` mutex; they do not need a round trip through this
//!   mailbox.
//! - After a write error the thread stops writing and reports
//!   [`IoEvent::WriteFailed`], mirroring upstream's `exited` flag and its
//!   drain-and-ignore mailbox mode. It still accepts `Shutdown`.

use std::io::{self, Write};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::input::paste;
use crate::pty::PtySize;
use crate::termio::{self, Termio};

mod budget;

/// Bytes that fit in a mailbox message without allocating.
///
/// Matches upstream's `MessageData(u8, 38)`.
const SMALL_WRITE: usize = 38;

/// Largest slice handed to one `write_all` call.
///
/// Matches the chunking upstream performs with its cached write buffers.
const WRITE_CHUNK: usize = 4096;

/// Upstream `Coalesce.min_ms`: how long resize events are collected.
const RESIZE_COALESCE: Duration = Duration::from_millis(25);

/// Upstream `sync_reset_ms`: how long synchronized output may stay on.
const SYNC_RESET: Duration = Duration::from_millis(1000);

/// Upstream `selection_scroll_ms`: auto-scroll cadence during a drag.
const SELECTION_SCROLL: Duration = Duration::from_millis(15);

/// Leave time for input and parsing between individual page compression steps.
const SCROLLBACK_COMPRESSION_INTERVAL: Duration = Duration::from_millis(2);

/// Timer intervals, overridable so unit tests do not sleep for seconds.
#[derive(Debug, Clone, Copy)]
struct Timings {
    resize_coalesce: Duration,
    sync_reset: Duration,
    selection_scroll: Duration,
}

impl Default for Timings {
    fn default() -> Self {
        Self {
            resize_coalesce: RESIZE_COALESCE,
            sync_reset: SYNC_RESET,
            selection_scroll: SELECTION_SCROLL,
        }
    }
}

/// Something the IO thread reports back to the application thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IoEvent {
    /// The synchronized-output watchdog expired and mode 2026 was cleared on
    /// the IO thread. The host only needs to release its render hold.
    ResetSynchronizedOutput,
    /// One selection auto-scroll tick; `true` while the drag is still active.
    SelectionScrollTick(bool),
    /// Applying a coalesced resize failed.
    ResizeFailed(String),
    /// Writing to the PTY failed; further writes are dropped.
    WriteFailed(String),
    /// The destination did not advertise bracketed paste when the result was sent.
    ActionPasteNeedsBracketedMode,
}

/// A sink that applies PTY size changes.
pub trait ResizeSink: Send + 'static {
    /// Resize the child's terminal.
    fn resize(&self, size: PtySize) -> anyhow::Result<()>;

    /// Only remote terminals need to forward defaults to another process.
    fn theme(&self, _theme: crate::session::Theme) -> anyhow::Result<()> {
        Ok(())
    }
}

impl ResizeSink for crate::pty::PtyResize {
    fn resize(&self, size: PtySize) -> anyhow::Result<()> {
        self.apply(size)
    }
}

/// Owned bytes for one write. Small writes stay inline, like upstream's
/// `write_small`; larger ones allocate once when the message is built.
#[derive(Debug)]
enum WriteRequest {
    Small { buf: [u8; SMALL_WRITE], len: u8 },
    Owned(Vec<u8>),
}

impl WriteRequest {
    fn new(data: &[u8]) -> Self {
        if data.len() <= SMALL_WRITE {
            let mut buf = [0; SMALL_WRITE];
            buf[..data.len()].copy_from_slice(data);
            let len = u8::try_from(data.len()).expect("small write length fits in u8");
            Self::Small { buf, len }
        } else {
            Self::Owned(data.to_vec())
        }
    }

    fn as_slice(&self) -> &[u8] {
        match self {
            Self::Small { buf, len } => &buf[..usize::from(*len)],
            Self::Owned(data) => data,
        }
    }
}

enum InputWrite {
    Bytes {
        request: WriteRequest,
        /// Whether CR bytes are expanded to CRLF (DEC linefeed mode).
        linefeed: bool,
    },
    /// An action result, encoded using the mode at the time of the write.
    ActionPaste(String),
}

/// One mailbox message.
enum Message {
    Write(InputWrite, budget::Reservation),
    /// Attach the terminal state shared with the application thread.
    InstallTermio(Weak<Mutex<Termio>>),
    /// Request a coalesced PTY resize.
    Resize(PtySize),
    /// Apply the latest pending resize before processing more input.
    FlushResize,
    Theme(crate::session::Theme),
    /// (Re)arm the synchronized-output watchdog.
    StartSynchronizedOutput,
    /// Start or stop the selection auto-scroll timer.
    SelectionScroll(bool),
    /// Schedule incremental compression of cold scrollback.
    CompressScrollback,
    /// Stop the loop and join.
    Shutdown,
}

/// Handle for sending work to an [`IoThread`].
///
/// Cheap to clone; every clone shares the same channel. Sends never block.
#[derive(Clone, Debug)]
pub struct IoWriter {
    tx: Sender<Message>,
    budget: Arc<budget::Budget>,
}

impl IoWriter {
    /// Write input to the child, expanding CR to CRLF when `linefeed` is on.
    pub fn write(&self, data: &[u8], linefeed: bool) -> io::Result<()> {
        self.queue_write(data.len(), || InputWrite::Bytes {
            request: WriteRequest::new(data),
            linefeed,
        })
    }

    fn queue_write(&self, bytes: usize, input: impl FnOnce() -> InputWrite) -> io::Result<()> {
        let reservation = self.budget.reserve(bytes).ok_or_else(|| {
            io::Error::new(io::ErrorKind::WouldBlock, "terminal input queue is full")
        })?;
        self.send(Message::Write(input(), reservation))
    }

    pub(crate) fn wait_for_space(&self) {
        self.budget.wait_for_space();
    }

    /// Write terminal effect output (DSR, DA, clipboard replies). These are
    /// never linefeed-translated, matching upstream's `queueWrite(..., false)`
    /// call sites.
    pub fn write_raw(&self, data: &[u8]) -> io::Result<()> {
        self.write(data, false)
    }

    /// Queue a coalesced resize.
    pub fn resize(&self, size: PtySize) -> io::Result<()> {
        self.send(Message::Resize(size))
    }

    pub(crate) fn flush_resize(&self) -> io::Result<()> {
        self.send(Message::FlushResize)
    }

    pub(crate) fn theme(&self, theme: crate::session::Theme) -> io::Result<()> {
        self.send(Message::Theme(theme))
    }

    /// Arm the synchronized-output watchdog.
    pub fn start_synchronized_output(&self) -> io::Result<()> {
        self.send(Message::StartSynchronizedOutput)
    }

    /// Start (`true`) or stop (`false`) selection auto-scrolling.
    pub fn selection_scroll(&self, active: bool) -> io::Result<()> {
        self.send(Message::SelectionScroll(active))
    }

    pub(crate) fn compress_scrollback(&self) -> io::Result<()> {
        self.send(Message::CompressScrollback)
    }

    /// Stop the thread. The caller should join through [`IoThread`].
    fn shutdown(&self) -> io::Result<()> {
        self.send(Message::Shutdown)
    }

    fn send(&self, message: Message) -> io::Result<()> {
        self.tx.send(message).map_err(|_| {
            io::Error::new(io::ErrorKind::BrokenPipe, "the terminal IO thread stopped")
        })
    }
}

/// The IO writer thread and its event channel.
///
/// Dropping this shuts the thread down and joins it. Declare it after the
/// [`crate::pty::Pty`] in its owner so the child is killed and the PTY pipe is
/// closed before the join, which guarantees a blocked write can return.
pub struct IoThread {
    writer: IoWriter,
    events: Receiver<IoEvent>,
    handle: Option<JoinHandle<()>>,
    #[cfg(unix)]
    pub(crate) cancel: Option<io::PipeWriter>,
}

impl std::fmt::Debug for IoThread {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IoThread").finish_non_exhaustive()
    }
}

impl IoThread {
    /// Spawn the writer thread.
    ///
    /// `wake` is called after a timer event so the host can poll
    /// [`Self::try_recv`]; it should be cheap and thread-safe.
    pub fn spawn(
        writer: Box<dyn Write + Send>,
        resize: impl ResizeSink,
        wake: impl Fn() + Send + 'static,
    ) -> io::Result<Self> {
        Self::spawn_with_timings(writer, resize, wake, Timings::default())
    }

    fn spawn_with_timings(
        writer: Box<dyn Write + Send>,
        resize: impl ResizeSink,
        wake: impl Fn() + Send + 'static,
        timings: Timings,
    ) -> io::Result<Self> {
        let (tx, rx) = mpsc::channel();
        let (event_tx, events) = mpsc::channel();
        let handle = thread::Builder::new()
            .name("teal-io".into())
            .spawn(move || run(writer, resize, wake, event_tx, rx, timings))?;
        Ok(Self {
            writer: IoWriter {
                tx,
                budget: Arc::default(),
            },
            events,
            handle: Some(handle),
            #[cfg(unix)]
            cancel: None,
        })
    }

    /// A cloneable handle for producers.
    pub fn writer(&self) -> IoWriter {
        self.writer.clone()
    }

    /// A descendant can inherit a stdio action's stdin and keep a pipe write
    /// blocked after the action exits. Still request shutdown on drop, but
    /// never make the owner wait for that unrelated process to close its end.
    #[cfg(windows)]
    pub(crate) fn detach_writer(&mut self) {
        self.handle.take();
    }

    pub(crate) fn write(&self, bytes: &[u8], linefeed: bool) -> io::Result<()> {
        self.writer.write(bytes, linefeed)
    }

    pub(crate) fn write_owned(&self, bytes: Vec<u8>, linefeed: bool) -> io::Result<()> {
        self.writer
            .queue_write(bytes.capacity(), || InputWrite::Bytes {
                request: WriteRequest::Owned(bytes),
                linefeed,
            })
    }

    pub(crate) fn write_action_paste(&self, text: String) -> io::Result<()> {
        self.writer
            .queue_write(text.capacity(), || InputWrite::ActionPaste(text))
    }

    /// Attach the terminal state so the watchdog can clear synchronized output.
    pub(crate) fn install_termio(&self, termio: &Arc<Mutex<Termio>>) -> io::Result<()> {
        self.writer
            .send(Message::InstallTermio(Arc::downgrade(termio)))
    }

    /// Take the next event without blocking.
    pub fn try_recv(&self) -> Option<IoEvent> {
        self.events.try_recv().ok()
    }
}

impl Drop for IoThread {
    fn drop(&mut self) {
        #[cfg(unix)]
        drop(self.cancel.take());
        let _ = self.writer.shutdown();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// The thread body: a deadline-driven mailbox loop.
fn run(
    mut writer: Box<dyn Write + Send>,
    resize: impl ResizeSink,
    wake: impl Fn(),
    events: Sender<IoEvent>,
    rx: Receiver<Message>,
    timings: Timings,
) {
    // A blocked pipe can outlive the pane. Only borrow its terminal while
    // resolving a timer or encoding a paste, never across a blocking write.
    let mut termio = Weak::<Mutex<Termio>>::new();
    let mut exited = false;
    let mut pending_resize: Option<PtySize> = None;
    let mut resize_at: Option<Instant> = None;
    let mut resize_retry = false;
    let mut sync_at: Option<Instant> = None;
    let mut scroll_active = false;
    let mut scroll_at: Option<Instant> = None;
    let mut compression_at: Option<Instant> = None;

    loop {
        // Fire every timer that is due. The loop re-reads the clock so a long
        // batch of messages cannot postpone a timer indefinitely.
        let now = Instant::now();
        if resize_at.is_some_and(|at| at <= now) {
            resize_at = None;
            if let Some(size) = pending_resize.take()
                && let Err(err) = resize.resize(size)
            {
                if resize_retry {
                    emit(&events, &wake, IoEvent::ResizeFailed(err.to_string()));
                } else {
                    // The grid in Teal has already changed. Give a transient
                    // PTY failure another chance even if the window stops moving.
                    pending_resize = Some(size);
                    resize_at = Some(Instant::now() + timings.resize_coalesce);
                    resize_retry = true;
                }
            }
        }
        if sync_at.is_some_and(|at| at <= now) {
            sync_at = None;
            // Clear the mode under the terminal lock, then tell the
            // application to release its render hold.
            let reset = termio
                .upgrade()
                .as_ref()
                .is_none_or(|termio| termio::lock(termio).reset_synchronized_output());
            if reset {
                emit(&events, &wake, IoEvent::ResetSynchronizedOutput);
            }
        }
        if scroll_at.is_some_and(|at| at <= now) {
            emit(&events, &wake, IoEvent::SelectionScrollTick(scroll_active));
            scroll_at = scroll_active.then(|| Instant::now() + timings.selection_scroll);
        }
        if compression_at.is_some_and(|at| at <= now) {
            let pending = termio
                .upgrade()
                .as_ref()
                .is_some_and(|termio| match termio.try_lock() {
                    Ok(mut guard) => guard.compress_scrollback_step(),
                    Err(std::sync::TryLockError::Poisoned(err)) => {
                        err.into_inner().compress_scrollback_step()
                    }
                    Err(std::sync::TryLockError::WouldBlock) => true,
                });
            compression_at = pending.then(|| Instant::now() + SCROLLBACK_COMPRESSION_INTERVAL);
        }

        // Sleep until the next timer or a message, whichever comes first.
        let next = [resize_at, sync_at, scroll_at, compression_at]
            .into_iter()
            .flatten()
            .min();
        let message = match next {
            Some(at) => match rx.recv_timeout(at.saturating_duration_since(Instant::now())) {
                Ok(message) => message,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => break,
            },
            None => match rx.recv() {
                Ok(message) => message,
                Err(_) => break,
            },
        };

        // Drain the whole mailbox like upstream's `drainMailbox`, so one
        // syscall batch covers a burst of input and timers are not reset by
        // every message.
        let mut next = Some(message);
        let mut wrote = false;
        while let Some(message) = next.take() {
            match message {
                Message::InstallTermio(installed) => termio = installed,
                Message::Write(input, _reservation) => {
                    if !exited {
                        let encoded;
                        let (bytes, linefeed) = match input {
                            InputWrite::Bytes {
                                ref request,
                                linefeed,
                            } => (request.as_slice(), linefeed),
                            InputWrite::ActionPaste(text) => {
                                let opts = termio.upgrade().as_ref().map_or_else(
                                    paste::Options::default,
                                    |termio| {
                                        paste::Options::from_terminal(
                                            termio::lock(termio).terminal(),
                                        )
                                    },
                                );
                                let Some(data) = paste::encode_action_paste(text, opts) else {
                                    emit(&events, &wake, IoEvent::ActionPasteNeedsBracketedMode);
                                    next = rx.try_recv().ok();
                                    continue;
                                };
                                encoded = data;
                                (encoded.as_slice(), false)
                            }
                        };
                        match write_request(&mut writer, bytes, linefeed) {
                            Ok(()) => wrote = true,
                            Err(err) => {
                                exited = true;
                                emit(&events, &wake, IoEvent::WriteFailed(err.to_string()));
                            }
                        }
                    }
                }
                Message::Theme(theme) => {
                    if !exited && let Err(err) = resize.theme(theme) {
                        exited = true;
                        emit(&events, &wake, IoEvent::WriteFailed(err.to_string()));
                    }
                }
                Message::Resize(size) => {
                    pending_resize = Some(size);
                    resize_retry = false;
                    if resize_at.is_none() {
                        resize_at = Some(Instant::now() + timings.resize_coalesce);
                    }
                }
                Message::FlushResize => {
                    if pending_resize.is_some() {
                        resize_at = Some(Instant::now());
                        break;
                    }
                }
                Message::StartSynchronizedOutput => {
                    sync_at = Some(Instant::now() + timings.sync_reset);
                }
                Message::SelectionScroll(active) => {
                    scroll_active = active;
                    if scroll_at.is_none() {
                        scroll_at = Some(Instant::now() + timings.selection_scroll);
                    }
                }
                Message::CompressScrollback => {
                    compression_at
                        .get_or_insert_with(|| Instant::now() + SCROLLBACK_COMPRESSION_INTERVAL);
                }
                Message::Shutdown => {
                    if wrote {
                        let _ = writer.flush();
                    }
                    return;
                }
            }
            next = rx.try_recv().ok();
        }

        if wrote && let Err(err) = writer.flush() {
            exited = true;
            emit(&events, &wake, IoEvent::WriteFailed(err.to_string()));
        }
    }
}

fn emit(events: &Sender<IoEvent>, wake: &impl Fn(), event: IoEvent) {
    let _ = events.send(event);
    wake();
}

/// Write one request, chunking and applying linefeed expansion.
fn write_request(
    writer: &mut (impl Write + ?Sized),
    data: &[u8],
    linefeed: bool,
) -> io::Result<()> {
    if !linefeed {
        for chunk in data.chunks(WRITE_CHUNK) {
            writer.write_all(chunk)?;
        }
        return Ok(());
    }

    // Slow path: expand every CR to CRLF without allocating. A write chunk is
    // flushed whenever the next byte pair would not fit.
    let mut buf = [0u8; WRITE_CHUNK];
    let mut len = 0;
    for &byte in data {
        let extra = usize::from(byte == b'\r');
        if len + 1 + extra > buf.len() {
            writer.write_all(&buf[..len])?;
            len = 0;
        }
        buf[len] = byte;
        len += 1;
        if extra == 1 {
            buf[len] = b'\n';
            len += 1;
        }
    }
    if len > 0 {
        writer.write_all(&buf[..len])?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;

    /// A writer that appends everything to a shared buffer.
    #[derive(Clone, Default)]
    struct SharedBuffer(Arc<Mutex<Vec<u8>>>);

    impl Write for SharedBuffer {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl SharedBuffer {
        fn take(&self) -> Vec<u8> {
            std::mem::take(&mut *self.0.lock().unwrap())
        }
    }

    struct SharedResize(Arc<Mutex<Vec<PtySize>>>);

    impl ResizeSink for SharedResize {
        fn resize(&self, size: PtySize) -> anyhow::Result<()> {
            self.0.lock().unwrap().push(size);
            Ok(())
        }
    }

    fn size(cols: u16) -> PtySize {
        PtySize {
            rows: 24,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        }
    }

    /// Poll the event receiver with a short sleep-free timeout.
    fn events(thread: &IoThread, count: usize, timeout: Duration) -> Vec<IoEvent> {
        let start = Instant::now();
        let mut out = Vec::new();
        while out.len() < count && start.elapsed() < timeout {
            if let Some(event) = thread.try_recv() {
                out.push(event);
            } else {
                std::thread::yield_now();
            }
        }
        out
    }

    #[test]
    fn blocked_pipe_holds_its_budget_until_the_write_completes() {
        struct Blocked(Sender<()>, Receiver<()>);
        impl Write for Blocked {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.0.send(()).unwrap();
                self.1.recv_timeout(Duration::from_secs(3)).unwrap();
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let (entered, writing) = mpsc::channel();
        let (resume, gate) = mpsc::channel();
        let io = IoThread::spawn(
            Box::new(Blocked(entered, gate)),
            SharedResize(Arc::default()),
            || {},
        )
        .unwrap();
        let mut bytes = Vec::with_capacity(16 * 1024 * 1024);
        bytes.push(b'a');
        io.write_owned(bytes, false).unwrap();
        writing.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(
            io.write(b"b", false).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        resume.send(()).unwrap();
        io.writer.wait_for_space();
        io.write(b"b", false).unwrap();
        writing.recv_timeout(Duration::from_secs(2)).unwrap();
        resume.send(()).unwrap();
    }

    #[test]
    fn full_input_mailbox_rejects_writes_but_accepts_shutdown() {
        let (tx, rx) = mpsc::channel();
        let writer = IoWriter {
            tx,
            budget: Arc::default(),
        };
        let clone = writer.clone();
        writer
            .queue_write(usize::MAX, || InputWrite::ActionPaste("pending".into()))
            .unwrap();
        assert_eq!(
            clone.write_raw(b"x").unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        writer.shutdown().unwrap();
        drop(rx.recv().unwrap());
        assert!(matches!(rx.recv().unwrap(), Message::Shutdown));
        clone.write_raw(b"x").unwrap();
    }

    #[test]
    fn writes_small_and_large_payloads_unchanged() {
        let buffer = SharedBuffer::default();
        let thread = IoThread::spawn(
            Box::new(buffer.clone()),
            SharedResize(Arc::default()),
            || {},
        )
        .unwrap();
        let writer = thread.writer();

        writer.write(b"small", false).unwrap();
        let large = vec![b'x'; WRITE_CHUNK * 2 + 7];
        writer.write(&large, false).unwrap();

        // Give the thread a moment to drain, then shut it down so the final
        // flush is observed.
        drop(thread);
        let mut expected = b"small".to_vec();
        expected.extend_from_slice(&large);
        assert_eq!(buffer.take(), expected);
    }

    #[test]
    fn linefeed_expands_cr_and_preserves_everything_else() {
        let buffer = SharedBuffer::default();
        let thread = IoThread::spawn(
            Box::new(buffer.clone()),
            SharedResize(Arc::default()),
            || {},
        )
        .unwrap();
        thread.writer().write(b"a\rb\r\nc", true).unwrap();
        thread.write_owned(b"\rraw".to_vec(), false).unwrap();
        thread.write_owned(b"\rpaste".to_vec(), true).unwrap();
        drop(thread);
        // Every CR becomes CRLF, including the CR of an existing CRLF; this
        // matches Ghostty's `Exec.queueWrite`, which replaces the byte rather
        // than the pair.
        assert_eq!(buffer.take(), b"a\r\nb\r\n\nc\rraw\r\npaste");
    }

    #[test]
    fn linefeed_expansion_spans_write_chunks() {
        let buffer = SharedBuffer::default();
        let thread = IoThread::spawn(
            Box::new(buffer.clone()),
            SharedResize(Arc::default()),
            || {},
        )
        .unwrap();
        // A chunk full of CRs exercises the flush-on-full branch.
        let input = vec![b'\r'; WRITE_CHUNK * 2 + 1];
        thread.writer().write(&input, true).unwrap();
        drop(thread);
        let out = buffer.take();
        assert_eq!(out.len(), input.len() * 2);
        assert!(out.chunks(2).all(|pair| pair == b"\r\n"));
    }

    #[test]
    fn resize_is_coalesced_to_the_latest_size() {
        let sizes = Arc::new(Mutex::new(Vec::new()));
        let thread = IoThread::spawn(
            Box::new(SharedBuffer::default()),
            SharedResize(Arc::clone(&sizes)),
            || {},
        )
        .unwrap();
        for cols in 1..=5 {
            thread.writer().resize(size(cols)).unwrap();
        }
        // Default coalescing is 25 ms; the burst must produce one resize.
        std::thread::sleep(Duration::from_millis(80));
        let applied = sizes.lock().unwrap().clone();
        assert_eq!(applied, [size(5)]);
        drop(thread);
    }

    #[test]
    fn attachment_flushes_the_latest_size_before_the_next_message() {
        let sizes = Arc::new(Mutex::new(Vec::new()));
        let thread = IoThread::spawn_with_timings(
            Box::new(SharedBuffer::default()),
            SharedResize(Arc::clone(&sizes)),
            || {},
            Timings {
                resize_coalesce: Duration::from_secs(60),
                ..Timings::default()
            },
        )
        .unwrap();
        thread.writer().resize(size(113)).unwrap();
        thread.writer().resize(size(91)).unwrap();
        thread.writer().flush_resize().unwrap();
        drop(thread);
        assert_eq!(*sizes.lock().unwrap(), [size(91)]);
    }

    #[test]
    fn failed_resize_is_retried_without_another_window_event() {
        struct FailOnce(Mutex<bool>, Sender<PtySize>);

        impl ResizeSink for FailOnce {
            fn resize(&self, size: PtySize) -> anyhow::Result<()> {
                let mut failed = self.0.lock().unwrap();
                if !*failed {
                    *failed = true;
                    anyhow::bail!("temporary resize failure");
                }
                self.1.send(size).unwrap();
                Ok(())
            }
        }

        let (tx, rx) = mpsc::channel();
        let thread = IoThread::spawn(
            Box::new(SharedBuffer::default()),
            FailOnce(Mutex::new(false), tx),
            || {},
        )
        .unwrap();
        thread.writer().resize(size(90)).unwrap();
        assert_eq!(rx.recv_timeout(Duration::from_secs(1)).unwrap(), size(90));
        assert!(thread.try_recv().is_none());
    }

    #[test]
    fn writer_does_not_keep_closed_terminal_alive() {
        use crate::terminal::terminal::{Options, Terminal};
        let io =
            IoThread::spawn(Box::new(io::sink()), SharedResize(Arc::default()), || {}).unwrap();
        let terminal = Terminal::init(Options::default()).unwrap();
        let state = Arc::new(Mutex::new(Termio::new(
            Box::new(terminal),
            io.writer(),
            None,
            None,
            false,
        )));
        let weak = Arc::downgrade(&state);
        io.install_termio(&state).unwrap();
        drop(state);
        assert!(weak.upgrade().is_none());
        drop(io);
    }

    #[test]
    fn terminal_answers_primary_device_attributes_only() {
        use crate::terminal::terminal::{Options, Terminal};

        let buffer = SharedBuffer::default();
        let io = IoThread::spawn(
            Box::new(buffer.clone()),
            SharedResize(Arc::default()),
            || {},
        )
        .unwrap();
        let terminal = Terminal::init(Options::default()).unwrap();
        let mut termio = Termio::new(
            Box::new(terminal),
            io.writer(),
            None,
            Some(&crate::config::Config::default()),
            false,
        );

        termio.feed(b"\x1b[");
        termio.feed(b"c\x1b[0c\x1b[1c\x1b[>c\x1b[=c\x1b[?62;22c");
        drop(io);
        assert_eq!(buffer.take(), b"\x1b[?62;22c\x1b[?62;22c");
    }

    #[test]
    fn scheme_queries_and_notifications_follow_theme_defaults() {
        use crate::terminal::terminal::Terminal;
        let buffer = SharedBuffer::default();
        let io = IoThread::spawn(
            Box::new(buffer.clone()),
            SharedResize(Arc::default()),
            || {},
        )
        .unwrap();
        let mut config = crate::config::Config::default();
        let mut termio = Termio::new(
            Box::new(Terminal::init(Default::default()).unwrap()),
            io.writer(),
            None,
            Some(&config),
            false,
        );
        termio.apply_theme(&crate::session::Theme::from_config(&config));
        termio.feed(b"\x1b[?996n\x1b[?2031h");
        config.colors.background = crate::terminal::color::RGB::new(255, 255, 255);
        let theme = crate::session::Theme::from_config(&config);
        termio.apply_theme(&theme);
        termio.apply_theme(&theme);
        drop(io);
        assert_eq!(buffer.take(), b"\x1b[?997;1n\x1b[?997;2n");
    }

    #[test]
    fn terminal_resize_reports_grid_and_pixel_only_changes() {
        use crate::terminal::terminal::{CellSizePx, Options, Resize, Terminal};

        let buffer = SharedBuffer::default();
        let io = IoThread::spawn(
            Box::new(buffer.clone()),
            SharedResize(Arc::default()),
            || {},
        )
        .unwrap();
        let terminal = Terminal::init(Options::default()).unwrap();
        let mut termio = Termio::new(Box::new(terminal), io.writer(), None, None, false);
        termio.feed(b"\x1b[?2048h");
        for cell in [
            CellSizePx {
                width: 7,
                height: 14,
            },
            CellSizePx {
                width: 9,
                height: 18,
            },
        ] {
            termio
                .resize(Resize {
                    cols: 60,
                    rows: 20,
                    cell_size_px: Some(cell),
                })
                .unwrap();
        }
        termio.feed(b"\x1b[18t\x1b[16t");
        drop(io);
        let bytes = buffer.take();
        assert!(
            bytes.ends_with(
                b"\x1b[48;20;60;280;420t\x1b[48;20;60;360;540t\x1b[8;20;60t\x1b[6;18;9t"
            )
        );
    }

    #[test]
    fn synchronized_output_resets_once_after_the_deadline() {
        let thread = IoThread::spawn_with_timings(
            Box::new(SharedBuffer::default()),
            SharedResize(Arc::default()),
            || {},
            Timings {
                sync_reset: Duration::from_millis(5),
                ..Timings::default()
            },
        )
        .unwrap();
        thread.writer().start_synchronized_output().unwrap();
        let got = events(&thread, 1, Duration::from_millis(500));
        assert_eq!(got, [IoEvent::ResetSynchronizedOutput]);
        // Only one reset per arming.
        assert!(events(&thread, 1, Duration::from_millis(20)).is_empty());
    }

    #[test]
    fn selection_scroll_ticks_until_stopped() {
        let thread = IoThread::spawn_with_timings(
            Box::new(SharedBuffer::default()),
            SharedResize(Arc::default()),
            || {},
            Timings {
                selection_scroll: Duration::from_millis(5),
                ..Timings::default()
            },
        )
        .unwrap();
        thread.writer().selection_scroll(true).unwrap();
        let active = events(&thread, 2, Duration::from_millis(500));
        assert!(
            active
                .iter()
                .all(|event| *event == IoEvent::SelectionScrollTick(true))
        );

        thread.writer().selection_scroll(false).unwrap();
        let stopped = events(&thread, 3, Duration::from_millis(500));
        assert!(stopped.contains(&IoEvent::SelectionScrollTick(false)));
    }

    #[test]
    fn shutdown_joins_and_rejects_later_writes() {
        let thread = IoThread::spawn(
            Box::new(SharedBuffer::default()),
            SharedResize(Arc::default()),
            || {},
        )
        .unwrap();
        let writer = thread.writer();
        drop(thread);
        let err = writer.write(b"late", false).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::BrokenPipe);
    }
}
