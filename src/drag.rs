//! Common lifecycle for a Kitty drag, independent of the desktop backend.

use crate::io_thread::IoWriter;
use crate::terminal::kitty::{
    dnd::Operation,
    dnd_source::{self, Offer},
};
use anyhow::{Context, Result};
use std::sync::{Mutex, Weak, mpsc};

#[cfg(target_os = "linux")]
mod wayland;
#[cfg(windows)]
mod windows;
#[cfg(target_os = "linux")]
mod x11;

/// A windowed Windows process normally has no stderr. Keep errors out of
/// the terminal stream: a remote viewer is a replica of the host's screen.
pub(crate) fn upload_error(error: &anyhow::Error) {
    let message = format!("{error:#}");
    eprintln!("teal: file upload failed: {message}");
    #[cfg(any(windows, target_os = "linux"))]
    {
        use std::sync::atomic::{AtomicBool, Ordering};
        static SHOWING: AtomicBool = AtomicBool::new(false);
        if SHOWING.swap(true, Ordering::Relaxed) {
            return;
        }
        let result = std::thread::Builder::new()
            .name("teal-upload-error".into())
            .spawn(move || {
                #[cfg(windows)]
                {
                    use ::windows::Win32::UI::WindowsAndMessaging::{
                        MB_ICONWARNING, MB_OK, MessageBoxW,
                    };
                    use ::windows::core::{HSTRING, w};
                    // SAFETY: the dialog borrows both strings only for this call.
                    unsafe {
                        MessageBoxW(
                            None,
                            &HSTRING::from(message),
                            w!("Teal: file upload failed"),
                            MB_OK | MB_ICONWARNING,
                        );
                    }
                }
                #[cfg(target_os = "linux")]
                {
                    let _ = std::process::Command::new("notify-send")
                        .args(["--app-name=Teal", "--", "File upload failed", &message])
                        .status();
                }
                SHOWING.store(false, Ordering::Relaxed);
            });
        if result.is_err() {
            SHOWING.store(false, Ordering::Relaxed);
        }
    }
}

#[derive(Default)]
pub(crate) struct Desktop {
    #[cfg(target_os = "linux")]
    wayland: Option<wayland::Desktop>,
}

impl Desktop {
    pub fn pump(&mut self) {
        #[cfg(target_os = "linux")]
        if let Some(desktop) = &mut self.wayland {
            desktop.pump();
        }
    }

    pub fn attach(&mut self, _window: &winit::window::Window) {
        #[cfg(target_os = "linux")]
        {
            self.wayland = wayland::Desktop::connect(_window).unwrap_or_else(|err| {
                eprintln!("teal: Wayland drag source unavailable: {err:#}");
                None
            });
        }
    }

    pub fn run(&mut self, window: &winit::window::Window, offer: &Offer) -> Result<Outcome> {
        #[cfg(windows)]
        return windows::run(window, offer);
        #[cfg(target_os = "linux")]
        return match &mut self.wayland {
            Some(desktop) => desktop.run(offer),
            None => x11::run(window, offer),
        };
        #[cfg(not(any(windows, target_os = "linux")))]
        anyhow::bail!("native drag source unavailable on this desktop")
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Outcome {
    #[default]
    Cancelled,
    // XDND before v5 confirms completion without identifying the action.
    Dropped {
        operation: Operation,
        index: usize,
    },
}

impl Outcome {
    pub(crate) fn confirmed(operation: Operation, index: usize) -> Self {
        match operation {
            Operation::None => Self::Cancelled,
            _ => Self::Dropped { operation, index },
        }
    }
}

#[derive(Debug)]
pub struct Request {
    pub(crate) id: u32,
    pub(crate) writer: IoWriter,
    pub(crate) offer: mpsc::Receiver<Offer>,
    pub(crate) pty: Weak<Mutex<crate::termio::Termio>>,
    pub(crate) viewer: Option<crate::session::Viewer>,
}

impl Request {
    pub(crate) fn active(&self) -> bool {
        self.viewer.as_ref().is_none_or(|viewer| {
            self.pty
                .upgrade()
                .is_some_and(|pty| crate::termio::lock(&pty).has_viewer(viewer))
        })
    }

    pub(crate) fn wait(&self) -> Result<Offer> {
        let result = self.offer.recv_timeout(dnd_source::TIMEOUT);
        if matches!(result, Err(mpsc::RecvTimeoutError::Timeout))
            && let Some(pty) = self.pty.upgrade()
            && let Some(bytes) = crate::termio::lock(&pty)
                .terminal_mut()
                .drag_source
                .expire()
        {
            let _ = self.writer.write_raw(&bytes);
        }
        result.context("drag offer withdrawn or timed out")
    }

    pub(crate) fn finish(&self, outcome: Outcome) {
        let drop = match outcome {
            Outcome::Cancelled => None,
            Outcome::Dropped { operation, index } => Some((operation, index)),
        };
        let _ = self.writer.write_raw(&dnd_source::finish(self.id, drop));
    }
}

pub(crate) struct Prepared {
    pub offer: Offer,
    pub staged: Option<crate::attachment::files::Staged>,
    pub done: mpsc::Sender<Outcome>,
}

pub(crate) type Publish =
    Box<dyn FnOnce(Offer, Option<crate::attachment::files::Staged>) -> Outcome + Send>;

pub(crate) fn paths(data: &[u8]) -> Result<Vec<std::path::PathBuf>> {
    let mut paths = Vec::new();
    for line in std::str::from_utf8(data)?
        .lines()
        .filter(|s| !s.is_empty() && !s.starts_with('#'))
    {
        let uri = line
            .strip_prefix("file://")
            .context("expected a file URI")?;
        anyhow::ensure!(
            uri.starts_with('/') || uri.starts_with("localhost/"),
            "nonlocal file URI"
        );
        let path = crate::terminal::pwd::path_from_report_str(line).context("invalid file URI")?;
        anyhow::ensure!(
            path.is_absolute()
                && !uri.starts_with("//")
                && !path.as_os_str().as_encoded_bytes().contains(&0),
            "invalid file path"
        );
        #[cfg(windows)]
        anyhow::ensure!(
            matches!(path.components().next(), Some(std::path::Component::Prefix(p)) if matches!(p.kind(), std::path::Prefix::Disk(_))),
            "expected local drive"
        );
        paths.push(path);
    }
    anyhow::ensure!(!paths.is_empty(), "empty file list");
    Ok(paths)
}
