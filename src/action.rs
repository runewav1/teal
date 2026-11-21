//! Application action execution.
//!
//! This module bridges [`crate::input::binding::Action`] values to the running
//! application. It is intentionally separate from the binding parser so the
//! parser stays data-only and testable.
//!
//! The executor borrows the app's live pieces instead of owning them, so the
//! host can keep its event loop and state layout unchanged. Actions Mina
//! cannot perform yet are logged once per action kind and never panic.
//!
//! # Reload behavior
//!
//! [`Context::execute`] supports `reload_config` live for colors, cursor
//! style, title, backdrop options, font family, font size, and padding. Window
//! style decisions made at creation time still need a restart: enabling or
//! disabling acrylic (the `WS_EX_NOREDIRECTIONBITMAP` style is fixed when the
//! window is created), window decorations, window theme, save state, and any
//! startup-only size defaults.

use std::collections::HashSet;
use std::process::Command;

use winit::event_loop::ActiveEventLoop;
use winit::window::{Fullscreen, Window};

use crate::config::Config;
use crate::input::binding::Action;
use crate::input::paste;
use crate::input::{clipboard, winit_bridge};
use crate::renderer::{BackdropOptions, Renderer, RendererConfig};
use crate::session::Session;
use crate::terminal::modes::Mode;

/// The live state an action may touch.
pub struct Context<'a> {
    /// The configuration currently in effect.
    pub config: &'a mut Config,

    /// The window, if it has been created.
    pub window: Option<&'a Window>,

    /// The renderer, if it has been created.
    pub renderer: Option<&'a mut Renderer>,

    /// The terminal session, if it has been created.
    pub session: Option<&'a mut Session>,

    /// Used by quit and close actions.
    pub event_loop: &'a ActiveEventLoop,

    /// Action kinds already reported as unsupported, for log-once behavior.
    pub reported_unsupported: &'a mut HashSet<&'static str>,

    /// Set when the action requested a clipboard paste.
    pub pasted: bool,
}

