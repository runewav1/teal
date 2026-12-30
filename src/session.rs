//! One terminal surface: terminal state, render state, and backend.
//!
//! The PTY reader parses into shared terminal state on its dedicated thread.
//! The application takes `Termio`'s mutex to build the render state, answer
//! input queries, and apply user actions.

use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use winit::event_loop::EventLoopProxy;

use crate::config::app::{Command as ConfigCommand, WorkingDirectory};
use crate::config::terminal::XtChecksumExtension;
use crate::config::{Config, CursorStyle};
use crate::effects::HostEvent;
use crate::input::{key, key_encode};
use crate::io_thread::{IoEvent, IoThread};
use crate::pty::{CommandBuilder, Pty, PtySize};
use crate::terminal::csi;
use crate::terminal::cursor;
use crate::terminal::kitty::dnd;
use crate::terminal::modes::Mode;
use crate::terminal::pagelist::{MemoryUsage, Pin};
use crate::terminal::point::{Coordinate, Point, Tag};
use crate::terminal::render::RenderState;
use crate::terminal::screen::SelectionString;
use crate::terminal::selection::Selection;
use crate::terminal::selection_gesture::{
    Autoscroll, AutoscrollTick, Behavior, DEFAULT_BEHAVIORS, Drag, Press, Release,
    SelectionGesture, Timestamp,
};
use crate::terminal::terminal::{
    CellSizePx, Colors as TerminalColors, Options as TerminalOptions, Resize as TerminalResize,
    ScrollViewport, Terminal,
};
use crate::terminal::terminfo::DEFAULT_TERM;
use crate::terminal::xt_checksum;
use crate::termio::{self, Termio};
use crate::user_actions::Surface;

mod capture;
#[cfg(unix)]
mod interruptible;
mod stdio;
pub(crate) use capture::{Capture, CellRange};
pub(crate) mod theme;
pub use theme::Theme;

/// Event sent from the session's background threads to the application loop.
#[derive(Debug)]
pub enum SessionEvent {
    /// A source used by the application's configuration changed on disk.
    ConfigChanged,
    /// Parsed output or a timer event is ready to be observed.
    Wakeup,
    /// The pane launcher has delivered a completed session.
    Spawned,
    SshPrompt {
        token: u64,
        request: crate::remote::prompt::Request,
    },
    /// A connection requested from an existing pane has completed.
    SshAttached {
        token: u64,
        result: std::sync::mpsc::Receiver<Result<Box<Session>>>,
    },
    /// A command-line client requested an action or the live action list.
    Control(crate::control::Request),
    /// A local bridge requested access to a headless session.
    Attachment(crate::attachment::OwnerRequest),
    /// A service-owned PTY produced output or exited.
    ServicePane(crate::attachment::PtyId, ServicePaneEvent),
    /// The PTY reader reached EOF.
    Closed,
    /// The PTY reader failed.
    Error(String),
}

#[derive(Debug)]
pub enum ServicePaneEvent {
    Wakeup,
    Closed,
    Error(String),
}

/// A change in the order it is applied to the authoritative terminal.
#[derive(Debug)]
pub enum TerminalUpdate<Output = Box<[u8]>> {
    /// Unmodified bytes read from the PTY.
    Output(Output),
    /// A size change applied by the owner.
    Resize(TerminalResize),
    /// Defaults applied between two PTY output frames.
    Theme(Theme),
}

/// Identifies the viewer currently allowed to control a headless session.
#[derive(Debug, Clone)]
pub struct Viewer(Arc<()>);

