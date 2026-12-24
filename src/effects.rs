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
use crate::terminal::clipboard::{self, ReadResult, ReadSuccess, WriteResult, WriteSuccess};
use crate::terminal::kitty::clipboard_grants::OTP_LEN;
use crate::terminal::stream_terminal::{Handler, ResizeWindow};

struct PasteOffer {
    token: [u8; OTP_LEN],
    clipboard: system_clipboard::PasteOffer,
}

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

impl HostEvent {
    /// A stalled window must not accumulate a record per control sequence.
    /// Keep the latest resize and hold state, and signal a burst of bells
    /// or title changes once per drain.
    pub(crate) fn enqueue(self, pending: &mut Vec<Self>) {
        if let Some(previous) = pending
            .iter_mut()
            .find(|event| std::mem::discriminant(*event) == std::mem::discriminant(&self))
        {
            *previous = self;
        } else {
            pending.push(self);
        }
    }
}

/// Per-session state reachable from the effect callbacks.
struct SessionHost {
    enquiry: Vec<u8>,
    clipboard_read: ClipboardAccess,
    clipboard_write: ClipboardAccess,
    paste_offer: Option<PasteOffer>,
    events: Vec<HostEvent>,
}

/// Install the effect callbacks and configuration on `handler`.
pub fn install(handler: &mut Handler, config: &Config) {
    handler.host = Some(Box::new(SessionHost {
        enquiry: Vec::new(),
        clipboard_read: ClipboardAccess::Deny,
        clipboard_write: ClipboardAccess::Deny,
        paste_offer: None,
        events: Vec::new(),
    }));
    handler.effects.bell = Some(on_bell);
    handler.effects.title_changed = Some(on_title_changed);
    install_render_hold(handler);
    handler.effects.enquiry = Some(on_enquiry);
    handler.effects.clipboard_read = Some(on_clipboard_read);
    handler.effects.clipboard_write = Some(on_clipboard_write);
    handler.effects.clipboard_write_allowed = Some(clipboard_write_allowed);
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

/// Whether any host effects are waiting to be drained.
pub fn has_events(handler: &Handler) -> bool {
    handler
        .host
        .as_ref()
        .and_then(|host| host.downcast_ref::<SessionHost>())
        .is_some_and(|host| !host.events.is_empty())
}

fn host_mut(handler: &mut Handler) -> Option<&mut SessionHost> {
    handler.host.as_mut()?.downcast_mut::<SessionHost>()
}

pub(crate) fn remember_paste(
    handler: &mut Handler,
    token: [u8; OTP_LEN],
    clipboard: system_clipboard::PasteOffer,
) {
    if let Some(host) = host_mut(handler) {
        host.paste_offer = Some(PasteOffer { token, clipboard });
    }
}

fn push(handler: &mut Handler, event: HostEvent) {
    if let Some(host) = host_mut(handler) {
        event.enqueue(&mut host.events);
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
            paste_offer: None,
            events: Vec::new(),
        }));
    }
    handler.effects.render_hold = Some(on_render_hold);
}

