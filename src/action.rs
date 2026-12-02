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
use std::path::PathBuf;
use std::process::Command;

use winit::dpi::PhysicalPosition;
use winit::event_loop::{ActiveEventLoop, EventLoopProxy};
use winit::window::{Fullscreen, Window};

use crate::config::Config;
use crate::config::terminal::CopyOnSelect;
use crate::config::window::WindowNewTabPosition;
use crate::input::binding::{Action, MonitorDirection};
use crate::input::paste;
use crate::input::{clipboard, winit_bridge};
use crate::renderer::{BackdropOptions, Renderer, RendererConfig, SurfaceRect};
use crate::session::{Session, SessionEvent};
use crate::terminal::modes::Mode;
use crate::terminal::pwd;
use crate::workspace::{CloseResult, ContentLayout, RectPx, Workspace};

/// Which inherit-working-directory flag applies when spawning a new surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InheritKind {
    Split,
    Tab,
    #[allow(dead_code)] // used when NewWindow is wired
    Window,
}

fn zoom_limits() -> (f32, f32) {
    #[cfg(debug_assertions)]
    if std::env::var("MINA_WIDE_ZOOM").is_ok_and(|value| value == "1") {
        return (2.0, 128.0);
    }
    (6.0, 32.0)
}

fn relative_font_size(current: f32, delta: f32, (min, max): (f32, f32)) -> Option<f32> {
    if !current.is_finite() || !delta.is_finite() {
        return None;
    }
    let next = (current + delta).clamp(min, max);
    // A custom base size outside the zoom range must not move in the
    // opposite direction when the user pushes farther past the limit.
    ((delta > 0.0 && next > current) || (delta < 0.0 && next < current)).then_some(next)
}

fn zoom_cell_fits(old: (u32, u32), new: (u32, u32), usable: (u32, u32)) -> bool {
    // If a window resize already left a clipped cell, allow shrinking
    // toward a valid size without requiring one gesture to get there.
    new.0 <= usable.0.max(old.0) && new.1 <= usable.1.max(old.1)
}

#[test]
fn relative_zoom_stops_at_limits_and_never_reverses() {
    let limits = (6.0, 32.0);
    assert_eq!(relative_font_size(31.0, 4.0, limits), Some(32.0));
    assert_eq!(relative_font_size(32.0, 1.0, limits), None);
    assert_eq!(relative_font_size(7.0, -4.0, limits), Some(6.0));
    assert_eq!(relative_font_size(6.0, -1.0, limits), None);
    assert_eq!(relative_font_size(50.0, 1.0, limits), None);
    assert_eq!(relative_font_size(12.0, f32::NAN, limits), None);
}

