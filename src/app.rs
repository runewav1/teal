//! Cross-platform application host.
//!
//! The window and event loop come from `winit`; the drawable surface is
//! provided by a platform renderer backend. The terminal session owns the
//! terminal, VT stream, render state, and PTY. PTY output arrives as a user
//! event and is drained on the event-loop thread.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalPosition, PhysicalSize};
use winit::event::{ElementState, MouseScrollDelta, TouchPhase, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::{ModifiersState, PhysicalKey};
use winit::window::{CursorIcon, Fullscreen, Theme, UserAttentionType, Window, WindowId};

use crate::action;
use crate::config::Config;
use crate::config::terminal::CopyOnSelect;
use crate::config::watch::ConfigWatch;
use crate::config::window::{Fullscreen as ConfigFullscreen, WindowTheme};
use crate::effects::HostEvent;
use crate::input::binding::{Action, Value};
use crate::input::{cursor, ime, key, mouse, mouse_encode, scroll, winit_bridge};
use crate::renderer::{BackdropOptions, Insets, PaneFrame, Renderer, RendererConfig, SurfaceRect};
use crate::session::{Session, SessionEvent};
use crate::terminal::focus;
use crate::terminal::modes::Mode;
use crate::terminal::mouse::Event as MouseEvent;
use crate::terminal::point::Coordinate;
use crate::terminal::screen_set::Key as ScreenKey;
use crate::terminal::selection_gesture::{AutoscrollTick, Geometry, Timestamp};
use crate::workspace::layout::{Divider, FloatDrag};
use crate::workspace::motion::{ClosedPane, FontMotion, LayoutMotion, PaneExit, PaneVisual};
use crate::workspace::{self, CloseResult, ContentLayout, PaneId, RectPx, TabId, Workspace};

mod drag_out;
mod file_drop;
pub(crate) mod pane_spawn;
mod viewer;

const INITIAL_WIDTH: f64 = 960.0;
const INITIAL_HEIGHT: f64 = 600.0;

/// Reverse the OS scroll direction. `false` follows the OS setting, so a
/// touchpad configured for natural scrolling scrolls naturally.
const INVERT_SCROLL: bool = false;

/// macOS delivers its own momentum events, so inertia would double them.
const SCROLL_INERTIA: bool = !cfg!(target_os = "macos");
/// Bound the PTY work done by one wheel event or inertia tick.
const MAX_WHEEL_REPORTS_PER_AXIS: usize = 256;

/// Hit width of the custom window-resize border, in logical pixels.
const WINDOW_RESIZE_BORDER: f64 = 4.0;
/// Height of the invisible top drag band, including the resize border. The
/// band above `WINDOW_RESIZE_BORDER` moves the window; nothing is drawn.
const WINDOW_DRAG_TOP: f64 = 10.0;
/// Smallest outer window size accepted by a custom resize.
const MIN_WINDOW_WIDTH: u32 = 320;
const MIN_WINDOW_HEIGHT: u32 = 200;
/// Maximum gap between two clicks in the drag band that counts as a
/// double-click.
const CHROME_DOUBLE_CLICK: Duration = Duration::from_millis(400);
/// Wait for the last write or rename in an editor save.
const CONFIG_SAVE_QUIET: Duration = Duration::from_millis(200);

#[cfg(windows)]
fn selection_click_interval() -> u32 {
    // SAFETY: GetDoubleClickTime reads a system setting and takes no arguments.
    unsafe { windows::Win32::UI::Input::KeyboardAndMouse::GetDoubleClickTime() }
}

#[cfg(not(windows))]
fn selection_click_interval() -> u32 {
    500
}

/// Whether the compositor should blur behind the window right now.
///
/// The blur request is independent from the terminal clear opacity: it is only
/// meaningful while the backdrop is enabled, and it is dropped while the
/// window is unfocused unless the configuration keeps it (`background-blur-unfocused`).
#[cfg(target_os = "linux")]
fn backdrop_blur_wanted(options: BackdropOptions, focused: bool) -> bool {
    options.enabled && (focused || options.keep_unfocused)
}

fn pane_pointer_point(position: PhysicalPosition<f64>) -> Option<(u32, u32)> {
    let valid = |axis: f64| (0.0..=f64::from(u32::MAX)).contains(&axis);
    (valid(position.x) && valid(position.y)).then_some((position.x as u32, position.y as u32))
}

#[test]
fn pane_hit_test_coordinates_do_not_snap_outside_pointer_to_origin() {
    assert_eq!(
        pane_pointer_point(PhysicalPosition::new(8.5, 20.0)),
        Some((8, 20))
    );
    assert_eq!(pane_pointer_point(PhysicalPosition::new(-0.5, 20.0)), None);
    assert_eq!(
        pane_pointer_point(PhysicalPosition::new(8.5, f64::NAN)),
        None
    );
}

fn wheel_zoom_steps(remainder: &mut f64, delta: MouseScrollDelta, dpi: f64) -> f32 {
    let notches = match delta {
        MouseScrollDelta::LineDelta(_, y) => f64::from(y),
        MouseScrollDelta::PixelDelta(position) => position.y / (40.0 * dpi),
    };
    if !notches.is_finite() {
        return 0.0;
    }
    let accumulated = *remainder + notches.clamp(-8.0, 8.0);
    let whole = accumulated.trunc();
    *remainder = accumulated - whole;
    whole as f32
}

#[test]
fn wheel_zoom_accumulates_partial_deltas_and_ignores_horizontal_input() {
    let mut rest = 0.0;
    let line = |y| MouseScrollDelta::LineDelta(0.0, y);
    let pixel = |x, y| MouseScrollDelta::PixelDelta(PhysicalPosition::new(x, y));
    assert_eq!(wheel_zoom_steps(&mut rest, line(0.5), 1.0), 0.0);
    assert_eq!(wheel_zoom_steps(&mut rest, pixel(0.0, 40.0), 2.0), 1.0);
    assert_eq!(wheel_zoom_steps(&mut rest, pixel(80.0, 0.0), 2.0), 0.0);
    assert_eq!(wheel_zoom_steps(&mut rest, line(-2.0), 1.0), -2.0);
    assert_eq!(wheel_zoom_steps(&mut rest, line(f32::NAN), 1.0), 0.0);
    assert_eq!(wheel_zoom_steps(&mut rest, line(100.0), 1.0), 8.0);
}

enum PaneDrag {
    Float(FloatDrag),
    Tiled {
        grips: [Option<(Divider, f32)>; 2],
        origin: [f64; 2],
    },
}

impl PaneDrag {
    fn resizes(&self) -> bool {
        match self {
            Self::Float(drag) => drag.is_resize(),
            Self::Tiled { .. } => true,
        }
    }

    fn cursor(&self) -> CursorIcon {
        match self {
            Self::Float(drag) => resize_cursor(drag.edges).unwrap_or(CursorIcon::Grabbing),
            Self::Tiled { grips, .. } => resize_cursor(grips.map(|grip| i32::from(grip.is_some())))
                .unwrap_or(CursorIcon::Default),
        }
    }
}

/// A manual window resize begun on a border or corner of the client-side
/// frame. Windows uses the native resize loop (`Window::drag_resize_window`);
/// this drives the resize on platforms where that is unavailable.
struct WindowResize {
    edges: [i32; 2],
    start_cursor: PhysicalPosition<f64>,
    start_outer: PhysicalPosition<i32>,
    start_size: PhysicalSize<u32>,
}

impl WindowResize {
    fn begin(window: &Window, cursor: PhysicalPosition<f64>) -> Option<Self> {
        if window.fullscreen().is_some() || window.is_maximized() {
            return None;
        }
        let start_size = window.outer_size();
        let border = WINDOW_RESIZE_BORDER * window.scale_factor();
        let edges = resize_edges(start_size, cursor, border);
        if edges == [0, 0] {
            return None;
        }
        Some(Self {
            edges,
            start_cursor: cursor,
            start_outer: window.outer_position().ok()?,
            start_size,
        })
    }

    fn sample(&self, cursor: PhysicalPosition<f64>) -> (PhysicalPosition<i32>, PhysicalSize<u32>) {
        let dx = (cursor.x - self.start_cursor.x).round() as i32;
        let dy = (cursor.y - self.start_cursor.y).round() as i32;
        let (x, width) = resize_axis(
            self.start_outer.x,
            self.start_size.width as i32,
            dx,
            self.edges[0],
            MIN_WINDOW_WIDTH as i32,
        );
        let (y, height) = resize_axis(
            self.start_outer.y,
            self.start_size.height as i32,
            dy,
            self.edges[1],
            MIN_WINDOW_HEIGHT as i32,
        );
        (
            PhysicalPosition::new(x, y),
            PhysicalSize::new(width.max(1) as u32, height.max(1) as u32),
        )
    }
}

/// Apply one axis of a window resize, keeping the opposite edge anchored.
fn resize_axis(start: i32, size: i32, delta: i32, edge: i32, minimum: i32) -> (i32, i32) {
    // A collapsed (0-sized) axis has no opposite edge to hold; leave it alone.
    if size <= 0 {
        return (start, size);
    }
    match edge {
        -1 => {
            // The left/top edge moves; the right/bottom edge stays put and the
            // minimum size clamps how far the moving edge may travel. A window
            // already below the minimum does not move its leading edge.
            if size <= minimum {
                return (start, size);
            }
            let max_start = start + size - minimum;
            let new_start = (start + delta).min(max_start);
            (new_start, start + size - new_start)
        }
        1 => (start, (size + delta).max(minimum)),
        _ => (start, size),
    }
}

fn resize_edges(size: PhysicalSize<u32>, cursor: PhysicalPosition<f64>, border: f64) -> [i32; 2] {
    let edge = |value: f64, extent: f64| {
        if value < border {
            -1
        } else if value > extent - border {
            1
        } else {
            0
        }
    };
    [
        edge(cursor.x, f64::from(size.width)),
        edge(cursor.y, f64::from(size.height)),
    ]
}

const fn resize_cursor(edges: [i32; 2]) -> Option<CursorIcon> {
    match edges {
        [0, 0] => None,
        [0, _] => Some(CursorIcon::NsResize),
        [_, 0] => Some(CursorIcon::EwResize),
        [-1, -1] | [1, 1] => Some(CursorIcon::NwseResize),
        _ => Some(CursorIcon::NeswResize),
    }
}

#[cfg(windows)]
const fn resize_direction(edges: [i32; 2]) -> Option<winit::window::ResizeDirection> {
    use winit::window::ResizeDirection;
    match edges {
        [0, 0] => None,
        [0, -1] => Some(ResizeDirection::North),
        [0, 1] => Some(ResizeDirection::South),
        [-1, 0] => Some(ResizeDirection::West),
        [1, 0] => Some(ResizeDirection::East),
        [-1, -1] => Some(ResizeDirection::NorthWest),
        [1, -1] => Some(ResizeDirection::NorthEast),
        [-1, 1] => Some(ResizeDirection::SouthWest),
        [1, 1] => Some(ResizeDirection::SouthEast),
        _ => None,
    }
}

#[test]
fn window_resize_keeps_the_opposite_edge_fixed() {
    assert_eq!(resize_axis(100, 800, -50, -1, 320), (50, 850));
    assert_eq!(resize_axis(100, 800, 50, -1, 320), (150, 750));
    assert_eq!(resize_axis(100, 800, 50, 1, 320), (100, 850));
    assert_eq!(resize_axis(100, 800, -500, 1, 320), (100, 320));
    // The moving edge cannot cross the minimum-size limit.
    assert_eq!(resize_axis(100, 800, 900, -1, 320), (580, 320));
    assert_eq!(resize_axis(0, 0, -10, -1, 320), (0, 0));
}

#[test]
fn window_resize_edges_and_cursor() {
    let size = PhysicalSize::new(800, 600);
    let at = |x, y| resize_edges(size, PhysicalPosition::new(x, y), 6.0);
    assert_eq!(at(400.0, 300.0), [0, 0]);
    assert_eq!(at(2.0, 2.0), [-1, -1]);
    assert_eq!(at(798.0, 300.0), [1, 0]);
    assert_eq!(at(400.0, 598.0), [0, 1]);
    assert_eq!(resize_cursor([0, 0]), None);
    assert_eq!(resize_cursor([-1, 0]), Some(CursorIcon::EwResize));
    assert_eq!(resize_cursor([0, 1]), Some(CursorIcon::NsResize));
    assert_eq!(resize_cursor([-1, 1]), Some(CursorIcon::NeswResize));
    assert_eq!(resize_cursor([1, 1]), Some(CursorIcon::NwseResize));
}

#[cfg(windows)]
#[test]
fn window_resize_direction_maps_edges() {
    use winit::window::ResizeDirection;
    assert_eq!(resize_direction([0, 0]), None);
    assert_eq!(resize_direction([-1, 0]), Some(ResizeDirection::West));
    assert_eq!(resize_direction([1, 0]), Some(ResizeDirection::East));
    assert_eq!(resize_direction([0, -1]), Some(ResizeDirection::North));
    assert_eq!(resize_direction([0, 1]), Some(ResizeDirection::South));
    assert_eq!(resize_direction([-1, -1]), Some(ResizeDirection::NorthWest));
    assert_eq!(resize_direction([1, -1]), Some(ResizeDirection::NorthEast));
    assert_eq!(resize_direction([-1, 1]), Some(ResizeDirection::SouthWest));
    assert_eq!(resize_direction([1, 1]), Some(ResizeDirection::SouthEast));
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ScrollRoute {
    Mouse,
    Alternate,
    Viewport,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct MouseReportContext {
    mode: MouseEvent,
    format: crate::terminal::mouse::Format,
    mods: crate::input::key_mods::Mods,
    action: mouse::Action,
    button: Option<mouse::Button>,
    rect: RectPx,
    size: mouse_encode::Size,
}

/// Run the application event loop.
pub fn run() -> Result<()> {
    run_with_config_args(&[], None)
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
    run_event_loop(build_event_loop()?, config, command, None)
}

enum InitialPane {
    Remote(
        crate::remote::Target,
        Option<crate::attachment::SessionName>,
    ),
    SessionEditor(Option<String>),
}

pub(crate) fn run_session_editor(host: Option<&str>) -> Result<()> {
    run_event_loop(
        build_event_loop()?,
        Config::load(),
        None,
        Some(InitialPane::SessionEditor(host.map(str::to_owned))),
    )
}

pub(crate) fn run_remote(
    target: crate::remote::Target,
    id: Option<crate::attachment::SessionName>,
) -> Result<()> {
    run_event_loop(
        build_event_loop()?,
        Config::load(),
        None,
        Some(InitialPane::Remote(target, id)),
    )
}

/// Load the GUI configuration while setting up the native event loop.
pub fn run_with_config_args(args: &[String], command: Option<Vec<String>>) -> Result<()> {
    let mut config = Config::default();
    config.load_default_files();
    config.load_pending_includes();
    let before = config.diagnostics().len();
    config.load_cli_args(args);
    config.load_pending_includes();
    let errors = &config.diagnostics()[before..];
    if !errors.is_empty() {
        let message = errors
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        anyhow::bail!("{message}");
    }
    config.finalize();
    debug!(App, "starting pid {} args={args:?}", std::process::id());
    let event_loop = build_event_loop()?;
    run_event_loop(event_loop, config, command, None)
}

fn build_event_loop() -> Result<EventLoop<SessionEvent>> {
    if let Err(err) = crate::config::file::ensure_user_dirs() {
        warn!("could not create the user data directory: {err}");
    }
    EventLoop::<SessionEvent>::with_user_event()
        .build()
        .context("failed to create the event loop")
}

fn run_event_loop(
    event_loop: EventLoop<SessionEvent>,
    config: Config,
    command: Option<Vec<String>>,
    initial_pane: Option<InitialPane>,
) -> Result<()> {
    debug!(App, "starting event loop");
    for diagnostic in config.diagnostics() {
        warn!("config: {diagnostic}");
    }

    event_loop.set_control_flow(ControlFlow::Wait);

    let proxy = event_loop.create_proxy();
    let control = match crate::control::Server::start(proxy.clone(), initial_pane.is_none()) {
        Ok(server) => Some(server),
        Err(err) => {
            warn!("could not start CLI control: {err}");
            None
        }
    };
    let mut app = App::new(proxy, config, command);
    app.can_detach = control.is_some() && initial_pane.is_none();
    app.initial_pane = initial_pane;
    event_loop
        .run_app(&mut app)
        .context("event loop terminated with an error")?;
    app.startup_error.map_or(Ok(()), Err)
}

struct LinkHover {
    pane: PaneId,
    point: Coordinate,
    generation: u64,
    openable: bool,
}

struct LinkPress {
    pane: PaneId,
    point: Coordinate,
    url: String,
    canceled: bool,
}

struct App {
    pane_spawner: pane_spawn::PaneSpawner,
    config_generation: u64,
    // Fields drop in declaration order. The renderer owns a native graphics
    // surface for the window, so it must be released before the window itself.
    renderer: Option<Renderer>,
    desktop_drag: crate::drag::Desktop,
    drag_out: Option<drag_out::Gesture>,
    window: Option<Arc<Window>>,
    can_detach: bool,
    detached_size: Option<PhysicalSize<u32>>,
    workspace: Option<Workspace>,
    /// Last computed pane layout for hit-testing and mouse encoding.
    layout: Option<ContentLayout>,
    layout_motion: Option<LayoutMotion>,
    motion_frame_at: Option<Instant>,
    terminal_frame_at: Option<Instant>,
    motion_interval: Duration,
    presented_motion: Option<ContentLayout>,
    pane_exits: Vec<PaneExit>,
    font_motion: Option<FontMotion>,
    pending_font_zoom: Option<action::FontZoom>,
    wheel_zoom_remainder: f64,
    pane_drag: Option<PaneDrag>,
    /// Active border/corner drag for a client-side window frame.
    window_resize: Option<WindowResize>,
    /// Time of the last click in the client chrome, for double-click maximize.
    last_chrome_click: Option<Instant>,
    /// Whether the pointer is currently over a window-resize edge, so leaving
    /// the edge can restore the terminal's cursor icon.
    hover_resize: bool,
    /// Whether the window has no native frame, so Teal must resize it.
    client_side: bool,
    /// Whether the window has an invisible top drag band.
    client_chrome: bool,
    /// The loaded configuration, shared by the renderer and host.
    config: Config,
    config_watch: Option<ConfigWatch>,
    config_reload_at: Option<Instant>,
    /// Initial command from `-e`, if any.
    initial_command: Option<Vec<String>>,
    initial_pane: Option<InitialPane>,
    startup_error: Option<anyhow::Error>,
    proxy: winit::event_loop::EventLoopProxy<SessionEvent>,
    modifiers: ModifiersState,
    mouse_position: PhysicalPosition<f64>,
    file_drag: file_drop::Drag,
    link_hover: Option<LinkHover>,
    viewer: Option<viewer::Viewer>,
    viewer_loader: viewer::Loader,
    viewer_presented: bool,
    image_hover: bool,
    link_press: Option<LinkPress>,
    /// The pane that owns the held left button during local text selection.
    selection_pane: Option<PaneId>,
    selection_clock: Instant,
    /// Buttons currently held, in press order.
    pressed_buttons: Vec<mouse::Button>,
    /// Last cell reported to the PTY, for motion de-duplication.
    last_mouse_cell: Option<Coordinate>,
    last_mouse_context: Option<MouseReportContext>,
    mouse_report_bytes: Vec<u8>,
    /// True while the pointer is inside the window.
    cursor_inside: bool,
    /// The cursor icon currently installed on the window.
    cursor_icon: CursorIcon,
    /// IME enablement and preedit state.
    ime: ime::State,
    /// Consumed presses, with a flag for one-shot clipboard shortcuts.
    consumed_keys: HashMap<PhysicalKey, bool>,
    key_bytes: Vec<u8>,
    /// Previous wheel event time, for `TEAL_DEBUG=scroll` inter-arrival logs.
    last_scroll_at: Option<Instant>,
    /// Wheel/touchpad accumulation and momentum.
    scroller: scroll::Scroller,
    scroll_route: ScrollRoute,
    /// Unsupported action kinds that have already been logged.
    reported_unsupported: HashSet<&'static str>,
    /// Whether `mouse-hide-while-typing` currently hides the pointer.
    cursor_hidden: bool,
    /// Whether the window has keyboard focus.
    focused: bool,
    /// Whether `bell-features = title` currently marks the title.
    bell_in_title: bool,
    /// The child exited and the window stays open until a key is pressed
    /// (`wait-after-command`, or an abnormal exit).
    awaiting_close: bool,
    /// Content changed since the last Present; coalesced to the refresh rate.
    content_redraw: bool,
}

impl App {
    fn new(
        proxy: winit::event_loop::EventLoopProxy<SessionEvent>,
        config: Config,
        initial_command: Option<Vec<String>>,
    ) -> Self {
        if crate::diag::enabled(crate::diag::Topic::Input) {
            use crate::input::binding::Trigger;
            debug!(
                Input,
                "keybinds loaded: {} bindings",
                config.keybinds.set.bindings.len()
            );
            for probe in [
                "ctrl+shift+o",
                "ctrl+shift+e",
                "alt+o",
                "ctrl+shift+t",
                "ctrl+tab",
            ] {
                let Ok(trigger) = Trigger::parse(probe) else {
                    debug!(Input, "keybind probe {probe}: parse failed");
                    continue;
                };
                let action = config
                    .keybinds
                    .set
                    .bindings
                    .get(&trigger)
                    .and_then(Value::as_leaf)
                    .map(|leaf| format!("{:?}", leaf.action));
                debug!(Input, "keybind probe {probe}: {action:?}");
            }
        }

        let mut scroller = scroll::Scroller::new(SCROLL_INERTIA);
        scroller.set_multipliers(
            config.mouse.scroll_multiplier.precise,
            config.mouse.scroll_multiplier.discrete,
        );
        let client_side = config.window.decorations.client_side();
        let client_chrome = config.window.decorations.client_chrome();
        let config_proxy = proxy.clone();
        let config_watch = ConfigWatch::new(move || {
            let _ = config_proxy.send_event(SessionEvent::ConfigChanged);
        })
        .inspect_err(|error| warn!("cannot start the config watcher: {error}"))
        .ok()
        .map(|mut watcher| {
            watcher.update(config.source_paths());
            watcher
        });
        if config_watch.is_some() {
            debug!(
                Config,
                "watching {} configuration sources",
                config.source_paths().count()
            );
        }
        let config_reload_at = (config_watch.is_some() && config.sources_changed())
            .then(|| Instant::now() + CONFIG_SAVE_QUIET);
        Self {
            pane_spawner: pane_spawn::PaneSpawner::default(),
            config_generation: 0,
            window: None,
            can_detach: false,
            detached_size: None,
            renderer: None,
            desktop_drag: Default::default(),
            drag_out: None,
            workspace: None,
            layout: None,
            layout_motion: None,
            motion_frame_at: None,
            terminal_frame_at: None,
            motion_interval: Duration::from_millis(16),
            presented_motion: None,
            pane_exits: Vec::new(),
            font_motion: None,
            pending_font_zoom: None,
            wheel_zoom_remainder: 0.0,
            pane_drag: None,
            window_resize: None,
            last_chrome_click: None,
            hover_resize: false,
            client_side,
            client_chrome,
            config,
            config_watch,
            config_reload_at,
            initial_command,
            initial_pane: None,
            startup_error: None,
            proxy,
            modifiers: ModifiersState::empty(),
            mouse_position: PhysicalPosition::new(0.0, 0.0),
            file_drag: Default::default(),
            selection_pane: None,
            selection_clock: Instant::now(),
            pressed_buttons: Vec::new(),
            last_mouse_cell: None,
            last_mouse_context: None,
            mouse_report_bytes: Vec::new(),
            // Assume the pointer starts inside so the first motion report is
            // not lost on platforms that do not synthesize CursorEntered for
            // a window created under the pointer.
            cursor_inside: true,
            link_hover: None,
            viewer: None,
            viewer_loader: Default::default(),
            viewer_presented: false,
            image_hover: false,
            link_press: None,
            cursor_icon: CursorIcon::Default,
            ime: ime::State::new(),
            consumed_keys: HashMap::new(),
            key_bytes: Vec::new(),
            last_scroll_at: None,
            scroller,
            scroll_route: ScrollRoute::Viewport,
            reported_unsupported: HashSet::new(),
            cursor_hidden: false,
            focused: true,
            bell_in_title: false,
            awaiting_close: false,
            content_redraw: false,
        }
    }

    fn reload_config(&mut self) {
        self.config_reload_at = None;
        debug!(Config, "reloading configuration");
        let next = self.config.reloaded();
        if let Some(watcher) = &mut self.config_watch {
            // Keep watching newly referenced files even if this save is rejected.
            watcher.update(next.source_paths());
            if next.sources_changed() {
                self.config_reload_at = Some(Instant::now() + CONFIG_SAVE_QUIET);
                return;
            }
        }
        if !next.diagnostics().is_empty() {
            for diagnostic in next.diagnostics() {
                warn!("config reload rejected: {diagnostic}");
            }
            return;
        }

        if let Some(renderer) = &mut self.renderer {
            if let Err(error) = renderer.apply_config(RendererConfig::from_config(&next)) {
                warn!("config reload rejected: {error:#}");
                return;
            }
            let backdrop = BackdropOptions::from_config(&next);
            renderer.update_backdrop_material(backdrop);
            // Re-evaluate the compositor blur request from the new options and
            // the window's current focus. Blur is enabled per-frame, so this
            // also covers toggling `background-blur` at runtime.
            #[cfg(target_os = "linux")]
            if let Some(window) = &self.window {
                window.set_blur(backdrop_blur_wanted(backdrop, self.focused));
            }
        }
        self.clear_link_hover();
        #[cfg(windows)]
        if let Some(window) = &self.window {
            use winit::platform::windows::WindowExtWindows;
            if self.client_side && self.config.window.shadow != next.window.shadow {
                window.set_undecorated_shadow(next.window.shadow);
            }
            if self.config.window.corners != next.window.corners {
                window.set_corner_preference(window_corners(&next));
            }
        }
        self.config = next;
        debug!(Config, "reloaded configuration");
        self.config_generation = self.config_generation.wrapping_add(1);
        if let Some(workspace) = &mut self.workspace {
            for (_, session) in workspace.sessions_mut() {
                session.apply_config(&self.config);
            }
        }
        if let Some(window) = &self.window {
            window.set_theme(window_theme(&self.config));
        }
        self.scroller.cancel();
        self.scroller.set_multipliers(
            self.config.mouse.scroll_multiplier.precise,
            self.config.mouse.scroll_multiplier.discrete,
        );
        self.wheel_zoom_remainder = 0.0;
        self.refresh_title();
        self.apply_layout();
        self.sync_cursor();
        self.request_content_redraw();
    }

    /// Request a redraw immediately, or schedule one at the next refresh slot.
    fn request_content_redraw(&mut self) {
        let Some(window) = &self.window else {
            return;
        };
        self.content_redraw = true;
        let due = self
            .renderer
            .as_ref()
            .is_none_or(|renderer| renderer.next_content_frame_at() <= Instant::now());
        if due {
            window.request_redraw();
        }
    }

    /// Whether every visible pane is holding its frame for synchronized output.
    fn all_panes_held(&self) -> bool {
        let (Some(workspace), Some(layout)) = (self.workspace.as_ref(), self.layout.as_ref())
        else {
            return false;
        };
        let mut visible = 0;
        for pane in &layout.panes {
            if pane.rect.width == 0 || pane.rect.height == 0 {
                continue;
            }
            let Some(session) = workspace.session(pane.id) else {
                continue;
            };
            if !session.render_held() {
                return false;
            }
            visible += 1;
        }
        visible > 0
    }

    /// Whether mouse events go to the program, Ghostty's
    /// `Surface.isMouseReporting` plus the shift override: holding shift
    /// keeps the mouse for the terminal unless `mouse-shift-capture` (or the
    /// program, via XTSHIFTESCAPE) lets the program see shift.
    fn mouse_reporting(&self) -> bool {
        let Some(session) = self.workspace.as_ref().map(Workspace::focused) else {
            return false;
        };
        self.mouse_reporting_for(session)
    }

    fn mouse_reporting_for(&self, session: &Session) -> bool {
        use crate::config::terminal::MouseShiftCapture as Config;
        use crate::terminal::terminal::MouseShiftCapture as Program;
        self.config.terminal.mouse_reporting
            && session.with_terminal(|terminal| {
                if terminal.flags.mouse_event == MouseEvent::None {
                    return false;
                }
                if !self.modifiers.shift_key() {
                    return true;
                }
                match self.config.terminal.mouse_shift_capture {
                    Config::Never => false,
                    Config::Always => true,
                    configured => match terminal.flags.mouse_shift_capture {
                        Program::False => false,
                        Program::True => true,
                        _ => configured == Config::True,
                    },
                }
            })
    }

    /// Prefer the configured title, then the active tab's custom title,
    /// then the program's title (OSC 0/2).
    fn refresh_title(&self) {
        let Some(window) = &self.window else {
            return;
        };
        let title = self
            .config
            .window
            .title
            .clone()
            .or_else(|| {
                let workspace = self.workspace.as_ref()?;
                workspace
                    .tabs()
                    .get(workspace.active_tab_index())?
                    .title
                    .clone()
                    .or_else(|| workspace.focused().title())
            })
            .unwrap_or_else(|| "Teal".to_owned());
        if self.bell_in_title {
            window.set_title(&format!("\u{1F514} {title}"));
        } else {
            window.set_title(&title);
        }
    }

    fn send_focus_event(&mut self, id: PaneId, event: focus::Event) {
        let Some(session) = self.workspace.as_mut().and_then(|ws| ws.session_mut(id)) else {
            return;
        };
        if session.with_terminal(|terminal| terminal.modes.get(Mode::FocusEvent)) {
            let mut bytes = Vec::with_capacity(3);
            focus::encode(event, &mut bytes);
            if let Err(err) = session.write_input(&bytes) {
                warn!("focus write failed: {err}");
            }
        }
    }

    fn pane_focus_changed(&mut self, before: Option<PaneId>) {
        let after = self.workspace.as_ref().map(Workspace::focused_id);
        if before == after {
            return;
        }
        self.reset_selection_gesture(before);
        self.update_layout();
        if self.focused {
            if let Some(id) = before {
                self.send_focus_event(id, focus::Event::Lost);
            }
            if let Some(id) = after {
                self.send_focus_event(id, focus::Event::Gained);
            }
        }
        self.last_mouse_cell = None;
        self.scroller.cancel();
        self.wheel_zoom_remainder = 0.0;
        self.ime.reset();
        self.refresh_title();
        self.sync_cursor();
        if let Some(window) = &self.window {
            window.request_redraw();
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
                    // The session consumes render holds to gate its own
                    // redraws; the application has nothing to do.
                    HostEvent::RenderHold(_) => {}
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

    fn drain_session_wakeups(&mut self) {
        let Some(workspace) = self.workspace.as_mut() else {
            return;
        };
        let drain_start = Instant::now();
        let focused = workspace.focused_id();
        let scroll_on_output =
            self.selection_pane.is_none() && self.config.terminal.scroll_to_bottom.output;
        let mut focused_woke = false;
        let mut redraw = false;
        for (id, session) in workspace.sessions_mut() {
            if !session.has_wakeup() {
                continue;
            }
            let is_focused = id == focused;
            focused_woke |= is_focused;
            let (_, ready) = session.drain_events(is_focused && scroll_on_output);
            redraw |= ready
                && self
                    .layout
                    .as_ref()
                    .is_some_and(|layout| layout.panes.iter().any(|pane| pane.id == id));
        }
        if let Some(renderer) = self.renderer.as_mut() {
            renderer.record_drain(drain_start.elapsed());
        }
        self.handle_session_events();
        self.drag_selection(true);
        if focused_woke {
            self.sync_cursor();
        }
        if redraw {
            self.request_content_redraw();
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
            warn!("bell-features audio and border are not supported yet");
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
    fn resize_to_grid(&self, columns: u16, rows: u16) {
        let (Some(window), Some(renderer), Some(workspace)) =
            (&self.window, &self.renderer, &self.workspace)
        else {
            return;
        };
        let (current_cols, current_rows) = workspace.focused().grid_size();
        let columns = if columns == 0 { current_cols } else { columns };
        let rows = if rows == 0 { current_rows } else { rows };
        if window
            .request_inner_size(grid_inner_size(
                workspace.focused().cell_size(),
                renderer.padding_insets(),
                self.config.background.outer_gap_px(window.scale_factor()),
                columns,
                rows,
            ))
            .is_some()
        {
            window.request_redraw();
        }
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

    fn scroll_cell_px(&self) -> [f64; 2] {
        self.workspace
            .as_ref()
            .map(|workspace| {
                let (width, height) = workspace.focused().cell_size();
                [f64::from(width), f64::from(height)]
            })
            .unwrap_or([8.0, 16.0])
    }

    #[cfg(windows)]
    fn native_wheel_rows(&self) -> f64 {
        use windows::Win32::UI::WindowsAndMessaging::{
            SPI_GETWHEELSCROLLLINES, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SystemParametersInfoW,
        };

        let mut rows = 0u32;
        // SAFETY: SPI_GETWHEELSCROLLLINES writes a UINT to the provided pointer.
        if unsafe {
            SystemParametersInfoW(
                SPI_GETWHEELSCROLLLINES,
                0,
                Some((&mut rows as *mut u32).cast()),
                SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
            )
        }
        .is_err()
        {
            return scroll::DISCRETE_LINES;
        }
        // WHEEL_PAGESCROLL requests one viewport per wheel notch.
        if rows == u32::MAX {
            rows = self
                .workspace
                .as_ref()
                .map_or(1, |workspace| u32::from(workspace.focused().grid_size().1));
        }
        f64::from(rows)
    }

    fn scroll_route(&self) -> ScrollRoute {
        if self.selection_pane.is_some() {
            ScrollRoute::Viewport
        } else if self.mouse_reporting() {
            ScrollRoute::Mouse
        } else if !self.modifiers.shift_key()
            && self.workspace.as_ref().is_some_and(|workspace| {
                workspace.focused().with_terminal(|terminal| {
                    terminal.screens.active_key() == ScreenKey::Alternate
                        && terminal.modes.get(Mode::MouseAlternateScroll)
                })
            })
        {
            ScrollRoute::Alternate
        } else {
            ScrollRoute::Viewport
        }
    }

    fn sync_scroll_route(&mut self) -> ScrollRoute {
        let route = self.scroll_route();
        if route != self.scroll_route {
            self.scroller.cancel();
            self.scroller
                .set_inertia(SCROLL_INERTIA && route == ScrollRoute::Viewport);
            self.scroll_route = route;
        }
        route
    }

    fn pixel_scroll(&self, route: ScrollRoute) -> bool {
        self.config.mouse.pixel_scroll_enabled() && route == ScrollRoute::Viewport
    }

    fn apply_pixel_scroll(&mut self, pixels: f64) {
        if self
            .workspace
            .as_mut()
            .is_some_and(|workspace| workspace.focused_mut().scroll_pixels(pixels))
        {
            self.drag_selection(false);
            self.request_content_redraw();
        }
    }

    /// Deliver whole-line scroll steps, following Ghostty's routing: wheel
    /// reports when the program tracks the mouse, arrow keys on the alternate
    /// screen with alternate scroll mode (1007), and viewport scrolling
    /// otherwise.
    fn apply_scroll(&mut self, steps: scroll::Steps, route: ScrollRoute) {
        if steps.is_zero() {
            return;
        }
        if self.workspace.is_none() {
            return;
        }
        if route == ScrollRoute::Mouse {
            let axes = [
                (steps.y, mouse::Button::Five, mouse::Button::Four),
                (steps.x, mouse::Button::Seven, mouse::Button::Six),
            ];
            let reports = axes.map(|(count, positive, negative)| {
                let button = if count > 0 { positive } else { negative };
                (Some(button), wheel_report_count(count))
            });
            self.write_mouse_batch(mouse::Action::Press, &reports);
            return;
        }

        if steps.y == 0 && (route == ScrollRoute::Viewport || steps.x == 0) {
            return;
        }

        let Some(session) = self.workspace.as_mut().map(Workspace::focused_mut) else {
            return;
        };
        if route == ScrollRoute::Alternate {
            let prefix = if session.with_terminal(|terminal| terminal.modes.get(Mode::CursorKeys)) {
                b'O'
            } else {
                b'['
            };
            let mut bytes = Vec::new();
            for (steps, negative, positive) in [(steps.y, b'A', b'B'), (steps.x, b'D', b'C')] {
                let arrow = if steps > 0 { positive } else { negative };
                for _ in 0..wheel_report_count(steps) {
                    bytes.extend_from_slice(&[0x1b, prefix, arrow]);
                }
            }
            if let Err(err) = session.write_input(&bytes) {
                warn!("scroll write failed: {err}");
            }
            return;
        }

        if session.scroll_viewport(steps.y as isize) {
            self.drag_selection(false);
            self.request_content_redraw();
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
        if self.hover_resize {
            return;
        }
        let (Some(window), Some(workspace)) = (self.window.as_ref(), self.workspace.as_ref())
        else {
            return;
        };
        let icon = if let Some(viewer) = &self.viewer {
            viewer.cursor()
        } else if self.image_hover {
            CursorIcon::ZoomIn
        } else if self.link_hover.as_ref().is_some_and(|hover| hover.openable) {
            CursorIcon::Pointer
        } else {
            cursor::cursor_icon(
                workspace
                    .focused()
                    .with_terminal(|terminal| terminal.mouse_shape),
            )
        };
        if icon == self.cursor_icon {
            return;
        }
        window.set_cursor(icon);
        self.cursor_icon = icon;
    }

    /// Encode one mouse event and write it to the PTY.
    fn write_mouse(&mut self, action: mouse::Action, button: Option<mouse::Button>) {
        if self.mouse_reporting() {
            self.write_mouse_batch(action, &[(button, 1)]);
        } else {
            self.last_mouse_cell = None;
        }
    }

    /// Encode each distinct report once and submit the reports in one PTY write.
    fn write_mouse_batch(
        &mut self,
        action: mouse::Action,
        reports: &[(Option<mouse::Button>, usize)],
    ) {
        let Some(workspace) = self.workspace.as_ref() else {
            return;
        };
        let Some((pane_rect, size)) =
            self.mouse_geometry(workspace.focused(), workspace.focused_id())
        else {
            return;
        };
        let Some(session) = self.workspace.as_mut().map(Workspace::focused_mut) else {
            return;
        };
        let pos = mouse_encode::Pos {
            x: (self.mouse_position.x - f64::from(pane_rect.x)) as f32,
            y: (self.mouse_position.y - f64::from(pane_rect.y)) as f32,
        };
        let mods = winit_bridge::mods_from_winit(self.modifiers);
        let flags = session.with_terminal(|terminal| terminal.flags);
        let bytes = &mut self.mouse_report_bytes;
        bytes.clear();
        for &(button, count) in reports.iter().filter(|(_, count)| *count != 0) {
            let context = MouseReportContext {
                mode: flags.mouse_event,
                format: flags.mouse_format,
                mods,
                action,
                button,
                rect: pane_rect,
                size,
            };
            if self.last_mouse_context != Some(context) {
                self.last_mouse_cell = None;
            }
            let start = bytes.len();
            mouse_encode::encode(
                mouse_encode::Event {
                    action,
                    button,
                    mods,
                    pos,
                },
                mouse_encode::Options {
                    event: flags.mouse_event,
                    format: flags.mouse_format,
                    size,
                    any_button_pressed: !self.pressed_buttons.is_empty(),
                    last_cell: Some(&mut self.last_mouse_cell),
                },
                bytes,
            );
            if bytes.len() != start {
                self.last_mouse_context = Some(context);
            }
            repeat_encoded_report(bytes, start, count);
        }
        if !bytes.is_empty()
            && let Err(err) = session.write_input(bytes)
        {
            self.last_mouse_cell = None;
            warn!("mouse write failed: {err}");
        }
    }

    fn mouse_geometry(
        &self,
        session: &Session,
        id: PaneId,
    ) -> Option<(RectPx, mouse_encode::Size)> {
        let renderer = self.renderer.as_ref()?;
        let layout = self.layout.as_ref()?;
        let pane = layout.panes.iter().find(|pane| pane.id == id)?;
        let rect = pane.rect;
        let shared = Insets::shared(pane, layout.content, self.workspace.as_ref()?.shared_border);
        let (width, height) = session.cell_size();
        let padding = renderer
            .grid_fit(surface_rect(rect), (width, height))
            .with_shared(shared)
            .place(session.grid_size(), 1.0)
            .padding;
        Some((
            rect,
            mouse_encode::Size {
                screen: mouse_encode::ScreenSize {
                    width: rect.width,
                    height: rect.height,
                },
                cell: mouse_encode::CellSize { width, height },
                padding: mouse_encode::Padding {
                    top: padding.top,
                    right: padding.right,
                    bottom: padding.bottom,
                    left: padding.left,
                },
            },
        ))
    }

    fn grid_pointer(&self) -> Option<(PaneId, [u32; 2], [u32; 2])> {
        if !self.focused
            || !self.cursor_inside
            || self.hover_resize
            || self.pane_drag.is_some()
            || self.window_resize.is_some()
            || self.selection_pane.is_some()
            || self.pane_motion_active()
            || self.viewer.is_some()
        {
            return None;
        }
        let (x, y) = pane_pointer_point(self.mouse_position)?;
        let workspace = self.workspace.as_ref()?;
        let id = workspace.pane_at(self.layout.as_ref()?, x, y)?;
        let session = workspace.session(id)?;
        let (rect, geometry) = self.mouse_geometry(session, id)?;
        let (cols, rows) = session.grid_size();
        let x = x.checked_sub(rect.x)?.checked_sub(geometry.padding.left)?;
        let y = y.checked_sub(rect.y)?.checked_sub(geometry.padding.top)?;
        if x / geometry.cell.width >= u32::from(cols) || y / geometry.cell.height >= u32::from(rows)
        {
            return None;
        }
        Some((
            id,
            [x, y.saturating_add(session.scroll_offset_px())],
            [geometry.cell.width, geometry.cell.height],
        ))
    }

    fn link_pointer(&self) -> Option<(PaneId, Coordinate)> {
        if !(self.config.link_osc8 || self.config.link_url) {
            return None;
        }
        let (id, [x, y], [width, height]) = self.grid_pointer()?;
        Some((
            id,
            Coordinate {
                x: (x / width) as u16,
                y: y / height,
            },
        ))
    }

    fn link_gesture_pointer(&self) -> Option<(PaneId, Coordinate)> {
        let primary = if cfg!(target_os = "macos") {
            ModifiersState::SUPER
        } else {
            ModifiersState::CONTROL
        };
        if (self.modifiers - ModifiersState::SHIFT) != primary || !self.pressed_buttons.is_empty() {
            return None;
        }
        let (pane, point) = self.link_pointer()?;
        let session = self.workspace.as_ref()?.session(pane)?;
        (!self.mouse_reporting_for(session)).then_some((pane, point))
    }

    fn link_at(&self, pane: PaneId, point: Coordinate) -> Option<crate::input::link::Link> {
        self.workspace.as_ref()?.session(pane)?.link_at(
            point,
            self.config.link_osc8,
            self.config.link_url,
        )
    }

    fn clear_link_hover(&mut self) -> bool {
        let Some(old) = self.link_hover.take() else {
            return false;
        };
        let cleared = self
            .workspace
            .as_mut()
            .and_then(|w| w.session_mut(old.pane))
            .is_some_and(|session| session.set_link_highlight(Default::default()));
        cleared || old.openable
    }

    fn refresh_link_hover(&mut self) -> bool {
        let image = self.image_pointer().is_some();
        let mut changed = self.image_hover != image;
        self.image_hover = image;
        let target = if image {
            None
        } else {
            self.link_gesture_pointer()
        };
        if self
            .link_hover
            .as_ref()
            .is_some_and(|old| target.is_none_or(|(id, _)| id != old.pane))
        {
            changed |= self.clear_link_hover();
        }
        if let Some((pane, point)) = target
            && let Some(session) = self.workspace.as_mut().and_then(|w| w.session_mut(pane))
            && !self.link_hover.as_ref().is_some_and(|old| {
                old.pane == pane
                    && old.point == point
                    && old.generation == session.render_generation()
            })
        {
            let link = session.link_at(point, self.config.link_osc8, self.config.link_url);
            let openable = link
                .as_ref()
                .is_some_and(|link| matches!(link.target, crate::input::link::Target::Url(_)));
            changed |=
                session.set_link_highlight(link.map_or_else(Default::default, |link| link.cells));
            self.link_hover = Some(LinkHover {
                pane,
                point,
                generation: session.render_generation(),
                openable,
            });
        }
        if changed {
            self.sync_cursor();
        }
        changed
    }

    fn handle_link_button(&mut self, state: ElementState) -> bool {
        match state {
            ElementState::Pressed => {
                let Some((pane, point)) = self.link_gesture_pointer() else {
                    return false;
                };
                let Some(crate::input::link::Target::Url(url)) =
                    self.link_at(pane, point).map(|link| link.target)
                else {
                    return false;
                };
                self.link_press = Some(LinkPress {
                    pane,
                    point,
                    url,
                    canceled: false,
                });
                true
            }
            ElementState::Released => {
                let Some(press) = self.link_press.take() else {
                    return false;
                };
                if !press.canceled
                    && self.link_gesture_pointer() == Some((press.pane, press.point))
                    && self
                        .link_at(press.pane, press.point)
                        .is_some_and(|link| {
                            matches!(link.target, crate::input::link::Target::Url(url) if url == press.url)
                        })
                    && let Err(err) = crate::input::link::open(&press.url)
                {
                    warn!("could not open the link: {err}");
                }
                true
            }
        }
    }

    fn selection_pointer<'a>(
        &self,
        id: PaneId,
        word_boundary_codepoints: &'a [u32],
    ) -> Option<AutoscrollTick<'a>> {
        let session = self.workspace.as_ref()?.session(id)?;
        let (rect, size) = self.mouse_geometry(session, id)?;
        let (columns, rows) = session.grid_size();
        let x = self.mouse_position.x - f64::from(rect.x);
        let y = self.mouse_position.y - f64::from(rect.y);
        let offset = session.scroll_offset_px();
        let grid_y = (y - f64::from(size.padding.top))
            .clamp(0.0, f64::from(rows) * f64::from(size.cell.height) - 1.0);
        let cell = |pos: f64, padding: u32, size: u32, count: u16| {
            (((pos - f64::from(padding)) / f64::from(size)) as u16).min(count.saturating_sub(1))
        };
        let mods = self.modifiers;
        Some(AutoscrollTick {
            viewport: Coordinate {
                x: cell(x, size.padding.left, size.cell.width, columns),
                y: ((grid_y + f64::from(offset)) / f64::from(size.cell.height)) as u32,
            },
            xpos: x,
            ypos: y,
            rectangle: mods.alt_key()
                && (cfg!(target_os = "macos") || mods.control_key() || mods.super_key()),
            word_boundary_codepoints,
            geometry: Geometry {
                columns: u32::from(columns),
                cell_width: size.cell.width,
                padding_left: size.padding.left,
                screen_height: size.screen.height,
            },
        })
    }

    fn begin_selection(&mut self) {
        let Some((x, y)) = pane_pointer_point(self.mouse_position) else {
            return;
        };
        let Some(pane) = self
            .workspace
            .as_ref()
            .zip(self.layout.as_ref())
            .and_then(|(workspace, layout)| workspace.pane_at(layout, x, y))
        else {
            return;
        };
        let Some(pointer) =
            self.selection_pointer(pane, &self.config.terminal.selection_word_chars.codepoints)
        else {
            return;
        };
        let time = Timestamp::from_millis(self.selection_clock.elapsed().as_millis() as u64);
        let configured = self.config.terminal.click_repeat_interval;
        let interval = if configured == 0 {
            selection_click_interval()
        } else {
            configured
        };
        let Some(session) = self.workspace.as_mut().and_then(|w| w.session_mut(pane)) else {
            return;
        };
        let changed = session.selection_press(pointer, time, u64::from(interval));
        self.selection_pane = Some(pane);
        self.scroller.cancel();
        self.last_mouse_cell = None;
        if changed {
            self.request_content_redraw();
        }
    }

    fn drag_selection(&mut self, tick: bool) {
        let Some(pane) = self.selection_pane else {
            return;
        };
        if tick
            && self
                .workspace
                .as_mut()
                .and_then(|w| w.session_mut(pane))
                .and_then(Session::take_selection_scroll_tick)
                != Some(true)
        {
            return;
        }
        let Some(pointer) =
            self.selection_pointer(pane, &self.config.terminal.selection_word_chars.codepoints)
        else {
            self.reset_selection_gesture(Some(pane));
            return;
        };
        let Some(session) = self.workspace.as_mut().and_then(|w| w.session_mut(pane)) else {
            return;
        };
        if session.selection_drag(pointer, tick) {
            self.request_content_redraw();
        }
    }

    fn finish_selection(&mut self, pane: PaneId) {
        self.scroller.cancel();
        let Some(viewport) = self
            .selection_pointer(pane, &[])
            .map(|pointer| pointer.viewport)
        else {
            self.reset_selection_gesture(Some(pane));
            return;
        };
        let config = &self.config.terminal;
        let trim = (config.copy_on_select != CopyOnSelect::None)
            .then_some(config.clipboard_trim_trailing_spaces);
        if let Some(session) = self.workspace.as_mut().and_then(|w| w.session_mut(pane))
            && let Some(text) = session.selection_release(viewport, trim)
        {
            action::copy_selected_text(&text, config.copy_on_select);
        }
    }

    fn reset_selection_gesture(&mut self, pane: Option<PaneId>) {
        self.selection_pane = None;
        if let Some(session) = pane.and_then(|id| self.workspace.as_mut()?.session_mut(id)) {
            session.reset_selection_gesture();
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
        event: &key::KeyEvent<'_>,
        physical_key: PhysicalKey,
        interrupt: bool,
    ) -> bool {
        if event.action == key::Action::Release {
            return false;
        }

        let Some(value) = self.config.keybinds.set.get_event(event) else {
            return false;
        };
        let single;
        let chain;
        let (actions, flags) = match value {
            Value::Leaf(leaf) => {
                single = leaf.action.clone();
                (std::slice::from_ref(&single), leaf.flags)
            }
            Value::LeafChained(leaf) => {
                chain = leaf.actions.clone();
                (chain.as_slice(), leaf.flags)
            }
            Value::Leader(_) => {
                if self.reported_unsupported.insert("key sequence") {
                    warn!("keybinding sequences are not supported yet");
                }
                return true;
            }
        };

        if flags.local
            && self
                .workspace
                .as_ref()
                .is_none_or(|w| w.focused().is_remote_viewer())
        {
            return false;
        }

        debug!(Input, "keybinding -> {actions:?}");

        let is_copy = |action: &Action| matches!(action, Action::CopyToClipboard(_));
        let interrupt_copy = interrupt && actions.iter().any(is_copy);
        let Some(pasted) =
            self.execute_actions(event_loop, actions, flags.performable, interrupt_copy)
        else {
            return false;
        };
        // Holding a copy shortcut must not turn it into an interrupt after
        // selection-clear-on-copy removes the selection.
        if pasted || (interrupt_copy && flags.consumed) {
            self.consumed_keys.insert(physical_key, true);
        }
        flags.consumed
    }

    fn execute_actions(
        &mut self,
        event_loop: &ActiveEventLoop,
        actions: &[Action],
        performable: bool,
        interrupt_copy: bool,
    ) -> Option<bool> {
        debug!(Action, "execute {actions:?}");
        let is_copy = |action: &Action| matches!(action, Action::CopyToClipboard(_));
        self.finish_pane_drag();
        let focused_before = self.workspace.as_ref().map(Workspace::focused_id);
        let pasted;
        let reload_requested;
        let tab_before = self.active_tab_id();
        let layout_changed;
        let zoomed;
        let closed_panes;
        let mut pending = None;
        let detach_window;
        let config_generation = self.config_generation;
        let animate_closing = actions.contains(&Action::CloseSurface)
            && !workspace::motion::swap_duration(&self.config.window).is_zero()
            && !crate::renderer::os_reduced_motion();
        let link_text = actions
            .iter()
            .any(|action| matches!(action, Action::CopyUrlToClipboard | Action::RunAction(_)))
            .then(|| {
                let (pane, point) = self.link_pointer()?;
                Some(self.link_at(pane, point)?.target.into_text())
            })
            .flatten();
        {
            let mut context = action::Context {
                detach_window: false,
                config: &mut self.config,
                window: self.window.as_deref(),
                renderer: self.renderer.as_mut(),
                workspace: self.workspace.as_mut(),
                proxy: &self.proxy,
                event_loop,
                reported_unsupported: &mut self.reported_unsupported,
                link_text: link_text.as_deref(),
                pasted: false,
                reload_requested: false,
                layout_changed: false,
                pane_launch: None,
                animate_closing,
                closed_panes: Vec::new(),
                zoomed: self.pending_font_zoom,
            };

            // `performable` bindings fall through when their action cannot run.
            if performable
                && !actions.iter().all(|action| {
                    (interrupt_copy && is_copy(action)) || context.performable(action)
                })
            {
                return None;
            }
            // Resolve Ctrl+C copy from a single selection read. The parser
            // can replace the active screen between a check and a later copy.
            let selected = if interrupt_copy {
                Some(context.selected_text()?)
            } else {
                None
            };
            for (index, action) in actions.iter().enumerate() {
                if let Some(text) = &selected
                    && is_copy(action)
                {
                    context.copy_text(text);
                } else {
                    context.execute(action);
                }
                if context.detach_window {
                    break;
                }
                if let Some(launch) = context.pane_launch.take() {
                    pending = Some((launch, &actions[index + 1..]));
                    break;
                }
            }
            pasted = context.pasted;
            reload_requested = context.reload_requested;
            layout_changed = context.layout_changed;
            zoomed = context.zoomed;
            closed_panes = context.closed_panes;
            detach_window = context.detach_window;
        }
        if detach_window {
            self.detach_window(event_loop);
            return Some(pasted);
        }
        if layout_changed {
            self.start_layout_motion(tab_before, &[], closed_panes);
            self.refresh_title();
        }
        if let Some(zoom) = zoomed.filter(|zoom| Some(*zoom) != self.pending_font_zoom) {
            self.start_font_motion(zoom);
        }
        self.pane_focus_changed(focused_before);
        if reload_requested {
            self.reload_config();
        }
        if let Some((launch, remaining)) = pending
            && let Err(err) =
                self.pane_spawner
                    .launch(&self.proxy, launch, config_generation, remaining.to_vec())
        {
            warn!("failed to queue pane: {err:#}");
            if !remaining.is_empty() {
                return Some(
                    pasted
                        | self
                            .execute_actions(event_loop, remaining, false, false)
                            .unwrap_or(false),
                );
            }
        }
        Some(pasted)
    }

    fn control_command(&mut self, event_loop: &ActiveEventLoop, command: &str) -> Result<String> {
        if !command.starts_with(crate::api::PREFIX) {
            debug!(
                Control,
                "request: {}",
                command.lines().next().unwrap_or_default()
            );
        }
        match command {
            "reopen" => {
                self.open_window(event_loop)?;
                if let Some(window) = &self.window {
                    window.focus_window();
                }
                return Ok(String::new());
            }
            "quit-no-persist" => {
                event_loop.exit();
                return Ok(String::new());
            }
            _ => {}
        }
        if let Some(name) = command.strip_prefix("device-logout\n") {
            crate::remote::logout(name)?;
            return Ok(String::new());
        }
        if let Some(token) = command.strip_prefix("attach-status\n") {
            let token = token.parse::<u64>()?;
            anyhow::ensure!(token != 0, "invalid pane token");
            return self
                .workspace
                .as_mut()
                .context("Teal is not ready")?
                .sessions_mut()
                .find_map(|(_, session)| session.invoking_pane(token))
                .context("the invoking pane is no longer available")?
                .attach_reply
                .status();
        }
        // Older CLI clients return immediately and need errors in the pane.
        let waiting = command.strip_prefix("wait-");
        if let Some((kind @ ("attach-ssh" | "attach-device"), target)) =
            waiting.unwrap_or(command).split_once('\n')
        {
            let (token, target) = target.split_once('\n').context("missing remote target")?;
            let (host, id) = target.split_once('\n').unwrap_or((target, ""));
            let id = (!id.is_empty()).then(|| id.parse()).transpose()?;
            let target = if kind == "attach-device" {
                crate::remote::Target::Device(host.into())
            } else {
                crate::remote::ssh::validate(host)?;
                crate::remote::Target::Ssh(host.into())
            };
            let session = self.attach_remote_in_pane(
                token.parse()?,
                target,
                crate::attachment::Selection::from(id),
            )?;
            session.attach_reply = if waiting.is_some() {
                crate::control::AttachReply::Pending
            } else {
                crate::control::AttachReply::Idle
            };
            return Ok(String::new());
        }
        let workspace = self.workspace.as_ref().context("Teal is not ready")?;
        anyhow::ensure!(
            !self.awaiting_close && workspace.tab_count() != 0,
            "Teal is closing"
        );
        if let Some(input) = command.strip_prefix(crate::api::PREFIX) {
            let query = crate::api::Query::decode(input)?;
            let summary = query.summary();
            debug!(Api, "request: {summary}");
            let renderer = self.renderer.is_some();
            let mut pending = None;
            let value = {
                let mut owner = crate::api::private::Owner::new(
                    Some(workspace),
                    renderer,
                    || crate::api::private::workspace_terminals(workspace),
                    || {
                        let link = self
                            .link_pointer()
                            .is_some_and(|(pane, point)| self.link_at(pane, point).is_some());
                        action::available_ids(
                            workspace,
                            renderer,
                            self.action_content_bounds(),
                            link,
                        )
                    },
                );
                owner.viewer = self.viewer_state();
                match query.resolve(&owner, &mut pending) {
                    Ok(value) => {
                        debug!(Api, "reply: {summary}: {} bytes", value.len());
                        value
                    }
                    Err(error) => {
                        debug!(Api, "error: {summary}: {error:#}");
                        return Err(error);
                    }
                }
            };
            // Dispatch after releasing the API's immutable workspace snapshot.
            if let Some(change) = pending
                && let Err(error) = self.apply_api_change(event_loop, change)
            {
                debug!(Api, "error applying {summary}: {error:#}");
                return Err(error);
            }
            return Ok(value);
        }
        anyhow::bail!("unknown control request")
    }

    fn apply_api_change(
        &mut self,
        event_loop: &ActiveEventLoop,
        change: crate::api::Mutation,
    ) -> Result<()> {
        use crate::api::Mutation;
        let tab_before = self.active_tab_id();
        let workspace = self.workspace.as_mut().context("Teal is not ready")?;
        let before = workspace.focused_id();
        match change {
            Mutation::Viewer(change) => return self.change_viewer(change),
            Mutation::Terminal(id, change) => {
                change.apply(workspace.session_mut(id).context("pane no longer exists")?)?;
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
                return Ok(());
            }
            Mutation::Action(action) => return self.run_control_action(event_loop, action),
            Mutation::FocusPane(id) => {
                anyhow::ensure!(workspace.reveal(id), "pane no longer exists");
            }
            Mutation::FocusTab(index) => {
                workspace.goto_tab(index + 1);
            }
            Mutation::RenameTab(index, title) => {
                workspace.set_tab_title(index, title);
                self.refresh_title();
                return Ok(());
            }
        }
        self.start_layout_motion(tab_before, &[], Vec::new());
        self.pane_focus_changed(Some(before));
        self.refresh_title();
        Ok(())
    }

    fn run_control_action(&mut self, event_loop: &ActiveEventLoop, action: Action) -> Result<()> {
        let workspace = self.workspace.as_ref().context("Teal is not ready")?;
        let link = self
            .link_pointer()
            .is_some_and(|(pane, point)| self.link_at(pane, point).is_some());
        let bounds = self.action_content_bounds();
        anyhow::ensure!(
            action::available(&action, workspace, self.renderer.is_some(), bounds, link),
            "action is unavailable: {action}"
        );
        self.execute_actions(event_loop, &[action], true, false)
            .context("action is no longer available")?;
        Ok(())
    }

    fn reconnect_panes(&mut self, retry: Option<u64>) {
        let Some(workspace) = self.workspace.as_mut() else {
            return;
        };
        let pending: Vec<_> = workspace
            .sessions_mut()
            .filter_map(|(_, session)| {
                let handle = session.begin_reconnect(retry == Some(session.token))?;
                session.feed_output(b"\r\n[Teal] Connection lost. Reconnecting; input paused.\r\n");
                Some((
                    session.token,
                    session.program.to_string_lossy().into_owned(),
                    handle,
                ))
            })
            .collect();
        if !pending.is_empty() {
            self.request_content_redraw();
        }
        for (token, host, handle) in pending {
            if let Err(error) = self.attach_remote_in_pane(
                token,
                crate::remote::Target::restore(host),
                crate::attachment::Selection::Resume(handle),
            ) {
                self.finish_ssh_attach(token, Err(error));
            }
        }
    }

    fn attach_remote_in_pane(
        &mut self,
        token: u64,
        target: crate::remote::Target,
        selection: crate::attachment::Selection,
    ) -> Result<&mut Session> {
        anyhow::ensure!(
            !self.awaiting_close && token != 0,
            "Teal cannot attach in this pane"
        );
        let workspace = self.workspace.as_mut().context("Teal is not ready")?;
        let (_, session) = workspace
            .sessions_mut()
            .find(|(_, session)| session.token == token)
            .context("the invoking pane is no longer available")?;
        anyhow::ensure!(
            !session.ssh_pending && session.ssh_prompt.is_none(),
            "this pane is already connecting"
        );
        let (cols, rows) = session.grid_size();
        let (width, height) = session.cell_size();
        let proxy = self.proxy.clone();
        let config = self.config.clone();
        std::thread::Builder::new()
            .name("teal-remote-attach".into())
            .spawn(move || {
                let (sender, result) = std::sync::mpsc::channel();
                let _ = sender.send(
                    Session::attach_remote(
                        &target,
                        selection,
                        proxy.clone(),
                        &config,
                        Some(token),
                        (cols, rows, width, height),
                        None,
                    )
                    .map(Box::new),
                );
                let _ = proxy.send_event(SessionEvent::SshAttached { token, result });
            })
            .context("failed to start the remote attachment worker")?;
        session.ssh_pending = true;
        Ok(session)
    }

    fn finish_ssh_attach(&mut self, token: u64, result: Result<Box<Session>>) {
        let Some(workspace) = self.workspace.as_mut().filter(|_| !self.awaiting_close) else {
            return;
        };
        let Some((id, session)) = workspace
            .sessions_mut()
            .find(|(_, session)| session.token == token)
        else {
            return;
        };
        session.ssh_pending = false;
        let reconnecting = session.disconnected().is_some();
        let result = result.and_then(|mut remote| {
            anyhow::ensure!(
                remote.try_wait()?.is_none(),
                "client exited during attachment"
            );
            Ok(remote)
        });
        let mut remote = match result {
            Ok(remote) => remote,
            Err(err) => {
                // Only fixed local messages may reach a terminal.
                let message = err
                    .downcast_ref::<crate::attachment::connection::AttachError>()
                    .map_or_else(
                        || if reconnecting {
                            "Could not resume this PTY. It may have exited or another client took over.".into()
                        } else {
                            "Remote attach failed; check the connection settings and service.".into()
                        },
                        ToString::to_string,
                    );
                if !session
                    .attach_reply
                    .finish(Err(anyhow::anyhow!("{message}")))
                {
                    warn!("remote attach failed: {err:#}");
                    session.feed_output(format!("\r\n{message}\r\n").as_bytes());
                }
                if reconnecting {
                    session.feed_output(b"Press Enter to retry or Esc to leave.\r\n");
                }
                // If authentication timed out mid-entry, keep intercepting
                // keystrokes until the user explicitly dismisses the prompt.
                if session.ssh_prompt.is_some() {
                    session.feed_output(
                        b"SSH prompt expired. Press Esc or Enter to return to the shell.\r\n",
                    );
                }
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
                return;
            }
        };
        // The theme may have changed while SSH authentication was pending.
        remote.apply_config(&self.config);
        session.attach_reply.finish(Ok(()));
        session.show_ssh(remote);
        self.reset_selection_gesture(Some(id));
        self.apply_layout();
        self.drain_session_wakeups();
        self.refresh_title();
        self.reconnect_panes(None);
        if let Some(window) = &self.window {
            window.request_redraw();
        }
    }

    fn action_content_bounds(&self) -> Option<RectPx> {
        self.layout.as_ref().map(|layout| layout.content)
    }

    fn finish_pane_launch(&mut self, event_loop: &ActiveEventLoop) {
        let Some(completion) = self.pane_spawner.take_completion() else {
            return;
        };
        let tab_before = self.active_tab_id();
        let target = self.workspace.as_ref().and_then(|workspace| {
            let index = workspace
                .tabs()
                .iter()
                .position(|tab| tab.id == completion.tab)?;
            let focus =
                tab_before == Some(completion.tab) && workspace.focused_id() == completion.source;
            Some((index, focus, workspace.focused_id()))
        });
        let mut session = match completion.session {
            Ok(session) => session,
            Err(err) => {
                warn!("failed to spawn pane: {err:#}");
                if !self.awaiting_close
                    && target.is_some_and(|(_, focus, _)| focus)
                    && !completion.remaining.is_empty()
                {
                    self.execute_actions(event_loop, &completion.remaining, false, false);
                }
                return;
            }
        };
        let Some((index, focus, focused_before)) = target.filter(|_| !self.awaiting_close) else {
            self.pane_spawner.discard(session);
            return;
        };
        let visible = match completion.placement {
            pane_spawn::Placement::Tab { .. } => focus,
            pane_spawn::Placement::Split(_) | pane_spawn::Placement::Float => {
                tab_before == Some(completion.tab)
            }
        };
        if visible {
            self.finish_pane_drag();
        }
        // A reload could have updated the existing sessions during the launch.
        if completion.config_generation != self.config_generation {
            session.apply_config(&self.config);
        }
        // The close event can arrive before the session has a workspace entry.
        let already_exited = session.try_wait().ok().flatten().is_some();
        let workspace = self.workspace.as_mut().expect("launch target workspace");
        let (new_pane, split) = match completion.placement {
            pane_spawn::Placement::Tab { after_current } => {
                let insert_at = if after_current {
                    index + 1
                } else {
                    workspace.tab_count()
                };
                (workspace.new_tab_at(*session, insert_at, focus), None)
            }
            pane_spawn::Placement::Split(direction) => {
                match workspace.insert_split_at(index, completion.source, direction, session, focus)
                {
                    Ok(split) => (split.pane, Some(split)),
                    Err(session) => {
                        self.pane_spawner.discard(session);
                        return;
                    }
                }
            }
            pane_spawn::Placement::Float => {
                match workspace.insert_float_at(index, completion.source, session, focus) {
                    Ok(pane) => (pane, None),
                    Err(session) => {
                        self.pane_spawner.discard(session);
                        return;
                    }
                }
            }
        };
        if visible {
            self.start_layout_motion(tab_before, split.as_slice(), Vec::new());
        }
        self.pane_focus_changed(Some(focused_before));
        // A child can produce output before it has a workspace entry.
        self.drain_session_wakeups();
        if focus
            && self
                .workspace
                .as_ref()
                .is_some_and(|workspace| workspace.focused_id() == new_pane)
            && !completion.remaining.is_empty()
        {
            self.execute_actions(event_loop, &completion.remaining, false, false);
        }
        if already_exited {
            self.handle_exited_panes(event_loop);
        }
    }

    /// Recompute and store the pane layout for the current window size.
    fn update_layout(&mut self) {
        if let Some(window) = self.window.as_deref() {
            self.update_layout_for_size(window.inner_size());
        }
    }

    fn update_layout_for_size(&mut self, size: PhysicalSize<u32>) {
        if size.width == 0 || size.height == 0 {
            return;
        }
        // The terminal is the only surface: no tab bar or chrome strip.
        self.layout = self.workspace.as_mut().map(|workspace| {
            let scale = self
                .window
                .as_ref()
                .map_or(1.0, |window| window.scale_factor());
            workspace.gap = self.config.background.gap_px(scale);
            workspace.shared_border = self.config.background.shared_border_px(scale);
            let outer = self.config.background.outer_gap_px(scale);
            workspace.layout(RectPx::content(size.width, size.height, outer), false)
        });
    }

    /// Settle transitions and refresh hit testing before the next frame.
    fn apply_layout(&mut self) {
        self.update_layout();
        self.finish_layout_motion();
    }

    fn finish_layout_motion(&mut self) {
        self.pane_drag = None;
        self.layout_motion = None;
        self.presented_motion = None;
        self.pane_exits.clear();
        self.motion_frame_at = None;
        self.finish_font_motion();
    }

    fn active_tab_id(&self) -> Option<TabId> {
        let workspace = self.workspace.as_ref()?;
        workspace
            .tabs()
            .get(workspace.active_tab_index())
            .map(|tab| tab.id)
    }

    fn start_layout_motion(
        &mut self,
        tab_before: Option<TabId>,
        splits: &[workspace::motion::SplitOrigin],
        closed: Vec<ClosedPane>,
    ) {
        let now = Instant::now();
        self.finish_font_motion();
        let previous = if let Some(motion) = &self.layout_motion {
            if let Some(mut presented) = self.presented_motion.take() {
                motion.sample_bounds(now, &mut presented);
                Some(presented)
            } else {
                Some(motion.sample(now))
            }
        } else {
            self.layout.clone()
        };
        let old_layout = self
            .layout_motion
            .as_ref()
            .map(|motion| &motion.backing)
            .or(self.layout.as_ref())
            .cloned();
        let visuals: Vec<_> = self
            .layout_motion
            .as_ref()
            .into_iter()
            .flat_map(|motion| {
                motion
                    .target
                    .panes
                    .iter()
                    .enumerate()
                    .map(move |(i, pane)| (pane.id, motion.visual(i, now)))
            })
            .collect();
        self.update_layout();
        self.scroller.cancel();
        self.last_mouse_cell = None;
        if tab_before.is_some()
            && tab_before == self.active_tab_id()
            && self.pressed_buttons.is_empty()
            && self.pane_drag.is_none()
            && !crate::renderer::os_reduced_motion()
        {
            let duration = workspace::motion::swap_duration(&self.config.window);
            for pane in closed {
                let bounds =
                    |layout: &ContentLayout| layout.panes.iter().find(|p| p.id == pane.id).copied();
                if let (Some(layout), Some(from)) = (
                    old_layout.as_ref().and_then(bounds),
                    previous.as_ref().and_then(bounds),
                ) {
                    let visual = visuals
                        .iter()
                        .find(|(id, _)| *id == pane.id)
                        .map_or_else(|| PaneVisual::settled(from.floating), |(_, visual)| *visual);
                    if let Some(exit) =
                        PaneExit::new(pane, layout, from.rect, visual, now, duration)
                    {
                        self.pane_exits.push(exit);
                    }
                }
            }
            self.layout_motion = previous.zip(self.layout.clone()).and_then(|(from, to)| {
                LayoutMotion::retarget(
                    from,
                    to,
                    now,
                    duration,
                    splits,
                    &visuals,
                    old_layout.as_ref()?,
                )
            });
        } else {
            self.layout_motion = None;
            self.pane_exits.clear();
        }
        if self.layout_motion.is_none() && self.pane_exits.is_empty() {
            self.apply_layout();
        } else {
            self.schedule_motion(now);
        }
        if let Some(window) = &self.window {
            window.request_redraw();
        }
    }

    fn start_font_motion(&mut self, zoom: action::FontZoom) {
        let now = Instant::now();
        if self
            .pending_font_zoom
            .is_some_and(|pending| pending.pane != zoom.pane)
        {
            self.finish_font_motion();
        }
        self.scroller.cancel();
        self.last_mouse_cell = None;
        let previous = self
            .font_motion
            .as_ref()
            .filter(|motion| motion.pane == zoom.pane)
            .map(|motion| motion.sample(now));
        let (from, origin) = previous
            .map_or((zoom.from_height as f32, zoom.from_origin), |sample| {
                (sample.height, sample.origin)
            });
        self.pending_font_zoom = Some(zoom);
        self.font_motion = if self.pressed_buttons.is_empty()
            && self.pane_drag.is_none()
            && !crate::renderer::os_reduced_motion()
        {
            let duration = workspace::motion::zoom_duration(&self.config.window);
            FontMotion::new(
                zoom.pane,
                from,
                zoom.to_height,
                zoom.from_height,
                [origin, zoom.to_origin],
                now,
                duration,
            )
        } else {
            None
        };
        if self.font_motion.is_some() {
            self.schedule_motion(now);
        } else {
            self.finish_font_motion();
        }
    }

    fn finish_font_motion(&mut self) {
        self.font_motion = None;
        if let (Some(zoom), Some(workspace), Some(renderer), Some(layout)) = (
            self.pending_font_zoom.take(),
            self.workspace.as_mut(),
            self.renderer.as_mut(),
            self.layout.as_ref(),
        ) && let Err(err) = action::commit_font_zoom(workspace, renderer, layout, zoom)
        {
            warn!("font zoom failed: {err:#}");
        }
    }

    fn schedule_motion(&mut self, now: Instant) {
        self.motion_interval = self
            .window
            .as_ref()
            .and_then(|window| window.current_monitor())
            .and_then(|monitor| monitor.refresh_rate_millihertz())
            .filter(|&hz| hz > 0)
            .map_or(Duration::from_millis(16), |hz| {
                Duration::from_secs_f64(1000.0 / f64::from(hz))
            });
        self.motion_frame_at = Some(now);
    }

    const fn pane_motion_active(&self) -> bool {
        self.layout_motion.is_some() || self.font_motion.is_some()
    }

    /// Use the same z-ordered hit test and focus effects for hover and clicks.
    fn focus_pane_at_pointer(&mut self) {
        let Some((x, y)) = pane_pointer_point(self.mouse_position) else {
            return;
        };
        let (Some(workspace), Some(layout)) = (self.workspace.as_mut(), self.layout.as_ref())
        else {
            return;
        };
        let before = workspace.focused_id();
        if let Some(id) = workspace.pane_at(layout, x, y)
            && id != before
            && workspace.focus(id)
        {
            self.pane_focus_changed(Some(before));
        }
    }

    fn handle_wheel_zoom(
        &mut self,
        event_loop: &ActiveEventLoop,
        delta: MouseScrollDelta,
        phase: TouchPhase,
    ) -> bool {
        if !self.config.mouse.scroll_to_zoom || self.modifiers != ModifiersState::CONTROL {
            self.wheel_zoom_remainder = 0.0;
            return false;
        }
        // This chord belongs to the host, including at the limits. Never
        // leak it to scrollback, alternate scroll, or application mouse mode.
        self.scroller.cancel();
        if phase == TouchPhase::Started {
            self.wheel_zoom_remainder = 0.0;
        }
        if phase == TouchPhase::Cancelled
            || self.layout_motion.is_some()
            || self.pane_drag.is_some()
            || self.selection_pane.is_some()
            || !self.pressed_buttons.is_empty()
        {
            self.wheel_zoom_remainder = 0.0;
            return true;
        }
        let dpi = self
            .window
            .as_ref()
            .map_or(1.0, |window| window.scale_factor());
        let steps = wheel_zoom_steps(&mut self.wheel_zoom_remainder, delta, dpi);
        if phase == TouchPhase::Ended {
            self.wheel_zoom_remainder = 0.0;
        }
        if steps != 0.0 {
            let delta = steps * self.config.mouse.scroll_zoom_step;
            let mut context = action::Context {
                detach_window: false,
                config: &mut self.config,
                window: self.window.as_deref(),
                renderer: self.renderer.as_mut(),
                workspace: self.workspace.as_mut(),
                proxy: &self.proxy,
                event_loop,
                reported_unsupported: &mut self.reported_unsupported,
                link_text: None,
                pasted: false,
                reload_requested: false,
                layout_changed: false,
                pane_launch: None,
                animate_closing: false,
                closed_panes: Vec::new(),
                zoomed: self.pending_font_zoom,
            };
            context.adjust_font_size(delta);
            if let Some(zoom) = context
                .zoomed
                .filter(|zoom| Some(*zoom) != self.pending_font_zoom)
            {
                self.start_font_motion(zoom);
            }
        }
        true
    }

    /// The invisible drag band just below the top resize border.
    ///
    /// The terminal is the only visible surface, so window dragging uses a
    /// narrow strip that draws nothing. The strip starts after the resize
    /// border, leaving the top edge available for resizing.
    fn chrome_band(&self) -> Option<RectPx> {
        if !self.client_chrome {
            return None;
        }
        let window = self.window.as_ref()?;
        let size = window.inner_size();
        let scale = window.scale_factor();
        let top = (WINDOW_RESIZE_BORDER * scale).round() as u32;
        let bottom = (WINDOW_DRAG_TOP * scale).round() as u32;
        (bottom > top).then_some(RectPx {
            x: 0,
            y: top,
            width: size.width,
            height: bottom - top,
        })
    }

    fn chrome_contains(&self, position: PhysicalPosition<f64>) -> bool {
        let Some(band) = self.chrome_band() else {
            return false;
        };
        pane_pointer_point(position).is_some_and(|(x, y)| band.contains(x, y))
    }

    /// Begin a window resize, drag, or system menu from the client frame.
    ///
    /// Returns true when the press belongs to window chrome and must not reach
    /// the terminal.
    fn begin_window_chrome(&mut self, button: mouse::Button) -> bool {
        if !self.client_side {
            return false;
        }
        let Some(window) = self.window.clone() else {
            return false;
        };
        let position = self.mouse_position;

        if button == mouse::Button::Left
            && self.window_resize.is_none()
            && let Some(resize) = WindowResize::begin(&window, position)
        {
            if let Some(icon) = resize_cursor(resize.edges) {
                window.set_cursor(icon);
                self.cursor_icon = icon;
                self.hover_resize = true;
            }
            // Drive the resize through Windows' native sizing loop. The manual
            // path below tracks the cursor in window-relative coordinates,
            // which feed back into the window origin when a left or top edge
            // moves and makes those edges shudder.
            #[cfg(windows)]
            if let Some(direction) = resize_direction(resize.edges)
                && window.drag_resize_window(direction).is_ok()
            {
                return true;
            }
            self.window_resize = Some(resize);
            return true;
        }

        if !self.chrome_contains(position) {
            return false;
        }
        match button {
            mouse::Button::Left => {
                let now = Instant::now();
                let double = self
                    .last_chrome_click
                    .is_some_and(|last| now.duration_since(last) < CHROME_DOUBLE_CLICK);
                self.last_chrome_click = Some(now);
                if double {
                    window.set_maximized(!window.is_maximized());
                } else {
                    let _ = window.drag_window();
                }
                true
            }
            mouse::Button::Right => {
                window.show_window_menu(winit::dpi::Position::Physical(PhysicalPosition::new(
                    position.x as i32,
                    position.y as i32,
                )));
                true
            }
            _ => false,
        }
    }

    /// Continue a manual window resize. Returns true while the drag owns the
    /// pointer.
    fn drag_window_resize(&self, position: PhysicalPosition<f64>) -> bool {
        let Some(resize) = &self.window_resize else {
            return false;
        };
        let (outer, size) = resize.sample(position);
        if let Some(window) = &self.window {
            window.set_outer_position(outer);
            if window.request_inner_size(size).is_some() {
                window.request_redraw();
            }
        }
        true
    }

    /// Show the cursor for the active drag or the handle under the pointer.
    fn update_resize_cursor(&mut self, position: PhysicalPosition<f64>) {
        let Some(window) = &self.window else {
            return;
        };
        let icon = self.pane_drag.as_ref().map(PaneDrag::cursor).or_else(|| {
            if self.client_side && window.fullscreen().is_none() && !window.is_maximized() {
                let border = WINDOW_RESIZE_BORDER * window.scale_factor();
                if let Some(icon) =
                    resize_cursor(resize_edges(window.outer_size(), position, border))
                {
                    return Some(icon);
                }
            }
            if self.pane_motion_active() || !self.pressed_buttons.is_empty() || !self.cursor_inside
            {
                return None;
            }
            let mods = self.modifiers;
            let layout = self.layout.as_ref()?;
            let (x, y) = pane_pointer_point(position)?;
            let point = [position.x, position.y];
            if let Some(pane) = layout.float_at(x, y) {
                return (mods == ModifiersState::ALT)
                    .then(|| FloatDrag::begin(pane, layout.content, point))
                    .flatten()
                    .map(|drag| resize_cursor(drag.edges).unwrap_or(CursorIcon::Grab));
            }
            if !mods.is_empty() && mods != ModifiersState::ALT {
                return None;
            }
            resize_cursor(
                layout
                    .dividers_at(
                        point,
                        self.config.background.divider_slop(window.scale_factor()),
                    )
                    .map(|divider| i32::from(divider.is_some())),
            )
        });
        if let Some(icon) = icon {
            if icon != self.cursor_icon {
                window.set_cursor(icon);
                self.cursor_icon = icon;
            }
            self.hover_resize = true;
        } else if self.hover_resize {
            self.hover_resize = false;
            self.sync_cursor();
        }
    }

    fn begin_pane_drag(&mut self, button: mouse::Button) -> bool {
        let mods = self.modifiers;
        if button != mouse::Button::Left
            || !self.pressed_buttons.is_empty()
            || (!mods.is_empty() && mods != ModifiersState::ALT)
        {
            return false;
        }
        let (Some(workspace), Some(layout)) = (self.workspace.as_mut(), self.layout.as_ref())
        else {
            return false;
        };
        let position = self.mouse_position;
        if position.x < 0.0 || position.y < 0.0 {
            return false;
        }
        let point = [position.x, position.y];
        let before = workspace.focused_id();
        let drag = if let Some(pane) = layout.float_at(position.x as u32, position.y as u32) {
            if mods != ModifiersState::ALT {
                return false;
            }
            let Some(drag) = FloatDrag::begin(pane, layout.content, point) else {
                return false;
            };
            workspace.raise_float(pane.id);
            workspace.focus(pane.id);
            PaneDrag::Float(drag)
        } else {
            let dpi = self
                .window
                .as_ref()
                .map_or(1.0, |window| window.scale_factor());
            let dividers = layout.dividers_at(point, self.config.background.divider_slop(dpi));
            let ratios = workspace.divider_ratios(dividers);
            let grips = std::array::from_fn(|axis| dividers[axis].zip(ratios[axis]));
            if grips == [None; 2] {
                return false;
            }
            PaneDrag::Tiled {
                grips,
                origin: point,
            }
        };
        self.pane_drag = Some(drag);
        self.scroller.cancel();
        self.last_mouse_cell = None;
        self.pane_focus_changed(Some(before));
        self.update_resize_cursor(position);
        self.request_content_redraw();
        true
    }

    fn drag_pane(&mut self, position: PhysicalPosition<f64>) -> bool {
        let (Some(drag), Some(workspace)) = (&self.pane_drag, self.workspace.as_mut()) else {
            return false;
        };
        let changed = match drag {
            PaneDrag::Float(drag) => workspace.set_float_rect(
                drag.id,
                drag.sample([position.x, position.y]),
                drag.content,
            ),
            PaneDrag::Tiled { grips, origin } => {
                workspace.drag_dividers(*grips, [position.x - origin[0], position.y - origin[1]])
            }
        };
        if changed {
            self.request_content_redraw();
        }
        true
    }

    fn finish_pane_drag(&mut self) {
        if let Some(drag) = self.pane_drag.take() {
            if drag.resizes() {
                self.apply_layout();
            } else {
                self.update_layout();
            }
            if let Some(window) = &self.window {
                window.request_redraw();
            }
            self.update_resize_cursor(self.mouse_position);
        }
    }

    /// Handle exited child processes: close panes in a multi-pane workspace, or
    /// keep the lone pane open with a prompt when configured.
    fn handle_exited_panes(&mut self, event_loop: &ActiveEventLoop) {
        let tab_before = self.active_tab_id();
        let Some(workspace) = self.workspace.as_mut() else {
            event_loop.exit();
            return;
        };

        let focused_before = workspace.focused_id();
        let mut restored = false;
        for (_, session) in workspace.sessions_mut() {
            if session.try_wait().ok().flatten().is_some() && session.take_ssh_viewer().is_some() {
                session.apply_config(&self.config);
                session.drain();
                restored = true;
            }
        }
        if restored {
            self.apply_layout();
            self.refresh_title();
            if let Some(window) = &self.window {
                window.request_redraw();
            }
        }
        let workspace = self.workspace.as_mut().expect("workspace still exists");
        let exited: Vec<_> = workspace
            .sessions_mut()
            .filter_map(|(id, session)| {
                session
                    .try_wait()
                    .ok()
                    .flatten()
                    .map(|status| (id, status.success()))
            })
            .collect();
        if exited.is_empty() {
            return;
        }

        let pane_count = workspace.sessions_mut().count();
        if pane_count == 1 && exited.len() == 1 && workspace.focused().action.is_none() {
            if workspace.focused().is_config_editor() {
                event_loop.exit();
            } else {
                self.handle_child_exit(event_loop);
            }
            return;
        }

        let animate = self.renderer.is_some()
            && !workspace::motion::swap_duration(&self.config.window).is_zero()
            && !crate::renderer::os_reduced_motion();
        let mut closed = false;
        let mut snapshots = Vec::new();
        let mut results = Vec::new();
        for (id, success) in exited {
            if success
                && let Some(action) = workspace
                    .session(id)
                    .and_then(|session| session.action.as_ref())
            {
                match action.read_result() {
                    Ok(Some(result)) => results.push((action.origin, result)),
                    Ok(None) => {}
                    Err(err) => warn!("invalid action result: {err:#}"),
                }
            }
            let snapshot = if animate {
                workspace
                    .session_mut(id)
                    .map(|session| ClosedPane::take(id, session, id == focused_before))
            } else {
                None
            };
            match workspace.close_pane_id(id) {
                CloseResult::Empty => {
                    event_loop.exit();
                    return;
                }
                CloseResult::Closed => {
                    closed = true;
                    snapshots.extend(snapshot);
                }
                CloseResult::Unchanged => {
                    if let Some((snapshot, session)) = snapshot.zip(workspace.session_mut(id)) {
                        *session.render_state_mut() = snapshot.state;
                    }
                }
            }
        }
        if closed {
            self.start_layout_motion(tab_before, &[], snapshots);
            self.pane_focus_changed(Some(focused_before));
        }
        for (origin, result) in results {
            let Some(workspace) = self.workspace.as_mut() else {
                break;
            };
            let before = Some(workspace.focused_id());
            if self.awaiting_close || !workspace.focus(origin) {
                continue;
            }
            self.pane_focus_changed(before);
            use crate::user_actions::{ActionResult, TextTarget};
            let result = match result {
                ActionResult::Binding(action) => action,
                ActionResult::Text(TextTarget::Copy, text) => {
                    if let Err(err) = crate::input::clipboard::write_text(&text) {
                        warn!("action copy failed: {err}");
                    }
                    continue;
                }
                ActionResult::Text(TextTarget::Paste, text) => {
                    if let Some(workspace) = self.workspace.as_mut()
                        && let Err(err) = workspace.focused_mut().write_action_paste(text)
                    {
                        warn!("action paste failed: {err}");
                    }
                    continue;
                }
            };
            let bounds = self.action_content_bounds();
            let link = self
                .link_pointer()
                .is_some_and(|(pane, point)| pane == origin && self.link_at(pane, point).is_some());
            if self.workspace.as_ref().is_some_and(|workspace| {
                action::available(&result, workspace, self.renderer.is_some(), bounds, link)
            }) {
                self.execute_actions(event_loop, &[result], true, false);
            }
        }
    }

    fn initialize(
        &self,
        event_loop: &ActiveEventLoop,
    ) -> Result<(Arc<Window>, Renderer, Option<Workspace>)> {
        // Resolve the backdrop before creating the window: the no-redirection
        // style can only be requested at creation time.
        let backdrop = BackdropOptions::from_config(&self.config);
        let title = self.config.window.title.as_deref().unwrap_or("Teal");
        let window_config = &self.config.window;
        // `window-width`/`window-height` are in cells; finish sizing the
        // hidden window before launching the PTY.
        let sized_in_cells =
            self.detached_size.is_none() && window_config.width > 0 && window_config.height > 0;
        // Windows `auto` is client-side: the native caption is removed and the
        // tab strip becomes the drag region. `server` keeps the native frame.
        let client_side = window_config.decorations.client_side();
        let mut attributes = Window::default_attributes()
            .with_title(title)
            .with_inner_size(self.detached_size.map_or_else(
                || winit::dpi::Size::Logical(LogicalSize::new(INITIAL_WIDTH, INITIAL_HEIGHT)),
                winit::dpi::Size::Physical,
            ))
            .with_visible(false)
            .with_decorations(!client_side)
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
            // Shadow is opt-in: winit shifts the restored client rect down
            // one pixel, which can clip the bottom of the grid.
            let attributes = attributes
                .with_no_redirection_bitmap(backdrop.enabled)
                .with_undecorated_shadow(client_side && window_config.shadow)
                .with_corner_preference(window_corners(&self.config));
            // The native sizing loop enforces the same minimum as the manual
            // border resize.
            if client_side {
                attributes
                    .with_min_inner_size(PhysicalSize::new(MIN_WINDOW_WIDTH, MIN_WINDOW_HEIGHT))
            } else {
                attributes
            }
        };
        // X11 needs an ARGB visual for the swapchain's alpha to reach the
        // compositor, and `with_transparent` is the only way to request one
        // (the hint cannot be changed after creation). On Wayland it is a
        // harmless hint. Keep the opaque default when the backdrop is off so
        // we do not pay for a translucent visual needlessly.
        #[cfg(target_os = "linux")]
        let attributes = attributes.with_transparent(backdrop.enabled);
        let window = Arc::new(
            event_loop
                .create_window(attributes)
                .context("failed to create the window")?,
        );
        // Ask the compositor for backdrop blur through winit's legacy KDE path
        // (`org_kde_kwin_blur_manager`), which KWin and Hyprland implement.
        // X11 and GNOME ignore it, which is expected for this increment; the
        // translucent X11 surface still works through the ARGB visual above.
        // The app starts with `self.focused = true` (the same startup
        // assumption used by the cursor and trail), so focus does not change
        // the initial request.
        #[cfg(target_os = "linux")]
        window.set_blur(backdrop_blur_wanted(backdrop, self.focused));
        // Re-assert the frame after creation: winit can apply an initial
        // undecorated style before the window is shown, and a later
        // maximize/show would otherwise restore the native caption.
        window.set_decorations(!client_side);
        // winit disables IME by default on Windows and enables it on macOS.
        // Asking for it unconditionally makes composition events available on
        // every platform; the IME state machine suppresses preedit text from
        // the key path while a composition is active.
        //
        // Some Windows IMEs route ordinary key input through composition and
        // can swallow chords before winit reports KeyboardInput. `TEAL_IME=0`
        // disables IME for debugging or for users who do not need it.
        let ime_allowed = std::env::var("TEAL_IME").map_or(true, |value| {
            !matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "0" | "false" | "off" | "no"
            )
        });
        window.set_ime_allowed(ime_allowed);
        #[cfg(windows)]
        let startup_color = {
            let bg = self.config.colors.background;
            [bg.r, bg.g, bg.b]
        };
        #[cfg(windows)]
        if !backdrop.enabled && !sized_in_cells {
            Renderer::show_startup_background(&window, startup_color);
        }
        let renderer_config = RendererConfig::from_config(&self.config);
        let balance = renderer_config.padding_balance;
        let (mut renderer, session) = std::thread::scope(|scope| {
            let (renderer, session) = Renderer::new_configured_with_grid(
                &window,
                backdrop,
                renderer_config,
                |cell, padding| {
                    let outer = self.config.background.outer_gap_px(window.scale_factor());
                    if sized_in_cells {
                        let columns = u16::try_from(window_config.width).unwrap_or(u16::MAX);
                        let rows = u16::try_from(window_config.height).unwrap_or(u16::MAX);
                        let _ = window.request_inner_size(grid_inner_size(
                            cell, padding, outer, columns, rows,
                        ));
                        #[cfg(windows)]
                        if !backdrop.enabled {
                            Renderer::show_startup_background(&window, startup_color);
                        }
                    }
                    if self.workspace.is_some() {
                        return Ok(None);
                    }
                    let size = window.inner_size();
                    let (cols, rows) = crate::renderer::GridFit {
                        shared: Insets::default(),
                        rect: surface_rect(RectPx::content(size.width, size.height, outer)),
                        padding,
                        balance,
                        cell,
                    }
                    .grid_size();
                    let config = &self.config;
                    let command = self.initial_command.as_deref();
                    let initial_pane = self.initial_pane.as_ref();
                    let proxy = self.proxy.clone();
                    std::thread::Builder::new()
                        .name("teal-first-pane".into())
                        .spawn_scoped(scope, move || {
                            if let Some(InitialPane::SessionEditor(host)) = initial_pane {
                                return Session::spawn_action(
                                    (cols, rows, cell.0, cell.1),
                                    proxy,
                                    config,
                                    crate::user_actions::Launch::EditSessions(
                                        host.as_ref().map(Into::into),
                                    ),
                                    PaneId::FIRST,
                                    None,
                                );
                            }
                            if let Some(InitialPane::Remote(target, id)) = initial_pane {
                                return Session::attach_remote(
                                    target,
                                    id.clone().into(),
                                    proxy,
                                    config,
                                    None,
                                    (cols, rows, cell.0, cell.1),
                                    None,
                                );
                            }
                            Session::spawn_with_config_command(
                                cols, rows, cell.0, cell.1, proxy, config, command,
                            )
                        })
                        .map(Some)
                        .context("failed to start the first pane launcher")
                },
            )?;
            let session = session
                .map(|worker| {
                    worker
                        .join()
                        .map_err(|_| anyhow::anyhow!("first pane launcher panicked"))?
                })
                .transpose()?;
            Ok::<_, anyhow::Error>((renderer, session))
        })?;
        // Animations (the cursor trail) run at the display refresh rate.
        if let Some(millihertz) = window
            .current_monitor()
            .and_then(|monitor| monitor.refresh_rate_millihertz())
            .filter(|&millihertz| millihertz > 0)
        {
            renderer.set_frame_interval(Duration::from_secs_f64(1000.0 / f64::from(millihertz)));
        }
        Ok((window, renderer, session.map(Workspace::new)))
    }

    fn detach_window(&mut self, event_loop: &ActiveEventLoop) {
        if !self.can_detach {
            event_loop.exit();
            return;
        }
        let Some(window) = self.window.clone() else {
            return;
        };
        debug!(App, "detaching window");
        self.window_event(event_loop, window.id(), WindowEvent::Focused(false));
        self.viewer = None;
        self.viewer_loader.cancel();
        self.viewer_presented = false;
        let size = window.inner_size();
        if size.width > 0 && size.height > 0 {
            self.detached_size = Some(size);
        }
        window.set_visible(false);
        self.finish_layout_motion();
        self.renderer = None;
        self.desktop_drag = Default::default();
        self.window = None;
        self.layout = None;
        self.terminal_frame_at = None;
        self.content_redraw = false;
    }

    fn open_window(&mut self, event_loop: &ActiveEventLoop) -> Result<()> {
        if let Some(window) = &self.window {
            debug!(App, "showing existing window");
            window.set_minimized(false);
            window.set_visible(true);
            window.request_redraw();
            return Ok(());
        }
        debug!(App, "creating window");
        let (window, renderer, workspace) = self.initialize(event_loop)?;
        let window_id = window.id();
        self.desktop_drag.attach(&window);
        self.window = Some(window);
        self.renderer = Some(renderer);
        if let Some(workspace) = workspace {
            self.workspace = Some(workspace);
        }
        self.apply_layout();
        self.drain_session_wakeups();
        self.refresh_title();
        // Paint composited windows before exposing them.
        if self.window.as_ref().and_then(|window| window.is_visible()) != Some(true) {
            self.window_event(event_loop, window_id, WindowEvent::RedrawRequested);
            if let Some(window) = &self.window {
                window.set_visible(true);
            }
        }
        if let Some(window) = &self.window {
            window.request_redraw();
        }
        self.sync_cursor();
        Ok(())
    }
}

impl ApplicationHandler<SessionEvent> for App {
    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        crate::remote::shutdown();
        if crate::diag::enabled(crate::diag::Topic::Scrollback)
            && let Some(workspace) = self.workspace.as_mut()
        {
            let mut resident = 0;
            let mut compressed = 0;
            let mut panes = 0;
            for (_, session) in workspace.sessions_mut() {
                let usage = session.scrollback_memory();
                // The PageList resident estimate includes the encoded data.
                resident += usage.resident_bytes - usage.compressed_bytes;
                compressed += usage.compressed_bytes;
                panes += 1;
            }
            debug!(
                Scrollback,
                "stats: {panes} panes, {resident} bytes resident backing, {compressed} bytes compressed"
            );
        }
    }

    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if let Err(err) = self.open_window(event_loop) {
            if self.initial_pane.is_some() {
                self.startup_error = Some(err);
            } else {
                warn!("startup failed: {err:#}");
            }
            if self.workspace.is_none() {
                event_loop.exit();
            }
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        self.finish_viewer_load();
        self.finish_file_drop();
        self.desktop_drag.pump();
        self.dispatch_drag();
        // Drive touchpad momentum: wake when the gesture is released and then
        // once per inertia frame until the glide stops.
        let now = Instant::now();
        if self.config_reload_at.is_some_and(|at| at <= now) {
            self.reload_config();
        }
        if self.scroller.next_wakeup().is_some_and(|at| at <= now) {
            let route = self.sync_scroll_route();
            if self.pixel_scroll(route) {
                let [_, pixels] = self.scroller.tick_pixels(now);
                debug!(
                    Scroll,
                    "glide tick pixels={pixels:.1} velocity={:?}",
                    self.scroller.glide_velocity()
                );
                self.apply_pixel_scroll(pixels);
            } else {
                let steps = self.scroller.tick(self.scroll_cell_px(), now);
                self.apply_scroll(steps, route);
            }
        }

        // Merge cursor, workspace, and terminal animation deadlines.
        let animation = self
            .renderer
            .as_ref()
            .and_then(Renderer::next_frame_deadline);
        let now = Instant::now();
        let animation = [animation, self.motion_frame_at, self.terminal_frame_at]
            .into_iter()
            .flatten()
            .min();
        // PTY floods mark content_redraw and wait for the next refresh slot
        // instead of stacking one RedrawRequested per Wakeup.
        let content = self.content_redraw.then(|| {
            self.renderer
                .as_ref()
                .map_or(now, Renderer::next_content_frame_at)
        });
        let due = match (animation, content) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        if due.is_some_and(|at| at <= now)
            && let Some(window) = &self.window
        {
            window.request_redraw();
        }
        let pending = due.filter(|&at| at > now);

        let exit_expiry = PaneExit::expire(&mut self.pane_exits, now);
        let wakeup = [
            self.scroller.next_wakeup(),
            pending,
            self.config_reload_at,
            exit_expiry,
        ]
        .into_iter()
        .flatten()
        .min();
        event_loop.set_control_flow(wakeup.map_or(ControlFlow::Wait, ControlFlow::WaitUntil));
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: SessionEvent) {
        match event {
            SessionEvent::ConfigChanged => {
                self.config_reload_at = Some(Instant::now() + CONFIG_SAVE_QUIET);
            }
            SessionEvent::Wakeup => {
                self.drain_session_wakeups();
            }
            SessionEvent::Spawned => self.finish_pane_launch(event_loop),
            SessionEvent::ServicePane(_, _) => {}
            SessionEvent::SshPrompt { token, request } => {
                if let Some(workspace) = &mut self.workspace {
                    let Some(id) = workspace
                        .sessions_mut()
                        .find_map(|(id, s)| (s.token == token && s.ssh_pending).then_some(id))
                    else {
                        return;
                    };
                    // The prompt may belong to a sibling that won the shared
                    // login. Only move focus away from a disconnected pane.
                    let before = workspace.focused_id();
                    if workspace.focused().disconnected().is_some() {
                        workspace.focus(id);
                    }
                    let session = workspace.session_mut(id).unwrap();
                    session.feed_output(
                        format!(
                            "\r\n[Teal SSH · hidden input · Esc cancels] {}\r\n",
                            request.message
                        )
                        .as_bytes(),
                    );
                    session.ssh_prompt = Some(crate::remote::prompt::Pending::new(request));
                    self.pane_focus_changed(Some(before));
                    if let Some(window) = &self.window {
                        window.request_redraw();
                    }
                }
            }
            SessionEvent::SshAttached { token, result } => {
                if let Ok(result) = result.try_recv() {
                    self.finish_ssh_attach(token, result);
                }
            }
            SessionEvent::Attachment(_) => {}
            SessionEvent::Control(request) => {
                self.finish_viewer_load();
                let result = if Instant::now() >= request.expires_at {
                    Err(anyhow::anyhow!("action request expired"))
                } else {
                    self.control_command(event_loop, &request.command)
                };
                if let Err(error) = &result
                    && !request.command.starts_with(crate::api::PREFIX)
                {
                    debug!(Control, "error: {error:#}");
                }
                let _ = request.reply.send(result);
            }
            SessionEvent::Closed => {
                // Output can still be queued behind the EOF.
                self.drain_session_wakeups();
                self.reconnect_panes(None);
                self.request_content_redraw();
                self.handle_exited_panes(event_loop);
            }
            SessionEvent::Error(err) => {
                warn!("PTY error: {err}");
            }
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: WindowId,
        event: WindowEvent,
    ) {
        if self
            .window
            .as_ref()
            .is_none_or(|window| window.id() != window_id)
        {
            return;
        }
        if self.viewer_event(&event) {
            return;
        }
        match event {
            WindowEvent::CloseRequested => self.detach_window(event_loop),
            WindowEvent::ModifiersChanged(modifiers) => {
                self.modifiers = modifiers.state();
                if self.modifiers != ModifiersState::CONTROL {
                    self.wheel_zoom_remainder = 0.0;
                }
                self.update_resize_cursor(self.mouse_position);
                if self.refresh_link_hover() {
                    self.request_content_redraw();
                }
            }
            WindowEvent::Resized(_)
            | WindowEvent::ScaleFactorChanged { .. }
            | WindowEvent::Moved(_)
            | WindowEvent::Occluded(false) => {
                // A DPI event can arrive before Windows applies the new
                // client size. Read both together at redraw.
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
            }
            WindowEvent::HoveredFile(_) => self.file_hover(),
            WindowEvent::HoveredFileCancelled => self.file_leave(),
            WindowEvent::DroppedFile(path) => self.file_dropped(path),
            WindowEvent::Focused(focused) => {
                if !focused {
                    self.cancel_drag();
                }
                debug!(Input, "focus={focused}");
                let changed = self.focused != focused;
                self.focused = focused;
                if focused {
                    self.clear_bell_title();
                }
                // A composition cannot survive focus loss; clear it so a
                // stale preedit does not suppress typing after refocus.
                if !focused {
                    self.ime.reset();
                    self.consumed_keys.clear();
                    self.scroller.cancel();
                    self.wheel_zoom_remainder = 0.0;
                    self.pressed_buttons.clear();
                    self.reset_selection_gesture(
                        self.workspace.as_ref().map(Workspace::focused_id),
                    );
                    self.finish_pane_drag();
                    self.window_resize = None;
                    self.last_chrome_click = None;
                    self.hover_resize = false;
                    self.last_mouse_cell = None;
                    self.modifiers = ModifiersState::empty();
                    self.link_press = None;
                    if self.clear_link_hover() {
                        self.sync_cursor();
                    }
                }
                if let Some(id) = self.workspace.as_ref().map(Workspace::focused_id) {
                    self.send_focus_event(
                        id,
                        if focused {
                            focus::Event::Gained
                        } else {
                            focus::Event::Lost
                        },
                    );
                }
                if changed {
                    if let Some(renderer) = &mut self.renderer {
                        renderer.reset_cursor_trail();
                    }
                    // Drop or restore the compositor blur with focus, unless
                    // `background-blur-unfocused` keeps it active.
                    #[cfg(target_os = "linux")]
                    if let Some(window) = &self.window {
                        window.set_blur(backdrop_blur_wanted(
                            BackdropOptions::from_config(&self.config),
                            self.focused,
                        ));
                    }
                    if let Some(window) = &self.window {
                        window.request_redraw();
                    }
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
                self.wheel_zoom_remainder = 0.0;
                self.last_mouse_cell = None;
                if let Some(press) = &mut self.link_press {
                    press.canceled = true;
                }
                if self.refresh_link_hover() {
                    self.request_content_redraw();
                }
                // Motion outside the window can still extend a captured
                // selection, but is never reported to the PTY.
            }
            WindowEvent::CursorMoved { position, .. } => {
                self.show_cursor_after_typing();
                let moved = self.mouse_position != position;
                self.mouse_position = position;
                if moved {
                    self.move_drag();
                }
                if self.file_drag.hovering {
                    self.file_drag.position = Some(position);
                    self.file_hover();
                }
                if self.link_press.is_some() {
                    let target = self.link_pointer();
                    if let Some(press) = &mut self.link_press {
                        press.canceled |= target != Some((press.pane, press.point));
                    }
                    if self.refresh_link_hover() {
                        self.request_content_redraw();
                    }
                    return;
                }
                if self.drag_window_resize(position) {
                    return;
                }
                if self.selection_pane.is_some() {
                    if moved {
                        self.drag_selection(false);
                    }
                    return;
                }
                self.update_resize_cursor(position);
                if self.drag_pane(position) {
                    return;
                }
                if !self.cursor_inside || self.pane_motion_active() {
                    return;
                }
                if self.config.window.focus_follows_mouse
                    && self.focused
                    && moved
                    && self.pressed_buttons.is_empty()
                {
                    self.focus_pane_at_pointer();
                }
                if self.refresh_link_hover() {
                    self.request_content_redraw();
                }
                let button = self.pressed_buttons.first().copied();
                self.write_mouse(mouse::Action::Motion, button);
            }
            WindowEvent::MouseInput { state, button, .. } => {
                if button == winit::event::MouseButton::Left && state == ElementState::Released {
                    self.cancel_drag();
                }
                let Some(button) = winit_bridge::mouse_button_from_winit(button) else {
                    return;
                };
                if button == mouse::Button::Left
                    && state == ElementState::Released
                    && self.handle_link_button(state)
                {
                    return;
                }
                if let Some(pane) = self.selection_pane {
                    if button == mouse::Button::Left && state == ElementState::Released {
                        self.selection_pane = None;
                        self.finish_selection(pane);
                    }
                    return;
                }
                if self.pane_motion_active() {
                    return;
                }
                if self.window_resize.is_some() {
                    if button == mouse::Button::Left && state == ElementState::Released {
                        self.window_resize = None;
                    }
                    return;
                }
                if self.pane_drag.is_some() {
                    if button == mouse::Button::Left && state == ElementState::Released {
                        self.finish_pane_drag();
                    }
                    return;
                }
                // Partty moves the window from anywhere in the client area
                // with Alt+Shift + primary drag. Capture it before the
                // terminal sees the press so it cannot start a selection.
                let drag_mods = self.modifiers;
                if state == ElementState::Pressed
                    && button == mouse::Button::Left
                    && drag_mods.alt_key()
                    && drag_mods.shift_key()
                    && !drag_mods.control_key()
                    && !drag_mods.super_key()
                    && let Some(window) = &self.window
                    && window.drag_window().is_ok()
                {
                    return;
                }
                if state == ElementState::Pressed && self.begin_window_chrome(button) {
                    return;
                }
                if state == ElementState::Pressed && self.begin_pane_drag(button) {
                    return;
                }
                if button == mouse::Button::Left
                    && state == ElementState::Pressed
                    && (self.open_image() || self.handle_link_button(state))
                {
                    return;
                }
                match state {
                    ElementState::Pressed => {
                        if self.pressed_buttons.is_empty() {
                            self.focus_pane_at_pointer();
                        }
                        if button == mouse::Button::Left {
                            self.arm_drag();
                            if !self.mouse_reporting() {
                                if self.pressed_buttons.is_empty() {
                                    self.begin_selection();
                                }
                                return;
                            }
                            let pane = self.workspace.as_ref().map(Workspace::focused_id);
                            self.reset_selection_gesture(pane);
                            if self.workspace.as_mut().is_some_and(|workspace| {
                                workspace.focused_mut().clear_selection_if_present()
                            }) {
                                self.request_content_redraw();
                            }
                        }
                        if !self.pressed_buttons.contains(&button) {
                            self.pressed_buttons.push(button);
                        }
                    }
                    ElementState::Released => {
                        if !self.pressed_buttons.contains(&button) {
                            return;
                        }
                        self.pressed_buttons.retain(|&b| b != button);
                    }
                }
                self.write_mouse(winit_bridge::mouse_action_from_winit(state), Some(button));
            }
            WindowEvent::MouseWheel { delta, phase, .. } => {
                if self.handle_wheel_zoom(event_loop, delta, phase) {
                    return;
                }
                if self.pane_motion_active() || self.pane_drag.is_some() {
                    return;
                }
                if matches!(phase, TouchPhase::Started | TouchPhase::Cancelled) {
                    self.scroller.cancel();
                }
                if phase == TouchPhase::Cancelled {
                    return;
                }
                let route = self.sync_scroll_route();
                let delta = winit_bridge::scroll_delta(delta, INVERT_SCROLL);
                let cell = self.scroll_cell_px();
                let pixel_scroll = self.pixel_scroll(route);
                let now = Instant::now();
                if crate::diag::enabled(crate::diag::Topic::Scroll) {
                    let dt_ms = self
                        .last_scroll_at
                        .map_or(0.0, |last| now.duration_since(last).as_secs_f64() * 1000.0);
                    debug!(
                        Scroll,
                        "+{dt_ms:.1}ms phase={phase:?} delta={delta:?} pixel_scroll={pixel_scroll}"
                    );
                }
                self.last_scroll_at = Some(now);
                #[cfg(windows)]
                if delta.unit == scroll::Unit::Lines {
                    if route != ScrollRoute::Viewport {
                        let steps = self.scroller.native_wheel_reports(delta);
                        self.apply_scroll(steps, route);
                    } else if pixel_scroll {
                        let pixels = self.scroller.native_wheel_pixels(
                            delta,
                            self.native_wheel_rows(),
                            cell[1],
                        );
                        self.apply_pixel_scroll(pixels);
                    } else {
                        let steps =
                            self.scroller
                                .native_wheel(delta, self.native_wheel_rows(), cell[1]);
                        self.apply_scroll(steps, route);
                    }
                    return;
                }
                if pixel_scroll {
                    let [_, pixels] = self.scroller.scroll_pixels(delta, cell, now);
                    self.apply_pixel_scroll(pixels);
                } else {
                    let steps = self.scroller.scroll(delta, cell, now);
                    self.apply_scroll(steps, route);
                }
                // Wayland reports the finger lifting as axis_stop in the
                // same merged event (TouchPhase::Ended), with any final
                // delta already fed above. Start momentum here, in the stop
                // event, like Kitty, instead of inferring the release
                // RELEASE_GAP later; the tick emits the first interval now.
                // Platforms without a stop phase keep the inferred path in
                // about_to_wait, and an empty delta (stop-only event) still
                // releases the samples collected so far.
                if phase == TouchPhase::Ended {
                    self.scroller.release(now);
                    debug!(
                        Scroll,
                        "glide release velocity={:?}",
                        self.scroller.glide_velocity()
                    );
                    if pixel_scroll {
                        let [_, pixels] = self.scroller.tick_pixels(now);
                        self.apply_pixel_scroll(pixels);
                    } else {
                        let steps = self.scroller.tick(cell, now);
                        self.apply_scroll(steps, route);
                    }
                }
            }
            WindowEvent::KeyboardInput {
                event,
                is_synthetic,
                ..
            } => {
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

                // Kitty must not see a release for a consumed press.
                let physical = event.physical_key;
                if (event.state == ElementState::Released
                    && self.consumed_keys.remove(&physical).is_some())
                    || (event.repeat && self.consumed_keys.get(&physical) == Some(&true))
                {
                    return;
                }
                if event.state == ElementState::Pressed && !event.repeat {
                    self.consumed_keys.remove(&physical);
                }

                // Intercept credentials before key logging, bindings, or PTY encoding.
                if let Some(session) = self.workspace.as_mut().map(Workspace::focused_mut)
                    && let Some(prompt) = &mut session.ssh_prompt
                {
                    if event.state == ElementState::Pressed {
                        self.consumed_keys.insert(physical, true);
                        if !self.ime.composing() && prompt.key(&event, self.modifiers) {
                            session.ssh_prompt = None;
                            if session.ssh_pending {
                                session.feed_output(b"[Teal SSH] Prompt closed.\r\n");
                                self.request_content_redraw();
                            }
                        }
                    }
                    return;
                }

                // Winit reports modifiers from the native key message and
                // filters AltGr according to the active keyboard layout.
                let mods = self.modifiers;
                let mut key_event = winit_bridge::key_event_from_winit_composing(
                    &event,
                    mods,
                    self.ime.composing(),
                );
                let interrupt = mods == ModifiersState::CONTROL
                    && (key_event.key == key::Key::KeyC
                        || key_event.unshifted_codepoint == u32::from('c'));
                if interrupt {
                    key_event.composing = false;
                }
                debug!(Input, "key event {key_event:?}");

                // Configured keybindings take precedence over key encoding.
                if self.handle_binding(event_loop, &key_event, physical, interrupt) {
                    self.consumed_keys.entry(physical).or_insert(false);
                    return;
                }
                if let Some(session) = self.workspace.as_mut().map(Workspace::focused_mut)
                    && session.disconnected().is_some()
                {
                    if event.state == ElementState::Pressed && !event.repeat && !session.ssh_pending
                    {
                        let token = session.token;
                        match key_event.key {
                            key::Key::Enter => self.reconnect_panes(Some(token)),
                            key::Key::Escape => {
                                session.end_disconnected_viewer();
                                self.handle_exited_panes(event_loop);
                            }
                            _ => {}
                        }
                    }
                    return;
                }

                // Host-level clipboard binding fallback. Its bytes are paste
                // traffic, so they never go through key encoding.
                if let Some(code) = winit_bridge::paste_shortcut_key(&event, mods) {
                    self.paste_clipboard();
                    self.consumed_keys.insert(PhysicalKey::Code(code), true);
                    return;
                }

                let Some(session) = self.workspace.as_mut().map(Workspace::focused_mut) else {
                    return;
                };
                let clear_selection = event.state == ElementState::Pressed
                    && !key_event.key.modifier()
                    && (self.config.terminal.selection_clear_on_typing
                        || key_event.key == key::Key::Escape);
                let (selection_cleared, scrolled) = match session.write_key(
                    &key_event,
                    &mut self.key_bytes,
                    clear_selection,
                    self.config.terminal.scroll_to_bottom.keystroke,
                ) {
                    Ok(changed) => changed,
                    Err(err) => {
                        warn!("key write failed: {err}");
                        return;
                    }
                };
                if self.key_bytes.is_empty() {
                    return;
                }
                self.scroller.cancel();
                if scrolled && let Some(window) = &self.window {
                    window.request_redraw();
                }
                debug!(Input, "encoded {:02x?}", self.key_bytes);
                self.hide_cursor_for_typing();
                if selection_cleared {
                    self.reset_selection_gesture(
                        self.workspace.as_ref().map(Workspace::focused_id),
                    );
                    self.request_content_redraw();
                }
            }
            WindowEvent::Ime(event) => {
                if let Some(session) = self.workspace.as_mut().map(Workspace::focused_mut)
                    && let Some(prompt) = &mut session.ssh_prompt
                {
                    if let Some(text) = self.ime.update(&event) {
                        prompt.push(text);
                    }
                    return;
                }
                debug!(Input, "ime {event:?}");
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
                    warn!("IME commit write failed: {err}");
                }
                let selection_cleared = self.config.terminal.selection_clear_on_typing
                    && session.clear_selection_if_present();
                if selection_cleared {
                    self.reset_selection_gesture(
                        self.workspace.as_ref().map(Workspace::focused_id),
                    );
                    self.request_content_redraw();
                }
            }
            WindowEvent::RedrawRequested => {
                self.finish_viewer_load();
                let Some(window) = self.window.as_ref() else {
                    return;
                };
                let size = window.inner_size();
                if window.is_minimized() == Some(true) || size.width == 0 || size.height == 0 {
                    self.motion_frame_at = None;
                    self.terminal_frame_at = None;
                    self.content_redraw = false;
                    return;
                }
                // A hold has no complete frame. Presenting the last snapshot
                // would spend a refresh slot and advance the pacing clock, so
                // defer until the release wakeup requests the redraw.
                // A closing viewer must still reveal the last complete frame.
                if self.viewer.is_none() && !self.viewer_presented && self.all_panes_held() {
                    self.content_redraw = false;
                    return;
                }
                let Some(renderer) = self.renderer.as_mut() else {
                    return;
                };
                let scale = window.scale_factor() as f32;
                let dpi_changed = match renderer.set_scale_factor(scale) {
                    Ok(changed) => changed,
                    Err(err) => {
                        warn!("DPI change failed: {err:#}");
                        return;
                    }
                };
                let surface_resize = renderer.resize(size.width, size.height);
                let previous_content = self.layout.as_ref().map(|layout| layout.content);
                self.update_layout_for_size(size);
                let now = Instant::now();
                let pane_motion = self.pane_motion_active() || !self.pane_exits.is_empty();
                let reduced_motion = pane_motion && crate::renderer::os_reduced_motion();
                if dpi_changed
                    || reduced_motion
                    || previous_content != self.layout.as_ref().map(|layout| layout.content)
                    || self
                        .layout_motion
                        .as_ref()
                        .is_some_and(|motion| self.layout.as_ref() != Some(&motion.target))
                {
                    self.finish_layout_motion();
                } else if self
                    .layout_motion
                    .as_ref()
                    .is_some_and(|motion| motion.timeline.finished(now))
                {
                    self.layout_motion = None;
                    self.presented_motion = None;
                }
                self.pane_exits.retain(|exit| !exit.timeline.finished(now));
                if self.font_motion.as_ref().is_some_and(|motion| {
                    motion.timeline.finished(now)
                        || reduced_motion
                        || !self.layout.as_ref().is_some_and(|layout| {
                            layout.panes.iter().any(|pane| pane.id == motion.pane)
                        })
                }) {
                    self.finish_font_motion();
                }
                if let Some(motion) = &self.layout_motion {
                    if let Some(presented) = &mut self.presented_motion {
                        motion.sample_bounds(now, presented);
                    } else {
                        self.presented_motion = Some(motion.sample(now));
                    }
                }
                self.motion_frame_at = [
                    self.layout_motion.as_ref().map(|motion| &motion.timeline),
                    self.font_motion.as_ref().map(|motion| &motion.timeline),
                ]
                .into_iter()
                .flatten()
                .chain(self.pane_exits.iter().map(|exit| &exit.timeline))
                .filter_map(|timeline| timeline.next_frame(now, self.motion_interval))
                .chain(
                    self.viewer
                        .as_mut()
                        .and_then(|viewer| viewer.advance(now, self.motion_interval)),
                )
                .min();

                self.terminal_frame_at = None;
                let (Some(renderer), Some(workspace)) =
                    (self.renderer.as_mut(), self.workspace.as_mut())
                else {
                    return;
                };
                let Some(target_layout) = self.layout.as_ref() else {
                    return;
                };
                let backing = self
                    .layout_motion
                    .as_ref()
                    .map_or(target_layout, |motion| &motion.backing);
                // Clip existing grids during motion and reflow once at rest.
                // New panes start with their final grid behind the reveal.
                action::fit_workspace_layout(workspace, renderer, backing);
                if let Err(err) = surface_resize {
                    warn!("resize failed: {err:#}");
                    return;
                }
                let capture_start = Instant::now();
                let window_focused = self.focused;
                let focused_id = workspace.focused_id();
                for pane in &target_layout.panes {
                    if pane.rect.width != 0
                        && pane.rect.height != 0
                        && let Some(session) = workspace.session_mut(pane.id)
                    {
                        session.capture_output(capture_start);
                        let focused = window_focused && pane.id == focused_id;
                        if let Some(at) = session.animation_deadline(capture_start, focused) {
                            self.terminal_frame_at =
                                Some(self.terminal_frame_at.map_or(at, |other| at.min(other)));
                        }
                    }
                }
                renderer.record_snapshot(capture_start.elapsed());
                self.refresh_link_hover();
                let (Some(renderer), Some(workspace), Some(target_layout)) = (
                    self.renderer.as_mut(),
                    self.workspace.as_mut(),
                    self.layout.as_ref(),
                ) else {
                    return;
                };
                let layout = self.presented_motion.as_ref().unwrap_or(target_layout);
                let backing = self
                    .layout_motion
                    .as_ref()
                    .map_or(target_layout, |motion| &motion.backing);
                let mut panes = Vec::with_capacity(layout.panes.len() + self.pane_exits.len());
                for (index, (pane, target)) in layout.panes.iter().zip(&backing.panes).enumerate() {
                    if pane.rect.width == 0 || pane.rect.height == 0 {
                        continue;
                    }
                    let Some(session) = workspace.session(pane.id) else {
                        continue;
                    };
                    let zoom = self
                        .font_motion
                        .as_ref()
                        .filter(|motion| motion.pane == pane.id)
                        .map(|motion| motion.sample(now));
                    let motion = self.layout_motion.as_ref();
                    let visual = motion.map_or_else(
                        || PaneVisual::settled(pane.floating),
                        |motion| motion.visual(index, now),
                    );
                    panes.push(PaneFrame {
                        id: pane.id.get(),
                        viewport_generation: session.viewport_generation(),
                        state: session.render_state(),
                        viewer: None,
                        generation: session.render_generation(),
                        rect: surface_rect(pane.rect),
                        layout_size: [target.rect.width, target.rect.height],
                        // Layout already orders tiled, tab-local and follow panes
                        // exactly as their hit tests see them.
                        z_index: (index
                            + if motion.is_some_and(|motion| motion.raised(index)) {
                                layout.panes.len()
                            } else {
                                0
                            }) as u64,
                        floating: pane.floating,
                        float_mix: visual.float_mix,
                        floating_opacity: self
                            .config
                            .background
                            .floating_pane_opacity
                            .map(|a| a as f32),
                        backdrop_blur: self.config.background.floating_pane_blur as f32 * scale,
                        corner_radius: self.config.background.radius_px(visual.float_mix, scale),
                        shared: Insets::shared(target, backing.content, workspace.shared_border),
                        border: crate::renderer::pane_border(
                            &self.config,
                            self.focused && pane.id == focused_id,
                            scale,
                        ),
                        moving: self.layout_motion.is_some(),
                        opacity: visual.opacity,
                        font_size: session.font_size_override(),
                        font_scale: zoom.as_ref().map_or(1.0, |sample| sample.scale),
                        font_origin: zoom.map(|sample| sample.origin),
                        scroll_offset: session.scroll_offset_px(),
                        focused: self.focused && pane.id == focused_id,
                    });
                }
                for (index, exit) in self.pane_exits.iter().enumerate() {
                    let (rect, opacity) = exit.sample(now);
                    let focused = self.focused && exit.pane.was_focused;
                    panes.push(PaneFrame {
                        id: exit.pane.id.get(),
                        viewport_generation: 0,
                        state: &exit.pane.state,
                        viewer: None,
                        generation: exit.pane.generation,
                        rect: surface_rect(rect),
                        layout_size: [exit.layout.rect.width, exit.layout.rect.height],
                        z_index: (2 * layout.panes.len() + index) as u64,
                        floating: exit.layout.floating,
                        float_mix: exit.float_mix,
                        floating_opacity: self
                            .config
                            .background
                            .floating_pane_opacity
                            .map(|a| a as f32),
                        backdrop_blur: self.config.background.floating_pane_blur as f32 * scale,
                        corner_radius: self.config.background.radius_px(exit.float_mix, scale),
                        shared: Insets::shared(
                            &exit.layout,
                            layout.content,
                            workspace.shared_border,
                        ),
                        border: crate::renderer::pane_border(&self.config, focused, scale),
                        moving: true,
                        opacity,
                        font_size: exit.pane.font_size,
                        font_scale: 1.0,
                        font_origin: None,
                        scroll_offset: exit.pane.scroll_offset,
                        focused,
                    });
                }
                if let Some(viewer) = &mut self.viewer {
                    panes.push(viewer.frame(size));
                }
                let bg = self.config.colors.background;
                let clear_rgb = [bg.r, bg.g, bg.b];
                // On Wayland the first presented buffer is what makes the
                // window visible, and frame callbacks are driven by the
                // compositor. Tell winit immediately before the renderer
                // submits its present so the frame is accounted for.
                #[cfg(target_os = "linux")]
                if let Some(window) = self.window.as_ref() {
                    window.pre_present_notify();
                }
                if let Err(err) = renderer.render_panes(&panes, None, clear_rgb) {
                    warn!("render failed: {err:#}");
                    return;
                }
                self.viewer_presented = self.viewer.is_some();
                self.content_redraw = false;
                // Dirty flags were consumed by this Present; clear them so the
                // next update only marks rows that change afterwards.
                for pane in &layout.panes {
                    if pane.rect.width != 0
                        && pane.rect.height != 0
                        && let Some(session) = workspace.session_mut(pane.id)
                    {
                        session.render_state_mut().clean();
                    }
                }
            }
            _ => {}
        }
    }
}

fn wheel_report_count(steps: i32) -> usize {
    (steps.unsigned_abs() as usize).min(MAX_WHEEL_REPORTS_PER_AXIS)
}

fn repeat_encoded_report(bytes: &mut Vec<u8>, start: usize, count: usize) {
    let end = bytes.len();
    let repeats = count.saturating_sub(1);
    if end != start && repeats != 0 {
        bytes.reserve((end - start) * repeats);
        for _ in 0..repeats {
            bytes.extend_from_within(start..end);
        }
    }
}

#[cfg(test)]
#[test]
fn wheel_reports_repeat_only_the_new_bytes_and_bound_extreme_deltas() {
    let mut bytes = b"verticalhorizontal".to_vec();
    repeat_encoded_report(&mut bytes, b"vertical".len(), 2);
    assert_eq!(bytes, b"verticalhorizontalhorizontal");
    repeat_encoded_report(&mut bytes, b"verticalhorizontalhorizontal".len(), 3);
    assert_eq!(bytes, b"verticalhorizontalhorizontal");
    assert_eq!(wheel_report_count(i32::MIN), MAX_WHEEL_REPORTS_PER_AXIS);
    assert_eq!(wheel_report_count(-3), 3);
}

#[cfg(test)]
#[test]
fn pixel_scroll_uses_each_cell_axis() {
    let mut scroller = scroll::Scroller::new(false);
    let steps = scroller.scroll(
        scroll::Delta {
            x: 12.0,
            y: 12.0,
            unit: scroll::Unit::Pixels,
        },
        [8.0, 16.0],
        Instant::now(),
    );
    assert_eq!(steps, scroll::Steps { x: 1, y: 0 });
}

#[cfg(test)]
#[test]
fn scroll_inertia_starts_at_release_and_integrates_across_delayed_frames() {
    let now = Instant::now();
    let cell = [10.0; 2];
    let gesture = scroll::Delta {
        x: 0.0,
        y: 20.0,
        unit: scroll::Unit::Pixels,
    };
    let mut scroller = scroll::Scroller::new(true);
    scroller.scroll(gesture, cell, now);
    scroller.scroll(gesture, cell, now + Duration::from_millis(10));
    scroller.scroll(gesture, cell, now + Duration::from_millis(20));
    let release = scroller.next_wakeup().unwrap();
    assert!(scroller.tick(cell, release).is_zero());
    assert!(scroller.is_gliding());
    // Release speed is 20 px per 8 ms tick = 2.5 px/ms. Exponential decay
    // with tau = 196 ms travels 2.5 * 196 * (1 - exp(-500/196)) ~= 452 px in
    // the first 500 ms, i.e. 45 lines at 10 px per line.
    assert_eq!(
        scroller.tick(cell, release + Duration::from_millis(500)).y,
        45
    );
    // The tail adds ~38 px; with the 1.8 px remainder from the first tick it
    // totals ~40 px, i.e. 3 more lines, then the glide stops.
    assert_eq!(
        scroller.tick(cell, release + Duration::from_millis(2000)).y,
        3
    );
    assert_eq!(scroller.next_wakeup(), None);
}

#[cfg(test)]
#[test]
fn native_wheel_uses_one_default_scale_for_full_and_fractional_packets() {
    let mut scroller = scroll::Scroller::new(true);
    let wheel = |y| scroll::Delta {
        x: 0.0,
        y,
        unit: scroll::Unit::Lines,
    };
    let input = [1.0, 0.5, 0.25, 0.125, 0.125];
    let total: i32 = input
        .into_iter()
        .map(|y| scroller.native_wheel(wheel(y), 5.0, 16.0).y)
        .sum();
    assert_eq!(total, 10);
    assert_eq!(scroller.next_wakeup(), None);

    assert_eq!(scroller.native_wheel(wheel(0.125), 5.0, 16.0).y, 1);
    assert_eq!(scroller.native_wheel(wheel(-0.125), 5.0, 16.0).y, -1);
    assert_eq!(scroller.native_wheel(wheel(1.0), 0.0, 16.0).y, 0);
}

#[cfg(test)]
#[test]
fn native_wheel_reports_count_notches_instead_of_scrollback_rows() {
    let mut scroller = scroll::Scroller::new(false);
    let wheel = |x, y| scroll::Delta {
        x: f64::from(x as f32 / 120.0),
        y: f64::from(y as f32 / 120.0),
        unit: scroll::Unit::Lines,
    };
    assert_eq!(scroller.native_wheel_reports(wheel(0, 120)).y, 1);
    assert_eq!(scroller.native_wheel_reports(wheel(0, 240)).y, 2);
    assert!(scroller.native_wheel_reports(wheel(-80, 80)).is_zero());
    assert_eq!(
        scroller.native_wheel_reports(wheel(-40, 40)),
        scroll::Steps { x: -1, y: 1 }
    );
    assert!(scroller.native_wheel_reports(wheel(0, 100)).is_zero());
    assert!(scroller.native_wheel_reports(wheel(0, -40)).is_zero());
    assert_eq!(scroller.native_wheel_reports(wheel(0, -80)).y, -1);
}

#[cfg(test)]
#[test]
fn separate_scroll_gestures_do_not_share_velocity_samples() {
    let now = Instant::now();
    let cell = [10.0; 2];
    let gesture = scroll::Delta {
        x: 0.0,
        y: 20.0,
        unit: scroll::Unit::Pixels,
    };
    let mut scroller = scroll::Scroller::new(true);
    scroller.scroll(gesture, cell, now);
    scroller.scroll(gesture, cell, now + Duration::from_millis(50));
    assert!(
        scroller
            .tick(cell, scroller.next_wakeup().unwrap())
            .is_zero()
    );
    assert_eq!(scroller.next_wakeup(), None);
}

#[cfg(test)]
#[test]
fn rejected_mouse_report_does_not_suppress_motion_after_format_change() {
    use crate::terminal::mouse::Format;

    let size = mouse_encode::Size {
        screen: mouse_encode::ScreenSize {
            width: 1_000,
            height: 1_000,
        },
        cell: mouse_encode::CellSize {
            width: 1,
            height: 1,
        },
        padding: mouse_encode::Padding::default(),
    };
    let event = mouse_encode::Event {
        action: mouse::Action::Motion,
        pos: mouse_encode::Pos { x: 300.0, y: 20.0 },
        ..Default::default()
    };
    let mut last_cell = None;
    let mut bytes = Vec::new();
    for format in [Format::X10, Format::Sgr] {
        mouse_encode::encode(
            event,
            mouse_encode::Options {
                event: MouseEvent::Any,
                format,
                size,
                last_cell: Some(&mut last_cell),
                ..Default::default()
            },
            &mut bytes,
        );
    }
    assert_eq!(bytes, b"\x1b[<35;301;21M");
}

const fn surface_rect(rect: RectPx) -> SurfaceRect {
    SurfaceRect {
        x: rect.x,
        y: rect.y,
        width: rect.width,
        height: rect.height,
    }
}

/// The window inner size that fits a grid, pane padding and both outer gaps.
fn grid_inner_size(
    (cell_width, cell_height): (u32, u32),
    padding: crate::renderer::Insets,
    outer: u32,
    columns: u16,
    rows: u16,
) -> PhysicalSize<u32> {
    PhysicalSize::new(
        (u32::from(columns.max(1)) * cell_width + padding.left + padding.right)
            .saturating_add(outer.saturating_mul(2)),
        (u32::from(rows.max(1)) * cell_height + padding.top + padding.bottom)
            .saturating_add(outer.saturating_mul(2)),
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

#[cfg(windows)]
fn window_corners(config: &Config) -> winit::platform::windows::CornerPreference {
    use crate::config::window::WindowCorners;
    use winit::platform::windows::CornerPreference;
    match config.window.corners {
        WindowCorners::Auto => CornerPreference::Default,
        WindowCorners::Square => CornerPreference::DoNotRound,
        WindowCorners::Round => CornerPreference::Round,
        WindowCorners::Small => CornerPreference::RoundSmall,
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
            let luminance = 0.0722f64.mul_add(
                f64::from(bg.b),
                0.7152f64.mul_add(f64::from(bg.g), 0.2126 * f64::from(bg.r)),
            );
            Some(if luminance > 127.5 {
                Theme::Light
            } else {
                Theme::Dark
            })
        }
    }
}
