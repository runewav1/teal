//! Shared terminal IO state.
//!
//! A port of Ghostty's `src/termio/Termio.zig`. The VT parser and the terminal
//! state live together so the PTY reader can parse directly from its read
//! buffer. The application accesses this state through a mutex to build the
//! render state, answer input queries, and apply user actions.
//!
//! Keeping the stream next to the terminal also preserves the handler
//! invariant: the stream's handler holds a pointer to the terminal, so the
//! stream must be dropped first.
//!
//! # Divergence from Ghostty
//!
//! - Ghostty's `Termio` also owns the backend process and the reader. Teal's
//!   session owns the process and runs PTY reads and writes on separate threads.

use std::sync::{Mutex, PoisonError};

use crate::attachment::queue::UpdateSender;
use crate::config::Config;
use crate::effects::{self, HostEvent};
use crate::input::clipboard::{self, PasteOffer};
use crate::io_thread::IoWriter;
use crate::session::{TerminalUpdate, Viewer};
use crate::terminal::device_status::{self, ColorScheme};
use crate::terminal::mem::{self, DecommitMode};
use crate::terminal::modes::Mode;
use crate::terminal::pagelist::{CompressionMode, IncrementalCompressionResult, MemoryUsage};
use crate::terminal::paste;
use crate::terminal::screen_set::Key;
use crate::terminal::size_report;
use crate::terminal::snapshot;
use crate::terminal::stream;
use crate::terminal::stream_terminal;
use crate::terminal::sys::{RandomIo, RandomSecureError};
use crate::terminal::terminal::{Resize, ResizeError, Terminal};

pub(crate) const ATTACH_CONTINUATION_LIMIT: usize = 64 * 1024;

struct ClipboardEntropy;

// Report the applied theme, independent of temporary application OSC overrides.
fn color_scheme(terminal: &Terminal) -> Option<ColorScheme> {
    let background = terminal.colors.background.default?;
    Some(if background.perceived_luminance() > 0.5 {
        ColorScheme::Light
    } else {
        ColorScheme::Dark
    })
}

impl RandomIo for ClipboardEntropy {
    fn random_secure(&self, bytes: &mut [u8]) -> Result<(), RandomSecureError> {
        getrandom::fill(bytes).map_err(|_| RandomSecureError::EntropyUnavailable)
    }
}

/// The VT parser and terminal state shared by the reader, IO and application threads.
pub(crate) struct Termio {
    // The stream's handler points into `terminal`, so it must drop first.
    stream: stream_terminal::Stream,
    terminal: Box<Terminal>,
    /// Set when bytes were parsed since the last render-state update.
    dirty: bool,
    updates: Option<(Viewer, UpdateSender)>,
    writer: IoWriter,
    scrollback_compression: bool,
    compression_started_at: Option<u64>,
    compressed_activity: Option<u64>,
    last_cold_page: Option<u64>,
}

// SAFETY: every raw pointer inside `Terminal` is an owning pointer into memory
// allocated for this terminal; pages free their own backing storage on drop,
// and no pointer aliases memory outside the terminal. The stream's handler
// points at the `Box<Terminal>` allocation, which stays put when `Termio`
// moves because the pointee is heap-allocated. The handler's host state, PTY
// hook, and entropy source are `Send`/`Sync`, so those owning pointers are the
// only `!Send` members. After construction, all access goes through the mutex
// below, and `Session` never lets a reference into the terminal escape the
// guard.
unsafe impl Send for Termio {}

