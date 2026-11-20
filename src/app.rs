//! Cross-platform application host.
//!
//! The window and event loop come from `winit`; the drawable surface is
//! provided by a platform renderer backend. The terminal session owns the
//! terminal, VT stream, render state, and PTY. PTY output arrives as a user
//! event and is drained on the event-loop thread.

use std::sync::Arc;

use anyhow::{Context, Result};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalPosition};
use winit::event::{ElementState, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::ModifiersState;
use winit::window::{Window, WindowId};

use crate::input::mouse;
use crate::input::{key_encode, mouse_encode, winit_bridge};
use crate::renderer::Renderer;
use crate::session::{Session, SessionEvent};
use crate::terminal::focus;
use crate::terminal::modes::Mode;
use crate::terminal::point::Coordinate;

const INITIAL_WIDTH: f64 = 960.0;
const INITIAL_HEIGHT: f64 = 600.0;

/// Run the application event loop.
pub fn run() -> Result<()> {
    let event_loop = EventLoop::<SessionEvent>::with_user_event()
        .build()
        .context("failed to create the event loop")?;
    event_loop.set_control_flow(ControlFlow::Wait);

    let proxy = event_loop.create_proxy();
    let mut app = App::new(proxy);
    event_loop
        .run_app(&mut app)
        .context("event loop terminated with an error")?;
    Ok(())
}

struct App {
    window: Option<Arc<Window>>,
    renderer: Option<Renderer>,
    session: Option<Session>,
    proxy: winit::event_loop::EventLoopProxy<SessionEvent>,
    modifiers: ModifiersState,
    mouse_position: PhysicalPosition<f64>,
    /// Buttons currently held, in press order.
    pressed_buttons: Vec<mouse::Button>,
    /// Last cell reported to the PTY, for motion de-duplication.
    last_mouse_cell: Option<Coordinate>,
}

impl App {
    fn new(proxy: winit::event_loop::EventLoopProxy<SessionEvent>) -> Self {
        Self {
            window: None,
            renderer: None,
            session: None,
            proxy,
            modifiers: ModifiersState::empty(),
            mouse_position: PhysicalPosition::new(0.0, 0.0),
            pressed_buttons: Vec::new(),
            last_mouse_cell: None,
        }
    }

    /// Encode one mouse event and write it to the PTY.
    fn write_mouse(&mut self, action: mouse::Action, button: Option<mouse::Button>) {
        let (Some(session), Some(window), Some(renderer)) = (
            self.session.as_mut(),
            self.window.as_ref(),
            self.renderer.as_ref(),
        ) else {
            return;
        };
        let size = window.inner_size();
        let (cell_width, cell_height) = session.cell_size();
        let padding = renderer.padding();
        let options = mouse_encode::Options {
            event: session.terminal().flags.mouse_event,
            format: session.terminal().flags.mouse_format,
            size: mouse_encode::Size {
                screen: mouse_encode::ScreenSize {
                    width: size.width,
                    height: size.height,
                },
                cell: mouse_encode::CellSize {
                    width: cell_width,
                    height: cell_height,
                },
                padding: mouse_encode::Padding {
                    top: padding,
                    right: padding,
                    bottom: padding,
                    left: padding,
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
                x: self.mouse_position.x as f32,
                y: self.mouse_position.y as f32,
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

    fn initialize(&self, event_loop: &ActiveEventLoop) -> Result<(Arc<Window>, Renderer, Session)> {
        let attributes = Window::default_attributes()
            .with_title("Mina")
            .with_inner_size(LogicalSize::new(INITIAL_WIDTH, INITIAL_HEIGHT));
        let window = Arc::new(
            event_loop
                .create_window(attributes)
                .context("failed to create the window")?,
        );
        let renderer = Renderer::new(&window)?;
        let size = window.inner_size();
        let (cols, rows) = renderer.grid_size(size.width, size.height);
        let (cell_width, cell_height) = renderer.cell_size();
        let session = Session::spawn(cols, rows, cell_width, cell_height, self.proxy.clone())?;
        Ok((window, renderer, session))
    }
}

impl ApplicationHandler<SessionEvent> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }

        match self.initialize(event_loop) {
            Ok((window, renderer, mut session)) => {
                session.drain();
                window.request_redraw();
                self.window = Some(window);
                self.renderer = Some(renderer);
                self.session = Some(session);
            }
            Err(err) => {
                eprintln!("mina: startup failed: {err:#}");
                event_loop.exit();
            }
        }
    }

    fn user_event(&mut self, _event_loop: &ActiveEventLoop, event: SessionEvent) {
        match event {
            SessionEvent::Wakeup => {
                if let Some(session) = self.session.as_mut() {
                    session.drain();
                }
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
            }
            SessionEvent::Closed => {
                if let Some(window) = &self.window {
                    window.set_title("Mina (process exited)");
                }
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
                let (cols, rows) = renderer.grid_size(size.width, size.height);
                if let Some(session) = self.session.as_mut()
                    && let Err(err) = session.resize(cols, rows)
                {
                    eprintln!("mina: terminal resize failed: {err:#}");
                }
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
            }
            WindowEvent::Focused(focused) => {
                let Some(session) = self.session.as_mut() else {
                    return;
                };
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
            WindowEvent::CursorMoved { position, .. } => {
                self.mouse_position = position;
                let button = self.pressed_buttons.first().copied();
                self.write_mouse(mouse::Action::Motion, button);
            }
            WindowEvent::MouseInput { state, button, .. } => {
                let Some(button) = winit_bridge::mouse_button_from_winit(button) else {
                    return;
                };
                match state {
                    ElementState::Pressed => {
                        if !self.pressed_buttons.contains(&button) {
                            self.pressed_buttons.push(button);
                        }
                    }
                    ElementState::Released => self.pressed_buttons.retain(|&b| b != button),
                }
                self.write_mouse(winit_bridge::mouse_action_from_winit(state), Some(button));
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let (vertical, horizontal) = winit_bridge::scroll_buttons(delta);
                for (button, count) in [vertical, horizontal].into_iter().flatten() {
                    for _ in 0..count {
                        self.write_mouse(mouse::Action::Press, Some(button));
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
                let Some(session) = self.session.as_mut() else {
                    return;
                };
                let options = key_encode::Options::from_terminal(session.terminal());
                let bytes = winit_bridge::encode_key(&event, self.modifiers, options);
                if bytes.is_empty() {
                    return;
                }
                if let Err(err) = session.write_input(&bytes) {
                    eprintln!("mina: key write failed: {err}");
                }
            }
            WindowEvent::RedrawRequested => {
                let (Some(renderer), Some(session)) =
                    (self.renderer.as_mut(), self.session.as_ref())
                else {
                    return;
                };
                if let Err(err) = renderer.render(session.render_state()) {
                    eprintln!("mina: render failed: {err:#}");
                }
            }
            _ => {}
        }
    }
}