#[test]
fn zoom_does_not_grow_a_cell_past_the_padded_pane() {
    assert!(zoom_cell_fits((10, 20), (12, 24), (12, 24)));
    assert!(!zoom_cell_fits((10, 20), (12, 25), (12, 24)));
    assert!(zoom_cell_fits((12, 25), (11, 24), (10, 20)));
    assert!(!zoom_cell_fits((12, 25), (11, 26), (10, 20)));
}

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
    /// The host applies the final PTY layout after a pane swap transition.
    pub swapped: bool,
    /// Focused font zoom: pane id, old and new physical cell heights.
    pub(crate) zoomed: Option<FontZoom>,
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

            Action::SwapSplit(direction) if Renderer::SUPPORTS_PANE_SWAP => self
                .workspace
                .as_ref()
                .is_some_and(|workspace| workspace.can_swap_split(*direction)),
            Action::LastAccessedTab => self
                .workspace
                .as_ref()
                .is_some_and(|workspace| workspace.last_accessed_tab_index().is_some()),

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
            | Action::MoveWindowToMonitor(_)
            | Action::SetWindowMaximized(_)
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
                    workspace
                        .focused()
                        .with_terminal(|terminal| terminal.modes.get(Mode::CursorKeys))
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
                if let Some(workspace) = self.workspace.as_deref_mut()
                    && workspace.focused_mut().select_all()
                {
                    let config = &self.config.terminal;
                    if config.copy_on_select != CopyOnSelect::None
                        && let Some(text) = workspace
                            .focused_mut()
                            .selection_text(config.clipboard_trim_trailing_spaces)
                    {
                        copy_selected_text(&text, config.copy_on_select);
                    }
                    self.request_redraw();
                }
            }

            Action::CopyToClipboard(_mode) => self.copy_selection(),
            Action::CopyTitleToClipboard => self.copy_title(),
            Action::PasteFromClipboard | Action::PasteFromSelection => {
                if self.paste_clipboard() {
                    self.pasted = true;
                }
            }

            Action::IncreaseFontSize(delta) => {
                self.adjust_font_size(delta.get());
            }
            Action::DecreaseFontSize(delta) => {
                self.adjust_font_size(-delta.get());
            }
            Action::ResetFontSize => self.set_font_size(None),
            Action::SetFontSize(size) => self.set_font_size(Some(size.get())),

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
            Action::SetWindowMaximized(maximized) => {
                if let Some(window) = self.window {
                    window.set_maximized(*maximized);
                }
            }
            Action::MoveWindowToMonitor(direction) => self.move_window_to_monitor(*direction),

            Action::NewSplit(direction) => {
                if std::env::var_os("MINA_KEY_DEBUG").is_some() {
                    eprintln!(
                        "mina: new_split {direction:?} workspace={}",
                        self.workspace.is_some()
                    );
                }
                let Some(session) = self.spawn_session_for(InheritKind::Split) else {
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
                if let (Some(workspace), Some(window)) =
                    (self.workspace.as_deref_mut(), self.window)
                {
                    let size = window.inner_size();
                    workspace.goto_split(
                        *direction,
                        RectPx {
                            width: size.width,
                            height: size.height,
                            ..RectPx::default()
                        },
                    );
                }
                self.request_redraw();
            }
            Action::SwapSplit(direction) if Renderer::SUPPORTS_PANE_SWAP => {
                if self
                    .workspace
                    .as_deref_mut()
                    .is_some_and(|workspace| workspace.swap_split(*direction))
                {
                    self.swapped = true;
                }
            }
            Action::ToggleSplitZoom => {
                if let Some(workspace) = self.workspace.as_deref_mut() {
                    let _ = workspace.toggle_split_zoom();
                }
                self.apply_layout();
                self.request_redraw();
            }
            Action::ResizeSplit(param) => {
                if self
                    .workspace
                    .as_deref_mut()
                    .is_some_and(|workspace| workspace.resize_split(*param))
                {
                    self.apply_layout();
                    self.request_redraw();
                }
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
                let Some(session) = self.spawn_session_for(InheritKind::Split) else {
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
                let Some(session) = self.spawn_session_for(InheritKind::Tab) else {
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
            Action::PreviousTab
            | Action::NextTab
            | Action::LastTab
            | Action::LastAccessedTab
            | Action::GotoTab(_) => {
                if self
                    .workspace
                    .as_deref_mut()
                    .is_some_and(|workspace| match action {
                        Action::PreviousTab => workspace.previous_tab(),
                        Action::NextTab => workspace.next_tab(),
                        Action::LastTab => workspace.goto_tab(0),
                        Action::LastAccessedTab => workspace.last_accessed_tab(),
                        Action::GotoTab(n) => workspace.goto_tab(*n),
                        _ => unreachable!(),
                    })
                {
                    self.apply_layout();
                    self.request_redraw();
                }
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

    /// Move the window one monitor to the left or right in the monitor list.
    ///
    /// The offset inside the source monitor is preserved and clamped to the
    /// destination work area, and a maximized window is re-maximized there,
    /// matching Partty's `window_move_next_monitor` behavior.
    fn move_window_to_monitor(&self, direction: MonitorDirection) {
        let Some(window) = self.window else {
            return;
        };
        let monitors: Vec<_> = window.available_monitors().collect();
        if monitors.len() < 2 {
            return;
        }
        let Some(current) = window.current_monitor() else {
            return;
        };
        let Some(index) = monitors.iter().position(|monitor| {
            monitor.position() == current.position() && monitor.size() == current.size()
        }) else {
            return;
        };
        let next = match direction {
            MonitorDirection::Next => (index + 1) % monitors.len(),
            MonitorDirection::Previous => (index + monitors.len() - 1) % monitors.len(),
        };
        let from = monitors[index].position();
        let to = monitors[next].position();
        let to_size = monitors[next].size();

        let was_maximized = window.is_maximized();
        if was_maximized {
            window.set_maximized(false);
        }
        let Ok(position) = window.outer_position() else {
            if was_maximized {
                window.set_maximized(true);
            }
            return;
        };
        let size = window.outer_size();
        let relative_x = position.x - from.x;
        let relative_y = position.y - from.y;
        let max_x = to.x + to_size.width.saturating_sub(size.width) as i32;
        let max_y = to.y + to_size.height.saturating_sub(size.height) as i32;
        let next_x = (to.x + relative_x).clamp(to.x, max_x.max(to.x));
        let next_y = (to.y + relative_y).clamp(to.y, max_y.max(to.y));
        window.set_outer_position(PhysicalPosition::new(next_x, next_y));
        if was_maximized {
            window.set_maximized(true);
        }
    }

    /// Spawn a session sized like the focused pane, optionally inheriting cwd.
    fn spawn_session_for(&self, kind: InheritKind) -> Option<Session> {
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
        let cwd = self.inherited_cwd(kind);
        match Session::spawn_with_config_cwd(
            cols,
            rows,
            cell_width,
            cell_height,
            self.proxy.clone(),
            self.config,
            cwd.as_deref(),
        ) {
            Ok(session) => Some(session),
            Err(err) => {
                eprintln!("mina: failed to spawn pane: {err:#}");
                None
            }
        }
    }

    /// Focused pane cwd when the matching inherit flag is on and the path
    /// exists as a directory; otherwise `None` (fall back to config).
    fn inherited_cwd(&self, kind: InheritKind) -> Option<PathBuf> {
        let inherit = match kind {
            InheritKind::Split => self.config.window.split_inherit_working_directory,
            InheritKind::Tab => self.config.window.tab_inherit_working_directory,
            InheritKind::Window => self.config.window.inherit_working_directory,
        };
        if !inherit {
            return None;
        }
        let cwd = self.workspace.as_ref()?.focused().cwd()?;
        pwd::is_spawnable_cwd(&cwd).then_some(cwd)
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
        apply_workspace_layout(workspace, renderer, window);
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

    fn focused_font_size(&self) -> Option<f32> {
        let workspace = self.workspace.as_ref()?;
        Some(
            self.zoomed
                .filter(|zoom| zoom.pane == workspace.focused_id())
                .map_or_else(
                    || workspace.focused().font_size_override(),
                    |zoom| zoom.size,
                )
                .unwrap_or_else(|| {
                    self.renderer
                        .as_ref()
                        .map_or(self.config.font.size, |r| r.font_size())
                }),
        )
    }

    pub(crate) fn adjust_font_size(&mut self, delta: f32) {
        let Some(current) = self.focused_font_size() else {
            return;
        };
        if let Some(target) = relative_font_size(current, delta, zoom_limits()) {
            self.set_font_size(Some(target));
        }
    }

    fn set_font_size(&mut self, size: Option<f32>) {
        let size = match size {
            Some(size) if size.is_finite() => {
                let (min, max) = zoom_limits();
                Some(size.clamp(min, max))
            }
            Some(_) => return,
            None => None,
        };
        {
            let (Some(renderer), Some(workspace), Some(window)) = (
                self.renderer.as_deref_mut(),
                self.workspace.as_deref_mut(),
                self.window,
            ) else {
                return;
            };
            let window_size = window.inner_size();
            if window_size.width == 0 || window_size.height == 0 {
                return;
            }
            let id = workspace.focused_id();
            let layout = workspace.layout(
                RectPx {
                    x: 0,
                    y: 0,
                    width: window_size.width,
                    height: window_size.height,
                },
                false,
            );
            let Some(pane) = layout.panes.iter().find(|pane| pane.id == id) else {
                return;
            };
            let surface = SurfaceRect {
                x: pane.rect.x,
                y: pane.rect.y,
                width: pane.rect.width,
                height: pane.rect.height,
            };
            let session = workspace.focused_mut();
            if self
                .zoomed
                .filter(|zoom| zoom.pane == id)
                .map_or_else(|| session.font_size_override(), |zoom| zoom.size)
                == size
            {
                return;
            }
            let old_cell = session.cell_size();
            let cell = if let Some(size) = size {
                match renderer.cell_size_for_font(size) {
                    Ok(cell) => cell,
                    Err(err) => {
                        eprintln!("mina: font size change failed: {err:#}");
                        return;
                    }
                }
            } else {
                renderer.cell_size()
            };
            let usable = renderer.padding_insets().available(surface);
            if !zoom_cell_fits(old_cell, cell, usable) {
                return;
            }
            let old_fit = renderer.grid_fit(surface, old_cell);
            let new_fit = renderer.grid_fit(surface, cell);
            let before = old_fit.place(session.grid_size(), 1.0).padding;
            let after = new_fit.place(new_fit.grid_size(), 1.0).padding;
            self.zoomed = Some(FontZoom {
                pane: id,
                size,
                from_height: old_cell.1,
                to_height: cell.1,
                from_origin: [before.left as f32, before.top as f32],
                to_origin: [after.left as f32, after.top as f32],
            });
        }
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

    fn open_config(&self) {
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

    fn copy_title(&self) {
        let Some(workspace) = self.workspace.as_ref() else {
            return;
        };
        let title = workspace
            .focused()
            .with_terminal(|terminal| String::from_utf8_lossy(&terminal.title).into_owned());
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

#[derive(Clone, Copy, PartialEq)]
pub(crate) struct FontZoom {
    pub(crate) pane: crate::workspace::PaneId,
    pub(crate) size: Option<f32>,
    pub(crate) from_height: u32,
    pub(crate) to_height: u32,
    pub(crate) from_origin: [f32; 2],
    pub(crate) to_origin: [f32; 2],
}

pub(crate) fn commit_font_zoom(
    workspace: &mut Workspace,
    renderer: &mut Renderer,
    window: &Window,
    zoom: FontZoom,
) -> anyhow::Result<()> {
    let size = window.inner_size();
    let layout = workspace.layout(
        RectPx {
            x: 0,
            y: 0,
            width: size.width,
            height: size.height,
        },
        false,
    );
    let Some(pane) = layout.panes.iter().find(|pane| pane.id == zoom.pane) else {
        return Ok(());
    };
    let Some(session) = workspace.session_mut(zoom.pane) else {
        return Ok(());
    };
    if session.font_size_override() == zoom.size {
        return Ok(());
    }
    let surface = SurfaceRect {
        x: pane.rect.x,
        y: pane.rect.y,
        width: pane.rect.width,
        height: pane.rect.height,
    };
    let cell = match zoom.size {
        Some(size) => renderer.cell_size_for_font(size)?,
        None => renderer.cell_size(),
    };
    if zoom_cell_fits(
        session.cell_size(),
        cell,
        renderer.padding_insets().available(surface),
    ) {
        let (cols, rows) = renderer.grid_size_with_cell(surface, cell);
        renderer.prepare_pane_font_change()?;
        session.resize_with_cell_size(cols, rows, cell.0, cell.1)?;
        session.set_font_size_override(zoom.size);
    }
    Ok(())
}

/// Resize every visible pane to match the current window layout.
pub(crate) fn apply_workspace_layout(
    workspace: &mut Workspace,
    renderer: &Renderer,
    window: &Window,
) {
    let size = window.inner_size();
    if size.width == 0 || size.height == 0 {
        return;
    }
    // The terminal is the only surface: no tab bar or chrome strip is laid out.
    let layout = workspace.layout(
        RectPx {
            x: 0,
            y: 0,
            width: size.width,
            height: size.height,
        },
        false,
    );
    fit_workspace_layout(workspace, renderer, &layout);
}

/// Fit terminal grids to the pane bounds being presented this frame.
pub(crate) fn fit_workspace_layout(
    workspace: &mut Workspace,
    renderer: &Renderer,
    layout: &ContentLayout,
) {
    for pane in &layout.panes {
        let surface = SurfaceRect {
            x: pane.rect.x,
            y: pane.rect.y,
            width: pane.rect.width,
            height: pane.rect.height,
        };
        if let Some(session) = workspace.session_mut(pane.id) {
            let (cell_width, cell_height) = if let Some(size) = session.font_size_override() {
                match renderer.cell_size_for_font(size) {
                    Ok(cell) => cell,
                    Err(err) => {
                        eprintln!("mina: pane font metrics unavailable: {err:#}");
                        continue;
                    }
                }
            } else {
                renderer.cell_size()
            };
            let (cols, rows) = renderer.grid_size_with_cell(surface, (cell_width, cell_height));
            if let Err(err) = session.resize_with_cell_size(cols, rows, cell_width, cell_height) {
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

    let opts = session.with_terminal(paste::Options::from_terminal);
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
    if let Err(err) = clipboard::write_text(text) {
        eprintln!("mina: clipboard write failed: {err}");
    }
}

pub(crate) fn copy_selected_text(text: &str, target: CopyOnSelect) {
    if text.is_empty() {
        return;
    }
    if matches!(target, CopyOnSelect::Clipboard | CopyOnSelect::Both) {
        write_clipboard(text);
    }
    #[cfg(all(
        unix,
        not(any(target_os = "macos", target_os = "android", target_os = "emscripten"))
    ))]
    if matches!(target, CopyOnSelect::Primary | CopyOnSelect::Both)
        && let Err(err) = clipboard::write_primary_text(text)
    {
        eprintln!("mina: primary clipboard write failed: {err}");
    }
}
