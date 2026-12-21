//! winit does not expose the seat's button serial. A second pointer on
//! the same display observes it without intercepting winit's input events.
use super::*;
use raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::sync::Arc;
use std::time::{Duration, Instant};
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum,
    backend::{Backend, ObjectId},
    delegate_noop, event_created_child,
    globals::{GlobalListContents, registry_queue_init},
    protocol::{
        wl_data_device,
        wl_data_device_manager::{self, DndAction},
        wl_data_offer, wl_data_source, wl_pointer, wl_registry, wl_seat,
        wl_surface::WlSurface,
    },
};

pub(super) struct Desktop {
    queue: EventQueue<State>,
    state: State,
    seat: wl_seat::WlSeat,
    manager: wl_data_device_manager::WlDataDeviceManager,
    surface: WlSurface,
}

#[derive(Default)]
struct State {
    pointer: Option<wl_pointer::WlPointer>,
    serial: Option<u32>,
    payload: Vec<(String, Arc<[u8]>)>,
    selected: usize,
    action: Operation,
    done: bool,
}

impl Desktop {
    pub fn connect(window: &winit::window::Window) -> Result<Option<Self>> {
        let RawWindowHandle::Wayland(surface) = window.window_handle()?.as_raw() else {
            return Ok(None);
        };
        let RawDisplayHandle::Wayland(display) = window.display_handle()?.as_raw() else {
            return Ok(None);
        };
        // SAFETY: App drops this backend before its winit window and display.
        // Both pointers come from the same live Wayland window.
        let (backend, id) = unsafe {
            (
                Backend::from_foreign_display(display.display.as_ptr().cast()),
                ObjectId::from_ptr(WlSurface::interface(), surface.surface.as_ptr().cast())?,
            )
        };
        let conn = Connection::from_backend(backend);
        let surface = WlSurface::from_id(&conn, id)?;
        let (globals, mut queue) = registry_queue_init::<State>(&conn)?;
        let qh = queue.handle();
        let seat = globals.bind(&qh, 5..=8, ())?;
        let manager = globals.bind(&qh, 3..=3, ())?;
        let mut state = State::default();
        queue.roundtrip(&mut state)?;
        Ok(Some(Self {
            queue,
            state,
            seat,
            manager,
            surface,
        }))
    }

    pub fn pump(&mut self) {
        let _ = self.queue.dispatch_pending(&mut self.state);
    }

    pub fn run(&mut self, offer: &Offer) -> Result<Outcome> {
        self.queue.roundtrip(&mut self.state)?;
        let serial = self.state.serial.take().context("drag released")?;
        let qh = self.queue.handle();
        let device = self.manager.get_data_device(&self.seat, &qh, ());
        let source = self.manager.create_data_source(&qh, ());
        self.state.selected = 0;
        self.state.done = false;
        self.state.action = Operation::None;
        for item in &offer.items {
            let name = String::from_utf8(item.mime.clone())?;
            source.offer(name.clone());
            self.state
                .payload
                .push((name, Arc::from(item.data.as_slice())));
        }
        source.set_actions(DndAction::from_bits_truncate(
            offer.operations.protocol_value().into(),
        ));
        device.start_drag(Some(&source), &self.surface, None, serial);
        let result = (|| {
            // A compositor may silently ignore a stale button serial. Avoid
            // waiting forever for a cancellation that will never arrive.
            let deadline = Instant::now() + Duration::from_secs(90);
            while !self.state.done {
                self.queue.dispatch_pending(&mut self.state)?;
                self.queue.flush()?;
                if self.state.done {
                    break;
                }
                let Some(guard) = self.queue.prepare_read() else {
                    continue;
                };
                let mut fd = libc::pollfd {
                    fd: guard.connection_fd().as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                let ms = deadline
                    .saturating_duration_since(Instant::now())
                    .as_millis();
                anyhow::ensure!(ms > 0, "Wayland drag timed out");
                // SAFETY: guard owns the borrowed display fd throughout poll.
                if unsafe { libc::poll(&mut fd, 1, ms as i32) } < 0 {
                    let err = std::io::Error::last_os_error();
                    if err.kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(err.into());
                }
                if fd.revents != 0 {
                    guard.read()?;
                }
            }
            Ok(Outcome::confirmed(self.state.action, self.state.selected))
        })();
        self.state.payload.clear();
        source.destroy();
        device.release();
        self.queue.flush()?;
        result
    }
}

impl Drop for Desktop {
    fn drop(&mut self) {
        if let Some(pointer) = self.state.pointer.take() {
            pointer.release();
        }
        self.seat.release();
        let _ = self.queue.flush();
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for State {
    fn event(
        state: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(caps),
        } = event
        {
            if caps.contains(wl_seat::Capability::Pointer) {
                state
                    .pointer
                    .get_or_insert_with(|| seat.get_pointer(qh, ()));
            } else if let Some(ptr) = state.pointer.take() {
                ptr.release();
                state.serial = None;
            }
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for State {
    fn event(
        state: &mut Self,
        _: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_pointer::Event::Button {
            serial,
            button: 0x110,
            state: WEnum::Value(button),
            ..
        } = event
        {
            state.serial = (button == wl_pointer::ButtonState::Pressed).then_some(serial);
        }
    }
}

impl Dispatch<wl_data_source::WlDataSource, ()> for State {
    fn event(
        state: &mut Self,
        _: &wl_data_source::WlDataSource,
        event: wl_data_source::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_data_source::Event::Send { mime_type, fd } => {
                if let Some(index) = state
                    .payload
                    .iter()
                    .position(|(name, _)| *name == mime_type)
                {
                    state.selected = index;
                    let bytes = state.payload[index].1.clone();
                    // The receiver may not start reading until the next event.
                    let _ = std::thread::Builder::new()
                        .name("teal-wayland-drag".into())
                        .spawn(move || {
                            let _ = std::fs::File::from(fd).write_all(&bytes);
                        });
                }
            }
            wl_data_source::Event::Action {
                dnd_action: WEnum::Value(action),
            } => {
                state.action = Operation::from_protocol(action.bits());
            }
            wl_data_source::Event::DndFinished => state.done = true,
            wl_data_source::Event::Cancelled => {
                state.action = Operation::None;
                state.done = true;
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_data_device::WlDataDevice, ()> for State {
    event_created_child!(State, wl_data_device::WlDataDevice, [
        wl_data_device::EVT_DATA_OFFER_OPCODE => (wl_data_offer::WlDataOffer, ())
    ]);
    fn event(
        _: &mut Self,
        _: &wl_data_device::WlDataDevice,
        event: wl_data_device::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_data_device::Event::DataOffer { id } = event {
            id.destroy();
        }
    }
}

delegate_noop!(State: ignore wl_data_offer::WlDataOffer);
delegate_noop!(State: ignore wl_data_device_manager::WlDataDeviceManager);

#[test]
#[ignore = "requires a live Wayland compositor"]
fn binds_the_winit_surface_and_seat() -> Result<()> {
    use winit::platform::wayland::EventLoopBuilderExtWayland;
    let event_loop = winit::event_loop::EventLoop::builder()
        .with_wayland()
        .with_any_thread(true)
        .build()?;
    #[allow(deprecated)]
    let window = event_loop
        .create_window(winit::window::Window::default_attributes().with_visible(false))?;
    let mut desktop = Desktop::connect(&window)?.unwrap();
    desktop.pump();
    assert!(desktop.surface.is_alive());
    assert!(desktop.state.pointer.is_some());
    Ok(())
}
