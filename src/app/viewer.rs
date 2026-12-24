//! Window-local image inspection. Only the pointer lookup depends on Kitty.
use super::*;
use crate::renderer::animation::{Timeline, Tween};
use crate::renderer::{ViewerImage, ViewerTile};
use crate::terminal::kitty::graphics_storage::next_generation;
use crate::terminal::render::{ImagePixels, RenderState};
use crate::terminal::terminal::{Options, Terminal};
use winit::event::MouseButton;
use winit::keyboard::NamedKey;
mod export;
mod levels;
mod load;
use export::Export;
use levels::Level;
pub(super) use load::Loader;

struct Zoom {
    timeline: Timeline,
    scale: Tween<1>,
    anchor: PhysicalPosition<f64>,
}

pub(super) struct Viewer {
    pixels: Level,
    previews: Vec<Level>,
    clip: SurfaceRect,
    zoom: Option<f32>,
    motion: Option<Zoom>,
    pan: [f32; 2],
    dragging: bool,
    click: Option<(Instant, PhysicalPosition<f64>)>,
    footer: RenderState,
    label: String,
    revision: u64,
    export: Option<std::thread::JoinHandle<()>>,
}

impl Viewer {
    fn new(pixels: Level, previews: Vec<Level>) -> Self {
        Self {
            previews,
            pixels,
            clip: SurfaceRect::default(),
            zoom: None,
            motion: None,
            pan: [0.; 2],
            dragging: false,
            click: None,
            footer: RenderState::new(),
            label: String::new(),
            revision: 0,
            export: None,
        }
    }

    pub(super) fn cursor(&self) -> CursorIcon {
        if self.dragging {
            CursorIcon::Grabbing
        } else {
            CursorIcon::Grab
        }
    }

    fn scale(&self) -> f32 {
        self.zoom.unwrap_or_else(|| {
            (self.clip.width.max(1) as f32 / self.pixels.width as f32)
                .min(self.clip.height.max(1) as f32 / self.pixels.height as f32)
        })
    }

    fn viewport(&self) -> [f32; 2] {
        [self.clip.width as f32, self.clip.height as f32]
    }

    fn extent(&self) -> [f32; 2] {
        // Even a single-row panorama must cover a pixel when fitted.
        [self.pixels.width as f32, self.pixels.height as f32].map(|v| (v * self.scale()).max(1.))
    }

    fn constrain(&mut self) {
        let size = self.extent();
        for (i, span) in self.viewport().into_iter().enumerate() {
            let bound = ((size[i] - span) * 0.5).max(0.);
            self.pan[i] = self.pan[i].clamp(-bound, bound);
        }
    }

    fn wheel(
        &mut self,
        lines: f32,
        anchor: PhysicalPosition<f64>,
        now: Instant,
        duration: Duration,
    ) {
        let target = self
            .motion
            .as_ref()
            .map_or(self.scale(), |m| m.scale.sample(1.)[0] as f32);
        let target = (target * 1.15_f32.powf(lines)).clamp(0.000001, 65536.);
        self.motion = Timeline::new(now, duration).map(|timeline| Zoom {
            timeline,
            anchor,
            scale: Tween::new([self.scale().into()], [target.into()]),
        });
        if self.motion.is_none() {
            self.zoom_at(target, anchor);
        }
    }

    pub(super) fn advance(&mut self, now: Instant, interval: Duration) -> Option<Instant> {
        let motion = self.motion.as_ref()?;
        let [scale] = motion.scale.sample(motion.timeline.progress(now));
        let next = motion.timeline.next_frame(now, interval);
        self.zoom_at(scale as f32, motion.anchor);
        if next.is_none() {
            self.motion = None;
        }
        next
    }

    fn zoom_at(&mut self, scale: f32, point: PhysicalPosition<f64>) {
        let before = self.scale();
        self.zoom = Some(scale);
        let ratio = self.scale() / before;
        let viewport = self.viewport();
        for (i, p) in [point.x, point.y].into_iter().enumerate() {
            let offset = p as f32 - viewport[i] * 0.5;
            self.pan[i] += (offset - self.pan[i]) * (1. - ratio);
        }
        self.constrain();
    }

