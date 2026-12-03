//! Host side of a session's terminal effects.
//!
//! The ported stream handler reports outside effects (bell, title, enquiry,
//! clipboard, window resize) through bare function pointers in
//! [`Effects`]. This module installs those callbacks for one session, applies
//! the configured policy, and queues [`HostEvent`]s for the application to act
//! on after each PTY drain. Callback state lives in [`Handler::host`].
//!
//! This mirrors the effect handling in Ghostty's `Surface.zig` /
//! `termio/stream_handler.zig` for the options Teal supports so far:
//! `enquiry-response`, `title-report`, `clipboard-read`, `clipboard-write`,
//! `clipboard-write-limit-bytes`, `vt-xt-checksum-report`, and
//! `vt-window-resize-allowed`.
//!
//! # Divergence from Ghostty
//!
//! - `clipboard-read`/`clipboard-write = ask` deny the request: Teal has no
//!   permission prompt yet. The first denial is reported once on stderr.
//! - Only the standard clipboard exists on Windows; OSC 52 requests for the
//!   primary or selection clipboard are answered as unsupported.

use crate::config::Config;
use crate::config::terminal::ClipboardAccess;
use crate::input::clipboard as system_clipboard;
use crate::terminal::clipboard::{
    self, Content, ReadResult, ReadSuccess, WriteResult, WriteSuccess,
};
use crate::terminal::stream_terminal::{Handler, ResizeWindow};

/// Something the host must act on after a drain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostEvent {
    /// BEL was received.
    Bell,
    /// The terminal title changed (OSC 0/2). Read it from the terminal.
    TitleChanged,
    /// The program asked to resize the text area (XTWINOPS). Zero means
    /// "keep the current value".
    ResizeWindow { columns: u16, rows: u16 },
    /// Synchronized output (mode 2026) started or ended. The session consumes
    /// this to hold rendering and to arm the IO thread's watchdog.
    RenderHold(bool),
}

/// Per-session state reachable from the effect callbacks.
#[derive(Debug)]
struct SessionHost {
    enquiry: Vec<u8>,
    clipboard_read: ClipboardAccess,
    clipboard_write: ClipboardAccess,
    events: Vec<HostEvent>,
    reported_ask: bool,
}

/// Install the effect callbacks and configuration on `handler`.
pub fn install(handler: &mut Handler, config: &Config) {
    handler.host = Some(Box::new(SessionHost {
        enquiry: Vec::new(),
        clipboard_read: ClipboardAccess::Deny,
        clipboard_write: ClipboardAccess::Deny,
        events: Vec::new(),
        reported_ask: false,
    }));
    handler.effects.bell = Some(on_bell);
    handler.effects.title_changed = Some(on_title_changed);
    install_render_hold(handler);
    handler.effects.enquiry = Some(on_enquiry);
    handler.effects.clipboard_read = Some(on_clipboard_read);
    handler.effects.clipboard_write = Some(on_clipboard_write);
    apply_config(handler, config);
}

/// Apply the options that can change on a configuration reload.
pub fn apply_config(handler: &mut Handler, config: &Config) {
    let terminal = &config.terminal;
    handler.title_report = terminal.title_report;
    handler.xt_checksum_report = terminal.vt_xt_checksum_report;
    if let Some(limit) = terminal.clipboard_write_limit_bytes.optional() {
        handler.kitty_clipboard_write_max_bytes = usize::try_from(limit).unwrap_or(usize::MAX);
    }
    handler.effects.resize_window = terminal
        .vt_window_resize_allowed
        .then_some(on_resize_window as fn(&mut Handler, &ResizeWindow));

    if let Some(host) = host_mut(handler) {
        host.enquiry = terminal.enquiry_response.as_bytes().to_vec();
        host.clipboard_read = terminal.clipboard_read;
        host.clipboard_write = terminal.clipboard_write;
    }
}

/// Take the events queued since the last call.
pub fn take_events(handler: &mut Handler) -> Vec<HostEvent> {
    host_mut(handler)
        .map(|host| std::mem::take(&mut host.events))
        .unwrap_or_default()
}

fn host_mut(handler: &mut Handler) -> Option<&mut SessionHost> {
    handler.host.as_mut()?.downcast_mut::<SessionHost>()
}

fn push(handler: &mut Handler, event: HostEvent) {
    if let Some(host) = host_mut(handler) {
        host.events.push(event);
    }
}

fn on_bell(handler: &mut Handler) {
    push(handler, HostEvent::Bell);
}

