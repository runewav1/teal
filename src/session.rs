//! One terminal surface: terminal state, VT stream, render state, and PTY.
//!
//! The PTY reader runs on a dedicated thread and forwards byte chunks to the
//! event loop. The terminal, stream, and render state stay on the event-loop
//! thread, which keeps the raw-pointer handler invariant contained here.

use std::io::{self, Read, Write};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, anyhow};
use winit::event_loop::EventLoopProxy;

use crate::pty::{CommandBuilder, Pty, PtySize};
use crate::terminal::render::RenderState;
use crate::terminal::stream;
use crate::terminal::stream_terminal;
use crate::terminal::terminal::{
    CellSizePx, Options as TerminalOptions, Resize as TerminalResize, Terminal,
};

/// Event sent from the PTY reader thread to the application event loop.
#[derive(Debug, Clone)]
pub enum SessionEvent {
    /// New output is available in the session's channel.
    Wakeup,
    /// The PTY reader reached EOF.
    Closed,
    /// The PTY reader failed.
    Error(String),
}

type SharedWriter = Arc<Mutex<Box<dyn Write + Send>>>;

/// A terminal session and its child process.
pub struct Session {
    // The stream's handler holds a raw pointer to the terminal, so the stream
    // must be dropped first. Rust drops fields in declaration order.
    stream: stream_terminal::Stream,
    render_state: RenderState,
    terminal: Box<Terminal>,
    pty: Pty,
    writer: SharedWriter,
    output: Receiver<Vec<u8>>,
    cell_width: u32,
    cell_height: u32,
    cols: u16,
    rows: u16,
}

impl Session {
    /// Spawn the default shell in a PTY of the given grid dimensions.
    pub fn spawn(
        cols: u16,
        rows: u16,
        cell_width: u32,
        cell_height: u32,
        proxy: EventLoopProxy<SessionEvent>,
    ) -> Result<Self> {
        let cols = cols.max(1);
        let rows = rows.max(1);
        let cell_width = cell_width.max(1);
        let cell_height = cell_height.max(1);
        let pixel_width = u32::from(cols).saturating_mul(cell_width);
        let pixel_height = u32::from(rows).saturating_mul(cell_height);

        let mut terminal = Box::new(
            Terminal::init(TerminalOptions {
                cols,
                rows,
                ..Default::default()
            })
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

        let mut command = CommandBuilder::new_default_prog();
        command.env("TERM", "xterm-256color");
        command.env("COLORTERM", "truecolor");
        let mut pty = Pty::spawn(
            command,
            PtySize {
                rows,
                cols,
                pixel_width: u16::try_from(pixel_width).unwrap_or(u16::MAX),
                pixel_height: u16::try_from(pixel_height).unwrap_or(u16::MAX),
            },
        )
        .context("failed to spawn the shell in a PTY")?;

        let reader = pty.reader().context("failed to clone the PTY reader")?;
        let writer: SharedWriter = Arc::new(Mutex::new(
            pty.take_writer().context("failed to take the PTY writer")?,
        ));

        let mut handler = terminal.vt_handler();
        let effect_writer = Arc::clone(&writer);
        handler.set_write_pty_hook(move |data| {
            if let Ok(mut writer) = effect_writer.lock() {
                let _ = writer.write_all(data);
                let _ = writer.flush();
            }
        });
        let mut options = stream::Options::new(handler);
        options.allocator = true;
        let stream = stream_terminal::Stream::new(options);

        let mut render_state = RenderState::new();
        render_state.update(&mut terminal);

        let (tx, output) = mpsc::channel();
        std::thread::Builder::new()
            .name("mina-pty-reader".into())
            .spawn(move || read_pty(reader, tx, proxy))
            .context("failed to start the PTY reader thread")?;

        Ok(Self {
            stream,
            render_state,
            terminal,
            pty,
            writer,
            output,
            cell_width,
            cell_height,
            cols,
            rows,
        })
    }

    /// Drain all available PTY bytes and update the terminal/render state.
    pub fn drain(&mut self) -> bool {
        let mut changed = false;
        while let Ok(bytes) = self.output.try_recv() {
            self.stream.next_slice(&bytes);
            changed = true;
        }
        if changed {
            self.render_state.update(&mut self.terminal);
        }
        changed
    }

    /// Resize the terminal, render state, and PTY together.
    pub fn resize(&mut self, cols: u16, rows: u16) -> Result<()> {
        let cols = cols.max(1);
        let rows = rows.max(1);
        if (cols, rows) == (self.cols, self.rows) {
            return Ok(());
        }
        self.terminal
            .resize(TerminalResize {
                cols,
                rows,
                cell_size_px: Some(CellSizePx {
                    width: self.cell_width,
                    height: self.cell_height,
                }),
            })
            .map_err(|err| anyhow!("failed to resize the terminal: {err:?}"))?;
        self.pty
            .resize(PtySize {
                rows,
                cols,
                pixel_width: u16::try_from(u32::from(cols).saturating_mul(self.cell_width))
                    .unwrap_or(u16::MAX),
                pixel_height: u16::try_from(u32::from(rows).saturating_mul(self.cell_height))
                    .unwrap_or(u16::MAX),
            })
            .context("failed to resize the PTY")?;
        self.cols = cols;
        self.rows = rows;
        self.render_state.update(&mut self.terminal);
        Ok(())
    }

    /// Write user input or paste bytes to the child process.
    pub fn write_input(&mut self, data: &[u8]) -> io::Result<()> {
        let mut writer = self
            .writer
            .lock()
            .map_err(|_| io::Error::other("PTY writer lock poisoned"))?;
        writer.write_all(data)?;
        writer.flush()
    }

    /// The latest render handoff.
    pub fn render_state(&self) -> &RenderState {
        &self.render_state
    }

    /// The terminal state, for input option queries and titles.
    pub fn terminal(&self) -> &Terminal {
        &self.terminal
    }

    /// The PTY's cell size.
    pub fn cell_size(&self) -> (u32, u32) {
        (self.cell_width, self.cell_height)
    }

    /// The current grid size.
    pub fn grid_size(&self) -> (u16, u16) {
        (self.cols, self.rows)
    }

    /// Poll whether the child process has exited.
    pub fn try_wait(&mut self) -> io::Result<Option<crate::pty::ExitStatus>> {
        self.pty.try_wait()
    }
}

fn read_pty(
    mut reader: Box<dyn Read + Send>,
    output: mpsc::Sender<Vec<u8>>,
    proxy: EventLoopProxy<SessionEvent>,
) {
    let mut buffer = [0u8; 8192];
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => {
                if output.send(buffer[..count].to_vec()).is_err() {
                    break;
                }
                if proxy.send_event(SessionEvent::Wakeup).is_err() {
                    break;
                }
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => {
                let _ = proxy.send_event(SessionEvent::Error(err.to_string()));
                break;
            }
        }
    }
    let _ = proxy.send_event(SessionEvent::Closed);
}