    fn press(&mut self, point: PhysicalPosition<f64>, interval: Duration) {
        self.motion = None;
        let now = Instant::now();
        if self.click.take().is_some_and(|(at, pos)| {
            now.duration_since(at) <= interval && (pos.x - point.x).hypot(pos.y - point.y) <= 5.
        }) {
            self.zoom = (self.zoom != Some(1.)).then_some(1.);
            self.pan = [0.; 2];
        } else {
            self.click = Some((now, point));
            self.dragging = true;
        }
    }

    fn export(&mut self, action: Export) {
        if self.export.as_ref().is_some_and(|job| !job.is_finished()) {
            return;
        }
        let pixels = self.pixels.clone();
        self.export = std::thread::Builder::new()
            .name("image-export".into())
            .spawn(move || {
                if let Err(err) = action.run(pixels) {
                    eprintln!("teal: image export failed: {err:#}");
                }
            })
            .inspect_err(|err| eprintln!("teal: could not start image export: {err}"))
            .ok();
    }

    fn update_footer(&mut self) {
        let label = format!(
            "{} × {}   {:.1}%",
            self.pixels.width,
            self.pixels.height,
            self.scale() * 100.
        );
        if self.label == label {
            return;
        }
        // Use the renderer's regular shaping and glyph cache for one line.
        let Ok(mut line) = Terminal::init(Options {
            cols: label.len() as u16 + 1,
            rows: 1,
            ..Default::default()
        }) else {
            return;
        };
        if line.print_string(label.as_bytes()).is_err() {
            return;
        }
        self.footer = RenderState::new();
        self.footer.update(&mut line);
        self.footer.cursor.visible = false;
        self.footer.colors.foreground = crate::terminal::color::RGB {
            r: 220,
            g: 223,
            b: 230,
        };
        self.label = label;
        self.revision = next_generation();
    }

    pub(super) fn frame(&mut self, size: PhysicalSize<u32>) -> PaneFrame<'_> {
        let rect = SurfaceRect {
            width: size.width,
            height: size.height,
            ..Default::default()
        };
        self.clip = rect;
        self.constrain();
        self.update_footer();
        let [w, h] = self.extent();
        let [vw, vh] = self.viewport();
        let dst = [
            ((vw - w) * 0.5 + self.pan[0]).round(),
            ((vh - h) * 0.5 + self.pan[1]).round(),
            w,
            h,
        ];
        let level = self
            .previews
            .iter()
            .rev()
            .find(|level| level.width as f32 >= w && level.height as f32 >= h)
            .unwrap_or(&self.pixels);
        PaneFrame {
            id: u64::MAX,
            viewport_generation: 0,
            state: &self.footer,
            viewer: Some(ViewerImage {
                tiles: &level.tiles,
                level_size: [level.width, level.height],
                dst,
                clip: self.clip,
            }),
            generation: self.revision,
            rect,
            layout_size: [size.width, size.height],
            z_index: u64::MAX,
            floating: true,
            float_mix: 1.,
            floating_opacity: Some(0.35),
            backdrop_blur: 12.,
            corner_radius: 0.,
            shared: Insets::default(),
            border: [0.; 4],
            moving: false,
            opacity: 1.,
            font_size: None,
            font_scale: 1.,
            font_origin: None,
            scroll_offset: 0,
            focused: false,
        }
    }
}

impl App {
    pub(super) fn image_pointer(&self) -> Option<(u64, &ImagePixels)> {
        use crate::config::terminal::ImageClick;
        let mods = match self.config.terminal.image_click {
            ImageClick::Disabled => return None,
            ImageClick::Primary if cfg!(target_os = "macos") => ModifiersState::SUPER,
            ImageClick::Primary | ImageClick::Ctrl => ModifiersState::CONTROL,
            ImageClick::Super => ModifiersState::SUPER,
            ImageClick::CtrlShift => ModifiersState::CONTROL | ModifiersState::SHIFT,
        };
        if !self.modifiers.contains(mods)
            || !(mods | ModifiersState::SHIFT).contains(self.modifiers)
            || !self.pressed_buttons.is_empty()
            || self.viewer.is_some()
        {
            return None;
        }
        let (id, point, cell) = self.grid_pointer()?;
        let session = self.workspace.as_ref()?.session(id)?;
        if self.mouse_reporting_for(session) {
            return None;
        }
        session.render_state().image_at(point, cell)
    }