impl Termio {
    /// Build the parser around an initialized terminal.
    pub(crate) fn new(
        mut terminal: Box<Terminal>,
        writer: IoWriter,
        terminfo_name: Option<Vec<u8>>,
        config: Option<&Config>,
        track_continuation: bool,
    ) -> Self {
        // SAFETY: the terminal is boxed and stays at this address inside
        // `Termio` for as long as the handler and stream exist.
        let mut handler = unsafe { terminal.vt_handler() };
        handler.random_io = Some(&ClipboardEntropy);
        // OpenConsole waits for DA1 when returning from VT passthrough.
        handler.primary_device_attributes_report = true;
        let reply_writer = writer.clone();
        handler.set_write_pty_hook(move |data| {
            // Effect replies (DSR, DA, clipboard) are never linefeed
            // translated, matching Ghostty's queueWrite(..., false).
            let _ = reply_writer.write_raw(data);
        });
        handler.terminfo_name = terminfo_name;
        handler.effects.color_scheme = Some(|handler| color_scheme(handler.terminal()));
        handler.effects.size = Some(|handler| {
            let terminal = handler.terminal();
            Some(size_report::Size {
                rows: terminal.rows,
                columns: terminal.cols,
                cell_width: terminal.width_px / u32::from(terminal.cols),
                cell_height: terminal.height_px / u32::from(terminal.rows),
            })
        });
        match config {
            Some(config) => effects::install(&mut handler, config),
            // Even a bare session must report synchronized-output holds so
            // rendering can pause and the watchdog can run.
            None => effects::install_render_hold(&mut handler),
        }
        let mut options = stream::Options::new(handler);
        options.allocator = true;
        options.continuation_max_bytes = track_continuation.then_some(ATTACH_CONTINUATION_LIMIT);
        let stream = stream_terminal::Stream::new(options);

        Self::from_stream(stream, terminal, writer, config)
    }

    pub(crate) fn from_viewer(
        viewer: crate::attachment::ViewerTerminal,
        writer: IoWriter,
        config: &Config,
    ) -> Self {
        let (mut stream, mut terminal) = viewer.into_parts();
        stream.handler_mut().rebind_terminal(&mut terminal);
        effects::install_viewer(stream.handler_mut());
        Self::from_stream(stream, terminal, writer, Some(config))
    }

    fn from_stream(
        stream: stream_terminal::Stream,
        terminal: Box<Terminal>,
        writer: IoWriter,
        config: Option<&Config>,
    ) -> Self {
        Self {
            stream,
            terminal,
            dirty: false,
            updates: None,
            writer,
            scrollback_compression: config
                .is_none_or(|config| config.terminal.scrollback_compression),
            compression_started_at: None,
            compressed_activity: None,
            last_cold_page: None,
        }
    }

    /// Parse bytes read from the PTY.
    /// Refresh the stream's terminal pointer before handler code runs.
    ///
    /// Terminal access through `terminal()` or `terminal_mut()` invalidates
    /// the pointer stored by the handler, so it is re-derived at each entry.
    fn rebind_handler(&mut self) {
        self.stream
            .handler_mut()
            .rebind_terminal(&mut self.terminal);
    }

    pub(crate) fn feed(&mut self, bytes: &[u8]) {
        // The viewer can consume this read while the host parses it. Both
        // publication and parsing happen under the same lock as resize.
        self.publish_update(|| TerminalUpdate::Output(bytes.into()));
        self.stream.next_slice_with(bytes, &mut self.terminal);
        self.dirty = true;
        if self.scrollback_compression && mem::can_reclaim(DecommitMode::Strict) {
            let pages = &mut self
                .terminal
                .screens
                .get_mut(Key::Primary)
                .expect("primary screen")
                .pages;
            pages.compress_newly_cold(&mut self.last_cold_page);
        }
        self.schedule_scrollback_compression();
    }

    /// Resize through the handler so negotiated size reports and the release
    /// of synchronized output follow the same path as other terminal effects.
    pub(crate) fn resize(&mut self, size: Resize) -> Result<(), ResizeError> {
        self.resize_for_snapshot(size)?;
        self.publish_update(|| TerminalUpdate::Resize(size));
        Ok(())
    }

    pub(crate) fn resize_for_snapshot(&mut self, size: Resize) -> Result<(), ResizeError> {
        self.rebind_handler();
        self.stream.handler.resize(size)
    }

    pub(crate) fn resize_viewer(&mut self, size: Resize) -> Result<(), ResizeError> {
        self.resize(size)?;
        self.dirty = true;
        Ok(())
    }

    pub(crate) fn begin_history(&self) -> snapshot::HistoryStreamDecoder {
        snapshot::HistoryStreamDecoder::new(
            &self.terminal,
            snapshot::DecodeOptions {
                compress_history: true,
                ..Default::default()
            },
        )
    }

