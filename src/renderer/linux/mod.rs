//! Linux renderer backend.
//!
//! Renders real terminal text on top of the Vulkan surface: cell backgrounds,
//! glyphs from the shared font atlas, decorations, the cursor, Kitty images,
//! the cursor trail, and offscreen floating-pane isolation with rounded corners
//! and backdrop blur. Pane-swap animation remains disabled.

mod composite;
mod image;
mod text;
mod vulkan;

use std::collections::HashMap;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use winit::window::Window;

use crate::font::{FontStack, GlyphCache};
use crate::renderer::cursor_trail::{CursorTrail, TrailFrame, TrailQuad, Wakeup};
use crate::renderer::{
    BackdropBlur, BackdropOptions, CursorTrailOptions, GridFit, Insets, PaneFrame, RendererConfig,
    SurfaceRect, TabBarFrame,
};
use crate::terminal::render::{ImagePixels, RenderState};

use vulkan::Vulkan;

/// Matches the Windows backend's fallback cadence until the monitor's refresh
/// rate is supplied through [`Renderer::set_frame_interval`].
const DEFAULT_FRAME_INTERVAL: Duration = Duration::from_micros(16_667);

/// Soft cap on atlas pages before a pane zoom reclaims cached glyphs.
///
/// Vulkan has no descriptor-heap limit like DX12, so this mirrors the DX12
/// three-quarter threshold rather than a hard backend requirement.
const ATLAS_PAGE_SOFT_LIMIT: usize = 48;

/// The focused pane whose cursor the trail follows, mirroring the DX12 reset
/// and terminal-hopping conditions.
#[derive(Clone, Copy, PartialEq, Eq)]
struct TrailView {
    pane_id: u64,
    rect: SurfaceRect,
    viewport_generation: u64,
}

/// One pane's resolved layout for the Vulkan recorder.
pub(super) struct PanePlan {
    /// Index into [`text::TextFrame::panes`], in submission order.
    pub(super) pane_index: usize,
    pub(super) pane_rect: SurfaceRect,
    /// Scissor for cell backgrounds and text.
    pub(super) clip: SurfaceRect,
    /// Grid origin after scroll offset, in surface pixels.
    pub(super) origin: [f32; 2],
    pub(super) font_scale: f32,
    /// Opacity passed to the cell-background replace shader.
    pub(super) cell_opacity: f32,
    /// Premultiplied pane tint clear, when the pane differs from the window.
    pub(super) tint: Option<([u8; 3], f32)>,
    /// Unfocused-split dim overlay for a directly drawn pane.
    pub(super) dim: Option<[u8; 4]>,
    /// Isolated layer compositing for this pane.
    pub(super) composite: Option<PaneComposite>,
    pub(super) padding: Option<text::BackgroundPadding>,
}

/// Isolated layer settings for one pane.
pub(super) struct PaneComposite {
    pub(super) replaces_clear: bool,
    pub(super) border: [f32; 4],
    pub(super) border_widths: [f32; 4],
    pub(super) blur: BackdropBlur,
    /// Corner radii for the rounded mask, in physical pixels.
    pub(super) radii: [f32; 4],
    /// Presentation opacity multiplied into the isolated content.
    pub(super) opacity: f32,
    /// Unfocused-split dim overlay applied while compositing.
    pub(super) layer_dim: Option<[u8; 4]>,
}

pub struct Renderer {
    vk: Vulkan,
    config: RendererConfig,
    /// Padding in physical pixels, recomputed whenever the layout changes.
    padding: Insets,
    scale_factor: f32,
    /// Grid metrics for the configured font.
    default_cell: (u32, u32),
    glyph_cache: GlyphCache,
    text_cache: text::PaneCache,
    cursor_trail: CursorTrail,
    trail_view: Option<TrailView>,
    hopping_trail: bool,
    options: BackdropOptions,
    last_frame_at: Option<Instant>,
    frame_interval: Duration,
    width: u32,
    height: u32,
}

