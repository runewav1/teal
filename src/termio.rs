//! Terminal IO state owned by the IO thread.
//!
//! A port of Ghostty's `src/termio/Termio.zig`. The VT parser and the terminal
//! state live together so the IO thread can drain PTY bytes and parse them
//! without waking the application thread for every read. The application
//! thread shares this state through a mutex: it takes the lock to build the
//! render state, answer input queries, and apply user actions.
//!
//! Keeping the stream next to the terminal also preserves the handler
//! invariant: the stream's handler holds a pointer to the terminal, so the
//! stream must be dropped first.
//!
//! # Divergence from Ghostty
//!
//! - Ghostty's `Termio` also owns the backend process and the reader. Mina
//!   keeps the PTY reader on its own thread and feeds chunks into the IO
//!   thread's mailbox; the parser still runs only on the IO thread. Merging
//!   the reader into the IO loop is a later step.

use std::sync::{Mutex, PoisonError};

use crate::config::Config;
use crate::effects::{self, HostEvent};
use crate::io_thread::IoWriter;
use crate::terminal::stream;
use crate::terminal::stream_terminal;
use crate::terminal::terminal::Terminal;

/// The VT parser and terminal state shared by the IO and application threads.
pub(crate) struct Termio {
    // The stream's handler points into `terminal`, so it must drop first.
    stream: stream_terminal::Stream,
    terminal: Box<Terminal>,
    /// Set when bytes were parsed since the last render-state update.
    dirty: bool,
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
    ) -> Self {
        let mut handler = terminal.vt_handler();
        handler.set_write_pty_hook(move |data| {
            // Effect replies (DSR, DA, clipboard) are never linefeed
            // translated, matching Ghostty's queueWrite(..., false).
            let _ = writer.write_raw(data);
        });
        handler.terminfo_name = terminfo_name;
        match config {
            Some(config) => effects::install(&mut handler, config),
            // Even a bare session must report synchronized-output holds so
            // rendering can pause and the watchdog can run.
            None => effects::install_render_hold(&mut handler),
        }
        let mut options = stream::Options::new(handler);
        options.allocator = true;
        let stream = stream_terminal::Stream::new(options);

        Self {
            stream,
            terminal,
            dirty: false,
        }
    }

    /// Parse bytes read from the PTY.
    pub(crate) fn feed(&mut self, bytes: &[u8]) {
        self.stream.next_slice(bytes);
        self.dirty = true;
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

    /// Move handler effects into the host queue.
    pub(crate) fn take_events(&mut self) -> Vec<HostEvent> {
        effects::take_events(&mut self.stream.handler)
    }

    /// Apply handler-side configuration after a reload.
    pub(crate) fn apply_config(&mut self, config: &Config) {
        effects::apply_config(&mut self.stream.handler, config);
    }

    /// Clear synchronized output (mode 2026) after the watchdog expires.
    ///
    /// Returns whether the mode was actually set.
    pub(crate) fn reset_synchronized_output(&mut self) -> bool {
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
