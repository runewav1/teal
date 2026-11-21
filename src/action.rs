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

use winit::event_loop::{ActiveEventLoop, EventLoopProxy};
use winit::window::{Fullscreen, Window};

use crate::config::Config;
use crate::config::window::WindowNewTabPosition;
use crate::input::binding::Action;
use crate::input::paste;
use crate::input::{clipboard, winit_bridge};
use crate::renderer::{BackdropOptions, Renderer, RendererConfig, SurfaceRect};
use crate::session::{Session, SessionEvent};
use crate::terminal::modes::Mode;
use crate::workspace::{self, CloseResult, RectPx, Workspace};

/// The live state an action may touch.
pub struct Context<'a> {
    /// The configuration currently in effect.
    pub config: &'a mut Config,

    /// The window, if it has been created.
    pub window: Option<&'a Window>,

    /// The renderer, if it has been created.
    pub renderer: Option<&'a mut Renderer>,

    /// The window workspace (tabs, splits, floats).
    pub workspace: Option<&'a mut Workspace>,

    /// Used to spawn additional pane sessions.
    pub proxy: &'a EventLoopProxy<SessionEvent>,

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
            | Action::CursorKey(_) => self.workspace.is_some(),

            Action::CopyToClipboard(_) => self
                .workspace
                .as_ref()
                .is_some_and(|workspace| workspace.focused().has_selection()),
            Action::CopyTitleToClipboard => self.workspace.is_some(),
            Action::PasteFromClipboard | Action::PasteFromSelection => self.workspace.is_some(),

            Action::IncreaseFontSize(_)
            | Action::DecreaseFontSize(_)
            | Action::ResetFontSize
            | Action::SetFontSize(_) => {
                self.renderer.is_some() && self.workspace.is_some() && self.window.is_some()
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
            | Action::ScrollPageLines(_) => self.workspace.is_some(),

            Action::NewSplit(_)
            | Action::GotoSplit(_)
            | Action::ToggleSplitZoom
            | Action::ResizeSplit(_)
            | Action::EqualizeSplits
            | Action::ToggleFloat
            | Action::NewFloatingPane
            | Action::ToggleFloatFollow
            | Action::NewTab
            | Action::PreviousTab
            | Action::NextTab
            | Action::LastTab
            | Action::GotoTab(_)
            | Action::MoveTab(_)
            | Action::CloseTab(_)
            | Action::CloseSurface => self.workspace.is_some(),

            Action::OpenConfig(_)
            | Action::ReloadConfig
            | Action::Quit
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
                let application = self.workspace.as_ref().is_some_and(|workspace| {
                    workspace.focused().terminal().modes.get(Mode::CursorKeys)
                });
                let sequence = if application {
                    &value.application
                } else {
                    &value.normal
                };
                self.write_input(sequence.as_bytes());
            }

            Action::Reset => {
                if let Some(workspace) = self.workspace.as_deref_mut() {
                    workspace.focused_mut().reset();
                }
                self.request_redraw();
            }
            Action::ClearScreen => {
                if let Some(workspace) = self.workspace.as_deref_mut() {
                    workspace.focused_mut().clear_screen();
                }
                self.request_redraw();
            }
            Action::SelectAll => {
                if let Some(workspace) = self.workspace.as_deref_mut() {
                    workspace.focused_mut().select_all();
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
                if let Some(workspace) = self.workspace.as_deref_mut() {
                    workspace.focused_mut().scroll_to_top();
                }
                self.request_redraw();
            }
            Action::ScrollToBottom => {
                if let Some(workspace) = self.workspace.as_deref_mut() {
                    workspace.focused_mut().scroll_to_bottom();
                }
                self.request_redraw();
            }
            Action::ScrollToRow(row) => {
                if let Some(workspace) = self.workspace.as_deref_mut() {
                    workspace.focused_mut().scroll_to_row(*row);
                }
                self.request_redraw();
            }
            Action::ScrollPageUp => self.scroll_lines(-1.0),
            Action::ScrollPageDown => self.scroll_lines(1.0),
            Action::ScrollPageFractional(pages) => {
                self.scroll_lines(pages.get());
            }
            Action::ScrollPageLines(lines) => {
                if let Some(workspace) = self.workspace.as_deref_mut() {
                    workspace.focused_mut().scroll_viewport(isize::from(*lines));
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

            Action::NewSplit(direction) => {
                if std::env::var_os("MINA_KEY_DEBUG").is_some() {
                    eprintln!(
                        "mina: new_split {direction:?} workspace={}",
                        self.workspace.is_some()
                    );
                }
                let Some(session) = self.spawn_session_like_focused() else {
                    return;
                };
                if let Some(workspace) = self.workspace.as_deref_mut() {
                    let result = workspace.new_split(*direction, session);
                    if std::env::var_os("MINA_KEY_DEBUG").is_some() {
                        eprintln!("mina: new_split result={result:?}");
                    }
                }
                self.apply_layout();
                self.request_redraw();
            }
            Action::GotoSplit(direction) => {
                if let Some(workspace) = self.workspace.as_deref_mut() {
                    let _ = workspace.goto_split(*direction);
                }
                self.request_redraw();
            }
            Action::ToggleSplitZoom => {
                if let Some(workspace) = self.workspace.as_deref_mut() {
                    let _ = workspace.toggle_split_zoom();
                }
                self.apply_layout();
                self.request_redraw();
            }
            Action::ResizeSplit(param) => {
                if let Some(workspace) = self.workspace.as_deref_mut() {
                    let _ = workspace.resize_split(*param);
                }
                self.apply_layout();
                self.request_redraw();
            }
            Action::EqualizeSplits => {
                if let Some(workspace) = self.workspace.as_deref_mut() {
                    let _ = workspace.equalize_splits();
                }
                self.apply_layout();
                self.request_redraw();
            }
            Action::ToggleFloat => {
                if let Some(workspace) = self.workspace.as_deref_mut() {
                    let _ = workspace.toggle_float();
                }
                self.apply_layout();
                self.request_redraw();
            }
            Action::NewFloatingPane => {
                let Some(session) = self.spawn_session_like_focused() else {
                    return;
                };
                if let Some(workspace) = self.workspace.as_deref_mut() {
                    let _ = workspace.new_floating_pane(session);
                }
                self.apply_layout();
                self.request_redraw();
            }
            Action::ToggleFloatFollow => {
                if let Some(workspace) = self.workspace.as_deref_mut() {
                    let _ = workspace.toggle_float_follow();
                }
                self.apply_layout();
                self.request_redraw();
            }

            Action::NewTab => {
                let Some(session) = self.spawn_session_like_focused() else {
                    return;
                };
                let after_current =
                    self.config.window.new_tab_position == WindowNewTabPosition::Current;
                if let Some(workspace) = self.workspace.as_deref_mut() {
                    let _ = workspace.new_tab(session, after_current);
                }
                self.apply_layout();
                self.request_redraw();
            }
            Action::PreviousTab => {
                if let Some(workspace) = self.workspace.as_deref_mut() {
                    let _ = workspace.previous_tab();
                }
                self.apply_layout();
                self.request_redraw();
            }
            Action::NextTab => {
                if let Some(workspace) = self.workspace.as_deref_mut() {
                    let _ = workspace.next_tab();
                }
                self.apply_layout();
                self.request_redraw();
            }
            Action::LastTab => {
                if let Some(workspace) = self.workspace.as_deref_mut() {
                    let _ = workspace.goto_tab(0);
                }
                self.apply_layout();
                self.request_redraw();
            }
            Action::GotoTab(n) => {
                if let Some(workspace) = self.workspace.as_deref_mut() {
                    let _ = workspace.goto_tab(*n);
                }
                self.apply_layout();
                self.request_redraw();
            }
            Action::MoveTab(delta) => {
                if let Some(workspace) = self.workspace.as_deref_mut() {
                    let _ = workspace.move_tab(*delta);
                }
                self.request_redraw();
            }

            Action::CloseSurface => self.close_surface(),
            Action::CloseTab(mode) => {
                let result = self
                    .workspace
                    .as_deref_mut()
                    .map(|workspace| workspace.close_tab(*mode))
                    .unwrap_or(CloseResult::Unchanged);
                match result {
                    CloseResult::Empty => self.event_loop.exit(),
                    CloseResult::Closed => {
                        self.apply_layout();
                        self.request_redraw();
                    }
                    CloseResult::Unchanged => {}
                }
            }

            Action::Quit | Action::CloseWindow | Action::CloseAllWindows => self.event_loop.exit(),

            _ => self.unsupported(action),
        }
    }

    fn close_surface(&mut self) {
        let result = self
            .workspace
            .as_deref_mut()
            .map(Workspace::close_surface)
            .unwrap_or(CloseResult::Unchanged);
        match result {
            CloseResult::Empty => self.event_loop.exit(),
            CloseResult::Closed => {
                self.apply_layout();
                self.request_redraw();
            }
            CloseResult::Unchanged => {}
        }
    }

    /// Spawn a session sized like the focused pane (or a default grid).
    fn spawn_session_like_focused(&self) -> Option<Session> {
        let (cols, rows, cell_width, cell_height) =
            match (self.workspace.as_ref(), self.renderer.as_ref()) {
                (Some(workspace), Some(renderer)) => {
                    let (cols, rows) = workspace.focused().grid_size();
                    let (cell_width, cell_height) = renderer.cell_size();
                    (cols.max(1), rows.max(1), cell_width, cell_height)
                }
                (_, Some(renderer)) => {
                    let (cell_width, cell_height) = renderer.cell_size();
                    (80, 24, cell_width, cell_height)
                }
                _ => return None,
            };
        match Session::spawn_with_config(
            cols,
            rows,
            cell_width,
            cell_height,
            self.proxy.clone(),
            self.config,
        ) {
            Ok(session) => Some(session),
            Err(err) => {
                eprintln!("mina: failed to spawn pane: {err:#}");
                None
            }
        }
    }

    /// Resize every visible pane to match the current window layout.
    pub fn apply_layout(&mut self) {
        let (Some(workspace), Some(renderer), Some(window)) = (
            self.workspace.as_deref_mut(),
            self.renderer.as_deref(),
            self.window,
        ) else {
            return;
        };
        apply_workspace_layout(workspace, renderer, window, self.config);
    }

    /// Scroll a fraction of one page (positive values scroll toward newer
    /// output).
    fn scroll_lines(&mut self, pages: f32) {
        let Some(workspace) = self.workspace.as_deref_mut() else {
            return;
        };
        let rows = f32::from(workspace.focused().grid_size().1);
        if !pages.is_finite() {
            return;
        }
        let delta = (rows * pages).round() as isize;
        workspace.focused_mut().scroll_viewport(delta);
        self.request_redraw();
    }

    fn set_font_size(&mut self, size: f32) {
        {
            let (Some(renderer), Some(workspace)) =
                (self.renderer.as_deref_mut(), self.workspace.as_deref_mut())
            else {
                return;
            };
            if let Err(err) = renderer.set_font_size(size) {
                eprintln!("mina: font size change failed: {err:#}");
                return;
            }
            let (cell_width, cell_height) = renderer.cell_size();
            for (_, session) in workspace.sessions_mut() {
                if let Err(err) = session.set_cell_size(cell_width, cell_height) {
                    eprintln!("mina: cell size update failed: {err:#}");
                }
            }
        }
        self.apply_layout();
        self.request_redraw();
    }

    /// Re-read the configuration and apply everything that can change live.
    fn reload_config(&mut self) {
        self.config.reload();
        for diagnostic in self.config.diagnostics() {
            eprintln!("mina: config: {diagnostic}");
        }

        if let Some(workspace) = self.workspace.as_deref_mut() {
            for (_, session) in workspace.sessions_mut() {
                session.apply_config(self.config);
            }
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

        self.apply_layout();
        self.request_redraw();
    }

    fn open_config(&mut self) {
        let Some(path) = crate::config::file::default_path() else {
            eprintln!("mina: cannot locate the configuration file");
            return;
        };
        eprintln!("mina: opening configuration {}", path.display());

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
        let Some(workspace) = self.workspace.as_deref_mut() else {
            return;
        };
        if let Err(err) = workspace.focused_mut().write_input(bytes) {
            eprintln!("mina: action write failed: {err}");
        }
    }

    fn paste_clipboard(&mut self) -> bool {
        let Some(workspace) = self.workspace.as_deref_mut() else {
            return false;
        };
        paste_from_clipboard(workspace.focused_mut(), &self.config.terminal)
    }

    fn copy_selection(&mut self) {
        let Some(workspace) = self.workspace.as_deref_mut() else {
            return;
        };
        let trim = self.config.terminal.clipboard_trim_trailing_spaces;
        let Some(text) = workspace.focused_mut().selection_text(trim) else {
            eprintln!("mina: copy_to_clipboard: no selection");
            return;
        };
        if text.is_empty() {
            eprintln!("mina: copy_to_clipboard: the selection is empty");
            return;
        }
        write_clipboard(&text);
        if self.config.terminal.selection_clear_on_copy {
            workspace.focused_mut().clear_selection();
            self.request_redraw();
        }
    }

    fn copy_title(&mut self) {
        let Some(workspace) = self.workspace.as_ref() else {
            return;
        };
        let title = String::from_utf8_lossy(&workspace.focused().terminal().title).into_owned();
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

/// Resize every visible pane to match the current window layout.
pub(crate) fn apply_workspace_layout(
    workspace: &mut Workspace,
    renderer: &Renderer,
    window: &Window,
    config: &Config,
) {
    let size = window.inner_size();
    if size.width == 0 || size.height == 0 {
        return;
    }
    let show_bar = workspace::show_tab_bar(config.window.show_tab_bar, workspace.tab_count());
    let layout = workspace.layout(
        RectPx {
            x: 0,
            y: 0,
            width: size.width,
            height: size.height,
        },
        show_bar,
    );
    let (cell_width, cell_height) = renderer.cell_size();
    for pane in &layout.panes {
        let surface = SurfaceRect {
            x: pane.rect.x,
            y: pane.rect.y,
            width: pane.rect.width,
            height: pane.rect.height,
        };
        let (cols, rows) = renderer.grid_size_in(surface);
        if let Some(session) = workspace.session_mut(pane.id) {
            if let Err(err) = session.set_cell_size(cell_width, cell_height) {
                eprintln!("mina: cell size update failed: {err:#}");
            }
            if let Err(err) = session.resize(cols, rows) {
                eprintln!("mina: terminal resize failed: {err:#}");
            }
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
