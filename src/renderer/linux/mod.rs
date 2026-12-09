//! Linux renderer backend.
//!
//! Increment 1 is a smoke milestone: create a native Vulkan surface for the
//! winit window and present a solid background frame. Font metrics still come
//! from the shared font stack so PTY sizing and pane fitting behave like the
//! Windows backend, but no glyphs, images, cursor paint, or effects are drawn
//! yet.

mod vulkan;

use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use winit::window::Window;

use crate::font::{FontStack, GlyphCache};
use crate::renderer::{
    BackdropOptions, CursorTrailOptions, GridFit, Insets, PaneFrame, RendererConfig, SurfaceRect,
    TabBarFrame,
};
use crate::terminal::render::RenderState;

use vulkan::Vulkan;

/// Matches the Windows backend's fallback cadence until the monitor's refresh
/// rate is supplied through [`Renderer::set_frame_interval`].
const DEFAULT_FRAME_INTERVAL: Duration = Duration::from_micros(16_667);

pub struct Renderer {
    vk: Vulkan,
    config: RendererConfig,
    /// Padding in physical pixels, recomputed whenever the layout changes.
    padding: Insets,
    scale_factor: f32,
    /// Grid metrics for the configured font.
    default_cell: (u32, u32),
    glyph_cache: GlyphCache,
    cursor_trail: CursorTrailOptions,
    options: BackdropOptions,
    last_frame_at: Option<Instant>,
    frame_interval: Duration,
    width: u32,
    height: u32,
}

pub(crate) fn os_reduced_motion() -> bool {
    // TODO(increment 2+): read the desktop's reduced-motion preference.
    false
}

impl Renderer {
    // Pane swap animation needs real pane drawing, so it stays unavailable
    // until the text pipeline lands.
    pub(crate) const SUPPORTS_PANE_SWAP: bool = false;

    pub fn new(window: &Window) -> Result<Self> {
        Self::new_with(window, BackdropOptions::from_env())
    }

    /// Create the renderer with explicit backdrop options.
    pub fn new_with(window: &Window, options: BackdropOptions) -> Result<Self> {
        Self::new_configured(window, options, RendererConfig::default())
    }

    /// Create the renderer with backdrop and text/layout configuration.
    pub fn new_configured(
        window: &Window,
        options: BackdropOptions,
        config: RendererConfig,
    ) -> Result<Self> {
        Self::new_configured_with_grid(window, options, config, |_, _| Ok(()))
            .map(|(renderer, ())| renderer)
    }

    /// Give the host the configured grid metrics before allocating GPU
    /// resources, matching the Windows startup order.
    pub(crate) fn new_configured_with_grid<T>(
        window: &Window,
        options: BackdropOptions,
        config: RendererConfig,
        start: impl FnOnce((u32, u32), Insets) -> Result<T>,
    ) -> Result<(Self, T)> {
        let scale_factor = window.scale_factor() as f32;
        let glyph_cache = load_glyph_cache(&config, scale_factor)?;
        let metrics = glyph_cache.metrics();
        let default_cell = (metrics.cell_width.max(1), metrics.cell_height.max(1));
        let padding = config.padding.scaled(scale_factor);
        let startup = start(default_cell, padding)?;

        let options = options.normalized();
        // Composite alpha is fixed when the swapchain is created. Prefer a
        // translucent surface only when the initial configuration asks for
        // one; runtime toggles keep this choice for now (see `set_backdrop`).
        let translucent = options.enabled && options.opacity < 1.0;
        let vk = Vulkan::new(window, translucent)?;

        let size = window.inner_size();
        let renderer = Self {
            vk,
            cursor_trail: config.cursor_trail.with_env_overrides().normalized(),
            config,
            padding,
            scale_factor,
            default_cell,
            glyph_cache,
            options,
            last_frame_at: None,
            frame_interval: DEFAULT_FRAME_INTERVAL,
            width: size.width.max(1),
            height: size.height.max(1),
        };
        Ok((renderer, startup))
    }

    /// Cell dimensions in physical pixels.
    pub const fn cell_size(&self) -> (u32, u32) {
        self.default_cell
    }

