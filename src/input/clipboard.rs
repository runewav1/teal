//! System clipboard access for the winit host.
//!
//! This module is host glue rather than a port of an upstream file. `arboard`
//! is the smallest maintained cross-platform clipboard boundary that supports
//! Windows, macOS, and X11 without unsafe code in this crate. The dependency is
//! deliberately limited to text: the image clipboard is not used, so arboard's
//! default image feature is disabled in `Cargo.toml`.
//!
//! # Platform notes
//!
//! - **Windows:** each read opens the clipboard for the duration of the call.
//!   Another process holding the clipboard open makes the read fail with an
//!   error instead of blocking or panicking.
//! - **Linux/X11:** arboard uses X11. This works from an X11 session and from a
//!   Wayland session through XWayland. Native Wayland clipboard access needs
//!   arboard's `wayland-data-control` feature, which is intentionally not
//!   enabled because it adds a Wayland protocol dependency and the rest of the
//!   host does not use Wayland-native APIs. Pure Wayland sessions therefore
//!   report a clipboard error unless XWayland is available.
//! - **macOS:** arboard reads the general pasteboard.
//!
//! Clipboard errors are returned to the caller. The host logs them and keeps
//! running; a missing or locked clipboard must never terminate the terminal.

/// Read UTF-8 text from the system clipboard.
///
/// Non-text clipboard contents are reported as an arboard error. Callers that
/// paste must still check the returned text with
/// [`crate::input::paste::is_safe_with`] before writing it to the PTY.
pub fn read_text() -> Result<String, arboard::Error> {
    let mut clipboard = arboard::Clipboard::new()?;
    clipboard.get_text()
}

/// Replace the system clipboard with UTF-8 text. An empty string clears it.
pub fn write_text(text: &str) -> Result<(), arboard::Error> {
    let mut clipboard = arboard::Clipboard::new()?;
    if text.is_empty() {
        clipboard.clear()
    } else {
        clipboard.set_text(text)
    }
}

/// Replace the X11 primary selection with UTF-8 text.
#[cfg(all(
    unix,
    not(any(target_os = "macos", target_os = "android", target_os = "emscripten"))
))]
pub fn write_primary_text(text: &str) -> Result<(), arboard::Error> {
    use arboard::{LinuxClipboardKind, SetExtLinux};
    arboard::Clipboard::new()?
        .set()
        .clipboard(LinuxClipboardKind::Primary)
        .text(text)
}