    /// Restore a complete unit without holding the lock during network reads.
    pub(crate) fn apply_history_unit(
        &mut self,
        decoder: &mut snapshot::HistoryStreamDecoder,
        bytes: &[u8],
    ) -> anyhow::Result<bool> {
        let more = decoder
            .apply(bytes, &mut self.terminal)
            .map_err(|error| anyhow::anyhow!("failed to restore terminal history: {error:?}"))?;
        self.rebind_handler();
        self.dirty = true;
        Ok(more)
    }

    pub(crate) fn set_updates(&mut self, viewer: Viewer, sender: UpdateSender) {
        self.updates = Some((viewer, sender));
    }

    pub(crate) fn has_viewer(&self, viewer: &Viewer) -> bool {
        self.updates
            .as_ref()
            .is_some_and(|(current, sender)| current.same_as(viewer) && sender.is_connected())
    }

    pub(crate) fn has_active_viewer(&self) -> bool {
        self.updates
            .as_ref()
            .is_some_and(|(_, sender)| sender.is_connected())
    }

    pub(crate) fn detach_viewer(&mut self, viewer: &Viewer) {
        if self
            .updates
            .as_ref()
            .is_some_and(|(current, _)| current.same_as(viewer))
        {
            self.updates = None;
        }
    }

    pub(crate) fn close_viewer(&mut self) {
        self.updates = None;
    }

    pub(crate) fn backpressure(&self) -> Option<crate::attachment::queue::Backpressure> {
        self.updates
            .as_ref()
            .and_then(|(_, sender)| sender.backpressure())
    }

    pub(crate) fn attach_snapshot_with(
        &mut self,
        on_ready: impl FnMut(Vec<u8>),
    ) -> anyhow::Result<crate::attachment::EncodedSnapshot> {
        let mut suffix = Vec::new();
        self.stream
            .write_continuation(&mut suffix)
            .map_err(|error| {
                anyhow::anyhow!("terminal continuation unavailable for attach: {error:?}")
            })?;
        let mut bytes = Vec::new();
        let ready_len = snapshot::encode_split_with(
            &mut bytes,
            &mut self.terminal,
            snapshot::EncodeOptions {
                continuation: snapshot::Continuation::Bytes(suffix),
            },
            on_ready,
        )
        .map_err(|error| anyhow::anyhow!("failed to encode terminal snapshot: {error:?}"))?;
        Ok(crate::attachment::EncodedSnapshot { bytes, ready_len })
    }

    fn publish_update(&mut self, update: impl FnOnce() -> TerminalUpdate) {
        if let Some((_, sender)) = &self.updates
            && !sender.push(update)
        {
            self.updates = None;
        }
    }

    /// Whether parsed bytes have not reached the render state yet.
    pub(crate) const fn dirty(&self) -> bool {
        self.dirty
    }

    /// Mark the render state as caught up.
    pub(crate) const fn clear_dirty(&mut self) {
        self.dirty = false;
    }

    /// Read the terminal state.
    pub(crate) const fn terminal(&self) -> &Terminal {
        &self.terminal
    }

    /// Mutate the terminal state.
    pub(crate) const fn terminal_mut(&mut self) -> &mut Terminal {
        &mut self.terminal
    }

    /// Offer MIME types to a program that negotiated paste events.
    pub(crate) fn offer_clipboard_paste(&mut self, offer: PasteOffer) -> bool {
        self.rebind_handler();
        let handler = &mut self.stream.handler;
        if !handler.terminal().modes.get(Mode::KittyPasteEvents)
            || handler.effects.clipboard_read.is_none()
        {
            return false;
        }
        let contents: Vec<_> = clipboard::mimes(offer.formats)
            .map(|mime| crate::terminal::clipboard::Content { mime, data: &[] })
            .collect();
        if contents.is_empty() {
            return false;
        }
        let request = paste::Request {
            source: paste::Source::default(),
            contents: paste::Contents::Memory(&contents),
            allow_unsafe: false,
        };
        match handler.paste_with_token(request) {
            Ok((_, Some(token))) => {
                effects::remember_paste(handler, token, offer);
                true
            }
            Ok(_) => false,
            Err(error) => {
                eprintln!("teal: clipboard paste event failed: {error:?}");
                false
            }
        }
    }