    /// Padding between the surface edge and the grid, in whole physical
    /// pixels.
    pub const fn padding_insets(&self) -> Insets {
        self.padding
    }

    /// Legacy uniform padding accessor.
    pub const fn padding(&self) -> u32 {
        self.padding.left
    }

    /// The configured font size in logical pixels.
    pub const fn font_size(&self) -> f32 {
        self.config.font_size
    }

    /// Change the font size in logical pixels.
    ///
    /// The caller should read [`Self::cell_size`] afterwards, forward the new
    /// cell geometry to the terminal session, and recompute the grid.
    pub fn set_font_size(&mut self, size: f32) -> Result<()> {
        let size = if size.is_finite() {
            size.clamp(1.0, 255.0)
        } else {
            self.config.font_size
        };
        let px = super::raster_font_px(size, self.scale_factor);
        self.glyph_cache
            .select_size(px)
            .context("failed to change the font size")?;
        let metrics = self.glyph_cache.metrics();
        self.default_cell = (metrics.cell_width.max(1), metrics.cell_height.max(1));
        self.config.font_size = size;
        Ok(())
    }

    /// Apply a new text and layout configuration.
    pub fn apply_config(&mut self, config: RendererConfig) -> Result<()> {
        let font_px = super::raster_font_px(config.font_size, self.scale_factor);
        let family_changed = config.font_family != self.config.font_family;
        let hinting_changed = config.font_hinting != self.config.font_hinting;
        let size_changed =
            (font_px - super::raster_font_px(self.config.font_size, self.scale_factor)).abs()
                > f32::EPSILON;

        if family_changed || hinting_changed {
            self.glyph_cache = load_glyph_cache(&config, self.scale_factor)?;
        } else if size_changed {
            self.glyph_cache
                .select_size(font_px)
                .context("failed to apply the configured font size")?;
        }
        if family_changed || hinting_changed || size_changed {
            let metrics = self.glyph_cache.metrics();
            self.default_cell = (metrics.cell_width.max(1), metrics.cell_height.max(1));
        }

        self.padding = config.padding.scaled(self.scale_factor);
        self.set_cursor_trail(config.cursor_trail);
        self.config = config;
        Ok(())
    }

    /// Fit existing panes with the font metrics and padding at the new DPI.
    pub(crate) fn set_scale_factor(&mut self, scale: f32) -> Result<bool> {
        if scale == self.scale_factor {
            return Ok(false);
        }
        self.glyph_cache
            .select_size(super::raster_font_px(self.config.font_size, scale))
            .context("failed to resize the terminal font for the new scale factor")?;
        let metrics = self.glyph_cache.metrics();
        self.default_cell = (metrics.cell_width.max(1), metrics.cell_height.max(1));
        self.scale_factor = scale;
        self.padding = self.config.padding.scaled(scale);
        self.reset_cursor_trail();
        Ok(true)
    }

    /// Grid dimensions that fit the given surface size.
    pub fn grid_size(&self, width: u32, height: u32) -> (u16, u16) {
        self.grid_size_in(SurfaceRect {
            x: 0,
            y: 0,
            width,
            height,
        })
    }

    /// Grid dimensions that fit inside a pane rectangle, honoring padding.
    pub fn grid_size_in(&self, rect: SurfaceRect) -> (u16, u16) {
        self.grid_size_with_cell(rect, self.cell_size())
    }

    pub(crate) fn cell_size_for_font(&self, size: f32) -> Result<(u32, u32)> {
        let metrics = self
            .glyph_cache
            .stack()
            .metrics_at(super::raster_font_px(size, self.scale_factor))?;
        Ok((metrics.cell_width.max(1), metrics.cell_height.max(1)))
    }

    /// Increment 1 has no glyph atlas to reclaim before a pane zoom.
    pub(crate) fn prepare_pane_font_change(&mut self) -> Result<()> {
        Ok(())
    }

    pub(crate) fn grid_size_with_cell(&self, rect: SurfaceRect, cell: (u32, u32)) -> (u16, u16) {
        self.grid_fit(rect, cell).grid_size()
    }