pub(crate) fn os_reduced_motion() -> bool {
    // TODO(increment 4+): read the desktop's reduced-motion preference.
    false
}

impl Renderer {
    // Pane swap animation depends on the increment-4 offscreen compositing /
    // isolation pass, so it stays unavailable on the Linux backend.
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
        // Prefer a translucent surface when the startup configuration asks for
        // one. [`Self::set_backdrop`] recreates the swapchain if a later
        // configuration changes this choice.
        let translucent = options.enabled && options.opacity < 1.0;
        let vk = Vulkan::new(window, translucent)?;

        let size = window.inner_size();
        let mut cursor_trail = CursorTrail::new(config.cursor_trail.with_env_overrides());
        cursor_trail.set_reduced_motion(os_reduced_motion());
        let renderer = Self {
            vk,
            cursor_trail,
            trail_view: None,
            hopping_trail: false,
            config,
            padding,
            scale_factor,
            default_cell,
            glyph_cache,
            text_cache: text::PaneCache::new(),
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
        self.prepare_pane_font_change()?;
        self.glyph_cache
            .select_size(px)
            .context("failed to change the font size")?;
        let metrics = self.glyph_cache.metrics();
        self.default_cell = (metrics.cell_width.max(1), metrics.cell_height.max(1));
        self.config.font_size = size;
        self.text_cache.invalidate_geometry();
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
            self.text_cache.frame.pending_uploads.clear();
            self.vk.invalidate_atlases()?;
        } else if size_changed {
            self.prepare_pane_font_change()?;
            self.glyph_cache
                .select_size(font_px)
                .context("failed to apply the configured font size")?;
        }
        if family_changed || hinting_changed || size_changed {
            let metrics = self.glyph_cache.metrics();
            self.default_cell = (metrics.cell_width.max(1), metrics.cell_height.max(1));
        }
        if family_changed
            || config.font_ligatures != self.config.font_ligatures
            || config.font_features != self.config.font_features
        {
            self.glyph_cache
                .set_terminal_shaping(config.font_ligatures, &config.font_features);
        }
        // Turning ligatures on at runtime re-runs the loader's diagnostic
        // (without reloading or substituting the font) so a ligature-less
        // primary face is reported here too, not only at startup.
        if config.font_ligatures != self.config.font_ligatures && config.font_ligatures {
            self.glyph_cache.stack().warn_if_missing_ligatures();
        }

