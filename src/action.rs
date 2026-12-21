//! Application action execution.
//!
//! This module bridges [`crate::input::binding::Action`] values to the running
//! application. It is intentionally separate from the binding parser so the
//! parser stays data-only and testable.
//!
//! The executor borrows the app's live pieces instead of owning them, so the
//! host can keep its event loop and state layout unchanged. Actions Teal
//! cannot perform yet are logged once per action kind and never panic.
//!
//! # Reload behavior
//!
//! The `reload_config` action asks the host to validate and apply the new
//! configuration through the same path used by the file watcher.

use std::collections::HashSet;
use std::path::PathBuf;
use std::process::Command;

use winit::dpi::PhysicalPosition;
use winit::event_loop::{ActiveEventLoop, EventLoopProxy};
use winit::window::{Fullscreen, Window};

use crate::app::pane_spawn::{Launch, Placement};
use crate::config::Config;
use crate::config::terminal::CopyOnSelect;
use crate::config::window::WindowNewTabPosition;
use crate::input::binding::{Action, MonitorDirection};
use crate::input::paste;
use crate::input::{clipboard, winit_bridge};
use crate::renderer::{Renderer, SurfaceRect};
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
    if std::env::var("TEAL_WIDE_ZOOM").is_ok_and(|value| value == "1") {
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
    pub detach_window: bool,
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

    /// The link target under the pointer, resolved for this key event.
    pub(crate) link_text: Option<&'a str>,

    /// Set when the action requested a clipboard paste.
    pub pasted: bool,
    /// Set when the action requested a configuration reload.
    pub(crate) reload_requested: bool,
    /// The host presents a tiled layout transition and fits its PTYs.
    pub(crate) layout_changed: bool,
    pub(crate) pane_launch: Option<Launch>,
    pub(crate) animate_closing: bool,
    pub(crate) closed_panes: Vec<crate::workspace::motion::ClosedPane>,
    /// Focused font zoom: pane id, old and new physical cell heights.
    pub(crate) zoomed: Option<FontZoom>,
}

impl Context<'_> {
    /// Whether an action can run in the current state.
    ///
    /// This backs the binding `performable` flag: a binding marked performable
    /// only consumes the key when its action can actually do something.
    pub fn performable(&self, action: &Action) -> bool {
        can_perform(
            action,
            self.workspace.as_deref(),
            self.renderer.is_some(),
            self.window.is_some(),
            self.link_text.is_some(),
        )
    }
}

