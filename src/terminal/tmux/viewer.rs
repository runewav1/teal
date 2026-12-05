//! tmux control mode viewer.
//!
//! This is a port of `src/terminal/tmux/viewer.zig`. A viewer is a tmux control
//! mode client that builds a local terminal view of a remote tmux session: it
//! negotiates startup, lists windows, captures pane history and visible
//! contents, syncs pane state, and then routes live `%output` into per-pane
//! terminals.
//!
//! # Divergence from Ghostty
//!
//! - The command queue is a local `VecDeque`-backed circular buffer
//!   ([`CommandQueue`]) instead of the `datastruct.CircBuf` generic. Only the
//!   operations the viewer needs are implemented.
//! - Windows own their layout tree directly. There is no per-window arena: a
//!   [`Layout`] owns its children, so dropping a window releases its layout.
//! - Pane terminals are boxed so a [`Stream`] created by
//!   [`Terminal::vt_stream`] can keep its stable handler pointer while the pane
//!   moves inside the pane map. This removes Ghostty's "reset the handler
//!   terminal pointer after a move" step and its associated self-referential
//!   hazard.
//! - Actions own their payloads. `Action::windows` is a snapshot of the current
//!   window list instead of a borrowed slice into viewer state.
//! - Fallible allocator plumbing collapses to [`ViewerError`]; allocation
//!   failure aborts in Rust. A malformed layout or terminal size still moves
//!   the viewer to [`State::Defunct`] exactly like upstream.
//! - `Input` only contains tmux notifications. Ghostty defines additional
//!   variants for future user input and focus/selection events; this port keeps
//!   the notification path and the focus/selection state that control mode
//!   needs (active window notifications).

use std::collections::HashMap;
use std::collections::VecDeque;

use super::control::ControlNotification;
use super::layout::{Layout, LayoutError};
use super::output;
use super::output::{ListPanes, ListWindows, ParseError as OutputParseError};

use crate::terminal::csi;
use crate::terminal::cursor::Style as CursorStyle;
use crate::terminal::modes::Mode;
use crate::terminal::screen_set::Key;
use crate::terminal::size::CellCountInt;
use crate::terminal::stream_terminal::Stream;
use crate::terminal::terminal::{self, Terminal};

/// Initial command queue capacity. The queue grows as needed.
const COMMAND_QUEUE_INITIAL: usize = 8;

/// Errors that move a viewer to the defunct state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewerError {
    /// A layout contained a zero or overly large pane size.
    InvalidLayout,
    /// A `list-windows` or `list-panes` line did not match its format.
    Output(OutputParseError),
    /// A layout string was malformed or its checksum did not match.
    Layout(LayoutError),
    /// A terminal could not be created.
    Terminal(terminal::InitError),
    /// A pane could not grow its scrollback.
    Capacity,
}

impl From<OutputParseError> for ViewerError {
    fn from(value: OutputParseError) -> Self {
        Self::Output(value)
    }
}

impl From<LayoutError> for ViewerError {
    fn from(value: LayoutError) -> Self {
        Self::Layout(value)
    }
}

impl From<terminal::InitError> for ViewerError {
    fn from(value: terminal::InitError) -> Self {
        Self::Terminal(value)
    }
}

/// A small circular buffer used for the command queue.
#[derive(Debug)]
pub struct CommandQueue {
    buf: VecDeque<Command>,
}

impl Default for CommandQueue {
    fn default() -> Self {
        Self::with_capacity(COMMAND_QUEUE_INITIAL)
    }
}

impl CommandQueue {
    /// Create an empty queue with room for `capacity` commands.
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            buf: VecDeque::with_capacity(capacity),
        }
    }

    /// The number of queued commands.
    pub fn len(&self) -> usize {
        self.buf.len()
    }

    /// True if no commands are queued.
    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    /// Discard all queued commands.
    pub fn clear(&mut self) {
        self.buf.clear();
    }

    /// The command that is currently in flight, if any.
    pub fn front(&self) -> Option<&Command> {
        self.buf.front()
    }

    /// Remove and return the command that is currently in flight.
    pub fn pop_front(&mut self) -> Option<Command> {
        self.buf.pop_front()
    }

    /// Append one command.
    pub fn push_back(&mut self, command: Command) {
        self.buf.push_back(command);
    }

    /// Append a slice of commands.
    pub fn extend_from_slice(&mut self, commands: &[Command]) {
        self.buf.extend(commands.iter().cloned());
    }

    /// Iterate oldest to newest.
    pub fn iter(&self) -> impl Iterator<Item = &Command> {
        self.buf.iter()
    }
}

/// The viewer state machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// Wait for the initial `%begin`/`%end` block from the initial command.
    StartupBlock,

    /// Wait for `%session-changed` to learn the initial session id.
    StartupSession,

    /// The control connection is closed or unusable.
    Defunct,

    /// Steady state. Commands are sent one at a time in queue order.
    CommandQueue,
}

/// An action the caller should take after [`Viewer::next`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// The control mode connection ended; tear down the viewer session.
    Exit,

    /// Send this command to tmux as-is. It includes a trailing newline.
    Command(String),

    /// The window list changed.
    Windows(Vec<Window>),

    /// The current window of our session changed.
    ActiveWindow(usize),
}

impl Action {
    /// The action tag, useful for tests and callers that only care about the
    /// action kind.
    pub const fn tag(&self) -> ActionTag {
        match self {
            Self::Exit => ActionTag::Exit,
            Self::Command(_) => ActionTag::Command,
            Self::Windows(_) => ActionTag::Windows,
            Self::ActiveWindow(_) => ActionTag::ActiveWindow,
        }
    }
}

/// Identifies an [`Action`] variant without carrying its payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionTag {
    /// See [`Action::Exit`].
    Exit,
    /// See [`Action::Command`].
    Command,
    /// See [`Action::Windows`].
    Windows,
    /// See [`Action::ActiveWindow`].
    ActiveWindow,
}

/// Viewer input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Input {
    /// A notification from the tmux control mode parser.
    Tmux(ControlNotification),
}

/// A window in the current session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Window {
    /// The tmux window id (`@<id>`).
    pub id: usize,
    /// The window width in cells.
    pub width: usize,
    /// The window height in cells.
    pub height: usize,
    /// The parsed window layout.
    pub layout: Layout,
}

/// A pane in the current session.
pub struct Pane {
    /// The persistent stream used for live pane output. Declared before the
    /// terminal so it drops first.
    output_stream: Option<Box<Stream>>,
    /// The pane terminal. Boxed so the output stream's handler pointer stays
    /// valid when the pane moves.
    pub terminal: Box<Terminal>,
}

impl Pane {
    /// Create a pane around an existing terminal.
    pub fn new(terminal: Terminal) -> Self {
        Self {
            output_stream: None,
            terminal: Box::new(terminal),
        }
    }

    fn stream_for_write(&mut self) -> &mut Stream {
        let Self {
            terminal,
            output_stream,
            ..
        } = self;
        if let Some(stream) = output_stream {
            stream.handler_mut().rebind_terminal(terminal);
        } else {
            // SAFETY: `terminal` is boxed and both it and the stream live in
            // this value until the viewer is dropped.
            let stream = unsafe { terminal.vt_stream() };
            *output_stream = Some(Box::new(stream));
        }
        output_stream.as_mut().expect("stream initialized")
    }
}

/// A tmux control mode viewer.
pub struct Viewer {
    /// Current state of the state machine.
    pub state: State,

    /// The session this viewer is attached to.
    pub session_id: usize,

    /// The tmux server version string, captured on startup.
    pub tmux_version: String,

    /// Commands sent to tmux, in flight order.
    pub command_queue: CommandQueue,

    /// Windows in the current session.
    pub windows: Vec<Window>,

    /// Panes in the current session, keyed by tmux pane id.
    pub panes: HashMap<usize, Pane>,
}

impl Default for Viewer {
    fn default() -> Self {
        Self::new()
    }
}

impl Viewer {
    /// Create a viewer waiting for the initial control-mode block.
    pub fn new() -> Self {
        Self {
            state: State::StartupBlock,
            session_id: 0,
            tmux_version: String::new(),
            command_queue: CommandQueue::with_capacity(COMMAND_QUEUE_INITIAL),
            windows: Vec::new(),
            panes: HashMap::new(),
        }
    }

