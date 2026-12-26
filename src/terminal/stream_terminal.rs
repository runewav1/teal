//! A stream handler that applies VT actions to a [`Terminal`].
//!
//! This is a port of `src/terminal/stream_terminal.zig`. It wires the
//! [`stream::Stream`] state machine to terminal state and encodes every
//! response the terminal is expected to write back to the pty.
//!
//! # Effects
//!
//! By default a handler is *read-only* with respect to the outside world: it
//! mutates terminal state and silently ignores sequences that need a reply or
//! another side effect. An embedder installs callbacks in [`Effects`] to
//! receive bells, titles, notifications, clipboard requests, size queries,
//! and so on. The callbacks mirror Ghostty's `*const fn (*Handler, ...)`
//! pointers: each receives the handler, so it can read terminal state, and is
//! only valid for the duration of the call.
//!
//! # Divergence from Ghostty
//!
//! - [`Handler`] stores the terminal as a raw pointer, matching upstream's
//!   `*Terminal`. The safety contract is on [`Handler::new`]: the terminal
//!   must outlive the handler and every stream that owns it.
//! - Effects are function pointers rather than closures, again matching
//!   upstream. The types of the payload arguments use the ported value types
//!   (`&[u8]` instead of sentinel slices, owned `Vec<u8>` in actions).
//! - The Zig `Effects` struct initializes every callback with `null`;
//!   [`Effects::READONLY`] is the equivalent constant and the [`Default`]
//!   implementation.
//! - `terminfo_name` owns its bytes. Ghostty borrows a caller-owned slice, but
//!   an owned value keeps the handler lifetime-free and behaves identically.
//! - XTGETTCAP values come from the ported Ghostty terminfo capability table;
//!   the special `TN` key is answered from [`Handler::terminfo_name`] and is
//!   never reported from the static table.
//! - The Kitty clipboard (OSC 5522) read/write transactions are fully
//!   implemented on top of the ported `kitty::clipboard` modules, including
//!   session password grants and one-time paste-event passwords.
//! - Clipboard replies are encoded into a local buffer and written through
//!   `write_pty` after the synchronous callback returns. The callback contract
//!   is unchanged: replies must happen before returning, and a missing reply
//!   is answered as an empty clipboard (OSC 52) or a denial (OSC 5522).
//! - Allocation failures panic in this port, so Ghostty's `Allocator.Error`
//!   paths (and `semantic_failure` on out-of-memory) are represented but can
//!   only be reached through terminal operations that report an error.
//! - The in-band size report on [`Handler::resize`] uses the resize request's
//!   pixel geometry, matching upstream; mode 2048 enable/report uses the
//!   `size` effect because no resize is happening.

use crate::terminal::ansi;
use crate::terminal::apc;
use crate::terminal::clipboard;
use crate::terminal::color;
use crate::terminal::csi;
use crate::terminal::dcs;
use crate::terminal::device_attributes;
use crate::terminal::device_status;
use crate::terminal::kitty;
use crate::terminal::kitty::clipboard as kitty_clipboard;
use crate::terminal::kitty::color as kitty_color;
use crate::terminal::kitty::dnd as kitty_dnd;
use crate::terminal::modes;
use crate::terminal::osc;
use crate::terminal::paste as paste_pkg;
use crate::terminal::size_report;
use crate::terminal::stream;
use crate::terminal::sys;
use crate::terminal::terminal::{self, Terminal};
use crate::terminal::terminfo;
use crate::terminal::xt_checksum;

/// A [`stream::Stream`] that applies actions to a [`Terminal`].
pub type Stream = stream::Stream<Handler>;

/// Create a stream configured for terminal handling.
pub fn init(options: stream::Options<Handler>) -> Stream {
    Stream::init(options)
}

impl stream::Stream<Handler> {
    /// Feed `input` after rebinding the handler to `terminal`.
    ///
    /// This is the safe way to use a terminal stream after any other access to
    /// the terminal, such as rendering or snapshotting, which would otherwise
    /// invalidate the stream's stored pointer.
    pub fn next_slice_with(&mut self, input: &[u8], terminal: &mut Terminal) {
        self.handler_mut().rebind_terminal(terminal);
        self.next_slice(input);
    }
}

/// The kind of a semantic prompt lifecycle event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SemanticPromptKind {
    /// Never reported. Present so a zeroed value is distinguishable.
    Invalid,
    /// The shell started drawing a prompt.
    PromptStart,
    /// The prompt is drawn and the user can type.
    InputStart,
    /// The user submitted the command and it runs.
    OutputStart,
    /// The command finished.
    CommandEnd,
}

/// Which prompt is starting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SemanticPromptPromptKind {
    /// The main prompt. Used when the shell doesn't say.
    #[default]
    Primary,
    /// A prompt drawn at the right edge of the line.
    Right,
    /// A prompt at the start of an extra line of a multi-line command.
    Continuation,
    /// Another prompt for an extra input line (e.g. bash `PS2`).
    Secondary,
}

/// A shell integration event passed to the `semantic_prompt` effect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SemanticPrompt {
    pub kind: SemanticPromptKind,
    pub prompt_kind: SemanticPromptPromptKind,
    pub exit_code: Option<i32>,
    pub command: Vec<u8>,
    pub err: Vec<u8>,
}

/// A request from the running program to resize the window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResizeWindow {
    /// Resize the text area to rows/columns. Zero means "keep".
    Grid(stream::ResizeWindow),
}

/// A sequence this library does not implement, passed to `unknown_sequence`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnknownSequence {
    /// An APC sequence whose identifier is not implemented.
    Apc { content: Vec<u8>, truncated: bool },
    /// An OSC sequence whose number is not implemented.
    Osc(osc::Unknown),
}

/// A paste request; see `terminal::paste`.
pub use crate::terminal::paste::Request as Paste;

/// Failure from [`Handler::paste`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PasteError {
    /// No `write_pty` effect is set, so nothing can be written.
    NoWritePty,
    /// The data could inject commands and `allow_unsafe` was false.
    UnsafePaste,
    /// The contents reader failed.
    ReadFailed,
    /// Secure entropy for a paste event was unavailable.
    EntropyUnavailable,
}

/// The size of the chunks a paste streams to `write_pty`.
pub const PASTE_CHUNK_SIZE: usize = 4096;

/// Callbacks for effects with observable results outside terminal state.
///
/// Every callback is optional. The default, [`Effects::READONLY`], ignores all
/// outside effects and leaves only terminal state changes.
#[derive(Clone, Copy)]
pub struct Effects {
    /// Write data back to the pty.
    pub write_pty: Option<fn(&mut Handler, &[u8])>,

    /// Ring the bell.
    pub bell: Option<fn(&mut Handler)>,

    /// Show a desktop notification (OSC 9 / OSC 777).
    pub desktop_notification: Option<fn(&mut Handler, &stream::ShowDesktopNotification)>,

    /// Drag and drop protocol state changed.
    pub drag_and_drop: Option<fn(&mut Handler, kitty_dnd::Event)>,

    /// Answer a color scheme query (`CSI ? 996 n`).
    pub color_scheme: Option<fn(&mut Handler) -> Option<device_status::ColorScheme>>,

    /// Answer a device attributes query (`CSI c`, `CSI > c`, `CSI = c`).
    pub device_attributes: Option<fn(&mut Handler) -> device_attributes::Attributes<'static>>,

    /// Answer ENQ (0x05). Empty suppresses the response.
    pub enquiry: Option<for<'a> fn(&'a mut Handler) -> &'a [u8]>,

    /// Current geometry for XTWINOPS size reports and mode 2048.
    pub size: Option<fn(&mut Handler) -> Option<size_report::Size>>,

    /// The terminal title changed.
    pub title_changed: Option<fn(&mut Handler)>,

    /// The terminal pwd changed.
    pub pwd_changed: Option<fn(&mut Handler)>,

    /// A progress report (OSC 9;4) arrived.
    pub progress_report: Option<fn(&mut Handler, &osc::ProgressReport)>,

    /// A program status report (OSC 7501) arrived.
    pub program_status: Option<fn(&mut Handler, &osc::program_status::Report)>,

    /// A shell integration event (OSC 133) arrived.
    pub semantic_prompt: Option<fn(&mut Handler, &SemanticPrompt)>,

    /// A full reset (RIS) completed.
    pub reset: Option<fn(&mut Handler)>,

    /// The program asked to resize the window.
    pub resize_window: Option<fn(&mut Handler, &ResizeWindow)>,

    /// The program wrote to a clipboard.
    pub clipboard_write: Option<for<'a> fn(&mut Handler, clipboard::Write<'a>)>,

    /// Optional live policy for advertising OSC 52 writes (`Ms`).
    /// A clipboard write effect must also be installed.
    pub clipboard_write_allowed: Option<fn(&Handler) -> bool>,

    /// The program requested clipboard contents.
    pub clipboard_read: Option<for<'a> fn(&mut Handler, clipboard::Read<'a>)>,

    /// The terminal version string for XTVERSION.
    pub xtversion: Option<for<'a> fn(&'a mut Handler) -> &'a [u8]>,

    /// Synchronized output hold began (`true`) or ended (`false`).
    pub render_hold: Option<fn(&mut Handler, bool)>,

    /// Called for escape sequences this library does not implement.
    pub unknown_sequence: Option<fn(&mut Handler, &UnknownSequence)>,
}

impl Effects {
    /// No effects: terminal state only.
    pub const READONLY: Self = Self {
        write_pty: None,
        bell: None,
        desktop_notification: None,
        drag_and_drop: None,
        color_scheme: None,
        device_attributes: None,
        enquiry: None,
        size: None,
        title_changed: None,
        pwd_changed: None,
        progress_report: None,
        program_status: None,
        semantic_prompt: None,
        reset: None,
        resize_window: None,
        clipboard_write: None,
        clipboard_write_allowed: None,
        clipboard_read: None,
        xtversion: None,
        render_hold: None,
        unknown_sequence: None,
    };
}

impl Default for Effects {
    fn default() -> Self {
        Self::READONLY
    }
}

impl std::fmt::Debug for Effects {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Effects { .. }")
    }
}

/// No secure-random fallback is provided by this port. Callers that want Kitty
/// paste events must install a real CSPRNG through [`Handler::random_io`].
struct NoEntropy;

impl sys::RandomIo for NoEntropy {
    fn random_secure(&self, _buffer: &mut [u8]) -> Result<(), sys::RandomSecureError> {
        Err(sys::RandomSecureError::EntropyUnavailable)
    }
}

static NO_ENTROPY: NoEntropy = NoEntropy;

/// Optional host sink for PTY-bound effect output.
///
/// This port uses bare function pointers in [`Effects`], which cannot
/// capture the PTY writer. The application installs this hook and points
/// `effects.write_pty` at [`Handler::dispatch_write_pty`] so DSR/DA and
/// clipboard replies reach the actual child process.
pub type WritePtyHook = Box<dyn FnMut(&[u8]) + Send>;

/// A stream handler that applies actions to a terminal.
pub struct Handler {
    /// The terminal state to modify.
    ///
    /// A raw pointer matches Ghostty's `*Terminal`. See [`Handler::new`].
    terminal: *mut Terminal,

    /// True after an error prevented a terminal-owned semantic update.
    pub semantic_failure: bool,

    /// Outside-effect callbacks.
    pub effects: Effects,

    /// Optional host sink for PTY-bound effect output.
    pub write_pty_hook: Option<WritePtyHook>,

    /// Host-owned state for [`Effects`] callbacks, which are bare function
    /// pointers and cannot capture it. The host downcasts it in its callbacks.
    /// Not part of upstream Ghostty, where effects carry a userdata pointer.
    pub host: Option<Box<dyn std::any::Any + Send>>,

    /// Whether CSI 21 t may report the terminal title.
    pub title_report: bool,

    /// Answer DA1 with the default attributes when no host callback is installed.
    pub(crate) primary_device_attributes_report: bool,

    /// Whether DECRQCRA / XTCHECKSUM may report screen contents.
    pub xt_checksum_report: bool,

    /// APC command collector.
    pub apc_handler: apc::Handler,

    /// DCS command collector.
    pub dcs_handler: dcs::Handler,

    /// The in-flight Kitty clipboard write transaction.
    kitty_clipboard_write: Option<Box<kitty_clipboard::WriteState>>,

    /// The id of the in-flight write transaction. `WriteState::id` is not
    /// public in the ported module, so the handler mirrors it here.
    kitty_clipboard_write_id: String,

    /// Kitty clipboard session password grants.
    pub kitty_clipboard_grants: kitty_clipboard::Grants,

    /// Maximum decoded bytes accumulated by one write transaction.
    pub kitty_clipboard_write_max_bytes: usize,

    /// The terminfo entry name answered for XTGETTCAP `TN`.
    pub terminfo_name: Option<Vec<u8>>,

    /// Secure entropy used for paste-event one-time passwords.
    ///
    /// This port has no built-in CSPRNG. When this is `None`, a paste event
    /// that needs a one-time password fails with [`PasteError::EntropyUnavailable`].
    pub random_io: Option<&'static (dyn sys::RandomIo + Sync)>,
}

/// The maximum accepted length of [`Handler::terminfo_name`].
pub const MAX_TERMINFO_NAME_BYTES: usize = 128;

impl std::fmt::Debug for Handler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Handler")
            .field("semantic_failure", &self.semantic_failure)
            .field("title_report", &self.title_report)
            .field("xt_checksum_report", &self.xt_checksum_report)
            .finish_non_exhaustive()
    }
}

impl Handler {
    /// Create a handler for `terminal`.
    ///
    /// # Safety
    ///
    /// `terminal` must outlive the returned handler and every stream that owns
    /// the handler. The handler stores it as a raw pointer so streams stay
    /// movable without a lifetime parameter on the public `Stream` alias.
    /// Callers must not move or drop the terminal while the handler or a
    /// stream using it is alive. [`Terminal::vt_stream`] and
    /// [`Terminal::vt_handler`] forward the same requirement.
    pub unsafe fn new(terminal: &mut Terminal) -> Self {
        Self {
            terminal: terminal as *mut Terminal,
            semantic_failure: false,
            effects: Effects::READONLY,
            write_pty_hook: None,
            host: None,
            title_report: false,
            primary_device_attributes_report: false,
            xt_checksum_report: false,
            apc_handler: apc::Handler::new(),
            dcs_handler: dcs::Handler::default(),
            kitty_clipboard_write: None,
            kitty_clipboard_write_id: String::new(),
            kitty_clipboard_grants: kitty_clipboard::Grants::new(),
            kitty_clipboard_write_max_bytes: kitty_clipboard::MAX_WRITE_SIZE,
            terminfo_name: None,
            random_io: None,
        }
    }

    /// Create a handler for `terminal`. Equivalent to [`Handler::new`].
    ///
    /// # Safety
    ///
    /// `terminal` must outlive the returned handler. Do not move or drop it
    /// while the handler is alive.
    #[allow(clippy::should_implement_trait)]
    pub unsafe fn init(terminal: &mut Terminal) -> Self {
        // SAFETY: guaranteed by the caller.
        unsafe { Self::new(terminal) }
    }

    /// Refresh the terminal pointer before a parser or effect call.
    ///
    /// Any other `&mut Terminal` access invalidates the previously stored
    /// pointer under the aliasing rules, so callers use this immediately before
    /// handing control back to the handler.
    pub fn rebind_terminal(&mut self, terminal: &mut Terminal) {
        self.terminal = terminal as *mut Terminal;
    }

    /// Effect callback that forwards PTY-bound output to [`Self::write_pty_hook`].
    pub fn dispatch_write_pty(&mut self, data: &[u8]) {
        if let Some(hook) = &mut self.write_pty_hook {
            hook(data);
        }
    }

    /// Install a PTY sink and route the `write_pty` effect through it.
    pub fn set_write_pty_hook(&mut self, hook: impl FnMut(&[u8]) + Send + 'static) {
        self.write_pty_hook = Some(Box::new(hook));
        self.effects.write_pty = Some(Self::dispatch_write_pty);
    }

    /// Release handler-owned state.
    pub fn deinit(&mut self) {
        self.kitty_clipboard_abort();
        self.kitty_clipboard_grants = kitty_clipboard::Grants::new();
        self.apc_handler.deinit();
        self.dcs_handler.deinit();
    }

    /// The terminal this handler mutates.
    pub fn terminal(&self) -> &Terminal {
        // SAFETY: `new` requires the terminal to outlive the handler.
        unsafe { &*self.terminal }
    }

    /// The terminal this handler mutates.
    pub fn terminal_mut(&mut self) -> &mut Terminal {
        // SAFETY: `new` requires the terminal to outlive the handler.
        unsafe { &mut *self.terminal }
    }

    const fn terminal_ptr(&self) -> *mut Terminal {
        self.terminal
    }

    const fn fail(&mut self) {
        self.semantic_failure = true;
    }

    fn write_pty(&mut self, data: &[u8]) {
        if let Some(func) = self.effects.write_pty {
            func(self, data);
        }
    }

    fn render_hold(&mut self, held: bool) {
        if let Some(func) = self.effects.render_hold {
            func(self, held);
        }
    }

    /// Resize the terminal and apply resize side effects.
    pub fn resize(&mut self, value: terminal::Resize) -> Result<(), terminal::ResizeError> {
        let sync = self.terminal().modes.get(modes::Mode::SynchronizedOutput);
        self.terminal_mut().resize(value)?;
        if sync {
            self.render_hold(false);
        }

        let Some(cell) = value.cell_size_px else {
            return Ok(());
        };
        if !self.terminal().modes.get(modes::Mode::InBandSizeReports) {
            return Ok(());
        }
        if self.effects.write_pty.is_none() {
            return Ok(());
        }

        let mut out = String::new();
        size_report::encode(
            &mut out,
            size_report::Style::Mode2048,
            size_report::Size {
                rows: value.rows,
                columns: value.cols,
                cell_width: cell.width,
                cell_height: cell.height,
            },
        );
        self.write_pty(out.as_bytes());
        Ok(())
    }

    /// Paste into the terminal, chunked through the pty writer.
    pub fn paste(&mut self, req: paste_pkg::Request<'_>) -> Result<bool, PasteError> {
        Ok(self.paste_with_token(req)?.0)
    }

    pub(crate) fn paste_with_token(
        &mut self,
        req: paste_pkg::Request<'_>,
    ) -> Result<(bool, Option<[u8; kitty::clipboard_grants::OTP_LEN]>), PasteError> {
        if self.effects.write_pty.is_none() {
            return Err(PasteError::NoWritePty);
        }

        let mut buf = Vec::new();
        let io: &dyn sys::RandomIo = match self.random_io {
            Some(io) => io,
            None => &NO_ENTROPY,
        };
        let terminal_ptr = self.terminal_ptr();
        let result = {
            // SAFETY: the terminal outlives this handler.
            let terminal: &Terminal = unsafe { &*terminal_ptr };
            let kitty = if self.effects.clipboard_read.is_some() {
                Some(paste_pkg::KittyClipboard {
                    grants: &mut self.kitty_clipboard_grants,
                    io,
                })
            } else {
                None
            };
            paste_pkg::paste_with_token(
                paste_pkg::Context {
                    terminal,
                    writer: &mut buf,
                    kitty_clipboard: kitty,
                },
                req,
            )
        };

        let (wrote, token) = match result {
            Ok(wrote) => wrote,
            Err(paste_pkg::Error::UnsafePaste) => return Err(PasteError::UnsafePaste),
            Err(paste_pkg::Error::Read(_)) => return Err(PasteError::ReadFailed),
            Err(paste_pkg::Error::RandomSecure(_)) => {
                return Err(PasteError::EntropyUnavailable);
            }
        };
        if !wrote {
            return Ok((false, None));
        }

        for chunk in buf.chunks(PASTE_CHUNK_SIZE) {
            self.write_pty(chunk);
        }
        Ok((true, token))
    }

    // -----------------------------------------------------------------
    // Action dispatch
    // -----------------------------------------------------------------

    fn dispatch(&mut self, action: stream::Action) {
        use stream::Action;

        match action {
            Action::Print(cp) => {
                if self.terminal_mut().print(cp).is_err() {
                    self.fail();
                }
            }
            Action::PrintSlice(value) => {
                if self.terminal_mut().print_slice(&value.cps).is_err() {
                    self.fail();
                }
            }
            Action::PrintRepeat(count) => {
                if self.terminal_mut().print_repeat(count).is_err() {
                    self.fail();
                }
            }

            Action::Bell => {
                if let Some(func) = self.effects.bell {
                    func(self);
                }
            }
            Action::Backspace => self.terminal_mut().backspace(),
            Action::CarriageReturn => stream::Handler::carriage_return(self),
            Action::Linefeed => stream::Handler::linefeed(self),
            Action::Index => {
                if self.terminal_mut().index().is_err() {
                    self.fail();
                }
            }
            Action::NextLine => {
                if self.terminal_mut().index().is_err() {
                    self.fail();
                }
                self.terminal_mut().carriage_return();
            }
            Action::ReverseIndex => self.terminal_mut().reverse_index(),
            Action::BackIndex => self.terminal_mut().back_index(),
            Action::ForwardIndex => self.terminal_mut().forward_index(),

            Action::CursorUp(value) => self.terminal_mut().cursor_up(usize::from(value.value)),
            Action::CursorDown(value) => self.terminal_mut().cursor_down(usize::from(value.value)),
            Action::CursorLeft(value) => self.terminal_mut().cursor_left(usize::from(value.value)),
            Action::CursorRight(value) => {
                self.terminal_mut().cursor_right(usize::from(value.value))
            }
            Action::CursorPos(value) => {
                let t = self.terminal_mut();
                t.set_cursor_pos(usize::from(value.row), usize::from(value.col));
                t.cursor_positioned_by_client = t.cursor_positioned_by_client.wrapping_add(1);
            }
            Action::CursorCol(value) => {
                self.terminal_mut().set_cursor_col(usize::from(value.value))
            }
            Action::CursorRow(value) => {
                let t = self.terminal_mut();
                t.set_cursor_row(usize::from(value.value));
                t.cursor_positioned_by_client = t.cursor_positioned_by_client.wrapping_add(1);
            }
            Action::CursorColRelative(value) => self
                .terminal_mut()
                .cursor_col_relative(usize::from(value.value)),
            Action::CursorRowRelative(value) => self
                .terminal_mut()
                .cursor_row_relative(usize::from(value.value)),
            Action::CursorStyle(value) => self.terminal_mut().set_cursor_style(value),

            Action::EraseDisplayBelow(protected) => self
                .terminal_mut()
                .erase_display(csi::EraseDisplay::Below, protected),
            Action::EraseDisplayAbove(protected) => self
                .terminal_mut()
                .erase_display(csi::EraseDisplay::Above, protected),
            Action::EraseDisplayComplete(protected) => self
                .terminal_mut()
                .erase_display(csi::EraseDisplay::Complete, protected),
            Action::EraseDisplayScrollback(protected) => self
                .terminal_mut()
                .erase_display(csi::EraseDisplay::Scrollback, protected),
            Action::EraseDisplayScrollComplete(protected) => self
                .terminal_mut()
                .erase_display(csi::EraseDisplay::ScrollComplete, protected),
            Action::EraseLineRight(protected) => self
                .terminal_mut()
                .erase_line(csi::EraseLine::Right, protected),
            Action::EraseLineLeft(protected) => self
                .terminal_mut()
                .erase_line(csi::EraseLine::Left, protected),
            Action::EraseLineComplete(protected) => self
                .terminal_mut()
                .erase_line(csi::EraseLine::Complete, protected),
            Action::EraseLineRightUnlessPendingWrap(protected) => self
                .terminal_mut()
                .erase_line(csi::EraseLine::RightUnlessPendingWrap, protected),

            Action::DeleteChars(count) => self.terminal_mut().delete_chars(count),
            Action::EraseChars(count) => self.terminal_mut().erase_chars(count),
            Action::InsertLines(count) => self.terminal_mut().insert_lines(count),
            Action::InsertBlanks(count) => self.terminal_mut().insert_blanks(count),
            Action::InsertColumns(count) => self.terminal_mut().insert_columns(count),
            Action::DeleteColumns(count) => self.terminal_mut().delete_columns(count),
            Action::DeleteLines(count) => self.terminal_mut().delete_lines(count),
            Action::ScrollUp(count) => {
                if self.terminal_mut().scroll_up(count).is_err() {
                    self.fail();
                }
            }
            Action::ScrollDown(count) => self.terminal_mut().scroll_down(count),

            Action::HorizontalTab(count) => self.horizontal_tab(count),
            Action::HorizontalTabBack(count) => self.horizontal_tab_back(count),
            Action::TabClearCurrent => self.terminal_mut().tab_clear(csi::TabClear::Current),
            Action::TabClearAll => self.terminal_mut().tab_clear(csi::TabClear::All),
            Action::TabSet => self.terminal_mut().tab_set(),
            Action::TabReset => self.terminal_mut().tab_reset(),

            Action::SetMode(mode) => self.set_mode(mode, true),
            Action::ResetMode(mode) => self.set_mode(mode, false),
            Action::SaveMode(mode) => self.terminal_mut().modes.save(mode),
            Action::RestoreMode(mode) => {
                let saved = self.terminal().modes.saved.get(mode);
                self.set_mode(mode, saved);
            }

            Action::TopAndBottomMargin(value) => self.terminal_mut().set_top_and_bottom_margin(
                usize::from(value.top_left),
                usize::from(value.bottom_right),
            ),
            Action::LeftAndRightMargin(value) => self.terminal_mut().set_left_and_right_margin(
                usize::from(value.top_left),
                usize::from(value.bottom_right),
            ),
            Action::LeftAndRightMarginAmbiguous => {
                if self
                    .terminal()
                    .modes
                    .get(modes::Mode::EnableLeftAndRightMargin)
                {
                    self.terminal_mut().set_left_and_right_margin(0, 0);
                } else {
                    self.terminal_mut().save_cursor();
                }
            }

            Action::SaveCursor => self.terminal_mut().save_cursor(),
            Action::RestoreCursor => self.terminal_mut().restore_cursor(),

            Action::InvokeCharset(value) => {
                self.terminal_mut()
                    .invoke_charset(value.bank, value.charset, value.locking)
            }
            Action::ConfigureCharset(value) => self
                .terminal_mut()
                .configure_charset(value.slot, value.charset),
            Action::SetAttributes(value) => {
                stream::Handler::sgr_dispatch(self, &value.params, value.params_sep);
            }
            Action::PushRendition(mask) => self.terminal_mut().push_rendition(mask),
            Action::PopRendition => {
                if self.terminal_mut().pop_rendition().is_err() {
                    self.fail();
                }
            }
            Action::ProtectedModeOff => self
                .terminal_mut()
                .set_protected_mode(ansi::ProtectedMode::Off),
            Action::ProtectedModeIso => self
                .terminal_mut()
                .set_protected_mode(ansi::ProtectedMode::Iso),
            Action::ProtectedModeDec => self
                .terminal_mut()
                .set_protected_mode(ansi::ProtectedMode::Dec),

            Action::MouseShiftCapture(value) => {
                self.terminal_mut().flags.mouse_shift_capture = if value {
                    terminal::MouseShiftCapture::True
                } else {
                    terminal::MouseShiftCapture::False
                };
            }
            Action::XtChecksumExtension(value) => {
                if self.xt_checksum_report {
                    self.terminal_mut().flags.xt_checksum = value.flags;
                }
            }

            Action::KittyKeyboardPush(value) => self
                .terminal_mut()
                .screens
                .active_mut()
                .kitty_keyboard
                .push(value.flags),
            Action::KittyKeyboardPop(count) => self
                .terminal_mut()
                .screens
                .active_mut()
                .kitty_keyboard
                .pop(usize::from(count)),
            Action::KittyKeyboardSet(value) => self
                .terminal_mut()
                .screens
                .active_mut()
                .kitty_keyboard
                .set(kitty::key::SetMode::Set, value.flags),
            Action::KittyKeyboardSetOr(value) => self
                .terminal_mut()
                .screens
                .active_mut()
                .kitty_keyboard
                .set(kitty::key::SetMode::Or, value.flags),
            Action::KittyKeyboardSetNot(value) => self
                .terminal_mut()
                .screens
                .active_mut()
                .kitty_keyboard
                .set(kitty::key::SetMode::Not, value.flags),

            Action::ModifyKeyFormat(value) => {
                self.terminal_mut().flags.modify_other_keys_2 =
                    value == ansi::ModifyKeyFormat::OtherKeysNumeric;
            }
            Action::ActiveStatusDisplay(value) => self.terminal_mut().status_display = value,

            Action::Decaln => {
                if self.terminal_mut().decaln().is_err() {
                    self.fail();
                }
            }
            Action::SoftReset => self.terminal_mut().soft_reset(),
            Action::FullReset => self.full_reset(),

            Action::StartHyperlink(value) => {
                if self
                    .terminal_mut()
                    .screens
                    .active_mut()
                    .start_hyperlink(&value.uri, value.id.as_deref())
                    .is_err()
                {
                    self.fail();
                }
            }
            Action::EndHyperlink => self.terminal_mut().screens.active_mut().end_hyperlink(),
            Action::SemanticPrompt(value) => self.semantic_prompt(value),
            Action::MouseShape(value) => self.terminal_mut().mouse_shape = value,
            Action::MouseShapeReset => self.terminal_mut().mouse_shape = mouse_default(),

            Action::ColorOperation(value) => {
                self.color_operation(&value.requests, value.terminator);
            }
            Action::KittyColorReport(value) => self.kitty_color_operation(value),
            Action::KittyTextSizing(value) => {
                if self.terminal_mut().print_text_sizing(&value).is_err() {
                    self.fail();
                }
            }
            Action::KittyClipboard(value) => self.kitty_clipboard(value),
            Action::KittyDnd(value) => self.kitty_dnd(value),

            Action::ApcStart => self.apc_handler.start(),
            Action::ApcPut(byte) => self.apc_handler.feed(byte),
            Action::ApcPutSlice(value) => self.apc_handler.feed_slice(&value.bytes),
            Action::ApcEnd(value) => self.apc_end(value.terminated),

            Action::OscUnknown(value) => self.unknown_sequence(UnknownSequence::Osc(value)),

            Action::Enquiry => self.report_enquiry(),
            Action::ShowDesktopNotification(value) => {
                if let Some(func) = self.effects.desktop_notification {
                    func(self, &value);
                }
            }
            Action::DeviceAttributes(request) => self.report_device_attributes(request),
            Action::DeviceStatus(request) => self.device_status(request),
            Action::KittyKeyboardQuery => self.query_kitty_keyboard(),
            Action::RequestMode(mode) => self.request_mode(mode),
            Action::RequestModeUnknown(value) => self.request_mode_unknown(value.mode, value.ansi),
            Action::SizeReport(style) => self.report_size(style),
            Action::WindowTitle(value) => self.window_title(&value.title),
            Action::ReportPwd(value) => self.report_pwd(&value.url),
            Action::ProgressReport(report) => self.progress_report(&report),
            Action::ProgramStatus(value) => self.program_status(value),
            Action::ResizeWindow(value) => {
                if let Some(func) = self.effects.resize_window {
                    let request = ResizeWindow::Grid(value);
                    func(self, &request);
                }
            }
            Action::Xtversion => self.report_xtversion(),
            Action::RequestXtChecksum(value) => self.report_xt_checksum(value),
            Action::ClipboardContents(value) => {
                self.clipboard_contents(value.kind, &value.data, value.terminator);
            }

            Action::DcsHook(value) => self.dcs_hook(&value),
            Action::DcsPut(byte) => self.dcs_put(byte),
            Action::DcsUnhook(completed) => self.dcs_unhook(completed),

            Action::TitlePush(index) => self.terminal_mut().push_title(index, true),
            Action::TitlePushIcon(index) => self.terminal_mut().push_title(index, false),
            Action::TitlePop(index) => {
                if self.terminal_mut().pop_title(index, true)
                    && let Some(func) = self.effects.title_changed
                {
                    func(self);
                }
            }
            Action::TitlePopIcon(index) => {
                self.terminal_mut().pop_title(index, false);
            }
        }
    }

    fn horizontal_tab(&mut self, count: u16) {
        for _ in 0..count {
            let x = self.terminal().screens.active().cursor.x;
            self.terminal_mut().horizontal_tab();
            if x == self.terminal().screens.active().cursor.x {
                break;
            }
        }
    }

    fn horizontal_tab_back(&mut self, count: u16) {
        for _ in 0..count {
            let x = self.terminal().screens.active().cursor.x;
            self.terminal_mut().horizontal_tab_back();
            if x == self.terminal().screens.active().cursor.x {
                break;
            }
        }
    }