    /// Move handler effects into the host queue.
    pub(crate) fn take_events(&mut self) -> Vec<HostEvent> {
        effects::take_events(&mut self.stream.handler)
    }

    pub(crate) fn has_host_events(&self) -> bool {
        effects::has_events(&self.stream.handler)
    }

    /// Apply handler-side configuration after a reload.
    pub(crate) fn apply_config(&mut self, config: &Config) {
        effects::apply_config(&mut self.stream.handler, config);
        self.scrollback_compression = config.terminal.scrollback_compression;
    }

    pub(crate) fn update_theme(&mut self, theme: &crate::session::Theme) {
        self.apply_theme(theme);
        self.publish_update(|| TerminalUpdate::Theme(theme.clone()));
    }

    pub(crate) fn apply_viewer_theme(&mut self, theme: &crate::session::Theme) {
        theme.apply(&mut self.terminal);
        self.dirty = true;
    }

    pub(crate) fn apply_theme(&mut self, theme: &crate::session::Theme) {
        let before = color_scheme(&self.terminal);
        self.apply_viewer_theme(theme);
        if self.terminal.modes.get(Mode::ReportColorScheme)
            && let Some(after) = color_scheme(&self.terminal)
            && Some(after) != before
        {
            let mut report =
                String::with_capacity(device_status::MAX_COLOR_SCHEME_REPORT_ENCODE_SIZE);
            device_status::encode_color_scheme_report(&mut report, after);
            let _ = self.writer.write_raw(report.as_bytes());
        }
    }

    pub(crate) fn schedule_scrollback_compression(&mut self) {
        if !self.scrollback_compression
            || self.compression_started_at.is_some()
            || !mem::can_reclaim(DecommitMode::Strict)
        {
            return;
        }
        let pages = &self
            .terminal
            .screens
            .get(Key::Primary)
            .expect("primary screen")
            .pages;
        let activity = pages.compression_activity();
        if pages.total_rows() > usize::from(pages.rows)
            && self.compressed_activity != Some(activity)
            && self.writer.compress_scrollback().is_ok()
        {
            self.compression_started_at = Some(activity);
        }
    }

    /// Runs on the IO thread, compressing at most one page per timer tick.
    pub(crate) fn compress_scrollback_step(&mut self) -> bool {
        if self.scrollback_compression {
            let pages = &mut self
                .terminal
                .screens
                .get_mut(Key::Primary)
                .expect("primary screen")
                .pages;
            if pages.compress(CompressionMode::Incremental) == IncrementalCompressionResult::Pending
            {
                return true;
            }
            // A viewport move during a sweep may expose pages the sweep
            // already skipped. Check again if activity changed.
            self.compressed_activity = self.compression_started_at.take();
            self.schedule_scrollback_compression();
        } else {
            self.compression_started_at = None;
        }
        false
    }

    pub(crate) fn scrollback_memory(&self) -> MemoryUsage {
        self.terminal
            .screens
            .get(Key::Primary)
            .expect("primary screen")
            .pages
            .memory_usage()
    }

    /// Clear synchronized output (mode 2026) after the watchdog expires.
    ///
    /// Returns whether the mode was actually set.
    pub(crate) fn reset_synchronized_output(&mut self) -> bool {
        self.rebind_handler();
        self.stream.handler.reset_synchronized_output()
    }
}

/// Lock a shared termio, recovering the guard if a parser panic poisoned it.
///
/// The terminal is a best-effort UI surface: dropping the panic would leave
/// the window blank, while continuing with a possibly partial parse is the
/// same tradeoff Ghostty makes for a failing terminal thread.
pub(crate) fn lock(termio: &Mutex<Termio>) -> std::sync::MutexGuard<'_, Termio> {
    termio.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Wait for room before acquiring the terminal for a sequenced update. The
/// lock stays free during backpressure, so detach and snapshot can still run.
pub(crate) fn lock_for_update(termio: &Mutex<Termio>) -> std::sync::MutexGuard<'_, Termio> {
    loop {
        let guard = lock(termio);
        let Some(wait) = guard.backpressure() else {
            return guard;
        };
        drop(guard);
        wait.wait();
    }
}