fn on_title_changed(handler: &mut Handler) {
    push(handler, HostEvent::TitleChanged);
}

/// Install only the synchronized-output hold reporting.
///
/// Sessions spawned without a configuration still need this, so it is
/// separate from [`install`].
pub fn install_render_hold(handler: &mut Handler) {
    if handler.host.is_none() {
        handler.host = Some(Box::new(SessionHost {
            enquiry: Vec::new(),
            clipboard_read: ClipboardAccess::Deny,
            clipboard_write: ClipboardAccess::Deny,
            events: Vec::new(),
            reported_ask: false,
        }));
    }
    handler.effects.render_hold = Some(on_render_hold);
}

fn on_render_hold(handler: &mut Handler, held: bool) {
    // Without a host, the event has nowhere to go; the session installs a host
    // through `install`, and this fallback simply drops the hold.
    push(handler, HostEvent::RenderHold(held));
}

fn on_enquiry(handler: &mut Handler) -> &[u8] {
    handler
        .host
        .as_ref()
        .and_then(|host| host.downcast_ref::<SessionHost>())
        .map_or(&[], |host| host.enquiry.as_slice())
}

fn on_resize_window(handler: &mut Handler, request: &ResizeWindow) {
    let ResizeWindow::Grid(grid) = request;
    push(
        handler,
        HostEvent::ResizeWindow {
            columns: grid.columns,
            rows: grid.rows,
        },
    );
}

/// Decide whether a clipboard request may proceed. `ask` denies until a
/// prompt exists.
fn permitted(
    handler: &mut Handler,
    access: impl Fn(&SessionHost) -> ClipboardAccess,
    granted: bool,
    what: &str,
) -> bool {
    if granted {
        return true;
    }
    let Some(host) = host_mut(handler) else {
        return false;
    };
    match access(host) {
        ClipboardAccess::Allow => true,
        ClipboardAccess::Deny => false,
        ClipboardAccess::Ask => {
            if !host.reported_ask {
                host.reported_ask = true;
                eprintln!(
                    "teal: denied a clipboard {what} request: `ask` needs a prompt, which is not \
                     implemented yet; set clipboard-read/clipboard-write = allow to permit it"
                );
            }
            false
        }
    }
}

fn on_clipboard_write(handler: &mut Handler, request: clipboard::Write<'_>) {
    if request.location != clipboard::Location::Standard {
        request.reply(WriteResult::Unsupported);
        return;
    }
    if !permitted(
        handler,
        |host| host.clipboard_write,
        request.granted,
        "write",
    ) {
        request.reply(WriteResult::Denied);
        return;
    }

    let text = request
        .contents
        .iter()
        .find(|content| clipboard::is_text_mime(content.mime))
        .map(|content| content.data);
    let result = match (request.contents.is_empty(), text) {
        (true, _) => system_clipboard::write_text(""),
        (false, Some(data)) => match std::str::from_utf8(data) {
            Ok(text) => system_clipboard::write_text(text),
            Err(_) => {
                request.reply(WriteResult::InvalidData);
                return;
            }
        },
        (false, None) => {
            request.reply(WriteResult::Unsupported);
            return;
        }
    };
    match result {
        Ok(()) => request.reply(WriteResult::Success(WriteSuccess::default())),
        Err(err) => {
            eprintln!("teal: clipboard write failed: {err}");
            request.reply(WriteResult::IoError);
        }
    }
}

fn on_clipboard_read(handler: &mut Handler, request: clipboard::Read<'_>) {
    if request.location != clipboard::Location::Standard {
        request.reply(ReadResult::Unsupported);
        return;
    }
    // Listing the available types without reading data needs no prompt,
    // matching the Kitty protocol's exemption.
    let listing_only = request.mimes.is_empty();
    if !listing_only && !permitted(handler, |host| host.clipboard_read, request.granted, "read") {
        request.reply(ReadResult::Denied);
        return;
    }

    let text = match system_clipboard::read_text() {
        Ok(text) => text,
        Err(err) => {
            eprintln!("teal: clipboard read failed: {err}");
            request.reply(ReadResult::IoError);
            return;
        }
    };
    let available: &[&str] = if request.list { &["text/plain"] } else { &[] };
    let mime = request
        .mimes
        .iter()
        .copied()
        .find(|mime| clipboard::is_text_mime(mime));
    let content = mime.map(|mime| Content {
        mime,
        data: text.as_bytes(),
    });
    let contents = content.as_slice();
    request.reply(ReadResult::Success(ReadSuccess {
        contents,
        available,
        remember: false,
    }));
}