    fn set_mode(&mut self, mode: modes::Mode, enabled: bool) {
        if let Some(event) = mode.mouse_event() {
            // Like xterm, resetting any tracking mode turns off tracking.
            self.terminal_mut()
                .set_mouse_event(if enabled { event } else { mouse::Event::None });
            return;
        }

        if let Some(format) = mode.mouse_format() {
            let terminal = self.terminal_mut();
            if enabled {
                terminal.set_mouse_format(format);
            } else if terminal.flags.mouse_format == format {
                terminal.set_mouse_format(mouse::Format::X10);
            }
            return;
        }

        if mode == modes::Mode::SynchronizedOutput {
            if self.terminal().modes.get(mode) == enabled {
                return;
            }
            self.terminal_mut().modes.set(mode, enabled);
            self.render_hold(enabled);
            return;
        }

        self.terminal_mut().modes.set(mode, enabled);

        match mode {
            modes::Mode::Origin => self.terminal_mut().set_cursor_pos(1, 1),

            modes::Mode::EnableLeftAndRightMargin => {
                if !enabled {
                    let cols = self.terminal().cols;
                    let region = &mut self.terminal_mut().scrolling_region;
                    region.left = 0;
                    region.right = cols - 1;
                }
            }

            modes::Mode::AltScreenLegacy => {
                if self
                    .terminal_mut()
                    .switch_screen_mode(terminal::SwitchScreenMode::Mode47, enabled)
                    .is_err()
                {
                    self.fail();
                }
            }
            modes::Mode::AltScreen => {
                if self
                    .terminal_mut()
                    .switch_screen_mode(terminal::SwitchScreenMode::Mode1047, enabled)
                    .is_err()
                {
                    self.fail();
                }
            }
            modes::Mode::AltScreenSaveCursorClearEnter => {
                if self
                    .terminal_mut()
                    .switch_screen_mode(terminal::SwitchScreenMode::Mode1049, enabled)
                    .is_err()
                {
                    self.fail();
                }
            }

            modes::Mode::SaveCursor => {
                if enabled {
                    self.terminal_mut().save_cursor();
                } else {
                    self.terminal_mut().restore_cursor();
                }
            }

            modes::Mode::Column132 => {
                let value = if enabled {
                    terminal::DeccolmMode::Cols132
                } else {
                    terminal::DeccolmMode::Cols80
                };
                if self.terminal_mut().deccolm(value).is_err() {
                    self.fail();
                }
            }

            modes::Mode::InBandSizeReports if enabled => self.report_mode_2048(),
            modes::Mode::ReportVisibility if enabled => self.send_visibility_report(),

            _ => {}
        }
    }

    /// Clear synchronized output if it is set and release the render hold.
    ///
    /// The IO thread calls this when mode 2026 has been on for too long, so a
    /// program that enables it and never disables it cannot freeze the
    /// terminal. Returns whether the mode was actually on.
    pub fn reset_synchronized_output(&mut self) -> bool {
        if !self.terminal().modes.get(modes::Mode::SynchronizedOutput) {
            return false;
        }
        self.terminal_mut()
            .modes
            .set(modes::Mode::SynchronizedOutput, false);
        self.render_hold(false);
        true
    }

    fn full_reset(&mut self) {
        let sync = self.terminal().modes.get(modes::Mode::SynchronizedOutput);
        self.terminal_mut().full_reset();
        if sync {
            self.render_hold(false);
        }

        self.kitty_clipboard_grants = kitty_clipboard::Grants::new();

        self.progress_report(&osc::ProgressReport {
            state: osc::ProgressState::Remove,
            progress: None,
        });
        if let Some(func) = self.effects.program_status {
            let report = osc::program_status::Report {
                state: osc::program_status::State::Clear,
                data: Vec::new(),
            };
            func(self, &report);
        }
        if let Some(func) = self.effects.reset {
            func(self);
        }
    }

    fn unknown_sequence(&mut self, value: UnknownSequence) {
        if let Some(func) = self.effects.unknown_sequence {
            func(self, &value);
        }
    }

    // -----------------------------------------------------------------
    // Semantic prompts and reports
    // -----------------------------------------------------------------

    fn semantic_prompt(&mut self, cmd: stream::SemanticPrompt) {
        use osc::semantic_prompt::{Action, PromptKind};

        if self.terminal_mut().semantic_prompt(cmd.clone()).is_err() {
            self.fail();
        }

        let Some(func) = self.effects.semantic_prompt else {
            return;
        };

        let (kind, prompt_kind, exit_code, command, err) = match cmd.action {
            Action::FreshLine => return,
            Action::FreshLineNewPrompt | Action::NewCommand | Action::PromptStart => {
                let prompt_kind = match cmd.prompt_kind() {
                    Some(PromptKind::Initial) | None => SemanticPromptPromptKind::Primary,
                    Some(PromptKind::Right) => SemanticPromptPromptKind::Right,
                    Some(PromptKind::Continuation) => SemanticPromptPromptKind::Continuation,
                    Some(PromptKind::Secondary) => SemanticPromptPromptKind::Secondary,
                };
                (
                    SemanticPromptKind::PromptStart,
                    prompt_kind,
                    None,
                    Vec::new(),
                    Vec::new(),
                )
            }
            Action::EndPromptStartInput | Action::EndPromptStartInputTerminateEol => (
                SemanticPromptKind::InputStart,
                SemanticPromptPromptKind::Primary,
                None,
                Vec::new(),
                Vec::new(),
            ),
            Action::EndInputStartOutput => (
                SemanticPromptKind::OutputStart,
                SemanticPromptPromptKind::Primary,
                None,
                cmd.write_command_line().unwrap_or_default(),
                Vec::new(),
            ),
            Action::EndCommand => (
                SemanticPromptKind::CommandEnd,
                SemanticPromptPromptKind::Primary,
                cmd.exit_code(),
                Vec::new(),
                cmd.err().map(|v| v.to_vec()).unwrap_or_default(),
            ),
        };

        let event = SemanticPrompt {
            kind,
            prompt_kind,
            exit_code,
            command,
            err,
        };
        func(self, &event);
    }

    fn progress_report(&mut self, report: &osc::ProgressReport) {
        if let Some(func) = self.effects.progress_report {
            func(self, report);
        }
    }

    fn program_status(&mut self, cmd: osc::program_status::Command) {
        match cmd {
            osc::program_status::Command::Report(report) => {
                if let Some(func) = self.effects.program_status {
                    func(self, &report);
                }
            }
            osc::program_status::Command::Query(terminator) => {
                if self.effects.program_status.is_none() {
                    return;
                }
                let mut out = Vec::new();
                out.extend_from_slice(b"\x1b]7501;");
                out.extend_from_slice(osc::program_status::QUERY_REPLY);
                out.extend_from_slice(terminator.as_bytes());
                self.write_pty(&out);
            }
        }
    }

    // -----------------------------------------------------------------
    // Status and attribute reports
    // -----------------------------------------------------------------

    fn cursor_report_pos(&self) -> (u16, u16) {
        let screen = self.terminal().screens.active();
        if self.terminal().modes.get(modes::Mode::Origin) {
            (
                screen
                    .cursor
                    .x
                    .saturating_sub(self.terminal().scrolling_region.left),
                screen
                    .cursor
                    .y
                    .saturating_sub(self.terminal().scrolling_region.top),
            )
        } else {
            (screen.cursor.x, screen.cursor.y)
        }
    }

    fn device_status(&mut self, request: device_status::Request) {
        use std::fmt::Write as _;

        match request {
            device_status::Request::OperatingStatus => self.write_pty(b"\x1B[0n"),
            device_status::Request::CursorPosition => {
                let (x, y) = self.cursor_report_pos();
                let mut out = String::new();
                let _ = write!(&mut out, "\x1B[{};{}R", y + 1, x + 1);
                self.write_pty(out.as_bytes());
            }
            device_status::Request::CursorPositionExtended => {
                let (x, y) = self.cursor_report_pos();
                let mut out = String::new();
                let _ = write!(&mut out, "\x1B[?{};{};1R", y + 1, x + 1);
                self.write_pty(out.as_bytes());
            }
            device_status::Request::ColorScheme => {
                let Some(func) = self.effects.color_scheme else {
                    return;
                };
                let Some(scheme) = func(self) else {
                    return;
                };
                let mut out = String::new();
                device_status::encode_color_scheme_report(&mut out, scheme);
                self.write_pty(out.as_bytes());
            }
            device_status::Request::Visibility => self.send_visibility_report(),
        }
    }

    fn send_visibility_report(&mut self) {
        if self.effects.write_pty.is_none() {
            return;
        }
        let visibility = if self.terminal().flags.visible {
            device_status::Visibility::PotentiallyVisible
        } else {
            device_status::Visibility::NotVisible
        };
        let mut out = String::new();
        device_status::encode_visibility_report(&mut out, visibility);
        self.write_pty(out.as_bytes());
    }

    fn report_device_attributes(&mut self, request: device_attributes::Req) {
        let mut out = String::new();
        if let Some(func) = self.effects.device_attributes {
            func(self).encode(request, &mut out);
        } else if request == device_attributes::Req::Primary
            && self.primary_device_attributes_report
        {
            device_attributes::Primary::default().encode(&mut out);
        } else {
            return;
        }
        self.write_pty(out.as_bytes());
    }

    fn report_enquiry(&mut self) {
        let Some(func) = self.effects.enquiry else {
            return;
        };
        let response = func(self).to_vec();
        if response.is_empty() || response.len() >= 256 {
            return;
        }
        self.write_pty(&response);
    }

    fn report_xtversion(&mut self) {
        let version = match self.effects.xtversion {
            Some(func) => func(self).to_vec(),
            None => Vec::new(),
        };
        if version.len() > 256 {
            return;
        }
        let version = if version.is_empty() {
            concat!("Teal ", env!("CARGO_PKG_VERSION")).as_bytes()
        } else {
            version.as_slice()
        };
        let mut out = Vec::with_capacity(version.len() + 8);
        out.extend_from_slice(b"\x1BP>|");
        out.extend_from_slice(version);
        out.extend_from_slice(b"\x1B\\");
        self.write_pty(&out);
    }

    fn report_xt_checksum(&mut self, request: xt_checksum::Request) {
        if !self.xt_checksum_report {
            return;
        }
        let sum = self.terminal_mut().rect_xt_checksum(request);
        let mut out = String::new();
        xt_checksum::encode(&mut out, request.id, sum);
        self.write_pty(out.as_bytes());
    }

    fn report_size(&mut self, style: csi::SizeReportStyle) {
        let mut out = String::new();
        match style {
            csi::SizeReportStyle::Csi21T => {
                if !self.title_report {
                    return;
                }
                let title = self.terminal().get_title().unwrap_or(b"");
                let mut response = Vec::with_capacity(title.len() + 5);
                response.extend_from_slice(b"\x1b]l");
                response.extend_from_slice(title);
                response.extend_from_slice(b"\x1b\\");
                self.write_pty(&response);
                return;
            }
            csi::SizeReportStyle::Csi14T
            | csi::SizeReportStyle::Csi16T
            | csi::SizeReportStyle::Csi18T
            | csi::SizeReportStyle::Csi19T => {
                let Some(func) = self.effects.size else {
                    return;
                };
                let Some(size) = func(self) else {
                    return;
                };
                let report_style = match style {
                    csi::SizeReportStyle::Csi14T => size_report::Style::Csi14T,
                    csi::SizeReportStyle::Csi16T => size_report::Style::Csi16T,
                    csi::SizeReportStyle::Csi18T => size_report::Style::Csi18T,
                    csi::SizeReportStyle::Csi19T => size_report::Style::Csi19T,
                    csi::SizeReportStyle::Csi21T => unreachable!(),
                };
                size_report::encode(&mut out, report_style, size);
            }
        }
        self.write_pty(out.as_bytes());
    }

    fn report_mode_2048(&mut self) {
        let Some(func) = self.effects.size else {
            return;
        };
        let Some(size) = func(self) else {
            return;
        };
        let mut out = String::new();
        size_report::encode(&mut out, size_report::Style::Mode2048, size);
        self.write_pty(out.as_bytes());
    }

    fn query_kitty_keyboard(&mut self) {
        use std::fmt::Write as _;
        let flags = self
            .terminal()
            .screens
            .active()
            .kitty_keyboard
            .current()
            .int();
        let mut out = String::new();
        let _ = write!(&mut out, "\x1b[?{flags}u");
        self.write_pty(out.as_bytes());
    }

    fn request_mode(&mut self, mode: modes::Mode) {
        let mut report = self
            .terminal()
            .modes
            .get_report(modes::ReportTag::from_mode(mode));

        if mode == modes::Mode::KittyPasteEvents && self.effects.clipboard_read.is_none() {
            report.state = modes::ReportState::NotRecognized;
        }
        self.send_mode_report(&report);
    }

    fn request_mode_unknown(&mut self, value: u16, ansi: bool) {
        let report = self
            .terminal()
            .modes
            .get_report(modes::ReportTag { value, ansi });
        self.send_mode_report(&report);
    }

    fn send_mode_report(&mut self, report: &modes::Report) {
        let mut out = String::new();
        if report.encode(&mut out).is_err() {
            return;
        }
        self.write_pty(out.as_bytes());
    }

    fn window_title(&mut self, title_raw: &[u8]) {
        const MAX_TITLE_LEN: usize = 1024;
        let title = if title_raw.len() > MAX_TITLE_LEN {
            &title_raw[..MAX_TITLE_LEN]
        } else {
            title_raw
        };
        self.terminal_mut().set_title(title);
        if let Some(func) = self.effects.title_changed {
            func(self);
        }
    }

    fn report_pwd(&mut self, url_raw: &[u8]) {
        const MAX_URL_LEN: usize = 4096;
        let url = if url_raw.len() > MAX_URL_LEN {
            &url_raw[..MAX_URL_LEN]
        } else {
            url_raw
        };
        self.terminal_mut().set_pwd(url);
        if let Some(func) = self.effects.pwd_changed {
            func(self);
        }
    }

    // -----------------------------------------------------------------
    // Colors
    // -----------------------------------------------------------------

    fn color_operation(&mut self, requests: &[osc::color::Request], terminator: osc::Terminator) {
        use osc::color::{Request, Target};

        if requests.is_empty() {
            return;
        }

        let mut out = String::new();
        for request in requests {
            match *request {
                Request::Set(set) => match set.target {
                    Target::Palette(index) => {
                        self.terminal_mut().flags.dirty.palette = true;
                        self.terminal_mut().colors.palette.set(index, set.color);
                    }
                    Target::Dynamic(dynamic) => match dynamic {
                        color::Dynamic::Foreground => {
                            self.terminal_mut().colors.foreground.set(set.color);
                        }
                        color::Dynamic::Background => {
                            self.terminal_mut().colors.background.set(set.color);
                        }
                        color::Dynamic::Cursor => {
                            self.terminal_mut().colors.cursor.set(set.color);
                        }
                        color::Dynamic::HighlightBackground => {
                            self.terminal_mut()
                                .colors
                                .selection_background
                                .override_color = color::CellColorOverride::Rgb(set.color);
                        }
                        color::Dynamic::HighlightForeground => {
                            self.terminal_mut()
                                .colors
                                .selection_foreground
                                .override_color = color::CellColorOverride::Rgb(set.color);
                        }
                        _ => {}
                    },
                    Target::Special(_) => {}
                },
                Request::Reset(target) => match target {
                    Target::Palette(index) => {
                        self.terminal_mut().flags.dirty.palette = true;
                        self.terminal_mut().colors.palette.reset(index);
                    }
                    Target::Dynamic(dynamic) => match dynamic {
                        color::Dynamic::Foreground => self.terminal_mut().colors.foreground.reset(),
                        color::Dynamic::Background => self.terminal_mut().colors.background.reset(),
                        color::Dynamic::Cursor => self.terminal_mut().colors.cursor.reset(),
                        color::Dynamic::HighlightBackground => {
                            self.terminal_mut()
                                .colors
                                .selection_background
                                .override_color = color::CellColorOverride::Default;
                        }
                        color::Dynamic::HighlightForeground => {
                            self.terminal_mut()
                                .colors
                                .selection_foreground
                                .override_color = color::CellColorOverride::Default;
                        }
                        _ => {}
                    },
                    Target::Special(_) => {}
                },
                Request::ResetPalette => {
                    let indices: Vec<u8> = self.terminal().colors.palette.mask().iter().collect();
                    for index in indices {
                        self.terminal_mut().flags.dirty.palette = true;
                        self.terminal_mut().colors.palette.reset(index);
                    }
                }
                Request::Query(target) => {
                    if self.effects.write_pty.is_none() {
                        continue;
                    }
                    let Some(color) = self.terminal().color_for_xterm(target) else {
                        continue;
                    };
                    write_xterm_color_report(&mut out, target, color, terminator);
                }
                Request::ResetSpecial => {}
            }
        }

        if !out.is_empty() {
            self.write_pty(out.as_bytes());
        }
    }

    fn kitty_color_operation(&mut self, request: kitty_color::OSC) {
        use color::CellColorOverride;
        use kitty_color::Request;

        let mut out = None;
        let mut encoded_name = Vec::new();
        let can_reply = self.effects.write_pty.is_some();
        for item in &request.list {
            if let Some(name) = item.unknown_name() {
                if can_reply {
                    encoded_name.clear();
                    kitty::clipboard_command::base64::encode_into(name, &mut encoded_name);
                    let encoded = std::str::from_utf8(&encoded_name).expect("Base64 is ASCII");
                    let out = out.get_or_insert_with(|| String::from("\x1b]21"));
                    out.push_str(";unknown=");
                    out.push_str(encoded.trim_end_matches('='));
                }
                continue;
            }

            match *item {
                Request::Set { key, color } => {
                    self.set_kitty_color(key, CellColorOverride::Rgb(color))
                }
                Request::Reset(key) => self.set_kitty_color(key, CellColorOverride::Default),
                Request::Dynamic(key) => self.set_kitty_color(key, CellColorOverride::Dynamic),
                Request::Query(key) => {
                    if !can_reply {
                        continue;
                    }
                    let color = self.terminal().color_for_kitty(key);
                    let out = out.get_or_insert_with(|| String::from("\x1b]21"));
                    out.push(';');
                    key.write_string(out);
                    out.push('=');
                    if let Some(color) = color {
                        let _ = color.encode_rgb8(out);
                    }
                }
                Request::Unknown(_) => unreachable!("unknown fields are handled before dispatch"),
            }
        }

        if let Some(mut out) = out {
            out.push_str(&String::from_utf8_lossy(request.terminator.as_bytes()));
            self.write_pty(out.as_bytes());
        }
    }

    fn set_kitty_color(&mut self, key: kitty_color::Kind, value: color::CellColorOverride) {
        use kitty_color::{Kind, Special};

        // Keep the existing empty-value behavior for colors without a
        // separate cell-dependent override.
        let rgb = match value {
            color::CellColorOverride::Rgb(color) => Some(color),
            _ => None,
        };
        let terminal = self.terminal_mut();
        let colors = &mut terminal.colors;
        match key {
            Kind::Palette(index) => {
                terminal.flags.dirty.palette = true;
                if let Some(color) = rgb {
                    colors.palette.set(index, color);
                } else {
                    colors.palette.reset(index);
                }
            }
            Kind::Special(special) => match special {
                Special::Foreground => colors.foreground.override_color = rgb,
                Special::Background => colors.background.override_color = rgb,
                Special::Cursor => colors.cursor.override_color = rgb,
                Special::CursorText => colors.cursor_text.override_color = value,
                Special::SelectionBackground => colors.selection_background.override_color = value,
                Special::SelectionForeground => colors.selection_foreground.override_color = value,
                _ => {}
            },
        }
    }

    // -----------------------------------------------------------------
    // Clipboard (OSC 52 and OSC 5522)
    // -----------------------------------------------------------------

    fn clipboard_contents(&mut self, kind: u8, data: &[u8], terminator: osc::Terminator) {
        let location = match kind {
            b's' => clipboard::Location::Selection,
            b'p' => clipboard::Location::Primary,
            _ => clipboard::Location::Standard,
        };

        if data == b"?" {
            self.clipboard_read(location, terminator);
            return;
        }

        let Some(func) = self.effects.clipboard_write else {
            return;
        };

        if data.is_empty() {
            let mut reply = |_result: clipboard::WriteResult| {};
            func(
                self,
                clipboard::Write {
                    location,
                    contents: &[],
                    name: "",
                    granted: false,
                    can_remember: false,
                    reply_fn: &mut reply,
                },
            );
            return;
        }

        let Some(decoded) = decode_base64_optional(data) else {
            return;
        };
        let contents = [clipboard::Content {
            mime: "text/plain",
            data: &decoded,
        }];
        let mut reply = |_result: clipboard::WriteResult| {};
        func(
            self,
            clipboard::Write {
                location,
                contents: &contents,
                name: "",
                granted: false,
                can_remember: false,
                reply_fn: &mut reply,
            },
        );
    }

    fn clipboard_read(&mut self, location: clipboard::Location, terminator: osc::Terminator) {
        let Some(func) = self.effects.clipboard_read else {
            return;
        };

        let mut response: Option<Vec<u8>> = None;
        let mut replied = false;
        {
            let mut reply = |result: clipboard::ReadResult<'_>| {
                if replied {
                    return;
                }
                replied = true;

                let data: &[u8] = match result {
                    clipboard::ReadResult::Success(success) => success
                        .contents
                        .iter()
                        .find(|content| clipboard::is_text_mime(content.mime))
                        .map(|content| content.data)
                        .unwrap_or(b""),
                    _ => b"",
                };

                let mut out = Vec::new();
                out.extend_from_slice(b"\x1b]52;");
                out.push(match location {
                    clipboard::Location::Selection => b's',
                    clipboard::Location::Primary => b'p',
                    clipboard::Location::Standard => b'c',
                });
                out.push(b';');
                kitty::clipboard_command::base64::encode_into(data, &mut out);
                out.extend_from_slice(terminator.as_bytes());
                response = Some(out);
            };

            func(
                self,
                clipboard::Read {
                    location,
                    mimes: &["text/plain"],
                    list: false,
                    name: "",
                    granted: false,
                    grant_password: None,
                    can_remember: false,
                    reply_fn: &mut reply,
                },
            );
        }

        let out = response.unwrap_or_else(|| {
            let mut out = Vec::new();
            out.extend_from_slice(b"\x1b]52;");
            out.push(match location {
                clipboard::Location::Selection => b's',
                clipboard::Location::Primary => b'p',
                clipboard::Location::Standard => b'c',
            });
            out.push(b';');
            out.extend_from_slice(terminator.as_bytes());
            out
        });
        self.write_pty(&out);
    }

    fn kitty_clipboard(&mut self, value: stream::KittyClipboard) {
        use kitty_clipboard::{Metadata, Operation};

        let meta = match Metadata::parse(&value.metadata) {
            Ok(Some(meta)) => meta,
            Ok(None) => return,
            Err(kitty_clipboard::MetadataError::InvalidValue) => {
                if self.kitty_clipboard_write.is_some()
                    && matches!(
                        Metadata::operation(&value.metadata),
                        Some(Operation::Wdata | Operation::Walias)
                    )
                {
                    self.kitty_clipboard_finish(kitty_clipboard::Status::Einval, value.terminator);
                }
                return;
            }
        };

        let payload = value.payload.as_deref().unwrap_or(b"");
        match meta.op {
            Operation::Read => self.kitty_clipboard_read(&meta, payload, value.terminator),
            Operation::Write => self.kitty_clipboard_write_begin(&meta, value.terminator),
            Operation::Wdata => self.kitty_clipboard_data(&meta, payload, value.terminator),
            Operation::Walias => self.kitty_clipboard_alias(&meta, payload, value.terminator),
        }
    }

    fn kitty_clipboard_read(
        &mut self,
        meta: &kitty_clipboard::Metadata,
        payload: &[u8],
        terminator: osc::Terminator,
    ) {
        let decoded = match kitty_clipboard::Payload::new(payload) {
            Ok(decoded) => decoded,
            Err(_) => return,
        };
        if !decoded.is_valid_utf8() {
            return;
        }

        let Some(func) = self.effects.clipboard_read else {
            self.kitty_clipboard_respond_status(
                kitty_clipboard::Operation::Read,
                kitty_clipboard::Status::Eperm,
                &meta.id,
                false,
                terminator,
            );
            return;
        };

        let mut mimes: Vec<&str> = Vec::new();
        let mut list = false;
        for mime in decoded.mime_iterator() {
            if mime == kitty_clipboard::TARGETS_MIME.as_bytes() {
                list = true;
                continue;
            }
            if mimes.len() == kitty_clipboard::MAX_READ_MIMES {
                continue;
            }
            // The payload is validated UTF-8 above.
            mimes.push(std::str::from_utf8(mime).expect("validated UTF-8"));
        }

        let pw = if meta.name.is_empty() {
            ""
        } else {
            meta.pw.as_str()
        };
        let granted = !kitty_clipboard::read_prompt_exempt(mimes.len())
            && self
                .kitty_clipboard_grants
                .use_grant(pw.as_bytes(), kitty::clipboard_grants::Direction::Read);

        let mut response: Option<Vec<u8>> = None;
        let mut remembered = false;
        let mut replied = false;
        {
            let mut reply = |result: clipboard::ReadResult<'_>| {
                if replied {
                    return;
                }
                replied = true;

                let success = match result {
                    clipboard::ReadResult::Denied => {
                        response = Some(encode_kitty_read_status(
                            kitty_clipboard::Status::Eperm,
                            &meta.id,
                            false,
                            terminator,
                        ));
                        return;
                    }
                    clipboard::ReadResult::Unsupported => {
                        response = Some(encode_kitty_read_status(
                            kitty_clipboard::Status::Enosys,
                            &meta.id,
                            false,
                            terminator,
                        ));
                        return;
                    }
                    clipboard::ReadResult::Busy => {
                        response = Some(encode_kitty_read_status(
                            kitty_clipboard::Status::Ebusy,
                            &meta.id,
                            false,
                            terminator,
                        ));
                        return;
                    }
                    clipboard::ReadResult::IoError => {
                        response = Some(encode_kitty_read_status(
                            kitty_clipboard::Status::Eio,
                            &meta.id,
                            false,
                            terminator,
                        ));
                        return;
                    }
                    clipboard::ReadResult::Success(success) => success,
                };

                remembered = success.remember && !pw.is_empty();

                let mut served: Vec<clipboard::Content<'_>> = Vec::new();
                for mime in &mimes {
                    if let Some(content) = success
                        .contents
                        .iter()
                        .find(|content| content.mime == *mime)
                    {
                        served.push(*content);
                    }
                }

                let mut out = Vec::new();
                kitty_clipboard::ReadSuccess {
                    primary: meta.loc != clipboard::Location::Standard,
                    id: &meta.id,
                    pw: None,
                    list,
                    available: success.available,
                    contents: &served,
                    terminator,
                }
                .encode(&mut out);
                response = Some(out);
            };

            func(
                self,
                clipboard::Read {
                    location: meta.loc,
                    mimes: &mimes,
                    list,
                    name: &meta.name,
                    granted,
                    grant_password: granted.then_some(pw),
                    can_remember: !pw.is_empty(),
                    reply_fn: &mut reply,
                },
            );
        }

        if remembered {
            self.kitty_clipboard_grants.grant(
                pw.as_bytes(),
                kitty::clipboard_grants::Direction::Read,
                false,
            );
        }

        let out = response.unwrap_or_else(|| {
            encode_kitty_read_status(kitty_clipboard::Status::Eperm, &meta.id, false, terminator)
        });
        self.write_pty(&out);
    }

    fn kitty_clipboard_write_begin(
        &mut self,
        meta: &kitty_clipboard::Metadata,
        terminator: osc::Terminator,
    ) {
        self.kitty_clipboard_abort();

        if self.effects.clipboard_write.is_none() {
            self.kitty_clipboard_respond_status(
                kitty_clipboard::Operation::Write,
                kitty_clipboard::Status::Enosys,
                &meta.id,
                true,
                terminator,
            );
            return;
        }

        let state = kitty_clipboard::WriteState::new(
            meta,
            kitty_clipboard::Options {
                max_size: self.kitty_clipboard_write_max_bytes,
            },
        );
        self.kitty_clipboard_write = Some(Box::new(state));
        self.kitty_clipboard_write_id = meta.id.clone();
    }

    fn kitty_clipboard_data(
        &mut self,
        meta: &kitty_clipboard::Metadata,
        payload: &[u8],
        terminator: osc::Terminator,
    ) {
        if self.kitty_clipboard_write.is_none() {
            return;
        }
        if meta.mime.is_empty() {
            self.kitty_clipboard_commit(terminator);
            return;
        }

        let state = self.kitty_clipboard_write.as_mut().expect("checked above");
        match state.data(meta, payload) {
            Ok(()) => {}
            Err(kitty_clipboard::WriteError::TooLarge) => {
                self.kitty_clipboard_finish(kitty_clipboard::Status::Efbig, terminator);
            }
            Err(kitty_clipboard::WriteError::Invalid) => {
                self.kitty_clipboard_finish(kitty_clipboard::Status::Einval, terminator);
            }
        }
    }

    fn kitty_clipboard_alias(
        &mut self,
        meta: &kitty_clipboard::Metadata,
        payload: &[u8],
        terminator: osc::Terminator,
    ) {
        if self.kitty_clipboard_write.is_none() {
            return;
        }
        if meta.mime.is_empty() {
            self.kitty_clipboard_finish(kitty_clipboard::Status::Einval, terminator);
            return;
        }

        let state = self.kitty_clipboard_write.as_mut().expect("checked above");
        match state.alias(meta, payload) {
            Ok(()) => {}
            Err(kitty_clipboard::WriteError::TooLarge) => {
                self.kitty_clipboard_finish(kitty_clipboard::Status::Efbig, terminator);
            }
            Err(kitty_clipboard::WriteError::Invalid) => {
                self.kitty_clipboard_finish(kitty_clipboard::Status::Einval, terminator);
            }
        }
    }

    fn kitty_clipboard_commit(&mut self, terminator: osc::Terminator) {
        let Some(mut state) = self.kitty_clipboard_write.take() else {
            return;
        };
        let write_id = std::mem::take(&mut self.kitty_clipboard_write_id);

        let committed = match state.commit() {
            Ok(committed) => committed,
            Err(kitty_clipboard::WriteError::Invalid) => {
                self.kitty_clipboard_respond_status(
                    kitty_clipboard::Operation::Write,
                    kitty_clipboard::Status::Einval,
                    &write_id,
                    true,
                    terminator,
                );
                return;
            }
            Err(kitty_clipboard::WriteError::TooLarge) => {
                self.kitty_clipboard_respond_status(
                    kitty_clipboard::Operation::Write,
                    kitty_clipboard::Status::Efbig,
                    &write_id,
                    true,
                    terminator,
                );
                return;
            }
        };

        let Some(func) = self.effects.clipboard_write else {
            self.kitty_clipboard_respond_status(
                kitty_clipboard::Operation::Write,
                kitty_clipboard::Status::Enosys,
                committed.id,
                true,
                terminator,
            );
            return;
        };

        let pw = if committed.name.is_empty() {
            ""
        } else {
            committed.pw
        };
        let granted = self
            .kitty_clipboard_grants
            .use_grant(pw.as_bytes(), kitty::clipboard_grants::Direction::Write);

        let mut reply_status: Option<clipboard::WriteResult> = None;
        {
            let status = &mut reply_status;
            let mut reply = |result: clipboard::WriteResult| {
                if status.is_none() {
                    *status = Some(result);
                }
            };
            func(
                self,
                clipboard::Write {
                    location: committed.loc,
                    contents: &committed.contents,
                    name: committed.name,
                    granted,
                    can_remember: !pw.is_empty(),
                    reply_fn: &mut reply,
                },
            );
        }

        let result = reply_status.unwrap_or(clipboard::WriteResult::Denied);
        if let clipboard::WriteResult::Success(success) = result
            && success.remember
            && !pw.is_empty()
        {
            self.kitty_clipboard_grants.grant(
                pw.as_bytes(),
                kitty::clipboard_grants::Direction::Write,
                false,
            );
        }

        let status = write_status(result);
        self.kitty_clipboard_respond_status(
            kitty_clipboard::Operation::Write,
            status,
            committed.id,
            true,
            terminator,
        );
    }

    fn kitty_clipboard_finish(
        &mut self,
        status: kitty_clipboard::Status,
        terminator: osc::Terminator,
    ) {
        let Some(_state) = self.kitty_clipboard_write.take() else {
            return;
        };
        let id = std::mem::take(&mut self.kitty_clipboard_write_id);
        self.kitty_clipboard_respond_status(
            kitty_clipboard::Operation::Write,
            status,
            &id,
            true,
            terminator,
        );
    }

    fn kitty_clipboard_abort(&mut self) {
        if let Some(state) = self.kitty_clipboard_write.take() {
            drop(state);
        }
        self.kitty_clipboard_write_id.clear();
    }

    fn kitty_clipboard_respond_status(
        &mut self,
        op: kitty_clipboard::Operation,
        status: kitty_clipboard::Status,
        id: &str,
        write: bool,
        terminator: osc::Terminator,
    ) {
        if self.effects.write_pty.is_none() {
            return;
        }
        let _ = write;
        let response = kitty_clipboard::Response {
            id,
            terminator,
            ..kitty_clipboard::Response::new(op, status)
        };
        let mut out = Vec::new();
        response.encode(&mut out);
        self.write_pty(&out);
    }

    // -----------------------------------------------------------------
    // Drag and drop
    // -----------------------------------------------------------------

    fn kitty_dnd(&mut self, value: stream::KittyDnd) {
        let mut out = Vec::new();
        let event = {
            let terminal = self.terminal_mut();
            if terminal.drag_source.command(&value, &mut out) {
                None
            } else {
                kitty_dnd::handle_command(&mut terminal.kitty_dnd, &mut out, &value)
            }
        };

        if !out.is_empty() {
            self.write_pty(&out);
        }
        if let Some(event) = event
            && let Some(func) = self.effects.drag_and_drop
        {
            func(self, event);
        }
    }

    // -----------------------------------------------------------------
    // APC
    // -----------------------------------------------------------------

    fn apc_end(&mut self, terminated: bool) {
        // Aborted strings are discarded before parsing so their contents can
        // never produce a reply or terminal effect.
        if !terminated {
            self.apc_handler.cancel();
            return;
        }

        let Some(result) = self.apc_handler.end() else {
            return;
        };
        // Rely on ownership for cleanup; calling `Command::deinit` here would
        // clear an unknown capture before it is reported.

        match result {
            apc::Command::Unknown(unknown) => {
                self.unknown_sequence(UnknownSequence::Apc {
                    content: unknown.content,
                    truncated: unknown.truncated,
                });
            }
            apc::Command::Kitty(command) => {
                let response = self.terminal_mut().kitty_graphics(&command);
                let Some(response) = response else {
                    return;
                };
                if self.effects.write_pty.is_none() {
                    return;
                }
                let mut out = String::new();
                if response.encode(&mut out).is_ok() && !out.is_empty() {
                    self.write_pty(out.as_bytes());
                }
            }
            apc::Command::Glyph(request) => {
                let response = self.terminal_mut().glyph_protocol(&request);
                let Some(response) = response else {
                    return;
                };
                if self.effects.write_pty.is_none() {
                    return;
                }
                let out = response.format_wire();
                self.write_pty(out.as_bytes());
            }
        }
    }

    // -----------------------------------------------------------------
    // DCS
    // -----------------------------------------------------------------

    fn dcs_hook(&mut self, value: &crate::terminal::parser::DCS) {
        let command = self.dcs_handler.hook(value);
        if let Some(command) = command {
            self.dcs_command(&command);
        }
    }

    fn dcs_put(&mut self, byte: u8) {
        let command = self.dcs_handler.put(byte);
        if let Some(command) = command {
            self.dcs_command(&command);
        }
    }

    fn dcs_unhook(&mut self, completed: bool) {
        let command = if completed {
            self.dcs_handler.unhook()
        } else {
            self.dcs_handler.discard();
            None
        };
        if let Some(command) = command {
            self.dcs_command(&command);
        }
    }

    fn dcs_command(&mut self, command: &dcs::Command) {
        match command {
            dcs::Command::Decrqss(request) => {
                let mut response = [0u8; dcs::Decrqss::MAX_RESPONSE_BYTES];
                let Some(encoded) = request.encode(self.terminal(), &mut response) else {
                    return;
                };
                self.write_pty(encoded);
            }
            dcs::Command::XtgetTcap(gettcap) => {
                if self.effects.write_pty.is_none() {
                    return;
                }
                for key in gettcap.keys() {
                    if key == b"544E" {
                        self.write_terminfo_name();
                        continue;
                    }
                    if key == b"4D73" && !self.clipboard_write_advertised() {
                        continue;
                    }
                    if let Some(response) = terminfo::TEAL.xtgettcap_response(key) {
                        self.write_pty(&response);
                    }
                }
            }
        }
    }

    fn clipboard_write_advertised(&self) -> bool {
        self.effects.clipboard_write.is_some()
            && self
                .effects
                .clipboard_write_allowed
                .is_none_or(|allowed| allowed(self))
    }

    fn write_terminfo_name(&mut self) {
        let Some(name) = self.terminfo_name.as_deref() else {
            return;
        };
        if name.is_empty() || name.len() > MAX_TERMINFO_NAME_BYTES {
            return;
        }

        let mut out = Vec::with_capacity(name.len() * 2 + 16);
        out.extend_from_slice(b"\x1BP1+r544E=");
        for byte in name {
            out.push(hex_upper(byte >> 4));
            out.push(hex_upper(byte & 0x0F));
        }
        out.extend_from_slice(b"\x1B\\");
        self.write_pty(&out);
    }
}