    pub(crate) fn grid_fit(&self, rect: SurfaceRect, cell: (u32, u32)) -> GridFit {
        GridFit {
            rect,
            padding: self.padding,
            balance: self.config.padding_balance,
            cell,
        }
    }

    pub fn resize(&mut self, width: u32, height: u32) -> Result<()> {
        if width == 0 || height == 0 || (width, height) == (self.width, self.height) {
            return Ok(());
        }
        self.vk.resize(width, height)?;
        self.width = width;
        self.height = height;
        Ok(())
    }

    /// Replace the window backdrop configuration.
    ///
    /// Increment 1 stores the options and applies their opacity to the clear
    /// alpha. The swapchain's composite alpha is chosen once at creation, so
    /// enabling translucency after startup will not change the compositor
    /// surface; recreating the swapchain for that transition is a follow-up.
    pub fn set_backdrop(&mut self, options: BackdropOptions) -> Result<()> {
        self.options = options.normalized();
        Ok(())
    }

    /// Update material properties while keeping the startup window style.
    pub(crate) fn update_backdrop_material(&mut self, mut options: BackdropOptions) {
        options.enabled = self.options.enabled;
        self.options = options.normalized();
    }

    /// Render a frame using the terminal background color.
    pub fn render(&mut self, state: &RenderState) -> Result<()> {
        let [r, g, b] = [
            state.colors.background.r,
            state.colors.background.g,
            state.colors.background.b,
        ];
        self.present_clear([r, g, b])
    }

    /// Render a frame using the terminal background color.
    pub fn render_frame(&mut self, state: &RenderState, _generation: u64) -> Result<()> {
        self.render(state)
    }

    /// Render panes and an optional tab bar into one frame.
    ///
    /// Increment 1 clears the whole surface with `clear_rgb`; panes and the tab
    /// bar are accepted for API parity but not drawn yet.
    pub fn render_panes(
        &mut self,
        _panes: &[PaneFrame<'_>],
        _tab_bar: Option<&TabBarFrame>,
        clear_rgb: [u8; 3],
    ) -> Result<()> {
        self.present_clear(clear_rgb)
    }

    fn present_clear(&mut self, rgb: [u8; 3]) -> Result<()> {
        let opacity = self.frame_opacity();
        self.vk.render_clear(rgb, opacity)?;
        self.last_frame_at = Some(Instant::now());
        Ok(())
    }

    const fn frame_opacity(&self) -> f32 {
        if self.options.enabled {
            self.options.opacity
        } else {
            1.0
        }
    }

    /// The current cursor trail configuration.
    pub const fn cursor_trail(&self) -> &CursorTrailOptions {
        &self.cursor_trail
    }

    /// Replace the cursor trail configuration. The trail is not drawn yet.
    pub fn set_cursor_trail(&mut self, options: CursorTrailOptions) {
        self.cursor_trail = options.with_env_overrides().normalized();
    }

    /// Drop any in-flight cursor trail. There is no trail state yet.
    pub const fn reset_cursor_trail(&mut self) {}

    /// Set the animation frame interval, normally from the display refresh
    /// rate.
    pub const fn set_frame_interval(&mut self, interval: Duration) {
        if !interval.is_zero() {
            self.frame_interval = interval;
        }
    }

    pub const fn frame_interval(&self) -> Duration {
        self.frame_interval
    }

    pub fn record_drain(&mut self, _duration: Duration) {}

    pub(crate) fn record_snapshot(&mut self, _duration: Duration) {}

    pub fn next_content_frame_at(&self) -> Instant {
        self.last_frame_at
            .map_or_else(Instant::now, |last| last + self.frame_interval)
    }

    /// When the host should redraw for an animation. No animated content is
    /// drawn in increment 1, so there is never an animation deadline.
    pub fn next_frame_deadline(&self) -> Option<Instant> {
        None
    }
}

fn load_glyph_cache(config: &RendererConfig, scale_factor: f32) -> Result<GlyphCache> {
    let font_px = super::raster_font_px(config.font_size, scale_factor);
    let stack = FontStack::load(config.font_family.as_deref(), font_px)
        .context("failed to load a terminal font")?;
    Ok(GlyphCache::with_hinting(stack, config.font_hinting))
}