impl Viewer {
    pub(crate) fn same_as(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

/// Initial state and ordered updates for one viewer.
pub struct AttachedTerminal {
    pub viewer: Viewer,
    pub snapshot: Vec<u8>,
    pub ready_len: usize,
    pub(crate) cols: u16,
    pub updates: crate::attachment::UpdateReceiver,
}

#[derive(Clone)]
pub(crate) enum SessionEvents {
    Window(EventLoopProxy<SessionEvent>),
    Headless {
        sender: std::sync::mpsc::Sender<SessionEvent>,
        id: Option<crate::attachment::PtyId>,
    },
}

impl SessionEvents {
    pub(crate) fn send_event(&self, event: SessionEvent) -> bool {
        match self {
            Self::Window(proxy) => proxy.send_event(event).is_ok(),
            Self::Headless { sender, id: None } => sender.send(event).is_ok(),
            Self::Headless {
                sender,
                id: Some(id),
            } => {
                let event = match event {
                    SessionEvent::Wakeup => ServicePaneEvent::Wakeup,
                    SessionEvent::Closed => ServicePaneEvent::Closed,
                    SessionEvent::Error(error) => ServicePaneEvent::Error(error),
                    _ => return false,
                };
                sender.send(SessionEvent::ServicePane(*id, event)).is_ok()
            }
        }
    }
}

/// A terminal session and its child process.
pub struct Session {
    pub(crate) token: u64,
    pub(crate) ssh_pending: bool,
    pub(crate) attach_reply: crate::control::AttachReply,
    pub(crate) ssh_prompt: Option<crate::remote::prompt::Pending>,
    ssh_parent: Option<Box<Session>>,
    profile: Option<crate::config::profiles::Profile>,
    pub(crate) program: std::ffi::OsString,
    render_state: RenderState,
    /// Parser and terminal state, shared with the reader and IO threads.
    termio: Arc<Mutex<Termio>>,
    /// Set while a [`SessionEvent::Wakeup`] is queued but not yet drained.
    /// Background threads use it to coalesce work into one
    /// application wakeup.
    wakeup_pending: Arc<AtomicBool>,
    // `backend` drops before `io` so the child or transport closes first
    // and closes the pipe before the IO thread is joined. A write blocked in
    // the platform pipe then returns instead of stalling shutdown.
    backend: SessionBackend,
    io: IoThread,
    pub(crate) action: Option<crate::user_actions::Running>,
    cell_width: u32,
    cell_height: u32,
    font_size_override: Option<f32>,
    cols: u16,
    rows: u16,
    /// Bumped on every render state update; see [`Self::render_generation`].
    render_generation: u64,
    /// See [`Self::viewport_generation`].
    viewport_generation: u64,
    /// Whether the viewport was scrolled away from the active area at the
    /// last render state update.
    viewport_scrolled: bool,
    /// Pixels into the first viewport row, kept separately from its pinned row.
    scroll_offset: f64,
    /// When the child process was spawned.
    spawned_at: Instant,
    /// Working directory given to the child at spawn, before the shell reports
    /// one. Used as [`Self::cwd`]'s fallback while a new pane has no report.
    spawn_cwd: Option<PathBuf>,
    image_frame_at: Option<Instant>,
    blink_at: Option<Instant>,
    /// Effect events collected from the handler by the host drain.
    events: Vec<HostEvent>,
    /// The host has observed output that has not reached a snapshot yet.
    snapshot_pending: bool,
    /// True while synchronized output (mode 2026) holds rendering.
    render_held: bool,
    /// Latest selection auto-scroll tick from the IO thread, if unread.
    selection_scroll_tick: Option<bool>,
    selection_gesture: SelectionGesture,
    is_config_editor: bool,
    paste_path_syntax: crate::input::clipboard::PathSyntax,
    image_pastes: crate::input::clipboard::ImagePastes,
    dropped_files: crate::remote::transfer::RetainedDirs,
    file_store: Arc<crate::remote::transfer::Store>,
}

enum SessionBackend {
    Local(Pty),
    Stdio(stdio::Process),
    Remote {
        process: crate::attachment::connection::Process,
        reconnect_attempted: bool,
        uploader: Option<crate::remote::transfer::Uploader>,
        closed: Arc<AtomicU8>,
        requested_theme: Theme,
    },
}

pub(crate) const PANE_TOKEN_ENV: &str = "TEAL_PANE_TOKEN";

impl Session {
    /// Spawn a shell with terminal colors, cursor style, and scrollback from
    /// the loaded configuration, optionally overriding the working directory.
    ///
    /// When `cwd` is `Some`, it wins over `config.app.working_directory`.
    pub fn spawn_with_config_cwd(
        cols: u16,
        rows: u16,
        cell_width: u32,
        cell_height: u32,
        proxy: EventLoopProxy<SessionEvent>,
        config: &Config,
        cwd: Option<&Path>,
    ) -> Result<Self> {
        Self::spawn_with_config_command_cwd(
            cols,
            rows,
            cell_width,
            cell_height,
            proxy,
            config,
            None,
            cwd,
        )
    }

    /// Spawn the configured command (or the default shell) with configuration.
    ///
    /// `command` is the `-e` tail: the first element is the program and the
    /// remaining elements are its arguments. It takes precedence over
    /// `initial-command` and `command`. The launch also applies
    /// `working-directory`, `env`, and `term`; see [`launch_command`].
    pub fn spawn_with_config_command(
        cols: u16,
        rows: u16,
        cell_width: u32,
        cell_height: u32,
        proxy: EventLoopProxy<SessionEvent>,
        config: &Config,
        command: Option<&[String]>,
    ) -> Result<Self> {
        Self::spawn_with_config_command_cwd(
            cols,
            rows,
            cell_width,
            cell_height,
            proxy,
            config,
            command,
            None,
        )
    }

    /// Like [`Self::spawn_with_config_command`], with a working-directory override.
    #[allow(clippy::too_many_arguments)]
    pub fn spawn_with_config_command_cwd(
        cols: u16,
        rows: u16,
        cell_width: u32,
        cell_height: u32,
        proxy: EventLoopProxy<SessionEvent>,
        config: &Config,
        command: Option<&[String]>,
        cwd: Option<&Path>,
    ) -> Result<Self> {
        Self::spawn_inner(
            cols,
            rows,
            cell_width,
            cell_height,
            SessionEvents::Window(proxy),
            terminal_options(config),
            launch_command(config, command, cwd),
            Surface::Pty,
            #[cfg(windows)]
            uses_default_shell(config, command),
            Some(config),
        )
    }

    /// Spawn a configured PTY without creating a window or a GUI event loop.
    /// The owner drains the session on `Wakeup` and handles child exit on `Closed`.
    pub fn spawn_headless(
        cols: u16,
        rows: u16,
        events: std::sync::mpsc::Sender<SessionEvent>,
        config: &Config,
        command: Option<&[String]>,
    ) -> Result<Self> {
        Self::spawn_headless_with_id(
            (cols, rows, 1, 1),
            events,
            config,
            command,
            None,
            None,
            None,
        )
    }

    pub(crate) fn spawn_headless_with_id(
        (cols, rows, width, height): crate::attachment::state::Grid,
        events: std::sync::mpsc::Sender<SessionEvent>,
        config: &Config,
        command: Option<&[String]>,
        id: Option<crate::attachment::PtyId>,
        theme: Option<&Theme>,
        cwd: Option<&Path>,
    ) -> Result<Self> {
        let mut options = terminal_options(config);
        if let Some(theme) = theme {
            theme.apply_colors(&mut options.colors);
            if let Some((style, blink)) = theme.cursor {
                options.default_cursor_style = cursor_style(style);
                options.default_cursor_blink = Some(blink);
            }
        }
        Self::spawn_inner(
            cols,
            rows,
            width,
            height,
            SessionEvents::Headless { sender: events, id },
            options,
            launch_command(config, command, cwd),
            Surface::Pty,
            #[cfg(windows)]
            uses_default_shell(config, command),
            Some(config),
        )
    }

    /// Capture a headless terminal and subscribe to the updates after that cut.
    /// A successful attach replaces any existing observer.
    ///
    /// A receiver that falls behind applies bounded backpressure to the PTY.
    pub fn attach(&mut self) -> Result<AttachedTerminal> {
        self.attach_with_ready(|_| {})
    }

    /// Capture a snapshot and subscription, delivering the renderable prefix
    /// as soon as it is encoded while history continues to be built.
    pub fn attach_with_ready(&mut self, on_ready: impl FnMut(Vec<u8>)) -> Result<AttachedTerminal> {
        self.deliver_attachment(None, on_ready, Ok)
    }

    /// Publish to the worker before replacing the current viewer. A timed-out
    /// worker must not evict a healthy attachment. Delivery must not block.
    pub(crate) fn deliver_attachment<T>(
        &mut self,
        state: Option<&crate::attachment::state::State>,
        on_ready: impl FnMut(Vec<u8>),
        deliver: impl FnOnce(AttachedTerminal) -> Result<T>,
    ) -> Result<T> {
        // Bounded to a couple MiB so bursts absorb without letting a stalled
        // viewer grow memory or hold the terminal lock.
        let (sender, receiver) = crate::attachment::queue::channel(64);
        let handle = Arc::clone(&self.termio);
        let mut termio = termio::lock(&handle);
        if let Some((cols, rows, width, height)) = state.and_then(|s| s.grid)
            && (cols, rows, width, height)
                != (self.cols, self.rows, self.cell_width, self.cell_height)
        {
            // The snapshot supersedes the previous subscription. Never wait
            // for space on that viewer's queue while replacing it.
            termio
                .resize_for_snapshot(TerminalResize {
                    cols,
                    rows,
                    cell_size_px: Some(CellSizePx { width, height }),
                })
                .map_err(|err| anyhow!("failed to resize attached terminal: {err:?}"))?;
            self.queue_resize(cols, rows, width, height)?;
        }
        if let Some(state) = state {
            // Even an unchanged grid may still be pending from the last viewer.
            self.io.writer().flush_resize()?;
            termio.apply_theme(&state.theme);
        }
        let snapshot = termio.attach_snapshot_with(on_ready)?;
        let viewer = Viewer(Arc::new(()));
        let result = deliver(AttachedTerminal {
            viewer: viewer.clone(),
            snapshot: snapshot.bytes,
            ready_len: snapshot.ready_len,
            cols: termio.terminal().cols,
            updates: receiver,
        })?;
        termio.set_updates(viewer, sender);
        Ok(result)
    }

    pub(crate) fn has_viewer(&self) -> bool {
        termio::lock(&self.termio).has_active_viewer()
    }

    /// Apply input or a resize from the current viewer. Requests from a
    /// disconnected or replaced viewer are rejected before reaching the PTY.
    pub fn apply_viewer_request(
        &mut self,
        viewer: &Viewer,
        request: crate::attachment::ViewerRequest<'_>,
    ) -> Result<()> {
        while let Some(wait) = self.try_viewer_request(viewer, &request)? {
            wait.wait();
        }
        Ok(())
    }

    /// Never wait on a viewer's queue in the shared service loop. Check room
    /// and commit each change under the same lock so PTY output cannot race it.
    pub(crate) fn try_viewer_request(
        &mut self,
        viewer: &Viewer,
        request: &crate::attachment::ViewerRequest<'_>,
    ) -> Result<Option<crate::attachment::queue::Backpressure>> {
        let handle = Arc::clone(&self.termio);
        let mut terminal = termio::lock(&handle);
        anyhow::ensure!(
            terminal.has_viewer(viewer),
            "terminal viewer is no longer attached"
        );
        match request {
            crate::attachment::ViewerRequest::Files(batch) => {
                drop(terminal);
                if let Some(event) = batch.event {
                    self.drop_files(event, &batch.paths)?;
                } else {
                    self.paste_paths(&batch.paths, false)?;
                }
                self.file_store.commit(batch.entries());
                self.dropped_files.keep(batch);
            }
            crate::attachment::ViewerRequest::Input(bytes) => {
                drop(terminal);
                let writer = self.io.writer();
                if let Err(error) = writer.write_raw(bytes) {
                    if error.kind() == io::ErrorKind::WouldBlock {
                        return Ok(Some(crate::attachment::queue::Backpressure::input(writer)));
                    }
                    return Err(error.into());
                }
            }
            crate::attachment::ViewerRequest::Theme(theme) => {
                if let Some(wait) = terminal.backpressure() {
                    return Ok(Some(wait));
                }
                terminal.update_theme(theme);
            }
            crate::attachment::ViewerRequest::Resize(size) => {
                if let Some(wait) = terminal.backpressure() {
                    return Ok(Some(wait));
                }
                let cell = size.cell_size_px.unwrap_or(CellSizePx {
                    width: self.cell_width,
                    height: self.cell_height,
                });
                self.commit_resize(
                    size.cols,
                    size.rows,
                    cell.width,
                    cell.height,
                    Some(terminal),
                )?;
            }
        }
        Ok(None)
    }

    /// Release control without affecting the shell. A late detach from a
    /// replaced viewer cannot release its replacement.
    pub fn detach_viewer(&mut self, viewer: &Viewer) {
        termio::lock(&self.termio).detach_viewer(viewer);
    }

    /// Release backpressure before dropping a service-owned PTY.
    pub(crate) fn close_viewer(&self) {
        termio::lock(&self.termio).close_viewer();
    }

    #[cfg(windows)]
    pub(crate) fn spawn_editor(
        grid: (u16, u16, u32, u32),
        proxy: EventLoopProxy<SessionEvent>,
        config: &Config,
        builder: CommandBuilder,
        cwd: Option<&Path>,
    ) -> Result<Self> {
        let (cols, rows, cell_width, cell_height) = grid;
        let mut session = Self::spawn_inner(
            cols,
            rows,
            cell_width,
            cell_height,
            SessionEvents::Window(proxy),
            terminal_options(config),
            configure_command(builder, config, cwd),
            Surface::Pty,
            #[cfg(windows)]
            false,
            Some(config),
        )?;
        session.is_config_editor = true;
        Ok(session)
    }

    pub(crate) fn spawn_action(
        grid: (u16, u16, u32, u32),
        proxy: EventLoopProxy<SessionEvent>,
        config: &Config,
        launch: crate::user_actions::Launch,
        origin: crate::workspace::PaneId,
        cwd: Option<&Path>,
    ) -> Result<Self> {
        let (builder, action, surface) =
            launch.build(origin, |builder| configure_command(builder, config, cwd))?;
        let (cols, rows, cell_width, cell_height) = grid;
        let mut session = Self::spawn_inner(
            cols,
            rows,
            cell_width,
            cell_height,
            SessionEvents::Window(proxy),
            terminal_options(config),
            builder,
            surface,
            #[cfg(windows)]
            action.script.is_some(),
            Some(config),
        )?;
        session.action = Some(action);
        Ok(session)
    }

    pub(crate) fn spawn_profile(
        grid: (u16, u16, u32, u32),
        proxy: EventLoopProxy<SessionEvent>,
        config: &Config,
        profile: crate::config::profiles::Profile,
        cwd: Option<&Path>,
    ) -> Result<Self> {
        use crate::config::profiles::Environment;

        let argv = split_command_line(&profile.command);
        anyhow::ensure!(
            argv.first().is_some_and(|program| !program.is_empty()),
            "profile `{}` requires an executable",
            profile.id
        );
        // This split is itself the remote viewer. A child launcher would
        // race the insertion of its pane and depend on teal being on PATH.
        if let [program, action, args @ ..] = argv.as_slice()
            && (program.eq_ignore_ascii_case("teal")
                || (cfg!(windows) && program.eq_ignore_ascii_case("teal.exe")))
            && (action == "+ssh"
                || (action == "+device" && args.first().is_some_and(|s| s == "connect")))
        {
            let args: Vec<_> = args.iter().map(String::as_str).collect();
            let (target, id) = if action == "+device" {
                let (host, id) = crate::cli::remote_target(&args[1..])?;
                (crate::remote::Target::Device(host.into()), id)
            } else {
                crate::cli::ssh::profile(&args, config)?
            };
            let mut session =
                Self::attach_remote(&target, id.into(), proxy, config, None, grid, None)?;
            session.profile = Some(profile);
            return Ok(session);
        }
        let cwd = cwd.filter(|_| profile.environment == Some(Environment::Local));
        let (cols, rows, width, height) = grid;
        let mut session = Self::spawn_with_config_command_cwd(
            cols,
            rows,
            width,
            height,
            proxy,
            config,
            Some(&argv),
            cwd,
        )?;
        session.profile = Some(profile);
        Ok(session)
    }

    pub(crate) fn profile(&self) -> Option<&crate::config::profiles::Profile> {
        self.profile.as_ref()
    }

    /// `None` denotes an ordinary pane. A command-only profile has no
    /// declared environment and is not a source for directory inheritance.
    pub(crate) fn profile_environment(
        &self,
    ) -> Option<Option<&crate::config::profiles::Environment>> {
        use crate::config::profiles::Environment;

        if matches!(self.backend, SessionBackend::Remote { .. }) {
            return Some(Some(&Environment::Remote));
        }
        self.profile
            .as_ref()
            .map(|profile| profile.environment.as_ref())
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_inner(
        cols: u16,
        rows: u16,
        cell_width: u32,
        cell_height: u32,
        proxy: SessionEvents,
        mut options: TerminalOptions,
        mut builder: CommandBuilder,
        surface: Surface,
        #[cfg(windows)] automatic_shell: bool,
        config: Option<&Config>,
    ) -> Result<Self> {
        let cols = cols.max(1);
        let rows = rows.max(1);
        let cell_width = cell_width.max(1);
        let cell_height = cell_height.max(1);
        let pixel_width = u32::from(cols).saturating_mul(cell_width);
        let pixel_height = u32::from(rows).saturating_mul(cell_height);
        let paste_path_syntax =
            crate::input::clipboard::PathSyntax::for_command(builder.get_argv());

        options.cols = cols;
        options.rows = rows;
        // Windows ConPTY owns only the active screen and repaints it after
        // resizing. Pulling scrollback into view would diverge from its grid.
        #[cfg(windows)]
        if matches!(surface, Surface::Pty) && matches!(&proxy, SessionEvents::Window(_)) {
            options.resize_pull_scrollback = false;
        }
        let mut terminal = Box::new(
            Terminal::init(options)
                .map_err(|err| anyhow!("failed to initialize the terminal: {err:?}"))?,
        );
        terminal
            .resize(TerminalResize {
                cols,
                rows,
                cell_size_px: Some(CellSizePx {
                    width: cell_width,
                    height: cell_height,
                }),
            })
            .map_err(|err| anyhow!("failed to size the terminal: {err:?}"))?;

        let terminfo_name = terminfo_name(&builder);
        let program = builder
            .get_argv()
            .first()
            .cloned()
            .unwrap_or_else(|| builder.get_shell().into());
        let spawn_cwd = builder.get_cwd().map(PathBuf::from);
        let token = getrandom::u64()
            .map_err(|err| anyhow!("cannot create pane token: {err}"))?
            .max(1);
        builder.env(PANE_TOKEN_ENV, token.to_string());
        if matches!(proxy, SessionEvents::Headless { .. }) {
            builder.env(crate::api::ENDPOINT_ENV, "service");
        } else {
            builder.env_remove(crate::api::ENDPOINT_ENV);
        }
        let size = PtySize {
            rows,
            cols,
            pixel_width: u16::try_from(pixel_width).unwrap_or(u16::MAX),
            pixel_height: u16::try_from(pixel_height).unwrap_or(u16::MAX),
        };
        let (wakeup_pending, wake) = session_wakeup(proxy.clone());
        let (backend, program, pid, reader, io) = match surface {
            Surface::Pty => {
                #[cfg(windows)]
                let spawned = spawn_windows(builder, size, program, automatic_shell, Pty::spawn);
                #[cfg(not(windows))]
                let spawned = Pty::spawn(builder, size).map(|pty| (pty, program));
                let (mut pty, program) = spawned.context("failed to spawn the shell in a PTY")?;
                let pid = pty.process_id();
                let reader = pty.reader().context("failed to clone the PTY reader")?;
                let writer = pty.take_writer().context("failed to take the PTY writer")?;
                #[cfg(unix)]
                let (reader, io) = {
                    let fd = Arc::new(pty.poll_handle()?);
                    interruptible::spawn(
                        (reader, fd.clone()),
                        (writer, fd),
                        pty.resize_handle(),
                        wake.clone(),
                    )?
                };
                #[cfg(windows)]
                let io = IoThread::spawn(writer, pty.resize_handle(), wake.clone())?;
                (SessionBackend::Local(pty), program, pid, reader, io)
            }
            Surface::Stdio => {
                #[cfg(windows)]
                let spawned = spawn_windows(builder, size, program, automatic_shell, stdio::spawn);
                #[cfg(not(windows))]
                let spawned = stdio::spawn(builder, size).map(|pipes| (pipes, program));
                let ((child, reader, writer), program) =
                    spawned.context("failed to spawn stdio action")?;
                let pid = Some(child.id());
                #[cfg(unix)]
                let (reader, io) = interruptible::spawn(
                    interruptible::pipe(reader)?,
                    interruptible::pipe(writer)?,
                    stdio::NoResize,
                    wake.clone(),
                )?;
                #[cfg(windows)]
                let (reader, io) = {
                    let mut io = IoThread::spawn(Box::new(writer), stdio::NoResize, wake.clone())?;
                    io.detach_writer();
                    (Box::new(reader) as Box<dyn Read + Send>, io)
                };
                (SessionBackend::Stdio(child), program, pid, reader, io)
            }
        };

        let mut render_state = RenderState::new();
        render_state.overscan_request.below =
            u16::from(config.is_some_and(|config| config.mouse.pixel_scroll_enabled()));
        render_state.update(&mut terminal);

        let termio = Termio::new(
            terminal,
            io.writer(),
            terminfo_name,
            config,
            matches!(proxy, SessionEvents::Headless { .. }),
        );
        let termio = Arc::new(Mutex::new(termio));
        let start_threads = || -> Result<()> {
            io.install_termio(&termio)
                .context("failed to attach the terminal to the IO thread")?;

            // A reader blocked in the platform pipe must not keep scrollback
            // alive after the session and its IO thread are gone.
            let reader_termio = Arc::downgrade(&termio);
            let reader_proxy = proxy.clone();
            std::thread::Builder::new()
                .name("teal-pty-reader".into())
                .spawn(move || read_pty(reader, reader_termio, wake, reader_proxy))
                .context("failed to start the PTY reader thread")?;

            // A PTY EOF is not a reliable exit signal: ConPTY keeps output
            // open after the child exits, and on Unix a background grandchild
            // that inherited the slave keeps the master from reaching EOF. So
            // also watch the process directly.
            #[cfg(any(windows, unix))]
            if let Some(pid) = pid {
                std::thread::Builder::new()
                    .name("teal-child-watch".into())
                    .spawn(move || watch_child_exit(pid, proxy))
                    .context("failed to start the child exit watcher")?;
            }
            Ok(())
        };
        if let Err(err) = start_threads() {
            // Match Session's drop order even during a partial launch.
            drop(backend);
            return Err(err);
        }

        let mut session = Self::from_parts(
            backend,
            program,
            render_state,
            termio,
            wakeup_pending,
            io,
            (cols, rows, cell_width, cell_height),
            spawn_cwd,
            paste_path_syntax,
        );
        session.token = token;
        Ok(session)
    }

    pub(crate) fn attach_remote(
        target: &crate::remote::Target,
        selection: crate::attachment::Selection,
        proxy: EventLoopProxy<SessionEvent>,
        config: &Config,
        pane: Option<u64>,
        grid: crate::attachment::state::Grid,
        cwd: Option<String>,
    ) -> Result<Self> {
        use crate::remote::prompt::Prompt;
        let prompt = pane.map_or(Prompt::Terminal, |token| Prompt::Pane(token, proxy.clone()));
        let mut state = crate::attachment::state::State::new(grid, config);
        state.cwd = cwd;
        state.create = matches!(selection, crate::attachment::Selection::New);
        let connection = crate::remote::Connection::open_with_backend(
            target,
            selection,
            config.app.ssh_backend,
            prompt,
            &state,
        )?;
        Self::from_remote(
            connection,
            &target.destination(),
            config,
            state.theme,
            SessionEvents::Window(proxy),
        )
    }

    pub(crate) fn from_remote(
        connection: crate::remote::Connection,
        host: &str,
        config: &Config,
        requested_theme: Theme,
        proxy: SessionEvents,
    ) -> Result<Self> {
        let crate::remote::Connection {
            process,
            input,
            updates,
            snapshot,
        } = connection;
        let mut viewer = crate::attachment::ViewerTerminal::restore_ready(&snapshot)?;
        let terminal = viewer.terminal();
        let (cols, rows) = (terminal.cols, terminal.rows);
        let cell_width = (terminal.width_px / u32::from(cols)).max(1);
        let cell_height = (terminal.height_px / u32::from(rows)).max(1);
        let (wakeup_pending, wake) = session_wakeup(proxy.clone());
        let sink = input.into_sink();
        let uploader = updates.uploader(&process, host);
        let io = IoThread::spawn(Box::new(sink.clone()), sink, wake.clone())
            .context("failed to start remote terminal IO")?;
        let mut render_state = RenderState::new();
        render_state.overscan_request.below = u16::from(config.mouse.pixel_scroll_enabled());
        viewer.update_render_state(&mut render_state);
        let termio = Arc::new(Mutex::new(Termio::from_viewer(viewer, io.writer(), config)));
        io.install_termio(&termio)
            .context("failed to attach remote terminal IO")?;
        if termio::lock(&termio)
            .terminal()
            .modes
            .get(Mode::SynchronizedOutput)
        {
            let _ = io.writer().start_synchronized_output();
        }
        let closed = Arc::new(AtomicU8::new(0));
        updates.spawn_reader(Arc::downgrade(&termio), wake, proxy, Arc::clone(&closed))?;

        let mut session = Self::from_parts(
            SessionBackend::Remote {
                process,
                reconnect_attempted: false,
                uploader,
                closed,
                requested_theme,
            },
            host.into(),
            render_state,
            termio,
            wakeup_pending,
            io,
            (cols, rows, cell_width, cell_height),
            None,
            crate::input::clipboard::PathSyntax::Posix,
        );
        session.token = getrandom::u64()
            .map_err(|err| anyhow::anyhow!("cannot identify remote pane: {err}"))?
            .max(1);
        Ok(session)
    }

    pub(crate) fn is_remote_viewer(&self) -> bool {
        matches!(self.backend, SessionBackend::Remote { .. })
    }

    /// A stream ending normally (shell exit or viewer takeover) is final.
    /// Only loss of the whole authenticated connection permits recovery.
    pub(crate) fn disconnected(&self) -> Option<crate::attachment::Resume> {
        let SessionBackend::Remote {
            process, closed, ..
        } = &self.backend
        else {
            return None;
        };
        if closed.load(Ordering::Acquire) == 2 && process.disconnected() {
            process.resume()
        } else {
            None
        }
    }

    pub(crate) fn begin_reconnect(&mut self, retry: bool) -> Option<crate::attachment::Resume> {
        let handle = self.disconnected()?;
        let SessionBackend::Remote {
            process,
            reconnect_attempted,
            ..
        } = &mut self.backend
        else {
            return None;
        };
        if self.ssh_pending || (*reconnect_attempted && !retry) {
            return None;
        }
        if let Some(error) = process.access_error() {
            let suspended = error == crate::attachment::connection::AttachError::Suspended;
            if !*reconnect_attempted {
                *reconnect_attempted = true;
                let hint = if suspended {
                    "Press Enter after access is restored, or Esc to leave."
                } else {
                    "Press Esc to leave."
                };
                self.feed_output(format!("\r\n[Teal] {error}\r\n{hint}\r\n").as_bytes());
                return None;
            }
            if !suspended {
                return None;
            }
        }
        *reconnect_attempted = true;
        Some(handle)
    }

    pub(crate) fn end_disconnected_viewer(&mut self) {
        if let SessionBackend::Remote { closed, .. } = &self.backend {
            closed.store(1, Ordering::Release);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn from_parts(
        backend: SessionBackend,
        program: std::ffi::OsString,
        render_state: RenderState,
        termio: Arc<Mutex<Termio>>,
        wakeup_pending: Arc<AtomicBool>,
        io: IoThread,
        (cols, rows, cell_width, cell_height): (u16, u16, u32, u32),
        spawn_cwd: Option<PathBuf>,
        paste_path_syntax: crate::input::clipboard::PathSyntax,
    ) -> Self {
        #[cfg(target_os = "linux")]
        let file_store = match &backend {
            SessionBackend::Local(pty) => crate::remote::transfer::Store::for_pty(pty, &termio),
            _ => Default::default(),
        };
        Self {
            token: 0,
            ssh_pending: false,
            attach_reply: Default::default(),
            ssh_prompt: None,
            profile: None,
            ssh_parent: None,
            action: None,
            program,
            render_state,
            termio,
            wakeup_pending,
            backend,
            io,
            cell_width,
            cell_height,
            font_size_override: None,
            cols,
            rows,
            render_generation: 0,
            viewport_generation: 0,
            viewport_scrolled: false,
            scroll_offset: 0.0,
            spawned_at: Instant::now(),
            spawn_cwd,
            image_frame_at: None,
            blink_at: None,
            events: Vec::new(),
            snapshot_pending: false,
            render_held: false,
            selection_scroll_tick: None,
            selection_gesture: SelectionGesture::init(),
            is_config_editor: false,
            paste_path_syntax,
            image_pastes: crate::input::clipboard::ImagePastes::default(),
            dropped_files: Default::default(),
            #[cfg(target_os = "linux")]
            file_store: Arc::new(file_store),
            #[cfg(not(target_os = "linux"))]
            file_store: Default::default(),
        }
    }

    pub(crate) fn file_store(&self) -> Arc<crate::remote::transfer::Store> {
        Arc::clone(&self.file_store)
    }

    // After a successful handoff the invoking CLI is in the hidden parent.
    pub(crate) fn invoking_pane(&mut self, token: u64) -> Option<&mut Self> {
        if self.token == token {
            return Some(self);
        }
        self.ssh_parent.as_deref_mut().filter(|s| s.token == token)
    }

    pub(crate) fn show_ssh(&mut self, mut remote: Box<Self>) {
        remote.render_generation = self.render_generation.wrapping_add(1);
        remote.viewport_generation = self.viewport_generation.wrapping_add(1);
        if self.disconnected().is_some() {
            remote.ssh_parent = self.ssh_parent.take();
            remote.profile = self.profile.take();
            remote.font_size_override = self.font_size_override;
            *self = *remote;
            return;
        }
        std::mem::swap(self, remote.as_mut());
        self.ssh_parent = Some(remote);
    }

    /// Restore the shell that launched SSH, returning the remote viewer to drop.
    pub(crate) fn take_ssh_viewer(&mut self) -> Option<Box<Self>> {
        let mut parent = self.ssh_parent.take()?;
        parent.render_generation = self.render_generation.wrapping_add(1);
        parent.viewport_generation = self.viewport_generation.wrapping_add(1);
        std::mem::swap(self, parent.as_mut());
        Some(parent)
    }

    /// When the child process was started.
    pub const fn spawned_at(&self) -> Instant {
        self.spawned_at
    }

    pub(crate) const fn is_config_editor(&self) -> bool {
        self.is_config_editor
    }

    /// Take the effect events (bell, title, resize requests) produced by the
    /// output drained so far.
    pub fn take_events(&mut self) -> Vec<HostEvent> {
        std::mem::take(&mut self.events)
    }

    /// Lock the shared terminal state.
    ///
    /// A panic while the parser held the lock leaves the terminal usable in
    /// the common case, so recover the guard rather than taking down the
    /// window.
    fn lock_termio(&self) -> MutexGuard<'_, Termio> {
        termio::lock(&self.termio)
    }

    /// Run `f` against the terminal state while holding the lock.
    pub fn with_terminal<R>(&self, f: impl FnOnce(&Terminal) -> R) -> R {
        f(self.lock_termio().terminal())
    }

    /// Keep viewport offsets and positions from the same terminal update.
    pub(crate) fn with_scrollbar<R>(
        &self,
        f: impl FnOnce(&Terminal, crate::terminal::pagelist::Scrollbar) -> R,
    ) -> R {
        let mut io = self.lock_termio();
        let bar = io.terminal_mut().screens.active_mut().pages.scrollbar();
        f(io.terminal(), bar)
    }

    pub(crate) fn link_at(
        &self,
        point: crate::terminal::point::Coordinate,
        osc8: bool,
        detected: bool,
    ) -> Option<crate::input::link::Link> {
        use crate::input::link::{self, Link};
        let mut termio = self.lock_termio();
        let dirty = termio.dirty() || self.snapshot_pending || self.render_held;
        let terminal = termio.terminal_mut();
        // Don't activate a target from a newer grid than the one on screen,
        // or dereference render-state pins after the parser has recycled them.
        if dirty || self.render_state.screen != terminal.screens.active_key() {
            return None;
        }
        let screen = terminal.screens.active_mut();
        let visible_rows =
            u32::from(self.render_state.rows) + u32::from(self.scroll_offset_px() != 0);
        if osc8
            && let Some((url, cells)) =
                self.render_state
                    .osc8_link(&mut screen.pages, point, visible_rows)
        {
            return (!url.chars().any(char::is_control)).then(|| Link {
                target: link::Target::uri(url),
                cells,
            });
        }
        if detected {
            link::detect(screen, point, visible_rows)
        } else {
            None
        }
    }

    pub(crate) fn set_link_highlight(&mut self, cells: crate::terminal::render::CellSet) -> bool {
        if !self.render_state.set_link_highlight(cells) {
            return false;
        }
        self.render_generation = self.render_generation.wrapping_add(1);
        true
    }

    /// The terminal title set by the program (OSC 0/2), if any.
    pub fn title(&self) -> Option<String> {
        self.with_terminal(|terminal| {
            let title = &terminal.title;
            (!title.is_empty()).then(|| String::from_utf8_lossy(title).into_owned())
        })
    }

    /// The shell working directory from OSC 7 / OSC 9;9 / iTerm CurrentDir.
    ///
    /// Falls back to the directory the child was spawned in until the shell
    /// reports one. This keeps rapid splits in their parent's directory.
    /// Returns `None` when neither is known. Used for
    /// `*-inherit-working-directory` on new splits, tabs, and windows.
    pub fn cwd(&self) -> Option<PathBuf> {
        if self.is_remote_viewer() {
            return self
                .with_terminal(|terminal| crate::terminal::pwd::remote_path(terminal.get_pwd()?));
        }
        let reported = self
            .with_terminal(|terminal| crate::terminal::pwd::path_from_report(terminal.get_pwd()?));
        resolve_cwd(reported, self.spawn_cwd.as_deref())
    }

    /// Capture accumulated PTY output and advance due image animations for
    /// a frame. Held panes keep their previous snapshot.
    pub(crate) fn capture_output(&mut self, now: Instant) {
        if !self.snapshot_pending && self.image_frame_at.is_none_or(|at| now < at) {
            return;
        }
        let handle = Arc::clone(&self.termio);
        let mut termio = termio::lock(&handle);
        // A new hold may have arrived since the host drained the effects.
        if termio.terminal().modes.get(Mode::SynchronizedOutput) {
            self.render_held = true;
            return;
        }
        let image_changed = self.tick_image_animation(&mut termio, now);
        if !self.snapshot_pending && !image_changed {
            return;
        }
        self.begin_render_update(&mut termio);
        termio.clear_dirty();
        drop(termio);
        self.render_state.end_update();
    }

    /// Refresh the render state while the caller already holds the lock.
    fn update_render_state_locked(&mut self, termio: &mut Termio) {
        if !termio.terminal().modes.get(Mode::SynchronizedOutput) {
            self.tick_image_animation(termio, Instant::now());
        }
        self.begin_render_update(termio);
        self.render_state.end_update();
    }

    fn tick_image_animation(&mut self, termio: &mut Termio, now: Instant) -> bool {
        // The core animation clock uses elapsed whole milliseconds.
        let elapsed = now.saturating_duration_since(self.spawned_at);
        let storage = &mut termio.terminal_mut().screens.active_mut().kitty_images;
        let generation = storage.generation;
        self.image_frame_at = storage
            .animation_tick(elapsed.as_millis() as u64)
            .map(|delay| now + Duration::from_millis(delay));
        generation != storage.generation
    }

    pub(crate) fn animation_deadline(&mut self, now: Instant, focused: bool) -> Option<Instant> {
        if self.render_held {
            return None;
        }
        let before = self.render_state.blink_hidden;
        let toggle = self.blink_at.is_some_and(|at| now >= at);
        if self.render_state.update_blink(before ^ toggle, focused) {
            if toggle || self.blink_at.is_none() {
                self.blink_at = Some(now + Duration::from_millis(500));
            }
        } else {
            self.blink_at = None;
        }
        if self.render_state.blink_hidden != before {
            self.render_generation = self.render_generation.wrapping_add(1);
        }
        self.image_frame_at.into_iter().chain(self.blink_at).min()
    }

    fn begin_render_update(&mut self, termio: &mut Termio) {
        self.snapshot_pending = false;
        let previous_viewport = self.render_state.viewport_pin;
        let previous_screen = self.render_state.screen;
        self.render_state.begin_update(termio.terminal_mut());
        if self.render_state.overscan.below == 0 || previous_screen != self.render_state.screen {
            self.scroll_offset = 0.0;
        }
        self.render_generation = self.render_generation.wrapping_add(1);

        // Output scrolling the live screen also moves the viewport; only
        // movement into, within, or out of scrollback is a user scroll.
        let scrolled = !termio.terminal().screens.active().viewport_is_bottom();
        if (scrolled || self.viewport_scrolled)
            && previous_viewport != self.render_state.viewport_pin
        {
            self.viewport_generation = self.viewport_generation.wrapping_add(1);
        }
        self.viewport_scrolled = scrolled;
        termio.schedule_scrollback_compression();
    }

    /// Estimated storage of the primary screen and its scrollback.
    pub fn scrollback_memory(&self) -> MemoryUsage {
        self.lock_termio().scrollback_memory()
    }

    /// A value that changes whenever the viewport scrolls into, within, or
    /// out of scrollback. Hosts reset viewport-anchored animations, such as
    /// the cursor trail, when it changes. Compare for equality only.
    pub const fn viewport_generation(&self) -> u64 {
        self.viewport_generation
    }

    /// A value that changes whenever [`Self::render_state`] changes. Renderers
    /// compare it to skip rebuilding cell geometry on animation-only frames.
    /// Compare for equality only; it wraps.
    pub const fn render_generation(&self) -> u64 {
        self.render_generation
    }

    /// Take parsed output and IO-thread events and refresh the render state.
    pub fn drain(&mut self) -> bool {
        let (changed, _) = self.drain_events(false);
        self.capture_output(Instant::now());
        changed
    }

    pub(crate) fn has_wakeup(&self) -> bool {
        self.wakeup_pending.load(Ordering::SeqCst)
    }

    /// Drain host effects promptly, leaving output to be captured at redraw.
    /// Returns whether anything changed and whether output is ready to draw.
    pub(crate) fn drain_events(&mut self, scroll_on_output: bool) -> (bool, bool) {
        // Clear the coalescing flag before reading shared state. A parse that
        // lands after this point publishes a new wakeup; one that landed
        // before it is visible in `dirty`/`events` below.
        self.wakeup_pending.store(false, Ordering::SeqCst);
        let mut changed = self.poll_io();
        let (events, dirty, held) = {
            let handle = Arc::clone(&self.termio);
            let mut termio = termio::lock(&handle);
            let dirty = termio.dirty();
            let terminal = termio.terminal_mut();
            let held = terminal.modes.get(Mode::SynchronizedOutput);
            if dirty && scroll_on_output && !terminal.screens.active().viewport_is_bottom() {
                terminal.scroll_viewport(ScrollViewport::Bottom);
            }
            (termio.take_events(), dirty, held)
        };

        let mut host_changed = false;
        for event in events {
            match event {
                HostEvent::RenderHold(started) => {
                    if started && held {
                        // Upstream arms the watchdog from the surface when the
                        // mode is set; here the parser reports the transition.
                        let _ = self.io.writer().start_synchronized_output();
                    }
                    host_changed = true;
                }
                other => {
                    other.enqueue(&mut self.events);
                    host_changed = true;
                }
            }
        }
        if host_changed {
            changed = true;
        }

        // A hold event can be queued before the watchdog clears the mode but
        // processed after it. Trust the terminal's current mode so the frame
        // is not held for another watchdog interval.
        self.render_held = held;
        self.snapshot_pending |= dirty;
        (changed || dirty, self.snapshot_pending && !held)
    }

    /// Process `bytes` as if the child had written them, for host messages
    /// such as "Process exited".
    pub fn feed_output(&mut self, bytes: &[u8]) {
        termio::lock_for_update(&self.termio).feed(bytes);
        let _ = self.drain();
    }

    /// Service owner IO and effects without rebuilding a renderer viewport.
    pub(crate) fn drain_headless(&mut self) {
        let _ = self.drain_events(false);
        self.events.clear();
    }

    /// Consume IO-thread events. Returns whether terminal state changed.
    fn poll_io(&mut self) -> bool {
        let mut changed = false;
        while let Some(event) = self.io.try_recv() {
            match event {
                IoEvent::ResetSynchronizedOutput => {
                    // The IO thread already cleared mode 2026; release the
                    // frame hold so the next drain can render.
                    self.render_held = false;
                    changed = true;
                }
                IoEvent::SelectionScrollTick(active) => {
                    self.selection_scroll_tick = Some(active);
                }
                IoEvent::ResizeFailed(err) => warn!("PTY resize failed: {err}"),
                IoEvent::WriteFailed(err) => warn!("PTY write failed: {err}"),
                IoEvent::ActionPasteNeedsBracketedMode => {
                    warn!("action paste requires bracketed paste for line breaks or tabs");
                }
            }
        }
        changed
    }

    /// True while synchronized output (mode 2026) is holding the frame.
    pub const fn render_held(&self) -> bool {
        self.render_held
    }

    /// Start or stop the selection auto-scroll timer on the IO thread.
    pub fn selection_scroll(&mut self, active: bool) {
        let _ = self.io.writer().selection_scroll(active);
    }

    /// Take the latest selection auto-scroll tick, if the IO thread sent one.
    pub const fn take_selection_scroll_tick(&mut self) -> Option<bool> {
        self.selection_scroll_tick.take()
    }

    pub(crate) fn selection_press(
        &mut self,
        pointer: AutoscrollTick<'_>,
        time: Timestamp,
        repeat_interval: u64,
    ) -> bool {
        let handle = Arc::clone(&self.termio);
        let mut termio = termio::lock(&handle);
        let terminal = termio.terminal_mut();
        let Some(pin) = terminal
            .screens
            .active()
            .pages
            .pin(Point::Viewport(pointer.viewport))
        else {
            self.selection_gesture.reset(terminal);
            return false;
        };
        let selection = self.selection_gesture.press(
            terminal,
            Press {
                time: Some(time),
                pin,
                xpos: pointer.xpos,
                ypos: pointer.ypos,
                max_distance: f64::from(pointer.geometry.cell_width),
                repeat_interval,
                word_boundary_codepoints: pointer.word_boundary_codepoints,
                behaviors: &DEFAULT_BEHAVIORS,
            },
        );
        self.update_pointer_selection(&mut termio, selection, false)
    }

    pub(crate) fn selection_drag(&mut self, pointer: AutoscrollTick<'_>, tick: bool) -> bool {
        let previous_scroll = self.selection_gesture.left_drag_autoscroll;
        if tick && previous_scroll == Autoscroll::None {
            return false;
        }
        let handle = Arc::clone(&self.termio);
        let mut termio = termio::lock(&handle);
        let terminal = termio.terminal_mut();
        if self
            .selection_gesture
            .validated_left_click_pin(&terminal.screens)
            .is_none()
        {
            self.selection_gesture.reset(terminal);
            if previous_scroll != Autoscroll::None {
                self.selection_scroll(false);
            }
            return false;
        }
        let before = terminal.screens.active().pages.get_top_left(Tag::Viewport);
        let selection = if tick {
            self.selection_gesture.autoscroll_tick(terminal, pointer)
        } else {
            let Some(pin) = terminal
                .screens
                .active()
                .pages
                .pin(Point::Viewport(pointer.viewport))
            else {
                return false;
            };
            self.selection_gesture.drag(
                terminal,
                Drag {
                    pin,
                    xpos: pointer.xpos,
                    ypos: pointer.ypos,
                    rectangle: pointer.rectangle,
                    word_boundary_codepoints: pointer.word_boundary_codepoints,
                    geometry: pointer.geometry,
                },
            )
        };
        let scrolled = !before.eql(terminal.screens.active().pages.get_top_left(Tag::Viewport));
        if scrolled {
            self.scroll_offset = 0.0;
        }
        let autoscroll = self.selection_gesture.left_drag_autoscroll;
        if (previous_scroll == Autoscroll::None) != (autoscroll == Autoscroll::None) {
            self.selection_scroll(autoscroll != Autoscroll::None);
        }
        // Word/line drags keep their selection if the endpoint has no word or line.
        let selection = if self.selection_gesture.left_click_behavior == Behavior::Cell {
            selection
        } else {
            selection.or_else(|| terminal.screens.active().selection)
        };
        self.update_pointer_selection(&mut termio, selection, scrolled)
    }

    fn update_pointer_selection(
        &mut self,
        termio: &mut Termio,
        selection: Option<Selection>,
        scrolled: bool,
    ) -> bool {
        let screen = termio.terminal_mut().screens.active_mut();
        let changed = match (screen.selection, selection) {
            (None, None) => false,
            (Some(old), Some(new)) => !old.eql(new, &screen.pages),
            _ => true,
        };
        if changed {
            screen.select(selection);
        }
        if changed || scrolled {
            self.update_render_state_locked(termio);
            termio.clear_dirty();
        }
        changed || scrolled
    }

    pub(crate) fn selection_release(
        &mut self,
        viewport: Coordinate,
        copy_trim: Option<bool>,
    ) -> Option<String> {
        let handle = Arc::clone(&self.termio);
        let mut termio = termio::lock(&handle);
        let terminal = termio.terminal_mut();
        let scrolling = self.selection_gesture.left_drag_autoscroll != Autoscroll::None;
        let valid = self
            .selection_gesture
            .validated_left_click_pin(&terminal.screens)
            .is_some();
        let pin = terminal
            .screens
            .active()
            .pages
            .pin(Point::Viewport(viewport));
        self.selection_gesture.release(terminal, Release { pin });
        if scrolling {
            self.selection_scroll(false);
        }
        if !valid {
            return None;
        }
        Self::read_selection(terminal, copy_trim?)
    }

    pub(crate) fn reset_selection_gesture(&mut self) {
        let scrolling = self.selection_gesture.left_drag_autoscroll != Autoscroll::None;
        let handle = Arc::clone(&self.termio);
        let mut termio = termio::lock(&handle);
        self.selection_gesture.reset(termio.terminal_mut());
        drop(termio);
        if scrolling {
            self.selection_scroll(false);
        }
    }

    /// Resize the terminal, render state, and PTY together.
    pub fn resize(&mut self, cols: u16, rows: u16) -> Result<()> {
        self.resize_with_cell_size(cols, rows, self.cell_width, self.cell_height)
    }

    /// Commit the grid and its physical cell size in one terminal and PTY resize.
    pub(crate) fn resize_with_cell_size(
        &mut self,
        cols: u16,
        rows: u16,
        cell_width: u32,
        cell_height: u32,
    ) -> Result<()> {
        self.commit_resize(cols, rows, cell_width, cell_height, None)
    }

    fn commit_resize(
        &mut self,
        cols: u16,
        rows: u16,
        cell_width: u32,
        cell_height: u32,
        locked: Option<std::sync::MutexGuard<'_, termio::Termio>>,
    ) -> Result<()> {
        let cols = cols.max(1);
        let rows = rows.max(1);
        let cell_width = cell_width.max(1);
        let cell_height = cell_height.max(1);
        if (cols, rows, cell_width, cell_height)
            == (self.cols, self.rows, self.cell_width, self.cell_height)
        {
            return Ok(());
        }
        if !self.is_remote_viewer() {
            let handle = Arc::clone(&self.termio);
            let mut termio = locked.unwrap_or_else(|| termio::lock_for_update(&handle));
            termio
                .resize(TerminalResize {
                    cols,
                    rows,
                    cell_size_px: Some(CellSizePx {
                        width: cell_width,
                        height: cell_height,
                    }),
                })
                .map_err(|err| anyhow!("failed to resize the terminal: {err:?}"))?;
            // A resize invalidates the held frame; Ghostty releases the render
            // hold on resize. The terminal's resize may have cleared the mode,
            // so clear our copy as well.
            self.render_held = false;
            self.scroll_offset = 0.0;
            self.update_render_state_locked(&mut termio);
            termio.clear_dirty();
        }
        self.queue_resize(cols, rows, cell_width, cell_height)
    }

    fn queue_resize(
        &mut self,
        cols: u16,
        rows: u16,
        cell_width: u32,
        cell_height: u32,
    ) -> Result<()> {
        // The IO thread coalesces bursts. A viewer waits for the owner's
        // ordered resize update before changing its replica.
        self.io
            .writer()
            .resize(PtySize {
                rows,
                cols,
                pixel_width: u16::try_from(u32::from(cols).saturating_mul(cell_width))
                    .unwrap_or(u16::MAX),
                pixel_height: u16::try_from(u32::from(rows).saturating_mul(cell_height))
                    .unwrap_or(u16::MAX),
            })
            .context("failed to queue the PTY resize")?;
        self.cols = cols;
        self.rows = rows;
        self.cell_width = cell_width;
        self.cell_height = cell_height;
        Ok(())
    }

    /// Re-apply colors and cursor appearance from a reloaded configuration.
    pub fn apply_config(&mut self, config: &Config) {
        self.render_state.overscan_request.below = u16::from(config.mouse.pixel_scroll_enabled());
        let handle = Arc::clone(&self.termio);
        let mut termio = termio::lock(&handle);
        if let SessionBackend::Remote {
            requested_theme, ..
        } = &mut self.backend
        {
            // Compare with the last request, even if its echo is still in flight.
            let next = Theme::from_config(config);
            if let Some(changes) = next.changes_since(requested_theme)
                && self.io.writer().theme(changes).is_ok()
            {
                *requested_theme = next;
            }
            self.update_render_state_locked(&mut termio);
            return;
        }
        termio.apply_config(config);
        termio.apply_theme(&Theme::from_config(config));
        let terminal = termio.terminal_mut();
        terminal.set_scrollback_max_bytes(scrollback_limit(config.terminal.scrollback_limit_bytes));
        terminal.set_scrollback_max_lines(scrollback_limit(config.terminal.scrollback_limit_lines));
        self.update_render_state_locked(&mut termio);
        termio.clear_dirty();
    }

    /// Update the cell geometry after a font-size or DPI change.
    ///
    /// Unlike [`Self::resize`], this always forwards the new pixel geometry to
    /// the terminal and PTY even when the grid dimensions are unchanged.
    pub fn set_cell_size(&mut self, cell_width: u32, cell_height: u32) -> Result<()> {
        self.resize_with_cell_size(self.cols, self.rows, cell_width, cell_height)
    }

    pub(crate) const fn font_size_override(&self) -> Option<f32> {
        self.font_size_override
    }

    pub(crate) const fn set_font_size_override(&mut self, size: Option<f32>) {
        self.font_size_override = size;
    }

    /// Full terminal reset (RIS).
    pub fn reset(&mut self) {
        if self.is_remote_viewer() {
            return;
        }
        let handle = Arc::clone(&self.termio);
        let mut termio = termio::lock(&handle);
        termio.terminal_mut().full_reset();
        // RIS clears every mode, including synchronized output; drop the hold
        // so the reset is actually shown.
        self.render_held = false;
        self.update_render_state_locked(&mut termio);
        termio.clear_dirty();
    }

    /// Clear the viewport and the primary screen's scrollback.
    pub fn clear_screen(&mut self) {
        if self.is_remote_viewer() {
            return;
        }
        let handle = Arc::clone(&self.termio);
        let mut termio = termio::lock(&handle);
        termio
            .terminal_mut()
            .erase_display(csi::EraseDisplay::Scrollback, false);
        termio
            .terminal_mut()
            .erase_display(csi::EraseDisplay::Complete, false);
        self.update_render_state_locked(&mut termio);
        termio.clear_dirty();
    }

    /// Scroll the viewport to the oldest row.
    pub fn scroll_to_top(&mut self) {
        self.scroll_offset = 0.0;
        let handle = Arc::clone(&self.termio);
        let mut termio = termio::lock(&handle);
        termio.terminal_mut().scroll_viewport(ScrollViewport::Top);
        self.update_render_state_locked(&mut termio);
        termio.clear_dirty();
    }

    /// Scroll to an absolute row; the top row is zero.
    pub fn scroll_to_row(&mut self, row: usize) {
        self.scroll_offset = 0.0;
        let handle = Arc::clone(&self.termio);
        let mut termio = termio::lock(&handle);
        termio
            .terminal_mut()
            .scroll_viewport(ScrollViewport::Row(row));
        self.update_render_state_locked(&mut termio);
        termio.clear_dirty();
    }

    /// Select all written text on the active screen.
    pub fn select_all(&mut self) -> bool {
        let handle = Arc::clone(&self.termio);
        let mut termio = termio::lock(&handle);
        let Some(selection) = termio.terminal_mut().screens.active_mut().select_all() else {
            return false;
        };
        termio
            .terminal_mut()
            .screens
            .active_mut()
            .select(Some(selection));
        self.update_render_state_locked(&mut termio);
        termio.clear_dirty();
        true
    }

    /// Whether the active screen has a selection.
    pub fn has_selection(&self) -> bool {
        self.with_terminal(|terminal| terminal.screens.active().selection.is_some())
    }

    /// The active screen's selected text, or `None` without a selection.
    pub fn selection_text(&mut self, trim: bool) -> Option<String> {
        Self::read_selection(self.lock_termio().terminal_mut(), trim)
    }

    fn read_selection(terminal: &mut Terminal, trim: bool) -> Option<String> {
        let screen = terminal.screens.active_mut();
        let sel = screen.selection?;
        Some(screen.selection_string(SelectionString { sel, trim }))
    }

    /// Keep page pins valid for the entire link scan.
    pub(crate) fn capture_links(
        &self,
        start: usize,
        limit: usize,
        filenames: bool,
    ) -> Result<(
        crate::terminal::pagelist::Scrollbar,
        Vec<crate::input::link::Occurrence>,
    )> {
        let mut io = self.lock_termio();
        let screen = io.terminal_mut().screens.active_mut();
        let bar = screen.pages.scrollbar();
        let end = start.saturating_add(limit).min(bar.total);
        let links = crate::input::link::scan(screen, start..end, filenames)?;
        Ok((bar, links))
    }

    /// Capture physical rows and their viewport coordinates under one lock.
    pub(crate) fn capture_rows(
        &self,
        start: usize,
        limit: usize,
    ) -> Result<(crate::terminal::pagelist::Scrollbar, String)> {
        use crate::terminal::point::Coordinate;
        let mut io = self.lock_termio();
        let screen = io.terminal_mut().screens.active_mut();
        let bar = screen.pages.scrollbar();
        let end = start.saturating_add(limit).min(bar.total);
        let text = if start < end {
            let pin = |x, y| {
                screen
                    .pages
                    .pin(Point::Screen(Coordinate { x, y }))
                    .context("row unavailable")
            };
            screen.dump_range(
                pin(0, start.try_into()?)?,
                pin(screen.pages.cols - 1, (end - 1).try_into()?)?,
                false,
            )
        } else {
            String::new()
        };
        Ok((bar, text))
    }

    pub(crate) fn select_range(&mut self, range: CellRange) -> Result<()> {
        let handle = Arc::clone(&self.termio);
        let mut io = termio::lock(&handle);
        let screen = io.terminal_mut().screens.active_mut();
        let selection = range.resolve(screen)?;
        screen.select(Some(selection));
        self.update_render_state_locked(&mut io);
        io.clear_dirty();
        Ok(())
    }

    pub(crate) fn capture_text(&self, source: Capture, trim: bool, unwrap: bool) -> Result<String> {
        Self::capture_terminal(self.lock_termio().terminal_mut(), source, trim, unwrap)
    }

    fn capture_terminal(
        terminal: &mut Terminal,
        source: Capture,
        trim: bool,
        unwrap: bool,
    ) -> Result<String> {
        let screen = terminal.screens.active_mut();
        let selection = match source {
            Capture::Selection => screen.selection,
            Capture::Range(range) => Some(range.resolve(screen)?),
            Capture::Region(tag) => screen
                .pages
                .get_bottom_right(tag)
                .map(|end| Selection::init(screen.pages.get_top_left(tag), end, false)),
        };
        Ok(selection
            .map(|sel| screen.format_selection(sel, trim, unwrap))
            .unwrap_or_default())
    }

    /// Clear the active screen's selection, if any.
    pub fn clear_selection(&mut self) {
        self.clear_selection_if_present();
    }

    pub(crate) fn clear_selection_if_present(&mut self) -> bool {
        let handle = Arc::clone(&self.termio);
        let mut termio = termio::lock(&handle);
        if termio.terminal().screens.active().selection.is_none() {
            return false;
        }
        termio.terminal_mut().screens.active_mut().clear_selection();
        self.update_render_state_locked(&mut termio);
        termio.clear_dirty();
        true
    }

    /// Queue user input or paste bytes for the child process.
    ///
    /// The write happens on the IO thread, so the application thread never
    /// blocks on the PTY. DEC linefeed mode is read under the terminal lock
    /// and travels with the message.
    pub fn write_input(&mut self, data: &[u8]) -> io::Result<()> {
        self.io.write(data, self.input_linefeed(data))
    }

    pub(crate) fn write_owned_input(&self, data: Vec<u8>) -> io::Result<()> {
        let linefeed = self.input_linefeed(&data);
        self.io.write_owned(data, linefeed)
    }

    fn input_linefeed(&self, data: &[u8]) -> bool {
        data.contains(&b'\r') && self.with_terminal(|terminal| terminal.modes.get(Mode::Linefeed))
    }

    pub(crate) fn write_action_paste(&self, text: String) -> io::Result<()> {
        self.io.write_action_paste(text)
    }

    /// Return text for ordinary paste, or `None` if the paste was handled.
    pub(crate) fn clipboard_paste(&mut self) -> Result<Option<String>> {
        use crate::input::clipboard::{self, PasteOffer};

        // File managers often also publish the display name as text. Only a
        // native file list authorizes an upload; never resolve clipboard text.
        if self.is_remote_viewer() && self.ssh_prompt.is_none() && !self.ssh_pending {
            let files = clipboard::read_files()?;
            if !files.is_empty() {
                if let Err(err) = self.upload_files(&files, None) {
                    crate::drag::upload_error(&err);
                }
                return Ok(None);
            }
        }

        if self.with_terminal(|terminal| terminal.modes.get(Mode::KittyPasteEvents))
            && let Some(offer) = PasteOffer::capture()?
            && termio::lock(&self.termio).offer_clipboard_paste(offer)
        {
            return Ok(None);
        }
        if let Some(text) = clipboard::paste_text()? {
            return Ok(Some(text));
        }
        if self.is_remote_viewer() {
            // A second clipboard read could expose a newly copied local path.
            return Ok(Some(String::new()));
        }
        // An empty string still reaches the bracketed encoder. Applications
        // may use its empty frame as a signal to read the native clipboard.
        self.quote_paste_paths(&clipboard::read_files()?).map(Some)
    }

    pub(crate) fn clipboard_image_path(&mut self) -> Result<Option<String>> {
        let Some(png) = crate::input::clipboard::read_png()? else {
            return Ok(None);
        };
        let path = self.image_pastes.save(&png)?;
        self.paste_path_syntax.quote_paths(&[path]).map(Some)
    }

    pub(crate) fn file_hover(&self, event: Option<dnd::MoveEvent>) {
        if self.is_remote_viewer() {
            return;
        }
        let mut out = Vec::new();
        if let Some(state) = self.lock_termio().terminal_mut().kitty_dnd.as_mut() {
            match event {
                Some(event) => state.drag_move(&mut out, event, &[b"text/uri-list"]),
                None => state.drag_leave(&mut out),
            }
        }
        if !out.is_empty()
            && let Err(err) = self.write_owned_input(out)
        {
            warn!("drag notification failed: {err}");
        }
    }

    pub(crate) fn drag_registered(&self) -> bool {
        self.with_terminal(|t| t.drag_source.registered())
    }

    fn start_source(
        &self,
        pos: dnd::MoveEvent,
        viewer: Option<&Viewer>,
    ) -> Result<crate::drag::Request> {
        let mut termio = self.lock_termio();
        if let Some(viewer) = viewer {
            anyhow::ensure!(termio.has_viewer(viewer), "viewer disconnected");
        }
        let (id, bytes, offer) = termio
            .terminal_mut()
            .drag_source
            .begin(pos)
            .context("no drag source registered")?;
        let writer = self.io.writer();
        writer.write_raw(&bytes)?;
        Ok(crate::drag::Request {
            id,
            writer,
            offer,
            pty: Arc::downgrade(&self.termio),
            viewer: viewer.cloned(),
        })
    }

    pub(crate) fn start_viewer_source(
        &self,
        viewer: &Viewer,
        pos: dnd::MoveEvent,
    ) -> Result<crate::drag::Request> {
        self.start_source(pos, Some(viewer))
    }

    pub(crate) fn cancel_source(&self) {
        if let Some(bytes) = self.lock_termio().terminal_mut().drag_source.release() {
            let _ = self.io.writer().write_raw(&bytes);
        }
    }

    pub(crate) fn begin_drag(
        &self,
        pos: dnd::MoveEvent,
        gesture: Weak<()>,
        publish: crate::drag::Publish,
    ) -> Result<()> {
        if let SessionBackend::Remote { uploader, .. } = &self.backend {
            return uploader
                .as_ref()
                .context("update the remote service for drag-out")?
                .download(pos, gesture, publish);
        }
        let request = self.start_source(pos, None)?;
        std::thread::Builder::new()
            .name("teal-drag".into())
            .spawn(move || {
                if let Ok(offer) = request.wait() {
                    request.finish(publish(offer, None));
                }
            })?;
        Ok(())
    }

    pub(crate) fn retain_download(&mut self, batch: crate::remote::transfer::Staged) {
        self.dropped_files.keep(&batch);
    }

    fn upload_files(&mut self, paths: &[PathBuf], event: Option<dnd::MoveEvent>) -> Result<()> {
        let SessionBackend::Remote { uploader, .. } = &mut self.backend else {
            anyhow::bail!("file uploads require a remote pane");
        };
        uploader.as_mut().context(
            "The remote Teal service does not support file transfers. Update the remote binary, restart the service when safe, and reconnect.",
        )?.start(paths, event)
    }

    pub(crate) fn drop_files(&mut self, event: dnd::MoveEvent, paths: &[PathBuf]) -> Result<()> {
        if self.is_remote_viewer() {
            return self.upload_files(paths, Some(event));
        }
        let mut out = Vec::new();
        if let Some(state) = self.lock_termio().terminal_mut().kitty_dnd.as_mut() {
            if state.drop.hovered
                && matches!(
                    state.client_accepted(),
                    Some(dnd::Operation::None | dnd::Operation::Move)
                )
            {
                state.drag_leave(&mut out);
            } else {
                let uris = crate::input::clipboard::file_uris(paths);
                anyhow::ensure!(!uris.is_empty(), "no valid file URIs");
                state.drag_drop(
                    &mut out,
                    event,
                    &[dnd::Item {
                        mime: b"text/uri-list",
                        data: uris.as_bytes(),
                    }],
                );
            }
        }
        if out.is_empty() {
            self.paste_paths(paths, true)?;
        } else {
            self.write_owned_input(out)?;
        }
        Ok(())
    }

    pub(crate) fn quote_paste_paths(&self, paths: &[PathBuf]) -> Result<String> {
        self.paste_path_syntax.quote_paths(paths)
    }

    /// Synthesize a user paste of local paths. The IO thread reads the
    /// terminal's bracketed-paste mode at write time, so remote service
    /// sessions frame this exactly like a viewer-originated paste.
    fn paste_paths(&mut self, paths: &[PathBuf], trailing_space: bool) -> Result<()> {
        let mut text = self.quote_paste_paths(paths)?;
        if trailing_space {
            text.push(' ');
        }
        self.write_action_paste(text)?;
        Ok(())
    }

    /// Encode and queue a key using one snapshot of the terminal's input
    /// modes. Return whether the selection and viewport changed.
    pub(crate) fn write_key(
        &mut self,
        event: &key::KeyEvent<'_>,
        bytes: &mut Vec<u8>,
        clear_selection: bool,
        scroll_to_bottom: bool,
    ) -> io::Result<(bool, bool)> {
        let handle = Arc::clone(&self.termio);
        let mut termio = termio::lock(&handle);
        let terminal = termio.terminal_mut();
        bytes.clear();
        key_encode::encode(bytes, event, key_encode::Options::from_terminal(terminal));
        if bytes.is_empty() {
            return Ok((false, false));
        }

        // Let the IO thread start writing while we update the view.
        self.io.write(bytes, terminal.modes.get(Mode::Linefeed))?;
        let screen = terminal.screens.active_mut();
        let selection_cleared = clear_selection && screen.selection.is_some();
        if selection_cleared {
            screen.clear_selection();
        }
        let scrolled = scroll_to_bottom && !screen.viewport_is_bottom();
        if scrolled {
            terminal.scroll_viewport(ScrollViewport::Bottom);
        }
        if selection_cleared || scrolled {
            self.update_render_state_locked(&mut termio);
            termio.clear_dirty();
        }
        Ok((selection_cleared, scrolled))
    }

    /// Scroll the viewport by `rows` (positive is toward newer output) and
    /// refresh the render state if the viewport moved.
    pub fn scroll_viewport(&mut self, rows: isize) -> bool {
        if rows == 0 {
            return false;
        }
        let shifted = self.scroll_offset_px() != 0;
        self.scroll_offset = 0.0;
        let handle = Arc::clone(&self.termio);
        let mut termio = termio::lock(&handle);
        self.scroll_viewport_locked(&mut termio, rows).is_some() || shifted
    }

    /// Scroll with a fixed viewport clip and one captured row below it. Keep
    /// sub-row motion out of the terminal lock and the geometry generation.
    pub(crate) fn scroll_pixels(&mut self, pixels: f64) -> bool {
        if pixels == 0.0 || !pixels.is_finite() {
            return false;
        }
        let previous = self.scroll_offset_px();
        let (rows, remainder) =
            crate::input::scroll::split_pixels(self.scroll_offset + pixels, self.cell_height);
        let mut clamped = false;
        let moved = if rows != 0 {
            let handle = Arc::clone(&self.termio);
            let mut termio = termio::lock(&handle);
            let previous = self.scroll_viewport_locked(&mut termio, rows);
            if rows < 0 {
                let pages = &termio.terminal().screens.active().pages;
                // Only distinguish reaching the first row from overshooting
                // it at that boundary. No scrollback lookup on other steps.
                clamped = previous.is_none_or(|pin| {
                    pages
                        .get_top_left(Tag::Viewport)
                        .eql(pages.get_top_left(Tag::Screen))
                        && pages.pin_up(pin, rows.unsigned_abs()).is_none()
                });
            }
            previous.is_some()
        } else {
            false
        };
        self.scroll_offset = if clamped || self.render_state.overscan.below == 0 {
            0.0
        } else {
            remainder
        };
        moved || previous != self.scroll_offset_px()
    }

    pub(crate) fn scroll_offset_px(&self) -> u32 {
        self.scroll_offset.round() as u32
    }

    /// Move by whole rows and return the old viewport pin if it moved.
    fn scroll_viewport_locked(&mut self, termio: &mut Termio, rows: isize) -> Option<Pin> {
        let before = termio
            .terminal()
            .screens
            .active()
            .pages
            .get_top_left(Tag::Viewport);
        termio
            .terminal_mut()
            .scroll_viewport(ScrollViewport::Delta(rows));
        let after = termio
            .terminal()
            .screens
            .active()
            .pages
            .get_top_left(Tag::Viewport);
        if before.eql(after) {
            return None;
        }
        self.update_render_state_locked(termio);
        termio.clear_dirty();
        Some(before)
    }

    /// Return the viewport to the active area. Returns whether it moved.
    pub fn scroll_to_bottom(&mut self) -> bool {
        let handle = Arc::clone(&self.termio);
        let mut termio = termio::lock(&handle);
        if termio.terminal().screens.active().viewport_is_bottom() {
            return false;
        }
        termio
            .terminal_mut()
            .scroll_viewport(ScrollViewport::Bottom);
        self.update_render_state_locked(&mut termio);
        termio.clear_dirty();
        true
    }

    /// The latest render handoff.
    pub const fn render_state(&self) -> &RenderState {
        &self.render_state
    }

    /// Mutable render handoff, for clearing dirty flags after Present.
    pub const fn render_state_mut(&mut self) -> &mut RenderState {
        &mut self.render_state
    }

    /// The PTY's cell size.
    pub const fn cell_size(&self) -> (u32, u32) {
        (self.cell_width, self.cell_height)
    }

    /// The current grid size.
    pub const fn grid_size(&self) -> (u16, u16) {
        (self.cols, self.rows)
    }

    /// Poll whether the child process has exited.
    pub fn try_wait(&mut self) -> io::Result<Option<crate::pty::ExitStatus>> {
        match &mut self.backend {
            SessionBackend::Local(pty) => pty.try_wait(),
            SessionBackend::Stdio(child) => child.try_wait(),
            SessionBackend::Remote { closed, .. } => {
                let status = closed.load(Ordering::Acquire);
                if status == 0 || self.disconnected().is_some() {
                    return Ok(None);
                }
                Ok(Some(crate::pty::ExitStatus::with_exit_code(u32::from(
                    status - 1,
                ))))
            }
        }
    }
}

/// Map the terminal colors from the loaded configuration.
///
/// Fixed selection colors also seed OSC queries. Cell-relative selection
/// colors are resolved by the renderer for each selected cell.
fn terminal_colors(config: &Config) -> TerminalColors {
    let mut colors = TerminalColors::default_colors();
    Theme::from_config(config).apply_colors(&mut colors);
    colors
}

/// Terminal construction options derived from the configuration.
fn terminal_options(config: &Config) -> TerminalOptions {
    TerminalOptions {
        colors: terminal_colors(config),
        default_cursor_style: cursor_style(config.cursor.style),
        default_cursor_blink: cursor_blink(config),
        max_scrollback_bytes: scrollback_limit(config.terminal.scrollback_limit_bytes),
        max_scrollback_lines: scrollback_limit(config.terminal.scrollback_limit_lines),
        kitty_image_storage_limit: usize::try_from(config.terminal.image_storage_limit)
            .unwrap_or(usize::MAX),
        kitty_image_loading_limits: kitty_image_loading_limits(),
        default_xt_checksum: xt_checksum_flags(config.terminal.vt_xt_checksum_extension),
        ..Default::default()
    }
}

/// Kitty graphics media allowed for a real host session.
///
/// `TerminalOptions::default` stays direct-only because tests and tools rely on
/// that. Real sessions must also accept the filesystem transfers used by
/// `kitty icat` and most image tools: `t=f` (file), `t=t` (temporary file), and
/// `t=s` (shared memory). Shared memory is queried unix-only and errors
/// gracefully elsewhere, while the file and temporary-file readers are
/// cross-platform.
fn kitty_image_loading_limits() -> crate::terminal::kitty::graphics_image::Limits {
    crate::terminal::kitty::graphics_image::Limits::all_with_temp_dir(path_bytes(
        &std::env::temp_dir(),
    ))
}

/// Convert a path to the byte form used by Kitty image transfer commands.
///
/// Unix paths are arbitrary bytes; Windows paths are UTF-16 and are passed as
/// their lossy UTF-8 bytes, matching how the image loader validates temporary
/// file paths.
fn path_bytes(path: &Path) -> Vec<u8> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;

        path.as_os_str().as_bytes().to_vec()
    }
    #[cfg(not(unix))]
    {
        path.to_string_lossy().as_bytes().to_vec()
    }
}

/// Map `vt-xt-checksum-extension` to the checksum flags restored by resets.
/// The config names the features that are on; the flags name the
/// departures from the DEC default.
const fn xt_checksum_flags(extension: XtChecksumExtension) -> xt_checksum::Flags {
    xt_checksum::Flags {
        positive: !extension.negate,
        no_attributes: !extension.attributes,
        no_trim: !extension.trim,
        undrawn: extension.undrawn,
        full: extension.full,
    }
}

/// Default used by old Teal configs. Keep resolving it to the portable entry.
const LEGACY_TERM: &str = "xterm-ghostty";

/// Build the child process from the configuration. Prefer the `-e` tail,
/// else `initial-command` for the first surface, else `command`, else the platform default
/// shell; then `working-directory`, `env`, and `term`.
///
/// `cwd_override` wins over `config.app.working_directory` when set (Ghostty
/// `newConfig` / Partty `initial_cwd` for inherited panes).
fn launch_command(
    config: &Config,
    cli: Option<&[String]>,
    cwd_override: Option<&Path>,
) -> CommandBuilder {
    let builder = match cli {
        Some([program, args @ ..]) => {
            let mut builder = CommandBuilder::new(program);
            builder.args(args);
            builder
        }
        _ => match config
            .app
            .initial_command
            .as_ref()
            .or(config.app.command.as_ref())
        {
            Some(command) => command_builder(command),
            None => crate::shell_integration::default_command_builder(),
        },
    };

    configure_command(builder, config, cwd_override)
}

#[cfg(windows)]
fn uses_default_shell(config: &Config, cli: Option<&[String]>) -> bool {
    cli.is_none_or(<[String]>::is_empty)
        && config.app.initial_command.is_none()
        && config.app.command.is_none()
}

/// A packaged launcher can cause Windows to deny activation of Store pwsh.
/// Retry only an automatically chosen interpreter, never a user command.
#[cfg(windows)]
fn spawn_windows<T>(
    builder: CommandBuilder,
    size: PtySize,
    program: std::ffi::OsString,
    automatic_shell: bool,
    spawn: impl Fn(CommandBuilder, PtySize) -> Result<T>,
) -> Result<(T, std::ffi::OsString)> {
    let path = Path::new(&program);
    let store_pwsh = automatic_shell
        && path
            .file_name()
            .is_some_and(|name| name.eq_ignore_ascii_case("pwsh.exe"))
        && path
            .iter()
            .any(|part| part.eq_ignore_ascii_case("WindowsApps"));
    if !store_pwsh {
        return spawn(builder, size).map(|child| (child, program));
    }
    let mut retry = builder.clone();
    match spawn(builder, size) {
        Ok(child) => Ok((child, program)),
        Err(err)
            if err
                .downcast_ref::<io::Error>()
                .is_some_and(|e| e.kind() == io::ErrorKind::PermissionDenied) =>
        {
            let Some(inbox) = std::env::var_os("SystemRoot")
                .map(|root| {
                    PathBuf::from(root).join(r"System32\WindowsPowerShell\v1.0\powershell.exe")
                })
                .filter(|path| path.is_file())
            else {
                return Err(err);
            };
            retry.get_argv_mut()[0] = inbox.clone().into_os_string();
            let child = spawn(retry, size)
                .with_context(|| format!("Windows PowerShell fallback failed after {err}"))?;
            Ok((child, inbox.into_os_string()))
        }
        Err(err) => Err(err),
    }
}

/// The final launch `TERM` bytes answered for XTGETTCAP `TN`.
fn terminfo_name(builder: &CommandBuilder) -> Option<Vec<u8>> {
    builder
        .get_env("TERM")
        .map(|term| term.to_string_lossy().into_owned().into_bytes())
}

fn configure_command(
    mut builder: CommandBuilder,
    config: &Config,
    cwd_override: Option<&Path>,
) -> CommandBuilder {
    if let Some(dir) = cwd_override {
        builder.cwd(dir);
    } else if let Some(dir) = working_directory(config.app.working_directory.as_ref()) {
        builder.cwd(dir);
    }

    let term = match config.terminal.term.as_str() {
        "" | LEGACY_TERM => DEFAULT_TERM,
        term => term,
    };
    builder.env("TERM", term);
    builder.env("COLORTERM", "truecolor");
    builder.env("TERM_PROGRAM", "teal");
    builder.env("TERM_PROGRAM_VERSION", env!("CARGO_PKG_VERSION"));

    for (key, value) in &config.app.env.entries {
        builder.env(key, value);
    }
    builder.env(crate::control::PID_ENV, std::process::id().to_string());

    // Shell integration runs after user `env` so feature vars win over a
    // stale GHOSTTY_SHELL_FEATURES the user might have inherited.
    crate::shell_integration::apply(&mut builder, config);

    builder
}

fn command_builder(command: &ConfigCommand) -> CommandBuilder {
    let argv = match command {
        ConfigCommand::Direct(argv) => argv.clone(),
        ConfigCommand::Shell(line) => shell_argv(line),
    };
    match argv.split_first() {
        Some((program, args)) => {
            let mut builder = CommandBuilder::new(program);
            builder.args(args);
            builder
        }
        None => crate::shell_integration::default_command_builder(),
    }
}

/// Expand a `shell:` command. Ghostty runs it through `/bin/sh -c`; Windows
/// has no POSIX shell, so the line is split into arguments with the
/// `CommandLineToArgvW` quoting rules and run directly, which keeps
/// `command = pwsh -NoLogo` working without an extra `cmd.exe` layer.
#[cfg(windows)]
fn shell_argv(line: &str) -> Vec<String> {
    split_command_line(line)
}

#[cfg(not(windows))]
fn shell_argv(line: &str) -> Vec<String> {
    vec!["/bin/sh".to_owned(), "-c".to_owned(), line.to_owned()]
}

/// Split a Windows command line: whitespace separates arguments, double
/// quotes group, `\"` is a literal quote, and backslashes are literal
/// otherwise.
pub(crate) fn split_command_line(line: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_arg = false;
    let mut quoted = false;
    let mut chars = line.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' if chars.peek() == Some(&'"') => {
                chars.next();
                current.push('"');
                in_arg = true;
            }
            '"' => {
                quoted = !quoted;
                in_arg = true;
            }
            ch if ch.is_whitespace() && !quoted => {
                if in_arg {
                    args.push(std::mem::take(&mut current));
                    in_arg = false;
                }
            }
            ch => {
                current.push(ch);
                in_arg = true;
            }
        }
    }
    if in_arg {
        args.push(current);
    }
    args
}

