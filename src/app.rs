//! Cross-platform application host.
//!
//! The window and event loop come from `winit`; the drawable surface is
//! provided by a platform renderer backend. The terminal session owns the
//! terminal, VT stream, render state, and PTY. PTY output arrives as a user
//! event and is drained on the event-loop thread.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalPosition, PhysicalSize};
use winit::event::{ElementState, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::{KeyCode, ModifiersState, PhysicalKey};
use winit::window::{CursorIcon, Fullscreen, Theme, UserAttentionType, Window, WindowId};

use crate::action;
use crate::config::Config;
use crate::config::window::{Fullscreen as ConfigFullscreen, WindowDecoration, WindowTheme};
use crate::effects::HostEvent;
use crate::input::mouse;
use crate::input::{cursor, ime, key_encode, mouse_encode, scroll, winit_bridge};
use crate::renderer::{
    BackdropOptions, PaneFrame, Renderer, RendererConfig, SurfaceRect, TabBarFrame,
};
use crate::session::{Session, SessionEvent};
use crate::terminal::focus;
use crate::terminal::modes::Mode;
use crate::terminal::mouse::Event as MouseEvent;
use crate::terminal::point::Coordinate;
use crate::terminal::screen_set::Key as ScreenKey;
use crate::workspace::{self, CloseResult, ContentLayout, PaneId, RectPx, Workspace};

const INITIAL_WIDTH: f64 = 960.0;
const INITIAL_HEIGHT: f64 = 600.0;

/// Reverse the OS scroll direction. `false` follows the OS setting, so a
/// touchpad configured for natural scrolling scrolls naturally.
const INVERT_SCROLL: bool = false;

/// macOS delivers its own momentum events, so inertia would double them.
const SCROLL_INERTIA: bool = !cfg!(target_os = "macos");

/// Run the application event loop.
pub fn run() -> Result<()> {
    run_with_config(Config::load())
}

/// Run the application with an already-loaded configuration.
///
/// The CLI uses this after applying `--key=value` overrides, so the event loop
/// and the command-line path share one configuration instance.
pub fn run_with_config(config: Config) -> Result<()> {
    run_with_config_command(config, None)
}

/// Run the application with a configuration and an optional `-e` command.
///
/// The first element of `command` is the program; the rest are arguments. When
/// absent, the platform default shell is spawned.
pub fn run_with_config_command(config: Config, command: Option<Vec<String>>) -> Result<()> {
    for diagnostic in config.diagnostics() {
        eprintln!("mina: config: {diagnostic}");
    }

    let event_loop = EventLoop::<SessionEvent>::with_user_event()
        .build()
        .context("failed to create the event loop")?;
    event_loop.set_control_flow(ControlFlow::Wait);

    let proxy = event_loop.create_proxy();
    let mut app = App::new(proxy, config, command);
    event_loop
        .run_app(&mut app)
        .context("event loop terminated with an error")?;
    Ok(())
}

struct App {
    window: Option<Arc<Window>>,
    renderer: Option<Renderer>,
    workspace: Option<Workspace>,
    /// Last computed pane layout for hit-testing and mouse encoding.
    layout: Option<ContentLayout>,
    /// The loaded configuration, shared by the renderer and host.
    config: Config,
    /// Initial command from `-e`, if any.
    initial_command: Option<Vec<String>>,
    proxy: winit::event_loop::EventLoopProxy<SessionEvent>,
    modifiers: ModifiersState,
    mouse_position: PhysicalPosition<f64>,
    /// Buttons currently held, in press order.
    pressed_buttons: Vec<mouse::Button>,
    /// Last cell reported to the PTY, for motion de-duplication.
    last_mouse_cell: Option<Coordinate>,
    /// True while the pointer is inside the window.
    cursor_inside: bool,
    /// The cursor icon currently installed on the window.
    cursor_icon: CursorIcon,
    /// IME enablement and preedit state.
    ime: ime::State,
    /// Physical key whose release belongs to a swallowed paste shortcut.
    paste_release: Option<KeyCode>,
    /// Wheel/touchpad accumulation and momentum.
    scroller: scroll::Scroller,
    /// Unsupported action kinds that have already been logged.
    reported_unsupported: HashSet<&'static str>,
    /// Whether `mouse-hide-while-typing` currently hides the pointer.
    cursor_hidden: bool,
    /// [`Session::viewport_generation`] at the last frame; a change resets
    /// the cursor trail so it does not animate across a scroll.
    rendered_viewport: u64,
    /// Whether the window has keyboard focus.
    focused: bool,
    /// Whether `bell-features = title` currently marks the title.
    bell_in_title: bool,
    /// The child exited and the window stays open until a key is pressed
    /// (`wait-after-command`, or an abnormal exit).
    awaiting_close: bool,
}

impl App {
    fn new(
        proxy: winit::event_loop::EventLoopProxy<SessionEvent>,
        config: Config,
        initial_command: Option<Vec<String>>,
    ) -> Self {
        let mut scroller = scroll::Scroller::new(SCROLL_INERTIA);
        scroller.set_multipliers(
            config.mouse.scroll_multiplier_precise,
            config.mouse.scroll_multiplier_discrete,
        );
        Self {
            window: None,
            renderer: None,
            workspace: None,
            layout: None,
            config,
            initial_command,
            proxy,
            modifiers: ModifiersState::empty(),
            mouse_position: PhysicalPosition::new(0.0, 0.0),
            pressed_buttons: Vec::new(),
            last_mouse_cell: None,
            // Assume the pointer starts inside so the first motion report is
            // not lost on platforms that do not synthesize CursorEntered for
            // a window created under the pointer.
            cursor_inside: true,
            cursor_icon: CursorIcon::Default,
            ime: ime::State::new(),
            paste_release: None,
            scroller,
            reported_unsupported: HashSet::new(),
            cursor_hidden: false,
            rendered_viewport: 0,
            focused: true,
            bell_in_title: false,
            awaiting_close: false,
        }
    }

    /// Whether mouse events go to the program, Ghostty's
    /// `Surface.isMouseReporting` plus the shift override: holding shift
    /// keeps the mouse for the terminal unless `mouse-shift-capture` (or the
    /// program, via XTSHIFTESCAPE) lets the program see shift.
    fn mouse_reporting(&self) -> bool {
        let Some(session) = self.workspace.as_ref().map(Workspace::focused) else {
            return false;
        };
        let terminal = session.terminal();
        if !self.config.terminal.mouse_reporting || terminal.flags.mouse_event == MouseEvent::None {
            return false;
        }
        !self.modifiers.shift_key() || self.mouse_shift_capture()
    }

    /// Ghostty's `Surface.mouseShiftCapture`.
    fn mouse_shift_capture(&self) -> bool {
        use crate::config::terminal::MouseShiftCapture as Config;
        use crate::terminal::terminal::MouseShiftCapture as Program;
        match self.config.terminal.mouse_shift_capture {
            Config::Never => false,
            Config::Always => true,
            configured => match self
                .workspace
                .as_ref()
                .map(|w| w.focused().terminal().flags.mouse_shift_capture)
            {
                Some(Program::False) => false,
                Some(Program::True) => true,
                _ => configured == Config::True,
            },
        }
    }

    /// The window title: the configured `title`, else the program's title
    /// (OSC 0/2), else "Mina"; with a bell mark while `bell_in_title`.
    fn refresh_title(&self) {
        let Some(window) = &self.window else {
            return;
        };
        let title = self
            .config
            .window
            .title
            .clone()
            .or_else(|| self.workspace.as_ref().and_then(|w| w.focused().title()))
            .unwrap_or_else(|| "Mina".to_owned());
        if self.bell_in_title {
            window.set_title(&format!("\u{1F514} {title}"));
        } else {
            window.set_title(&title);
        }
    }

    /// Act on effect events from the last drain.
    fn handle_session_events(&mut self) {
        let Some(workspace) = self.workspace.as_mut() else {
            return;
        };
        let mut title_changed = false;
        let mut window_resize = None;
        let mut bells = 0u32;
        for (_, session) in workspace.sessions_mut() {
            for event in session.take_events() {
                match event {
                    HostEvent::TitleChanged => title_changed = true,
                    HostEvent::Bell => bells += 1,
                    HostEvent::ResizeWindow { columns, rows } => {
                        window_resize = Some((columns, rows));
                    }
                }
            }
        }
        for _ in 0..bells {
            self.ring_bell();
        }
        if title_changed {
            self.refresh_title();
        }
        if let Some((columns, rows)) = window_resize {
            self.resize_to_grid(columns, rows);
        }
    }

    /// `bell-features`: `attention` and `title` act only while unfocused,
    /// like Ghostty; `system` plays the OS alert sound. `audio` and `border`
    /// are not implemented yet.
    fn ring_bell(&mut self) {
        let features = self.config.app.bell_features;
        if features.system {
            system_bell();
        }
        if self.focused {
            return;
        }
        if features.attention
            && let Some(window) = &self.window
        {
            window.request_user_attention(Some(UserAttentionType::Informational));
        }
        if features.title && !self.bell_in_title {
            self.bell_in_title = true;
            self.refresh_title();
        }
        if (features.audio || features.border) && self.reported_unsupported.insert("bell-features")
        {
            eprintln!("mina: bell-features audio and border are not supported yet");
        }
    }

    fn clear_bell_title(&mut self) {
        if self.bell_in_title {
            self.bell_in_title = false;
            self.refresh_title();
        }
    }

    /// Resize the window so the grid is `columns` x `rows`; zero keeps the
    /// current value. Used for XTWINOPS when `vt-window-resize-allowed`.
    fn resize_to_grid(&mut self, columns: u16, rows: u16) {
        let (Some(window), Some(renderer), Some(workspace)) =
            (&self.window, &self.renderer, &self.workspace)
        else {
            return;
        };
        let (current_cols, current_rows) = workspace.focused().grid_size();
        let columns = if columns == 0 { current_cols } else { columns };
        let rows = if rows == 0 { current_rows } else { rows };
        let _ = window.request_inner_size(grid_inner_size(renderer, columns, rows));
    }

    /// The child process exited: close the window, or keep it open with a
    /// message (`wait-after-command`, or an exit within
    /// `abnormal-command-exit-runtime` with a failing status).
    fn handle_child_exit(&mut self, event_loop: &ActiveEventLoop) {
        // Both the exit watcher and a reader EOF report the exit.
        if self.awaiting_close {
            return;
        }
        let Some(workspace) = self.workspace.as_mut() else {
            event_loop.exit();
            return;
        };
        let session = workspace.focused_mut();
        let status = session.try_wait().ok().flatten();
        let runtime = session.spawned_at().elapsed();
        let abnormal = runtime.as_millis()
            < u128::from(self.config.terminal.abnormal_command_exit_runtime)
            && status.as_ref().is_some_and(|status| !status.success());

        if !abnormal && !self.config.terminal.wait_after_command {
            event_loop.exit();
            return;
        }

        let message = if abnormal {
            let code = status.map_or_else(
                || "unknown".to_owned(),
                |status| status.exit_code().to_string(),
            );
            format!(
                "\r\n\x1b[1;31mThe process exited abnormally (exit code {code}) after {} ms.\x1b[0m\r\n\
                 Press any key to close the window.\r\n",
                runtime.as_millis()
            )
        } else {
            "\r\nProcess exited. Press any key to close the window.\r\n".to_owned()
        };
        session.feed_output(message.as_bytes());
        self.awaiting_close = true;
        if let Some(window) = &self.window {
            window.request_redraw();
        }
    }

    /// The height of one scroll line in physical pixels.
    fn scroll_line_px(&self) -> f64 {
        self.workspace
            .as_ref()
            .map(|workspace| f64::from(workspace.focused().cell_size().1))
            .unwrap_or(16.0)
    }

    /// Deliver whole-line scroll steps, following Ghostty's routing: wheel
    /// reports when the program tracks the mouse, arrow keys on the alternate
    /// screen with alternate scroll mode (1007), and viewport scrolling
    /// otherwise.
    fn apply_scroll(&mut self, steps: scroll::Steps) {
        if steps.is_zero() {
            return;
        }
        if self.workspace.is_none() {
            return;
        }
        if self.mouse_reporting() {
            let axes = [
                (steps.y, mouse::Button::Five, mouse::Button::Four),
                (steps.x, mouse::Button::Seven, mouse::Button::Six),
            ];
            for (count, positive, negative) in axes {
                let button = if count > 0 { positive } else { negative };
                for _ in 0..count.unsigned_abs() {
                    self.write_mouse(mouse::Action::Press, Some(button));
                }
            }
            return;
        }

        if steps.y == 0 {
            return;
        }

        let Some(session) = self.workspace.as_mut().map(Workspace::focused_mut) else {
            return;
        };
        let terminal = session.terminal();
        if terminal.screens.active_key() == ScreenKey::Alternate
            && terminal.modes.get(Mode::MouseAlternateScroll)
        {
            let application = terminal.modes.get(Mode::CursorKeys);
            let seq: &[u8] = match (steps.y > 0, application) {
                (true, true) => b"\x1bOB",
                (true, false) => b"\x1b[B",
                (false, true) => b"\x1bOA",
                (false, false) => b"\x1b[A",
            };
            let bytes = seq.repeat(steps.y.unsigned_abs() as usize);
            if let Err(err) = session.write_input(&bytes) {
                eprintln!("mina: scroll write failed: {err}");
            }
            return;
        }

        session.scroll_viewport(steps.y as isize);
        if let Some(window) = &self.window {
            window.request_redraw();
        }
    }

    /// Paste the system clipboard through the bracketed-paste encoder.
    fn paste_clipboard(&mut self) -> bool {
        let Some(session) = self.workspace.as_mut().map(Workspace::focused_mut) else {
            return false;
        };
        action::paste_from_clipboard(session, &self.config.terminal)
    }

    /// Hide the pointer while the user is typing, if configured.
    fn hide_cursor_for_typing(&mut self) {
        if !self.config.mouse.hide_while_typing || self.cursor_hidden {
            return;
        }
        if let Some(window) = &self.window {
            window.set_cursor_visible(false);
            self.cursor_hidden = true;
        }
    }

    /// Restore a pointer hidden by typing.
    fn show_cursor_after_typing(&mut self) {
        if !self.cursor_hidden {
            return;
        }
        if let Some(window) = &self.window {
            window.set_cursor_visible(true);
        }
        self.cursor_hidden = false;
    }

    /// Apply the terminal's current mouse shape to the window cursor.
    fn sync_cursor(&mut self) {
        let (Some(window), Some(workspace)) = (self.window.as_ref(), self.workspace.as_ref())
        else {
            return;
        };
        let icon = cursor::cursor_icon(workspace.focused().terminal().mouse_shape);
        if icon == self.cursor_icon {
            return;
        }
        window.set_cursor(icon);
        self.cursor_icon = icon;
    }

    /// Encode one mouse event and write it to the PTY.
    fn write_mouse(&mut self, action: mouse::Action, button: Option<mouse::Button>) {
        if !self.mouse_reporting() {
            return;
        }
        let (Some(workspace), Some(renderer)) = (self.workspace.as_mut(), self.renderer.as_ref())
        else {
            return;
        };
        let focused_id = workspace.focused_id();
        let pane_rect = self
            .layout
            .as_ref()
            .and_then(|layout| {
                layout
                    .panes
                    .iter()
                    .find(|pane| pane.id == focused_id)
                    .map(|pane| pane.rect)
            })
            .unwrap_or_else(|| {
                self.window.as_ref().map_or(RectPx::default(), |window| {
                    let size = window.inner_size();
                    RectPx {
                        x: 0,
                        y: 0,
                        width: size.width,
                        height: size.height,
                    }
                })
            });
        let session = workspace.focused_mut();
        let (cell_width, cell_height) = session.cell_size();
        let padding = renderer.padding_insets();
        let options = mouse_encode::Options {
            event: session.terminal().flags.mouse_event,
            format: session.terminal().flags.mouse_format,
            size: mouse_encode::Size {
                screen: mouse_encode::ScreenSize {
                    width: pane_rect.width,
                    height: pane_rect.height,
                },
                cell: mouse_encode::CellSize {
                    width: cell_width,
                    height: cell_height,
                },
                padding: mouse_encode::Padding {
                    top: padding.top,
                    right: padding.right,
                    bottom: padding.bottom,
                    left: padding.left,
                },
            },
            any_button_pressed: !self.pressed_buttons.is_empty(),
            last_cell: Some(&mut self.last_mouse_cell),
        };
        let event = mouse_encode::Event {
            action,
            button,
            mods: winit_bridge::mods_from_winit(self.modifiers),
            pos: mouse_encode::Pos {
                x: (self.mouse_position.x - f64::from(pane_rect.x)) as f32,
                y: (self.mouse_position.y - f64::from(pane_rect.y)) as f32,
            },
        };
        let mut bytes = Vec::new();
        mouse_encode::encode(event, options, &mut bytes);
        if !bytes.is_empty()
            && let Err(err) = session.write_input(&bytes)
        {
            eprintln!("mina: mouse write failed: {err}");
        }
    }

    /// Look up and execute a keybinding for a press or repeat.
    ///
    /// Returns true when the event was consumed and must not be encoded and
    /// sent to the PTY. A binding with `consumed = false` executes its action
    /// but lets the key continue through normal encoding.
    fn handle_binding(
        &mut self,
        event_loop: &ActiveEventLoop,
        event: &winit::event::KeyEvent,
        composing: bool,
    ) -> bool {
        if composing || event.state == ElementState::Released {
            return false;
        }

        let key_event =
            winit_bridge::key_event_from_winit_composing(event, self.modifiers, composing);
        if std::env::var_os("MINA_KEY_DEBUG").is_some() {
            eprintln!("mina: key event {key_event:?}");
        }
        let (actions, flags, sequence) = {
            let Some(value) = self.config.keybinds.set.get_event(&key_event) else {
                return false;
            };
            match value {
                crate::input::binding::Value::Leaf(leaf) => {
                    (vec![leaf.action.clone()], leaf.flags, false)
                }
                crate::input::binding::Value::LeafChained(leaf) => {
                    (leaf.actions.clone(), leaf.flags, false)
                }
                crate::input::binding::Value::Leader(_) => {
                    (Vec::new(), crate::input::binding::Flags::default(), true)
                }
            }
        };

        if sequence {
            if self.reported_unsupported.insert("key sequence") {
                eprintln!("mina: keybinding sequences are not supported yet");
            }
            return true;
        }

        if std::env::var_os("MINA_KEY_DEBUG").is_some() {
            eprintln!("mina: keybinding -> {actions:?}");
        }

        let pasted;
        {
            let mut context = action::Context {
                config: &mut self.config,
                window: self.window.as_deref(),
                renderer: self.renderer.as_mut(),
                workspace: self.workspace.as_mut(),
                proxy: &self.proxy,
                event_loop,
                reported_unsupported: &mut self.reported_unsupported,
                pasted: false,
            };

            // `performable` bindings only fire when the action can actually do
            // something; otherwise the key falls through to normal encoding.
            if flags.performable && !actions.iter().all(|action| context.performable(action)) {
                return false;
            }

            for action in &actions {
                context.execute(action);
            }
            pasted = context.pasted;
        }

        // Paste traffic must swallow its release and auto-repeats, even when
        // the binding came from the user's configuration rather than the
        // host's fallback shortcut.
        if pasted && let PhysicalKey::Code(code) = event.physical_key {
            self.paste_release = Some(code);
        }

        flags.consumed
    }

    /// Recompute and store the pane layout for the current window size.
    fn update_layout(&mut self) {
        let (Some(workspace), Some(window)) = (&self.workspace, self.window.as_deref()) else {
            self.layout = None;
            return;
        };
        let size = window.inner_size();
        if size.width == 0 || size.height == 0 {
            return;
        }
        let show_bar =
            workspace::show_tab_bar(self.config.window.show_tab_bar, workspace.tab_count());
        self.layout = Some(workspace.layout(
            RectPx {
                x: 0,
                y: 0,
                width: size.width,
                height: size.height,
            },
            show_bar,
        ));
    }

    /// Resize every pane to match the window and refresh the stored layout.
    fn apply_layout(&mut self) {
        let (Some(workspace), Some(renderer), Some(window)) = (
            self.workspace.as_mut(),
            self.renderer.as_ref(),
            self.window.as_deref(),
        ) else {
            return;
        };
        action::apply_workspace_layout(workspace, renderer, window, &self.config);
        self.update_layout();
    }

    /// Handle exited child processes: close panes in a multi-pane workspace, or
    /// keep the lone pane open with a prompt when configured.
    fn handle_exited_panes(&mut self, event_loop: &ActiveEventLoop) {
        let Some(workspace) = self.workspace.as_mut() else {
            event_loop.exit();
            return;
        };

        let exited: Vec<PaneId> = workspace
            .sessions_mut()
            .filter_map(|(id, session)| session.try_wait().ok().flatten().map(|_| id))
            .collect();
        if exited.is_empty() {
            return;
        }

        let pane_count = workspace.sessions_mut().count();
        if pane_count == 1 && exited.len() == 1 {
            self.handle_child_exit(event_loop);
            return;
        }

        let mut closed = false;
        for id in exited {
            match workspace.close_pane_id(id) {
                CloseResult::Empty => {
                    event_loop.exit();
                    return;
                }
                CloseResult::Closed => closed = true,
                CloseResult::Unchanged => {}
            }
        }
        if closed {
            self.apply_layout();
            if let Some(window) = &self.window {
                window.request_redraw();
            }
        }
    }

    fn initialize(
        &self,
        event_loop: &ActiveEventLoop,
    ) -> Result<(Arc<Window>, Renderer, Workspace)> {
        // Resolve the backdrop before creating the window: the no-redirection
        // style can only be requested at creation time.
        let backdrop = BackdropOptions::from_config(&self.config);
        let title = self.config.window.title.as_deref().unwrap_or("Mina");
        let window_config = &self.config.window;
        // `window-width`/`window-height` are in cells, which needs the
        // renderer's cell size: start hidden, size the window, then show it.
        let sized_in_cells = window_config.width > 0 && window_config.height > 0;
        let mut attributes = Window::default_attributes()
            .with_title(title)
            .with_inner_size(LogicalSize::new(INITIAL_WIDTH, INITIAL_HEIGHT))
            .with_visible(!sized_in_cells)
            .with_decorations(window_config.decorations != WindowDecoration::None)
            .with_theme(window_theme(&self.config))
            .with_maximized(window_config.maximize);
        if let (Some(x), Some(y)) = (window_config.position_x, window_config.position_y) {
            attributes =
                attributes.with_position(PhysicalPosition::new(i32::from(x), i32::from(y)));
        }
        if window_config.fullscreen != ConfigFullscreen::False {
            // Windows has one fullscreen style; every variant is borderless.
            attributes = attributes.with_fullscreen(Some(Fullscreen::Borderless(None)));
        }
        // A DirectComposition visual must not share the window with DWM's
        // redirection surface, or pixels exposed by a resize stay black. This
        // has to be set when the window is created; Windows rejects the style
        // change afterwards. Only request it when the acrylic path is enabled,
        // because the opaque HWND swap chain still relies on redirection.
        #[cfg(windows)]
        let attributes = {
            use winit::platform::windows::WindowAttributesExtWindows;
            attributes.with_no_redirection_bitmap(backdrop.enabled)
        };
        let window = Arc::new(
            event_loop
                .create_window(attributes)
                .context("failed to create the window")?,
        );
        // winit disables IME by default on Windows and enables it on macOS.
        // Asking for it unconditionally makes composition events available on
        // every platform; the IME state machine suppresses preedit text from
        // the key path while a composition is active.
        window.set_ime_allowed(true);
        let renderer_config = RendererConfig::from_config(&self.config);
        let mut renderer = Renderer::new_configured(&window, backdrop, renderer_config)?;
        // Animations (the cursor trail) run at the display refresh rate.
        if let Some(millihertz) = window
            .current_monitor()
            .and_then(|monitor| monitor.refresh_rate_millihertz())
            .filter(|&millihertz| millihertz > 0)
        {
            renderer.set_frame_interval(Duration::from_secs_f64(1000.0 / f64::from(millihertz)));
        }
        if sized_in_cells {
            let columns = u16::try_from(window_config.width).unwrap_or(u16::MAX);
            let rows = u16::try_from(window_config.height).unwrap_or(u16::MAX);
            if let Some(size) = window.request_inner_size(grid_inner_size(&renderer, columns, rows))
            {
                let _ = renderer.resize(size.width, size.height);
            }
            window.set_visible(true);
        }
        let size = window.inner_size();
        let (cols, rows) = renderer.grid_size(size.width, size.height);
        let (cell_width, cell_height) = renderer.cell_size();
        let session = Session::spawn_with_config_command(
            cols,
            rows,
            cell_width,
            cell_height,
            self.proxy.clone(),
            &self.config,
            self.initial_command.as_deref(),
        )?;
        Ok((window, renderer, Workspace::new(session)))
    }
}

impl ApplicationHandler<SessionEvent> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }

        match self.initialize(event_loop) {
            Ok((window, renderer, mut workspace)) => {
                workspace.drain_all();
                self.window = Some(window);
                self.renderer = Some(renderer);
                self.workspace = Some(workspace);
                self.apply_layout();
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
                self.sync_cursor();
            }
            Err(err) => {
                eprintln!("mina: startup failed: {err:#}");
                event_loop.exit();
            }
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        // Drive touchpad momentum: wake when the gesture is released and then
        // once per inertia frame until the glide stops.
        let now = Instant::now();
        if self.scroller.next_wakeup().is_some_and(|at| at <= now) {
            let line_px = self.scroll_line_px();
            let steps = self.scroller.tick(line_px, now);
            self.apply_scroll(steps);
        }

        // Renderer animations (the cursor trail) ask for a redraw when their
        // next frame or debounce deadline arrives.
        let animation = self
            .renderer
            .as_ref()
            .and_then(Renderer::next_frame_deadline);
        if animation.is_some_and(|at| at <= now)
            && let Some(window) = &self.window
        {
            window.request_redraw();
        }
        let animation = animation.filter(|&at| at > now);

        let wakeup = match (self.scroller.next_wakeup(), animation) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        event_loop.set_control_flow(match wakeup {
            Some(at) => ControlFlow::WaitUntil(at),
            None => ControlFlow::Wait,
        });
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: SessionEvent) {
        match event {
            SessionEvent::Wakeup => {
                if let Some(workspace) = self.workspace.as_mut() {
                    let changed = workspace.drain_all();
                    if changed && self.config.terminal.scroll_to_bottom.output {
                        workspace.focused_mut().scroll_to_bottom();
                    }
                }
                self.handle_session_events();
                self.sync_cursor();
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
            }
            SessionEvent::Closed => {
                // Output can still be queued behind the EOF.
                if let Some(workspace) = self.workspace.as_mut() {
                    workspace.drain_all();
                }
                self.handle_session_events();
                self.handle_exited_panes(event_loop);
            }
            SessionEvent::Error(err) => {
                eprintln!("mina: PTY error: {err}");
            }
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _window_id: WindowId,
        event: WindowEvent,
    ) {
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::ModifiersChanged(modifiers) => {
                self.modifiers = modifiers.state();
            }
            WindowEvent::Resized(size) => {
                // Minimizing reports 0x0; resizing the grid then would
                // shrink the terminal and the shell to a single cell.
                if size.width == 0 || size.height == 0 {
                    return;
                }
                let Some(renderer) = self.renderer.as_mut() else {
                    return;
                };
                if let Err(err) = renderer.resize(size.width, size.height) {
                    eprintln!("mina: resize failed: {err:#}");
                    return;
                }
                self.apply_layout();
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
            }
            WindowEvent::Focused(focused) => {
                self.focused = focused;
                if focused {
                    self.clear_bell_title();
                }
                // A composition cannot survive focus loss; clear it so a
                // stale preedit does not suppress typing after refocus.
                if !focused {
                    self.ime.reset();
                    self.paste_release = None;
                }
                let Some(workspace) = self.workspace.as_mut() else {
                    return;
                };
                let session = workspace.focused_mut();
                if !session.terminal().modes.get(Mode::FocusEvent) {
                    return;
                }
                let mut bytes = Vec::with_capacity(3);
                focus::encode(
                    if focused {
                        focus::Event::Gained
                    } else {
                        focus::Event::Lost
                    },
                    &mut bytes,
                );
                if let Err(err) = session.write_input(&bytes) {
                    eprintln!("mina: focus write failed: {err}");
                }
            }
            WindowEvent::CursorEntered { .. } => {
                self.cursor_inside = true;
                // The pointer can re-enter on a different cell; forget the
                // previous report so the next motion is not de-duplicated
                // against a position from before the leave.
                self.last_mouse_cell = None;
            }
            WindowEvent::CursorLeft { .. } => {
                self.cursor_inside = false;
                self.last_mouse_cell = None;
                // Deliberately send no motion here. Motion while the pointer
                // is outside the window is not terminal input, and some
                // platforms keep delivering it during a drag. Button release
                // events still arrive and are handled normally.
            }
            WindowEvent::CursorMoved { position, .. } => {
                self.show_cursor_after_typing();
                self.mouse_position = position;
                if !self.cursor_inside {
                    return;
                }
                let button = self.pressed_buttons.first().copied();
                self.write_mouse(mouse::Action::Motion, button);
            }
            WindowEvent::MouseInput { state, button, .. } => {
                let Some(button) = winit_bridge::mouse_button_from_winit(button) else {
                    return;
                };
                match state {
                    ElementState::Pressed => {
                        if let (Some(workspace), Some(layout)) =
                            (self.workspace.as_mut(), self.layout.as_ref())
                        {
                            let x = self.mouse_position.x as u32;
                            let y = self.mouse_position.y as u32;
                            if let Some(id) = workspace.pane_at(layout, x, y) {
                                workspace.focus(id);
                            }
                        }
                        if !self.pressed_buttons.contains(&button) {
                            self.pressed_buttons.push(button);
                        }
                    }
                    ElementState::Released => self.pressed_buttons.retain(|&b| b != button),
                }
                self.write_mouse(winit_bridge::mouse_action_from_winit(state), Some(button));
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let delta = winit_bridge::scroll_delta(delta, INVERT_SCROLL);
                let line_px = self.scroll_line_px();
                let steps = self.scroller.scroll(delta, line_px, Instant::now());
                self.apply_scroll(steps);
            }
            WindowEvent::KeyboardInput {
                event,
                is_synthetic,
                ..
            } => {
                if std::env::var_os("MINA_KEY_DEBUG").is_some() {
                    eprintln!(
                        "mina: key state={:?} logical={:?} physical={:?} mods={:?} text={:?}",
                        event.state,
                        event.logical_key,
                        event.physical_key,
                        self.modifiers,
                        event.text
                    );
                }
                if is_synthetic {
                    return;
                }

                // The child has exited and the window waits for any key.
                if self.awaiting_close {
                    if event.state == ElementState::Pressed {
                        event_loop.exit();
                    }
                    return;
                }
                self.clear_bell_title();

                // Swallow the matching release and any auto-repeats. Otherwise
                // Kitty keyboard reporting would see a release without the
                // press, and legacy encoding could turn a held shortcut into
                // a stream of control bytes. This runs before binding lookup so
                // a paste binding's release is swallowed too.
                if let PhysicalKey::Code(code) = event.physical_key
                    && self.paste_release == Some(code)
                    && (event.state == ElementState::Released || event.repeat)
                {
                    if event.state == ElementState::Released {
                        self.paste_release = None;
                    }
                    return;
                }

                let composing = self.ime.composing();

                // Configured keybindings take precedence over key encoding.
                if self.handle_binding(event_loop, &event, composing) {
                    return;
                }

                // Host-level clipboard binding fallback. Its bytes are paste
                // traffic, so they never go through key encoding.
                if let Some(code) = winit_bridge::paste_shortcut_key(&event, self.modifiers) {
                    if self.paste_clipboard() {
                        self.paste_release = Some(code);
                    }
                    return;
                }

                let Some(session) = self.workspace.as_mut().map(Workspace::focused_mut) else {
                    return;
                };
                let options = key_encode::Options::from_terminal(session.terminal());
                let bytes =
                    winit_bridge::encode_key_composing(&event, self.modifiers, options, composing);
                if bytes.is_empty() {
                    return;
                }
                // `scroll-to-bottom = keystroke` (the default) returns typing
                // to the live screen.
                self.scroller.cancel();
                if self.config.terminal.scroll_to_bottom.keystroke
                    && session.scroll_to_bottom()
                    && let Some(window) = &self.window
                {
                    window.request_redraw();
                }
                if let Err(err) = session.write_input(&bytes) {
                    eprintln!("mina: key write failed: {err}");
                } else {
                    self.hide_cursor_for_typing();
                }
            }
            WindowEvent::Ime(event) => {
                let Some(text) = self.ime.update(&event) else {
                    return;
                };
                if text.is_empty() {
                    return;
                }
                // IME commits are terminal text input, not key events and not
                // paste data. Write them once, directly, without sanitizing
                // (which is paste-specific) or key encoding (which would
                // synthesize a physical-key sequence).
                let Some(session) = self.workspace.as_mut().map(Workspace::focused_mut) else {
                    return;
                };
                if let Err(err) = session.write_input(text.as_bytes()) {
                    eprintln!("mina: IME commit write failed: {err}");
                }
            }
            WindowEvent::RedrawRequested => {
                self.update_layout();
                let (Some(renderer), Some(workspace)) =
                    (self.renderer.as_mut(), self.workspace.as_ref())
                else {
                    return;
                };
                let focused = workspace.focused();
                if focused.viewport_generation() != self.rendered_viewport {
                    self.rendered_viewport = focused.viewport_generation();
                    renderer.reset_cursor_trail();
                }
                let Some(layout) = self.layout.as_ref() else {
                    return;
                };
                let focused_id = workspace.focused_id();
                let mut panes = Vec::with_capacity(layout.panes.len());
                for pane in &layout.panes {
                    let Some(session) = workspace.session(pane.id) else {
                        continue;
                    };
                    panes.push(PaneFrame {
                        state: session.render_state(),
                        generation: session.render_generation(),
                        rect: surface_rect(pane.rect),
                        focused: pane.id == focused_id,
                    });
                }
                let bg = self.config.colors.background;
                let clear_rgb = [bg.r, bg.g, bg.b];
                let tab_bar = layout.tab_bar.as_ref().map(|bar| TabBarFrame {
                    rect: surface_rect(bar.rect),
                    tabs: bar.tabs.iter().copied().map(surface_rect).collect(),
                    active: bar.active,
                    inactive: dim_rgb(clear_rgb, 0.72),
                    active_color: clear_rgb,
                });
                if let Err(err) = renderer.render_panes(&panes, tab_bar.as_ref(), clear_rgb) {
                    eprintln!("mina: render failed: {err:#}");
                }
            }
            _ => {}
        }
    }
}

