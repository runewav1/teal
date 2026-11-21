//! Terminal IO writer thread.
//!
//! A port of Ghostty's `src/termio/Thread.zig`. The reader side (the VT parser
//! and terminal state) stays on the application thread for now; this module
//! covers what upstream's `Thread` adds around it:
//!
//! - a typed mailbox for PTY writes and mode changes,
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
//! - The mailbox is MPSC (any producer) rather than SPSC. Input volume is
//!   small and bounded by user actions, so the extra synchronization is not
//!   measurable.
//! - Upstream caches DEC linefeed mode in the thread and sends a separate
//!   message when it changes. Because the parser lives on another thread here,
//!   each write carries its resolved mode so effects emitted mid-parse cannot
//!   race the cache.
//! - Upstream notifies the renderer after every drain because its parser runs
//!   on this thread. Mina's parser still runs on the application thread, which
//!   already requests its own redraw, so only timer events wake the host.
//! - Mailbox messages that mutate terminal state upstream (`clear_screen`,
//!   `scroll_viewport`, `change_config`, `focused`, `size_report`,
//!   `jump_to_prompt`, clipboard grants) are applied directly on the
//!   application thread here, because the terminal still lives there. They
//!   move onto this thread when `Termio.zig` is ported.
//! - After a write error the thread stops writing and reports
//!   [`IoEvent::WriteFailed`], mirroring upstream's `exited` flag and its
//!   drain-and-ignore mailbox mode. It still accepts `Shutdown`.

use std::io::{self, Write};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::pty::PtySize;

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
    /// The synchronized-output watchdog expired. The host must clear mode 2026
    /// and release the render hold.
    ResetSynchronizedOutput,
    /// One selection auto-scroll tick; `true` while the drag is still active.
    SelectionScrollTick(bool),
    /// Applying a coalesced resize failed.
    ResizeFailed(String),
    /// Writing to the PTY failed; further writes are dropped.
    WriteFailed(String),
}

/// A sink that applies PTY size changes.
pub trait ResizeSink: Send + 'static {
    /// Resize the child's terminal.
    fn resize(&self, size: PtySize) -> anyhow::Result<()>;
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

/// One mailbox message.
#[derive(Debug)]
enum Message {
    /// Write bytes to the child.
    Write {
        request: WriteRequest,
        /// Whether CR bytes are expanded to CRLF (DEC linefeed mode).
        linefeed: bool,
    },
    /// Request a coalesced PTY resize.
    Resize(PtySize),
    /// (Re)arm the synchronized-output watchdog.
    StartSynchronizedOutput,
    /// Start or stop the selection auto-scroll timer.
    SelectionScroll(bool),
    /// Stop the loop and join.
    Shutdown,
}

/// Handle for sending work to an [`IoThread`].
///
/// Cheap to clone; every clone shares the same channel. Sends never block.
#[derive(Clone, Debug)]
pub struct IoWriter {
    tx: Sender<Message>,
}

impl IoWriter {
    /// Write input to the child, expanding CR to CRLF when `linefeed` is on.
    pub fn write(&self, data: &[u8], linefeed: bool) -> io::Result<()> {
        self.send(Message::Write {
            request: WriteRequest::new(data),
            linefeed,
        })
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

    /// Arm the synchronized-output watchdog.
    pub fn start_synchronized_output(&self) -> io::Result<()> {
        self.send(Message::StartSynchronizedOutput)
    }

    /// Start (`true`) or stop (`false`) selection auto-scrolling.
    pub fn selection_scroll(&self, active: bool) -> io::Result<()> {
        self.send(Message::SelectionScroll(active))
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
            .name("mina-io".into())
            .spawn(move || run(writer, resize, wake, event_tx, rx, timings))?;
        Ok(Self {
            writer: IoWriter { tx },
            events,
            handle: Some(handle),
        })
    }

    /// A cloneable handle for producers.
    pub fn writer(&self) -> IoWriter {
        self.writer.clone()
    }

    /// Take the next event without blocking.
    pub fn try_recv(&self) -> Option<IoEvent> {
        self.events.try_recv().ok()
    }
}

impl Drop for IoThread {
    fn drop(&mut self) {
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
    let mut exited = false;
    let mut pending_resize: Option<PtySize> = None;
    let mut resize_at: Option<Instant> = None;
    let mut sync_at: Option<Instant> = None;
    let mut scroll_active = false;
    let mut scroll_at: Option<Instant> = None;

    loop {
        // Fire every timer that is due. The loop re-reads the clock so a long
        // batch of messages cannot postpone a timer indefinitely.
        let now = Instant::now();
        if resize_at.is_some_and(|at| at <= now) {
            resize_at = None;
            if let Some(size) = pending_resize.take()
                && let Err(err) = resize.resize(size)
            {
                emit(&events, &wake, IoEvent::ResizeFailed(err.to_string()));
            }
        }
        if sync_at.is_some_and(|at| at <= now) {
            sync_at = None;
            emit(&events, &wake, IoEvent::ResetSynchronizedOutput);
        }
        if scroll_at.is_some_and(|at| at <= now) {
            emit(&events, &wake, IoEvent::SelectionScrollTick(scroll_active));
            scroll_at = scroll_active.then(|| Instant::now() + timings.selection_scroll);
        }

        // Sleep until the next timer or a message, whichever comes first.
        let next = [resize_at, sync_at, scroll_at].into_iter().flatten().min();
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
                Message::Write { request, linefeed } => {
                    if !exited {
                        match write_request(&mut writer, request.as_slice(), linefeed) {
                            Ok(()) => wrote = true,
                            Err(err) => {
                                exited = true;
                                emit(&events, &wake, IoEvent::WriteFailed(err.to_string()));
                            }
                        }
                    }
                }
                Message::Resize(size) => {
                    pending_resize = Some(size);
                    if resize_at.is_none() {
                        resize_at = Some(Instant::now() + timings.resize_coalesce);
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
        drop(thread);
        // Every CR becomes CRLF, including the CR of an existing CRLF; this
        // matches Ghostty's `Exec.queueWrite`, which replaces the byte rather
        // than the pair.
        assert_eq!(buffer.take(), b"a\r\nb\r\n\nc");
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
