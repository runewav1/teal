//! Placeholder backend for platforms whose renderer has not been ported yet.
//!
//! Keeping this module compilable lets the host and terminal layers build on
//! Linux and macOS while their real backends are pending.

use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use winit::window::Window;

use crate::renderer::{
    BackdropOptions, CursorTrailOptions, GridFit, Insets, PaneFrame, RendererConfig, SurfaceRect,
    TabBarFrame,
};
use crate::terminal::render::RenderState;

pub struct Renderer;

pub(crate) fn os_reduced_motion() -> bool {
    false
}

impl Renderer {
    pub(crate) const SUPPORTS_PANE_SWAP: bool = false;

    pub fn new(_window: &Window) -> Result<Self> {
        bail!("teal: no renderer backend for this platform yet")
    }

    /// API parity with the Direct3D 12 backend. Backdrop options are accepted
    /// and ignored; there is no surface to composite yet.
    pub fn new_with(_window: &Window, _options: BackdropOptions) -> Result<Self> {
        bail!("teal: no renderer backend for this platform yet")
    }

    /// API parity with the Direct3D 12 backend.
    pub fn new_configured(
        _window: &Window,
        _options: BackdropOptions,
        _config: RendererConfig,
    ) -> Result<Self> {
        bail!("teal: no renderer backend for this platform yet")
    }

    pub(crate) fn new_configured_with_grid<T>(
        _window: &Window,
        _options: BackdropOptions,
        _config: RendererConfig,
        _start: impl FnOnce((u32, u32), Insets) -> Result<T>,
    ) -> Result<(Self, T)> {
        bail!("teal: no renderer backend for this platform yet")
    }

    pub fn cell_size(&self) -> (u32, u32) {
        (8, 16)
    }

    pub fn padding(&self) -> u32 {
        0
    }

    pub fn padding_insets(&self) -> Insets {
        Insets::default()
    }

    pub fn font_size(&self) -> f32 {
        16.0
    }

    pub fn set_font_size(&mut self, _size: f32) -> Result<()> {
        Ok(())
    }

    pub fn apply_config(&mut self, _config: RendererConfig) -> Result<()> {
        Ok(())
    }

    pub(crate) fn set_scale_factor(&mut self, _scale: f32) -> Result<bool> {
        Ok(false)
    }

    pub fn grid_size(&self, width: u32, height: u32) -> (u16, u16) {
        self.grid_size_in(SurfaceRect {
            x: 0,
            y: 0,
            width,
            height,
        })
    }

    pub fn grid_size_in(&self, rect: SurfaceRect) -> (u16, u16) {
        self.grid_size_with_cell(rect, (8, 16))
    }

    pub(crate) fn cell_size_for_font(&self, _size: f32) -> Result<(u32, u32)> {
        Ok(self.cell_size())
    }

    pub(crate) fn prepare_pane_font_change(&mut self) -> Result<()> {
        Ok(())
    }

    pub(crate) fn grid_size_with_cell(&self, rect: SurfaceRect, cell: (u32, u32)) -> (u16, u16) {
        self.grid_fit(rect, cell).grid_size()
    }

    pub(crate) fn grid_fit(&self, rect: SurfaceRect, cell: (u32, u32)) -> GridFit {
        GridFit {
            shared: Insets::default(),
            rect,
            padding: self.padding_insets(),
            balance: Default::default(),
            cell,
        }
    }

    pub fn resize(&mut self, _width: u32, _height: u32) -> Result<()> {
        bail!("teal: no renderer backend for this platform yet")
    }

    /// Backdrop support is optional; this backend has no surface at all.
    pub fn set_backdrop(&mut self, _options: BackdropOptions) -> Result<()> {
        Ok(())
    }

    pub(crate) fn update_backdrop_material(&mut self, _options: BackdropOptions) {}

    pub fn render(&mut self, _state: &RenderState) -> Result<()> {
        bail!("teal: no renderer backend for this platform yet")
    }

    pub fn render_frame(&mut self, _state: &RenderState, _generation: u64) -> Result<()> {
        bail!("teal: no renderer backend for this platform yet")
    }

    pub fn render_panes(
        &mut self,
        _panes: &[PaneFrame<'_>],
        _tab_bar: Option<&TabBarFrame>,
        _clear_rgb: [u8; 3],
    ) -> Result<()> {
        bail!("teal: no renderer backend for this platform yet")
    }

    /// Cursor trail options are accepted and ignored.
    pub fn set_cursor_trail(&mut self, _options: CursorTrailOptions) {}

    pub fn cursor_trail(&self) -> &CursorTrailOptions {
        const DISABLED: CursorTrailOptions = CursorTrailOptions {
            stationary: Duration::ZERO,
            decay: crate::renderer::cursor_trail::DEFAULT_CURSOR_TRAIL_DECAY,
            start_threshold: crate::renderer::cursor_trail::DEFAULT_CURSOR_TRAIL_START_THRESHOLD,
            color: None,
            terminal_hopping: false,
        };
        &DISABLED
    }

    pub fn reset_cursor_trail(&mut self) {}

    pub fn set_frame_interval(&mut self, _interval: Duration) {}

    /// API parity: the unsupported backend has no frame loop to instrument.
    pub fn record_drain(&mut self, _duration: Duration) {}

    pub(crate) fn record_snapshot(&mut self, _duration: Duration) {}

    pub fn frame_interval(&self) -> Duration {
        Duration::from_micros(16_667)
    }

    pub fn next_content_frame_at(&self) -> Instant {
        Instant::now()
    }

    pub fn next_frame_deadline(&self) -> Option<Instant> {
        None
    }
}