fn surface_rect(rect: RectPx) -> SurfaceRect {
    SurfaceRect {
        x: rect.x,
        y: rect.y,
        width: rect.width,
        height: rect.height,
    }
}

/// Scale each channel toward black by `factor` in `0.0..=1.0`.
fn dim_rgb(rgb: [u8; 3], factor: f32) -> [u8; 3] {
    rgb.map(|channel| ((f32::from(channel)) * factor).round() as u8)
}

/// The window inner size that fits a `columns` x `rows` grid plus padding.
fn grid_inner_size(renderer: &Renderer, columns: u16, rows: u16) -> PhysicalSize<u32> {
    let (cell_width, cell_height) = renderer.cell_size();
    let padding = renderer.padding_insets();
    PhysicalSize::new(
        u32::from(columns.max(1)) * cell_width + padding.left + padding.right,
        u32::from(rows.max(1)) * cell_height + padding.top + padding.bottom,
    )
}

/// Play the OS alert sound (`bell-features = system`).
fn system_bell() {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::System::Diagnostics::Debug::MessageBeep;
        use windows::Win32::UI::WindowsAndMessaging::MB_OK;
        let _ = MessageBeep(MB_OK);
    }
}

/// Map `window-theme` to the window chrome theme. `auto` and `ghostty`
/// follow the terminal background's luminance like Ghostty; `system` leaves
/// it to the OS.
fn window_theme(config: &Config) -> Option<Theme> {
    match config.window.theme {
        WindowTheme::Light => Some(Theme::Light),
        WindowTheme::Dark => Some(Theme::Dark),
        WindowTheme::System => None,
        WindowTheme::Auto | WindowTheme::Ghostty => {
            let bg = config.colors.background;
            let luminance =
                0.2126 * f64::from(bg.r) + 0.7152 * f64::from(bg.g) + 0.0722 * f64::from(bg.b);
            Some(if luminance > 127.5 {
                Theme::Light
            } else {
                Theme::Dark
            })
        }
    }
}