    pub(super) fn open_image(&mut self) -> bool {
        let Some((generation, pixels)) = self.image_pointer() else {
            return false;
        };
        self.show_image(Viewer::new(
            Level::inline(generation, pixels.clone()),
            Vec::new(),
        ));
        true
    }

    fn show_image(&mut self, mut view: Viewer) {
        self.viewer_loader.cancel();
        if let Some(window) = &self.window {
            let size = window.inner_size();
            view.clip.width = size.width;
            view.clip.height = size.height;
        }
        self.viewer = Some(view);
        self.hover_resize = false;
        self.image_hover = false;
        self.scroller.cancel();
        self.clear_link_hover();
        self.ime.reset();
        self.show_cursor_after_typing();
        self.sync_cursor();
        self.request_content_redraw();
    }

    fn close_viewer(&mut self) {
        self.viewer_loader.cancel();
        self.viewer = None;
        self.update_resize_cursor(self.mouse_position);
        self.refresh_link_hover();
        self.sync_cursor();
    }

    pub(super) fn viewer_event(&mut self, event: &WindowEvent) -> bool {
        if self.viewer.is_none()
            && self.viewer_loader.loading()
            && let WindowEvent::KeyboardInput {
                event,
                is_synthetic: false,
                ..
            } = event
            && event.logical_key == NamedKey::Escape
            && event.state.is_pressed()
            && !event.repeat
        {
            self.consumed_keys.insert(event.physical_key, true);
            self.viewer_loader.cancel();
            return true;
        }
        let Some(view) = self.viewer.as_mut() else {
            return false;
        };
        match event {
            WindowEvent::Focused(false) => {
                view.dragging = false;
                view.click = None;
                return false;
            }
            WindowEvent::ModifiersChanged(mods) => {
                self.modifiers = mods.state();
                return true;
            }
            WindowEvent::CursorMoved { position, .. } => {
                let last = std::mem::replace(&mut self.mouse_position, *position);
                if !view.dragging {
                    return true;
                }
                if view.click.is_some_and(|(_, start)| {
                    (start.x - position.x).hypot(start.y - position.y) > 5.
                }) {
                    view.click = None;
                }
                view.pan[0] += (position.x - last.x) as f32;
                view.pan[1] += (position.y - last.y) as f32;
                view.constrain();
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let lines = match delta {
                    MouseScrollDelta::LineDelta(_, y) => *y,
                    MouseScrollDelta::PixelDelta(p) => p.y as f32 / 80.,
                };
                if lines == 0. {
                    return true;
                }
                let duration = if matches!(delta, MouseScrollDelta::LineDelta(..))
                    && !view.dragging
                    && !crate::renderer::os_reduced_motion()
                {
                    workspace::motion::zoom_duration(&self.config.window)
                } else {
                    Duration::ZERO
                };
                view.wheel(lines, self.mouse_position, Instant::now(), duration);
            }
            WindowEvent::MouseInput {
                button: MouseButton::Left,
                state,
                ..
            } => {
                if state.is_pressed() {
                    let ms = self.config.terminal.click_repeat_interval;
                    view.press(
                        self.mouse_position,
                        Duration::from_millis(u64::from(if ms == 0 {
                            selection_click_interval()
                        } else {
                            ms
                        })),
                    );
                } else {
                    view.dragging = false;
                }
            }
            WindowEvent::KeyboardInput {
                event,
                is_synthetic,
                ..
            } => {
                if *is_synthetic {
                    return true;
                }
                if !event.state.is_pressed() {
                    // A modifier pressed before opening still belongs to the PTY.
                    return self.consumed_keys.remove(&event.physical_key).is_some();
                }
                if event.repeat {
                    return true;
                }
                self.consumed_keys.insert(event.physical_key, true);
                if event.logical_key == NamedKey::Escape {
                    self.close_viewer();
                } else if self.modifiers == ModifiersState::CONTROL
                    && let Some(key) = event.logical_key.to_text()
                {
                    if key.eq_ignore_ascii_case("c") {
                        view.export(Export::Copy);
                    } else if key.eq_ignore_ascii_case("s") {
                        view.export(Export::Save);
                    }
                }
            }
            WindowEvent::MouseInput { .. }
            | WindowEvent::Ime(_)
            | WindowEvent::DroppedFile(_)
            | WindowEvent::HoveredFile(_)
            | WindowEvent::Touch(_)
            | WindowEvent::PinchGesture { .. } => return true,
            _ => return false,
        }
        self.sync_cursor();
        self.request_content_redraw();
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::kitty::graphics_command::Format;

    fn viewer() -> Viewer {
        Viewer::new(
            Level::inline(
                7,
                ImagePixels {
                    width: 400,
                    height: 200,
                    format: Format::Gray,
                    data: vec![0; 80000].into(),
                },
            ),
            Vec::new(),
        )
    }

    #[test]
    fn fit_tracks_window_but_actual_size_survives_resize() {
        let mut view = viewer();
        let frame = view.frame(PhysicalSize::new(200, 240));
        assert_eq!(frame.viewer.unwrap().dst, [0., 70., 200., 100.]);
        assert_eq!(view.label, "400 × 200   50.0%");
        let point = PhysicalPosition::new(100., 100.);
        for _ in 0..2 {
            view.press(point, Duration::from_secs(1));
        }
        let frame = view.frame(PhysicalSize::new(500, 340));
        assert_eq!(frame.viewer.unwrap().dst, [50., 70., 400., 200.]);
        assert_eq!(frame.viewer.unwrap().clip, frame.rect);
    }

    #[test]
    fn only_visible_tiles_are_uploaded_and_drawn() {
        let mut view = viewer();
        view.pixels.tiles[0].pixels.width = 200;
        view.pixels.tiles[0].core.width = 200;
        view.pixels.tiles.push(ViewerTile {
            core: SurfaceRect {
                x: 200,
                y: 0,
                width: 200,
                height: 200,
            },
            generation: 8,
            origin: [200, 0],
            pixels: view.pixels.tiles[0].pixels.clone(),
        });
        view.zoom = Some(1.);
        view.pan = [-100., 0.];
        let frame = view.frame(PhysicalSize::new(200, 200));
        assert_eq!(
            frame.image_sources().map(|(id, _)| id).collect::<Vec<_>>(),
            [8]
        );
        let (_, dst, _) = frame.viewer.unwrap().visible().next().unwrap();
        assert_eq!(dst, [0., 0., 200., 200.]);
    }

    #[test]
    fn viewer_blurs_only_the_backdrop_even_for_opaque_windows() {
        let mut view = viewer();
        let frame = view.frame(PhysicalSize::new(800, 600));
        assert!(frame.is_composited(1.));
        assert_eq!(
            frame.blur(1.),
            crate::renderer::effects::BackdropBlur::new(12.)
        );
        assert_eq!(frame.opacity, 1.);
    }

    #[test]
    fn zoom_preserves_pointer_and_pan_stops_at_edges() {
        let mut view = viewer();
        let size = PhysicalSize::new(200, 100);
        assert_eq!(view.frame(size).viewer.unwrap().dst, [0., 0., 200., 100.]);
        view.zoom_at(1., PhysicalPosition::new(50., 25.));
        assert_eq!(
            view.frame(size).viewer.unwrap().dst,
            [-50., -25., 400., 200.]
        );
        view.pan = [-999., 999.];
        assert_eq!(
            view.frame(size).viewer.unwrap().dst,
            [-200., 0., 400., 200.]
        );
        view.zoom_at(0.25, PhysicalPosition::new(50., 25.));
        assert_eq!(view.pan, [0.; 2]);
    }

    #[test]
    fn wheel_accumulates_steps_and_stops_scheduling_at_target() {
        let mut view = viewer();
        view.frame(PhysicalSize::new(400, 240));
        let now = Instant::now();
        let interval = Duration::from_millis(16);
        for _ in 0..2 {
            view.wheel(1., PhysicalPosition::new(100., 50.), now, interval * 2);
        }
        assert_eq!(view.advance(now, interval), Some(now + interval));
        view.advance(now + interval, interval);
        assert!(view.scale() > 1. && view.scale() < 1.15 * 1.15);
        assert_eq!(view.advance(now + interval * 2, interval), None);
        assert_eq!(view.scale(), 1.15 * 1.15);
        assert!(view.motion.is_none());
    }
}