    /// Release viewer state. Owned Rust values are released on drop.
    pub fn deinit(self) {}

    /// Process one input event and return the actions to take before the next
    /// input. This function never returns an error; unrecoverable problems move
    /// the viewer to [`State::Defunct`] and return [`Action::Exit`].
    pub fn next(&mut self, input: Input) -> Vec<Action> {
        match input {
            Input::Tmux(notification) => self.next_tmux(notification),
        }
    }

    fn next_tmux(&mut self, n: ControlNotification) -> Vec<Action> {
        match self.state {
            State::Defunct => Vec::new(),
            State::StartupBlock => self.next_startup_block(n),
            State::StartupSession => self.next_startup_session(n),
            State::CommandQueue => self.next_command(n),
        }
    }

    fn next_startup_block(&mut self, n: ControlNotification) -> Vec<Action> {
        debug_assert_eq!(State::StartupBlock, self.state);

        match n {
            // Only the DCS parser emits this; tmux never sends it.
            ControlNotification::Enter => unreachable!("enter notification"),

            ControlNotification::Exit => self.defunct(),

            // Any begin/end (even error) is fine. Wait for session-changed
            // to learn the initial session id.
            ControlNotification::BlockEnd(_) | ControlNotification::BlockErr(_) => {
                self.state = State::StartupSession;
                Vec::new()
            }

            _ => Vec::new(),
        }
    }

    fn next_startup_session(&mut self, n: ControlNotification) -> Vec<Action> {
        debug_assert_eq!(State::StartupSession, self.state);

        match n {
            ControlNotification::Enter => unreachable!("enter notification"),

            ControlNotification::Exit => self.defunct(),

            ControlNotification::SessionChanged { id, .. } => {
                self.session_id = id;
                match self.enter_command_queue(&[Command::TmuxVersion, Command::ListWindows]) {
                    Ok(actions) => actions,
                    Err(_) => self.defunct(),
                }
            }

            _ => Vec::new(),
        }
    }

    fn next_command(&mut self, n: ControlNotification) -> Vec<Action> {
        debug_assert_eq!(State::CommandQueue, self.state);

        let mut actions = Vec::new();

        // True when there is no command in flight, or when this notification
        // completed the in-flight command.
        let mut command_consumed = self.command_queue.is_empty();

        match n {
            ControlNotification::Enter => unreachable!("enter notification"),

            ControlNotification::Exit => return self.defunct(),

            ControlNotification::BlockEnd(content) => {
                if self
                    .received_command_output(&mut actions, content, false)
                    .is_err()
                {
                    return self.defunct();
                }
                command_consumed = true;
            }

            ControlNotification::BlockErr(content) => {
                if self
                    .received_command_output(&mut actions, content, true)
                    .is_err()
                {
                    return self.defunct();
                }
                command_consumed = true;
            }

            ControlNotification::Output { pane_id, data } => {
                let _ = self.received_output(pane_id, &data);
            }

            ControlNotification::SessionChanged { id, .. } => {
                self.session_changed(&mut actions, id);
                command_consumed = true;
            }

            ControlNotification::LayoutChange {
                window_id, layout, ..
            } => {
                if self
                    .layout_changed(&mut actions, window_id, &layout)
                    .is_err()
                {
                    return self.defunct();
                }
            }

            ControlNotification::WindowAdd { id } => {
                if self.window_add(id).is_err() {
                    return self.defunct();
                }
            }

            ControlNotification::WindowClose { id } => {
                if self.window_close(id).is_err() {
                    return self.defunct();
                }
            }

            ControlNotification::SessionWindowChanged {
                session_id,
                window_id,
            } => {
                if session_id == self.session_id {
                    actions.push(Action::ActiveWindow(window_id));
                }
            }

            // The active pane changed. The viewer handles its own focus; this
            // does not mean the current window changed.
            ControlNotification::WindowPaneChanged { .. } => {}

            // A session was created or destroyed. If it is ours, an exit or
            // session change follows.
            ControlNotification::SessionsChanged => {}

            // Window names are not used.
            ControlNotification::WindowRenamed { .. } => {}

            // Notifications about other clients.
            ControlNotification::ClientDetached { .. }
            | ControlNotification::ClientSessionChanged { .. } => {}
        }

        // Queue processing may have added commands. Only emit a command if a
        // prior command was consumed and we are still in the command state.
        if self.state == State::CommandQueue
            && command_consumed
            && let Some(next) = self.command_queue.front()
        {
            let command = next.format_command();
            actions.push(Action::Command(command));
        }

        actions
    }

    fn layout_changed(
        &mut self,
        actions: &mut Vec<Action>,
        window_id: usize,
        layout_str: &str,
    ) -> Result<(), ViewerError> {
        let Some(window) = self.windows.iter_mut().find(|w| w.id == window_id) else {
            // A layout change for an unknown window is ignored.
            return Ok(());
        };

        window.layout = Layout::parse_with_checksum(layout_str)?;

        actions.push(Action::Windows(self.windows.clone()));

        let windows = self.windows.clone();
        self.sync_layouts(&windows)
    }

    fn window_add(&mut self, _window_id: usize) -> Result<(), ViewerError> {
        // Refresh all windows via list-windows.
        self.queue_commands(&[Command::ListWindows]);
        Ok(())
    }

    fn window_close(&mut self, _window_id: usize) -> Result<(), ViewerError> {
        self.queue_commands(&[Command::ListWindows]);
        Ok(())
    }

    /// Replace the pane map and window list with the panes found in `windows`.
    ///
    /// Existing panes are moved over unchanged; new panes get a fresh terminal
    /// sized from their layout. Panes no longer present are dropped.
    fn sync_layouts(&mut self, windows: &[Window]) -> Result<(), ViewerError> {
        let mut leaves: Vec<(usize, usize, usize)> = Vec::new();
        for window in windows {
            collect_panes(&window.layout, &mut leaves);
        }

        // Validate every new pane size before moving or creating anything so a
        // malformed layout leaves the viewer's current state intact.
        for &(id, width, height) in &leaves {
            if self.panes.contains_key(&id) {
                continue;
            }
            let cols = CellCountInt::try_from(width).map_err(|_| ViewerError::InvalidLayout)?;
            let rows = CellCountInt::try_from(height).map_err(|_| ViewerError::InvalidLayout)?;
            if cols == 0 || rows == 0 {
                return Err(ViewerError::InvalidLayout);
            }
        }

        // Create terminals for new panes. This can only fail before we mutate
        // the viewer.
        let mut panes: HashMap<usize, Pane> = HashMap::with_capacity(leaves.len());
        let mut added: Vec<usize> = Vec::new();
        for &(id, width, height) in &leaves {
            if self.panes.contains_key(&id) {
                continue;
            }
            let terminal = Terminal::init(terminal::Options {
                cols: CellCountInt::try_from(width).map_err(|_| ViewerError::InvalidLayout)?,
                rows: CellCountInt::try_from(height).map_err(|_| ViewerError::InvalidLayout)?,
                ..Default::default()
            })?;
            panes.insert(id, Pane::new(terminal));
            added.push(id);
        }

        // Move existing panes over. No errors are possible from here on.
        for &(id, _, _) in &leaves {
            if let Some(pane) = self.panes.remove(&id) {
                panes.insert(id, pane);
            }
        }
        // Anything left in `self.panes` was removed from the layout.
        self.panes.clear();
        self.panes = panes;

        // Capture content for new panes.
        for &id in &added {
            self.queue_commands(&[
                Command::PaneHistory(CapturePane {
                    id,
                    screen_key: Key::Primary,
                }),
                Command::PaneVisible(CapturePane {
                    id,
                    screen_key: Key::Primary,
                }),
                Command::PaneHistory(CapturePane {
                    id,
                    screen_key: Key::Alternate,
                }),
                Command::PaneVisible(CapturePane {
                    id,
                    screen_key: Key::Alternate,
                }),
            ]);
        }
        if !added.is_empty() {
            self.queue_commands(&[Command::PaneState]);
        }

        self.windows = windows.to_vec();
        Ok(())
    }