pub(crate) fn can_perform(
    action: &Action,
    workspace: Option<&Workspace>,
    renderer: bool,
    window: bool,
    link: bool,
) -> bool {
    match action {
        Action::Ignore
        | Action::Unbind
        | Action::Csi(_)
        | Action::Esc(_)
        | Action::Text(_)
        | Action::CursorKey(_) => workspace.is_some(),

        Action::CopyToClipboard(_) => {
            workspace.is_some_and(|workspace| workspace.focused().has_selection())
        }
        Action::CopyTitleToClipboard => workspace.is_some(),
        Action::CopyUrlToClipboard => link,
        Action::PasteFromClipboard | Action::PasteFromSelection | Action::PasteImagePath => {
            workspace.is_some()
        }

        Action::IncreaseFontSize(_)
        | Action::DecreaseFontSize(_)
        | Action::ResetFontSize
        | Action::SetFontSize(_) => renderer && window && workspace.is_some(),

        Action::Reset | Action::ClearScreen => {
            workspace.is_some_and(|workspace| !workspace.focused().is_remote_viewer())
        }
        Action::SelectAll
        | Action::ScrollToTop
        | Action::ScrollToBottom
        | Action::ScrollToRow(_)
        | Action::ScrollPageUp
        | Action::ScrollPageDown
        | Action::ScrollPageFractional(_)
        | Action::ScrollPageLines(_) => workspace.is_some(),

        Action::SwapSplit(direction) if Renderer::SUPPORTS_PANE_SWAP => {
            workspace.is_some_and(|workspace| workspace.can_swap_split(*direction))
        }
        Action::LastAccessedTab => {
            workspace.is_some_and(|workspace| workspace.last_accessed_tab_index().is_some())
        }
        Action::RunAction(_) | Action::EditSessions(_) => {
            renderer
                && window
                && workspace.is_some_and(|workspace| workspace.focused().action.is_none())
        }

        Action::NewSplit(_)
        | Action::NewSplitProfile(..)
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
        | Action::CloseSurface => workspace.is_some(),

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

pub(crate) fn available(
    action: &Action,
    workspace: &Workspace,
    renderer: bool,
    bounds: Option<RectPx>,
    link: bool,
) -> bool {
    use crate::input::binding::CloseTabMode;

    let tab_count = workspace.tab_count();
    let active_tab = workspace.active_tab_index();
    let focused = workspace.focused_id();
    tab_count != 0
        && can_perform(action, Some(workspace), renderer, bounds.is_some(), link)
        && match action {
            Action::NewSplit(_) | Action::NewSplitProfile(..) | Action::ToggleSplitZoom => {
                !workspace.is_floating(focused)
            }
            Action::GotoSplit(direction) => bounds.is_some_and(|bounds| {
                workspace
                    .split_focus_target(*direction, bounds)
                    .is_some_and(|pane| pane != focused)
            }),
            Action::PreviousTab | Action::NextTab | Action::CloseTab(CloseTabMode::Other) => {
                tab_count > 1
            }
            Action::LastTab | Action::CloseTab(CloseTabMode::Right) => active_tab + 1 < tab_count,
            Action::MoveTab(delta) => *delta % tab_count as isize != 0,
            Action::GotoTab(index) => {
                let index = if *index == 0 { tab_count } else { *index };
                index <= tab_count && index - 1 != active_tab
            }
            Action::ToggleFloatFollow => workspace.is_floating(focused),
            _ => true,
        }
}

pub(crate) fn available_ids(
    workspace: &Workspace,
    renderer: bool,
    bounds: Option<RectPx>,
    link: bool,
) -> String {
    crate::input::command::defaults()
        .iter()
        .filter(|entry| available(&entry.action, workspace, renderer, bounds, link))
        .map(|entry| entry.action.to_string())
        .collect::<Vec<_>>()
        .join("\n")
}

impl Context<'_> {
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
            Action::CopyUrlToClipboard => {
                if let Some(text) = self.link_text {
                    write_clipboard(text);
                }
            }
            Action::CopyTitleToClipboard => self.copy_title(),
            Action::PasteFromClipboard => {
                if self.paste_clipboard() {
                    self.pasted = true;
                }
            }
            Action::PasteFromSelection | Action::PasteImagePath => {
                if let Some(workspace) = self.workspace.as_deref_mut() {
                    let session = workspace.focused_mut();
                    let text = if matches!(action, Action::PasteFromSelection) {
                        clipboard::paste_selection().map_err(Into::into)
                    } else {
                        session.clipboard_image_path()
                    };
                    self.pasted = match text {
                        Ok(Some(text)) => paste_text(session, &self.config.terminal, text),
                        Ok(None) => false,
                        Err(error) => {
                            eprintln!("teal: clipboard paste failed: {error}");
                            false
                        }
                    };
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
                if let Some(workspace) = self.workspace.as_deref_mut()
                    && workspace.focused_mut().scroll_to_bottom()
                {
                    self.request_redraw();
                }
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
            Action::ReloadConfig => self.reload_requested = true,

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

            Action::NewSplit(direction) | Action::NewSplitProfile(direction, _) => {
                if let Some((placement, bounds)) = self.workspace.as_ref().and_then(|workspace| {
                    workspace.preview_split(*direction, self.content_bounds()?)
                }) {
                    self.pane_launch = self.prepare_launch(
                        Placement::Split(placement),
                        bounds,
                        InheritKind::Split,
                    );
                    if let Some(launch) = &mut self.pane_launch {
                        use crate::app::pane_spawn::ProfileLaunch;
                        launch.profile = match action {
                            Action::NewSplitProfile(_, id) => {
                                Some(ProfileLaunch::Named(id.clone()))
                            }
                            _ => self.workspace.as_ref().and_then(|workspace| {
                                let focused = workspace.focused();
                                if focused.is_remote_viewer() {
                                    let cwd = self
                                        .config
                                        .window
                                        .split_inherit_working_directory
                                        .then(|| focused.cwd())
                                        .flatten()
                                        .and_then(|path| path.into_os_string().into_string().ok());
                                    Some(ProfileLaunch::Remote {
                                        host: focused.program.to_str()?.to_owned(),
                                        cwd,
                                    })
                                } else {
                                    focused.profile().cloned().map(ProfileLaunch::Inherited)
                                }
                            }),
                        };
                    }
                }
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
                    self.layout_changed = true;
                }
            }
            Action::ToggleSplitZoom => {
                if let Some(workspace) = self.workspace.as_deref_mut() {
                    let _ = workspace.toggle_split_zoom();
                }
                self.request_redraw();
            }
            Action::ResizeSplit(param) => {
                if self
                    .workspace
                    .as_deref_mut()
                    .is_some_and(|workspace| workspace.resize_split(*param))
                {
                    self.request_redraw();
                }
            }
            Action::EqualizeSplits => {
                if let Some(workspace) = self.workspace.as_deref_mut() {
                    let _ = workspace.equalize_splits();
                }
                self.request_redraw();
            }
            Action::ToggleFloat => {
                self.layout_changed |= self
                    .workspace
                    .as_deref_mut()
                    .is_some_and(Workspace::toggle_float);
            }
            Action::NewFloatingPane => {
                let Some(session) = self.spawn_session_for(InheritKind::Split) else {
                    return;
                };
                if let Some(workspace) = self.workspace.as_deref_mut() {
                    self.layout_changed |= workspace.new_floating_pane(session).is_some();
                }
            }
            Action::RunAction(_) | Action::EditSessions(_) => {
                use crate::user_actions::{Launch, Script};
                let (Some(workspace), Some(bounds)) =
                    (self.workspace.as_deref(), self.content_bounds())
                else {
                    return;
                };
                if workspace.focused().action.is_some() {
                    return;
                }
                let Some(mut launch) = self.prepare_launch(
                    Placement::Action,
                    Workspace::action_bounds(bounds),
                    InheritKind::Split,
                ) else {
                    return;
                };
                let focused = workspace.focused();
                launch.action =
                    Some(if let Action::EditSessions(host) = action {
                        // Never use a remote working directory for a local editor.
                        launch.cwd = None;
                        Launch::EditSessions(host.as_ref().map(Into::into).or_else(|| {
                            focused.is_remote_viewer().then(|| focused.program.clone())
                        }))
                    } else if let Action::RunAction(name) = action {
                        let cwd = focused.cwd();
                        let remote = focused.is_remote_viewer();
                        // Remote paths are metadata only; scripts run locally.
                        launch.cwd = if remote { None } else { cwd.clone() };
                        Launch::Script(Script {
                            name: name.clone(),
                            program: focused.program.clone(),
                            remote,
                            cwd,
                            tab: workspace.tabs()[workspace.active_tab_index()].id.get(),
                            grid: focused.grid_size(),
                            title: focused.title(),
                            link: self.link_text.map(str::to_owned),
                            available: available_ids(
                                workspace,
                                self.renderer.is_some(),
                                Some(bounds),
                                self.link_text.is_some(),
                            ),
                        })
                    } else {
                        unreachable!()
                    });
                self.pane_launch = Some(launch);
            }
            Action::ToggleFloatFollow => {
                if let Some(workspace) = self.workspace.as_deref_mut() {
                    let _ = workspace.toggle_float_follow();
                }
                self.request_redraw();
            }

            Action::NewTab => {
                if let Some(bounds) = self.content_bounds() {
                    let after_current =
                        self.config.window.new_tab_position == WindowNewTabPosition::Current;
                    self.pane_launch = self.prepare_launch(
                        Placement::Tab { after_current },
                        bounds,
                        InheritKind::Tab,
                    );
                }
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
                        self.request_redraw();
                    }
                    CloseResult::Unchanged => {}
                }
            }

            Action::Quit | Action::CloseWindow | Action::CloseAllWindows => {
                self.detach_window = true;
            }

            _ => self.unsupported(action),
        }
    }

    fn close_surface(&mut self) {
        let Some(workspace) = self.workspace.as_deref_mut() else {
            return;
        };
        if workspace.focused_mut().take_ssh_viewer().is_some() {
            workspace.focused_mut().apply_config(self.config);
            workspace.focused_mut().drain();
            self.layout_changed = true;
            return;
        }
        let id = workspace.focused_id();
        let snapshot = self
            .animate_closing
            .then(|| crate::workspace::motion::ClosedPane::take(id, workspace.focused_mut()));
        let result = workspace.close_surface();
        match result {
            CloseResult::Empty => self.event_loop.exit(),
            CloseResult::Closed => {
                self.layout_changed = true;
                self.closed_panes.extend(snapshot);
            }
            CloseResult::Unchanged => {
                if let Some(snapshot) = snapshot {
                    *workspace.focused_mut().render_state_mut() = snapshot.state;
                }
            }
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
        let (cols, rows, cell_width, cell_height) = self.spawn_grid()?;
        let cwd = self
            .inherited_cwd(kind)
            .filter(|cwd| pwd::is_spawnable_cwd(cwd));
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
                eprintln!("teal: failed to spawn pane: {err:#}");
                None
            }
        }
    }

    fn content_bounds(&self) -> Option<RectPx> {
        let size = self.window?.inner_size();
        Some(RectPx {
            x: 0,
            y: 0,
            width: size.width,
            height: size.height,
        })
    }

    fn prepare_launch(
        &self,
        placement: Placement,
        bounds: RectPx,
        inherit: InheritKind,
    ) -> Option<Launch> {
        let workspace = self.workspace.as_ref()?;
        let renderer = self.renderer.as_ref()?;
        let (width, height) = renderer.cell_size();
        let (cols, rows) = renderer.grid_size(bounds.width, bounds.height);
        Some(Launch {
            tab: workspace.tabs()[workspace.active_tab_index()].id,
            source: workspace.focused_id(),
            placement,
            grid: (cols, rows, width, height),
            cwd: self.inherited_cwd(inherit),
            config: self.config.clone(),
            action: None,
            profile: None,
        })
    }

    fn spawn_grid(&self) -> Option<(u16, u16, u32, u32)> {
        let (cell_width, cell_height) = self.renderer.as_ref()?.cell_size();
        let (cols, rows) = self
            .workspace
            .as_ref()
            .map_or((80, 24), |workspace| workspace.focused().grid_size());
        Some((cols.max(1), rows.max(1), cell_width, cell_height))
    }

    /// Focused pane cwd when the matching inherit flag is on. The launcher
    /// checks that it exists before passing it to the child.
    fn inherited_cwd(&self, kind: InheritKind) -> Option<PathBuf> {
        let inherit = match kind {
            InheritKind::Split => self.config.window.split_inherit_working_directory,
            InheritKind::Tab => self.config.window.tab_inherit_working_directory,
            InheritKind::Window => self.config.window.inherit_working_directory,
        };
        if !inherit {
            return None;
        }
        let session = self.workspace.as_ref()?.focused();
        match session.profile_environment() {
            Some(Some(crate::config::profiles::Environment::Local)) | None => session.cwd(),
            _ => None,
        }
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
                        eprintln!("teal: font size change failed: {err:#}");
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

    fn open_config(&mut self) {
        #[cfg(windows)]
        if self.workspace.as_deref_mut().is_some_and(|workspace| {
            workspace
                .sessions_mut()
                .any(|(_, session)| session.is_config_editor())
        }) {
            return;
        }

        let Some(path) = crate::config::file::default_path() else {
            eprintln!("teal: cannot locate the configuration file");
            return;
        };
        eprintln!("teal: opening configuration {}", path.display());

        #[cfg(windows)]
        if self.config.app.editor.is_some() {
            match self.open_config_in_pane(&path) {
                Ok(()) => return,
                Err(err) => eprintln!("teal: could not open the configured editor: {err:#}"),
            }
        }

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
            eprintln!("teal: failed to open the configuration: {err}");
        }
    }

    #[cfg(windows)]
    fn open_config_in_pane(&mut self, path: &std::path::Path) -> anyhow::Result<()> {
        use anyhow::Context as _;

        let editor = self
            .config
            .app
            .editor
            .as_deref()
            .context("no editor configured")?;
        let grid = self.spawn_grid().context("no terminal renderer")?;
        let workspace = self
            .workspace
            .as_deref_mut()
            .context("no workspace for the editor")?;
        let path = std::path::absolute(path)?;
        let search_path = self
            .config
            .app
            .env
            .entries
            .iter()
            .rev()
            .find_map(|(name, value)| {
                name.eq_ignore_ascii_case("PATH")
                    .then(|| value.as_str().into())
            })
            .or_else(|| std::env::var_os("PATH"));
        let builder = crate::editor::command(editor, &path, search_path.as_deref())?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let session = Session::spawn_editor(
            grid,
            self.proxy.clone(),
            self.config,
            builder,
            path.parent(),
        )?;
        workspace
            .new_floating_pane(session)
            .context("could not create an editor pane")?;
        self.layout_changed = true;
        Ok(())
    }

    fn write_input(&mut self, bytes: &[u8]) {
        let Some(workspace) = self.workspace.as_deref_mut() else {
            return;
        };
        if let Err(err) = workspace.focused_mut().write_input(bytes) {
            eprintln!("teal: action write failed: {err}");
        }
    }

    fn paste_clipboard(&mut self) -> bool {
        let Some(workspace) = self.workspace.as_deref_mut() else {
            return false;
        };
        paste_from_clipboard(workspace.focused_mut(), &self.config.terminal)
    }

    fn copy_selection(&mut self) {
        if let Some(text) = self.selected_text() {
            self.copy_text(&text);
        }
    }

    pub(crate) fn selected_text(&mut self) -> Option<String> {
        let trim = self.config.terminal.clipboard_trim_trailing_spaces;
        self.workspace
            .as_deref_mut()?
            .focused_mut()
            .selection_text(trim)
    }

    pub(crate) fn copy_text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        write_clipboard(text);
        if self.config.terminal.selection_clear_on_copy
            && let Some(workspace) = self.workspace.as_deref_mut()
            && workspace.focused_mut().clear_selection_if_present()
        {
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
            eprintln!("teal: copy_title_to_clipboard: the terminal has no title");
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
            eprintln!("teal: action not supported yet: {name}");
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
    layout: &ContentLayout,
    zoom: FontZoom,
) -> anyhow::Result<()> {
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
        renderer.prepare_pane_font_change()?;
        session.set_font_size_override(zoom.size);
    }
    Ok(())
}