impl stream::Handler for Handler {
    fn deinit(&mut self) {
        Self::deinit(self);
    }

    fn vt(&mut self, action: stream::Action) {
        self.dispatch(action);
    }

    fn carriage_return(&mut self) {
        self.terminal_mut().carriage_return();
    }

    fn linefeed(&mut self) {
        if self.terminal_mut().linefeed().is_err() {
            self.fail();
        }
    }

    fn csi_dispatch_borrowed(&mut self, csi: super::parser::CsiRef<'_>) -> bool {
        stream::dispatch_csi(self, csi);
        true
    }

    fn sgr_dispatch(&mut self, params: &[u16], params_sep: super::parser::SepList) {
        let parser = super::sgr::Parser {
            params,
            params_sep,
            idx: 0,
        };
        if self.terminal_mut().set_attributes(parser).is_err() {
            self.fail();
        }
    }

    fn print(&mut self, cp: u32) {
        if self.terminal_mut().print(cp).is_err() {
            self.fail();
        }
    }

    fn print_slice(&mut self, cps: &[u32]) {
        if self.terminal_mut().print_slice(cps).is_err() {
            self.fail();
        }
    }

    fn print_ascii(&mut self, bytes: &[u8]) {
        if self.terminal_mut().print_ascii_run(bytes).is_err() {
            self.fail();
        }
    }

    fn apc_put_slice(&mut self, bytes: &[u8]) {
        self.apc_handler.feed_slice(bytes);
    }

    fn dcs_put_slice(&mut self, bytes: &[u8]) {
        self.dcs_handler.put_slice(bytes);
    }
}

const fn mouse_default() -> mouse::Shape {
    mouse::Shape::Text
}

const fn hex_upper(value: u8) -> u8 {
    match value {
        0..=9 => b'0' + value,
        _ => b'A' + (value - 10),
    }
}

fn write_xterm_color_report(
    out: &mut String,
    target: osc::color::Target,
    color: color::RGB,
    terminator: osc::Terminator,
) {
    use osc::color::Target;
    use std::fmt::Write as _;

    match target {
        Target::Palette(index) => {
            let _ = write!(out, "\x1b]4;{index};");
            let _ = color.encode_rgb16(out);
            out.push_str(&String::from_utf8_lossy(terminator.as_bytes()));
        }
        Target::Dynamic(dynamic) => {
            if matches!(
                dynamic,
                color::Dynamic::Foreground
                    | color::Dynamic::Background
                    | color::Dynamic::Cursor
                    | color::Dynamic::HighlightBackground
                    | color::Dynamic::HighlightForeground
            ) {
                let _ = write!(out, "\x1b]{};", dynamic as u8);
                let _ = color.encode_rgb16(out);
                out.push_str(&String::from_utf8_lossy(terminator.as_bytes()));
            }
        }
        Target::Special(_) => {}
    }
}

const fn write_status(result: clipboard::WriteResult) -> kitty_clipboard::Status {
    use clipboard::WriteResult;

    match result {
        WriteResult::Denied => kitty_clipboard::Status::Eperm,
        WriteResult::Unsupported => kitty_clipboard::Status::Enosys,
        WriteResult::Busy => kitty_clipboard::Status::Ebusy,
        WriteResult::InvalidData => kitty_clipboard::Status::Einval,
        WriteResult::IoError => kitty_clipboard::Status::Eio,
        WriteResult::Success(_) => kitty_clipboard::Status::Done,
    }
}

fn encode_kitty_read_status(
    status: kitty_clipboard::Status,
    id: &str,
    primary: bool,
    terminator: osc::Terminator,
) -> Vec<u8> {
    let mut out = Vec::new();
    kitty_clipboard::Response {
        primary,
        id,
        terminator,
        ..kitty_clipboard::Response::new(kitty_clipboard::Operation::Read, status)
    }
    .encode(&mut out);
    out
}

/// Decode standard base64, tolerating a missing padding suffix.
///
/// OSC 52 has no way to report errors to the client, so the Kitty clipboard
/// spec's optional-padding mode is used: invalid characters and misplaced
/// padding still discard the whole request.
fn decode_base64_optional(input: &[u8]) -> Option<Vec<u8>> {
    if input.len().is_multiple_of(4) {
        return kitty::clipboard_command::base64::decode_strict(input).ok();
    }

    let mut padded = Vec::with_capacity(input.len() + 3);
    padded.extend_from_slice(input);
    while !padded.len().is_multiple_of(4) {
        padded.push(b'=');
    }
    kitty::clipboard_command::base64::decode_strict(&padded).ok()
}

// `mouse` is imported separately to keep the large dispatch match readable.
use crate::terminal::mouse;

#[cfg(test)]
mod tests {
    //! Tests mirroring `src/terminal/stream_terminal.zig`.
    //!
    //! Ghostty's tests use file-scoped `const S = struct { var ... }` to
    //! capture callback state. Rust function pointers cannot capture, so the
    //! equivalent capture lives in a thread-local [`Capture`] and a single set
    //! of callback functions reads it. The test harness runs tests on
    //! independent threads, so each test starts with [`reset`].
    //!
    //! Omitted tests (with reasons):
    //! - "semantic failure is sticky", "resize failure preserves terminal
    //!   state", "clipboard_write allocation failure is ignored", and "kitty
    //!   clipboard allocation failure is ignored" use Zig's
    //!   `testing.FailingAllocator`. Rust's global allocator aborts on OOM and
    //!   the port has no fault-injection allocator.
    //! - "DCS command memory is released" is a leak check in Ghostty. Rust
    //!   values release their memory on drop and there is no allocator
    //!   tripwire, so the port keeps the same workout as a smoke test.

    use std::cell::RefCell;

    use super::*;
    use crate::terminal::render::RenderState;
    use crate::terminal::terminal;

    #[derive(Clone, Debug, Default)]
    struct ReadSpec {
        /// 0 success, 1 denied, 2 unsupported, 3 busy, 4 io error.
        status: u8,
        contents: Vec<(String, Vec<u8>)>,
        available: Vec<String>,
        remember: bool,
    }

    #[derive(Clone, Debug)]
    struct ClipboardWriteRecord {
        location: clipboard::Location,
        contents: Vec<(String, Vec<u8>)>,
        name: String,
        granted: bool,
        can_remember: bool,
    }

    #[derive(Clone, Debug)]
    struct ClipboardReadRecord {
        location: clipboard::Location,
        mimes: Vec<String>,
        list: bool,
        name: String,
        granted: bool,
        can_remember: bool,
    }

    #[derive(Default)]
    struct Capture {
        writes: Vec<u8>,
        write_count: usize,
        bell: usize,
        title: usize,
        pwd: usize,
        notifications: Vec<(Vec<u8>, Vec<u8>)>,
        progress: Vec<(osc::ProgressState, Option<u8>)>,
        program: Vec<(osc::program_status::State, Vec<u8>)>,
        prompts: Vec<SemanticPrompt>,
        resets: usize,
        renders: Vec<bool>,
        unknown_apc: Vec<(Vec<u8>, bool)>,
        unknown_osc: usize,
        size: Option<size_report::Size>,
        color_scheme: Option<device_status::ColorScheme>,
        da: device_attributes::Attributes<'static>,
        clipboard_writes: Vec<ClipboardWriteRecord>,
        clipboard_write_result: Option<clipboard::WriteResult>,
        clipboard_reads: Vec<ClipboardReadRecord>,
        read_spec: Option<ReadSpec>,
        dnd_events: Vec<kitty_dnd::Event>,
        dnd_mimes: Vec<u8>,
    }

    thread_local! {
        static CAP: RefCell<Capture> = RefCell::new(Capture::default());
        static RENDER: RefCell<RenderState> = RefCell::new(RenderState::empty());
        static XTVERSION: RefCell<&'static [u8]> = const { RefCell::new(b"") };
        static ENQUIRY: RefCell<&'static [u8]> = const { RefCell::new(b"") };
    }

    fn reset() {
        CAP.with(|cap| *cap.borrow_mut() = Capture::default());
    }

    fn cap<R>(f: impl FnOnce(&mut Capture) -> R) -> R {
        CAP.with(|cap| f(&mut cap.borrow_mut()))
    }

    fn writes() -> Vec<u8> {
        cap(|c| c.writes.clone())
    }

    fn take_writes() -> Vec<u8> {
        cap(|c| {
            c.write_count = 0;
            std::mem::take(&mut c.writes)
        })
    }

    fn terminal(cols: u16, rows: u16) -> Terminal {
        Terminal::init(terminal::Options {
            cols,
            rows,
            ..Default::default()
        })
        .expect("terminal init")
    }

    fn stream_with(t: &mut Terminal, configure: impl FnOnce(&mut Handler)) -> Stream {
        // SAFETY: `t` outlives the returned stream at every call site.
        let mut handler = unsafe { Handler::new(t) };
        configure(&mut handler);
        init(stream::Options {
            handler,
            allocator: true,
            continuation_max_bytes: None,
            osc_unknown_max_bytes: 0,
        })
    }

    fn tracked_stream_with(t: &mut Terminal, configure: impl FnOnce(&mut Handler)) -> Stream {
        // SAFETY: `t` outlives the returned stream at every call site.
        let mut handler = unsafe { Handler::new(t) };
        configure(&mut handler);
        init(stream::Options {
            handler,
            allocator: true,
            continuation_max_bytes: Some(1024),
            osc_unknown_max_bytes: 0,
        })
    }

    fn plain(t: &mut Terminal) -> String {
        t.plain_string()
    }

    // ---- Effects -------------------------------------------------------

    fn write_pty(_: &mut Handler, data: &[u8]) {
        cap(|c| {
            c.writes.extend_from_slice(data);
            c.write_count += 1;
        });
    }

    fn bell(_: &mut Handler) {
        cap(|c| c.bell += 1);
    }

    fn desktop_notification(_: &mut Handler, notification: &stream::ShowDesktopNotification) {
        cap(|c| {
            c.notifications
                .push((notification.title.clone(), notification.body.clone()));
        });
    }

    fn title_changed(_: &mut Handler) {
        cap(|c| c.title += 1);
    }

    fn pwd_changed(_: &mut Handler) {
        cap(|c| c.pwd += 1);
    }

    fn progress_report(_: &mut Handler, report: &osc::ProgressReport) {
        cap(|c| c.progress.push((report.state, report.progress)));
    }

    fn program_status(_: &mut Handler, report: &osc::program_status::Report) {
        cap(|c| c.program.push((report.state, report.data.clone())));
    }

    fn semantic_prompt(_: &mut Handler, event: &SemanticPrompt) {
        cap(|c| c.prompts.push(event.clone()));
    }

    fn reset_effect(_: &mut Handler) {
        cap(|c| c.resets += 1);
    }

    fn render_hold(_: &mut Handler, held: bool) {
        cap(|c| c.renders.push(held));
    }

    fn render_snapshot(handler: &mut Handler, held: bool) {
        if !held {
            return;
        }
        let mut state =
            RENDER.with(|r| std::mem::replace(&mut *r.borrow_mut(), RenderState::empty()));
        state.update(handler.terminal_mut());
        RENDER.with(|r| *r.borrow_mut() = state);
        cap(|c| c.renders.push(true));
    }

    fn unknown_sequence(_: &mut Handler, value: &UnknownSequence) {
        match value {
            UnknownSequence::Apc { content, truncated } => {
                cap(|c| c.unknown_apc.push((content.clone(), *truncated)))
            }
            UnknownSequence::Osc(_) => cap(|c| c.unknown_osc += 1),
        }
    }

    fn size(_: &mut Handler) -> Option<size_report::Size> {
        cap(|c| c.size)
    }

    fn color_scheme(_: &mut Handler) -> Option<device_status::ColorScheme> {
        cap(|c| c.color_scheme)
    }