    /// Reset all session state and start the list-windows flow for a new
    /// session.
    fn session_changed(&mut self, actions: &mut Vec<Action>, session_id: usize) {
        self.windows.clear();
        self.panes.clear();
        self.command_queue.clear();

        // Callers must first clear all windows.
        actions.push(Action::Windows(Vec::new()));

        self.state = State::CommandQueue;
        self.queue_commands(&[Command::ListWindows]);
        self.session_id = session_id;
    }

    fn received_command_output(
        &mut self,
        actions: &mut Vec<Action>,
        content: Vec<u8>,
        _is_err: bool,
    ) -> Result<(), ViewerError> {
        let Some(command) = self.command_queue.pop_front() else {
            // No pending command: unexpected block output.
            return Ok(());
        };

        match command {
            Command::User(_) => {}

            Command::PaneState => {
                let content = String::from_utf8_lossy(&content);
                self.received_pane_state(&content)?
            }

            Command::ListWindows => {
                let content = String::from_utf8_lossy(&content);
                self.received_list_windows(actions, &content)?
            }

            Command::PaneHistory(cap) => {
                self.received_pane_history(cap.screen_key, cap.id, &content)?
            }

            Command::PaneVisible(cap) => {
                self.received_pane_visible(cap.screen_key, cap.id, &content)?
            }

            Command::TmuxVersion => {
                let content = String::from_utf8_lossy(&content);
                self.received_tmux_version(&content)?
            }
        }

        Ok(())
    }

    fn received_tmux_version(&mut self, content: &str) -> Result<(), ViewerError> {
        let line = content.trim_matches([' ', '\t', '\r', '\n']);
        if line.is_empty() {
            return Ok(());
        }

        let data: output::TmuxVersion =
            output::parse_format_struct(line, output::TMUX_VERSION_DELIM)?;
        self.tmux_version = data.version;
        Ok(())
    }

    fn received_list_windows(
        &mut self,
        actions: &mut Vec<Action>,
        content: &str,
    ) -> Result<(), ViewerError> {
        let mut windows = Vec::new();

        for line_raw in content.split('\n') {
            let line = line_raw.trim_matches([' ', '\t', '\r']);
            if line.is_empty() {
                continue;
            }
            let data: ListWindows = output::parse_format_struct(line, output::LIST_WINDOWS_DELIM)?;
            let layout = Layout::parse_with_checksum(&data.window_layout)?;
            windows.push(Window {
                id: data.window_id,
                width: data.window_width,
                height: data.window_height,
                layout,
            });
        }

        self.sync_layouts(&windows)?;
        actions.push(Action::Windows(self.windows.clone()));
        Ok(())
    }

    fn received_pane_state(&mut self, content: &str) -> Result<(), ViewerError> {
        for line_raw in content.split('\n') {
            let line = line_raw.trim_matches([' ', '\t', '\r']);
            if line.is_empty() {
                continue;
            }

            let data: ListPanes = output::parse_format_struct(line, output::LIST_PANES_DELIM)?;

            let Some(pane) = self.panes.get_mut(&data.pane_id) else {
                // State for a pane we do not track.
                continue;
            };
            let t = &mut *pane.terminal;

            let screen_key = if data.alternate_on {
                Key::Alternate
            } else {
                Key::Primary
            };

            // Restore the active screen reported by tmux.
            t.switch_screen(screen_key);

            // Cursor position and shape (tmux uses zero-based coordinates).
            if let Some(screen) = t.screens.get_mut(screen_key) {
                if let (Ok(cursor_x), Ok(cursor_y)) = (
                    CellCountInt::try_from(data.cursor_x),
                    CellCountInt::try_from(data.cursor_y),
                ) && cursor_x < screen.pages.cols
                    && cursor_y < screen.pages.rows
                {
                    screen.cursor_absolute(cursor_x, cursor_y);
                }

                match data.cursor_shape.as_str() {
                    "block" => screen.cursor.cursor_style = CursorStyle::Block,
                    "underline" => screen.cursor.cursor_style = CursorStyle::Underline,
                    "bar" => screen.cursor.cursor_style = CursorStyle::Bar,
                    // "default" or unknown: leave as-is.
                    _ => {}
                }
            }

            // Alternate screen saved cursor position.
            if let Some(alt_screen) = t.screens.get_mut(Key::Alternate)
                && let (Ok(alt_x), Ok(alt_y)) = (
                    CellCountInt::try_from(data.alternate_saved_x),
                    CellCountInt::try_from(data.alternate_saved_y),
                )
                // tmux sends u32::MAX when there is no saved cursor.
                && alt_x < alt_screen.pages.cols
                && alt_y < alt_screen.pages.rows
            {
                alt_screen.cursor_absolute(alt_x, alt_y);
            }

            // Cursor visibility and blinking.
            t.modes.set(Mode::CursorVisible, data.cursor_flag);
            t.modes.set(Mode::CursorBlinking, data.cursor_blinking);

            // Terminal modes.
            t.modes.set(Mode::Insert, data.insert_flag);
            t.modes.set(Mode::Wraparound, data.wrap_flag);
            t.modes.set(Mode::KeypadKeys, data.keypad_flag);
            t.modes.set(Mode::CursorKeys, data.keypad_cursor_flag);
            t.modes.set(Mode::Origin, data.origin_flag);

            // Mouse modes.
            t.modes.set(Mode::MouseEventAny, data.mouse_all_flag);
            t.modes.set(Mode::MouseEventButton, data.mouse_button_flag);
            t.modes
                .set(Mode::MouseEventNormal, data.mouse_standard_flag);
            t.modes.set(Mode::MouseFormatUtf8, data.mouse_utf8_flag);
            t.modes.set(Mode::MouseFormatSgr, data.mouse_sgr_flag);

            // Focus and bracketed paste.
            t.modes.set(Mode::FocusEvent, data.focus_flag);
            t.modes.set(Mode::BracketedPaste, data.bracketed_paste);

            // Scroll region (tmux uses zero-based values). Ignore invalid
            // regions; the terminal assumes they are within the screen.
            if let (Ok(scroll_top), Ok(scroll_bottom)) = (
                CellCountInt::try_from(data.scroll_region_upper),
                CellCountInt::try_from(data.scroll_region_lower),
            ) && scroll_top < scroll_bottom
                && scroll_bottom < t.rows
            {
                t.scrolling_region.top = scroll_top;
                t.scrolling_region.bottom = scroll_bottom;
            }

            // Tab stops.
            t.tabstops.reset(0);
            for tab_str in data.pane_tabs.split(',') {
                let Ok(col) = tab_str.parse::<usize>() else {
                    continue;
                };
                let Ok(col_cell) = CellCountInt::try_from(col) else {
                    continue;
                };
                if col_cell < t.cols {
                    t.tabstops.set(usize::from(col_cell));
                }
            }
        }

        Ok(())
    }

    fn received_pane_history(
        &mut self,
        screen_key: Key,
        id: usize,
        content: &[u8],
    ) -> Result<(), ViewerError> {
        let Some(pane) = self.panes.get_mut(&id) else {
            return Ok(());
        };
        let t = &mut *pane.terminal;
        t.switch_screen(screen_key);

        // Feed the history through the terminal parser. This also populates the
        // active area; it is cleared below because only history is wanted.
        {
            // SAFETY: `t` is borrowed from the pane for this whole block.
            let mut stream = unsafe { t.vt_stream() };
            stream.next_slice(content);
            stream.deinit();
        }

        t.carriage_return();
        for _ in 0..t.rows {
            t.index().map_err(|_| ViewerError::Capacity)?;
        }
        t.set_cursor_pos(1, 1);

        Ok(())
    }

    fn received_pane_visible(
        &mut self,
        screen_key: Key,
        id: usize,
        content: &[u8],
    ) -> Result<(), ViewerError> {
        let Some(pane) = self.panes.get_mut(&id) else {
            return Ok(());
        };
        let t = &mut *pane.terminal;
        t.switch_screen(screen_key);

        // Erase the active area and reset the cursor before writing the
        // visible content.
        t.erase_display(csi::EraseDisplay::Complete, false);
        t.set_cursor_pos(1, 1);

        // SAFETY: `t` is borrowed from the pane for this whole function.
        let mut stream = unsafe { t.vt_stream() };
        stream.next_slice(content);
        stream.deinit();

        Ok(())
    }