        self.padding = config.padding.scaled(self.scale_factor);
        self.set_cursor_trail(config.cursor_trail);
        self.config = config;
        // Padding and colors change every pane's instances, and a font change
        // replaces the atlas, so no cached geometry survives.
        self.text_cache.invalidate_geometry();
        Ok(())
    }

    /// Fit existing panes with the font metrics and padding at the new DPI.
    pub(crate) fn set_scale_factor(&mut self, scale: f32) -> Result<bool> {
        if scale == self.scale_factor {
            return Ok(false);
        }
        self.prepare_pane_font_change()?;
        self.glyph_cache
            .select_size(super::raster_font_px(self.config.font_size, scale))
            .context("failed to resize the terminal font for the new scale factor")?;
        let metrics = self.glyph_cache.metrics();
        self.default_cell = (metrics.cell_width.max(1), metrics.cell_height.max(1));
        self.scale_factor = scale;
        self.padding = self.config.padding.scaled(scale);
        self.text_cache.invalidate_geometry();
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

    /// Reclaim old raster sizes before another pane zoom adds atlas pressure.
    pub(crate) fn prepare_pane_font_change(&mut self) -> Result<()> {
        let atlas = self.glyph_cache.atlas();
        let pages = atlas.alpha().pages().len() + atlas.color().pages().len();
        if pages >= ATLAS_PAGE_SOFT_LIMIT {
            // The last submitted frame may still sample these textures.
            self.vk.invalidate_atlases()?;
            self.glyph_cache.clear_glyphs();
            self.text_cache.frame.pending_uploads.clear();
            self.text_cache.invalidate_geometry();
        }
        Ok(())
    }

    pub(crate) fn grid_size_with_cell(&self, rect: SurfaceRect, cell: (u32, u32)) -> (u16, u16) {
        self.grid_fit(rect, cell).grid_size()
    }

    pub(crate) fn grid_fit(&self, rect: SurfaceRect, cell: (u32, u32)) -> GridFit {
        GridFit {
            shared: Insets::default(),
            rect,
            padding: self.padding,
            balance: self.config.padding_balance,
            cell,
        }
    }

    /// The grid clip rectangle. `GridPlacement::clip` is only compiled on
    /// Windows today, so reproduce the same math here for the Vulkan scissor.
    fn placed_clip(
        &self,
        fit: GridFit,
        padding: Insets,
        grid: (u16, u16),
        scale: f32,
    ) -> SurfaceRect {
        let (available_width, available_height) = fit.padding.available(fit.rect);
        let scaled = |px: u32| {
            if scale == 1.0 {
                px
            } else {
                (px as f32 * scale).ceil() as u32
            }
        };
        let (clip_width, clip_height) =
            if fit.balance != crate::config::window::PaddingBalance::False {
                (
                    scaled(u32::from(grid.0).saturating_mul(fit.cell.0)).min(available_width),
                    scaled(u32::from(grid.1).saturating_mul(fit.cell.1)).min(available_height),
                )
            } else {
                (available_width, available_height)
            };
        SurfaceRect {
            x: fit.rect.x.saturating_add(padding.left.min(fit.rect.width)),
            y: fit.rect.y.saturating_add(padding.top.min(fit.rect.height)),
            width: clip_width,
            height: clip_height,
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
    /// The swapchain's composite alpha is chosen at creation and baked into
    /// the surface, so a change in translucency recreates the swapchain (and
    /// its render targets). The options are stored even if that recreation
    /// fails, because the next frame retries the pending swapchain recreate.
    /// [`Self::update_backdrop_material`] remains the startup-style helper
    /// that never changes `enabled`.
    pub fn set_backdrop(&mut self, options: BackdropOptions) -> Result<()> {
        let options = options.normalized();
        let translucent = options.enabled && options.opacity < 1.0;
        // Store the options before propagating a recreate failure: the next
        // frame retries the pending swapchain recreation with this choice.
        self.options = options;
        self.vk.set_translucent(translucent)
    }

    /// Update material properties while keeping the startup window style.
    pub(crate) fn update_backdrop_material(&mut self, mut options: BackdropOptions) {
        options.enabled = self.options.enabled;
        self.options = options.normalized();
    }

    /// Render a frame using the terminal background color.
    ///
    /// This whole-frame helper bypasses the cache so callers never observe
    /// stale geometry.
    pub fn render(&mut self, state: &RenderState) -> Result<()> {
        self.text_cache.invalidate_geometry();
        self.render_single(state, 0)
    }

    /// Render a frame using the terminal background color, reusing cached
    /// geometry while `generation` matches the last build.
    pub fn render_frame(&mut self, state: &RenderState, generation: u64) -> Result<()> {
        self.render_single(state, generation)
    }

    fn render_single(&mut self, state: &RenderState, generation: u64) -> Result<()> {
        let rect = SurfaceRect {
            x: 0,
            y: 0,
            width: self.width.max(1),
            height: self.height.max(1),
        };
        let pane = PaneFrame {
            id: 0,
            viewport_generation: 0,
            state,
            viewer: None,
            generation,
            rect,
            layout_size: [rect.width, rect.height],
            z_index: 0,
            floating: false,
            float_mix: 0.0,
            floating_opacity: None,
            backdrop_blur: 0.0,
            corner_radius: 0.0,
            border: [0.0; 4],
            shared: Insets::default(),
            moving: false,
            opacity: 1.0,
            font_size: None,
            font_scale: 1.0,
            font_origin: None,
            scroll_offset: 0,
            focused: true,
        };
        let [r, g, b] = [
            state.colors.background.r,
            state.colors.background.g,
            state.colors.background.b,
        ];
        self.render_panes(std::slice::from_ref(&pane), None, [r, g, b])
    }

    /// Render panes and an optional tab bar into one frame.
    ///
    /// Per-pane geometry is cached, so a frame where no pane's generation or
    /// key changed reuses the previous instance stream, and a pane whose rows
    /// changed only partially rebuilds those rows.
    pub fn render_panes(
        &mut self,
        panes: &[PaneFrame<'_>],
        tab_bar: Option<&TabBarFrame>,
        clear_rgb: [u8; 3],
    ) -> Result<()> {
        let opacity = self.frame_opacity();
        text::build_frame(
            &mut self.text_cache,
            &mut self.glyph_cache,
            panes,
            &self.config.colors,
            self.config.font_size,
            self.scale_factor,
            opacity,
            self.config.background_opacity_cells,
        )?;
        self.glyph_cache
            .select_size(super::raster_font_px(
                self.config.font_size,
                self.scale_factor,
            ))
            .context("failed to restore the base font size after building panes")?;

        let surface = SurfaceRect {
            x: 0,
            y: 0,
            width: self.width.max(1),
            height: self.height.max(1),
        };
        let window_tint = self
            .config
            .divider_color
            .or(self.options.tint)
            .unwrap_or(clear_rgb);
        let now = Instant::now();
        let image_sources: HashMap<u64, &ImagePixels> = panes
            .iter()
            .filter(|pane| !pane.rect.intersection(surface).is_empty())
            .flat_map(PaneFrame::image_sources)
            .collect();

        let pane_count = panes.iter().filter(|pane| pane.viewer.is_none()).count();
        let trail_pane = panes
            .iter()
            .find(|pane| pane.focused && !pane.moving && pane.font_origin.is_none());
        let trail_view = trail_pane.map(|pane| TrailView {
            pane_id: pane.id,
            rect: pane.rect,
            viewport_generation: pane.viewport_generation,
        });
        let hop = self.cursor_trail.options().enabled()
            && self.cursor_trail.options().terminal_hopping
            && self
                .trail_view
                .zip(trail_view)
                .is_some_and(|(from, to)| from.pane_id != to.pane_id);
        if hop {
            self.cursor_trail.set_reduced_motion(os_reduced_motion());
            self.hopping_trail = self.cursor_trail.is_enabled();
        } else if trail_view != self.trail_view {
            self.reset_cursor_trail();
        }
        self.trail_view = trail_view;

        let frame = &self.text_cache.frame;
        let mut order: Vec<(u64, usize)> = panes
            .iter()
            .enumerate()
            .map(|(index, pane)| (pane.z_index, index))
            .collect();
        order.sort_by_key(|(z, _)| *z);

        let mut plans = Vec::with_capacity(panes.len());
        let mut image_plans = Vec::with_capacity(panes.len());
        let mut pane_trails = Vec::with_capacity(panes.len());
        let mut hopping_quad: Option<TrailQuad> = None;
        // Headless frame-dump verification needs the isolation path without
        // driving a floating pane through the input system.
        let force_composite = std::env::var_os("TEAL_LINUX_FORCE_COMPOSITE").is_some();
        for (_, index) in order {
            let pane = &panes[index];
            if pane.opacity <= 0.0
                || pane.rect.width == 0
                || pane.rect.height == 0
                || pane.rect.x >= surface.width
                || pane.rect.y >= surface.height
            {
                continue;
            }
            let draw = &frame.panes[index];
            let cell = (
                draw.cell_size[0].max(1.0) as u32,
                draw.cell_size[1].max(1.0) as u32,
            );
            let fit = self.grid_fit(
                SurfaceRect {
                    width: pane.layout_size[0],
                    height: pane.layout_size[1],
                    ..pane.rect
                },
                cell,
            );
            let fit = fit.with_shared(pane.shared);
            let placement = fit.place((pane.state.cols, pane.state.rows), pane.font_scale);
            let mut clip = self.placed_clip(
                fit,
                placement.padding,
                (pane.state.cols, pane.state.rows),
                pane.font_scale,
            );
            let grid_origin = if let Some(viewer) = pane.viewer {
                clip = surface;
                viewer.label_origin(cell)
            } else if let Some([x, y]) = pane.font_origin {
                let x = pane.rect.x as f32 + x;
                let y = pane.rect.y as f32 + y;
                clip.width = clip
                    .x
                    .saturating_add(clip.width)
                    .saturating_sub(x.floor() as u32);
                clip.height = clip
                    .y
                    .saturating_add(clip.height)
                    .saturating_sub(y.floor() as u32);
                clip.x = x.floor() as u32;
                clip.y = y.floor() as u32;
                [x, y]
            } else {
                [clip.x as f32, clip.y as f32]
            };
            if pane.state.overscan.below != 0 {
                let grid_height =
                    (f32::from(pane.state.rows) * draw.cell_size[1] * pane.font_scale).ceil();
                clip.height = clip.height.min(grid_height as u32);
            }
            let scroll_offset = pane.scroll_offset as f32 * pane.font_scale;
            let origin = [grid_origin[0], grid_origin[1] - scroll_offset];
            let clip = clip.intersection(pane.rect);

            image_plans.push(if let Some(viewer) = pane.viewer {
                image::ImageDraws::viewer(viewer)
            } else {
                image::ImageDraws::new(
                    pane.state,
                    surface,
                    clip,
                    grid_origin,
                    pane.font_scale,
                    draw.cell_size,
                    scroll_offset,
                )
            });

            let trail_quad = if pane.focused
                && !pane.moving
                && pane.font_origin.is_none()
                && pane.scroll_offset == 0
                && self.cursor_trail.is_enabled()
            {
                let foreground = pane.state.colors.foreground;
                let trail_frame = TrailFrame {
                    surface: [surface.width as f32, surface.height as f32],
                    cell: draw.cell_size,
                    cursor: draw.cursor.map(|cursor| offset_cursor(cursor.rect, origin)),
                    cursor_color: draw
                        .cursor
                        .map_or([foreground.r, foreground.g, foreground.b], |cursor| {
                            cursor.color
                        }),
                    positioned_by_client: pane.state.cursor.positioned_by_client,
                };
                let quad = if hop {
                    self.cursor_trail.retarget_terminal(&trail_frame, now)
                } else {
                    self.cursor_trail.update(&trail_frame, now)
                };
                if self.hopping_trail {
                    hopping_quad = quad;
                    self.hopping_trail = self.cursor_trail.next_wakeup(now).is_some();
                    None
                } else {
                    quad
                }
            } else {
                None
            };
            pane_trails.push(trail_quad);

            let pane_opacity = pane.background_opacity(opacity);
            let bg = pane.state.colors.background;
            let pane_bg = [bg.r, bg.g, bg.b];
            let pane_tint = if pane.viewer.is_some() {
                [10, 12, 16]
            } else {
                self.options.tint.unwrap_or(pane_bg)
            };
            let composited = force_composite || pane.is_composited(opacity);
            let tint = (pane.floating || pane.moving || pane_tint != window_tint || composited)
                .then_some((pane_tint, pane_opacity));
            let cell_opacity = if self.config.background_opacity_cells {
                pane_opacity
            } else {
                1.0
            };
            let padding = padding_extension(
                self.config.padding_color,
                pane.state,
                pane.rect,
                clip,
                pane.scroll_offset,
                cell.1,
            );
            let dim = self.config.splits.overlay(
                pane.focused || pane.viewer.is_some(),
                pane_count,
                pane_bg,
            );
            let composite = composited.then(|| PaneComposite {
                // The forced path borrows the configured floating blur so a
                // headless dump exercises the blur passes too.
                blur: if force_composite {
                    BackdropBlur::with_strength(pane.backdrop_blur, pane.opacity)
                } else {
                    pane.blur(opacity)
                },
                replaces_clear: pane.replaces_clear() && !force_composite,
                radii: [pane.corner_radius; 4],
                border: pane.border,
                border_widths: pane.border_widths(),
                opacity: pane.opacity,
                layer_dim: dim,
            });
            plans.push(PanePlan {
                pane_index: index,
                pane_rect: pane.rect,
                clip,
                origin,
                font_scale: pane.font_scale,
                cell_opacity,
                tint,
                // Composited panes dim the isolated layer instead.
                dim: if composited { None } else { dim },
                composite,
                padding,
            });
        }

        self.vk.render_panes(
            &mut self.text_cache.frame,
            &self.glyph_cache,
            &plans,
            &image_plans,
            &pane_trails,
            hopping_quad.as_ref(),
            &image_sources,
            tab_bar,
            window_tint,
            opacity,
        )?;
        self.last_frame_at = Some(now);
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
        self.cursor_trail.options()
    }

    /// Replace the cursor trail configuration.
    pub fn set_cursor_trail(&mut self, options: CursorTrailOptions) {
        if self.hopping_trail && !options.terminal_hopping {
            self.reset_cursor_trail();
        }
        self.cursor_trail.set_options(options.with_env_overrides());
        self.cursor_trail.set_reduced_motion(os_reduced_motion());
    }

    /// Drop any in-flight cursor trail.
    pub const fn reset_cursor_trail(&mut self) {
        self.hopping_trail = false;
        self.cursor_trail.reset();
    }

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

    /// When the host should redraw for an animation. A past deadline is due.
    pub fn next_frame_deadline(&self) -> Option<Instant> {
        let now = Instant::now();
        match self.cursor_trail.next_wakeup(now)? {
            Wakeup::Frame => Some(
                self.last_frame_at
                    .map_or(now, |last| last + self.frame_interval),
            ),
            Wakeup::At(at) => Some(at),
        }
    }
}

fn offset_cursor([left, top, right, bottom]: [f32; 4], [x, y]: [f32; 2]) -> [f32; 4] {
    [left + x, top + y, right + x, bottom + y]
}

fn padding_extension(
    mode: crate::config::window::PaddingColor,
    state: &RenderState,
    rect: SurfaceRect,
    grid_clip: SurfaceRect,
    scroll_offset: u32,
    cell_height: u32,
) -> Option<text::BackgroundPadding> {
    if grid_clip.width == 0 || grid_clip.height == 0 {
        return None;
    }
    let [extend_top, extend_bottom] =
        super::padding::extended_rows_at_offset(mode, state, scroll_offset, cell_height)?;
    Some(text::BackgroundPadding {
        rect,
        extend_top,
        extend_bottom,
        viewport_rows: state.rows,
        scroll_offset,
    })
}

fn load_glyph_cache(config: &RendererConfig, scale_factor: f32) -> Result<GlyphCache> {
    let font_px = super::raster_font_px(config.font_size, scale_factor);
    // Load with ligature validation: resolution itself is unchanged, but a
    // ligature-less primary face is reported when ligatures are enabled.
    let stack = FontStack::load_with_ligatures(
        config.font_family.as_deref(),
        font_px,
        config.font_ligatures,
    )
    .context("failed to load a terminal font")?;
    let mut cache = GlyphCache::with_hinting(stack, config.font_hinting);
    cache.set_terminal_shaping(config.font_ligatures, &config.font_features);
    Ok(cache)
}