impl Context<'_> {
    /// Whether an action can run in the current state.
    ///
    /// This backs the binding `performable` flag: a binding marked performable
    /// only consumes the key when its action can actually do something.
    pub fn performable(&self, action: &Action) -> bool {
        match action {
            Action::Ignore
            | Action::Unbind
            | Action::Csi(_)
            | Action::Esc(_)
            | Action::Text(_)
            | Action::CursorKey(_) => self.session.is_some(),

            Action::CopyToClipboard(_) => self
                .session
                .as_ref()
                .is_some_and(|session| session.has_selection()),
            Action::CopyTitleToClipboard => self.session.is_some(),
            Action::PasteFromClipboard | Action::PasteFromSelection => self.session.is_some(),

            Action::IncreaseFontSize(_)
            | Action::DecreaseFontSize(_)
            | Action::ResetFontSize
            | Action::SetFontSize(_) => {
                self.renderer.is_some() && self.session.is_some() && self.window.is_some()
            }

            Action::Reset
            | Action::ClearScreen
            | Action::SelectAll
            | Action::ScrollToTop
            | Action::ScrollToBottom
            | Action::ScrollToRow(_)
            | Action::ScrollPageUp
            | Action::ScrollPageDown
            | Action::ScrollPageFractional(_)
            | Action::ScrollPageLines(_) => self.session.is_some(),

            Action::OpenConfig(_)
            | Action::ReloadConfig
            | Action::Quit
            | Action::CloseSurface
            | Action::CloseWindow
            | Action::CloseAllWindows
            | Action::ToggleFullscreen
            | Action::ToggleMaximize
            | Action::SetWindowTitle(_) => true,

            _ => false,
        }
    }

    /// Execute one action.
    pub fn execute(&mut self, action: &Action) {
        match action {
            Action::Ignore | Action::Unbind => {}

            Action::Csi(value) => {
                let mut bytes = Vec::with_capacity(value.len() + 2);
                bytes.extend_from_slice(b"\x1b[");
                bytes.extend_from_slice(value.as_bytes());
                self.write_input(&bytes);
            }
            Action::Esc(value) => {
                let mut bytes = Vec::with_capacity(value.len() + 1);
                bytes.push(0x1b);
                bytes.extend_from_slice(value.as_bytes());
                self.write_input(&bytes);
            }
            Action::Text(value) => self.write_input(value.as_bytes()),
            Action::CursorKey(value) => {
                let application = self
                    .session
                    .as_ref()
                    .is_some_and(|session| session.terminal().modes.get(Mode::CursorKeys));
                let sequence = if application {
                    &value.application
                } else {
                    &value.normal
                };
                self.write_input(sequence.as_bytes());
            }

            Action::Reset => {
                if let Some(session) = self.session.as_deref_mut() {
                    session.reset();
                }
                self.request_redraw();
            }
            Action::ClearScreen => {
                if let Some(session) = self.session.as_deref_mut() {
                    session.clear_screen();
                }
                self.request_redraw();
            }
            Action::SelectAll => {
                if let Some(session) = self.session.as_deref_mut() {
                    session.select_all();
                }
                self.request_redraw();
            }

            Action::CopyToClipboard(_mode) => self.copy_selection(),
            Action::CopyTitleToClipboard => self.copy_title(),
            Action::PasteFromClipboard | Action::PasteFromSelection => {
                if self.paste_clipboard() {
                    self.pasted = true;
                }
            }

            Action::IncreaseFontSize(delta) => {
                if let Some(size) = self.renderer.as_ref().map(|renderer| renderer.font_size()) {
                    self.set_font_size(size + delta.get());
                }
            }
            Action::DecreaseFontSize(delta) => {
                if let Some(size) = self.renderer.as_ref().map(|renderer| renderer.font_size()) {
                    self.set_font_size(size - delta.get());
                }
            }
            Action::ResetFontSize => {
                let size = self.config.font.size;
                self.set_font_size(size);
            }
            Action::SetFontSize(size) => self.set_font_size(size.get()),

            Action::ScrollToTop => {
                if let Some(session) = self.session.as_deref_mut() {
                    session.scroll_to_top();
                }
                self.request_redraw();
            }
            Action::ScrollToBottom => {
                if let Some(session) = self.session.as_deref_mut() {
                    session.scroll_to_bottom();
                }
                self.request_redraw();
            }
            Action::ScrollToRow(row) => {
                if let Some(session) = self.session.as_deref_mut() {
                    session.scroll_to_row(*row);
                }
                self.request_redraw();
            }
            Action::ScrollPageUp => self.scroll_lines(-1.0),
            Action::ScrollPageDown => self.scroll_lines(1.0),
            Action::ScrollPageFractional(pages) => {
                self.scroll_lines(pages.get());
            }
            Action::ScrollPageLines(lines) => {
                if let Some(session) = self.session.as_deref_mut() {
                    session.scroll_viewport(isize::from(*lines));
                }
                self.request_redraw();
            }

            Action::OpenConfig(_mode) => self.open_config(),
            Action::ReloadConfig => self.reload_config(),

            Action::SetWindowTitle(title) => {
                if let Some(window) = self.window {
                    window.set_title(title);
                }
            }
            Action::ToggleFullscreen => {
                if let Some(window) = self.window {
                    let fullscreen = window.fullscreen().is_some();
                    window.set_fullscreen(if fullscreen {
                        None
                    } else {
                        Some(Fullscreen::Borderless(None))
                    });
                }
            }
            Action::ToggleMaximize => {
                if let Some(window) = self.window {
                    window.set_maximized(!window.is_maximized());
                }
            }

            Action::Quit | Action::CloseSurface | Action::CloseWindow | Action::CloseAllWindows => {
                self.event_loop.exit()
            }

            _ => self.unsupported(action),
        }
    }

    /// Scroll a fraction of one page (positive values scroll toward newer
    /// output).
    fn scroll_lines(&mut self, pages: f32) {
        let Some(session) = self.session.as_deref_mut() else {
            return;
        };
        let rows = f32::from(session.grid_size().1);
        if !pages.is_finite() {
            return;
        }
        let delta = (rows * pages).round() as isize;
        session.scroll_viewport(delta);
        self.request_redraw();
    }

    fn set_font_size(&mut self, size: f32) {
        let (Some(renderer), Some(window), Some(session)) = (
            self.renderer.as_deref_mut(),
            self.window,
            self.session.as_deref_mut(),
        ) else {
            return;
        };
        if let Err(err) = renderer.set_font_size(size) {
            eprintln!("mina: font size change failed: {err:#}");
            return;
        }
        let (cell_width, cell_height) = renderer.cell_size();
        if let Err(err) = session.set_cell_size(cell_width, cell_height) {
            eprintln!("mina: cell size update failed: {err:#}");
        }
        let surface = window.inner_size();
        let (cols, rows) = renderer.grid_size(surface.width, surface.height);
        if let Err(err) = session.resize(cols, rows) {
            eprintln!("mina: terminal resize failed: {err:#}");
        }
        window.request_redraw();
    }

    /// Re-read the configuration and apply everything that can change live.
    fn reload_config(&mut self) {
        self.config.reload();
        for diagnostic in self.config.diagnostics() {
            eprintln!("mina: config: {diagnostic}");
        }

        if let Some(session) = self.session.as_deref_mut() {
            session.apply_config(self.config);
        }
        if let Some(window) = self.window {
            window.set_title(self.config.window.title.as_deref().unwrap_or("Mina"));
        }
        if let Some(renderer) = self.renderer.as_deref_mut() {
            let backdrop = BackdropOptions::from_config(self.config);
            if let Err(err) = renderer.set_backdrop(backdrop) {
                eprintln!("mina: backdrop reload failed: {err:#}");
            }
            let config = RendererConfig::from_config(self.config);
            if let Err(err) = renderer.apply_config(config) {
                eprintln!("mina: renderer reload failed: {err:#}");
            }
        }

        // Recompute the grid after a possible font or padding change.
        if let (Some(renderer), Some(session), Some(window)) = (
            self.renderer.as_deref_mut(),
            self.session.as_deref_mut(),
            self.window,
        ) {
            let (cell_width, cell_height) = renderer.cell_size();
            if let Err(err) = session.set_cell_size(cell_width, cell_height) {
                eprintln!("mina: cell size update failed: {err:#}");
            }
            let surface = window.inner_size();
            let (cols, rows) = renderer.grid_size(surface.width, surface.height);
            if let Err(err) = session.resize(cols, rows) {
                eprintln!("mina: terminal resize failed: {err:#}");
            }
            window.request_redraw();
        } else {
            self.request_redraw();
        }
    }

    fn open_config(&mut self) {
        let Some(path) = crate::config::file::default_path() else {
            eprintln!("mina: cannot locate the configuration file");
            return;
        };
        eprintln!("mina: opening configuration {}", path.display());

        // No new dependencies: use the platform's default opener. On Windows
        // `start` is a cmd builtin, so it must run through cmd.
        let result = if cfg!(windows) {
            Command::new("cmd")
                .arg("/C")
                .arg("start")
                .arg("")
                .arg(&path)
                .spawn()
        } else if cfg!(target_os = "macos") {
            Command::new("open").arg(&path).spawn()
        } else {
            Command::new("xdg-open").arg(&path).spawn()
        };
        if let Err(err) = result {
            eprintln!("mina: failed to open the configuration: {err}");
        }
    }

    fn write_input(&mut self, bytes: &[u8]) {
        let Some(session) = self.session.as_deref_mut() else {
            return;
        };
        if let Err(err) = session.write_input(bytes) {
            eprintln!("mina: action write failed: {err}");
        }
    }

    fn paste_clipboard(&mut self) -> bool {
        let Some(session) = self.session.as_deref_mut() else {
            return false;
        };
        paste_from_clipboard(session, &self.config.terminal)
    }

    fn copy_selection(&mut self) {
        let Some(session) = self.session.as_deref_mut() else {
            return;
        };
        let trim = self.config.terminal.clipboard_trim_trailing_spaces;
        let Some(text) = session.selection_text(trim) else {
            eprintln!("mina: copy_to_clipboard: no selection");
            return;
        };
        if text.is_empty() {
            eprintln!("mina: copy_to_clipboard: the selection is empty");
            return;
        }
        write_clipboard(&text);
        if self.config.terminal.selection_clear_on_copy {
            session.clear_selection();
            self.request_redraw();
        }
    }

    fn copy_title(&mut self) {
        let Some(session) = self.session.as_ref() else {
            return;
        };
        let title = String::from_utf8_lossy(&session.terminal().title).into_owned();
        if title.is_empty() {
            eprintln!("mina: copy_title_to_clipboard: the terminal has no title");
            return;
        }
        write_clipboard(&title);
    }

    fn request_redraw(&self) {
        if let Some(window) = self.window {
            window.request_redraw();
        }
    }

    fn unsupported(&mut self, action: &Action) {
        let name = action.name();
        if self.reported_unsupported.insert(name) {
            eprintln!("mina: action not supported yet: {name}");
        }
    }
}