    fn received_output(&mut self, id: usize, data: &[u8]) -> Result<(), ViewerError> {
        let Some(pane) = self.panes.get_mut(&id) else {
            return Ok(());
        };
        let stream = pane.stream_for_write();
        stream.next_slice(data);
        Ok(())
    }

    /// Enter the command queue state, queue `commands`, and return the action
    /// that sends the first one.
    fn enter_command_queue(&mut self, commands: &[Command]) -> Result<Vec<Action>, ViewerError> {
        debug_assert_ne!(State::CommandQueue, self.state);
        debug_assert!(!commands.is_empty());

        let first = commands[0].format_command();
        self.command_queue.extend_from_slice(commands);
        self.state = State::CommandQueue;
        Ok(vec![Action::Command(first)])
    }

    fn queue_commands(&mut self, commands: &[Command]) {
        self.command_queue.extend_from_slice(commands);
    }

    fn defunct(&mut self) -> Vec<Action> {
        self.state = State::Defunct;
        vec![Action::Exit]
    }
}

/// Walk a layout and append every pane leaf. Repeated ids are only reported
/// once, matching the pane map's keyed behavior.
fn collect_panes(layout: &Layout, out: &mut Vec<(usize, usize, usize)>) {
    match &layout.content {
        super::layout::Content::Horizontal(children)
        | super::layout::Content::Vertical(children) => {
            for child in children {
                collect_panes(child, out);
            }
        }

        super::layout::Content::Pane(id) => {
            if !out.iter().any(|&(existing, _, _)| existing == *id) {
                out.push((*id, layout.width, layout.height));
            }
        }
    }
}

/// A command to send to tmux.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// List all windows so the viewer can sync its window state.
    ListWindows,

    /// Capture history for a pane.
    PaneHistory(CapturePane),

    /// Capture the visible area of a pane.
    PaneVisible(CapturePane),

    /// Capture terminal state (modes, cursor, ...) for all panes.
    PaneState,

    /// Query the tmux server version.
    TmuxVersion,

    /// A user-provided command, sent verbatim.
    User(String),
}

/// A pane capture target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CapturePane {
    /// The tmux pane id.
    pub id: usize,
    /// The screen to capture.
    pub screen_key: Key,
}

impl Command {
    /// Format the command that should be sent to tmux. Trailing newlines are
    /// included so the string can be sent as-is.
    pub fn format_command(&self) -> String {
        match self {
            Self::ListWindows => format!(
                "list-windows -F '{}'\n",
                output::format(output::LIST_WINDOWS_VARS, output::LIST_WINDOWS_DELIM)
            ),

            Self::PaneHistory(cap) => format!(
                // -p: stdout, -e: SGR escapes, -q: quiet,
                // -S -: start of history, -E -1: last history line,
                // -t: pane id.
                "capture-pane -p -e -q {}-S - -E -1 -t %{}\n",
                alternate_prefix(cap.screen_key),
                cap.id,
            ),

            Self::PaneVisible(cap) => format!(
                // No -S/-E: visible area only.
                "capture-pane -p -e -q {}-t %{}\n",
                alternate_prefix(cap.screen_key),
                cap.id,
            ),

            Self::PaneState => format!(
                "list-panes -F '{}'\n",
                output::format(output::LIST_PANES_VARS, output::LIST_PANES_DELIM)
            ),

            Self::TmuxVersion => format!(
                "display-message -p '{}'\n",
                output::format(output::TMUX_VERSION_VARS, output::TMUX_VERSION_DELIM)
            ),

            Self::User(value) => value.clone(),
        }
    }
}