/// Resolve `working-directory`. `None` keeps the PTY default (the home
/// directory for the default shell).
fn working_directory(dir: Option<&WorkingDirectory>) -> Option<PathBuf> {
    match dir? {
        WorkingDirectory::Home => home_dir(),
        WorkingDirectory::Inherit => std::env::current_dir().ok(),
        WorkingDirectory::Path(path) => {
            match path.strip_prefix("~/").or_else(|| path.strip_prefix("~\\")) {
                Some(rest) => home_dir().map(|home| home.join(rest)),
                None if path == "~" => home_dir(),
                None => Some(PathBuf::from(path)),
            }
        }
    }
}

/// Prefer the shell's reported directory over the spawn directory.
fn resolve_cwd(reported: Option<PathBuf>, spawn_cwd: Option<&Path>) -> Option<PathBuf> {
    reported.or_else(|| spawn_cwd.map(Path::to_path_buf))
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from)
}

/// Convert a configured limit to the terminal's `Option<usize>` form.
///
/// `None` means unlimited, and a value too large for the platform is clamped
/// to the largest representable limit rather than wrapping.
fn scrollback_limit(limit: crate::config::value::Limit) -> Option<usize> {
    limit
        .optional()
        .map(|value| usize::try_from(value).unwrap_or(usize::MAX))
}