/// Effects that belong to the viewer rather than the PTY owner.
pub(crate) fn install_viewer(handler: &mut Handler) {
    install_render_hold(handler);
    handler.effects.bell = Some(on_bell);
    handler.effects.title_changed = Some(on_title_changed);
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

/// Whether OSC 52 writes are currently permitted.
///
/// XTGETTCAP uses this to decide whether to advertise `Ms`. It shares
/// [`permitted`] with the write callback so the policy has one authority.
fn clipboard_write_allowed(handler: &Handler) -> bool {
    permitted(handler, |host| host.clipboard_write, false)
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
    let wanted = [
        request
            .mimes
            .iter()
            .any(|mime| clipboard::is_text_mime(mime)),
        request.mimes.contains(&system_clipboard::URI_LIST),
        request.mimes.contains(&system_clipboard::PNG),
    ];
    // A stale paste token never authorizes a read from a new clipboard.
    if let Some(password) = request.grant_password
        && let Some(host) = host_mut(handler)
        && host
            .paste_offer
            .as_ref()
            .is_some_and(|offer| offer.token == password.as_bytes())
        && let Some(offer) = host.paste_offer.take()
    {
        let formats = offer.clipboard.formats;
        match offer.clipboard.read(wanted) {
            Ok(Some(data)) => reply_clipboard(request, &data, formats),
            Ok(None) => request.reply(ReadResult::Denied),
            Err(err) => clipboard_error(request, &err),
        }
        return;
    }

    let allowed = permitted(handler, |host| host.clipboard_read, false);
    if !request.mimes.is_empty() && !allowed {
        request.reply(ReadResult::Denied);
        return;
    }

    let formats = if request.list {
        match system_clipboard::inventory(allowed) {
            Ok(formats) => formats,
            Err(err) => return clipboard_error(request, &err),
        }
    } else {
        [false; 3]
    };
    match system_clipboard::PasteData::read(wanted) {
        Ok(data) => reply_clipboard(request, &data, formats),
        Err(err) => clipboard_error(request, &err),
    }
}

fn clipboard_error(request: clipboard::Read<'_>, error: &anyhow::Error) {
    eprintln!("teal: clipboard read failed: {error}");
    request.reply(ReadResult::IoError);
}

fn reply_clipboard(
    request: clipboard::Read<'_>,
    data: &system_clipboard::PasteData,
    formats: system_clipboard::Formats,
) {
    let available: Vec<_> = system_clipboard::mimes(formats)
        .filter(|_| request.list)
        .collect();
    let contents: Vec<_> = request
        .mimes
        .iter()
        .copied()
        .filter_map(|mime| data.representation(mime))
        .collect();
    request.reply(ReadResult::Success(ReadSuccess {
        contents: &contents,
        available: &available,
        remember: false,
    }));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::terminal::{Options, Terminal};

    #[test]
    fn stalled_host_keeps_only_latest_effects() {
        use HostEvent::*;
        let mut pending = Vec::new();
        for columns in 1..=10_000 {
            Bell.enqueue(&mut pending);
            TitleChanged.enqueue(&mut pending);
            RenderHold(columns % 2 == 0).enqueue(&mut pending);
            ResizeWindow { columns, rows: 24 }.enqueue(&mut pending);
        }
        assert_eq!(
            pending,
            [
                Bell,
                TitleChanged,
                RenderHold(true),
                ResizeWindow {
                    columns: 10_000,
                    rows: 24
                }
            ]
        );
    }

    #[test]
    fn clipboard_policy_defaults_to_write_only_and_honors_config() {
        let mut terminal = Terminal::init(Options::default()).unwrap();
        // SAFETY: `terminal` lives until the handler is dropped below.
        let mut handler = unsafe { terminal.vt_handler() };
        let mut config = Config::default();
        install(&mut handler, &config);
        assert!(permitted(&handler, |host| host.clipboard_write, false));
        assert!(clipboard_write_allowed(&handler));
        assert!(!permitted(&handler, |host| host.clipboard_read, false));

        config.terminal.clipboard_read = ClipboardAccess::Allow;
        config.terminal.clipboard_write = ClipboardAccess::Ask;
        apply_config(&mut handler, &config);
        assert!(permitted(&handler, |host| host.clipboard_read, false));
        assert!(!permitted(&handler, |host| host.clipboard_write, false));
        assert!(!clipboard_write_allowed(&handler));
    }

    #[cfg(windows)]
    #[test]
    fn stale_paste_offer_denies_the_read_even_when_clipboard_reads_are_allowed() {
        let mut terminal = Terminal::init(Options::default()).unwrap();
        // SAFETY: `terminal` lives until the handler is dropped below.
        let mut handler = unsafe { terminal.vt_handler() };
        let mut config = Config::default();
        config.terminal.clipboard_read = ClipboardAccess::Allow;
        install(&mut handler, &config);
        let token = [b'a'; OTP_LEN];
        remember_paste(
            &mut handler,
            token,
            system_clipboard::PasteOffer::stale_for_test(),
        );
        let mut denied = false;
        on_clipboard_read(
            &mut handler,
            clipboard::Read {
                location: clipboard::Location::Standard,
                mimes: &[system_clipboard::PNG],
                list: false,
                name: "test",
                granted: true,
                grant_password: Some(std::str::from_utf8(&token).unwrap()),
                can_remember: false,
                reply_fn: &mut |result| denied = matches!(result, ReadResult::Denied),
            },
        );
        assert!(denied);
    }
}