const fn alternate_prefix(key: Key) -> &'static str {
    match key {
        Key::Alternate => "-a ",
        Key::Primary => "",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::point::Tag;

    type CheckFn = Box<dyn Fn(&mut Viewer, &[Action])>;
    type CheckCommandFn = Box<dyn Fn(&Viewer, &str)>;

    /// One scripted viewer step.
    struct TestStep {
        input: Input,
        contains_tags: Vec<ActionTag>,
        contains_command: Option<&'static str>,
        check: Option<CheckFn>,
        check_command: Option<CheckCommandFn>,
    }

    impl TestStep {
        fn new(input: Input) -> Self {
            Self {
                input,
                contains_tags: Vec::new(),
                contains_command: None,
                check: None,
                check_command: None,
            }
        }

        fn tags(mut self, tags: &[ActionTag]) -> Self {
            self.contains_tags = tags.to_vec();
            self
        }

        fn command(mut self, command: &'static str) -> Self {
            self.contains_command = Some(command);
            self
        }

        fn check(mut self, check: impl Fn(&mut Viewer, &[Action]) + 'static) -> Self {
            self.check = Some(Box::new(check));
            self
        }

        fn check_command(mut self, check: impl Fn(&Viewer, &str) + 'static) -> Self {
            self.check_command = Some(Box::new(check));
            self
        }

        fn run(self, viewer: &mut Viewer) {
            let actions = viewer.next(self.input);

            // Common mistake, forgetting the newline on a command.
            for action in &actions {
                if let Action::Command(command) = action {
                    assert!(command.ends_with('\n'));
                }
            }

            for tag in &self.contains_tags {
                assert!(
                    actions.iter().any(|action| action.tag() == *tag),
                    "missing action tag {tag:?} in {actions:?}"
                );
            }

            if let Some(prefix) = self.contains_command {
                assert!(
                    actions.iter().any(|action| matches!(
                        action,
                        Action::Command(command) if command.starts_with(prefix)
                    )),
                    "missing command starting with {prefix:?} in {actions:?}"
                );
            }

            if let Some(check) = &self.check {
                check(viewer, &actions);
            }

            if let Some(check) = &self.check_command {
                let mut found = false;
                for action in &actions {
                    if let Action::Command(command) = action {
                        found = true;
                        check(viewer, command);
                    }
                }
                assert!(found, "check_command without a command action");
            }
        }
    }

    fn test_viewer(viewer: &mut Viewer, steps: Vec<TestStep>) {
        for (i, step) in steps.into_iter().enumerate() {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                step.run(viewer);
            }));
            if result.is_err() {
                panic!("testViewer step failed i={i}");
            }
        }
    }

    fn block(content: &str) -> ControlNotification {
        ControlNotification::BlockEnd(content.as_bytes().to_vec())
    }

    fn terminal(cols: u16, rows: u16) -> Terminal {
        Terminal::init(terminal::Options {
            cols,
            rows,
            ..Default::default()
        })
        .expect("terminal")
    }

    #[test]
    fn immediate_exit() {
        let mut viewer = Viewer::new();

        test_viewer(
            &mut viewer,
            vec![
                TestStep::new(Input::Tmux(ControlNotification::Exit)).tags(&[ActionTag::Exit]),
                TestStep::new(Input::Tmux(ControlNotification::Exit)).check(|_, actions| {
                    assert_eq!(0, actions.len());
                }),
            ],
        );
    }

    #[test]
    fn session_changed_resets_state() {
        let mut viewer = Viewer::new();

        test_viewer(
            &mut viewer,
            vec![
                // Initial startup.
                TestStep::new(Input::Tmux(block(""))),
                TestStep::new(Input::Tmux(ControlNotification::SessionChanged {
                    id: 1,
                    name: "first".to_string(),
                }))
                .command("display-message"),
                // Receive version response, which triggers list-windows.
                TestStep::new(Input::Tmux(block("3.5a"))).command("list-windows"),
                // Receive window layout with two panes.
                TestStep::new(Input::Tmux(block(
                    "$1 @0 83 44 027b,83x44,0,0[83x20,0,0,0,83x23,0,21,1]",
                )))
                .tags(&[ActionTag::Windows, ActionTag::Command])
                .check(|v, actions| {
                    assert_eq!(1, v.session_id);
                    assert_eq!(1, v.windows.len());
                    assert_eq!(2, v.panes.len());
                    assert_eq!("3.5a", v.tmux_version);

                    for action in actions {
                        if let Action::Windows(windows) = action {
                            assert_eq!(v.windows.len(), windows.len());
                            assert_eq!(0, windows[0].id);
                            return;
                        }
                    }
                    panic!("expected windows action");
                }),
                // Now session changes - should reset everything but keep
                // version.
                TestStep::new(Input::Tmux(ControlNotification::SessionChanged {
                    id: 2,
                    name: "second".to_string(),
                }))
                .tags(&[ActionTag::Windows, ActionTag::Command])
                .command("list-windows")
                .check(|v, actions| {
                    assert_eq!(2, v.session_id);
                    let found_empty_windows = actions.iter().any(
                        |action| matches!(action, Action::Windows(windows) if windows.is_empty()),
                    );
                    assert!(found_empty_windows);
                    assert_eq!(0, v.windows.len());
                    assert_eq!(0, v.panes.len());
                    assert_eq!("3.5a", v.tmux_version);
                }),
                // Receive new window layout for the new session.
                TestStep::new(Input::Tmux(block(
                    "$2 @1 83 44 027b,83x44,0,0[83x20,0,0,0,83x23,0,21,1]",
                )))
                .tags(&[ActionTag::Windows, ActionTag::Command])
                .check(|v, _| {
                    assert_eq!(2, v.session_id);
                    assert_eq!(1, v.windows.len());
                    assert_eq!(1, v.windows[0].id);
                    assert_eq!(2, v.panes.len());
                }),
                TestStep::new(Input::Tmux(ControlNotification::Exit)).tags(&[ActionTag::Exit]),
            ],
        );
    }

    #[test]
    fn initial_flow() {
        let mut viewer = Viewer::new();

        test_viewer(
            &mut viewer,
            vec![
                TestStep::new(Input::Tmux(block(""))),
                TestStep::new(Input::Tmux(ControlNotification::SessionChanged {
                    id: 42,
                    name: "main".to_string(),
                }))
                .command("display-message")
                .check(|v, _| assert_eq!(42, v.session_id)),
                // Receive version response, which triggers list-windows.
                TestStep::new(Input::Tmux(block("3.5a")))
                    .command("list-windows")
                    .check(|v, _| assert_eq!("3.5a", v.tmux_version)),
                TestStep::new(Input::Tmux(block(
                    "$0 @0 83 44 027b,83x44,0,0[83x20,0,0,0,83x23,0,21,1]",
                )))
                .tags(&[ActionTag::Windows, ActionTag::Command])
                .command("capture-pane")
                // pane_history for pane 0 (primary)
                .check_command(|_, command| {
                    assert!(command.contains("-t %0"));
                    assert!(!command.contains("-a"));
                }),
                TestStep::new(Input::Tmux(block("Hello, world!")))
                    // Moves on to pane_visible for pane 0 (primary).
                    .command("capture-pane")
                    .check_command(|_, command| {
                        assert!(command.contains("-t %0"));
                        assert!(!command.contains("-a"));
                    })
                    .check(|v, _| {
                        let pane = v.panes.get_mut(&0).expect("pane 0");
                        let screen = pane.terminal.screens.active_mut();
                        assert_eq!("Hello, world!", screen.dump_string_all(Tag::History, false));
                        assert_eq!("", screen.dump_string_all(Tag::Active, false));
                    }),
                TestStep::new(Input::Tmux(block("")))
                    // Moves on to pane_history for pane 0 (alternate).
                    .command("capture-pane")
                    .check_command(|_, command| {
                        assert!(command.contains("-t %0"));
                        assert!(command.contains("-a"));
                    }),
                TestStep::new(Input::Tmux(block("")))
                    // Moves on to pane_visible for pane 0 (alternate).
                    .command("capture-pane")
                    .check_command(|_, command| {
                        assert!(command.contains("-t %0"));
                        assert!(command.contains("-a"));
                    }),
                TestStep::new(Input::Tmux(block("")))
                    // Moves on to pane_history for pane 1 (primary).
                    .command("capture-pane")
                    .check_command(|_, command| {
                        assert!(command.contains("-t %1"));
                        assert!(!command.contains("-a"));
                    }),
                TestStep::new(Input::Tmux(block("")))
                    // Moves on to pane_visible for pane 1 (primary).
                    .command("capture-pane")
                    .check_command(|_, command| {
                        assert!(command.contains("-t %1"));
                        assert!(!command.contains("-a"));
                    }),
                TestStep::new(Input::Tmux(block("")))
                    // Moves on to pane_history for pane 1 (alternate).
                    .command("capture-pane")
                    .check_command(|_, command| {
                        assert!(command.contains("-t %1"));
                        assert!(command.contains("-a"));
                    }),
                TestStep::new(Input::Tmux(block("")))
                    // Moves on to pane_visible for pane 1 (alternate).
                    .command("capture-pane")
                    .check_command(|_, command| {
                        assert!(command.contains("-t %1"));
                        assert!(command.contains("-a"));
                    }),
                TestStep::new(Input::Tmux(block(""))),
                TestStep::new(Input::Tmux(ControlNotification::Output {
                    pane_id: 0,
                    data: b"new output".to_vec(),
                }))
                .check(|v, actions| {
                    assert_eq!(0, actions.len());
                    let pane = v.panes.get_mut(&0).expect("pane 0");
                    let screen = pane.terminal.screens.active_mut();
                    let text = screen.dump_string_all(Tag::Active, false);
                    assert!(text.contains("new output"));
                }),
                TestStep::new(Input::Tmux(ControlNotification::Output {
                    pane_id: 999,
                    data: b"ignored".to_vec(),
                }))
                .check(|_, actions| assert_eq!(0, actions.len())),
                TestStep::new(Input::Tmux(ControlNotification::Exit)).tags(&[ActionTag::Exit]),
            ],
        );
    }

    #[test]
    fn layout_change() {
        let mut viewer = Viewer::new();

        test_viewer(
            &mut viewer,
            vec![
                TestStep::new(Input::Tmux(block(""))),
                TestStep::new(Input::Tmux(ControlNotification::SessionChanged {
                    id: 1,
                    name: "test".to_string(),
                }))
                .command("display-message"),
                TestStep::new(Input::Tmux(block("3.5a"))).command("list-windows"),
                TestStep::new(Input::Tmux(block("$0 @0 83 44 b7dd,83x44,0,0,0")))
                    .tags(&[ActionTag::Windows, ActionTag::Command])
                    .check(|v, _| {
                        assert_eq!(1, v.windows.len());
                        assert_eq!(1, v.panes.len());
                        assert!(v.panes.contains_key(&0));
                    }),
                // Complete all capture-pane commands plus pane_state.
                TestStep::new(Input::Tmux(block(""))),
                TestStep::new(Input::Tmux(block(""))),
                TestStep::new(Input::Tmux(block(""))),
                TestStep::new(Input::Tmux(block(""))),
                TestStep::new(Input::Tmux(block(""))),
                // A layout_change that splits into two panes.
                TestStep::new(Input::Tmux(ControlNotification::LayoutChange {
                    window_id: 0,
                    layout: "e07b,83x44,0,0[83x22,0,0,0,83x21,0,23,2]".to_string(),
                    visible_layout: "e07b,83x44,0,0[83x22,0,0,0,83x21,0,23,2]".to_string(),
                    raw_flags: "*".to_string(),
                }))
                .tags(&[ActionTag::Windows])
                .check(|v, _| {
                    assert_eq!(1, v.windows.len());
                    assert_eq!(2, v.panes.len());
                    assert!(v.panes.contains_key(&0));
                    assert!(v.panes.contains_key(&2));
                    // 4 capture-pane commands plus pane_state.
                    assert_eq!(5, v.command_queue.len());
                }),
                TestStep::new(Input::Tmux(ControlNotification::Exit)).tags(&[ActionTag::Exit]),
            ],
        );
    }

    #[test]
    fn layout_change_with_zero_width_pane_becomes_defunct() {
        let mut viewer = Viewer::new();

        test_viewer(
            &mut viewer,
            vec![
                TestStep::new(Input::Tmux(block(""))),
                TestStep::new(Input::Tmux(ControlNotification::SessionChanged {
                    id: 1,
                    name: "test".to_string(),
                }))
                .command("display-message"),
                TestStep::new(Input::Tmux(block("3.5a"))).command("list-windows"),
                TestStep::new(Input::Tmux(block("$0 @0 83 44 b7dd,83x44,0,0,0")))
                    .tags(&[ActionTag::Windows, ActionTag::Command])
                    .check(|v, _| {
                        assert_eq!(1, v.windows.len());
                        assert_eq!(1, v.panes.len());
                        assert!(v.panes.contains_key(&0));
                    }),
                TestStep::new(Input::Tmux(block(""))),
                TestStep::new(Input::Tmux(block(""))),
                TestStep::new(Input::Tmux(block(""))),
                TestStep::new(Input::Tmux(block(""))),
                TestStep::new(Input::Tmux(block(""))),
                // Valid checksum, zero-width pane.
                TestStep::new(Input::Tmux(ControlNotification::LayoutChange {
                    window_id: 0,
                    layout: "52aa,83x44,0,0[83x22,0,0,0,0x21,0,23,2]".to_string(),
                    visible_layout: "52aa,83x44,0,0[83x22,0,0,0,0x21,0,23,2]".to_string(),
                    raw_flags: "*".to_string(),
                }))
                .tags(&[ActionTag::Exit])
                .check(|v, _| {
                    assert_eq!(State::Defunct, v.state);
                    assert!(!v.panes.contains_key(&2));
                }),
            ],
        );
    }

    #[test]
    fn layout_change_with_oversized_pane_becomes_defunct() {
        let mut viewer = Viewer::new();

        test_viewer(
            &mut viewer,
            vec![
                TestStep::new(Input::Tmux(block(""))),
                TestStep::new(Input::Tmux(ControlNotification::SessionChanged {
                    id: 1,
                    name: "test".to_string(),
                }))
                .command("display-message"),
                TestStep::new(Input::Tmux(block("3.5a"))).command("list-windows"),
                TestStep::new(Input::Tmux(block("$0 @0 83 44 b7dd,83x44,0,0,0")))
                    .tags(&[ActionTag::Windows, ActionTag::Command])
                    .check(|v, _| {
                        assert_eq!(1, v.windows.len());
                        assert_eq!(1, v.panes.len());
                        assert!(v.panes.contains_key(&0));
                    }),
                TestStep::new(Input::Tmux(block(""))),
                TestStep::new(Input::Tmux(block(""))),
                TestStep::new(Input::Tmux(block(""))),
                TestStep::new(Input::Tmux(block(""))),
                TestStep::new(Input::Tmux(block(""))),
                // Valid checksum, pane wider than our maximum column count.
                TestStep::new(Input::Tmux(ControlNotification::LayoutChange {
                    window_id: 0,
                    layout: "3afd,83x44,0,0[83x22,0,0,0,70000x21,0,23,2]".to_string(),
                    visible_layout: "3afd,83x44,0,0[83x22,0,0,0,70000x21,0,23,2]".to_string(),
                    raw_flags: "*".to_string(),
                }))
                .tags(&[ActionTag::Exit])
                .check(|v, _| {
                    assert_eq!(State::Defunct, v.state);
                    assert!(!v.panes.contains_key(&2));
                }),
            ],
        );
    }

    #[test]
    fn layout_change_does_not_return_command_when_queue_not_empty() {
        let mut viewer = Viewer::new();

        test_viewer(
            &mut viewer,
            vec![
                TestStep::new(Input::Tmux(block(""))),
                TestStep::new(Input::Tmux(ControlNotification::SessionChanged {
                    id: 1,
                    name: "test".to_string(),
                }))
                .command("display-message"),
                TestStep::new(Input::Tmux(block("3.5a"))).command("list-windows"),
                TestStep::new(Input::Tmux(block("$0 @0 83 44 b7dd,83x44,0,0,0")))
                    .tags(&[ActionTag::Windows, ActionTag::Command])
                    .check(|v, _| assert!(!v.command_queue.is_empty())),
                // Do not complete capture-pane commands.
                TestStep::new(Input::Tmux(ControlNotification::LayoutChange {
                    window_id: 0,
                    layout: "e07b,83x44,0,0[83x22,0,0,0,83x21,0,23,2]".to_string(),
                    visible_layout: "e07b,83x44,0,0[83x22,0,0,0,83x21,0,23,2]".to_string(),
                    raw_flags: "*".to_string(),
                }))
                .tags(&[ActionTag::Windows])
                .check(|v, actions| {
                    assert_eq!(2, v.panes.len());
                    for action in actions {
                        assert!(!matches!(action, Action::Command(_)));
                    }
                }),
                TestStep::new(Input::Tmux(ControlNotification::Exit)).tags(&[ActionTag::Exit]),
            ],
        );
    }

    #[test]
    fn layout_change_returns_command_when_queue_was_empty() {
        let mut viewer = Viewer::new();

        test_viewer(
            &mut viewer,
            vec![
                TestStep::new(Input::Tmux(block(""))),
                TestStep::new(Input::Tmux(ControlNotification::SessionChanged {
                    id: 1,
                    name: "test".to_string(),
                }))
                .command("display-message"),
                TestStep::new(Input::Tmux(block("3.5a"))).command("list-windows"),
                TestStep::new(Input::Tmux(block("$0 @0 83 44 b7dd,83x44,0,0,0")))
                    .tags(&[ActionTag::Windows, ActionTag::Command]),
                TestStep::new(Input::Tmux(block(""))),
                TestStep::new(Input::Tmux(block(""))),
                TestStep::new(Input::Tmux(block(""))),
                TestStep::new(Input::Tmux(block(""))),
                // Queue is now empty.
                TestStep::new(Input::Tmux(block("")))
                    .check(|v, _| assert!(v.command_queue.is_empty())),
                // This layout change queues commands for the new pane, and
                // the queue was empty, so a command action is returned.
                TestStep::new(Input::Tmux(ControlNotification::LayoutChange {
                    window_id: 0,
                    layout: "e07b,83x44,0,0[83x22,0,0,0,83x21,0,23,2]".to_string(),
                    visible_layout: "e07b,83x44,0,0[83x22,0,0,0,83x21,0,23,2]".to_string(),
                    raw_flags: "*".to_string(),
                }))
                .tags(&[ActionTag::Windows, ActionTag::Command])
                .check(|v, _| {
                    assert_eq!(2, v.panes.len());
                    assert!(!v.command_queue.is_empty());
                }),
                TestStep::new(Input::Tmux(ControlNotification::Exit)).tags(&[ActionTag::Exit]),
            ],
        );
    }

    #[test]
    fn window_add_queues_list_windows_when_queue_empty() {
        let mut viewer = Viewer::new();

        test_viewer(
            &mut viewer,
            vec![
                TestStep::new(Input::Tmux(block(""))),
                TestStep::new(Input::Tmux(ControlNotification::SessionChanged {
                    id: 1,
                    name: "test".to_string(),
                }))
                .command("display-message"),
                TestStep::new(Input::Tmux(block("3.5a"))).command("list-windows"),
                TestStep::new(Input::Tmux(block("$0 @0 83 44 b7dd,83x44,0,0,0")))
                    .tags(&[ActionTag::Windows, ActionTag::Command]),
                TestStep::new(Input::Tmux(block(""))),
                TestStep::new(Input::Tmux(block(""))),
                TestStep::new(Input::Tmux(block(""))),
                TestStep::new(Input::Tmux(block(""))),
                TestStep::new(Input::Tmux(block("")))
                    .check(|v, _| assert!(v.command_queue.is_empty())),
                TestStep::new(Input::Tmux(ControlNotification::WindowAdd { id: 1 }))
                    .command("list-windows")
                    .check(|v, _| {
                        assert!(!v.command_queue.is_empty());
                        assert_eq!(1, v.command_queue.len());
                    }),
                TestStep::new(Input::Tmux(ControlNotification::Exit)).tags(&[ActionTag::Exit]),
            ],
        );
    }

    #[test]
    fn session_window_changed_emits_active_window_for_this_session() {
        let mut viewer = Viewer::new();

        test_viewer(
            &mut viewer,
            vec![
                TestStep::new(Input::Tmux(block(""))),
                TestStep::new(Input::Tmux(ControlNotification::SessionChanged {
                    id: 1,
                    name: "test".to_string(),
                }))
                .command("display-message")
                .check(|v, _| assert_eq!(1, v.session_id)),
                // Matching session: this is the only notification that moves
                // the active window, including an external select-window.
                TestStep::new(Input::Tmux(ControlNotification::SessionWindowChanged {
                    session_id: 1,
                    window_id: 9,
                }))
                .tags(&[ActionTag::ActiveWindow])
                .check(|_, actions| {
                    assert_eq!(1, actions.len());
                    match &actions[0] {
                        Action::ActiveWindow(id) => assert_eq!(&9, id),
                        _ => panic!("unexpected action"),
                    }
                }),
                // Broadcasts for other sessions must be ignored.
                TestStep::new(Input::Tmux(ControlNotification::SessionWindowChanged {
                    session_id: 2,
                    window_id: 4,
                }))
                .check(|_, actions| assert_eq!(0, actions.len())),
                // Active pane within a window is not a window change.
                TestStep::new(Input::Tmux(ControlNotification::WindowPaneChanged {
                    window_id: 9,
                    pane_id: 1,
                }))
                .check(|_, actions| assert_eq!(0, actions.len())),
                TestStep::new(Input::Tmux(ControlNotification::Exit)).tags(&[ActionTag::Exit]),
            ],
        );
    }

    #[test]
    fn window_close_queues_list_windows() {
        let mut viewer = Viewer::new();

        test_viewer(
            &mut viewer,
            vec![
                TestStep::new(Input::Tmux(block(""))),
                TestStep::new(Input::Tmux(ControlNotification::SessionChanged {
                    id: 1,
                    name: "test".to_string(),
                }))
                .command("display-message")
                .check(|v, _| {
                    // tmux_version is in flight and list_windows is queued.
                    assert_eq!(2, v.command_queue.len());
                }),
                // Queue is not empty, so list-windows is queued but not sent.
                TestStep::new(Input::Tmux(ControlNotification::WindowClose { id: 3 })).check(
                    |v, actions| {
                        for action in actions {
                            assert!(!matches!(action, Action::Command(_)));
                        }
                        assert_eq!(3, v.command_queue.len());
                        let list_windows = v
                            .command_queue
                            .iter()
                            .filter(|cmd| **cmd == Command::ListWindows)
                            .count();
                        assert_eq!(2, list_windows);
                    },
                ),
                TestStep::new(Input::Tmux(ControlNotification::Exit)).tags(&[ActionTag::Exit]),
            ],
        );
    }

    #[test]
    fn list_windows_parse_failure_frees_earlier_windows() {
        let mut viewer = Viewer::new();

        test_viewer(
            &mut viewer,
            vec![
                TestStep::new(Input::Tmux(block(""))),
                TestStep::new(Input::Tmux(ControlNotification::SessionChanged {
                    id: 1,
                    name: "test".to_string(),
                }))
                .command("display-message"),
                TestStep::new(Input::Tmux(block("3.5a"))).command("list-windows"),
                // First line is a real window. The second is not, so parsing
                // stops after the first layout has been built.
                TestStep::new(Input::Tmux(block(
                    "$0 @0 83 44 b7dd,83x44,0,0,0\nnot a window",
                )))
                .tags(&[ActionTag::Exit]),
            ],
        );
    }

    #[test]
    fn window_add_queues_list_windows_when_queue_not_empty() {
        let mut viewer = Viewer::new();

        test_viewer(
            &mut viewer,
            vec![
                TestStep::new(Input::Tmux(block(""))),
                TestStep::new(Input::Tmux(ControlNotification::SessionChanged {
                    id: 1,
                    name: "test".to_string(),
                }))
                .command("display-message"),
                TestStep::new(Input::Tmux(block("3.5a"))).command("list-windows"),
                TestStep::new(Input::Tmux(block("$0 @0 83 44 b7dd,83x44,0,0,0")))
                    .tags(&[ActionTag::Windows, ActionTag::Command])
                    .check(|v, _| assert!(!v.command_queue.is_empty())),
                // Do not complete capture-pane commands.
                TestStep::new(Input::Tmux(ControlNotification::WindowAdd { id: 1 })).check(
                    |v, actions| {
                        for action in actions {
                            assert!(!matches!(action, Action::Command(_)));
                        }
                        assert!(!v.command_queue.is_empty());
                    },
                ),
                TestStep::new(Input::Tmux(ControlNotification::Exit)).tags(&[ActionTag::Exit]),
            ],
        );
    }

    #[test]
    fn two_pane_flow_with_pane_state() {
        let mut viewer = Viewer::new();

        test_viewer(
            &mut viewer,
            vec![
                TestStep::new(Input::Tmux(block(""))),
                TestStep::new(Input::Tmux(ControlNotification::SessionChanged {
                    id: 0,
                    name: "0".to_string(),
                }))
                .command("display-message")
                .check(|v, _| assert_eq!(0, v.session_id)),
                TestStep::new(Input::Tmux(block("3.5a")))
                .command("list-windows"),
                TestStep::new(Input::Tmux(block("$0 @0 165 79 ca97,165x79,0,0[165x40,0,0,0,165x38,0,41,4]")))
                .tags(&[ActionTag::Windows, ActionTag::Command])
                .check(|v, _| {
                    assert_eq!(1, v.windows.len());
                    let window = &v.windows[0];
                    assert_eq!(0, window.id);
                    assert_eq!(165, window.width);
                    assert_eq!(79, window.height);
                    assert_eq!(2, v.panes.len());
                    assert!(v.panes.contains_key(&0));
                    assert!(v.panes.contains_key(&4));
                }),
                // capture-pane pane 0 primary history.
                TestStep::new(Input::Tmux(block("prompt %\nprompt %"))),
                // capture-pane pane 0 primary visible.
                TestStep::new(Input::Tmux(block("prompt %")))
                .check(|v, _| {
                    let pane = v.panes.get_mut(&0).expect("pane 0");
                    let screen = pane.terminal.screens.active_mut();
                    let history = screen.dump_string_all(Tag::History, false);
                    assert!(history.matches("prompt %").count() >= 2);
                    assert_eq!(
                        "prompt %",
                        screen.dump_string_all(Tag::Active, false)
                    );
                }),
                // capture-pane pane 0 alternate history/visible (empty).
                TestStep::new(Input::Tmux(block(""))),
                TestStep::new(Input::Tmux(block(""))),
                // capture-pane pane 4 primary history.
                TestStep::new(Input::Tmux(block("prompt %"))),
                // capture-pane pane 4 primary visible.
                TestStep::new(Input::Tmux(block("prompt %")))
                .check(|v, _| {
                    let pane = v.panes.get_mut(&4).expect("pane 4");
                    let screen = pane.terminal.screens.active_mut();
                    assert_eq!(
                        "prompt %",
                        screen.dump_string_all(Tag::History, false)
                    );
                    assert!(
                        screen
                            .dump_string_all(Tag::Active, false)
                            .starts_with("prompt %")
                    );
                }),
                // capture-pane pane 4 alternate history/visible (empty).
                TestStep::new(Input::Tmux(block(""))),
                TestStep::new(Input::Tmux(block(""))),
                // list-panes output with terminal state.
                TestStep::new(Input::Tmux(block("%0;42;0;1;;;;0;4294967295;4294967295;0;1;0;0;0;0;1;0;0;1;;;0;39;8,16,24,32,40,48,56,64,72,80,88,96,104,112,120,128,136,144,152,160\n%4;10;5;1;;;;0;4294967295;4294967295;0;1;0;0;0;0;0;0;0;0;;;0;37;8,16,24,32,40,48,56,64,72,80,88,96,104,112,120,128,136,144,152,160")))
                .check(|v, _| {
                    // Pane 0: cursor at (42, 0), visible, wraparound on.
                    {
                        let pane = v.panes.get(&0).expect("pane 0");
                        let t = &pane.terminal;
                        let screen =
                            t.screens.get(Key::Primary).expect("primary screen");
                        assert_eq!(42, screen.cursor.x);
                        assert_eq!(0, screen.cursor.y);
                        assert!(t.modes.get(Mode::CursorVisible));
                        assert!(t.modes.get(Mode::Wraparound));
                        assert!(!t.modes.get(Mode::Insert));
                        assert!(!t.modes.get(Mode::Origin));
                        assert!(!t.modes.get(Mode::KeypadKeys));
                        assert!(!t.modes.get(Mode::CursorKeys));
                        assert!(t.modes.get(Mode::MouseEventButton));
                        assert!(!t.modes.get(Mode::MouseEventNormal));
                        assert!(t.modes.get(Mode::MouseFormatSgr));
                    }
                    // Pane 4: cursor at (10, 5).
                    {
                        let pane = v.panes.get(&4).expect("pane 4");
                        let t = &pane.terminal;
                        let screen =
                            t.screens.get(Key::Primary).expect("primary screen");
                        assert_eq!(10, screen.cursor.x);
                        assert_eq!(5, screen.cursor.y);
                        assert!(t.modes.get(Mode::CursorVisible));
                        assert!(t.modes.get(Mode::Wraparound));
                        assert!(!t.modes.get(Mode::Insert));
                        assert!(!t.modes.get(Mode::Origin));
                        assert!(!t.modes.get(Mode::KeypadKeys));
                        assert!(!t.modes.get(Mode::CursorKeys));
                    }
                }),
                TestStep::new(Input::Tmux(ControlNotification::Exit))
                    .tags(&[ActionTag::Exit]),
            ],
        );
    }

    #[test]
    fn tmux_output_state_unsplit_csi() {
        let mut viewer = Viewer::new();
        let terminal = terminal(80, 24);
        viewer.panes.insert(42, Pane::new(terminal));

        viewer
            .received_output(42, b"\x1b[32mX")
            .expect("received output");

        let pane = viewer.panes.get_mut(&42).expect("pane 42");
        let screen = pane.terminal.screens.active_mut();
        assert_eq!("X", screen.dump_string_all(Tag::Active, false));
    }

    #[test]
    fn tmux_output_state_split_csi() {
        let mut viewer = Viewer::new();
        let terminal = terminal(80, 24);
        viewer.panes.insert(42, Pane::new(terminal));

        viewer
            .received_output(42, b"\x1b[32")
            .expect("received output");
        viewer.received_output(42, b"mX").expect("received output");

        let pane = viewer.panes.get_mut(&42).expect("pane 42");
        let screen = pane.terminal.screens.active_mut();
        assert_eq!("X", screen.dump_string_all(Tag::Active, false));
    }

    #[test]
    fn pane_state_ignores_out_of_bounds_scroll_region() {
        let mut viewer = Viewer::new();

        test_viewer(
            &mut viewer,
            vec![
                TestStep::new(Input::Tmux(block(""))),
                TestStep::new(Input::Tmux(ControlNotification::SessionChanged {
                    id: 0,
                    name: "0".to_string(),
                }))
                .command("display-message"),
                TestStep::new(Input::Tmux(block("3.5a"))).command("list-windows"),
                TestStep::new(Input::Tmux(block("$0 @0 80 24 b25d,80x24,0,0,0")))
                    .tags(&[ActionTag::Windows, ActionTag::Command]),
                TestStep::new(Input::Tmux(block(""))),
                TestStep::new(Input::Tmux(block(""))),
                TestStep::new(Input::Tmux(block(""))),
                TestStep::new(Input::Tmux(block(""))),
                // list-panes with a scroll region bottom past the screen.
                TestStep::new(Input::Tmux(block(
                    "%0;0;5;1;;;0;0;4294967295;4294967295;0;1;0;0;0;0;0;0;0;0;0;0;0;60000;",
                )))
                .check(|v, _| {
                    let pane = v.panes.get(&0).expect("pane 0");
                    let t = &pane.terminal;
                    // The line parsed and was applied.
                    assert_eq!(5, t.screens.active().cursor.y);
                    assert_eq!(0, t.scrolling_region.top);
                    assert_eq!(t.rows - 1, t.scrolling_region.bottom);
                }),
                // Vertical tabs act as linefeeds and must scroll within the
                // screen.
                TestStep::new(Input::Tmux(ControlNotification::Output {
                    pane_id: 0,
                    data: vec![0x0b; 30],
                }))
                .check(|v, _| {
                    let pane = v.panes.get(&0).expect("pane 0");
                    let t = &pane.terminal;
                    assert_eq!(t.rows - 1, t.screens.active().cursor.y);
                }),
            ],
        );
    }

    #[test]
    fn tmux_raw_startup_selects_primary_screen() {
        test_raw_startup_screen(false);
    }

    #[test]
    fn tmux_raw_startup_selects_alternate_screen() {
        test_raw_startup_screen(true);
    }

    fn test_raw_startup_screen(alternate_on: bool) {
        let mut parser = super::super::control::ControlParser::new();
        let mut viewer = Viewer::new();

        let mut input = String::new();
        // Initial connection.
        input.push_str("%begin 1 1 0\n");
        input.push_str("%end 1 1 0\n");
        input.push_str("%session-changed $42 main\n");

        // Tmux version response.
        input.push_str("%begin 2 2 0\n");
        input.push_str("3.5a\n");
        input.push_str("%end 2 2 0\n");

        // Window and pane layout.
        input.push_str("%begin 3 3 0\n");
        input.push_str("$42 @0 80 24 d962,80x24,0,0,42\n");
        input.push_str("%end 3 3 0\n");

        // Primary screen history.
        input.push_str("%begin 4 4 0\n");
        input.push_str("%end 4 4 0\n");

        // Primary screen visible contents.
        input.push_str("%begin 5 5 0\n");
        input.push_str("%end 5 5 0\n");

        // Alternate screen history.
        input.push_str("%begin 6 6 0\n");
        input.push_str("%end 6 6 0\n");

        // Alternate screen visible contents.
        input.push_str("%begin 7 7 0\n");
        input.push_str("%end 7 7 0\n");

        // Cursor position and terminal modes.
        input.push_str("%begin 8 8 0\n");
        input.push_str("%42;0;0;1;block;default;0;");
        input.push_str(if alternate_on { "1;0;0;" } else { "0;0;0;" });
        input.push_str("0;1;0;0;0;");
        input.push_str("0;0;0;0;0;");
        input.push_str("0;0;0;23;8,16,24,32,40,48,56,64,72\n");
        input.push_str("%end 8 8 0\n");

        // Live output after initialization.
        input.push_str("%output %42 hello\n");

        let expected_commands: &[&str] = &[
            "display-message",
            "list-windows",
            "capture-pane -p -e -q -S - -E -1 -t %42\n",
            "capture-pane -p -e -q -t %42\n",
            "capture-pane -p -e -q -a -S - -E -1 -t %42\n",
            "capture-pane -p -e -q -a -t %42\n",
            "list-panes",
        ];

        let mut command_index = 0;
        for byte in input.bytes() {
            if let Some(notification) = parser.put(byte).expect("put") {
                for action in viewer.next(Input::Tmux(notification)) {
                    match action {
                        Action::Command(command) => {
                            assert!(command_index < expected_commands.len());
                            assert!(
                                command.starts_with(expected_commands[command_index]),
                                "command {} = {command:?}",
                                command_index
                            );
                            command_index += 1;
                        }
                        Action::Windows(_) | Action::ActiveWindow(_) => {}
                        Action::Exit => panic!("unexpected viewer exit"),
                    }
                }
            }
        }

        assert_eq!(expected_commands.len(), command_index);
        assert_eq!(42, viewer.session_id);
        assert_eq!("3.5a", viewer.tmux_version);
        assert_eq!(1, viewer.windows.len());
        assert_eq!(1, viewer.panes.len());
        assert!(viewer.panes.contains_key(&42));
        assert!(viewer.command_queue.is_empty());

        let pane = viewer.panes.get_mut(&42).expect("pane 42");
        let expected_key = if alternate_on {
            Key::Alternate
        } else {
            Key::Primary
        };
        assert_eq!(expected_key, pane.terminal.screens.active_key());

        let screen = pane.terminal.screens.active_mut();
        assert_eq!("hello", screen.dump_string_all(Tag::Active, false));

        let other_key = if alternate_on {
            Key::Primary
        } else {
            Key::Alternate
        };
        let other_screen = pane
            .terminal
            .screens
            .get_mut(other_key)
            .expect("other screen");
        assert_eq!("", other_screen.dump_string_all(Tag::Active, false));
    }
}
