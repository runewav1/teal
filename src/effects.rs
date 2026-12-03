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
//! - Clipboard access is configured. The legacy value `ask` is treated as
//!   `deny`.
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
}

/// Install the effect callbacks and configuration on `handler`.
pub fn install(handler: &mut Handler, config: &Config) {
    handler.host = Some(Box::new(SessionHost {
        enquiry: Vec::new(),
        clipboard_read: ClipboardAccess::Deny,
        clipboard_write: ClipboardAccess::Deny,
        events: Vec::new(),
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

/// Honor the configured clipboard policy or an existing protocol grant.
fn permitted(
    handler: &Handler,
    access: impl Fn(&SessionHost) -> ClipboardAccess,
    granted: bool,
) -> bool {
    granted
        || handler
            .host
            .as_ref()
            .and_then(|host| host.downcast_ref::<SessionHost>())
            .is_some_and(|host| access(host) == ClipboardAccess::Allow)
}

fn on_clipboard_write(handler: &mut Handler, request: clipboard::Write<'_>) {
    if request.location != clipboard::Location::Standard {
        request.reply(WriteResult::Unsupported);
        return;
    }
    if !permitted(handler, |host| host.clipboard_write, request.granted) {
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
    // Kitty exempts listing available types from read permission.
    let listing_only = request.mimes.is_empty();
    if !listing_only && !permitted(handler, |host| host.clipboard_read, request.granted) {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::terminal::{Options, Terminal};

    #[test]
    fn clipboard_policy_defaults_to_write_only_and_honors_config() {
        let mut terminal = Terminal::init(Options::default()).unwrap();
        let mut handler = terminal.vt_handler();
        let mut config = Config::default();
        install(&mut handler, &config);
        assert!(permitted(&handler, |host| host.clipboard_write, false));
        assert!(!permitted(&handler, |host| host.clipboard_read, false));

        config.terminal.clipboard_read = ClipboardAccess::Allow;
        config.terminal.clipboard_write = ClipboardAccess::Ask;
        apply_config(&mut handler, &config);
        assert!(permitted(&handler, |host| host.clipboard_read, false));
        assert!(!permitted(&handler, |host| host.clipboard_write, false));
    }
}