/// Map a configuration cursor style to the terminal's cursor shape.
const fn cursor_style(style: CursorStyle) -> cursor::Style {
    match style {
        CursorStyle::Block => cursor::Style::Block,
        CursorStyle::Bar => cursor::Style::Bar,
        CursorStyle::Underline => cursor::Style::Underline,
        CursorStyle::BlockHollow => cursor::Style::BlockHollow,
    }
}

/// Keep the terminal's pre-config default when `cursor-blink` is unset.
fn cursor_blink(config: &Config) -> Option<bool> {
    config.cursor.blink.or(Some(false))
}

/// Block until process `pid` exits, then report [`SessionEvent::Closed`].
///
/// ConPTY keeps its output pipe open after the child exits, so the PTY reader
/// cannot signal the exit.
#[cfg(windows)]
fn watch_child_exit(pid: u32, proxy: SessionEvents) {
    use windows::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
    use windows::Win32::System::Threading::{
        INFINITE, OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
    };

    // SAFETY: the handle is only waited on and closed by this thread.
    let Ok(handle) = (unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid) }) else {
        return;
    };
    let waited = unsafe { WaitForSingleObject(handle, INFINITE) };
    unsafe {
        let _ = CloseHandle(handle);
    }
    if waited == WAIT_OBJECT_0 {
        proxy.send_event(SessionEvent::Closed);
    }
}