/// Fit terminal grids to the backing layout, independently of animated clips.
pub(crate) fn fit_workspace_layout(
    workspace: &mut Workspace,
    renderer: &Renderer,
    layout: &ContentLayout,
) {
    for pane in &layout.panes {
        if pane.rect.width == 0 || pane.rect.height == 0 {
            continue;
        }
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
                        eprintln!("teal: pane font metrics unavailable: {err:#}");
                        continue;
                    }
                }
            } else {
                renderer.cell_size()
            };
            let (cols, rows) = renderer.grid_size_with_cell(surface, (cell_width, cell_height));
            if let Err(err) = session.resize_with_cell_size(cols, rows, cell_width, cell_height) {
                eprintln!("teal: terminal resize failed: {err:#}");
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
/// (Ghostty prompts; Teal has no prompt yet), and `clipboard-paste-bracketed-safe`
/// decides whether bracketed paste mode alone makes multi-line text safe.
pub(crate) fn paste_from_clipboard(
    session: &mut Session,
    config: &crate::config::terminal::TerminalConfig,
) -> bool {
    let text = match session.clipboard_paste() {
        Ok(Some(text)) => text,
        Ok(None) => return true,
        Err(err) => {
            eprintln!("teal: clipboard read failed: {err}");
            return false;
        }
    };
    paste_text(session, config, text)
}

pub(crate) fn paste_text(
    session: &mut Session,
    config: &crate::config::terminal::TerminalConfig,
    text: String,
) -> bool {
    if let Some(prompt) = &mut session.ssh_prompt {
        prompt.push(&zeroize::Zeroizing::new(text));
        return true;
    }
    let opts = session.with_terminal(paste::Options::from_terminal);
    let mut data = text.into_bytes();
    let safe = if config.clipboard_paste_bracketed_safe {
        paste::is_safe_with(&data, opts)
    } else {
        paste::is_safe(&data)
    };
    if config.clipboard_paste_protection && !safe {
        eprintln!(
            "teal: refusing an unsafe clipboard paste (it could run commands); set \
             clipboard-paste-protection = false to allow it"
        );
        return false;
    }

    // The unbracketed encoder sanitizes the clipboard buffer in place.
    // Only a bracketed paste needs a new buffer to carry its frame.
    let bytes = if opts.bracketed {
        winit_bridge::encode_paste(&mut data, opts)
    } else {
        paste::encode(&mut data, opts);
        data
    };
    if bytes.is_empty() {
        return false;
    }
    if let Err(err) = session.write_owned_input(bytes) {
        eprintln!("teal: paste write failed: {err}");
        return false;
    }
    true
}

fn write_clipboard(text: &str) {
    if let Err(err) = clipboard::write_text(text) {
        eprintln!("teal: clipboard write failed: {err}");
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
        eprintln!("teal: primary clipboard write failed: {err}");
    }
}