/// Paste the system clipboard through the terminal's bracketed-paste encoder.
///
/// Returns true when bytes were written. The caller uses this to swallow the
/// press release and auto-repeats.
///
/// `clipboard-paste-protection` refuses a paste that could run commands
/// (Ghostty prompts; Mina has no prompt yet), and `clipboard-paste-bracketed-safe`
/// decides whether bracketed paste mode alone makes multi-line text safe.
pub(crate) fn paste_from_clipboard(
    session: &mut Session,
    config: &crate::config::terminal::TerminalConfig,
) -> bool {
    let text = match clipboard::read_text() {
        Ok(text) => text,
        Err(err) => {
            eprintln!("mina: clipboard read failed: {err}");
            return false;
        }
    };

    let opts = paste::Options::from_terminal(session.terminal());
    let mut data = text.into_bytes();
    let safe = if config.clipboard_paste_bracketed_safe {
        paste::is_safe_with(&data, opts)
    } else {
        paste::is_safe(&data)
    };
    if config.clipboard_paste_protection && !safe {
        eprintln!(
            "mina: refusing an unsafe clipboard paste (it could run commands); set \
             clipboard-paste-protection = false to allow it"
        );
        return false;
    }

    // Paste traffic is not key traffic: encode it directly and never run it
    // through winit_bridge::encode_key.
    let bytes = winit_bridge::encode_paste(&mut data, opts);
    if bytes.is_empty() {
        return false;
    }
    if let Err(err) = session.write_input(&bytes) {
        eprintln!("mina: paste write failed: {err}");
        return false;
    }
    true
}

fn write_clipboard(text: &str) {
    match arboard::Clipboard::new().and_then(|mut clipboard| clipboard.set_text(text)) {
        Ok(()) => {}
        Err(err) => eprintln!("mina: clipboard write failed: {err}"),
    }
}