/// Block until process `pid` exits, then report [`SessionEvent::Closed`].
///
/// On Unix the PTY master reaches EOF only once every slave descriptor is
/// closed. A background grandchild that inherited the slave (a shell plugin,
/// a background service, `sleep &`, an editor server) keeps it open, so the reader never
/// sees EOF even though the shell itself has exited. Watch the direct child
/// instead, without reaping it, and let the reader remain a second source of
/// [`SessionEvent::Closed`] for clean exits.
#[cfg(unix)]
fn watch_child_exit(pid: u32, proxy: SessionEvents) {
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    loop {
        // SAFETY: `info` is a valid, zeroed `siginfo_t` owned by this thread,
        // and `pid` is a plain process id. `WEXITED` asks for termination
        // (waitid requires one state selector), and without `WNOHANG` the call
        // blocks in the kernel until the child exits, so the watcher costs no
        // CPU or wakeups while the shell runs. `WNOWAIT` leaves the child
        // waitable: the session remains its only reaper, so its `try_wait`
        // still observes the exit status.
        let result = unsafe {
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        if result == 0 {
            debug_assert_eq!(siginfo_pid(&info), pid);
            proxy.send_event(SessionEvent::Closed);
            return;
        }
        match io::Error::last_os_error().raw_os_error() {
            Some(libc::EINTR) => continue,
            Some(libc::ECHILD) => {
                // The child was already reaped elsewhere, for example by the
                // pane exit check after a reader EOF. Its exit is still
                // known, and the window tolerates a duplicate `Closed`.
                proxy.send_event(SessionEvent::Closed);
                return;
            }
            _ => return,
        }
    }
}

/// The process id reported by a `SIGCHLD` `siginfo_t`, or zero when unset.
#[cfg(unix)]
fn siginfo_pid(info: &libc::siginfo_t) -> u32 {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    // SAFETY: `waitid` fills the `SIGCHLD` variant of the union, which is the
    // variant this accessor reads.
    let pid = unsafe { info.si_pid() };
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    let pid = info.si_pid;
    u32::try_from(pid).unwrap_or_default()
}

pub(crate) const PTY_READ_SIZE: usize = 32 * 1024;

fn session_wakeup(proxy: SessionEvents) -> (Arc<AtomicBool>, impl Fn() + Clone) {
    let pending = Arc::new(AtomicBool::new(false));
    let thread_pending = Arc::clone(&pending);
    let wake = move || {
        if !thread_pending.swap(true, Ordering::SeqCst) {
            proxy.send_event(SessionEvent::Wakeup);
        }
    };
    (pending, wake)
}

fn read_pty(
    mut reader: Box<dyn Read + Send>,
    termio: Weak<Mutex<Termio>>,
    wake: impl Fn(),
    proxy: SessionEvents,
) {
    let mut buffer = [0u8; PTY_READ_SIZE];
    let headless = matches!(proxy, SessionEvents::Headless { .. });
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => {
                let Some(termio) = termio.upgrade() else {
                    // Older ConPTY closes synchronously and can still write
                    // its final output while the session is being dropped.
                    if cfg!(windows) {
                        continue;
                    }
                    break;
                };
                // Finish parsing each read before asking the PTY for more.
                // The pipe applies backpressure without a userspace queue.
                let mut guard = termio::lock_for_update(&termio);
                guard.feed(&buffer[..count]);
                // A headless owner parses on this thread. Only host effects
                // and IO timers need the owner loop; ordinary output does not.
                let wake_needed = !headless || guard.has_host_events();
                drop(guard);
                if wake_needed {
                    wake();
                }
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => {
                proxy.send_event(SessionEvent::Error(err.to_string()));
                break;
            }
        }
    }
    proxy.send_event(SessionEvent::Closed);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn viewer_defaults_are_applied_before_the_first_snapshot() -> Result<()> {
        use crate::terminal::color::{CellColorOverride, RGB, TerminalColor};
        let (sender, _receiver) = std::sync::mpsc::channel();
        let mut config = Config::default();
        let color = RGB::new(240, 231, 222);
        config.colors.background = color;
        config.colors.cursor_text = Some(TerminalColor::CellBackground);
        config.cursor.style = CursorStyle::Underline;
        let command = if cfg!(windows) {
            vec!["cmd.exe".into(), "/d".into(), "/q".into()]
        } else {
            vec!["/bin/sh".into()]
        };
        let mut session = Session::spawn_headless_with_id(
            (107, 32, 8, 18),
            sender,
            &Config::default(),
            Some(&command),
            None,
            Some(&Theme::from_config(&config)),
            None,
        )?;
        let custom = CellColorOverride::Rgb(RGB::new(4, 5, 6));
        termio::lock(&session.termio)
            .terminal_mut()
            .colors
            .cursor_text
            .override_color = custom;
        let attached = session.attach()?;
        let viewer = crate::attachment::ViewerTerminal::restore_ready(
            &attached.snapshot[..attached.ready_len],
        )?;
        let terminal = viewer.terminal();
        assert_eq!((terminal.cols, terminal.rows), (107, 32));
        assert_eq!((terminal.width_px, terminal.height_px), (856, 576));
        assert_eq!(terminal.colors.background.default, Some(color));
        assert_eq!(
            terminal.colors.cursor_text.default,
            config.colors.cursor_text
        );
        assert_eq!(terminal.colors.cursor_text.override_color, custom);
        assert_eq!(terminal.cursor.default_style, cursor::Style::Underline);
        let initial = Theme::from_config(&config);
        config.colors.background = RGB::new(10, 20, 30);
        let delta = Theme::from_config(&config).changes_since(&initial).unwrap();
        assert!(delta.palette.is_none() && delta.cursor.is_none());
        session.apply_viewer_request(
            &attached.viewer,
            crate::attachment::ViewerRequest::Theme(delta.clone()),
        )?;
        let mut viewer = viewer;
        let mut updates = attached.updates;
        loop {
            let update = updates.try_next().expect("missing ordered theme update");
            let changed = matches!(&update, TerminalUpdate::Theme(_));
            viewer.apply(update)?;
            if changed {
                break;
            }
        }
        assert_eq!(
            viewer.terminal().colors.background.default,
            Some(config.colors.background)
        );
        assert_eq!(viewer.terminal().colors.cursor_text.override_color, custom);
        assert_eq!(
            session.with_terminal(|t| t.colors.background.default),
            Some(config.colors.background)
        );
        session.detach_viewer(&attached.viewer);
        assert!(
            session
                .apply_viewer_request(
                    &attached.viewer,
                    crate::attachment::ViewerRequest::Theme(delta)
                )
                .is_err()
        );
        Ok(())
    }

    #[test]
    #[ignore = "release PTY round-trip benchmark"]
    fn benchmark_pty_roundtrip() -> Result<()> {
        use std::io::Write;
        use std::time::{Duration, Instant};

        // Run this test binary as the child on both platforms. A distinct
        // title acknowledges each request after its output has been parsed.
        const CHILD: &str = "TEAL_BENCH_PTY_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let data = format!("{:062}\r\n", 1).repeat(1024 * 1024 / 64);
            let mut out = std::io::stdout().lock();
            for line in std::io::stdin().lines() {
                let line = line?;
                if line.starts_with('b') {
                    out.write_all(data.as_bytes())?;
                }
                write!(out, "\x1b]0;ack-{line}\x07")?;
                out.flush()?;
            }
            return Ok(());
        }

        // Run this benchmark alone: portable-pty selects its host on first use.
        #[cfg(windows)]
        if let Some(dir) = std::env::var_os("TEAL_BENCH_OPENCONSOLE") {
            portable_pty::win::set_openconsole_directory(std::fs::canonicalize(dir)?);
        }
        let mut command = CommandBuilder::new(std::env::current_exe()?);
        command.args([
            "--exact",
            "session::tests::benchmark_pty_roundtrip",
            "--ignored",
            "--nocapture",
        ]);
        command.env(CHILD, "1");
        let config = Config::default();
        let (sender, receiver) = std::sync::mpsc::channel();
        let mut session = Session::spawn_inner(
            120,
            40,
            1,
            1,
            SessionEvents::Headless { sender, id: None },
            terminal_options(&config),
            command,
            Surface::Pty,
            #[cfg(windows)]
            false,
            Some(&config),
        )?;
        let mut request = |line: &str| -> Result<Duration> {
            let expected = format!("ack-{line}");
            let bytes = format!("{line}\r");
            let start = Instant::now();
            session.write_input(bytes.as_bytes())?;
            let deadline = start + Duration::from_secs(10);
            loop {
                let event =
                    receiver.recv_timeout(deadline.saturating_duration_since(Instant::now()))?;
                anyhow::ensure!(matches!(event, SessionEvent::Wakeup), "{event:?}");
                session.drain_headless();
                if session.title().as_deref() == Some(&expected) {
                    return Ok(start.elapsed());
                }
            }
        };
        request("warmup")?;
        let mut latency = [Duration::ZERO; 100];
        for (i, sample) in latency.iter_mut().enumerate() {
            *sample = request(&format!("p{i}"))?;
        }
        latency.sort_unstable();
        eprintln!("round trip: p50 {:?}, p95 {:?}", latency[49], latency[94]);
        let mut bulk = [Duration::ZERO; 7];
        for (i, sample) in bulk.iter_mut().enumerate() {
            *sample = request(&format!("b{i}"))?;
        }
        bulk.sort_unstable();
        eprintln!("child output: {:.2} MiB/s", 1.0 / bulk[3].as_secs_f64());
        Ok(())
    }

    #[test]
    fn action_reads_distinguish_history_viewport_and_selection() {
        let mut terminal = Terminal::init(TerminalOptions {
            cols: 6,
            rows: 2,
            max_scrollback_bytes: None,
            ..Default::default()
        })
        .unwrap();
        let read = |terminal: &mut Terminal, source| {
            Session::capture_terminal(terminal, source, true, true).unwrap()
        };
        assert_eq!(read(&mut terminal, Capture::Selection), "");
        assert_eq!(read(&mut terminal, Capture::Region(Tag::History)), "");
        terminal
            .print_string("first\nwrapped text\nlast".as_bytes())
            .unwrap();
        let range = CellRange {
            start: (1, 0),
            end: (2, 5),
            rectangular: false,
        };
        assert_eq!(read(&mut terminal, Capture::Range(range)), "wrapped text");
        assert_eq!(
            Session::capture_terminal(&mut terminal, Capture::Range(range), false, false).unwrap(),
            "wrappe\nd text"
        );
        let rectangle = CellRange {
            start: (0, 1),
            end: (1, 2),
            rectangular: true,
        };
        assert_eq!(read(&mut terminal, Capture::Range(rectangle)), "ir\nra");
        assert!(terminal.screens.active().selection.is_none());
        for end in [(100, 0), (0, 6)] {
            assert!(
                Session::capture_terminal(
                    &mut terminal,
                    Capture::Range(CellRange { end, ..range }),
                    false,
                    true
                )
                .is_err()
            );
        }
        assert_eq!(
            read(&mut terminal, Capture::Region(Tag::Screen)),
            "first\nwrapped text\nlast"
        );
        assert_eq!(
            read(&mut terminal, Capture::Region(Tag::History)),
            "first\nwrappe"
        );
        assert_eq!(
            read(&mut terminal, Capture::Region(Tag::Viewport)),
            "d text\nlast"
        );
        terminal.scroll_viewport(ScrollViewport::Top);
        assert_eq!(
            read(&mut terminal, Capture::Region(Tag::Viewport)),
            "first\nwrappe"
        );
        let screen = terminal.screens.active_mut();
        let selection = screen.select_all();
        screen.select(selection);
        assert_eq!(
            read(&mut terminal, Capture::Selection),
            "first\nwrapped text\nlast"
        );
        assert!(terminal.screens.active().selection.is_some());
    }

    #[cfg(unix)]
    #[test]
    fn native_file_drop_keeps_one_uri_list_until_requested() -> Result<()> {
        let (sender, _receiver) = std::sync::mpsc::channel();
        let command = ["/bin/sh".into(), "-c".into(), "read -r line".into()];
        let mut session =
            Session::spawn_headless(80, 24, sender, &Config::default(), Some(&command))?;
        session.lock_termio().terminal_mut().kitty_dnd = Some(Box::default());
        let event = dnd::MoveEvent {
            cell_x: 1,
            cell_y: 2,
            pixel_x: 10,
            pixel_y: 40,
            operations: dnd::Operations {
                copy: true,
                ..Default::default()
            },
        };
        session.file_hover(Some(event));
        session.file_hover(None);
        session.with_terminal(|t| assert!(!t.kitty_dnd.as_ref().unwrap().drop.hovered));
        session.drop_files(event, &["/tmp/a b".into(), "/tmp/#é".into()])?;
        session.with_terminal(|t| {
            let items = t.kitty_dnd.as_ref().unwrap().drop.items.as_ref().unwrap();
            assert_eq!(items.len(), 1);
            assert_eq!(items[0].mime, b"text/uri-list");
            assert_eq!(
                items[0].data,
                b"file:///tmp/a%20b\r\nfile:///tmp/%23%C3%A9\r\n"
            );
        });
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn headless_session_parses_output_and_observes_exit() {
        let (sender, receiver) = std::sync::mpsc::channel();
        let command = [
            "/bin/sh".into(),
            "-c".into(),
            r#"read -r line; printf '\033]0;headless-ready\007'; read -r line"#.into(),
        ];
        let mut session =
            Session::spawn_headless(80, 24, sender, &Config::default(), Some(&command)).unwrap();
        use crate::attachment::ViewerRequest;

        let AttachedTerminal {
            viewer,
            mut updates,
            ..
        } = session.attach().unwrap();
        assert!(
            session
                .deliver_attachment(
                    None,
                    |_| {},
                    |_| Err::<(), _>(anyhow!("worker disconnected"))
                )
                .is_err()
        );
        let size = TerminalResize {
            cols: 81,
            rows: 24,
            cell_size_px: Some(CellSizePx {
                width: 1,
                height: 1,
            }),
        };
        session
            .apply_viewer_request(&viewer, ViewerRequest::Resize(size))
            .unwrap();
        assert!(matches!(updates.next(), Some(TerminalUpdate::Resize(actual)) if actual == size));
        session
            .apply_viewer_request(&viewer, ViewerRequest::Input(b"start\n"[..].into()))
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let event = receiver
                .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                .expect("headless terminal did not publish its title");
            assert!(matches!(event, SessionEvent::Wakeup), "{event:?}");
            session.drain();
            if session.title().as_deref() == Some("headless-ready") {
                break;
            }
        }
        let title_sequence = b"\x1b]0;headless-ready\x07";
        let mut output = Vec::new();
        while !output
            .windows(title_sequence.len())
            .any(|bytes| bytes == title_sequence)
        {
            match updates
                .next()
                .expect("viewer did not receive the raw title sequence")
            {
                TerminalUpdate::Output(bytes) => output.extend_from_slice(&bytes),
                TerminalUpdate::Resize(_) => panic!("unexpected resize"),
                TerminalUpdate::Theme(_) => panic!("unexpected theme"),
            }
        }

        termio::lock(&session.termio).feed(b"\x1b]0;resumed");
        let AttachedTerminal {
            viewer: current,
            snapshot,
            ready_len,
            updates,
            ..
        } = session.attach().unwrap();
        assert!(
            session
                .apply_viewer_request(&viewer, ViewerRequest::Resize(size))
                .is_err()
        );
        session.detach_viewer(&viewer);
        let (server, mut viewer_stream) = std::os::unix::net::UnixStream::pair().unwrap();
        let timeout = Some(std::time::Duration::from_secs(5));
        server.set_write_timeout(timeout).unwrap();
        viewer_stream.set_read_timeout(timeout).unwrap();
        let writer = std::thread::spawn(move || {
            crate::attachment::send(server, &snapshot, ready_len, updates)
        });
        let ready = crate::attachment::read_snapshot_prefix(&mut viewer_stream).unwrap();
        let history = crate::attachment::read_snapshot_history(&mut viewer_stream).unwrap();
        let mut replica = crate::attachment::ViewerTerminal::restore_ready(&ready).unwrap();
        replica.apply_history(&history).unwrap();
        assert_eq!(replica.terminal().get_title(), Some(&b"headless-ready"[..]));
        termio::lock(&session.termio).feed(b"-title\x07");
        replica
            .apply(
                crate::attachment::read_update(&mut viewer_stream)
                    .unwrap()
                    .unwrap(),
            )
            .unwrap();
        assert_eq!(replica.terminal().get_title(), Some(&b"resumed-title"[..]));
        assert_eq!(session.title().as_deref(), Some("resumed-title"));
        let resize = TerminalResize { cols: 90, ..size };
        session
            .apply_viewer_request(&current, ViewerRequest::Resize(resize))
            .unwrap();
        replica
            .apply(
                crate::attachment::read_update(&mut viewer_stream)
                    .unwrap()
                    .unwrap(),
            )
            .unwrap();
        let mut state = RenderState::new();
        replica.update_render_state(&mut state);
        assert_eq!((state.cols, state.rows), (90, 24));
        let AttachedTerminal {
            viewer,
            mut updates,
            ..
        } = session.attach().unwrap();
        session.detach_viewer(&current);
        assert!(
            crate::attachment::read_update(&mut viewer_stream)
                .unwrap()
                .is_none()
        );
        writer.join().unwrap().unwrap();
        let terminal = Arc::clone(&session.termio);
        let producer = std::thread::spawn(move || {
            for _ in 0..33 {
                termio::lock_for_update(&terminal).feed(b"x");
            }
            termio::lock_for_update(&terminal).feed(b"\x1b]0;still-parsing\x07");
        });
        for _ in 0..33 {
            assert!(
                matches!(updates.next(), Some(TerminalUpdate::Output(bytes)) if &*bytes == b"x")
            );
        }
        assert!(
            matches!(updates.next(), Some(TerminalUpdate::Output(bytes)) if &*bytes == b"\x1b]0;still-parsing\x07")
        );
        producer.join().unwrap();
        assert_eq!(session.title().as_deref(), Some("still-parsing"));
        for _ in 0..64 {
            termio::lock_for_update(&session.termio).feed(b"x");
        }
        let wait = session
            .try_viewer_request(&viewer, &ViewerRequest::Resize(size))
            .unwrap()
            .expect("a full viewer must not block the service loop");
        assert!(updates.next().is_some());
        wait.wait();
        assert!(
            session
                .try_viewer_request(&viewer, &ViewerRequest::Resize(size))
                .unwrap()
                .is_none()
        );
        for _ in 0..63 {
            assert!(matches!(updates.next(), Some(TerminalUpdate::Output(_))));
        }
        assert!(
            matches!(updates.next(), Some(TerminalUpdate::Resize(actual)) if actual.cols == size.cols)
        );
        drop(updates);
        assert!(
            session
                .apply_viewer_request(&viewer, ViewerRequest::Resize(size))
                .is_err()
        );

        let attached = session.attach().unwrap();
        session
            .apply_viewer_request(&attached.viewer, ViewerRequest::Input(b"exit\n"[..].into()))
            .unwrap();
        session.detach_viewer(&attached.viewer);
        loop {
            let event = receiver
                .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                .expect("headless terminal did not report child exit");
            match event {
                SessionEvent::Closed => break,
                SessionEvent::Wakeup => {
                    session.drain();
                }
                _ => panic!("unexpected session event: {event:?}"),
            }
        }
    }

    #[test]
    fn blinking_cursor_drives_frames_only_while_focused() -> Result<()> {
        let (sender, _receiver) = std::sync::mpsc::channel();
        let command = if cfg!(windows) {
            vec!["cmd.exe".into(), "/d".into(), "/q".into()]
        } else {
            vec!["/bin/sh".into()]
        };
        let mut session = Session::spawn_headless_with_id(
            (10, 3, 1, 1),
            sender,
            &Config::default(),
            Some(&command),
            None,
            None,
            None,
        )?;
        session.feed_output(b"\x1b[1 q");
        let now = Instant::now();
        assert!(session.render_state.cursor.blinking);
        assert_eq!(session.animation_deadline(now, false), None);
        let generation = session.render_generation;
        let deadline = session.animation_deadline(now, true);
        assert_eq!(deadline, Some(now + Duration::from_millis(500)));
        assert_eq!(session.render_generation, generation);

        let next = session
            .animation_deadline(deadline.unwrap(), true)
            .expect("blink timer");
        assert!(session.render_state.blink_hidden);
        assert_ne!(session.render_generation, generation);
        assert_eq!(next, deadline.unwrap() + Duration::from_millis(500));

        assert_eq!(
            session.animation_deadline(deadline.unwrap() + Duration::from_millis(1), false),
            None
        );
        assert!(!session.render_state.blink_hidden);
        Ok(())
    }

    #[test]
    fn splits_windows_command_lines() {
        assert_eq!(split_command_line("pwsh -NoLogo"), ["pwsh", "-NoLogo"]);
        assert_eq!(
            split_command_line(r#""C:\Program Files\Git\bin\bash.exe" --login -i"#),
            [r"C:\Program Files\Git\bin\bash.exe", "--login", "-i"]
        );
        assert_eq!(
            split_command_line(r#"cmd /k "echo \"hi\"""#),
            ["cmd", "/k", r#"echo "hi""#]
        );
        assert_eq!(split_command_line(r#"a "" b"#), ["a", "", "b"]);
        assert!(split_command_line("   ").is_empty());
    }

    #[test]
    fn maps_xt_checksum_extension_to_flags() {
        let defaults = xt_checksum_flags(XtChecksumExtension::default());
        assert_eq!(defaults, xt_checksum::Flags::default());

        let flags = xt_checksum_flags(XtChecksumExtension {
            negate: false,
            attributes: false,
            trim: false,
            undrawn: true,
            full: true,
        });
        assert!(
            flags.positive && flags.no_attributes && flags.no_trim && flags.undrawn && flags.full
        );
    }

    #[cfg(windows)]
    #[test]
    fn denied_store_shell_retries_only_for_automatic_launches() -> Result<()> {
        // CreateProcessW rejects a directory with ERROR_ACCESS_DENIED.
        // No Store installation or ACL changes needed.
        let temp = tempfile::tempdir()?;
        let alias = temp.path().join(r"WindowsApps\pwsh.exe");
        std::fs::create_dir_all(&alias)?;
        let mut command = CommandBuilder::new(&alias);
        command.args(["-NoProfile", "-NonInteractive", "-Command", "exit 0"]);
        let size = PtySize {
            rows: 24,
            cols: 80,
            ..Default::default()
        };
        let config = Config::default();
        let explicit = [alias.to_string_lossy().into_owned()];
        let err = spawn_windows(
            command.clone(),
            size,
            alias.clone().into_os_string(),
            uses_default_shell(&config, Some(&explicit)),
            Pty::spawn,
        )
        .err()
        .expect("explicit command must fail");
        assert_eq!(
            err.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::PermissionDenied
        );
        let (_pty, program) = spawn_windows(
            command,
            size,
            alias.into_os_string(),
            uses_default_shell(&config, None),
            Pty::spawn,
        )?;
        assert!(Path::new(&program).ends_with(r"WindowsPowerShell\v1.0\powershell.exe"));
        Ok(())
    }

    #[test]
    fn keeps_a_portable_term_for_the_ghostty_default() {
        let mut config = Config::default();
        let term = |config: &Config| {
            launch_command(config, None, None)
                .get_env("TERM")
                .map(|term| term.to_string_lossy().into_owned())
        };
        assert_eq!(term(&config).as_deref(), Some(DEFAULT_TERM));
        config.terminal.term = "xterm-kitty".to_owned();
        assert_eq!(term(&config).as_deref(), Some("xterm-kitty"));
    }

    #[test]
    fn terminfo_name_uses_the_final_launch_environment() {
        let mut config = Config::default();
        let name = |config: &Config| terminfo_name(&launch_command(config, None, None));

        assert_eq!(name(&config).as_deref(), Some(DEFAULT_TERM.as_bytes()));

        config.terminal.term = LEGACY_TERM.to_owned();
        assert_eq!(name(&config).as_deref(), Some(DEFAULT_TERM.as_bytes()));

        config.terminal.term = "xterm-kitty".to_owned();
        assert_eq!(name(&config).as_deref(), Some(b"xterm-kitty".as_slice()));

        // An explicit environment entry is applied after the configured term.
        config.app.env.parse("TERM=screen-256color").unwrap();
        assert_eq!(
            name(&config).as_deref(),
            Some(b"screen-256color".as_slice())
        );
    }

    #[test]
    fn applies_configured_environment() {
        let mut config = Config::default();
        config.app.env.parse("FOO=bar").unwrap();
        let builder = launch_command(&config, None, None);
        assert_eq!(
            builder
                .get_env("FOO")
                .map(|v| v.to_string_lossy().into_owned())
                .as_deref(),
            Some("bar")
        );
        assert_eq!(
            builder
                .get_env("TERM_PROGRAM")
                .map(|v| v.to_string_lossy().into_owned())
                .as_deref(),
            Some("teal")
        );
    }

    #[test]
    fn cwd_override_wins_over_configured_working_directory() {
        let mut config = Config::default();
        config.app.working_directory = Some(WorkingDirectory::Home);
        let override_dir = std::env::temp_dir();
        let builder = launch_command(&config, None, Some(override_dir.as_path()));
        assert_eq!(builder.get_cwd().map(PathBuf::from), Some(override_dir));
    }

    #[test]
    fn configured_working_directory_applies_without_override() {
        let mut config = Config::default();
        let dir = std::env::temp_dir();
        config.app.working_directory =
            Some(WorkingDirectory::Path(dir.to_string_lossy().into_owned()));
        let builder = launch_command(&config, None, None);
        assert_eq!(builder.get_cwd().map(PathBuf::from), Some(dir));
    }

    #[test]
    fn configured_working_directory_home_and_inherit_fallbacks() {
        let mut config = Config::default();
        config.app.working_directory = Some(WorkingDirectory::Home);
        let builder = launch_command(&config, None, None);
        assert_eq!(builder.get_cwd().map(PathBuf::from), home_dir());

        config.app.working_directory = Some(WorkingDirectory::Inherit);
        let builder = launch_command(&config, None, None);
        assert_eq!(
            builder.get_cwd().map(PathBuf::from),
            std::env::current_dir().ok()
        );
    }

    #[test]
    fn cwd_falls_back_to_spawn_directory_before_a_report() {
        let mut config = Config::default();
        config.app.working_directory = Some(WorkingDirectory::Home);
        let override_dir = std::env::temp_dir();
        let builder = launch_command(&config, None, Some(override_dir.as_path()));
        let spawn_cwd = builder.get_cwd().map(PathBuf::from);
        assert_eq!(resolve_cwd(None, spawn_cwd.as_deref()), Some(override_dir));
    }

    #[test]
    fn reported_cwd_wins_over_spawn_directory() {
        let reported = std::env::temp_dir().join("teal-reported");
        let spawn_cwd = std::env::temp_dir();
        assert_eq!(
            resolve_cwd(Some(reported.clone()), Some(spawn_cwd.as_path())),
            Some(reported)
        );
    }

    #[test]
    fn cwd_is_none_without_override_config_or_report() {
        let config = Config::default();
        let builder = launch_command(&config, None, None);
        assert_eq!(builder.get_cwd(), None);
        assert_eq!(resolve_cwd(None, builder.get_cwd().map(Path::new)), None);
    }
}