    fn device_attributes(_: &mut Handler) -> device_attributes::Attributes<'static> {
        cap(|c| c.da)
    }

    fn enquiry(_: &mut Handler) -> &[u8] {
        ENQUIRY.with(|v| v.borrow().as_ref())
    }

    fn xtversion(_: &mut Handler) -> &[u8] {
        XTVERSION.with(|v| v.borrow().as_ref())
    }

    fn set_enquiry(value: &[u8]) {
        let value: &'static [u8] = Box::leak(value.to_vec().into_boxed_slice());
        ENQUIRY.with(|v| *v.borrow_mut() = value);
    }

    fn set_xtversion(value: &[u8]) {
        let value: &'static [u8] = Box::leak(value.to_vec().into_boxed_slice());
        XTVERSION.with(|v| *v.borrow_mut() = value);
    }

    fn resize_window(_: &mut Handler, _: &ResizeWindow) {
        // Recorded through the wire effect in the upstream test's test-local
        // struct; the handler test below inspects the request directly through
        // a dedicated callback instead.
    }

    fn drag_and_drop(handler: &mut Handler, event: kitty_dnd::Event) {
        cap(|c| {
            c.dnd_events.push(event);
            if event == kitty_dnd::Event::Registration {
                c.dnd_mimes.clear();
                if let Some(state) = handler.terminal().kitty_dnd.as_ref() {
                    for mime in state.registered_mimes() {
                        c.dnd_mimes.extend_from_slice(mime);
                        c.dnd_mimes.push(b',');
                    }
                }
            }
        });
    }

    fn clipboard_write(_: &mut Handler, write: clipboard::Write<'_>) {
        let result = cap(|c| {
            c.clipboard_writes.push(ClipboardWriteRecord {
                location: write.location,
                contents: write
                    .contents
                    .iter()
                    .map(|content| (content.mime.to_owned(), content.data.to_vec()))
                    .collect(),
                name: write.name.to_owned(),
                granted: write.granted,
                can_remember: write.can_remember,
            });
            c.clipboard_write_result
        });
        if let Some(result) = result {
            write.reply(result);
        }
    }

    fn clipboard_read(_: &mut Handler, read: clipboard::Read<'_>) {
        let spec = cap(|c| {
            c.clipboard_reads.push(ClipboardReadRecord {
                location: read.location,
                mimes: read.mimes.iter().map(|mime| (*mime).to_owned()).collect(),
                list: read.list,
                name: read.name.to_owned(),
                granted: read.granted,
                can_remember: read.can_remember,
            });
            c.read_spec.clone()
        });

        let Some(spec) = spec else {
            return;
        };
        let contents: Vec<clipboard::Content<'_>> = spec
            .contents
            .iter()
            .map(|(mime, data)| clipboard::Content {
                mime: mime.as_str(),
                data: data.as_slice(),
            })
            .collect();
        let available: Vec<&str> = spec.available.iter().map(|mime| mime.as_str()).collect();
        let result = match spec.status {
            0 => clipboard::ReadResult::Success(clipboard::ReadSuccess {
                contents: &contents,
                available: &available,
                remember: spec.remember,
            }),
            1 => clipboard::ReadResult::Denied,
            2 => clipboard::ReadResult::Unsupported,
            3 => clipboard::ReadResult::Busy,
            _ => clipboard::ReadResult::IoError,
        };
        read.reply(result);
    }

    /// Install every callback used by the upstream tests.
    fn all_effects(handler: &mut Handler) {
        handler.effects.write_pty = Some(write_pty);
        handler.effects.bell = Some(bell);
        handler.effects.desktop_notification = Some(desktop_notification);
        handler.effects.title_changed = Some(title_changed);
        handler.effects.pwd_changed = Some(pwd_changed);
        handler.effects.progress_report = Some(progress_report);
        handler.effects.program_status = Some(program_status);
        handler.effects.semantic_prompt = Some(semantic_prompt);
        handler.effects.reset = Some(reset_effect);
        handler.effects.render_hold = Some(render_hold);
        handler.effects.unknown_sequence = Some(unknown_sequence);
        handler.effects.size = Some(size);
        handler.effects.color_scheme = Some(color_scheme);
        handler.effects.device_attributes = Some(device_attributes);
        handler.effects.enquiry = Some(enquiry);
        handler.effects.xtversion = Some(xtversion);
        handler.effects.drag_and_drop = Some(drag_and_drop);
        handler.effects.clipboard_write = Some(clipboard_write);
        handler.effects.clipboard_read = Some(clipboard_read);
        handler.effects.resize_window = Some(resize_window);
    }

    fn expect_write(expected: &str) {
        assert_eq!(expected.as_bytes(), writes(), "pty response");
    }

    fn mode(t: &Terminal, mode: modes::Mode) -> bool {
        t.modes.get(mode)
    }

    // ---- Render hold -----------------------------------------------------

    #[test]
    fn render_hold_effect_fires_on_synchronized_output_transitions_only() {
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |h| h.effects.render_hold = Some(render_hold));

        s.next_slice(b"\x1b[?2026l");
        assert_eq!(0, cap(|c| c.renders.len()));

        s.next_slice(b"\x1b[?2026hA\x1b[?2026hB\x1b[?2026l\x1b[?2026l");
        assert_eq!(vec![true, false], cap(|c| c.renders.clone()));

        cap(|c| c.renders.clear());
        s.next_slice(b"\x1b[?2026s\x1b[?2026h\x1b[?2026r\x1b[?2026r");
        assert_eq!(vec![true, false], cap(|c| c.renders.clone()));
        assert!(!mode(&t, modes::Mode::SynchronizedOutput));

        cap(|c| c.renders.clear());
        s.next_slice(b"\x1b[?2026h\x1bc\x1bc");
        assert_eq!(vec![true, false], cap(|c| c.renders.clone()));

        cap(|c| c.renders.clear());
        s.next_slice(b"\x1b[?2026h");
        s.handler
            .resize(terminal::Resize {
                cols: 80,
                rows: 24,
                cell_size_px: None,
            })
            .unwrap();
        s.handler
            .resize(terminal::Resize {
                cols: 80,
                rows: 24,
                cell_size_px: None,
            })
            .unwrap();
        assert_eq!(vec![true, false], cap(|c| c.renders.clone()));
    }

    #[test]
    fn render_hold_effect_can_snapshot_the_frame_when_the_hold_begins() {
        reset();
        RENDER.with(|r| *r.borrow_mut() = RenderState::empty());
        let mut t = terminal(10, 3);
        let mut s = stream_with(&mut t, |h| h.effects.render_hold = Some(render_snapshot));

        s.next_slice(b"AB\x1b[?2026h\x1b[HXY");
        assert_eq!(1, cap(|c| c.renders.len()));
        let snap =
            |x: usize| RENDER.with(|r| r.borrow().row_data[0].cell(x).unwrap().raw.codepoint());
        assert_eq!(u32::from(b'A'), snap(0));
        assert_eq!(u32::from(b'B'), snap(1));

        s.next_slice(b"Z\x1b[?2026l\x1b[?2026h\x1b[H123");
        assert_eq!(2, cap(|c| c.renders.len()));
        assert_eq!(u32::from(b'X'), snap(0));
        assert_eq!(u32::from(b'Y'), snap(1));
        assert_eq!(u32::from(b'Z'), snap(2));
        RENDER.with(|r| r.borrow_mut().deinit());
    }

    #[test]
    fn resize_clears_synchronized_output_on_unchanged_cell_dimensions() {
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, all_effects);
        s.handler
            .terminal_mut()
            .modes
            .set(modes::Mode::SynchronizedOutput, true);
        s.handler
            .resize(terminal::Resize {
                cols: 80,
                rows: 24,
                cell_size_px: Some(terminal::CellSizePx {
                    width: 9,
                    height: 18,
                }),
            })
            .unwrap();
        assert!(!mode(&t, modes::Mode::SynchronizedOutput));
        assert_eq!(720, t.width_px);
        assert_eq!(432, t.height_px);
    }

    // ---- Unknown sequences ----------------------------------------------

    #[test]
    fn unknown_apc_effect_callback() {
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |h| {
            h.effects.unknown_sequence = Some(unknown_sequence);
            h.apc_handler.unknown_max_bytes = 8;
        });

        s.next_slice(b"\x1b]999;abcdef\x07");
        s.next_slice(b"\x1b_abcd;payload\x1b\\");
        assert_eq!(1, cap(|c| c.unknown_apc.len()));
        assert_eq!(0, cap(|c| c.unknown_osc));
        assert_eq!(
            (b"abcd;pay".to_vec(), true),
            cap(|c| c.unknown_apc[0].clone())
        );

        s.next_slice(b"\x1b_Xpayload\x18");
        assert_eq!(1, cap(|c| c.unknown_apc.len()));
    }

    #[test]
    fn unknown_osc_effect_callback() {
        reset();
        let mut t = terminal(80, 24);
        // SAFETY: `t` lives until the handler is dropped at the end of the test.
        let mut handler = unsafe { Handler::new(&mut t) };
        handler.effects.unknown_sequence = Some(unknown_sequence);
        let mut s = init(stream::Options {
            handler,
            allocator: true,
            continuation_max_bytes: None,
            osc_unknown_max_bytes: 24,
        });

        let record = || cap(|c| c.unknown_osc);
        s.next_slice(b"\x1b]7400;status=busy\x1b\\");
        assert_eq!(1, record());
        s.next_slice(b"\x1b]7400;?\x07");
        assert_eq!(2, record());
        s.next_slice(b"\x1b]74");
        s.next_slice(b"00;a");
        s.next_slice(b"b\x07");
        assert_eq!(3, record());
        for byte in b"\x1b]7400;cd\x1b\\" {
            s.next(*byte);
        }
        assert_eq!(4, record());

        s.next_slice(b"\x1b]7400;x\x18");
        s.next_slice(b"\x1b]7400;x\x1a");
        assert_eq!(4, record());

        s.next_slice(b"\x1b]2;title\x07");
        assert_eq!(4, record());
        assert_eq!(Some(b"title".as_slice()), t.get_title());

        s.parser.osc_parser.unknown_max_bytes = 0;
        s.next_slice(b"\x1b]7400;x\x07");
        assert_eq!(4, record());
    }

    // ---- Resize reports --------------------------------------------------

    #[test]
    fn resize_reports_mode_2048_geometry() {
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, all_effects);
        t.modes.set(modes::Mode::InBandSizeReports, true);
        s.handler
            .resize(terminal::Resize {
                cols: 100,
                rows: 40,
                cell_size_px: Some(terminal::CellSizePx {
                    width: 9,
                    height: 18,
                }),
            })
            .unwrap();
        expect_write("\x1b[48;40;100;720;900t");
    }

    #[test]
    fn resize_suppresses_mode_2048_reports() {
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, all_effects);

        s.handler
            .resize(terminal::Resize {
                cols: 80,
                rows: 24,
                cell_size_px: Some(terminal::CellSizePx {
                    width: 9,
                    height: 18,
                }),
            })
            .unwrap();
        assert_eq!(0, cap(|c| c.write_count));

        t.modes.set(modes::Mode::InBandSizeReports, true);
        s.handler
            .resize(terminal::Resize {
                cols: 80,
                rows: 24,
                cell_size_px: None,
            })
            .unwrap();
        assert_eq!(0, cap(|c| c.write_count));

        let mut readonly = terminal(80, 24);
        readonly.modes.set(modes::Mode::InBandSizeReports, true);
        let mut rs = stream_with(&mut readonly, |_| {});
        rs.handler
            .resize(terminal::Resize {
                cols: 80,
                rows: 24,
                cell_size_px: Some(terminal::CellSizePx {
                    width: 9,
                    height: 18,
                }),
            })
            .unwrap();
        assert_eq!(0, cap(|c| c.write_count));
    }

    // "resize failure preserves terminal state and does not write",
    // "semantic failure is sticky while processing continues",
    // "clipboard_write allocation failure is ignored", and "kitty clipboard
    // allocation failure is ignored" are omitted: they need Zig's
    // `testing.FailingAllocator`, which has no std-only equivalent.

    #[test]
    fn resize_effects_do_not_change_canonical_terminal_state() {
        reset();
        let mut authoritative = terminal(10, 5);
        let mut readonly = terminal(10, 5);
        let mut a = stream_with(&mut authoritative, |h| {
            h.effects.write_pty = Some(write_pty)
        });
        let mut r = stream_with(&mut readonly, |_| {});

        authoritative
            .modes
            .set(modes::Mode::InBandSizeReports, true);
        readonly.modes.set(modes::Mode::InBandSizeReports, true);
        let value = terminal::Resize {
            cols: 20,
            rows: 10,
            cell_size_px: Some(terminal::CellSizePx {
                width: 9,
                height: 18,
            }),
        };
        a.handler.resize(value).unwrap();
        r.handler.resize(value).unwrap();

        assert_eq!(authoritative.cols, readonly.cols);
        assert_eq!(authoritative.rows, readonly.rows);
        assert_eq!(authoritative.width_px, readonly.width_px);
        assert_eq!(authoritative.height_px, readonly.height_px);
        assert_eq!(authoritative.modes, readonly.modes);
        assert_eq!(authoritative.scrolling_region, readonly.scrolling_region);
    }

    // ---- Basic terminal actions -----------------------------------------

    #[test]
    #[ignore = "release VT throughput benchmark"]
    fn benchmark_terminal_core() {
        use std::hint::black_box;
        use std::time::Instant;

        // Keep dispatch observable without allocating a list of actions.
        struct Sink;
        impl stream::Handler for Sink {
            fn vt(&mut self, action: stream::Action) {
                black_box(action);
            }
            fn print(&mut self, cp: u32) {
                black_box(cp);
            }
            fn print_ascii(&mut self, bytes: &[u8]) {
                black_box(bytes);
            }
            fn print_slice(&mut self, cps: &[u32]) {
                black_box(cps);
            }
            fn csi_dispatch_borrowed(&mut self, csi: super::super::parser::CsiRef<'_>) -> bool {
                black_box(csi);
                true
            }
        }

        fn throughput(data: &[u8], chunk: usize, mut feed: impl FnMut(&[u8])) -> f64 {
            let mut samples = [0.0; 9];
            for sample in &mut samples {
                let start = Instant::now();
                for bytes in data.chunks(chunk) {
                    feed(black_box(bytes));
                }
                *sample = data.len() as f64 / start.elapsed().as_secs_f64() / 1048576.0;
            }
            samples.sort_unstable_by(f64::total_cmp);
            samples[samples.len() / 2]
        }

        for (name, unit) in [
            ("ascii", &b"abcdefghijklmnopqrstuvwxyz0123456789"[..]),
            ("lines", b"short line\r\n"),
            ("styled", b"\x1b[1;31merror:\x1b[0m missing argument\r\n"),
            ("redraw", b"\x1b[4;8H\x1b[Kprogress: 75%"),
            ("mixed", "café: тест 你好 e\u{301} 👩‍💻\r\n".as_bytes()),
            ("cjk", "日本語中文한국어".as_bytes()),
            ("invalid", b"\xff"),
            ("truncated", b"\xe2\x82!"),
        ] {
            let data = unit.repeat(128 * 1024 / unit.len());
            for chunk in [4096, crate::session::PTY_READ_SIZE] {
                let mut parser = stream::Stream::new(stream::Options::new(Sink));
                let parse = throughput(&data, chunk, |bytes| parser.next_slice(bytes));
                let mut t = terminal(120, 40);
                let mut core = stream_with(&mut t, |_| {});
                let full = throughput(&data, chunk, |bytes| core.next_slice_with(bytes, &mut t));
                assert!(parser.ground() && core.ground() && !core.handler.semantic_failure);
                eprintln!("{name:8} {chunk:5} bytes: parser {parse:8.2} core {full:8.2} MiB/s");
            }
        }
    }

    #[test]
    fn basic_print() {
        reset();
        let mut t = terminal(10, 10);
        let mut s = stream_with(&mut t, |_| {});
        s.next_slice(b"Hello");
        assert_eq!(5, t.screens.active().cursor.x);
        assert_eq!(0, t.screens.active().cursor.y);
        assert_eq!("Hello", plain(&mut t));
    }

    #[test]
    fn next_slice_with_rebinds_after_external_terminal_access() {
        reset();
        let mut t = terminal(10, 10);
        let mut s = stream_with(&mut t, |_| {});
        s.next_slice(b"A");
        // Reading through `t` invalidates the stream's stored pointer.
        assert_eq!("A", plain(&mut t));
        s.next_slice_with(b"B", &mut t);
        assert_eq!("AB", plain(&mut t));
    }

    #[test]
    fn cursor_movement() {
        reset();
        let mut t = terminal(10, 10);
        let mut s = stream_with(&mut t, |_| {});
        s.next_slice(b"Hello\x1b[1;1H");
        assert_eq!(0, t.screens.active().cursor.x);
        assert_eq!(0, t.screens.active().cursor.y);
        s.next_slice(b"\x1b[2;3H");
        assert_eq!(2, t.screens.active().cursor.x);
        assert_eq!(1, t.screens.active().cursor.y);
    }

    #[test]
    fn erase_operations() {
        reset();
        let mut t = terminal(20, 10);
        let mut s = stream_with(&mut t, |_| {});
        s.next_slice(b"Hello World");
        assert_eq!(11, t.screens.active().cursor.x);
        assert_eq!(0, t.screens.active().cursor.y);
        s.next_slice(b"\x1b[1;6H\x1b[K");
        assert_eq!("Hello", plain(&mut t));
    }

    #[test]
    fn tabs() {
        reset();
        let mut t = terminal(80, 10);
        let mut s = stream_with(&mut t, |_| {});
        s.next_slice(b"A\tB");
        assert_eq!(9, t.screens.active().cursor.x);
        assert_eq!("A       B", plain(&mut t));
    }

    #[test]
    fn modes() {
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |_| {});
        assert!(mode(&t, modes::Mode::Wraparound));
        s.next_slice(b"\x1b[?7l");
        assert!(!mode(&t, modes::Mode::Wraparound));
        s.next_slice(b"\x1b[?7h");
        assert!(mode(&t, modes::Mode::Wraparound));
    }

    #[test]
    fn mouse_tracking_modes_share_one_group() {
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |h| h.effects.write_pty = Some(write_pty));

        s.next_slice(b"\x1b[?1002h\x1b[?1003h\x1b[?1002$p\x1b[?1003$p");
        expect_write("\x1b[?1002;2$y\x1b[?1003;1$y");
        assert_eq!(mouse::Event::Any, t.flags.mouse_event);
        take_writes();

        // Resetting a different tracking mode still clears the group.
        s.next_slice_with(b"\x1b[?1000l\x1b[?1003$p\x1b[?1000$p", &mut t);
        expect_write("\x1b[?1003;2$y\x1b[?1000;2$y");
        assert_eq!(mouse::Event::None, t.flags.mouse_event);
        for m in modes::MOUSE_EVENT_MODES {
            assert!(!mode(&t, m));
        }
    }

    #[test]
    fn mouse_format_modes_only_reset_the_active_encoding() {
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |h| h.effects.write_pty = Some(write_pty));

        s.next_slice(b"\x1b[?1005h\x1b[?1016h\x1b[?1005$p\x1b[?1016$p");
        expect_write("\x1b[?1005;2$y\x1b[?1016;1$y");
        take_writes();

        s.next_slice(b"\x1b[?1005l\x1b[?1005$p\x1b[?1016$p");
        expect_write("\x1b[?1005;2$y\x1b[?1016;1$y");
        assert_eq!(mouse::Format::SgrPixels, t.flags.mouse_format);
        take_writes();

        s.next_slice_with(b"\x1b[?1016l\x1b[?1016$p", &mut t);
        expect_write("\x1b[?1016;2$y");
        assert_eq!(mouse::Format::X10, t.flags.mouse_format);
        for m in modes::MOUSE_FORMAT_MODES {
            assert!(!mode(&t, m));
        }
    }

    #[test]
    fn mouse_mode_save_and_restore_keep_group_consistent() {
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |_| {});

        s.next_slice(b"\x1b[?1003;1006h\x1b[?1003;1006s\x1b[?9;1005h\x1b[?1003;1006r");
        assert_eq!(mouse::Event::Any, t.flags.mouse_event);
        assert!(mode(&t, modes::Mode::MouseEventAny));
        assert!(!mode(&t, modes::Mode::MouseEventX10));
        assert_eq!(mouse::Format::Sgr, t.flags.mouse_format);
        assert!(mode(&t, modes::Mode::MouseFormatSgr));
        assert!(!mode(&t, modes::Mode::MouseFormatUtf8));

        s.next_slice_with(b"\x1bc", &mut t);
        assert_eq!(mouse::Event::None, t.flags.mouse_event);
        assert_eq!(mouse::Format::X10, t.flags.mouse_format);
        assert!(!mode(&t, modes::Mode::MouseEventAny));
        assert!(!mode(&t, modes::Mode::MouseFormatSgr));
    }

    #[test]
    fn scrolling_regions() {
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |_| {});
        s.next_slice(b"\x1b[5;20r");
        assert_eq!(4, t.scrolling_region.top);
        assert_eq!(19, t.scrolling_region.bottom);
        assert_eq!(0, t.scrolling_region.left);
        assert_eq!(79, t.scrolling_region.right);
    }

    #[test]
    fn charsets() {
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |_| {});
        s.next_slice(b"\x1b(0");
        s.next_slice(b"`");
        assert_eq!("◆", plain(&mut t));
    }

    #[test]
    fn alt_screen() {
        reset();
        let mut t = terminal(10, 5);
        let mut s = stream_with(&mut t, |_| {});
        s.next_slice(b"Primary");
        assert_eq!(
            crate::terminal::screen_set::Key::Primary,
            t.screens.active_key()
        );
        s.next_slice(b"\x1b[?1049h");
        assert_eq!(
            crate::terminal::screen_set::Key::Alternate,
            t.screens.active_key()
        );
        s.next_slice(b"Alt");
        s.next_slice(b"\x1b[?1049l");
        assert_eq!(
            crate::terminal::screen_set::Key::Primary,
            t.screens.active_key()
        );
        assert_eq!("Primary", plain(&mut t));
    }

    #[test]
    fn cursor_save_and_restore() {
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |_| {});
        s.next_slice(b"\x1b[10;15H");
        assert_eq!(14, t.screens.active().cursor.x);
        assert_eq!(9, t.screens.active().cursor.y);
        s.next_slice(b"\x1b7\x1b[1;1H");
        assert_eq!(0, t.screens.active().cursor.x);
        assert_eq!(0, t.screens.active().cursor.y);
        s.next_slice(b"\x1b8");
        assert_eq!(14, t.screens.active().cursor.x);
        assert_eq!(9, t.screens.active().cursor.y);
    }

    #[test]
    fn attributes() {
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |_| {});
        s.next_slice(b"\x1b[1mBold\x1b[0m");
        assert_eq!("Bold", plain(&mut t));
    }

    #[test]
    fn sgr_with_several_attributes_interns_one_style() {
        // The port's style set does not expose retrieval by id, so the
        // observable equivalent is the DECRQSS SGR response after the same
        // sequences.
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |_| {});
        s.next_slice(b"\x1b[31mA");
        s.next_slice(b"\x1b[0;1;3;4;38;2;10;20;30;48;5;200mBC");
        let attrs = t.print_attributes();
        assert!(attrs.contains(";1;"), "{attrs}");
        assert!(attrs.contains(";3;"), "{attrs}");
        assert!(attrs.contains(";4;"), "{attrs}");
        let deep = t.screens.active().cursor.style;
        assert!(deep.bold());
        assert!(deep.italic());
        assert_eq!(super::super::sgr::Underline::Single, deep.underline());
        assert_eq!(
            super::super::style::Color::rgb(color::RGB {
                r: 10,
                g: 20,
                b: 30
            }),
            deep.fg_color()
        );
        assert_eq!(super::super::style::Color::palette(200), deep.bg_color());
        assert_eq!("ABC", plain(&mut t));
    }

    #[test]
    fn decrqss_responses() {
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |h| h.effects.write_pty = Some(write_pty));

        s.next_slice(b"\x1b[1m\x1bP$qm\x1b\\");
        expect_write("\x1bP1$r0;1m\x1b\\");
        take_writes();

        s.next_slice(b"\x1b[0;53m\x1bP$qm\x1b\\");
        expect_write("\x1bP1$r0;53m\x1b\\");
        take_writes();

        s.next_slice(b"\x1b[0;1;3;4:3;38;5;100;48;2;1;2;3m\x1bP$qm\x1b\\");
        expect_write("\x1bP1$r0;1;3;4:3;38:5:100;48:2::1:2:3m\x1b\\");
        take_writes();
        s.next_slice(b"\x1b[0;53m");

        s.next_slice(b"\x1bP$qfoo\x1b\\");
        assert_eq!(0, cap(|c| c.write_count));
        assert!(!s.handler.semantic_failure);
        s.next_slice(b"\x1bP$qm\x1b\\");
        expect_write("\x1bP1$r0;53m\x1b\\");
    }

    #[test]
    fn decrqss_without_write_effect_is_ignored() {
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |_| {});
        s.next_slice(b"\x1bP$qm\x1b\\");
        assert!(!s.handler.semantic_failure);
    }

    #[test]
    fn xtgettcap_responses() {
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |h| h.effects.write_pty = Some(write_pty));

        // Valued capability.
        s.next_slice(b"\x1bP+q436F\x1b\\");
        expect_write("\x1bP1+r436F=323536\x1b\\");
        take_writes();

        // Boolean capability.
        s.next_slice(b"\x1bP+q616D\x1b\\");
        expect_write("\x1bP1+r616D\x1b\\");
        take_writes();

        // One response per requested key.
        s.next_slice(b"\x1bP+q616D;436F\x1b\\");
        expect_write("\x1bP1+r616D\x1b\\\x1bP1+r436F=323536\x1b\\");
        take_writes();

        // Lowercase hex is normalized by the DCS parser.
        s.next_slice(b"\x1bP+q616d;436f\x1b\\");
        expect_write("\x1bP1+r616D\x1b\\\x1bP1+r436F=323536\x1b\\");
        take_writes();

        // Unknown keys are silently skipped.
        s.next_slice(b"\x1bP+q5A5A\x1b\\");
        assert_eq!(0, cap(|c| c.write_count));
        assert!(!s.handler.semantic_failure);
    }

    #[test]
    fn xtgettcap_suppresses_unimplemented_extensions() {
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |h| h.effects.write_pty = Some(write_pty));

        // Su;Smol;Smulx;hs;mc5i;Rmol: skip status line and printer capabilities.
        s.next_slice(b"\x1bP+q5375;536D6F6C;536D756C78;6873;6D633569;526D6F6C\x1b\\");
        expect_write(concat!(
            "\x1bP1+r5375\x1b\\",
            "\x1bP1+r536D6F6C=1B5B35336D\x1b\\",
            "\x1bP1+r536D756C78=5C455B343A25703125646D\x1b\\",
            "\x1bP1+r526D6F6C=1B5B35356D\x1b\\"
        ));
    }

    #[test]
    fn xtgettcap_advertises_ms_only_with_a_permitted_write_path() {
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |h| h.effects.write_pty = Some(write_pty));

        // No host write effect: no advertisement.
        s.next_slice(b"\x1bP+q4D73\x1b\\");
        assert_eq!(0, cap(|c| c.write_count));

        // A bare sink without a policy callback may advertise.
        s.handler.effects.clipboard_write = Some(clipboard_write);
        s.next_slice(b"\x1bP+q4D73\x1b\\");
        expect_write("\x1bP1+r4D73=5C455D35323B25703125733B25703225735C303037\x1b\\");
        take_writes();

        // The host policy callback can deny it even though the sink exists.
        s.handler.effects.clipboard_write_allowed = Some(|_| false);
        s.next_slice(b"\x1bP+q4D73\x1b\\");
        assert_eq!(0, cap(|c| c.write_count));

        // And allow it again when the configuration changes.
        s.handler.effects.clipboard_write_allowed = Some(|_| true);
        s.next_slice(b"\x1bP+q4D73\x1b\\");
        expect_write("\x1bP1+r4D73=5C455D35323B25703125733B25703225735C303037\x1b\\");
    }

    #[test]
    fn xtgettcap_limit_is_bulk_and_recovers_after_overflow() {
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |h| h.effects.write_pty = Some(write_pty));

        // Exactly at the limit: both keys are answered.
        s.handler.dcs_handler.max_bytes = 9;
        s.next_slice(b"\x1bP+q436F;436F\x1b\\");
        expect_write("\x1bP1+r436F=323536\x1b\\\x1bP1+r436F=323536\x1b\\");
        take_writes();

        // One byte over: discard the whole command, including any prior run.
        for split in [0, 4, 8, 13] {
            let input = b"\x1bP+q436F;436F;\x1b\\";
            s.next_slice(&input[..split]);
            s.next_slice(&input[split..]);
            assert_eq!(0, cap(|c| c.write_count), "split {split}");
            assert!(s.ground());
        }

        // The handler recovers for the next request.
        s.next_slice(b"\x1bP+q436F\x1b\\");
        expect_write("\x1bP1+r436F=323536\x1b\\");
    }

    #[test]
    fn xtgettcap_without_write_effect_is_ignored() {
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |_| {});
        s.next_slice(b"\x1bP+q544E;616D\x1b\\");
        assert!(!s.handler.semantic_failure);
    }

    #[test]
    fn xtgettcap_tn_responses() {
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |h| h.effects.write_pty = Some(write_pty));
        let query = "\x1bP+q544E\x1b\\";

        s.next_slice(query.as_bytes());
        assert_eq!(0, cap(|c| c.write_count));

        s.handler.terminfo_name = Some(b"xterm-256color".to_vec());
        s.next_slice(query.as_bytes());
        expect_write("\x1bP1+r544E=787465726D2D323536636F6C6F72\x1b\\");
        take_writes();

        let max_name = vec![b'a'; MAX_TERMINFO_NAME_BYTES];
        s.handler.terminfo_name = Some(max_name);
        s.next_slice(query.as_bytes());
        let mut expected = String::from("\x1bP1+r544E=");
        for _ in 0..MAX_TERMINFO_NAME_BYTES {
            expected.push_str("61");
        }
        expected.push_str("\x1b\\");
        expect_write(&expected);
        take_writes();

        s.handler.terminfo_name = Some(Vec::new());
        s.next_slice(b"\x1bP+q544E;436F\x1b\\");
        // An empty TN is silent; Co is still answered from the table.
        expect_write("\x1bP1+r436F=323536\x1b\\");
        take_writes();

        s.handler.terminfo_name = Some(vec![b'a'; MAX_TERMINFO_NAME_BYTES + 1]);
        s.next_slice(query.as_bytes());
        assert_eq!(0, cap(|c| c.write_count));
        assert!(!s.handler.semantic_failure);
    }

    #[test]
    fn dcs_command_memory_is_released() {
        // Rust values release their allocations on drop; this mirror keeps the
        // same complete/incomplete command workout so the DCS state machine
        // cannot retain a command across unhook or deinit.
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |_| {});
        s.next_slice(b"\x1bP+q536D756C78\x1b\\");
        s.next_slice(b"\x1bP+q536D756C78");
        s.deinit();
    }

    /// Feed a DCS request and assert its exact reply, using the same request
    /// and response as the other DECRQSS tests.
    const DCS_REQUEST: &[u8] = b"\x1bP$qm\x1b\\";
    const DCS_RESPONSE: &str = "\x1bP1$r0m\x1b\\";

    #[test]
    fn dcs_reply_requires_complete_st() {
        // Same chunk and every split, including between ESC and `\`.
        for split in 0..=DCS_REQUEST.len() {
            reset();
            let mut t = terminal(80, 24);
            let mut s = stream_with(&mut t, |h| h.effects.write_pty = Some(write_pty));
            s.next_slice(&DCS_REQUEST[..split]);
            if split < DCS_REQUEST.len() {
                assert_eq!(0, writes().len(), "split {split}");
                s.next_slice(&DCS_REQUEST[split..]);
            }
            expect_write(DCS_RESPONSE);
            assert_eq!(1, cap(|c| c.write_count), "split {split}");
        }

        // Single-byte feeds.
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |h| h.effects.write_pty = Some(write_pty));
        let (&last, prefix) = DCS_REQUEST.split_last().unwrap();
        for &byte in prefix {
            s.next(byte);
        }
        assert_eq!(0, cap(|c| c.write_count));
        s.next(last);
        expect_write(DCS_RESPONSE);
        assert_eq!(1, cap(|c| c.write_count));

        // A DCS-end boundary stops on the ESC of ST. The reply still waits
        // for the `\` in the next feed.
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |h| h.effects.write_pty = Some(write_pty));
        let stop = s
            .next_slice_until(
                DCS_REQUEST,
                stream::BoundarySet::single(stream::Boundary::DcsEnd),
            )
            .unwrap();
        assert_eq!(DCS_REQUEST.len() - 1, stop.consumed);
        assert_eq!(0, cap(|c| c.write_count));
        s.next_slice(b"\\");
        expect_write(DCS_RESPONSE);
        assert_eq!(1, cap(|c| c.write_count));
    }

    #[test]
    fn dcs_cancel_does_not_reply() {
        for cancelled in [b"\x1bP$qm\x18", b"\x1bP$qm\x1a"] {
            for split in 0..cancelled.len() {
                reset();
                let mut t = terminal(80, 24);
                let mut s = stream_with(&mut t, |h| h.effects.write_pty = Some(write_pty));
                s.next_slice(&cancelled[..split]);
                s.next_slice(&cancelled[split..]);
                assert_eq!(0, cap(|c| c.write_count), "{cancelled:?}, split {split}");
                assert!(s.ground());
                s.next_slice(DCS_REQUEST);
                expect_write(DCS_RESPONSE);
                assert_eq!(1, cap(|c| c.write_count));
            }
        }
    }

    #[test]
    fn dcs_bare_esc_does_not_reply() {
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |h| h.effects.write_pty = Some(write_pty));

        // A bare ESC ends the feed but is only the first byte of ST.
        s.next_slice(b"\x1bP$qm");
        s.next(0x1B);
        assert_eq!(0, cap(|c| c.write_count));

        // The next byte aborts the DCS and replaces it with a CSI. The CSI
        // still works and later requests reply normally.
        s.next_slice(b"[1mB");
        assert_eq!(0, cap(|c| c.write_count));
        s.next_slice(b"\x1b[0m");
        s.next_slice(DCS_REQUEST);
        expect_write(DCS_RESPONSE);
        assert_eq!(1, cap(|c| c.write_count));

        // The replacement can also arrive in the same feed.
        take_writes();
        s.next_slice(b"\x1bP$qm\x1b[1mC");
        assert_eq!(0, cap(|c| c.write_count));
        assert_eq!("BC", plain(&mut t));

        // Per-byte feeds take the scalar path through the same decision.
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |h| h.effects.write_pty = Some(write_pty));
        for &byte in b"\x1bP$qm\x1b[1m" {
            s.next(byte);
        }
        assert_eq!(0, cap(|c| c.write_count));
    }

    #[test]
    fn dcs_c1_st_is_payload_inside_passthrough() {
        // 8-bit ST is not a DCS terminator here, matching the parser table's
        // UTF-8-safe treatment of high bytes. It must not be taken as ST.
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |h| h.effects.write_pty = Some(write_pty));
        s.next_slice(b"\x1bP+q436F\x9c");
        assert_eq!(0, cap(|c| c.write_count));
        assert_eq!(
            crate::terminal::parser::State::DcsPassthrough,
            s.parser.state
        );

        // The 0x9C became part of the XTGETTCAP key, so the complete ST below
        // ends an unknown request without a reply.
        s.next_slice(b"\x1b\\");
        assert_eq!(0, cap(|c| c.write_count));
        assert!(s.ground());
    }

    #[test]
    fn dcs_continuation_keeps_command_pending_until_st() {
        reset();
        let mut source_terminal = terminal(80, 24);
        let mut source = tracked_stream_with(&mut source_terminal, |_| {});
        // Keep the DCS prefix when a later feed ends at the ESC of ST.
        source.next_slice(b"\x1bP$q");
        source.next_slice(b"m\x1b");

        let mut continuation = Vec::new();
        source.write_continuation(&mut continuation).unwrap();
        assert_eq!(b"\x1bP$qm\x1b", continuation.as_slice());
        crate::terminal::stream_continuation::validate(&continuation).unwrap();

        let mut restored_terminal = terminal(80, 24);
        let mut restored = tracked_stream_with(&mut restored_terminal, |h| {
            h.effects.write_pty = Some(write_pty)
        });
        restored.next_slice(&continuation);
        assert_eq!(0, cap(|c| c.write_count));

        // The restored pending state is canonical and still waits for `\`.
        let mut reexport = Vec::new();
        restored.write_continuation(&mut reexport).unwrap();
        assert_eq!(continuation, reexport);
        assert_eq!(0, cap(|c| c.write_count));

        restored.next_slice(b"\\");
        expect_write(DCS_RESPONSE);
        assert_eq!(1, cap(|c| c.write_count));
    }

    #[test]
    fn osc_continuation_keeps_command_pending_until_st() {
        reset();
        let mut source_terminal = terminal(10, 10);
        let mut source = tracked_stream_with(&mut source_terminal, |_| {});
        source.next_slice(b"\x1b]4;2;rgb:12/34/56\x1b\\");
        source.next_slice(b"\x1b]4;2;?\x1b");
        assert_eq!(0, cap(|c| c.write_count));

        let mut continuation = Vec::new();
        source.write_continuation(&mut continuation).unwrap();
        assert_eq!(b"\x1b]4;2;?\x1b", continuation.as_slice());
        crate::terminal::stream_continuation::validate(&continuation).unwrap();

        let mut restored_terminal = terminal(10, 10);
        let mut restored = tracked_stream_with(&mut restored_terminal, |h| {
            h.effects.write_pty = Some(write_pty)
        });
        restored.next_slice(b"\x1b]4;2;rgb:12/34/56\x1b\\");
        restored.next_slice(&continuation);
        assert_eq!(0, cap(|c| c.write_count));

        // The restored pending state is canonical and still waits for `\`.
        let mut reexport = Vec::new();
        restored.write_continuation(&mut reexport).unwrap();
        assert_eq!(continuation, reexport);
        assert_eq!(0, cap(|c| c.write_count));

        restored.next_slice(b"\\");
        expect_write("\x1b]4;2;rgb:1212/3434/5656\x1b\\");
        assert_eq!(1, cap(|c| c.write_count));
    }

    #[test]
    fn decaln_screen_alignment() {
        reset();
        let mut t = terminal(10, 3);
        let mut s = stream_with(&mut t, |_| {});
        s.next_slice(b"\x1b#8");
        assert_eq!("EEEEEEEEEE\nEEEEEEEEEE\nEEEEEEEEEE", plain(&mut t));
        assert_eq!(0, t.screens.active().cursor.x);
        assert_eq!(0, t.screens.active().cursor.y);
    }

    #[test]
    fn full_reset() {
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |_| {});
        s.next_slice(b"Hello");
        s.next_slice(b"\x1b[10;20H");
        s.next_slice(b"\x1b[5;20r");
        s.next_slice(b"\x1b[?7l");
        s.next_slice(b"\x1b_25a1;r;cp=e0a0;AAAAAAAAAAAAAA==\x1b\\");
        assert!(t.glyph_glossary.contains(0xE0A0));

        s.next_slice(b"\x1bc");
        assert_eq!(0, t.screens.active().cursor.x);
        assert_eq!(0, t.screens.active().cursor.y);
        assert_eq!(0, t.scrolling_region.top);
        assert_eq!(23, t.scrolling_region.bottom);
        assert!(mode(&t, modes::Mode::Wraparound));
        assert!(!t.glyph_glossary.contains(0xE0A0));
    }

    #[test]
    fn glyph_protocol_apc_with_write_pty_callback() {
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |h| h.effects.write_pty = Some(write_pty));

        s.next_slice(b"\x1b_25a1;s\x1b\\");
        expect_write("\x1b_25a1;s;fmt=glyf\x1b\\");
        take_writes();

        s.next_slice(b"\x1b_25a1;r;cp=e0a0;AAAAAAAAAAAAAA==\x1b\\");
        expect_write("\x1b_25a1;r;cp=e0a0;status=0\x1b\\");
        assert!(t.glyph_glossary.contains(0xE0A0));
    }

    #[test]
    fn only_apc_introducers_reach_apc_handlers() {
        const REPLY: &str = "\x1b_25a1;s;fmt=glyf\x1b\\";

        let cases: &[(&[u8], bool)] = &[
            (b"\x1b_25a1;s\x1b\\", true),
            (b"\x1bX25a1;s\x1b\\", false),
            (b"\x1b^25a1;s\x1b\\", false),
            (b"\x1b[1\x9f25a1;s\x9c", true),
            (b"\x1b[1\x9825a1;s\x9c", false),
            (b"\x1b[1\x9e25a1;s\x9c", false),
        ];

        for &(input, expect_reply) in cases {
            for split in 0..=input.len() {
                reset();
                let mut t = terminal(80, 24);
                let mut s = stream_with(&mut t, |h| h.effects.write_pty = Some(write_pty));
                s.next_slice(&input[..split]);
                s.next_slice(&input[split..]);
                if expect_reply {
                    expect_write(REPLY);
                } else {
                    assert!(writes().is_empty(), "input {input:?} split {split}");
                }
                assert!(s.ground(), "input {input:?} split {split}");
            }

            reset();
            let mut t = terminal(80, 24);
            let mut s = stream_with(&mut t, |h| h.effects.write_pty = Some(write_pty));
            for &byte in input {
                s.next(byte);
            }
            if expect_reply {
                expect_write(REPLY);
            } else {
                assert!(writes().is_empty(), "input {input:?} scalar");
            }
            assert!(s.ground(), "input {input:?} scalar");
        }

        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |h| h.effects.write_pty = Some(write_pty));
        s.next_slice(b"\x1b_25a1;s\x18\x1b^25a1;s\x1b\\\x1bX25a1;s\x9c\x1b_25a1;s\x1b\\");
        expect_write(REPLY);
        assert_eq!(1, cap(|c| c.write_count));
    }

    #[test]
    fn ignores_query_actions() {
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |_| {});
        s.next_slice(b"\x1b[c");
        s.next_slice(b"\x1b[5n");
        s.next_slice(b"\x1b[6n");
        s.next_slice(b"\x1b]4;0;?\x1b\\");
        s.next_slice(b"\x1b]21;foreground=?\x1b\\");
        s.next_slice(b"\x1b]52;c;%%%invalid-base64%%%\x1b\\");
        s.next_slice(b"\x1b_Ga=p,i=999\x1b\\");
        s.next_slice(b"\x1b_25a1;r;cp=41;%%%invalid%%%\x1b\\");
        assert!(!s.handler.semantic_failure);
        s.next_slice(b"Test");
        assert_eq!("Test", plain(&mut t));
    }

    // ---- OSC colors ------------------------------------------------------

    #[test]
    fn osc_4_set_and_reset_palette() {
        reset();
        let mut t = terminal(10, 10);
        let mut s = stream_with(&mut t, |_| {});
        let default_color = t.colors.palette.original()[0];
        s.next_slice(b"\x1b]4;0;rgb:ff/00/00\x1b\\");
        assert_eq!(0xff, t.colors.palette.current[0].r);
        assert_eq!(0x00, t.colors.palette.current[0].g);
        assert_eq!(0x00, t.colors.palette.current[0].b);
        assert!(t.colors.palette.mask().is_set(0));
        s.next_slice(b"\x1b]104;0\x1b\\");
        assert_eq!(default_color, t.colors.palette.current[0]);
        assert!(!t.colors.palette.mask().is_set(0));
    }

    #[test]
    fn osc_104_reset_all_palette_colors() {
        reset();
        let mut t = terminal(10, 10);
        let mut s = stream_with(&mut t, |_| {});
        s.next_slice(b"\x1b]4;0;rgb:ff/00/00\x1b\\");
        s.next_slice(b"\x1b]4;1;rgb:00/ff/00\x1b\\");
        s.next_slice(b"\x1b]4;2;rgb:00/00/ff\x1b\\");
        for index in 0..3 {
            assert!(t.colors.palette.mask().is_set(index));
        }
        s.next_slice(b"\x1b]104\x1b\\");
        for index in 0..3 {
            assert_eq!(
                t.colors.palette.original()[usize::from(index)],
                t.colors.palette.current[usize::from(index)]
            );
            assert!(!t.colors.palette.mask().is_set(index));
        }
    }

    #[test]
    fn osc_10_set_and_reset_foreground_color() {
        reset();
        let mut t = terminal(10, 10);
        let mut s = stream_with(&mut t, |_| {});
        assert!(t.colors.foreground.get().is_none());
        s.next_slice(b"\x1b]10;rgb:ff/00/00\x1b\\");
        let fg = t.colors.foreground.get().unwrap();
        assert_eq!((0xff, 0x00, 0x00), (fg.r, fg.g, fg.b));
        s.next_slice(b"\x1b]110\x1b\\");
        assert!(t.colors.foreground.get().is_none());
    }

    #[test]
    fn osc_11_set_and_reset_background_color() {
        reset();
        let mut t = terminal(10, 10);
        let mut s = stream_with(&mut t, |_| {});
        let default = color::RGB {
            r: 0x10,
            g: 0x20,
            b: 0x30,
        };
        t.colors.background.default = Some(default);
        s.next_slice(b"\x1b]11;rgb:00/ff/00\x1b\\");
        let bg = t.colors.background.get().unwrap();
        assert_eq!((0x00, 0xff, 0x00), (bg.r, bg.g, bg.b));
        s.next_slice(b"\x1b]111\x1b\\");
        assert_eq!(Some(default), t.colors.background.get());
        assert_eq!(None, t.colors.background.override_color);
        let updated = color::RGB {
            r: 0x40,
            g: 0x50,
            b: 0x60,
        };
        t.colors.background.default = Some(updated);
        assert_eq!(Some(updated), t.colors.background.get());
    }

    #[test]
    fn osc_12_set_and_reset_cursor_color() {
        reset();
        let mut t = terminal(10, 10);
        let mut s = stream_with(&mut t, |_| {});
        s.next_slice(b"\x1b]12;rgb:00/00/ff\x1b\\");
        let cursor = t.colors.cursor.get().unwrap();
        assert_eq!((0x00, 0x00, 0xff), (cursor.r, cursor.g, cursor.b));
        s.next_slice(b"\x1b]112\x1b\\");
    }

    #[test]
    fn osc_selection_colors_set_query_and_reset_independently() {
        use crate::terminal::color::{RGB, TerminalColor};

        reset();
        let mut t = terminal(10, 10);
        t.colors.selection_background.default = Some(TerminalColor::CellBackground);
        t.colors.selection_foreground.default = Some(TerminalColor::Rgb(RGB::new(7, 8, 9)));
        let mut s = stream_with(&mut t, |h| h.effects.write_pty = Some(write_pty));
        s.next_slice_with(
            b"\x1b]10;#010203\x1b\\\x1b]11;#040506\x1b\\\x1b]17;?\x07\x1b]19;?\x1b\\",
            &mut t,
        );
        expect_write("\x1b]17;rgb:0404/0505/0606\x07\x1b]19;rgb:0707/0808/0909\x1b\\");
        take_writes();

        s.next_slice_with(b"\x1b]17;#abcdef\x1b\\\x1b]19;#112233\x07", &mut t);
        s.next_slice_with(b"\x1b]17;?\x07\x1b]19;?\x1b\\", &mut t);
        expect_write("\x1b]17;rgb:abab/cdcd/efef\x07\x1b]19;rgb:1111/2222/3333\x1b\\");
        take_writes();

        s.next_slice_with(
            b"\x1b]117\x1b\\\x1b[?5h\x1b]17;?\x1b\\\x1b]19;?\x07\x1b]119\x07\x1b]19;?\x07",
            &mut t,
        );
        expect_write(
            "\x1b]17;rgb:0101/0202/0303\x1b\\\x1b]19;rgb:1111/2222/3333\x07\x1b]19;rgb:0707/0808/0909\x07",
        );
    }

    #[test]
    fn osc_color_query_responses() {
        reset();
        let mut t = terminal(10, 10);
        let mut s = stream_with(&mut t, |h| h.effects.write_pty = Some(write_pty));

        s.next_slice(b"\x1b]10;?\x1b\\");
        assert!(writes().is_empty());
        s.next_slice(b"\x1b]11;?\x1b\\");
        assert!(writes().is_empty());

        s.next_slice(b"\x1b]4;2;rgb:12/34/56;2;?\x1b\\");
        expect_write("\x1b]4;2;rgb:1212/3434/5656\x1b\\");
        take_writes();

        s.next_slice(b"\x1b]10;rgb:01/02/03\x1b\\");
        s.next_slice(b"\x1b]11;rgb:04/05/06\x1b\\");
        s.next_slice(b"\x1b]12;rgb:07/08/09\x1b\\");
        s.next_slice(b"\x1b]10;?;?;?\x1b\\");
        expect_write(
            "\x1b]10;rgb:0101/0202/0303\x1b\\\x1b]11;rgb:0404/0505/0606\x1b\\\x1b]12;rgb:0707/0808/0909\x1b\\",
        );
        take_writes();

        s.next_slice(b"\x1b]112\x1b\\");
        s.next_slice(b"\x1b]12;?\x07");
        expect_write("\x1b]12;rgb:0101/0202/0303\x07");
    }

    #[test]
    fn kitty_color_protocol_set_palette() {
        reset();
        let mut t = terminal(10, 10);
        let mut s = stream_with(&mut t, |_| {});
        s.next_slice(b"\x1b]21;5=rgb:ff/00/ff\x1b\\");
        assert_eq!(0xff, t.colors.palette.current[5].r);
        assert_eq!(0x00, t.colors.palette.current[5].g);
        assert_eq!(0xff, t.colors.palette.current[5].b);
        assert!(t.colors.palette.mask().is_set(5));
        assert!(t.flags.dirty.palette);
    }

    #[test]
    fn kitty_color_protocol_reset_palette() {
        reset();
        let mut t = terminal(10, 10);
        let mut s = stream_with(&mut t, |_| {});
        let original = t.colors.palette.original()[7];
        s.next_slice(b"\x1b]21;7=rgb:aa/bb/cc\x1b\\");
        assert!(t.colors.palette.mask().is_set(7));
        s.next_slice(b"\x1b]21;7=\x1b\\");
        assert_eq!(original, t.colors.palette.current[7]);
        assert!(!t.colors.palette.mask().is_set(7));
    }

    #[test]
    fn kitty_color_protocol_set_foreground() {
        reset();
        let mut t = terminal(10, 10);
        let mut s = stream_with(&mut t, |_| {});
        s.next_slice(b"\x1b]21;foreground=rgb:12/34/56\x1b\\");
        let fg = t.colors.foreground.get().unwrap();
        assert_eq!((0x12, 0x34, 0x56), (fg.r, fg.g, fg.b));
    }

    #[test]
    fn kitty_color_protocol_set_background() {
        reset();
        let mut t = terminal(10, 10);
        let mut s = stream_with(&mut t, |_| {});
        s.next_slice(b"\x1b]21;background=rgb:78/9a/bc\x1b\\");
        let bg = t.colors.background.get().unwrap();
        assert_eq!((0x78, 0x9a, 0xbc), (bg.r, bg.g, bg.b));
    }

    #[test]
    fn kitty_color_protocol_set_cursor() {
        reset();
        let mut t = terminal(10, 10);
        let mut s = stream_with(&mut t, |_| {});
        s.next_slice(b"\x1b]21;cursor=rgb:de/f0/12\x1b\\");
        let cursor = t.colors.cursor.get().unwrap();
        assert_eq!((0xde, 0xf0, 0x12), (cursor.r, cursor.g, cursor.b));
    }

    #[test]
    fn kitty_color_protocol_reset_foreground() {
        reset();
        let mut t = terminal(10, 10);
        let mut s = stream_with(&mut t, |_| {});
        s.next_slice(b"\x1b]21;foreground=rgb:11/22/33\x1b\\");
        assert!(t.colors.foreground.get().is_some());
        s.next_slice(b"\x1b]21;foreground=\x1b\\");
        assert!(t.colors.foreground.get().is_none());
    }

    #[test]
    fn kitty_color_protocol_query_responses() {
        reset();
        let mut t = terminal(10, 10);
        let mut s = stream_with(&mut t, |h| h.effects.write_pty = Some(write_pty));

        s.next_slice(b"\x1b]21;background=?\x1b\\");
        expect_write("\x1b]21;background=\x1b\\");
        take_writes();

        s.next_slice(b"\x1b]21;foreground=rgb:12/34/56;2=rgb:aa/bb/cc\x1b\\");
        s.next_slice(b"\x1b]21;foreground=?;background=?;2=?\x1b\\");
        expect_write("\x1b]21;foreground=rgb:12/34/56;background=;2=rgb:aa/bb/cc\x1b\\");
    }

    #[test]
    fn kitty_color_protocol_reports_unknown_fields_in_request_order() {
        reset();
        let mut t = terminal(10, 10);
        let mut s = stream_with(&mut t, |h| h.effects.write_pty = Some(write_pty));
        s.next_slice_with(
            b"\x1b]21;;foreground=#123456;nonsense=?;foreground=?;x=#aabbcc;xy;x=;visual_bell=?;256=?;selection_background=?;\x07",
            &mut t,
        );
        expect_write(
            "\x1b]21;unknown=bm9uc2Vuc2U;foreground=rgb:12/34/56;unknown=eA;unknown=eHk;unknown=eA;unknown=dmlzdWFsX2JlbGw;unknown=MjU2;selection_background=\x07",
        );
        take_writes();

        s.next_slice_with(b"\x1b]21;z\xff=?\x1b\\", &mut t);
        expect_write("\x1b]21;unknown=ev8\x1b\\");
    }

    #[test]
    fn kitty_cell_colors_distinguish_dynamic_from_reset() {
        use crate::terminal::color::{RGB, TerminalColor};

        reset();
        let mut t = terminal(10, 10);
        t.colors.cursor_text.default = Some(TerminalColor::Rgb(RGB::new(10, 11, 12)));
        t.colors.selection_background.default = Some(TerminalColor::Rgb(RGB::new(1, 2, 3)));
        t.colors.selection_foreground.default = Some(TerminalColor::CellBackground);
        let mut s = stream_with(&mut t, |h| h.effects.write_pty = Some(write_pty));
        s.next_slice_with(
            b"\x1b]17;#123456\x07\x1b]21;selection_background=?;selection_foreground=?;cursor_text=?\x07",
            &mut t,
        );
        expect_write(
            "\x1b]21;selection_background=rgb:12/34/56;selection_foreground=;cursor_text=rgb:0a/0b/0c\x07",
        );
        take_writes();

        s.next_slice_with(
            b"\x1b]21;selection_background=;selection_foreground=#aabbcc;cursor_text=;selection_background=?;selection_foreground=?;cursor_text=?\x1b\\\x1b]19;?\x07",
            &mut t,
        );
        expect_write(
            "\x1b]21;selection_background=;selection_foreground=rgb:aa/bb/cc;cursor_text=\x1b\\\x1b]19;rgb:aaaa/bbbb/cccc\x07",
        );
        take_writes();

        s.next_slice_with(
            b"\x1b]21;selection_background;selection_foreground;cursor_text;selection_background=?;selection_foreground=?;cursor_text=?\x07",
            &mut t,
        );
        expect_write(
            "\x1b]21;selection_background=rgb:01/02/03;selection_foreground=;cursor_text=rgb:0a/0b/0c\x07",
        );
    }

    #[test]
    fn palette_dirty_flag_set_on_color_change() {
        reset();
        let mut t = terminal(10, 10);
        let mut s = stream_with(&mut t, |_| {});
        t.flags.dirty.palette = false;
        s.next_slice(b"\x1b]4;0;rgb:ff/00/00\x1b\\");
        assert!(t.flags.dirty.palette);
        t.flags.dirty.palette = false;
        s.next_slice(b"\x1b]104;0\x1b\\");
        assert!(t.flags.dirty.palette);
        t.flags.dirty.palette = false;
        s.next_slice(b"\x1b]21;1=rgb:00/ff/00\x1b\\");
        assert!(t.flags.dirty.palette);
    }

    // ---- Semantic prompts ------------------------------------------------

    #[test]
    fn semantic_prompt_fresh_line() {
        reset();
        let mut t = terminal(10, 10);
        let mut s = stream_with(&mut t, |_| {});
        s.next_slice(b"Hello\x1b]133;L\x07");
        assert_eq!(0, t.screens.active().cursor.x);
        assert_eq!(1, t.screens.active().cursor.y);
    }

    #[test]
    fn semantic_prompt_fresh_line_new_prompt() {
        reset();
        let mut t = terminal(10, 10);
        let mut s = stream_with(&mut t, |_| {});
        s.next_slice(b"Hello");
        s.next_slice(b"\x1b]133;A\x07");
        assert_eq!(0, t.screens.active().cursor.x);
        assert_eq!(1, t.screens.active().cursor.y);
        assert_eq!(
            crate::terminal::page::SemanticContent::Prompt,
            t.screens.active().cursor.semantic_content
        );
        s.next_slice(b"prompt$ ");
        s.next_slice(b"\x1b]133;A;redraw=1\x07");
        assert_eq!(
            osc::semantic_prompt::Redraw::True,
            t.flags.shell_redraws_prompt
        );
    }

    #[test]
    fn semantic_prompt_end_of_input_then_start_output() {
        reset();
        let mut t = terminal(10, 10);
        let mut s = stream_with(&mut t, |_| {});
        s.next_slice(b"Hello");
        s.next_slice(b"\x1b]133;A\x07");
        s.next_slice(b"prompt$ ");
        s.next_slice(b"\x1b]133;B\x07");
        assert_eq!(
            crate::terminal::page::SemanticContent::Input,
            t.screens.active().cursor.semantic_content
        );
        s.next_slice(b"\x1b]133;C\x07");
        assert_eq!(
            crate::terminal::page::SemanticContent::Output,
            t.screens.active().cursor.semantic_content
        );
    }

    #[test]
    fn semantic_prompt_prompt_start() {
        reset();
        let mut t = terminal(10, 10);
        let mut s = stream_with(&mut t, |_| {});
        s.next_slice(b"Hello");
        s.next_slice(b"\x1b]133;P\x07");
        assert_eq!(
            crate::terminal::page::SemanticContent::Prompt,
            t.screens.active().cursor.semantic_content
        );
        assert_eq!(5, t.screens.active().cursor.x);
        assert_eq!(0, t.screens.active().cursor.y);
    }

    #[test]
    fn semantic_prompt_new_command() {
        reset();
        let mut t = terminal(10, 10);
        let mut s = stream_with(&mut t, |_| {});
        s.next_slice(b"Hello");
        s.next_slice(b"\x1b]133;N\x07");
        assert_eq!(0, t.screens.active().cursor.x);
        assert_eq!(1, t.screens.active().cursor.y);
        assert_eq!(
            crate::terminal::page::SemanticContent::Prompt,
            t.screens.active().cursor.semantic_content
        );
    }

    #[test]
    fn semantic_prompt_new_command_at_column_zero() {
        reset();
        let mut t = terminal(10, 10);
        let mut s = stream_with(&mut t, |_| {});
        s.next_slice(b"\x1b]133;N\x07");
        assert_eq!(0, t.screens.active().cursor.x);
        assert_eq!(0, t.screens.active().cursor.y);
        assert_eq!(
            crate::terminal::page::SemanticContent::Prompt,
            t.screens.active().cursor.semantic_content
        );
    }

    #[test]
    fn semantic_prompt_end_prompt_start_input_terminate_eol_clears_on_linefeed() {
        reset();
        let mut t = terminal(10, 10);
        let mut s = stream_with(&mut t, |_| {});
        s.next_slice(b"\x1b]133;I\x07");
        assert_eq!(
            crate::terminal::page::SemanticContent::Input,
            t.screens.active().cursor.semantic_content
        );
        s.next_slice(b"\n");
        assert_eq!(
            crate::terminal::page::SemanticContent::Output,
            t.screens.active().cursor.semantic_content
        );
    }

    // ---- Effects ---------------------------------------------------------

    #[test]
    fn bell_effect_callback() {
        reset();
        let mut t = terminal(80, 24);
        {
            let mut s = stream_with(&mut t, |_| {});
            s.next_slice(b"\x07");
            s.next_slice(b"AfterBell");
            assert_eq!("AfterBell", plain(&mut t));
        }
        t.full_reset();
        let mut s = stream_with(&mut t, |h| h.effects.bell = Some(bell));
        s.next_slice(b"\x07");
        assert_eq!(1, cap(|c| c.bell));
        s.next_slice(b"\x07\x07");
        assert_eq!(3, cap(|c| c.bell));
    }

    #[test]
    fn desktop_notification_effect_callback() {
        reset();
        let mut t = terminal(80, 24);
        {
            let mut s = stream_with(&mut t, |_| {});
            s.next_slice(b"\x1b]9;Ignored\x1b\\AfterNotification");
            assert_eq!("AfterNotification", plain(&mut t));
        }
        t.full_reset();
        let mut s = stream_with(&mut t, |h| {
            h.effects.desktop_notification = Some(desktop_notification)
        });
        s.next_slice(b"\x1b]9;Build ");
        assert_eq!(0, cap(|c| c.notifications.len()));
        s.next_slice(b"complete\x1b\\");
        assert_eq!(1, cap(|c| c.notifications.len()));
        let (title, body) = cap(|c| c.notifications[0].clone());
        assert_eq!(b"".to_vec(), title);
        assert_eq!(b"Build complete".to_vec(), body);

        s.next_slice(b"\x1b]777;notify;Codex;Needs attention\x07");
        assert_eq!(2, cap(|c| c.notifications.len()));
        let (title, body) = cap(|c| c.notifications[1].clone());
        assert_eq!(b"Codex".to_vec(), title);
        assert_eq!(b"Needs attention".to_vec(), body);
    }

    #[derive(Default)]
    struct ResizeCapture {
        calls: usize,
        rows: u16,
        columns: u16,
    }

    thread_local! {
        static RESIZE_CAPTURE: RefCell<ResizeCapture> = RefCell::new(ResizeCapture::default());
    }

    fn resize_window_capture(_: &mut Handler, request: &ResizeWindow) {
        RESIZE_CAPTURE.with(|cap| {
            let mut cap = cap.borrow_mut();
            cap.calls += 1;
            let ResizeWindow::Grid(grid) = request;
            cap.rows = grid.rows;
            cap.columns = grid.columns;
        });
    }

    #[test]
    fn resize_window_effect_callback() {
        reset();
        RESIZE_CAPTURE.with(|c| *c.borrow_mut() = ResizeCapture::default());
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |h| {
            h.effects.resize_window = Some(resize_window_capture)
        });
        s.next_slice(b"\x1b[8;30;100t");
        assert_eq!(1, RESIZE_CAPTURE.with(|c| c.borrow().calls));
        assert_eq!(
            (30, 100),
            RESIZE_CAPTURE.with(|c| {
                let c = c.borrow();
                (c.rows, c.columns)
            })
        );
        s.next_slice(b"\x1b[8;;120t");
        assert_eq!(2, RESIZE_CAPTURE.with(|c| c.borrow().calls));
        assert_eq!(
            (0, 120),
            RESIZE_CAPTURE.with(|c| {
                let c = c.borrow();
                (c.rows, c.columns)
            })
        );
        assert_eq!(80, t.cols);
        assert_eq!(24, t.rows);
    }

    #[test]
    fn resize_window_without_effect() {
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |_| {});
        s.next_slice(b"\x1b[8;30;100t");
        assert_eq!(80, t.cols);
        assert_eq!(24, t.rows);
    }

    #[test]
    fn progress_report_effect_callback() {
        reset();
        let mut t = terminal(80, 24);
        {
            let mut s = stream_with(&mut t, |_| {});
            s.next_slice(b"\x1b]9;4;1;25\x1b\\");
        }
        let mut s = stream_with(&mut t, |h| {
            h.effects.progress_report = Some(progress_report)
        });
        let cases: &[(&[u8], osc::ProgressState, Option<u8>)] = &[
            (b"\x1b]9;4;0;\x1b\\", osc::ProgressState::Remove, None),
            (b"\x1b]9;4;1;42\x07", osc::ProgressState::Set, Some(42)),
            (b"\x1b]9;4;2;7\x1b\\", osc::ProgressState::Error, Some(7)),
            (b"\x1b]9;4;3\x1b\\", osc::ProgressState::Indeterminate, None),
            (b"\x1b]9;4;4;75\x1b\\", osc::ProgressState::Pause, Some(75)),
        ];
        for (index, (sequence, state, progress)) in cases.iter().enumerate() {
            let midpoint = sequence.len() / 2;
            s.next_slice(&sequence[..midpoint]);
            assert_eq!(index, cap(|c| c.progress.len()));
            s.next_slice(&sequence[midpoint..]);
            assert_eq!(index + 1, cap(|c| c.progress.len()));
            assert_eq!((*state, *progress), cap(|c| c.progress[index]));
        }

        s.next_slice(b"\x1b]9;4;1;50\x1b\\");
        assert_eq!(cases.len() + 1, cap(|c| c.progress.len()));
        assert_eq!(
            osc::ProgressState::Set,
            cap(|c| c.progress.last().unwrap().0)
        );
        s.next_slice(b"\x1bc");
        assert_eq!(cases.len() + 2, cap(|c| c.progress.len()));
        assert_eq!(
            (osc::ProgressState::Remove, None),
            cap(|c| *c.progress.last().unwrap())
        );
    }

    #[test]
    fn program_status_effect_callback() {
        reset();
        let mut t = terminal(80, 24);
        {
            let mut s = stream_with(&mut t, |h| h.effects.write_pty = Some(write_pty));
            s.next_slice(b"\x1b]7501;?\x1b\\\x1b]7501;state=idle\x1b\\");
            assert_eq!(0, cap(|c| c.write_count));
        }

        let mut s = stream_with(&mut t, |h| {
            h.effects.write_pty = Some(write_pty);
            h.effects.program_status = Some(program_status);
        });
        let reply =
            "\x1b]7501;?:states=idle,working,done,blocked,error:kinds=permission,question,auth";
        s.next_slice(b"\x1b]7501;?\x1b\\");
        expect_write(&format!("{reply}\x1b\\"));
        take_writes();
        s.next_slice(b"\x1b]7501;?\x07");
        expect_write(&format!("{reply}\x07"));
        take_writes();
        assert_eq!(0, cap(|c| c.program.len()));

        s.next_slice(b"\x1b]7501;state=working:id=sync:msg=U3lu");
        assert_eq!(0, cap(|c| c.program.len()));
        s.next_slice(b"Y2luZyBwaG90b3M=\x1b\\");
        assert_eq!(1, cap(|c| c.program.len()));
        let (state, data) = cap(|c| c.program[0].clone());
        assert_eq!(osc::program_status::State::Working, state);
        assert!(data.windows(4).any(|w| w == b"sync"));
        assert!(
            data.windows(b"U3luY2luZyBwaG90b3M=".len())
                .any(|w| w == b"U3luY2luZyBwaG90b3M=")
        );

        s.next_slice(b"\x1bc");
        assert_eq!(2, cap(|c| c.program.len()));
        let (state, data) = cap(|c| c.program[1].clone());
        assert_eq!(osc::program_status::State::Clear, state);
        assert!(data.is_empty());
        assert_eq!(0, cap(|c| c.write_count));
    }

    #[test]
    fn semantic_prompt_effect_callback() {
        reset();
        let mut t = terminal(80, 24);
        {
            let mut s = stream_with(&mut t, |_| {});
            s.next_slice(b"\x1b]133;C;cmdline_url=ls\x1b\\");
        }
        let mut s = stream_with(&mut t, |h| {
            h.effects.semantic_prompt = Some(semantic_prompt)
        });
        let last = || cap(|c| c.prompts.last().unwrap().clone());
        let count = || cap(|c| c.prompts.len());

        s.next_slice(b"abc\x1b]133;A\x07");
        assert_eq!(1, count());
        assert_eq!(SemanticPromptKind::PromptStart, last().kind);
        assert_eq!(SemanticPromptPromptKind::Primary, last().prompt_kind);
        assert_eq!(0, t.screens.active().cursor.x);

        s.next_slice(b"\x1b]133;P;k=r\x07");
        assert_eq!(2, count());
        assert_eq!(SemanticPromptPromptKind::Right, last().prompt_kind);
        s.next_slice(b"\x1b]133;P;k=c\x07");
        assert_eq!(SemanticPromptPromptKind::Continuation, last().prompt_kind);
        s.next_slice(b"\x1b]133;P;k=s\x07");
        assert_eq!(SemanticPromptPromptKind::Secondary, last().prompt_kind);
        s.next_slice(b"\x1b]133;P;k=x\x07");
        assert_eq!(SemanticPromptPromptKind::Primary, last().prompt_kind);

        s.next_slice(b"\x1b]133;N\x07");
        assert_eq!(SemanticPromptKind::PromptStart, last().kind);
        s.next_slice(b"\x1b]133;B\x07");
        assert_eq!(SemanticPromptKind::InputStart, last().kind);
        s.next_slice(b"\x1b]133;I\x07");
        assert_eq!(SemanticPromptKind::InputStart, last().kind);

        s.next_slice(b"\x1b]133;C;cmdline_url=ls%20-la\x07");
        assert_eq!(SemanticPromptKind::OutputStart, last().kind);
        assert_eq!(b"ls -la".to_vec(), last().command);
        s.next_slice(b"\x1b]133;C;cmdline='echo hi'\x07");
        assert_eq!(b"echo hi".to_vec(), last().command);
        s.next_slice(b"\x1b]133;C\x07");
        assert!(last().command.is_empty());
        s.next_slice(b"\x1b]133;C;cmdline='bad\x07");
        assert!(last().command.is_empty());

        s.next_slice(b"\x1b]133;D;1\x07");
        assert_eq!(SemanticPromptKind::CommandEnd, last().kind);
        assert_eq!(Some(1), last().exit_code);
        assert!(last().err.is_empty());
        s.next_slice(b"\x1b]133;D\x07");
        assert_eq!(None, last().exit_code);
        s.next_slice(b"\x1b]133;D;-2;err=boom\x07");
        assert_eq!(Some(-2), last().exit_code);
        assert_eq!(b"boom".to_vec(), last().err);

        let before = count();
        s.next_slice(b"\x1b]133;L\x07");
        assert_eq!(before, count());
        s.next_slice(b"\x1b]133;Lx\x07\x1b]133;Z\x07");
        assert_eq!(before, count());
    }

    #[test]
    fn reset_effect_callback() {
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |h| {
            h.effects.progress_report = Some(progress_report);
            h.effects.reset = Some(reset_effect);
        });

        s.next_slice(b"\x1b[!p");
        assert_eq!(0, cap(|c| c.resets));
        s.next_slice(b"abc\x1bc");
        assert_eq!(1, cap(|c| c.resets));
        assert_eq!(
            (osc::ProgressState::Remove, None),
            cap(|c| *c.progress.last().unwrap())
        );
        assert_eq!(0, t.screens.active().cursor.x);
    }

    #[test]
    fn clipboard_write_effect_callback() {
        reset();
        let mut t = terminal(80, 24);
        {
            let mut s = stream_with(&mut t, |_| {});
            s.next_slice(b"\x1b]52;c;aGVsbG8=\x1b\\");
            s.next_slice(b"AfterClipboard");
            assert_eq!("AfterClipboard", plain(&mut t));
        }
        t.full_reset();
        cap(|c| c.clipboard_write_result = Some(clipboard::WriteResult::Denied));
        let mut s = stream_with(&mut t, |h| {
            h.effects.clipboard_write = Some(clipboard_write)
        });

        let cases: &[(&[u8], clipboard::Location, &[u8])] = &[
            (
                b"\x1b]52;c;aGVsbG8=\x1b\\",
                clipboard::Location::Standard,
                b"hello",
            ),
            (
                b"\x1b]52;s;d29ybGQ=\x07",
                clipboard::Location::Selection,
                b"world",
            ),
            (
                b"\x1b]52;p;cHJpbWFyeQ==\x1b\\",
                clipboard::Location::Primary,
                b"primary",
            ),
            (
                b"\x1b]52;0;Y3V0\x1b\\",
                clipboard::Location::Standard,
                b"cut",
            ),
            (
                b"\x1b]52;x;ZmFsbGJhY2s=\x1b\\",
                clipboard::Location::Standard,
                b"fallback",
            ),
            (
                b"\x1b]52;c;YQBi\x1b\\",
                clipboard::Location::Standard,
                b"a\x00b",
            ),
            (
                b"\x1b]52;c;dW5wYWRkZWQ\x1b\\",
                clipboard::Location::Standard,
                b"unpadded",
            ),
        ];
        for (index, (sequence, location, data)) in cases.iter().enumerate() {
            s.next_slice(sequence);
            assert_eq!(index + 1, cap(|c| c.clipboard_writes.len()));
            let record = cap(|c| c.clipboard_writes[index].clone());
            assert_eq!(*location, record.location);
            assert_eq!(1, record.contents.len());
            assert_eq!("text/plain", record.contents[0].0);
            assert_eq!(*data, record.contents[0].1.as_slice());
        }

        s.next_slice(b"\x1b]52;s;\x1b\\");
        assert_eq!(cases.len() + 1, cap(|c| c.clipboard_writes.len()));
        let record = cap(|c| c.clipboard_writes.last().unwrap().clone());
        assert_eq!(clipboard::Location::Selection, record.location);
        assert!(record.contents.is_empty());

        s.next_slice(b"\x1b]52;c;?\x1b\\");
        s.next_slice(b"\x1b]52;c;***\x1b\\");
        s.next_slice(b"\x1b]52;c;SGVs!!!bG8=\x1b\\");
        s.next_slice(b"\x1b]52;c;aGVs bG8=\x1b\\");
        assert_eq!(cases.len() + 1, cap(|c| c.clipboard_writes.len()));

        s.next_slice(b"\x1b]1337;Copy=:aVRlcm0y\x1b\\");
        assert_eq!(cases.len() + 2, cap(|c| c.clipboard_writes.len()));
        let record = cap(|c| c.clipboard_writes.last().unwrap().clone());
        assert_eq!(clipboard::Location::Standard, record.location);
        assert_eq!("text/plain", record.contents[0].0);
        assert_eq!(b"iTerm2".to_vec(), record.contents[0].1);

        s.next_slice(b"\x1b]52;p;ZnJh");
        s.next_slice(b"Z21lbnRlZA==\x1b");
        s.next_slice(b"\\");
        assert_eq!(cases.len() + 3, cap(|c| c.clipboard_writes.len()));
        let record = cap(|c| c.clipboard_writes.last().unwrap().clone());
        assert_eq!(clipboard::Location::Primary, record.location);
        assert_eq!(b"fragmented".to_vec(), record.contents[0].1);
    }

    #[test]
    fn clipboard_read_effect_callback() {
        reset();
        let mut t = terminal(80, 24);
        {
            let mut s = stream_with(&mut t, |h| h.effects.write_pty = Some(write_pty));
            s.next_slice(b"\x1b]52;c;?\x1b\\");
            assert!(writes().is_empty());
        }

        cap(|c| {
            c.read_spec = Some(ReadSpec {
                status: 0,
                contents: vec![("text/plain".into(), b"hello".to_vec())],
                available: vec![],
                remember: false,
            })
        });
        let mut s = stream_with(&mut t, |h| {
            h.effects.write_pty = Some(write_pty);
            h.effects.clipboard_read = Some(clipboard_read);
        });

        s.next_slice(b"\x1b]52;c;?\x1b\\");
        assert_eq!(1, cap(|c| c.clipboard_reads.len()));
        let read = cap(|c| c.clipboard_reads[0].clone());
        assert_eq!(clipboard::Location::Standard, read.location);
        assert_eq!(vec!["text/plain"], read.mimes);
        assert!(!read.list);
        assert!(read.name.is_empty());
        assert!(!read.granted);
        assert!(!read.can_remember);
        expect_write("\x1b]52;c;aGVsbG8=\x1b\\");
        take_writes();

        s.next_slice(b"\x1b]52;p;?\x07");
        assert_eq!(
            clipboard::Location::Primary,
            cap(|c| c.clipboard_reads.last().unwrap().location)
        );
        expect_write("\x1b]52;p;aGVsbG8=\x07");
        take_writes();

        cap(|c| {
            c.read_spec = Some(ReadSpec {
                status: 0,
                contents: vec![
                    ("image/png".into(), b"\x89PNG".to_vec()),
                    ("UTF8_STRING".into(), b"hi".to_vec()),
                ],
                available: vec![],
                remember: true,
            })
        });
        s.next_slice(b"\x1b]52;s;?\x1b\\");
        assert_eq!(
            clipboard::Location::Selection,
            cap(|c| c.clipboard_reads.last().unwrap().location)
        );
        expect_write("\x1b]52;s;aGk=\x1b\\");
        take_writes();

        for status in [1, 2, 3, 4] {
            cap(|c| {
                c.read_spec = Some(ReadSpec {
                    status,
                    ..Default::default()
                })
            });
            s.next_slice(b"\x1b]52;c;?\x1b\\");
            expect_write("\x1b]52;c;\x1b\\");
            take_writes();
        }
        cap(|c| {
            c.read_spec = Some(ReadSpec {
                status: 0,
                ..Default::default()
            })
        });
        s.next_slice(b"\x1b]52;c;?\x1b\\");
        expect_write("\x1b]52;c;\x1b\\");
        take_writes();

        cap(|c| c.read_spec = None);
        s.next_slice(b"\x1b]52;c;?\x1b\\");
        expect_write("\x1b]52;c;\x1b\\");
    }

    // ---- Kitty clipboard ------------------------------------------------

    fn kitty_read_reply(
        contents: &[(&str, &[u8])],
        available: &[&str],
        remember: bool,
    ) -> ReadSpec {
        ReadSpec {
            status: 0,
            contents: contents
                .iter()
                .map(|(mime, data)| ((*mime).to_owned(), data.to_vec()))
                .collect(),
            available: available.iter().map(|mime| (*mime).to_owned()).collect(),
            remember,
        }
    }

    #[test]
    fn kitty_clipboard_write_transaction_round_trip() {
        reset();
        let mut t = terminal(80, 24);
        cap(|c| {
            c.clipboard_write_result = Some(clipboard::WriteResult::Success(Default::default()))
        });
        let mut s = stream_with(&mut t, |h| {
            h.effects.write_pty = Some(write_pty);
            h.effects.clipboard_write = Some(clipboard_write);
        });

        s.next_slice(b"\x1b]5522;type=write:id=42\x1b\\");
        s.next_slice(b"\x1b]5522;type=wdata:mime=dGV4dC9wbGFpbg==;R2hvc3Q=\x1b\\");
        s.next_slice(b"\x1b]5522;type=wdata:mime=dGV4dC9wbGFpbg==;dHk=\x1b\\");
        s.next_slice(b"\x1b]5522;type=wdata:mime=dGV4dC9odG1s;PGI+aGk8L2I+\x1b\\");
        s.next_slice(b"\x1b]5522;type=walias:mime=dGV4dC9wbGFpbg==;VEVYVCBVVEY4X1NUUklORw==\x1b\\");
        assert_eq!(0, cap(|c| c.clipboard_writes.len()));
        assert!(writes().is_empty());

        s.next_slice(b"\x1b]5522;type=wdata\x1b\\");
        assert_eq!(1, cap(|c| c.clipboard_writes.len()));
        let record = cap(|c| c.clipboard_writes[0].clone());
        assert_eq!(clipboard::Location::Standard, record.location);
        assert_eq!(4, record.contents.len());
        assert_eq!("text/plain", record.contents[0].0);
        assert_eq!(b"Ghostty".to_vec(), record.contents[0].1);
        assert_eq!("text/html", record.contents[1].0);
        assert_eq!(b"<b>hi</b>".to_vec(), record.contents[1].1);
        assert_eq!("TEXT", record.contents[2].0);
        assert_eq!(b"Ghostty".to_vec(), record.contents[2].1);
        assert_eq!("UTF8_STRING", record.contents[3].0);
        expect_write("\x1b]5522;type=write:status=DONE:id=42\x1b\\");

        s.next_slice(b"\x1b]5522;type=wdata\x1b\\");
        assert_eq!(1, cap(|c| c.clipboard_writes.len()));
    }

    #[test]
    fn kitty_clipboard_write_result_maps_to_response_status() {
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |h| {
            h.effects.write_pty = Some(write_pty);
            h.effects.clipboard_write = Some(clipboard_write);
        });

        let cases: &[(Option<clipboard::WriteResult>, &str)] = &[
            (
                Some(clipboard::WriteResult::Success(Default::default())),
                "\x1b]5522;type=write:status=DONE\x1b\\",
            ),
            (
                Some(clipboard::WriteResult::Denied),
                "\x1b]5522;type=write:status=EPERM\x1b\\",
            ),
            (
                Some(clipboard::WriteResult::Unsupported),
                "\x1b]5522;type=write:status=ENOSYS\x1b\\",
            ),
            (
                Some(clipboard::WriteResult::Busy),
                "\x1b]5522;type=write:status=EBUSY\x1b\\",
            ),
            (
                Some(clipboard::WriteResult::InvalidData),
                "\x1b]5522;type=write:status=EINVAL\x1b\\",
            ),
            (
                Some(clipboard::WriteResult::IoError),
                "\x1b]5522;type=write:status=EIO\x1b\\",
            ),
            (None, "\x1b]5522;type=write:status=EPERM\x1b\\"),
        ];
        for (result, response) in cases {
            reset();
            cap(|c| c.clipboard_write_result = *result);
            s.next_slice(b"\x1b]5522;type=write\x1b\\");
            s.next_slice(b"\x1b]5522;type=wdata\x1b\\");
            assert_eq!(1, cap(|c| c.clipboard_writes.len()));
            assert!(cap(|c| c.clipboard_writes[0].contents.is_empty()));
            expect_write(response);
        }

        reset();
        cap(|c| {
            c.clipboard_write_result = Some(clipboard::WriteResult::Success(Default::default()))
        });
        s.next_slice(b"\x1b]5522;type=write:loc=primary\x07");
        s.next_slice(b"\x1b]5522;type=wdata\x07");
        assert_eq!(
            clipboard::Location::Primary,
            cap(|c| c.clipboard_writes[0].location)
        );
        expect_write("\x1b]5522;type=write:status=DONE\x07");

        reset();
        cap(|c| c.clipboard_write_result = Some(clipboard::WriteResult::Unsupported));
        s.next_slice(b"\x1b]5522;type=write:loc=primary:id=p1\x1b\\");
        s.next_slice(b"\x1b]5522;type=wdata\x1b\\");
        expect_write("\x1b]5522;type=write:status=ENOSYS:id=p1\x1b\\");
    }

    #[test]
    fn kitty_clipboard_write_without_clipboard_effect_responds_enosys() {
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |h| h.effects.write_pty = Some(write_pty));
        s.next_slice(b"\x1b]5522;type=write:id=x\x1b\\");
        expect_write("\x1b]5522;type=write:status=ENOSYS:id=x\x1b\\");
        s.next_slice(b"\x1b]5522;type=wdata:mime=dGV4dC9wbGFpbg==;R2hvc3Q=\x1b\\");
        s.next_slice(b"\x1b]5522;type=wdata\x1b\\");
        expect_write("\x1b]5522;type=write:status=ENOSYS:id=x\x1b\\");
    }

    #[test]
    fn kitty_clipboard_read_without_effect_is_denied_with_eperm() {
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |h| h.effects.write_pty = Some(write_pty));
        s.next_slice(b"\x1b]5522;type=read:loc=primary:id=*4 2*;dGV4dC9wbGFpbg==\x1b\\");
        expect_write("\x1b]5522;type=read:status=EPERM:id=42\x1b\\");
        take_writes();

        s.next_slice(b"\x1b]5522;type=read\x07");
        expect_write("\x1b]5522;type=read:status=EPERM\x07");
        take_writes();

        s.next_slice(b"\x1b]5522;type=read;!!!\x1b\\");
        assert!(writes().is_empty());
    }

    #[test]
    fn kitty_clipboard_read_round_trip() {
        reset();
        let mut t = terminal(80, 24);
        cap(|c| {
            c.read_spec = Some(kitty_read_reply(
                &[
                    ("image/png", b"\x89PNG"),
                    ("text/html", b"<b>hi</b>"),
                    ("text/plain", b"Ghostty"),
                ],
                &["text/plain", "text/html"],
                false,
            ))
        });
        let mut s = stream_with(&mut t, |h| {
            h.effects.write_pty = Some(write_pty);
            h.effects.clipboard_read = Some(clipboard_read);
        });

        s.next_slice(
            b"\x1b]5522;type=read:loc=primary:id=r1;LiB0ZXh0L3BsYWluIHRleHQvaHRtbA==\x1b\\",
        );
        assert_eq!(1, cap(|c| c.clipboard_reads.len()));
        let read = cap(|c| c.clipboard_reads[0].clone());
        assert_eq!(clipboard::Location::Primary, read.location);
        assert_eq!(vec!["text/plain", "text/html"], read.mimes);
        assert!(read.list);
        assert!(read.name.is_empty());
        assert!(!read.granted);
        assert!(!read.can_remember);
        expect_write(
            "\x1b]5522;type=read:status=OK:loc=primary:id=r1\x1b\\\
             \x1b]5522;type=read:status=DATA:id=r1:mime=Lg==;dGV4dC9wbGFpbiB0ZXh0L2h0bWwK\x1b\\\
             \x1b]5522;type=read:status=DATA:id=r1:mime=dGV4dC9wbGFpbg==;R2hvc3R0eQ==\x1b\\\
             \x1b]5522;type=read:status=DATA:id=r1:mime=dGV4dC9odG1s;PGI+aGk8L2I+\x1b\\\
             \x1b]5522;type=read:status=DONE:id=r1\x1b\\",
        );
        take_writes();

        s.next_slice(b"\x1b]5522;type=read:id=r2;dGV4dC9wbGFpbg==\x07");
        assert_eq!(
            clipboard::Location::Standard,
            cap(|c| c.clipboard_reads.last().unwrap().location)
        );
        assert_eq!(
            vec!["text/plain"],
            cap(|c| c.clipboard_reads.last().unwrap().mimes.clone())
        );
        assert!(!cap(|c| c.clipboard_reads.last().unwrap().list));
        expect_write(
            "\x1b]5522;type=read:status=OK:id=r2\x07\
             \x1b]5522;type=read:status=DATA:id=r2:mime=dGV4dC9wbGFpbg==;R2hvc3R0eQ==\x07\
             \x1b]5522;type=read:status=DONE:id=r2\x07",
        );
        take_writes();

        s.next_slice(b"\x1b]5522;type=read;Lg==\x1b\\");
        assert!(cap(|c| c.clipboard_reads.last().unwrap().mimes.is_empty()));
        assert!(cap(|c| c.clipboard_reads.last().unwrap().list));
        expect_write(
            "\x1b]5522;type=read:status=OK\x1b\\\
             \x1b]5522;type=read:status=DATA:mime=Lg==;dGV4dC9wbGFpbiB0ZXh0L2h0bWwK\x1b\\\
             \x1b]5522;type=read:status=DONE\x1b\\",
        );
    }

    #[test]
    fn kitty_clipboard_read_result_maps_to_response_status() {
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |h| {
            h.effects.write_pty = Some(write_pty);
            h.effects.clipboard_read = Some(clipboard_read);
        });

        let cases: &[(ReadSpec, &str)] = &[
            (
                ReadSpec {
                    status: 1,
                    ..Default::default()
                },
                "\x1b]5522;type=read:status=EPERM:id=x\x1b\\",
            ),
            (
                ReadSpec {
                    status: 2,
                    ..Default::default()
                },
                "\x1b]5522;type=read:status=ENOSYS:id=x\x1b\\",
            ),
            (
                ReadSpec {
                    status: 3,
                    ..Default::default()
                },
                "\x1b]5522;type=read:status=EBUSY:id=x\x1b\\",
            ),
            (
                ReadSpec {
                    status: 4,
                    ..Default::default()
                },
                "\x1b]5522;type=read:status=EIO:id=x\x1b\\",
            ),
            (
                ReadSpec {
                    status: 0,
                    ..Default::default()
                },
                "\x1b]5522;type=read:status=OK:id=x\x1b\\\
                 \x1b]5522;type=read:status=DONE:id=x\x1b\\",
            ),
        ];
        for (spec, response) in cases {
            reset();
            cap(|c| c.read_spec = Some(spec.clone()));
            s.next_slice(b"\x1b]5522;type=read:id=x;dGV4dC9wbGFpbg==\x1b\\");
            assert_eq!(1, cap(|c| c.clipboard_reads.len()));
            expect_write(response);
        }

        reset();
        cap(|c| c.read_spec = Some(kitty_read_reply(&[("text/plain", b"hello")], &[], false)));
        s.next_slice(b"\x1b]5522;type=read;dGV4dC9wbGFpbg==\x1b\\");
        expect_write(
            "\x1b]5522;type=read:status=OK\x1b\\\
             \x1b]5522;type=read:status=DATA:mime=dGV4dC9wbGFpbg==;aGVsbG8=\x1b\\\
             \x1b]5522;type=read:status=DONE\x1b\\",
        );
    }

    #[test]
    fn kitty_clipboard_read_caps_requested_types() {
        reset();
        let mut t = terminal(80, 24);
        cap(|c| {
            c.read_spec = Some(ReadSpec {
                status: 0,
                ..Default::default()
            })
        });
        let mut s = stream_with(&mut t, |h| {
            h.effects.write_pty = Some(write_pty);
            h.effects.clipboard_read = Some(clipboard_read);
        });
        s.next_slice(b"\x1b]5522;type=read;YS8wIGEvMSBhLzIgYS8zIGEvNCBhLzUgLg==\x1b\\");
        assert_eq!(1, cap(|c| c.clipboard_reads.len()));
        let read = cap(|c| c.clipboard_reads[0].clone());
        assert_eq!(kitty_clipboard::MAX_READ_MIMES, read.mimes.len());
        assert_eq!("a/0", read.mimes[0]);
        assert_eq!("a/3", read.mimes[kitty_clipboard::MAX_READ_MIMES - 1]);
        assert!(read.list);
    }

    #[test]
    fn kitty_clipboard_read_password_grants() {
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |h| {
            h.effects.write_pty = Some(write_pty);
            h.effects.clipboard_read = Some(clipboard_read);
        });

        cap(|c| {
            c.read_spec = Some(ReadSpec {
                status: 0,
                remember: true,
                ..Default::default()
            })
        });
        s.next_slice(b"\x1b]5522;type=read:pw=c2VjcmV0:name=YXBw;dGV4dC9wbGFpbg==\x1b\\");
        assert_eq!(1, cap(|c| c.clipboard_reads.len()));
        let read = cap(|c| c.clipboard_reads[0].clone());
        assert_eq!("app", read.name);
        assert!(!read.granted);
        assert!(read.can_remember);

        cap(|c| {
            c.read_spec = Some(ReadSpec {
                status: 0,
                ..Default::default()
            })
        });
        s.next_slice(b"\x1b]5522;type=read:pw=c2VjcmV0:name=YXBw;dGV4dC9wbGFpbg==\x1b\\");
        assert!(cap(|c| c.clipboard_reads.last().unwrap().granted));
        s.next_slice(b"\x1b]5522;type=read:pw=b3RoZXI=:name=YXBw;dGV4dC9wbGFpbg==\x1b\\");
        assert!(!cap(|c| c.clipboard_reads.last().unwrap().granted));
        assert!(cap(|c| c.clipboard_reads.last().unwrap().can_remember));

        cap(|c| {
            c.read_spec = Some(ReadSpec {
                status: 0,
                remember: true,
                ..Default::default()
            })
        });
        s.next_slice(b"\x1b]5522;type=read:pw=c2VjcmV0;dGV4dC9wbGFpbg==\x1b\\");
        assert!(cap(|c| c.clipboard_reads.last().unwrap().name.is_empty()));
        assert!(!cap(|c| c.clipboard_reads.last().unwrap().granted));
        assert!(!cap(|c| c.clipboard_reads.last().unwrap().can_remember));
        s.next_slice(b"\x1b]5522;type=read:pw=b3RoZXI=;dGV4dC9wbGFpbg==\x1b\\");
        assert!(!cap(|c| c.clipboard_reads.last().unwrap().can_remember));

        cap(|c| {
            c.read_spec = Some(ReadSpec {
                status: 0,
                ..Default::default()
            })
        });
        s.next_slice(b"\x1b]5522;type=read:pw=b3RoZXI=:name=YXBw;dGV4dC9wbGFpbg==\x1b\\");
        assert!(!cap(|c| c.clipboard_reads.last().unwrap().granted));

        take_writes();
        cap(|c| {
            c.read_spec = Some(ReadSpec {
                status: 1,
                ..Default::default()
            })
        });
        s.next_slice(b"\x1b]5522;type=read:id=d:pw=c2VjcmV0:name=YXBw;dGV4dC9wbGFpbg==\x1b\\");
        assert!(cap(|c| c.clipboard_reads.last().unwrap().granted));
        expect_write("\x1b]5522;type=read:status=EPERM:id=d\x1b\\");
    }

    #[test]
    fn kitty_clipboard_read_targets_only_never_consumes_a_one_time_grant() {
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |h| {
            h.effects.write_pty = Some(write_pty);
            h.effects.clipboard_read = Some(clipboard_read);
        });
        s.handler.kitty_clipboard_grants.grant(
            b"otp",
            kitty::clipboard_grants::Direction::Read,
            true,
        );

        cap(|c| {
            c.read_spec = Some(ReadSpec {
                status: 0,
                ..Default::default()
            })
        });
        s.next_slice(b"\x1b]5522;type=read:pw=b3Rw:name=YXBw;Lg==\x1b\\");
        assert!(cap(|c| c.clipboard_reads.last().unwrap().list));
        assert!(cap(|c| c.clipboard_reads.last().unwrap().mimes.is_empty()));
        assert!(!cap(|c| c.clipboard_reads.last().unwrap().granted));

        s.next_slice(b"\x1b]5522;type=read:pw=b3Rw:name=YXBw;dGV4dC9wbGFpbg==\x1b\\");
        assert!(cap(|c| c.clipboard_reads.last().unwrap().granted));
        s.next_slice(b"\x1b]5522;type=read:pw=b3Rw:name=YXBw;dGV4dC9wbGFpbg==\x1b\\");
        assert!(!cap(|c| c.clipboard_reads.last().unwrap().granted));
    }

    #[test]
    fn kitty_clipboard_write_password_grants() {
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |h| {
            h.effects.write_pty = Some(write_pty);
            h.effects.clipboard_write = Some(clipboard_write);
            h.effects.clipboard_read = Some(clipboard_read);
        });

        cap(|c| {
            c.clipboard_write_result =
                Some(clipboard::WriteResult::Success(clipboard::WriteSuccess {
                    remember: true,
                }))
        });
        s.next_slice(b"\x1b]5522;type=write:pw=c2VjcmV0:name=YXBw\x1b\\");
        s.next_slice(b"\x1b]5522;type=wdata\x1b\\");
        assert_eq!(1, cap(|c| c.clipboard_writes.len()));
        let write = cap(|c| c.clipboard_writes[0].clone());
        assert_eq!("app", write.name);
        assert!(!write.granted);
        assert!(write.can_remember);

        cap(|c| {
            c.clipboard_write_result = Some(clipboard::WriteResult::Success(Default::default()))
        });
        s.next_slice(b"\x1b]5522;type=write:pw=c2VjcmV0:name=YXBw\x1b\\");
        s.next_slice(b"\x1b]5522;type=wdata\x1b\\");
        assert!(cap(|c| c.clipboard_writes.last().unwrap().granted));
        s.next_slice(b"\x1b]5522;type=write:pw=b3RoZXI=:name=YXBw\x1b\\");
        s.next_slice(b"\x1b]5522;type=wdata\x1b\\");
        assert!(!cap(|c| c.clipboard_writes.last().unwrap().granted));
        assert!(cap(|c| c.clipboard_writes.last().unwrap().can_remember));

        cap(|c| {
            c.read_spec = Some(ReadSpec {
                status: 0,
                ..Default::default()
            })
        });
        s.next_slice(b"\x1b]5522;type=read:pw=c2VjcmV0:name=YXBw\x1b\\");
        assert!(!cap(|c| c.clipboard_reads.last().unwrap().granted));

        cap(|c| {
            c.clipboard_write_result =
                Some(clipboard::WriteResult::Success(clipboard::WriteSuccess {
                    remember: true,
                }))
        });
        s.next_slice(b"\x1b]5522;type=write:pw=c2VjcmV0\x1b\\");
        s.next_slice(b"\x1b]5522;type=wdata\x1b\\");
        assert!(cap(|c| c.clipboard_writes.last().unwrap().name.is_empty()));
        assert!(!cap(|c| c.clipboard_writes.last().unwrap().granted));
        assert!(!cap(|c| c.clipboard_writes.last().unwrap().can_remember));

        take_writes();
        cap(|c| c.clipboard_write_result = Some(clipboard::WriteResult::Denied));
        s.next_slice(b"\x1b]5522;type=write:id=d:pw=c2VjcmV0:name=YXBw\x1b\\");
        s.next_slice(b"\x1b]5522;type=wdata\x1b\\");
        assert!(cap(|c| c.clipboard_writes.last().unwrap().granted));
        expect_write("\x1b]5522;type=write:status=EPERM:id=d\x1b\\");
    }

    #[test]
    fn kitty_clipboard_malformed_packets_are_silently_dropped() {
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |h| {
            h.effects.write_pty = Some(write_pty);
            h.effects.clipboard_write = Some(clipboard_write);
        });
        s.next_slice(b"\x1b]5522;loc=primary\x1b\\");
        s.next_slice(b"\x1b]5522;type=bobr\x1b\\");
        s.next_slice(b"\x1b]5522;type=read:bare\x1b\\");
        s.next_slice(b"\x1b]5522;type=wdata:mime=!!!;R2hvc3Q=\x1b\\");
        s.next_slice(b"\x1b]5522;type=wdata:mime=dGV4dC9wbGFpbg==;R2hvc3Q=\x1b\\");
        s.next_slice(b"\x1b]5522;type=walias:mime=dGV4dC9wbGFpbg==;VEVYVA==\x1b\\");
        assert_eq!(0, cap(|c| c.clipboard_writes.len()));
        assert!(writes().is_empty());
        assert!(!s.handler.semantic_failure);
        s.next_slice(b"ok");
        assert_eq!("ok", plain(&mut t));
    }

    #[test]
    fn kitty_clipboard_new_write_replaces_in_flight_transaction() {
        reset();
        let mut t = terminal(80, 24);
        cap(|c| {
            c.clipboard_write_result = Some(clipboard::WriteResult::Success(Default::default()))
        });
        let mut s = stream_with(&mut t, |h| {
            h.effects.write_pty = Some(write_pty);
            h.effects.clipboard_write = Some(clipboard_write);
        });
        s.next_slice(b"\x1b]5522;type=write:id=old\x1b\\");
        s.next_slice(b"\x1b]5522;type=wdata:mime=dGV4dC9wbGFpbg==;b2xk\x1b\\");
        s.next_slice(b"\x1b]5522;type=write:id=new\x1b\\");
        s.next_slice(b"\x1b]5522;type=wdata:mime=dGV4dC9wbGFpbg==;bmV3\x1b\\");
        s.next_slice(b"\x1b]5522;type=wdata\x1b\\");
        assert_eq!(1, cap(|c| c.clipboard_writes.len()));
        let record = cap(|c| c.clipboard_writes[0].clone());
        assert_eq!(1, record.contents.len());
        assert_eq!(b"new".to_vec(), record.contents[0].1);
        expect_write("\x1b]5522;type=write:status=DONE:id=new\x1b\\");
    }

    #[test]
    fn kitty_clipboard_invalid_write_packets_abort_with_einval() {
        reset();
        let mut t = terminal(80, 24);
        cap(|c| {
            c.clipboard_write_result = Some(clipboard::WriteResult::Success(Default::default()))
        });
        let mut s = stream_with(&mut t, |h| {
            h.effects.write_pty = Some(write_pty);
            h.effects.clipboard_write = Some(clipboard_write);
        });
        let invalid: &[&[u8]] = &[
            b"\x1b]5522;type=walias:mime=dGV4dC9wbGFpbg==;/w==\x1b\\",
            b"\x1b]5522;type=walias;VEVYVA==\x1b\\",
            b"\x1b]5522;type=walias:mime=//4=;VEVYVA==\x1b\\",
            b"\x1b]5522;type=wdata:mime=//4=;R2hvc3Q=\x1b\\",
        ];
        for packet in invalid {
            take_writes();
            s.next_slice(b"\x1b]5522;type=write:id=w\x1b\\");
            s.next_slice(b"\x1b]5522;type=wdata:mime=dGV4dC9wbGFpbg==;R2hvc3Q=\x1b\\");
            s.next_slice(packet);
            expect_write("\x1b]5522;type=write:status=EINVAL:id=w\x1b\\");
            assert!(!s.handler.semantic_failure);
            s.next_slice(b"\x1b]5522;type=wdata\x1b\\");
            assert_eq!(0, cap(|c| c.clipboard_writes.len()));
            assert_eq!(
                "\x1b]5522;type=write:status=EINVAL:id=w\x1b\\",
                String::from_utf8_lossy(&writes())
            );
        }
    }

    #[test]
    fn kitty_clipboard_invalid_read_text_does_not_abort_a_write() {
        reset();
        let mut t = terminal(80, 24);
        cap(|c| {
            c.clipboard_write_result = Some(clipboard::WriteResult::Success(Default::default()));
            c.read_spec = Some(ReadSpec {
                status: 0,
                ..Default::default()
            });
        });
        let mut s = stream_with(&mut t, |h| {
            h.effects.write_pty = Some(write_pty);
            h.effects.clipboard_read = Some(clipboard_read);
            h.effects.clipboard_write = Some(clipboard_write);
        });
        s.next_slice(b"\x1b]5522;type=write:id=w\x1b\\");
        s.next_slice(b"\x1b]5522;type=wdata:mime=dGV4dC9wbGFpbg==;R2hvc3Q=\x1b\\");
        s.next_slice(b"\x1b]5522;type=read;/w==\x1b\\");
        assert_eq!(0, cap(|c| c.clipboard_reads.len()));
        assert!(writes().is_empty());
        s.next_slice(b"\x1b]5522;type=wdata\x1b\\");
        assert_eq!(1, cap(|c| c.clipboard_writes.len()));
        expect_write("\x1b]5522;type=write:status=DONE:id=w\x1b\\");
    }

    #[test]
    fn kitty_clipboard_oversized_text_write_aborts_with_efbig() {
        reset();
        let mut t = terminal(80, 24);
        cap(|c| {
            c.clipboard_write_result = Some(clipboard::WriteResult::Success(Default::default()))
        });
        let mut s = stream_with(&mut t, |h| {
            h.effects.write_pty = Some(write_pty);
            h.effects.clipboard_write = Some(clipboard_write);
        });
        s.handler.kitty_clipboard_write_max_bytes = 4;
        s.next_slice(b"\x1b]5522;type=write:id=w\x1b\\");
        s.next_slice(b"\x1b]5522;type=wdata:mime=dGV4dC9wbGFpbg==;SGVsbA==\x1b\\");
        assert!(writes().is_empty());
        s.next_slice(b"\x1b]5522;type=wdata:mime=dGV4dC9wbGFpbg==;bw==\x1b\\");
        expect_write("\x1b]5522;type=write:status=EFBIG:id=w\x1b\\");
        assert!(!s.handler.semantic_failure);
        s.next_slice(b"\x1b]5522;type=wdata:mime=dGV4dC9wbGFpbg==;IQ==\x1b\\");
        s.next_slice(b"\x1b]5522;type=wdata\x1b\\");
        assert_eq!(0, cap(|c| c.clipboard_writes.len()));
        assert_eq!(
            "\x1b]5522;type=write:status=EFBIG:id=w\x1b\\",
            String::from_utf8_lossy(&writes())
        );
    }

    #[test]
    fn kitty_clipboard_invalid_wdata_chunk_aborts_with_einval() {
        reset();
        let mut t = terminal(80, 24);
        cap(|c| {
            c.clipboard_write_result = Some(clipboard::WriteResult::Success(Default::default()))
        });
        let mut s = stream_with(&mut t, |h| {
            h.effects.write_pty = Some(write_pty);
            h.effects.clipboard_write = Some(clipboard_write);
        });
        s.next_slice(b"\x1b]5522;type=write:id=w\x1b\\");
        s.next_slice(b"\x1b]5522;type=wdata:mime=dGV4dC9wbGFpbg==;SGVsbG8=\x1b\\");
        s.next_slice(b"\x1b]5522;type=wdata:mime=dGV4dC9wbGFpbg==;!!!bad!!!\x1b\\");
        expect_write("\x1b]5522;type=write:status=EINVAL:id=w\x1b\\");
        s.next_slice(b"\x1b]5522;type=wdata:mime=dGV4dC9wbGFpbg==;V29ybGQ=\x1b\\");
        s.next_slice(b"\x1b]5522;type=wdata\x1b\\");
        assert_eq!(0, cap(|c| c.clipboard_writes.len()));
    }

    #[test]
    fn kitty_clipboard_wdata_chunks_split_one_base64_stream() {
        reset();
        let mut t = terminal(80, 24);
        cap(|c| {
            c.clipboard_write_result = Some(clipboard::WriteResult::Success(Default::default()))
        });
        let mut s = stream_with(&mut t, |h| {
            h.effects.write_pty = Some(write_pty);
            h.effects.clipboard_write = Some(clipboard_write);
        });
        s.next_slice(b"\x1b]5522;type=write\x1b\\");
        s.next_slice(b"\x1b]5522;type=wdata:mime=dGV4dC9wbGFpbg==;c29\x1b\\");
        s.next_slice(b"\x1b]5522;type=wdata:mime=dGV4dC9wbGFpbg==;tZSBk\x1b\\");
        s.next_slice(b"\x1b]5522;type=wdata:mime=dGV4dC9wbGFpbg==;YXRh\x1b\\");
        s.next_slice(b"\x1b]5522;type=wdata\x1b\\");
        assert_eq!(1, cap(|c| c.clipboard_writes.len()));
        assert_eq!(
            b"some data".to_vec(),
            cap(|c| c.clipboard_writes[0].contents[0].1.clone())
        );
        expect_write("\x1b]5522;type=write:status=DONE\x1b\\");
    }

    #[test]
    fn kitty_clipboard_unpadded_wdata_stream_aborts_at_commit() {
        reset();
        let mut t = terminal(80, 24);
        cap(|c| {
            c.clipboard_write_result = Some(clipboard::WriteResult::Success(Default::default()))
        });
        let mut s = stream_with(&mut t, |h| {
            h.effects.write_pty = Some(write_pty);
            h.effects.clipboard_write = Some(clipboard_write);
        });
        s.next_slice(b"\x1b]5522;type=write:id=w\x1b\\");
        s.next_slice(b"\x1b]5522;type=wdata:mime=dGV4dC9wbGFpbg==;SGVsbG8\x1b\\");
        assert!(writes().is_empty());
        s.next_slice(b"\x1b]5522;type=wdata\x1b\\");
        assert_eq!(0, cap(|c| c.clipboard_writes.len()));
        expect_write("\x1b]5522;type=write:status=EINVAL:id=w\x1b\\");
        assert!(!s.handler.semantic_failure);
    }

    #[test]
    fn kitty_clipboard_in_flight_transaction_is_freed_on_deinit() {
        reset();
        let mut t = terminal(80, 24);
        cap(|c| {
            c.clipboard_write_result = Some(clipboard::WriteResult::Success(Default::default()))
        });
        let mut s = stream_with(&mut t, |h| {
            h.effects.write_pty = Some(write_pty);
            h.effects.clipboard_write = Some(clipboard_write);
        });
        s.next_slice(b"\x1b]5522;type=write\x1b\\");
        s.next_slice(b"\x1b]5522;type=wdata:mime=dGV4dC9wbGFpbg==;R2hvc3Q=\x1b\\");
        assert_eq!(0, cap(|c| c.clipboard_writes.len()));
        s.deinit();
    }

    #[test]
    fn kitty_clipboard_without_write_pty_still_commits_writes() {
        reset();
        let mut t = terminal(80, 24);
        cap(|c| {
            c.clipboard_write_result = Some(clipboard::WriteResult::Success(Default::default()))
        });
        let mut s = stream_with(&mut t, |h| {
            h.effects.clipboard_write = Some(clipboard_write);
            h.effects.clipboard_read = Some(clipboard_read);
        });
        s.next_slice(b"\x1b]5522;type=write\x1b\\");
        s.next_slice(b"\x1b]5522;type=wdata:mime=dGV4dC9wbGFpbg==;R2hvc3Q=\x1b\\");
        s.next_slice(b"\x1b]5522;type=wdata\x1b\\");
        assert_eq!(1, cap(|c| c.clipboard_writes.len()));
        assert_eq!(
            b"Ghost".to_vec(),
            cap(|c| c.clipboard_writes[0].contents[0].1.clone())
        );
        s.next_slice(b"\x1b]5522;type=read\x1b\\");
        assert!(writes().is_empty());
    }

    // ---- Mode reports ----------------------------------------------------

    #[test]
    fn request_mode_decrqm_with_write_pty_callback() {
        reset();
        let mut t = terminal(80, 24);
        {
            let mut s = stream_with(&mut t, |_| {});
            s.next_slice(b"\x1b[?7$p");
            s.next_slice(b"\x1b[4$p");
        }
        t.full_reset();
        let mut s = stream_with(&mut t, |h| h.effects.write_pty = Some(write_pty));

        s.next_slice(b"\x1b[?7$p");
        expect_write("\x1b[?7;1$y");
        take_writes();
        s.next_slice(b"\x1b[?7l\x1b[?7$p");
        expect_write("\x1b[?7;2$y");
        take_writes();
        let before = t.modes;
        s.next_slice(b"\x1b[?32775$p");
        expect_write("\x1b[?32775;0$y");
        assert_eq!(before, t.modes);
        take_writes();
        s.next_slice(b"\x1b[?9999$p");
        expect_write("\x1b[?9999;0$y");
        take_writes();
        s.next_slice(b"\x1b[?117$p");
        expect_write("\x1b[?117;4$y");
    }

    #[test]
    fn request_mode_decrqm_ansi_responses() {
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |h| h.effects.write_pty = Some(write_pty));

        for (number, mode) in [
            ("2", modes::Mode::DisableKeyboard),
            ("4", modes::Mode::Insert),
            ("12", modes::Mode::SendReceiveMode),
            ("20", modes::Mode::Linefeed),
        ] {
            for enabled in [false, true, false] {
                s.next_slice(
                    format!("\x1b[{number}{}", if enabled { "h" } else { "l" }).as_bytes(),
                );
                assert_eq!(enabled, t.modes.get(mode));
                let query = format!("\x1b[{number}$p");
                for split in 0..=query.len() {
                    take_writes();
                    s.next_slice(&query.as_bytes()[..split]);
                    if split < query.len() {
                        assert_eq!(0, cap(|c| c.write_count));
                    }
                    s.next_slice(&query.as_bytes()[split..]);
                    assert_eq!(1, cap(|c| c.write_count));
                    expect_write(&format!(
                        "\x1b[{number}{}$y",
                        if enabled { ";1" } else { ";2" }
                    ));
                }
            }
        }

        s.next_slice(b"\x1b[4h\x1b[?4l");
        for (query, expected) in [
            ("\x1b[4$p", "\x1b[4;1$y"),
            ("\x1b[?4$p", "\x1b[?4;2$y"),
            ("\x1b[9999$p", "\x1b[9999;0$y"),
            ("\x1b[1$p", "\x1b[1;4$y"),
            ("\x1b[19$p", "\x1b[19;4$y"),
        ] {
            take_writes();
            s.next_slice(query.as_bytes());
            assert_eq!(1, cap(|c| c.write_count));
            expect_write(expected);
        }
    }

    #[test]
    fn csi_w_with_intermediate_but_no_params() {
        reset();
        let mut t = Terminal::init(terminal::Options {
            cols: 80,
            rows: 24,
            max_scrollback_bytes: Some(100),
            ..Default::default()
        })
        .unwrap();
        let mut s = stream_with(&mut t, |_| {});
        s.next_slice(b"\x1b[?W");
    }

    // ---- Titles and size reports ----------------------------------------

    #[test]
    fn window_title_effect_is_called() {
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |h| h.effects.title_changed = Some(title_changed));
        s.next_slice(b"\x1b]2;Hello World\x1b\\");
        assert_eq!(Some(b"Hello World".as_slice()), t.get_title());
        assert_eq!(1, cap(|c| c.title));
    }

    #[test]
    fn window_title_effect_not_called_without_callback() {
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |_| {});
        s.next_slice(b"\x1b]2;Hello World\x1b\\");
        assert_eq!(Some(b"Hello World".as_slice()), t.get_title());
        s.next_slice(b"Test");
        assert_eq!("Test", plain(&mut t));
    }

    #[test]
    fn window_title_effect_with_empty_title() {
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |h| h.effects.title_changed = Some(title_changed));
        s.next_slice(b"\x1b]2;\x1b\\");
        assert!(t.get_title().is_none());
        assert_eq!(1, cap(|c| c.title));
    }

    #[test]
    fn window_title_not_changed_by_cancelled_osc() {
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |h| h.effects.title_changed = Some(title_changed));
        s.next_slice(b"\x1b]2;before\x07");
        assert_eq!(Some(b"before".as_slice()), t.get_title());
        assert_eq!(1, cap(|c| c.title));

        s.next_slice(b"\x1b]2;can\x18");
        assert_eq!(Some(b"before".as_slice()), t.get_title());
        assert_eq!(1, cap(|c| c.title));
        s.next_slice(b"\x1b]2;sub\x1a");
        assert_eq!(Some(b"before".as_slice()), t.get_title());
        assert_eq!(1, cap(|c| c.title));

        for byte in b"\x1b]2;can\x18" {
            s.next(*byte);
        }
        assert_eq!(Some(b"before".as_slice()), t.get_title());
        assert_eq!(1, cap(|c| c.title));
        for byte in b"\x1b]2;sub\x1a" {
            s.next(*byte);
        }
        assert_eq!(Some(b"before".as_slice()), t.get_title());
        assert_eq!(1, cap(|c| c.title));

        s.next_slice(b"\x1b]2;after\x1b\\");
        assert_eq!(Some(b"after".as_slice()), t.get_title());
        assert_eq!(2, cap(|c| c.title));
    }

    #[test]
    fn window_title_waits_for_complete_osc_st() {
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |h| h.effects.title_changed = Some(title_changed));

        // ESC alone leaves the title pending, including across feeds.
        s.next_slice(b"\x1b]2;pending\x1b");
        assert!(t.get_title().is_none());
        assert_eq!(0, cap(|c| c.title));
        assert_eq!(s.parser.state, crate::terminal::parser::State::OscEscape);

        // A replacement escape cancels it and still runs normally.
        s.next_slice_with(b"[1mX", &mut t);
        assert!(t.get_title().is_none());
        assert_eq!(0, cap(|c| c.title));
        assert_eq!("X", plain(&mut t));

        // Complete ST commits after the second byte.
        s.next_slice_with(b"\x1b]2;done\x1b", &mut t);
        assert!(t.get_title().is_none());
        s.next_slice_with(b"\\", &mut t);
        assert_eq!(Some(b"done".as_slice()), t.get_title());
        assert_eq!(1, cap(|c| c.title));
    }

    #[test]
    fn osc_esc_and_bel_completion_replies_are_exact() {
        reset();
        let mut t = terminal(10, 10);
        let mut s = stream_with(&mut t, |h| h.effects.write_pty = Some(write_pty));
        s.next_slice(b"\x1b]4;2;rgb:12/34/56\x1b\\");
        assert!(writes().is_empty());

        // The query is not answered until the `\` after ESC arrives.
        s.next_slice(b"\x1b]4;2;?\x1b");
        assert!(writes().is_empty());
        s.next_slice(b"\\");
        expect_write("\x1b]4;2;rgb:1212/3434/5656\x1b\\");
        take_writes();

        // BEL completes immediately and replies with BEL.
        s.next_slice(b"\x1b]4;2;?\x07");
        expect_write("\x1b]4;2;rgb:1212/3434/5656\x07");
    }

    #[test]
    fn osc_replacement_and_cancel_do_not_reply_or_set_title() {
        for ending in [b"\x1b[1m".as_slice(), b"\x1b\x1b[1m", b"\x18", b"\x1a"] {
            reset();
            let mut t = terminal(10, 10);
            let mut s = stream_with(&mut t, |h| {
                h.effects.write_pty = Some(write_pty);
                h.effects.title_changed = Some(title_changed);
            });
            s.next_slice(b"\x1b]2;bad");
            s.next_slice(ending);
            s.next_slice(b"\x1b]4;2;?");
            s.next_slice(ending);
            assert!(t.get_title().is_none(), "ending {ending:?}");
            assert_eq!(0, cap(|c| c.title), "ending {ending:?}");
            assert!(writes().is_empty(), "ending {ending:?}");
            assert!(s.ground(), "ending {ending:?}");
        }

        // Cancellation does not poison the next OSC.
        reset();
        let mut t = terminal(10, 10);
        let mut s = stream_with(&mut t, |h| h.effects.title_changed = Some(title_changed));
        s.next_slice(b"\x1b]2;bad\x1b[1m");
        s.next_slice(b"\x1b]2;good\x1b\\");
        assert_eq!(Some(b"good".as_slice()), t.get_title());
        assert_eq!(1, cap(|c| c.title));
    }

    #[test]
    fn title_push_pop_nested_titles() {
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |h| h.effects.title_changed = Some(title_changed));

        s.next_slice(b"\x1b]2;outer\x07\x1b[22;0t\x1b]2;middle\x07\x1b[22t\x1b]2;inner\x07");
        s.next_slice(b"\x1b[23;0t");
        assert_eq!(Some(b"middle".as_slice()), t.get_title());
        s.next_slice(b"\x1b[23t");
        assert_eq!(Some(b"outer".as_slice()), t.get_title());
        assert_eq!(5, cap(|c| c.title));

        s.next_slice(b"\x1b[23t");
        assert_eq!(Some(b"outer".as_slice()), t.get_title());
        assert_eq!(5, cap(|c| c.title));
    }

    #[test]
    fn title_stack_tracks_icon_only_positions() {
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |h| h.effects.title_changed = Some(title_changed));

        s.next_slice(b"\x1b]2;outer\x07\x1b[22;2t\x1b]2;live\x07\x1b[22;1t");

        // An icon-only pop consumes its ring position without changing the
        // window title, so the next window pop reaches the saved title.
        s.next_slice(b"\x1b[23;1t");
        assert_eq!(Some(b"live".as_slice()), t.get_title());
        assert_eq!(2, cap(|c| c.title));
        s.next_slice(b"\x1b[23t");
        assert_eq!(Some(b"outer".as_slice()), t.get_title());
        assert_eq!(3, cap(|c| c.title));

        // A window pop of an icon-only entry borrows the nearest older window
        // title, matching xterm's TryHigher fallback.
        s.next_slice(b"\x1b]2;outer-again\x07\x1b[22;2t\x1b]2;live-again\x07\x1b[22;1t\x1b[23t");
        assert_eq!(Some(b"outer-again".as_slice()), t.get_title());
        assert_eq!(6, cap(|c| c.title));
    }

    #[test]
    fn title_direct_write_is_visible_to_normal_pop() {
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |h| h.effects.title_changed = Some(title_changed));

        // xterm's indexed form writes the same ring slot an ordinary pop reads.
        s.next_slice(b"\x1b]2;first\x07\x1b[22;2t\x1b]2;second\x07\x1b[22;2;1t\x1b]2;live\x07");
        s.next_slice(b"\x1b[23;2;1t");
        assert_eq!(Some(b"second".as_slice()), t.get_title());
        s.next_slice(b"\x1b[23;2t");
        assert_eq!(Some(b"second".as_slice()), t.get_title());
        // Both forms are no-ops once the slot has been consumed.
        s.next_slice(b"\x1b[23;2;1t\x1b[23t");
        assert_eq!(5, cap(|c| c.title));
    }

    #[test]
    fn rendition_stack_restores_nested_styles_and_writes_the_restored_style() {
        use crate::terminal::style::{Color, Style};

        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |_| {});
        s.next_slice_with(b"\x1b[1;31;53;58;5;12m", &mut t);
        let original = t.screens.active().cursor.style;
        s.next_slice_with(b"\x1b[#", &mut t);
        s.next_slice_with(b"{\x1b[0;3;32m\x1b[#p\x1b[0m\x1b[#q", &mut t);
        let inner = t.screens.active().cursor.style;
        assert!(inner.italic());
        assert!(!inner.bold());
        assert_eq!(inner.fg_color(), Color::palette(2));

        s.next_slice_with(b"\x1b[#}X\x1b[#}", &mut t);
        let screen = t.screens.active_mut();
        assert_ne!(original, Style::DEFAULT);
        assert_eq!(screen.cursor.style, original);
        // SAFETY: the cell is inside the cursor's row and the screen is borrowed.
        let printed = unsafe { *screen.cursor_cell_left(1) };
        assert_eq!(printed.codepoint(), b'X' as u32);
        assert_eq!(printed.style_id(), screen.cursor.style_id);
    }

    #[test]
    fn rendition_stack_selectively_restores_colors_and_underline_kinds() {
        use crate::terminal::{sgr::Underline, style::Color};

        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |_| {});
        s.next_slice_with(
            b"\x1b[1;31;42;21m\x1b[1;4;30#{\x1b[0;3;34;45;21m\x1b[#}",
            &mut t,
        );
        let style = t.screens.active().cursor.style;
        assert!(style.bold() && style.italic());
        assert_eq!(style.fg_color(), Color::palette(1));
        assert_eq!(style.bg_color(), Color::palette(5));
        assert_eq!(style.underline(), Underline::Double);

        s.next_slice_with(b"\x1b[21;11#{\x1b[4:3;46m\x1b[#}", &mut t);
        let style = t.screens.active().cursor.style;
        assert_eq!(style.bg_color(), Color::palette(5));
        assert_eq!(style.underline(), Underline::Double);

        s.next_slice_with(b"\x1b[4;21#{\x1b[24m\x1b[999#{\x1b[#}", &mut t);
        assert_eq!(t.screens.active().cursor.style.underline(), Underline::None);
        s.next_slice_with(b"\x1b[#}", &mut t);
        assert_eq!(
            t.screens.active().cursor.style.underline(),
            Underline::Double
        );
    }

    #[test]
    fn rendition_stack_is_bounded_and_cleared_by_ris() {
        use crate::terminal::style::{Color, Style};

        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |_| {});
        for index in 0..=10 {
            s.next_slice_with(format!("\x1b[38;5;{index}m\x1b[#{{").as_bytes(), &mut t);
        }
        s.next_slice_with(b"\x1b[!p", &mut t);
        assert_eq!(t.screens.active().cursor.style, Style::DEFAULT);
        for index in (1..=10).rev() {
            s.next_slice_with(b"\x1b[#}", &mut t);
            assert_eq!(
                t.screens.active().cursor.style.fg_color(),
                Color::palette(index)
            );
        }
        s.next_slice_with(b"\x1b[#}", &mut t);
        assert_eq!(
            t.screens.active().cursor.style.fg_color(),
            Color::palette(1)
        );

        s.next_slice_with(b"\x1b[1m\x1b[#{\x1bc\x1b[#}", &mut t);
        assert_eq!(t.screens.active().cursor.style, Style::DEFAULT);
    }

    #[test]
    fn title_stack_reset_scope() {
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |h| {
            h.effects.title_changed = Some(title_changed);
            h.effects.reset = Some(reset_effect);
        });

        s.next_slice(b"\x1b]2;saved\x1b\\");
        s.next_slice(b"\x1b[22t");
        s.next_slice(b"\x1b]2;live\x1b\\");

        // DECSTR does not touch the title or its saved stack.
        s.next_slice(b"\x1b[!p");
        assert_eq!(Some(b"live".as_slice()), t.get_title());
        s.next_slice(b"\x1b[23t");
        assert_eq!(Some(b"saved".as_slice()), t.get_title());

        s.next_slice(b"\x1b]2;live-again\x1b\\");
        s.next_slice(b"\x1b[22t");
        s.next_slice(b"\x1bc");
        assert_eq!(None, t.get_title());
        s.next_slice(b"\x1b[23t");
        assert_eq!(None, t.get_title());
        assert_eq!(1, cap(|c| c.resets));
    }

    #[test]
    fn title_stack_preserves_osc_title_limit() {
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |_| {});

        let mut oversized = Vec::from(b"\x1b]2;".as_slice());
        oversized.extend_from_slice(&[b'x'; 1500]);
        oversized.extend_from_slice(b"\x1b\\");
        s.next_slice(&oversized);
        assert_eq!(1024, t.get_title().unwrap().len());

        s.next_slice(b"\x1b[22t");
        s.next_slice(b"\x1b]2;tiny\x1b\\");
        s.next_slice(b"\x1b[23t");
        let restored = t.get_title().unwrap();
        assert_eq!(1024, restored.len());
        assert!(restored.iter().all(|byte| *byte == b'x'));
    }

    #[test]
    fn kitty_keyboard_query() {
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |h| h.effects.write_pty = Some(write_pty));
        s.next_slice(b"\x1b[?u");
        expect_write("\x1b[?0u");
        take_writes();
        s.next_slice(b"\x1b[>1u\x1b[?u");
        expect_write("\x1b[?1u");
    }

    #[test]
    fn xtversion_default() {
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |h| h.effects.write_pty = Some(write_pty));
        s.next_slice(b"\x1b[>0q");
        expect_write(concat!("\x1bP>|Teal ", env!("CARGO_PKG_VERSION"), "\x1b\\"));
    }

    #[test]
    fn xtversion_with_effect() {
        reset();
        set_xtversion(b"ghostty 1.2.3");
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |h| {
            h.effects.write_pty = Some(write_pty);
            h.effects.xtversion = Some(xtversion);
        });
        s.next_slice(b"\x1b[>0q");
        expect_write("\x1bP>|ghostty 1.2.3\x1b\\");
        set_xtversion(b"");
    }

    #[test]
    fn xtversion_with_empty_string_effect() {
        reset();
        set_xtversion(b"");
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |h| {
            h.effects.write_pty = Some(write_pty);
            h.effects.xtversion = Some(xtversion);
        });
        s.next_slice(b"\x1b[>0q");
        expect_write(concat!("\x1bP>|Teal ", env!("CARGO_PKG_VERSION"), "\x1b\\"));
    }

    fn expect_size_report(sequence: &[u8], expected: &str) {
        reset();
        let mut t = terminal(80, 24);
        cap(|c| {
            c.size = Some(size_report::Size {
                rows: 24,
                columns: 80,
                cell_width: 9,
                cell_height: 18,
            })
        });
        let mut s = stream_with(&mut t, |h| {
            h.effects.write_pty = Some(write_pty);
            h.effects.size = Some(size);
        });
        s.next_slice(sequence);
        expect_write(expected);
    }

    #[test]
    fn size_report_csi_14_t_with_effect() {
        expect_size_report(b"\x1b[14t", "\x1b[4;432;720t");
    }

    #[test]
    fn size_report_csi_16_t_with_effect() {
        expect_size_report(b"\x1b[16t", "\x1b[6;18;9t");
    }

    #[test]
    fn size_report_csi_18_t_with_effect() {
        expect_size_report(b"\x1b[18t", "\x1b[8;24;80t");
    }

    #[test]
    fn size_report_csi_19_t_with_effect() {
        expect_size_report(b"\x1b[19t", "\x1b[9;24;80t");
    }

    #[test]
    fn size_report_no_effect_callback() {
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |h| h.effects.write_pty = Some(write_pty));
        s.next_slice(b"\x1b[14t");
        assert!(writes().is_empty());
    }

    #[test]
    fn size_report_csi_21_t_title_disabled_by_default() {
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |h| h.effects.write_pty = Some(write_pty));
        s.next_slice(b"\x1b]2;My Title\x1b\\");
        s.next_slice(b"\x1b[21t");
        assert!(writes().is_empty());
    }

    #[test]
    fn size_report_csi_21_t_title_enabled() {
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |h| {
            h.effects.write_pty = Some(write_pty);
            h.title_report = true;
        });
        s.next_slice(b"\x1b]2;My Title\x1b\\");
        s.next_slice(b"\x1b[21t");
        expect_write("\x1b]lMy Title\x1b\\");
    }

    #[test]
    fn mode_2048_enable_reports_current_geometry_and_disable_is_silent() {
        reset();
        let mut t = terminal(80, 24);
        cap(|c| {
            c.size = Some(size_report::Size {
                rows: 24,
                columns: 80,
                cell_width: 8,
                cell_height: 16,
            })
        });
        let mut s = stream_with(&mut t, |h| {
            h.effects.write_pty = Some(write_pty);
            h.effects.size = Some(size);
        });
        s.next_slice(b"\x1b[?2048h");
        expect_write("\x1b[48;24;80;384;640t");
        take_writes();
        s.next_slice(b"\x1b[?2048h");
        expect_write("\x1b[48;24;80;384;640t");
        take_writes();
        s.next_slice(b"\x1b[?2048l");
        assert_eq!(0, cap(|c| c.write_count));
        assert!(!mode(&t, modes::Mode::InBandSizeReports));
    }

    #[test]
    fn mode_2048_enable_tolerates_missing_effects() {
        reset();
        let mut no_size_terminal = terminal(80, 24);
        let mut no_size = stream_with(&mut no_size_terminal, |h| {
            h.effects.write_pty = Some(write_pty)
        });
        no_size.next_slice(b"\x1b[?2048h");
        assert!(mode(&no_size_terminal, modes::Mode::InBandSizeReports));
        assert_eq!(0, cap(|c| c.write_count));

        let mut no_write_terminal = terminal(80, 24);
        cap(|c| {
            c.size = Some(size_report::Size {
                rows: 24,
                columns: 80,
                cell_width: 8,
                cell_height: 16,
            })
        });
        let mut no_write = stream_with(&mut no_write_terminal, |h| h.effects.size = Some(size));
        no_write.next_slice(b"\x1b[?2048h");
        assert!(mode(&no_write_terminal, modes::Mode::InBandSizeReports));
        assert_eq!(0, cap(|c| c.write_count));
    }

    // ---- Checksum, enquiry, status, attributes -------------------------

    #[test]
    fn decrqcra_disabled() {
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |h| h.effects.write_pty = Some(write_pty));
        s.next_slice(b"hello\x1b[1;1;1;1;1;5*y");
        assert!(writes().is_empty());
    }

    #[test]
    fn decrqcra_enabled() {
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |h| {
            h.effects.write_pty = Some(write_pty);
            h.xt_checksum_report = true;
        });
        s.next_slice(b"hello\x1b[3;1;1;1;1;5*y");
        expect_write("\x1bP3!~FDEC\x1b\\");
        take_writes();
        s.next_slice(b"\x1b[1#y\x1b[4;1;1;1;1;5*y");
        expect_write("\x1bP4!~0214\x1b\\");
        take_writes();
        s.next_slice(b"\x1bchello\x1b[5;1;1;1;1;5*y");
        expect_write("\x1bP5!~FDEC\x1b\\");
    }

    #[test]
    fn xtchecksum_ignored_without_xt_checksum_report() {
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |_| {});
        s.next_slice(b"\x1b[1#y");
        assert_eq!(xt_checksum::Flags::default(), t.flags.xt_checksum);
    }

    #[test]
    fn enquiry_no_effect() {
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |h| h.effects.write_pty = Some(write_pty));
        s.next_slice(b"\x05");
        assert!(writes().is_empty());
    }

    #[test]
    fn enquiry_with_effect() {
        reset();
        set_enquiry(b"ghostty");
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |h| {
            h.effects.write_pty = Some(write_pty);
            h.effects.enquiry = Some(enquiry);
        });
        s.next_slice(b"\x05");
        expect_write("ghostty");
        set_enquiry(b"");
    }

    #[test]
    fn enquiry_with_empty_response() {
        reset();
        set_enquiry(b"");
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |h| {
            h.effects.write_pty = Some(write_pty);
            h.effects.enquiry = Some(enquiry);
        });
        s.next_slice(b"\x05");
        assert!(writes().is_empty());
    }

    #[test]
    fn device_status_operating_status() {
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |h| h.effects.write_pty = Some(write_pty));
        s.next_slice(b"\x1b[5n");
        expect_write("\x1b[0n");
    }

    #[test]
    fn device_status_cursor_position() {
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |h| h.effects.write_pty = Some(write_pty));
        s.next_slice(b"\x1b[6n");
        expect_write("\x1b[1;1R");
        take_writes();
        s.next_slice(b"\x1b[5;10H\x1b[6n");
        expect_write("\x1b[5;10R");
    }

    #[test]
    fn device_status_cursor_position_with_origin_mode() {
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |h| h.effects.write_pty = Some(write_pty));
        s.next_slice(b"\x1b[5;20r\x1b[?6h\x1b[3;5H\x1b[6n");
        expect_write("\x1b[3;5R");
    }

    #[test]
    fn device_status_extended_cursor_position() {
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |h| h.effects.write_pty = Some(write_pty));
        s.next_slice(b"\x1b[5;3H\x1b[?6n");
        expect_write("\x1b[?5;3;1R");
    }

    #[test]
    fn device_status_extended_cursor_position_with_origin_mode() {
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |h| h.effects.write_pty = Some(write_pty));
        s.next_slice(b"\x1b[5;20r\x1b[?6h\x1b[3;5H\x1b[?6n");
        expect_write("\x1b[?3;5;1R");
    }

    fn expect_color_scheme(scheme: device_status::ColorScheme, expected: &str) {
        reset();
        let mut t = terminal(80, 24);
        cap(|c| c.color_scheme = Some(scheme));
        let mut s = stream_with(&mut t, |h| {
            h.effects.write_pty = Some(write_pty);
            h.effects.color_scheme = Some(color_scheme);
        });
        s.next_slice(b"\x1b[?996n");
        expect_write(expected);
    }

    #[test]
    fn device_status_color_scheme_dark() {
        expect_color_scheme(device_status::ColorScheme::Dark, "\x1b[?997;1n");
    }

    #[test]
    fn device_status_color_scheme_light() {
        expect_color_scheme(device_status::ColorScheme::Light, "\x1b[?997;2n");
    }

    #[test]
    fn device_status_color_scheme_without_callback() {
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |h| h.effects.write_pty = Some(write_pty));
        s.next_slice(b"\x1b[?996n");
        assert!(writes().is_empty());
    }

    #[test]
    fn visibility_reports() {
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |h| h.effects.write_pty = Some(write_pty));

        s.next_slice(b"\x1b[?2033$p");
        expect_write("\x1b[?2033;2$y");
        take_writes();

        s.next_slice(b"\x1b[?998n");
        expect_write("\x1b[?999;1n");
        assert!(!mode(&t, modes::Mode::ReportVisibility));
        take_writes();

        t.flags.visible = false;
        s.next_slice(b"\x1b[?2033h");
        expect_write("\x1b[?999;2n");
        take_writes();
        s.next_slice(b"\x1b[?2033h");
        expect_write("\x1b[?999;2n");
        take_writes();

        s.next_slice(b"\x1b[?2033l");
        assert!(writes().is_empty());

        s.next_slice(b"\x1bc");
        s.next_slice(b"\x1b[?998n");
        expect_write("\x1b[?999;2n");
    }

    #[test]
    fn device_status_readonly_ignores_all() {
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |_| {});
        s.next_slice(b"\x1b[5n\x1b[6n\x1b[?996n\x1b[?998n");
        s.next_slice(b"Test");
        assert_eq!("Test", plain(&mut t));
    }

    #[test]
    fn device_attributes_primary_da() {
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |h| {
            h.effects.write_pty = Some(write_pty);
            h.effects.device_attributes = Some(device_attributes);
        });
        s.next_slice(b"\x1b[c");
        expect_write("\x1b[?62;22c");
    }

    #[test]
    fn device_attributes_secondary_da() {
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |h| {
            h.effects.write_pty = Some(write_pty);
            h.effects.device_attributes = Some(device_attributes);
        });
        s.next_slice(b"\x1b[>c");
        expect_write("\x1b[>1;0;0c");
    }

    #[test]
    fn device_attributes_tertiary_da() {
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |h| {
            h.effects.write_pty = Some(write_pty);
            h.effects.device_attributes = Some(device_attributes);
        });
        s.next_slice(b"\x1b[=c");
        expect_write("\x1bP!|00000000\x1b\\");
    }

    #[test]
    fn device_attributes_readonly_ignores() {
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |_| {});
        s.next_slice(b"\x1b[c\x1b[>c\x1b[=c");
        s.next_slice(b"Test");
        assert_eq!("Test", plain(&mut t));
    }

    #[test]
    fn device_attributes_custom_response() {
        reset();
        static FEATURES: [device_attributes::Feature; 2] = [
            device_attributes::Feature::ANSI_COLOR,
            device_attributes::Feature::CLIPBOARD,
        ];
        cap(|c| {
            c.da = device_attributes::Attributes {
                primary: device_attributes::Primary {
                    conformance_level: device_attributes::ConformanceLevel::VT420,
                    features: &FEATURES,
                },
                secondary: device_attributes::Secondary {
                    device_type: device_attributes::DeviceType::VT420,
                    firmware_version: 100,
                    rom_cartridge: 0,
                },
                tertiary: Default::default(),
            }
        });
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |h| {
            h.effects.write_pty = Some(write_pty);
            h.effects.device_attributes = Some(device_attributes);
        });
        s.next_slice(b"\x1b[c");
        expect_write("\x1b[?64;22;52c");
        take_writes();
        s.next_slice(b"\x1b[>c");
        expect_write("\x1b[>41;100;0c");
    }

    // ---- Kitty graphics via APC -----------------------------------------

    const KITTY_TRANSMIT: &[u8] = b"\x1b_Ga=t,t=d,f=24,i=1,s=1,v=2,c=10,r=1;////////\x1b\\";
    const KITTY_REPLY: &str = "\x1b_Gi=1;OK\x1b\\";

    #[test]
    fn kitty_graphics_apc_reply_requires_complete_st() {
        // Every split, including between ESC and `\`.
        for split in 0..=KITTY_TRANSMIT.len() {
            reset();
            let mut t = terminal(10, 10);
            let mut s = stream_with(&mut t, |h| h.effects.write_pty = Some(write_pty));
            s.next_slice(&KITTY_TRANSMIT[..split]);
            if split < KITTY_TRANSMIT.len() {
                assert!(writes().is_empty(), "split {split}");
                assert!(
                    t.screens.active().kitty_images.image_by_id(1).is_none(),
                    "split {split}"
                );
                s.next_slice_with(&KITTY_TRANSMIT[split..], &mut t);
            }
            expect_write(KITTY_REPLY);
            assert_eq!(1, cap(|c| c.write_count), "split {split}");
            assert!(
                t.screens.active().kitty_images.image_by_id(1).is_some(),
                "split {split}"
            );
        }

        // Per-byte feeds.
        reset();
        let mut t = terminal(10, 10);
        let mut s = stream_with(&mut t, |h| h.effects.write_pty = Some(write_pty));
        let (&last, prefix) = KITTY_TRANSMIT.split_last().unwrap();
        for &byte in prefix {
            s.next(byte);
        }
        assert!(writes().is_empty());
        s.next(last);
        expect_write(KITTY_REPLY);
        assert_eq!(1, cap(|c| c.write_count));
        assert!(t.screens.active().kitty_images.image_by_id(1).is_some());
    }

    #[test]
    fn kitty_graphics_apc_continuation_replays_pending_command_once() {
        reset();
        let mut source_terminal = terminal(10, 10);
        let mut source = tracked_stream_with(&mut source_terminal, |h| {
            h.effects.write_pty = Some(write_pty)
        });
        let stop = source
            .next_slice_until(
                KITTY_TRANSMIT,
                stream::BoundarySet::single(stream::Boundary::ApcEnd),
            )
            .unwrap();
        assert_eq!(KITTY_TRANSMIT.len() - 1, stop.consumed);
        assert_eq!(stream::EndReason::StEsc, stop.end.unwrap().reason);
        assert!(writes().is_empty());

        let mut continuation = Vec::new();
        source.write_continuation(&mut continuation).unwrap();
        assert_eq!(&KITTY_TRANSMIT[..stop.consumed], continuation.as_slice());
        crate::terminal::stream_continuation::validate(&continuation).unwrap();

        let mut restored_terminal = terminal(10, 10);
        let mut restored = tracked_stream_with(&mut restored_terminal, |h| {
            h.effects.write_pty = Some(write_pty)
        });
        restored.next_slice(&continuation);
        assert_eq!(0, cap(|c| c.write_count));
        assert!(
            restored_terminal
                .screens
                .active()
                .kitty_images
                .image_by_id(1)
                .is_none()
        );

        let mut reexport = Vec::new();
        restored.write_continuation(&mut reexport).unwrap();
        assert_eq!(continuation, reexport);

        restored.next_slice_with(b"\\", &mut restored_terminal);
        expect_write(KITTY_REPLY);
        assert_eq!(1, cap(|c| c.write_count));
        assert!(
            restored_terminal
                .screens
                .active()
                .kitty_images
                .image_by_id(1)
                .is_some()
        );
    }

    #[test]
    fn kitty_graphics_via_apc() {
        reset();
        let mut t = terminal(10, 10);
        let mut s = stream_with(&mut t, |_| {});
        s.next_slice(KITTY_TRANSMIT);
        let image = t
            .screens
            .active()
            .kitty_images
            .image_by_id(1)
            .expect("image");
        assert_eq!(kitty::graphics_command::Format::Rgb, image.format);
    }

    #[test]
    fn kitty_graphics_apc_cancelled_or_aborted_is_discarded() {
        for ending in [
            b"\x18".as_slice(),
            b"\x1a",
            b"\x1b\x18",
            b"\x1b\x1a",
            b"\x1b\x9c",
            b"\x9b2;3HX",
            b"\x1b[2;3HX",
            b"\x1b\x1b[2;3HX",
        ] {
            reset();
            let mut t = terminal(10, 10);
            let mut s = stream_with(&mut t, |h| h.effects.write_pty = Some(write_pty));
            s.next_slice(&KITTY_TRANSMIT[..KITTY_TRANSMIT.len() - 2]);
            for &byte in ending {
                s.next(byte);
            }
            assert!(s.ground(), "ending {ending:?}");
            assert!(writes().is_empty(), "ending {ending:?}");
            assert!(
                t.screens.active().kitty_images.image_by_id(1).is_none(),
                "ending {ending:?}"
            );
            if ending.ends_with(b"HX") {
                let cursor = &t.screens.active().cursor;
                assert_eq!((3, 1), (cursor.x, cursor.y), "ending {ending:?}");
            }

            s.next_slice_with(KITTY_TRANSMIT, &mut t);
            expect_write(KITTY_REPLY);
            assert_eq!(1, cap(|c| c.write_count));
        }
    }

    #[test]
    fn kitty_graphics_apc_raw_c1_st_is_a_complete_terminator() {
        // Raw C1 ST keeps completing an APC payload directly.
        reset();
        let mut t = terminal(10, 10);
        let mut s = stream_with(&mut t, |h| h.effects.write_pty = Some(write_pty));
        s.next_slice(&KITTY_TRANSMIT[..KITTY_TRANSMIT.len() - 2]);
        s.next_slice(b"\x9c");
        expect_write(KITTY_REPLY);
        assert!(t.screens.active().kitty_images.image_by_id(1).is_some());
    }

    // ---- Continuation ----------------------------------------------------

    #[test]
    fn continuation_reconstructs_standard_stream_without_duplicate_effects() {
        reset();
        const COMMITTED: &[u8] = b"A\n\x07\
            \x1b]2;title\x1b\\\
            \x1b[5n\
            \x1b]9;body\x1b\\\
            \x1b]52;c;aA==\x1b\\";

        let mut source_terminal = terminal(80, 24);
        let mut source = init(stream::Options {
            handler: {
                // SAFETY: `source_terminal` lives until `source` is dropped.
                let mut handler = unsafe { Handler::new(&mut source_terminal) };
                all_effects(&mut handler);
                handler
            },
            allocator: true,
            continuation_max_bytes: Some(1024),
            osc_unknown_max_bytes: 0,
        });
        let mut input = COMMITTED.to_vec();
        input.extend_from_slice(b"\x1b[31");
        source.next_slice(&input);

        assert_eq!(1, cap(|c| c.bell));
        assert_eq!(1, cap(|c| c.title));
        assert_eq!(1, cap(|c| c.write_count));
        assert_eq!(1, cap(|c| c.notifications.len()));
        assert_eq!(1, cap(|c| c.clipboard_writes.len()));

        let mut continuation = Vec::new();
        source.write_continuation(&mut continuation).unwrap();
        assert_eq!(b"\x1b[31", continuation.as_slice());

        let mut restored_terminal = terminal(80, 24);
        {
            let mut snapshot = stream_with(&mut restored_terminal, |_| {});
            snapshot.next_slice(COMMITTED);
        }
        let before = plain(&mut restored_terminal);
        let before_x = restored_terminal.screens.active().cursor.x;
        let before_y = restored_terminal.screens.active().cursor.y;
        let before_style = restored_terminal.screens.active().cursor.style_id;
        let before_title = restored_terminal.get_title().unwrap().to_vec();

        let mut restored = init(stream::Options {
            handler: {
                // SAFETY: `restored_terminal` lives until `restored` is dropped.
                let mut handler = unsafe { Handler::new(&mut restored_terminal) };
                all_effects(&mut handler);
                handler
            },
            allocator: true,
            continuation_max_bytes: Some(1024),
            osc_unknown_max_bytes: 0,
        });

        reset();
        restored.next_slice(&continuation);
        assert_eq!(0, cap(|c| c.bell));
        assert_eq!(0, cap(|c| c.title));
        assert_eq!(0, cap(|c| c.write_count));
        assert_eq!(0, cap(|c| c.notifications.len()));
        assert_eq!(0, cap(|c| c.clipboard_writes.len()));
        assert_eq!(before, plain(&mut restored_terminal));
        assert_eq!(before_x, restored_terminal.screens.active().cursor.x);
        assert_eq!(before_y, restored_terminal.screens.active().cursor.y);
        assert_eq!(
            before_style,
            restored_terminal.screens.active().cursor.style_id
        );
        assert_eq!(
            before_title.as_slice(),
            restored_terminal.get_title().unwrap()
        );

        source.next_slice(b"mB");
        restored.next_slice(b"mB");
        assert_eq!(plain(&mut source_terminal), plain(&mut restored_terminal));
        assert_eq!(
            source_terminal.screens.active().cursor.style_id,
            restored_terminal.screens.active().cursor.style_id
        );
    }

    // ---- Drag and drop ---------------------------------------------------

    #[test]
    fn kitty_drag_source_requires_a_gesture_and_serves_multiple_types() {
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |h| h.effects.write_pty = Some(write_pty));
        s.next_slice(b"\x1b]72;t=o:x=1:i=9\x1b\\");
        let (_, request, rx) = t
            .drag_source
            .begin(kitty_dnd::MoveEvent {
                cell_x: 1,
                cell_y: 2,
                pixel_x: 10,
                pixel_y: 40,
                operations: Default::default(),
            })
            .unwrap();
        assert_eq!(request, b"\x1b]72;t=o:x=1:y=2:X=10:Y=40:i=9\x1b\\");
        s.next_slice(b"\x1b]72;t=o:o=3:m=1;text/pl\x1b\\\x1b]72;t=o:m=0;ain image/png\x1b\\");
        s.next_slice(b"\x1b]72;t=p:x=0;YWJj\x1b\\\x1b]72;t=p:x=0\x1b\\\x1b]72;t=P:x=-1\x1b\\");
        expect_write("\x1b]72;t=E:i=9:m=0;OK\x1b\\\x1b]72;t=e:x=5:y=1:i=9\x1b\\");
        assert!(rx.try_recv().is_err());
        s.next_slice(b"\x1b]72;t=e:y=1;AP8\x1b\\\x1b]72;t=e:y=1\x1b\\");
        let offer = rx.try_recv().unwrap();
        assert_eq!(offer.operations.protocol_value(), 3);
        assert_eq!(offer.items[0].data, b"abc");
        assert_eq!(offer.items[1].data, [0, 255]);
        s.next_slice(b"\x1b]72;t=o:x=2\x1b\\");
        assert!(!t.drag_source.registered());
    }

    #[test]
    fn kitty_dnd_query_response() {
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |h| h.effects.write_pty = Some(write_pty));
        s.next_slice(b"\x1b]72;t=q:i=3\x1b\\");
        expect_write("\x1b]72;t=q:i=3\x1b\\");
    }

    #[test]
    fn kitty_dnd_register_drop_and_serve_data() {
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |h| h.effects.write_pty = Some(write_pty));
        s.next_slice(b"\x1b]72;t=a;text/plain text/uri-list\x1b\\");
        assert!(writes().is_empty());
        assert!(t.kitty_dnd.is_some());

        {
            let mut out = Vec::new();
            t.kitty_dnd.as_mut().unwrap().drag_drop(
                &mut out,
                kitty_dnd::MoveEvent {
                    cell_x: 2,
                    cell_y: 1,
                    pixel_x: 20,
                    pixel_y: 18,
                    operations: kitty_dnd::Operations {
                        copy: true,
                        ..Default::default()
                    },
                },
                &[kitty_dnd::Item {
                    mime: b"text/plain",
                    data: b"hello",
                }],
            );
            assert_eq!(
                "\x1b]72;t=M:x=2:y=1:X=20:Y=18:o=1:m=0;text/plain \x1b\\",
                String::from_utf8_lossy(&out)
            );
        }

        s.next_slice(b"\x1b]72;t=r:x=1\x1b\\");
        expect_write("\x1b]72;t=r:x=1:m=0;aGVsbG8=\x1b\\\x1b]72;t=r:x=1\x1b\\");
        take_writes();
        s.next_slice(b"\x1b]72;t=r\x1b\\");
        assert!(writes().is_empty());
        assert!(t.kitty_dnd.as_ref().unwrap().drop.items.is_none());
    }

    #[test]
    fn kitty_dnd_state_updates_work_without_write_pty_effect() {
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |_| {});
        s.next_slice(b"\x1b]72;t=q\x1b\\\x1b]72;t=a\x1b\\");
        assert!(t.kitty_dnd.is_some());
        s.next_slice(b"ok");
        assert_eq!("ok", plain(&mut t));
    }

    #[test]
    fn kitty_dnd_registration_survives_terminal_reset() {
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |h| h.effects.write_pty = Some(write_pty));
        s.next_slice(b"\x1b]72;t=a:i=5\x1b\\");
        s.next_slice(b"\x1b]72;t=m:o=1:m=1;text/pl\x1b\\");
        s.next_slice(b"\x1bc");
        assert!(t.kitty_dnd.is_some());
        assert!(!t.kitty_dnd.as_ref().unwrap().chunking.active);
        s.next_slice(b"\x1b]72;t=q\x1b\\");
        expect_write("\x1b]72;t=q\x1b\\");
    }

    #[test]
    fn kitty_dnd_effect_reports_registration_acceptance_and_conclusion() {
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |h| h.effects.drag_and_drop = Some(drag_and_drop));

        s.next_slice(b"\x1b]72;t=a;image/png text/plain\x1b\\");
        assert_eq!(1, cap(|c| c.dnd_events.len()));
        assert_eq!(kitty_dnd::Event::Registration, cap(|c| c.dnd_events[0]));
        assert_eq!(
            b"image/png,text/plain,".to_vec(),
            cap(|c| c.dnd_mimes.clone())
        );

        {
            let mut out = Vec::new();
            t.kitty_dnd.as_mut().unwrap().drag_drop(
                &mut out,
                kitty_dnd::MoveEvent {
                    cell_x: 0,
                    cell_y: 0,
                    pixel_x: 0,
                    pixel_y: 0,
                    operations: kitty_dnd::Operations {
                        copy: true,
                        ..Default::default()
                    },
                },
                &[kitty_dnd::Item {
                    mime: b"text/plain",
                    data: b"x",
                }],
            );
        }
        s.next_slice(b"\x1b]72;t=m:o=2;text/plain\x1b\\");
        assert_eq!(2, cap(|c| c.dnd_events.len()));
        assert_eq!(kitty_dnd::Event::Acceptance, cap(|c| c.dnd_events[1]));

        s.next_slice(b"\x1b]72;t=r:o=2\x1b\\");
        assert_eq!(3, cap(|c| c.dnd_events.len()));
        assert_eq!(kitty_dnd::Event::ConcludedMove, cap(|c| c.dnd_events[2]));

        s.next_slice(b"\x1b]72;t=A\x1b\\");
        assert_eq!(4, cap(|c| c.dnd_events.len()));
        assert_eq!(kitty_dnd::Event::Registration, cap(|c| c.dnd_events[3]));
        assert!(t.kitty_dnd.is_none());
        assert!(cap(|c| c.dnd_mimes.is_empty()));
    }

    // ---- Paste -----------------------------------------------------------

    struct TestEntropy;

    impl sys::RandomIo for TestEntropy {
        fn random_secure(&self, buffer: &mut [u8]) -> Result<(), sys::RandomSecureError> {
            buffer.fill(0x42);
            Ok(())
        }
    }

    static TEST_ENTROPY: TestEntropy = TestEntropy;

    struct FailingEntropy;

    impl sys::RandomIo for FailingEntropy {
        fn random_secure(&self, _buffer: &mut [u8]) -> Result<(), sys::RandomSecureError> {
            Err(sys::RandomSecureError::EntropyUnavailable)
        }
    }

    static FAILING_ENTROPY: FailingEntropy = FailingEntropy;

    fn memory_contents<'a>(contents: &'a [clipboard::Content<'a>]) -> paste_pkg::Contents<'a> {
        paste_pkg::Contents::Memory(contents)
    }

    #[test]
    fn paste_no_write_pty_effect_is_an_error() {
        let mut t = terminal(80, 24);
        // SAFETY: `t` lives until the handler is dropped at the end of the test.
        let mut handler = unsafe { Handler::new(&mut t) };
        let contents = [clipboard::Content {
            mime: "text/plain",
            data: b"hello",
        }];
        assert_eq!(
            Err(PasteError::NoWritePty),
            handler.paste(paste_pkg::Request {
                source: paste_pkg::Source::Clipboard(clipboard::Location::Standard),
                contents: memory_contents(&contents),
                allow_unsafe: false,
            })
        );
        handler.deinit();
    }

    #[test]
    fn paste_plain_text_converts_newlines_and_strips_unsafe_bytes() {
        reset();
        let mut t = terminal(80, 24);
        // SAFETY: `t` lives until the handler is dropped at the end of the test.
        let mut handler = unsafe { Handler::new(&mut t) };
        handler.deinit();
        // SAFETY: `t` lives until the handler is dropped at the end of the test.
        let mut handler = unsafe { Handler::new(&mut t) };
        handler.effects.write_pty = Some(write_pty);

        let contents = [clipboard::Content {
            mime: "text/plain",
            data: b"hel\x1blo\nwor\x00ld",
        }];
        assert_eq!(
            Ok(true),
            handler.paste(paste_pkg::Request {
                source: paste_pkg::Source::Clipboard(clipboard::Location::Standard),
                contents: memory_contents(&contents),
                allow_unsafe: true,
            })
        );
        assert_eq!(b"hel lo\rwor ld".to_vec(), writes());
        assert_eq!(1, cap(|c| c.write_count));
        take_writes();

        let contents = [
            clipboard::Content {
                mime: "image/png",
                data: b"\x89PNG",
            },
            clipboard::Content {
                mime: "UTF8_STRING",
                data: b"hi",
            },
            clipboard::Content {
                mime: "text/plain",
                data: b"ignored",
            },
        ];
        assert_eq!(
            Ok(true),
            handler.paste(paste_pkg::Request {
                source: paste_pkg::Source::Clipboard(clipboard::Location::Standard),
                contents: memory_contents(&contents),
                allow_unsafe: false,
            })
        );
        assert_eq!(b"hi".to_vec(), writes());
        assert_eq!(1, cap(|c| c.write_count));
        handler.deinit();
    }

    #[test]
    fn paste_unsafe_text_is_refused_unless_allowed() {
        reset();
        let mut t = terminal(80, 24);
        // SAFETY: `t` lives until the handler is dropped at the end of the test.
        let mut handler = unsafe { Handler::new(&mut t) };
        handler.effects.write_pty = Some(write_pty);

        let contents = [clipboard::Content {
            mime: "text/plain",
            data: b"rm -rf /\n",
        }];
        assert_eq!(
            Err(PasteError::UnsafePaste),
            handler.paste(paste_pkg::Request {
                source: paste_pkg::Source::Clipboard(clipboard::Location::Standard),
                contents: memory_contents(&contents),
                allow_unsafe: false,
            })
        );
        assert_eq!(0, cap(|c| c.write_count));

        assert_eq!(
            Ok(true),
            handler.paste(paste_pkg::Request {
                source: paste_pkg::Source::Clipboard(clipboard::Location::Standard),
                contents: memory_contents(&contents),
                allow_unsafe: true,
            })
        );
        assert_eq!(b"rm -rf /\r".to_vec(), writes());
        take_writes();

        let contents = [clipboard::Content {
            mime: "text/plain",
            data: b"rm -rf /\r",
        }];
        assert_eq!(
            Err(PasteError::UnsafePaste),
            handler.paste(paste_pkg::Request {
                source: paste_pkg::Source::Clipboard(clipboard::Location::Standard),
                contents: memory_contents(&contents),
                allow_unsafe: false,
            })
        );
        assert_eq!(0, cap(|c| c.write_count));
        assert_eq!(
            Ok(true),
            handler.paste(paste_pkg::Request {
                source: paste_pkg::Source::Clipboard(clipboard::Location::Standard),
                contents: memory_contents(&contents),
                allow_unsafe: true,
            })
        );
        assert_eq!(b"rm -rf /\r".to_vec(), writes());
        handler.deinit();
    }

    #[test]
    fn paste_bracketed_paste_frames_the_text() {
        reset();
        let mut t = terminal(80, 24);
        t.modes.set(modes::Mode::BracketedPaste, true);
        // SAFETY: `t` lives until the handler is dropped at the end of the test.
        let mut handler = unsafe { Handler::new(&mut t) };
        handler.effects.write_pty = Some(write_pty);

        let contents = [clipboard::Content {
            mime: "text/plain",
            data: b"hello\nworld",
        }];
        assert_eq!(
            Ok(true),
            handler.paste(paste_pkg::Request {
                source: paste_pkg::Source::Clipboard(clipboard::Location::Standard),
                contents: memory_contents(&contents),
                allow_unsafe: false,
            })
        );
        assert_eq!(b"\x1b[200~hello\nworld\x1b[201~".to_vec(), writes());
        assert_eq!(1, cap(|c| c.write_count));
        take_writes();

        let contents = [clipboard::Content {
            mime: "text/plain",
            data: b"hello\r\nworld",
        }];
        assert_eq!(
            Ok(true),
            handler.paste(paste_pkg::Request {
                source: paste_pkg::Source::Clipboard(clipboard::Location::Standard),
                contents: memory_contents(&contents),
                allow_unsafe: false,
            })
        );
        assert_eq!(b"\x1b[200~hello\r\nworld\x1b[201~".to_vec(), writes());
        take_writes();

        let contents = [clipboard::Content {
            mime: "text/plain",
            data: b"he\x1b[201~llo",
        }];
        assert_eq!(
            Err(PasteError::UnsafePaste),
            handler.paste(paste_pkg::Request {
                source: paste_pkg::Source::Clipboard(clipboard::Location::Standard),
                contents: memory_contents(&contents),
                allow_unsafe: false,
            })
        );
        assert_eq!(0, cap(|c| c.write_count));
        assert_eq!(
            Ok(true),
            handler.paste(paste_pkg::Request {
                source: paste_pkg::Source::Clipboard(clipboard::Location::Standard),
                contents: memory_contents(&contents),
                allow_unsafe: true,
            })
        );
        assert_eq!(b"\x1b[200~he [201~llo\x1b[201~".to_vec(), writes());
        handler.deinit();
    }

    #[test]
    fn paste_no_text_representation_writes_nothing() {
        reset();
        let mut t = terminal(80, 24);
        // SAFETY: `t` lives until the handler is dropped at the end of the test.
        let mut handler = unsafe { Handler::new(&mut t) };
        handler.effects.write_pty = Some(write_pty);

        for contents in [
            vec![clipboard::Content {
                mime: "image/png",
                data: b"\x89PNG",
            }],
            vec![],
            vec![clipboard::Content {
                mime: "text/plain",
                data: b"",
            }],
        ] {
            assert_eq!(
                Ok(false),
                handler.paste(paste_pkg::Request {
                    source: paste_pkg::Source::Clipboard(clipboard::Location::Standard),
                    contents: memory_contents(&contents),
                    allow_unsafe: false,
                })
            );
        }
        assert_eq!(0, cap(|c| c.write_count));
        handler.deinit();
    }

    #[test]
    fn paste_large_text_streams_to_the_pty_in_chunks() {
        reset();
        let mut t = terminal(80, 24);
        t.modes.set(modes::Mode::BracketedPaste, true);
        // SAFETY: `t` lives until the handler is dropped at the end of the test.
        let mut handler = unsafe { Handler::new(&mut t) };
        handler.effects.write_pty = Some(write_pty);
        let data = vec![b'x'; 10_000];
        let contents = [clipboard::Content {
            mime: "text/plain",
            data: &data,
        }];
        assert_eq!(
            Ok(true),
            handler.paste(paste_pkg::Request {
                source: paste_pkg::Source::Clipboard(clipboard::Location::Standard),
                contents: memory_contents(&contents),
                allow_unsafe: false,
            })
        );
        let total = data.len() + b"\x1b[200~\x1b[201~".len();
        assert_eq!(total.div_ceil(PASTE_CHUNK_SIZE), cap(|c| c.write_count));
        let written = writes();
        assert_eq!(total, written.len());
        assert!(written.starts_with(b"\x1b[200~xxx"));
        assert!(written.ends_with(b"xxx\x1b[201~"));
        handler.deinit();
    }

    struct PasteReader {
        mimes: &'static [&'static str],
        data: &'static [&'static [u8]],
        piece: usize,
        reads: [usize; 4],
        fail_after: Option<usize>,
    }

    impl PasteReader {
        fn contents(&mut self) -> paste_pkg::Contents<'_> {
            paste_pkg::Contents::Reader(paste_pkg::Reader {
                mimes: self.mimes,
                read: self,
            })
        }
    }

    impl clipboard::MimeReader for PasteReader {
        fn read(
            &mut self,
            mime: &str,
            sink: &mut Vec<u8>,
        ) -> Result<(), clipboard::MimeReaderError> {
            let index = self
                .mimes
                .iter()
                .position(|value| *value == mime)
                .ok_or(clipboard::MimeReaderError::ReadFailed)?;
            self.reads[index] += 1;
            let data = self.data[index];
            let mut offset = 0;
            while offset < data.len() {
                if let Some(limit) = self.fail_after
                    && offset >= limit
                {
                    return Err(clipboard::MimeReaderError::ReadFailed);
                }
                let n = self.piece.min(data.len() - offset);
                sink.extend_from_slice(&data[offset..offset + n]);
                offset += n;
            }
            Ok(())
        }
    }

    #[test]
    fn paste_reader_contents_are_read_on_demand() {
        reset();
        let mut t = terminal(80, 24);
        // SAFETY: `t` lives until the handler is dropped at the end of the test.
        let mut handler = unsafe { Handler::new(&mut t) };
        handler.effects.write_pty = Some(write_pty);
        handler.effects.clipboard_read = Some(clipboard_read);

        let mut reader = PasteReader {
            mimes: &["image/png", "text/plain"],
            data: &[b"\x89PNG", b"echo hi\nrm -rf /\n"],
            piece: 3,
            reads: [0; 4],
            fail_after: None,
        };
        assert_eq!(
            Err(PasteError::UnsafePaste),
            handler.paste(paste_pkg::Request {
                source: paste_pkg::Source::Clipboard(clipboard::Location::Standard),
                contents: reader.contents(),
                allow_unsafe: false,
            })
        );
        assert_eq!(0, cap(|c| c.write_count));
        assert_eq!([0, 1], reader.reads[..2]);

        reader.reads = [0; 4];
        assert_eq!(
            Ok(true),
            handler.paste(paste_pkg::Request {
                source: paste_pkg::Source::Clipboard(clipboard::Location::Standard),
                contents: reader.contents(),
                allow_unsafe: true,
            })
        );
        assert_eq!(b"echo hi\rrm -rf /\r".to_vec(), writes());
        assert_eq!([0, 1], reader.reads[..2]);
        take_writes();

        let mut reader = PasteReader {
            mimes: &["text/plain"],
            data: &[b"hello world"],
            piece: 3,
            reads: [0; 4],
            fail_after: None,
        };
        assert_eq!(
            Ok(true),
            handler.paste(paste_pkg::Request {
                source: paste_pkg::Source::Clipboard(clipboard::Location::Standard),
                contents: reader.contents(),
                allow_unsafe: false,
            })
        );
        assert_eq!(b"hello world".to_vec(), writes());
        assert_eq!(1, reader.reads[0]);
        take_writes();

        let mut reader = PasteReader {
            mimes: &["text/plain"],
            data: &[b""],
            piece: 3,
            reads: [0; 4],
            fail_after: None,
        };
        assert_eq!(
            Ok(false),
            handler.paste(paste_pkg::Request {
                source: paste_pkg::Source::Clipboard(clipboard::Location::Standard),
                contents: reader.contents(),
                allow_unsafe: false,
            })
        );
        assert_eq!(0, cap(|c| c.write_count));
        assert_eq!(1, reader.reads[0]);

        let mut reader = PasteReader {
            mimes: &["text/plain", "image/png"],
            data: &[b"secret", b"\x89PNG"],
            piece: 3,
            reads: [0; 4],
            fail_after: None,
        };
        t.modes.set(modes::Mode::KittyPasteEvents, true);
        handler.random_io = Some(&TEST_ENTROPY);
        assert_eq!(
            Ok(true),
            handler.paste(paste_pkg::Request {
                source: paste_pkg::Source::Clipboard(clipboard::Location::Standard),
                contents: reader.contents(),
                allow_unsafe: false,
            })
        );
        let written = writes();
        assert!(
            written
                .windows(b";dGV4dC9wbGFpbiBpbWFnZS9wbmcK".len())
                .any(|w| w == b";dGV4dC9wbGFpbiBpbWFnZS9wbmcK"),
            "{}",
            String::from_utf8_lossy(&written)
        );
        assert!(!written.windows(b"secret".len()).any(|w| w == b"secret"));
        assert_eq!([0, 0], reader.reads[..2]);
        handler.deinit();
    }

    #[test]
    fn paste_reader_failure_writes_nothing() {
        reset();
        let mut t = terminal(80, 24);
        t.modes.set(modes::Mode::BracketedPaste, true);
        // SAFETY: `t` lives until the handler is dropped at the end of the test.
        let mut handler = unsafe { Handler::new(&mut t) };
        handler.effects.write_pty = Some(write_pty);

        let mut reader = PasteReader {
            mimes: &["text/plain"],
            data: &[b"hello world"],
            piece: 3,
            reads: [0; 4],
            fail_after: Some(6),
        };
        assert_eq!(
            Err(PasteError::ReadFailed),
            handler.paste(paste_pkg::Request {
                source: paste_pkg::Source::Clipboard(clipboard::Location::Standard),
                contents: reader.contents(),
                allow_unsafe: false,
            })
        );
        assert_eq!(0, cap(|c| c.write_count));
        assert_eq!(
            Err(PasteError::ReadFailed),
            handler.paste(paste_pkg::Request {
                source: paste_pkg::Source::Clipboard(clipboard::Location::Standard),
                contents: reader.contents(),
                allow_unsafe: true,
            })
        );
        assert_eq!(0, cap(|c| c.write_count));
        handler.deinit();
    }

    #[test]
    fn paste_mode_5522_sends_an_event_the_program_can_read_with() {
        reset();
        let mut t = terminal(80, 24);
        t.modes.set(modes::Mode::KittyPasteEvents, true);
        t.modes.set(modes::Mode::BracketedPaste, true);
        cap(|c| c.read_spec = Some(kitty_read_reply(&[("text/plain", b"Ghostty")], &[], false)));
        let mut stream = stream_with(&mut t, |h| {
            h.effects.write_pty = Some(write_pty);
            h.effects.clipboard_read = Some(clipboard_read);
            h.random_io = Some(&TEST_ENTROPY);
        });

        let contents = [
            clipboard::Content {
                mime: "text/plain",
                data: b"secret",
            },
            clipboard::Content {
                mime: "image/png",
                data: b"",
            },
        ];
        assert_eq!(
            Ok(true),
            stream.handler.paste(paste_pkg::Request {
                source: paste_pkg::Source::Clipboard(clipboard::Location::Standard),
                contents: memory_contents(&contents),
                allow_unsafe: false,
            })
        );
        let written = writes();
        assert_eq!(1, cap(|c| c.write_count));
        assert_eq!(
            3,
            written
                .windows(b"\x1b]5522;".len())
                .filter(|w| *w == b"\x1b]5522;")
                .count()
        );
        assert!(!written.windows(b"secret".len()).any(|w| w == b"secret"));
        assert!(
            !written
                .windows(b"\x1b[200~".len())
                .any(|w| w == b"\x1b[200~")
        );

        let ok_prefix = b"\x1b]5522;type=read:status=OK:pw=";
        assert!(written.starts_with(ok_prefix));
        let pw_end = written[ok_prefix.len()..]
            .windows(2)
            .position(|w| w == b"\x1b\\")
            .unwrap()
            + ok_prefix.len();
        let pw_b64 = std::str::from_utf8(&written[ok_prefix.len()..pw_end]).unwrap();

        let expected = format!(
            "\x1b]5522;type=read:status=OK:pw={pw_b64}\x1b\\\
             \x1b]5522;type=read:status=DATA:mime=Lg==:pw={pw_b64};dGV4dC9wbGFpbiBpbWFnZS9wbmcK\x1b\\\
             \x1b]5522;type=read:status=DONE:pw={pw_b64}\x1b\\"
        );
        assert_eq!(expected, String::from_utf8_lossy(&written));
        take_writes();

        let read =
            format!("\x1b]5522;type=read:pw={pw_b64}:name=UGFzdGUgZXZlbnQ=;dGV4dC9wbGFpbg==\x1b\\");
        stream.next_slice(read.as_bytes());
        assert_eq!(1, cap(|c| c.clipboard_reads.len()));
        assert!(cap(|c| c.clipboard_reads[0].granted));
        assert_eq!("Paste event", cap(|c| c.clipboard_reads[0].name.clone()));
        expect_write(
            "\x1b]5522;type=read:status=OK\x1b\\\
             \x1b]5522;type=read:status=DATA:mime=dGV4dC9wbGFpbg==;R2hvc3R0eQ==\x1b\\\
             \x1b]5522;type=read:status=DONE\x1b\\",
        );
        take_writes();

        stream.next_slice(read.as_bytes());
        assert!(cap(|c| c.clipboard_reads[0].granted));
        assert!(!cap(|c| c.clipboard_reads[1].granted));

        take_writes();
        // A fresh event mints a fresh password.
        let contents = [clipboard::Content {
            mime: "text/plain",
            data: b"secret",
        }];
        assert_eq!(
            Ok(true),
            stream.handler.paste(paste_pkg::Request {
                source: paste_pkg::Source::Clipboard(clipboard::Location::Standard),
                contents: memory_contents(&contents),
                allow_unsafe: false,
            })
        );
        assert!(std::str::from_utf8(&writes()).unwrap().contains("pw="));
    }

    #[test]
    fn paste_mode_5522_reports_the_selection_as_primary() {
        reset();
        let mut t = terminal(80, 24);
        t.modes.set(modes::Mode::KittyPasteEvents, true);
        // SAFETY: `t` lives until the handler is dropped at the end of the test.
        let mut handler = unsafe { Handler::new(&mut t) };
        all_effects(&mut handler);
        handler.random_io = Some(&TEST_ENTROPY);
        cap(|c| {
            c.read_spec = Some(ReadSpec {
                status: 0,
                ..Default::default()
            })
        });

        for location in [clipboard::Location::Primary, clipboard::Location::Selection] {
            take_writes();
            let contents = [clipboard::Content {
                mime: "text/plain",
                data: b"x",
            }];
            assert_eq!(
                Ok(true),
                handler.paste(paste_pkg::Request {
                    source: paste_pkg::Source::Clipboard(location),
                    contents: memory_contents(&contents),
                    allow_unsafe: false,
                })
            );
            let written = writes();
            assert!(written.starts_with(b"\x1b]5522;type=read:status=OK:loc=primary:pw="));
            assert_eq!(
                1,
                written
                    .windows(b"loc=primary".len())
                    .filter(|w| *w == b"loc=primary")
                    .count()
            );
        }
        take_writes();
        let contents = [clipboard::Content {
            mime: "text/plain",
            data: b"x",
        }];
        assert_eq!(
            Ok(true),
            handler.paste(paste_pkg::Request {
                source: paste_pkg::Source::Clipboard(clipboard::Location::Standard),
                contents: memory_contents(&contents),
                allow_unsafe: false,
            })
        );
        assert!(!writes().windows(4).any(|w| w == b"loc="));
        handler.deinit();
    }

    #[test]
    fn paste_mode_5522_without_clipboard_read_pastes_text() {
        reset();
        let mut t = terminal(80, 24);
        t.modes.set(modes::Mode::KittyPasteEvents, true);
        // SAFETY: `t` lives until the handler is dropped at the end of the test.
        let mut handler = unsafe { Handler::new(&mut t) };
        handler.effects.write_pty = Some(write_pty);
        let contents = [clipboard::Content {
            mime: "text/plain",
            data: b"hello",
        }];
        assert_eq!(
            Ok(true),
            handler.paste(paste_pkg::Request {
                source: paste_pkg::Source::Clipboard(clipboard::Location::Standard),
                contents: memory_contents(&contents),
                allow_unsafe: false,
            })
        );
        assert_eq!(b"hello".to_vec(), writes());
        handler.deinit();
    }

    #[test]
    fn paste_text_source_never_becomes_an_event() {
        reset();
        let mut t = terminal(80, 24);
        t.modes.set(modes::Mode::KittyPasteEvents, true);
        // SAFETY: `t` lives until the handler is dropped at the end of the test.
        let mut handler = unsafe { Handler::new(&mut t) };
        all_effects(&mut handler);
        handler.random_io = Some(&TEST_ENTROPY);
        let contents = [clipboard::Content {
            mime: "text/plain",
            data: b"committed",
        }];
        assert_eq!(
            Ok(true),
            handler.paste(paste_pkg::Request {
                source: paste_pkg::Source::Text,
                contents: memory_contents(&contents),
                allow_unsafe: false,
            })
        );
        assert_eq!(b"committed".to_vec(), writes());
        handler.deinit();
    }

    #[test]
    fn paste_mode_5522_without_entropy_fails_and_records_no_grant() {
        reset();
        let mut t = terminal(80, 24);
        t.modes.set(modes::Mode::KittyPasteEvents, true);
        // SAFETY: `t` lives until the handler is dropped at the end of the test.
        let mut handler = unsafe { Handler::new(&mut t) };
        all_effects(&mut handler);
        handler.random_io = Some(&FAILING_ENTROPY);
        let contents = [clipboard::Content {
            mime: "text/plain",
            data: b"secret",
        }];
        assert_eq!(
            Err(PasteError::EntropyUnavailable),
            handler.paste(paste_pkg::Request {
                source: paste_pkg::Source::Clipboard(clipboard::Location::Standard),
                contents: memory_contents(&contents),
                allow_unsafe: false,
            })
        );
        assert_eq!(0, cap(|c| c.write_count));

        let contents = [clipboard::Content {
            mime: "text/plain",
            data: b"hello",
        }];
        assert_eq!(
            Ok(true),
            handler.paste(paste_pkg::Request {
                source: paste_pkg::Source::Text,
                contents: memory_contents(&contents),
                allow_unsafe: false,
            })
        );
        assert_eq!(b"hello".to_vec(), writes());
        handler.deinit();
    }

    #[test]
    fn paste_mode_5522_decrqm_requires_clipboard_read_effect() {
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |h| h.effects.write_pty = Some(write_pty));
        s.next_slice(b"\x1b[?5522$p");
        expect_write("\x1b[?5522;0$y");
        take_writes();
        s.next_slice(b"\x1b[?5522h");
        assert!(mode(&t, modes::Mode::KittyPasteEvents));
        s.next_slice(b"\x1b[?5522$p");
        expect_write("\x1b[?5522;0$y");
        take_writes();

        s.handler.effects.clipboard_read = Some(clipboard_read);
        s.next_slice(b"\x1b[?5522$p");
        expect_write("\x1b[?5522;1$y");
        take_writes();
        s.next_slice(b"\x1b[?5522l");
        assert!(!mode(&t, modes::Mode::KittyPasteEvents));
        s.next_slice(b"\x1b[?5522$p");
        expect_write("\x1b[?5522;2$y");
        take_writes();

        s.handler.effects.clipboard_read = None;
        s.next_slice(b"\x1b[?5522$p");
        expect_write("\x1b[?5522;0$y");
    }

    #[test]
    fn full_reset_drops_kitty_clipboard_grants() {
        reset();
        let mut t = terminal(80, 24);
        let mut s = stream_with(&mut t, |h| {
            h.effects.write_pty = Some(write_pty);
            h.effects.clipboard_read = Some(clipboard_read);
        });
        s.handler.kitty_clipboard_grants.grant(
            b"pw",
            kitty::clipboard_grants::Direction::Read,
            false,
        );
        s.next_slice(b"\x1bc");

        cap(|c| {
            c.read_spec = Some(ReadSpec {
                status: 0,
                ..Default::default()
            })
        });
        take_writes();
        s.next_slice(b"\x1b]5522;type=read:pw=cHc=:name=YXBw;dGV4dC9wbGFpbg==\x1b\\");
        assert_eq!(1, cap(|c| c.clipboard_reads.len()));
        assert!(!cap(|c| c.clipboard_reads[0].granted));
    }
}
