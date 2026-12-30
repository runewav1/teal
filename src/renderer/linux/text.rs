//! CPU-side text geometry for the Linux Vulkan backend.
//!
//! This is a backend-neutral port of [`crate::renderer::win::text`]. It walks
//! the terminal render state and produces one instance/batch stream per frame,
//! plus the per-pane cell-color bitmaps and dirty atlas regions the Vulkan
//! backend uploads. All GPU state (descriptors, pipelines, staging buffers)
//! lives in [`super::vulkan`].
//!
//! Geometry is cached per pane and keyed like the DX12 backend, so steady
//! frames skip the cell walk and partial updates rebuild only dirty rows.

use std::ops::Range;
use std::sync::Arc;

use anyhow::Result;

use crate::font::{AtlasKind, DirtyRegion, GlyphCache, ShapedRun};
use crate::renderer::text_sizing::{
    BlockPaint, QuadKind, alignment, cell_shaped_runs, draw_row, glyph_x_offset,
};
use crate::renderer::{CellColor, ColorConfig, PaneFrame, SurfaceRect};
use crate::terminal::color::{CellColorOverride, RGB};
use crate::terminal::cursor;
use crate::terminal::page::{Cell as PageCell, ContentTag, Wide};
use crate::terminal::render::{Dirty, RenderCell, RenderState};
use crate::terminal::style::{Fg, Style};
use crate::terminal::text_sizing::FractionalSize;

/// One instance describes one screen-aligned quad. The layout matches the
/// DX12 backend exactly so the shaders and geometry math stay comparable.
#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct Instance {
    pub position: [f32; 2],
    pub size: [f32; 2],
    pub uv: [f32; 4],
    pub color: [u8; 4],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Layer {
    Background = 0,
    Text = 1,
    Overlay = 2,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BatchKind {
    Atlas {
        kind: AtlasKind,
        page: u32,
    },
    Solid,
    /// Premultiplied solid fill written with blending disabled.
    OpaqueSolid,
}

#[derive(Clone, Copy)]
pub(super) struct Batch {
    pub layer: Layer,
    pub kind: BatchKind,
    pub start: u32,
    pub count: u32,
}

/// The cursor geometry in the last frame, even while a blink phase hides it,
/// for effects that track it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct DrawnCursor {
    /// `[left, top, right, bottom]` in pixels, relative to the grid origin.
    pub rect: [f32; 4],
    pub color: [u8; 3],
}

/// Batches and cell-color bitmap for one pane in the assembled frame.
#[derive(Debug, Clone)]
pub(super) struct PaneDraw {
    /// Batch range within [`TextFrame::batches`].
    pub batch_range: Range<usize>,
    /// The pane's cursor, if visible.
    pub cursor: Option<DrawnCursor>,
    /// Index into [`TextFrame::frame_bgs`], when the pane has explicit fills.
    pub bg_index: Option<usize>,
    pub bg_cols: u16,
    pub bg_rows: u16,
    /// Cell size used when the bitmap was built.
    pub cell_size: [f32; 2],
}

/// Padding extension policy for one pane, mirrored from the DX12 backend.
#[derive(Debug, Clone, Copy)]
pub(crate) struct BackgroundPadding {
    pub rect: SurfaceRect,
    pub extend_top: bool,
    pub extend_bottom: bool,
    pub viewport_rows: u16,
    pub scroll_offset: u32,
}

/// Everything the Vulkan backend needs to record one frame.
pub(super) struct TextFrame {
    /// All instances in draw order.
    pub instances: Vec<Instance>,
    /// Batches referencing [`Self::instances`].
    pub batches: Vec<Batch>,
    /// One entry per pane, in submission order.
    pub panes: Vec<PaneDraw>,
    /// Cell-color bitmaps; each is `cols * rows` tightly packed RGBA.
    pub frame_bgs: Vec<Arc<Vec<[u8; 4]>>>,
    /// Atlas regions that changed while building this frame.
    pub pending_uploads: Vec<(AtlasKind, u32, DirtyRegion)>,
    /// Identity of the assembled instances; changes whenever they are rebuilt.
    ///
    /// The Vulkan backend keeps one buffer per frame slot and skips the
    /// instance upload while the slot already holds this identity.
    pub identity: u64,
}

impl TextFrame {
    fn new() -> Self {
        Self {
            instances: Vec::new(),
            batches: Vec::new(),
            panes: Vec::new(),
            frame_bgs: Vec::new(),
            pending_uploads: Vec::new(),
            identity: 0,
        }
    }

    fn clear(&mut self) {
        self.instances.clear();
        self.batches.clear();
        self.panes.clear();
        self.frame_bgs.clear();
    }
}

/// Everything a pane's cached geometry depends on besides content generation.
///
/// Content changes are tracked with [`CachedPane::generation`] and
/// [`RenderState::dirty`] so partial updates can rebuild only dirty rows.
#[derive(Clone, Copy, PartialEq, Eq)]
struct PaneKey {
    id: u64,
    focused: bool,
    font_px_bits: u32,
    opacity_bits: u32,
}

impl PaneKey {
    const fn new(pane: &PaneFrame<'_>, font_px: f32, opacity: f32) -> Self {
        Self {
            id: pane.id,
            focused: pane.focused,
            font_px_bits: font_px.to_bits(),
            opacity_bits: opacity.to_bits(),
        }
    }
}

/// One pane's instances and batches, with batch starts relative to the pane.
///
/// Pane-local batch starts let a frame copy an unchanged pane into a new
/// position without rewriting its batches.
struct PaneGeometry {
    rows: Vec<RowGeometry>,
    bg_cells: Arc<Vec<[u8; 4]>>,
    bg_row_count: u16,
    cols: u16,
    row_count: u16,
    cell_size: [f32; 2],
    cursor: Option<CursorState>,
    instances: Vec<Instance>,
    batches: Vec<Batch>,
}

impl PaneGeometry {
    fn empty() -> Self {
        Self {
            rows: Vec::new(),
            bg_cells: Arc::default(),
            bg_row_count: 0,
            cols: 0,
            row_count: 0,
            cell_size: [1.0, 1.0],
            cursor: None,
            instances: Vec::new(),
            batches: Vec::new(),
        }
    }
}

struct CachedPane {
    key: PaneKey,
    generation: u64,
    geometry: PaneGeometry,
}

/// Per-pane geometry cache and the last assembled frame.
pub(super) struct PaneCache {
    /// Last assembled frame; reused when the keys and generations match.
    pub(super) frame: TextFrame,
    panes: Vec<CachedPane>,
    /// Keys of the last assembled frame, in draw order.
    frame_keys: Vec<PaneKey>,
    /// Generations matching [`Self::frame_keys`].
    frame_generations: Vec<u64>,
    /// Whether the retained frame matches `frame_keys`.
    frame_valid: bool,
    /// Per-pane geometry reuse; `TEAL_RENDER_CACHE=0` rebuilds every frame.
    cache_enabled: bool,
}

impl PaneCache {
    pub(super) fn new() -> Self {
        // Development override: compare against an uncached frame.
        let cache_enabled = std::env::var_os("TEAL_RENDER_CACHE").is_none_or(|value| {
            !matches!(
                value.to_string_lossy().trim().to_ascii_lowercase().as_str(),
                "0" | "false" | "off" | "no"
            )
        });
        Self {
            frame: TextFrame::new(),
            panes: Vec::new(),
            frame_keys: Vec::new(),
            frame_generations: Vec::new(),
            frame_valid: false,
            cache_enabled,
        }
    }

    /// Drop every cached pane after font, DPI, padding, or color changes.
    pub(super) fn invalidate_geometry(&mut self) {
        self.frame.clear();
        self.panes.clear();
        self.frame_keys.clear();
        self.frame_generations.clear();
        self.frame_valid = false;
    }
}

/// One viewport row's instances before they are merged into pane batches.
#[derive(Default)]
struct RowGeometry {
    items: Vec<(Layer, BatchKind, Instance)>,
    has_background: bool,
}

struct BatchBuilder {
    layer: Layer,
    kind: BatchKind,
    instances: Vec<Instance>,
}

/// Assemble one frame into the cache's retained [`TextFrame`].
///
/// Unchanged keys and generations reuse the previous assembly, unchanged
/// panes reuse cached geometry, and partial dirt rebuilds only dirty rows.
#[allow(clippy::too_many_arguments)]
pub(super) fn build_frame(
    pane_cache: &mut PaneCache,
    cache: &mut GlyphCache,
    panes: &[PaneFrame<'_>],
    colors: &ColorConfig,
    base_font_size: f32,
    dpi: f32,
    surface_opacity: f32,
    background_opacity_cells: bool,
) -> Result<()> {
    let key = |pane: &PaneFrame<'_>| {
        PaneKey::new(
            pane,
            crate::renderer::raster_font_px(pane.font_size.unwrap_or(base_font_size), dpi),
            pane.background_opacity(surface_opacity),
        )
    };
    let PaneCache {
        frame,
        panes: cached_panes,
        frame_keys,
        frame_generations,
        frame_valid,
        cache_enabled,
    } = pane_cache;
    let cache_enabled = *cache_enabled;

    if cache_enabled
        && *frame_valid
        && panes.iter().map(key).eq(frame_keys.iter().copied())
        && panes
            .iter()
            .map(|pane| pane.generation)
            .eq(frame_generations.iter().copied())
    {
        return Ok(());
    }

    // Rebuild a fresh assembled frame.
    frame.clear();
    *frame_valid = false;
    frame_keys.clear();
    frame_generations.clear();

    for pane in panes {
        let key = key(pane);
        let pane_opacity = pane.background_opacity(surface_opacity);
        frame_keys.push(key);
        frame_generations.push(pane.generation);
        let cached = if cache_enabled {
            cached_panes.iter().position(|entry| entry.key.id == key.id)
        } else {
            None
        };

        if cache_enabled
            && let Some(index) = cached
            && cached_panes[index].key == key
        {
            let same_generation = cached_panes[index].generation == pane.generation;
            let dirty = pane.state.dirty;
            // Cursor movement can leave every cell clean while changing the
            // cached cursor and the glyph colors it covers.
            if same_generation
                || (dirty == Dirty::False
                    && cached_panes[index].geometry.cursor
                        == CursorState::new(
                            pane.state,
                            colors,
                            cached_panes[index].geometry.cell_size,
                            pane.focused,
                        ))
            {
                cached_panes[index].generation = pane.generation;
                let draw = append_cached(frame, &cached_panes[index].geometry);
                frame.panes.push(draw);
                continue;
            }
            if dirty != Dirty::Full {
                cache.select_size(f32::from_bits(key.font_px_bits))?;
                let mut geometry =
                    std::mem::replace(&mut cached_panes[index].geometry, PaneGeometry::empty());
                patch_pane_geometry(
                    cache,
                    pane.state,
                    colors,
                    pane.focused,
                    &mut geometry,
                    &mut frame.pending_uploads,
                    pane_opacity,
                    background_opacity_cells,
                )?;
                cached_panes[index].geometry = geometry;
                cached_panes[index].generation = pane.generation;
                let draw = append_cached(frame, &cached_panes[index].geometry);
                frame.panes.push(draw);
                continue;
            }
        }

        cache.select_size(f32::from_bits(key.font_px_bits))?;
        let geometry = build_pane_geometry(
            cache,
            pane.state,
            colors,
            pane.focused,
            &mut frame.pending_uploads,
            pane_opacity,
            background_opacity_cells,
        )?;
        let draw = if cache_enabled {
            let index = match cached {
                Some(index) => {
                    cached_panes[index] = CachedPane {
                        key,
                        generation: pane.generation,
                        geometry,
                    };
                    index
                }
                None => {
                    cached_panes.push(CachedPane {
                        key,
                        generation: pane.generation,
                        geometry,
                    });
                    cached_panes.len() - 1
                }
            };
            append_cached(frame, &cached_panes[index].geometry)
        } else {
            append_geometry(frame, geometry)
        };
        frame.panes.push(draw);
    }

    // Drop panes that are no longer visible so the cache stays bounded.
    cached_panes.retain(|entry| frame_keys.iter().any(|key| key.id == entry.key.id));

    *frame_valid = true;
    frame.identity += 1;
    Ok(())
}

/// Build one pane's instances and batches.
#[allow(clippy::too_many_arguments)]
fn build_pane_geometry(
    cache: &mut GlyphCache,
    state: &RenderState,
    colors: &ColorConfig,
    focused: bool,
    pending_uploads: &mut Vec<(AtlasKind, u32, DirtyRegion)>,
    surface_opacity: f32,
    background_opacity_cells: bool,
) -> Result<PaneGeometry> {
    let cols = state.cols;
    let row_count = state.rows.saturating_add(state.overscan.below);
    let metrics = *cache.metrics();
    let mut geometry = PaneGeometry {
        rows: (0..row_count).map(|_| RowGeometry::default()).collect(),
        bg_cells: Arc::default(),
        bg_row_count: 0,
        cols,
        row_count,
        cell_size: [
            metrics.cell_width.max(1) as f32,
            metrics.cell_height.max(1) as f32,
        ],
        cursor: None,
        instances: Vec::new(),
        batches: Vec::new(),
    };
    fill_pane_geometry(
        cache,
        state,
        colors,
        focused,
        &mut geometry,
        pending_uploads,
        true,
        surface_opacity,
        background_opacity_cells,
    )?;
    Ok(geometry)
}

/// Rebuild only dirty rows inside an existing pane geometry.
#[allow(clippy::too_many_arguments)]
fn patch_pane_geometry(
    cache: &mut GlyphCache,
    state: &RenderState,
    colors: &ColorConfig,
    focused: bool,
    geometry: &mut PaneGeometry,
    pending_uploads: &mut Vec<(AtlasKind, u32, DirtyRegion)>,
    surface_opacity: f32,
    background_opacity_cells: bool,
) -> Result<()> {
    let cols = state.cols;
    let row_count = state.rows.saturating_add(state.overscan.below);
    if geometry.cols != cols || geometry.row_count != row_count {
        *geometry = build_pane_geometry(
            cache,
            state,
            colors,
            focused,
            pending_uploads,
            surface_opacity,
            background_opacity_cells,
        )?;
        return Ok(());
    }
    fill_pane_geometry(
        cache,
        state,
        colors,
        focused,
        geometry,
        pending_uploads,
        false,
        surface_opacity,
        background_opacity_cells,
    )
}

/// Walk viewport rows into `geometry`. When `all_rows` is false, only dirty
/// rows are rebuilt.
#[allow(clippy::too_many_arguments)]
fn fill_pane_geometry(
    cache: &mut GlyphCache,
    state: &RenderState,
    colors: &ColorConfig,
    focused: bool,
    geometry: &mut PaneGeometry,
    pending_uploads: &mut Vec<(AtlasKind, u32, DirtyRegion)>,
    all_rows: bool,
    surface_opacity: f32,
    background_opacity_cells: bool,
) -> Result<()> {
    let metrics = *cache.metrics();
    let cell_width = metrics.cell_width.max(1) as f32;
    let cell_height = metrics.cell_height.max(1) as f32;
    geometry.cell_size = [cell_width, cell_height];
    let baseline_in_cell = (metrics.cell_height - metrics.cell_baseline) as f32;
    let faint_alpha = unit_alpha(colors.faint_opacity);
    let cols = usize::from(state.cols);
    let selection_background = cell_color(
        state.colors.selection_background,
        colors.selection_background,
        CellColor::CellForeground,
    );
    let selection_foreground = cell_color(
        state.colors.selection_foreground,
        colors.selection_foreground,
        CellColor::CellBackground,
    );

    let cursor = CursorState::new(state, colors, [cell_width, cell_height], focused);
    // A block cursor changes glyph colors. Refresh its old and new rows when
    // it moves or changes appearance, even if their cells are clean.
    let changed_cursors = if geometry.cursor != cursor {
        [geometry.cursor, cursor].map(|cursor| cursor.filter(CursorState::is_block))
    } else {
        [None; 2]
    };

    let bg_cells = Arc::make_mut(&mut geometry.bg_cells);
    let mut ligature_run = cache.terminal_ligatures().then(CellGlyphRun::default);
    let mut block_paint = Vec::new();
    for (y, row) in state
        .row_data
        .iter()
        .skip(state.viewport_start())
        .take(usize::from(geometry.row_count))
        .enumerate()
    {
        let y = y as u32;
        if !all_rows
            && !row.dirty
            && !changed_cursors
                .iter()
                .flatten()
                .any(|cursor| cursor.covers_row(y))
        {
            continue;
        }
        let row_top = y as f32 * cell_height;
        let baseline = row_top + baseline_in_cell;
        // One glyph instance per cell is the common case; reserve that plus a
        // few decoration slots so a row does not grow its vector repeatedly.
        let mut items = Vec::with_capacity(cols.saturating_add(8));
        let row_start = y as usize * cols;
        let had_background = geometry.rows[y as usize].has_background;
        if had_background {
            bg_cells[row_start..][..cols].fill([0; 4]);
        }
        let mut has_background = false;
        let cursor_block_row = cursor
            .as_ref()
            .is_some_and(|cursor| cursor.is_block() && cursor.covers_row(y));
        let plain_row = row.selection.is_none() && !cursor_block_row;
        let plain_fg = rgba(state.colors.foreground, 255);
        if !row.text_blocks.is_empty() {
            block_paint.resize(cols, BlockPaint::default());
        }

        for (x, cell) in row.cells().enumerate().take(cols) {
            let x_u = x as u32;
            let wide = cell.raw.wide();
            // Only a tail shares the wide base's fill. A head occupies the
            // last column of the previous row and owns that cell's fill.
            if wide == Wide::SpacerTail {
                continue;
            }
            let is_text_block = cell.raw.is_text_block();
            let fractional_size = if is_text_block {
                None
            } else {
                cell.raw.fractional_size()
            };

            let link = !state.link_highlight.is_empty()
                && state
                    .link_highlight
                    .contains(&crate::terminal::point::Coordinate { x: x as u16, y });
            let codepoint = cell.raw.codepoint();
            let cell_shape =
                cell.grapheme.is_empty() && crate::renderer::cell_glyph::builtin(cache, codepoint);
            let plain = plain_row
                && !link
                && !is_text_block
                && fractional_size.is_none()
                && cell.style == Style::DEFAULT
                && !matches!(
                    cell.raw.content_tag(),
                    ContentTag::BgColorPalette | ContentTag::BgColorRgb
                )
                && wide != Wide::SpacerHead
                && !cell_shape;
            if plain {
                push_terminal_glyphs(
                    cache,
                    ligature_run.as_mut(),
                    &cell,
                    x,
                    [cell_width, baseline],
                    CellGlyphPaint {
                        fg: plain_fg,
                        selected: false,
                        cursor_block: false,
                    },
                    &mut items,
                );
                continue;
            }
            let width_cells = if matches!(wide, Wide::Wide) { 2 } else { 1 };
            let selected = row
                .selection
                .map(|selection| x_u >= u32::from(selection[0]) && x_u <= u32::from(selection[1]))
                .unwrap_or(false)
                || (is_text_block && row.text_block_selected(x as u16));

            // Plain cells dominate real screens. Their default fg/bg skip two
            // style color resolutions per cell.
            let (style_fg, explicit_bg) = if cell.style == Style::DEFAULT
                && !matches!(
                    cell.raw.content_tag(),
                    ContentTag::BgColorPalette | ContentTag::BgColorRgb
                ) {
                (state.colors.foreground, None)
            } else {
                style_colors(state, colors, cell.style, &cell.raw)
            };
            let style_bg = explicit_bg.unwrap_or(state.colors.background);
            let inverse = cell.style.inverse();
            let (mut bg, mut fg) = if inverse {
                (style_fg, style_bg)
            } else {
                (style_bg, style_fg)
            };
            if selected {
                bg = selection_background.map_or(state.colors.foreground, |color| {
                    color.resolve(style_fg, style_bg, inverse)
                });
                fg = selection_foreground.map_or(state.colors.background, |color| {
                    color.resolve(style_fg, style_bg, inverse)
                });
            }

            let block = cursor
                .as_ref()
                .filter(|cursor| cursor.is_block() && cursor.covers(x_u, y));
            let cursor_block = block.is_some();
            if let Some(block) = block {
                fg = block.text_color.map_or(state.colors.background, |color| {
                    color.resolve(style_fg, style_bg, inverse)
                });
            }

            let alpha = if cell.style.faint() { faint_alpha } else { 255 };
            let fg = rgba(fg, alpha);
            let cell_bg = cell_background(bg, explicit_bg.is_some(), selected || inverse);
            if cell_bg != [0; 4] {
                if bg_cells.is_empty() {
                    bg_cells.resize(cols * usize::from(geometry.row_count), [0; 4]);
                }
                has_background = true;
                bg_cells[row_start + x] = cell_bg;
                if width_cells == 2 && x + 1 < cols {
                    bg_cells[row_start + x + 1] = cell_bg;
                }
            }

            // Block elements used as fills share their cell background's
            // opacity so half-block art blends as one layer.
            let block_opacity = if selected || inverse || cursor_block {
                1.0
            } else if explicit_bg.is_some() {
                if background_opacity_cells {
                    surface_opacity.clamp(0.0, 1.0)
                } else {
                    1.0
                }
            } else {
                surface_opacity.clamp(0.0, 1.0)
            };
            let block_alpha = (block_opacity * 255.0).round() as u16;

            let hidden = state.blink_hidden && cell.style.blink();
            if is_text_block {
                if !row.text_blocks.is_empty() {
                    let mut style = cell.style;
                    if hidden {
                        style.set_invisible(true);
                    }
                    block_paint[x] = BlockPaint {
                        style,
                        color: fg,
                        underline_color: cell
                            .style
                            .resolved_underline_color(&state.colors.palette)
                            .map_or(fg, |color| rgba(color, alpha)),
                        link,
                    };
                }
                if let Some(run) = ligature_run.as_mut() {
                    run.flush(cache, [cell_width, baseline], &mut items);
                }
                continue;
            }
            if wide == Wide::SpacerHead || cell.style.invisible() || hidden {
                continue;
            }

            let cell_origin_x = x_u as f32 * cell_width;
            let cell_width_px = cell_width * width_cells as f32;

            if link || cell.style.underline() != crate::terminal::sgr::Underline::None {
                let color = cell
                    .style
                    .resolved_underline_color(&state.colors.palette)
                    .map(|color| rgba(color, alpha))
                    .unwrap_or(fg);
                crate::renderer::underline::draw(
                    cell.style.underline(),
                    &metrics,
                    [cell_origin_x, row_top],
                    cell_width_px,
                    1.,
                    |pos, size| {
                        items.push((
                            Layer::Background,
                            BatchKind::Solid,
                            solid_instance(pos, size, color),
                        ));
                    },
                );
            }
            if cell.style.overline() {
                items.push((
                    Layer::Background,
                    BatchKind::Solid,
                    solid_instance(
                        [cell_origin_x, row_top + metrics.overline_position as f32],
                        [cell_width_px, metrics.overline_thickness.max(1) as f32],
                        fg,
                    ),
                ));
            }

            if fractional_size.is_some()
                && let Some(run) = ligature_run.as_mut()
            {
                run.flush(cache, [cell_width, baseline], &mut items);
            }
            let glyph_start = items.len();
            let builtin = cell_shape
                && crate::renderer::cell_glyph::rectangles(
                    codepoint,
                    [cell_width_px as u32, metrics.cell_height],
                    metrics.box_thickness,
                    |[left, top, right, bottom], coverage| {
                        let position = [cell_origin_x + left as f32, row_top + top as f32];
                        let size = [(right - left) as f32, (bottom - top) as f32];
                        // Box-drawing strokes are foreground, just like text.
                        if codepoint >= 0x2580
                            && coverage == 255
                            && alpha == 255
                            && block_alpha < 255
                        {
                            // Premultiply so the background pipeline can
                            // replace the cell fill at the surface opacity.
                            let color = [
                                (u16::from(fg[0]) * block_alpha / 255) as u8,
                                (u16::from(fg[1]) * block_alpha / 255) as u8,
                                (u16::from(fg[2]) * block_alpha / 255) as u8,
                                block_alpha as u8,
                            ];
                            items.push((
                                Layer::Text,
                                BatchKind::OpaqueSolid,
                                solid_instance(position, size, color),
                            ));
                        } else {
                            let mut color = fg;
                            color[3] = ((u16::from(alpha) * u16::from(coverage) + 127) / 255) as u8;
                            items.push((
                                Layer::Text,
                                BatchKind::Solid,
                                solid_instance(position, size, color),
                            ));
                        }
                    },
                );
            if !builtin {
                let cell_size = [cell_width_px as u32, metrics.cell_height];
                if cell_shape
                    && let Some(region) = crate::renderer::cell_glyph::mask(
                        cache,
                        codepoint,
                        cell_size,
                        metrics.box_thickness,
                    )
                {
                    items.push((
                        Layer::Text,
                        BatchKind::Atlas {
                            kind: region.kind,
                            page: region.page,
                        },
                        Instance {
                            position: [cell_origin_x, row_top],
                            size: [cell_width_px, cell_height],
                            uv: region.uv(),
                            color: fg,
                        },
                    ));
                } else {
                    push_terminal_glyphs(
                        cache,
                        if fractional_size.is_none() {
                            ligature_run.as_mut()
                        } else {
                            None
                        },
                        &cell,
                        x,
                        [cell_width, baseline],
                        CellGlyphPaint {
                            fg,
                            selected,
                            cursor_block,
                        },
                        &mut items,
                    );
                }
            }
            if let Some(fraction) = fractional_size {
                scale_cell_glyphs(
                    &mut items[glyph_start..],
                    [cell_origin_x, row_top],
                    [cell_width_px, cell_height],
                    fraction,
                );
            }

            if cell.style.strikethrough() {
                items.push((
                    Layer::Overlay,
                    BatchKind::Solid,
                    solid_instance(
                        [
                            cell_origin_x,
                            row_top + metrics.strikethrough_position as f32,
                        ],
                        [cell_width_px, metrics.strikethrough_thickness.max(1) as f32],
                        fg,
                    ),
                ));
            }
        }
        if let Some(run) = &mut ligature_run {
            run.flush(cache, [cell_width, baseline], &mut items);
        }
        if !row.text_blocks.is_empty() {
            draw_row(
                cache,
                &row.text_blocks,
                &block_paint,
                [cell_width, cell_height],
                row_top,
                |quad| {
                    let (layer, kind) = match quad.kind {
                        QuadKind::Glyph(kind, page) => {
                            (Layer::Text, BatchKind::Atlas { kind, page })
                        }
                        QuadKind::Cell => (Layer::Text, BatchKind::Solid),
                        QuadKind::Decoration => (Layer::Background, BatchKind::Solid),
                        QuadKind::Strike => (Layer::Overlay, BatchKind::Solid),
                    };
                    items.push((
                        layer,
                        kind,
                        Instance {
                            position: quad.position,
                            size: quad.size,
                            uv: quad.uv,
                            color: quad.color,
                        },
                    ));
                },
            );
        }

        geometry.bg_row_count =
            geometry.bg_row_count - u16::from(had_background) + u16::from(has_background);
        geometry.rows[y as usize] = RowGeometry {
            items,
            has_background,
        };
    }

    // Default cells keep the pane clear. Release the bitmap once the last
    // explicit fill or highlight is gone.
    if geometry.bg_row_count == 0 && !bg_cells.is_empty() {
        *bg_cells = Vec::new();
    }

    let mut cursor_items = Vec::new();
    if let Some(cursor) = cursor {
        cursor.push_items(&mut cursor_items);
    }
    geometry.cursor = cursor;
    assemble_pane_geometry(geometry, &cursor_items);

    collect_atlas_damage(pending_uploads, cache);

    Ok(())
}

/// Append a cached pane's geometry to the frame.
fn append_cached(frame: &mut TextFrame, geometry: &PaneGeometry) -> PaneDraw {
    let bg_index = (!geometry.bg_cells.is_empty()).then(|| {
        let index = frame.frame_bgs.len();
        frame.frame_bgs.push(geometry.bg_cells.clone());
        index
    });
    let base = frame.instances.len() as u32;
    let batch_start = frame.batches.len();
    frame.instances.extend_from_slice(&geometry.instances);
    for batch in &geometry.batches {
        frame.batches.push(Batch {
            start: batch.start + base,
            ..*batch
        });
    }
    PaneDraw {
        batch_range: batch_start..frame.batches.len(),
        cursor: geometry.cursor.map(CursorState::drawn),
        bg_index,
        bg_cols: geometry.cols,
        bg_rows: geometry.row_count,
        cell_size: geometry.cell_size,
    }
}

/// Append a freshly built pane to the frame.
fn append_geometry(frame: &mut TextFrame, geometry: PaneGeometry) -> PaneDraw {
    let bg_index = (!geometry.bg_cells.is_empty()).then(|| {
        let index = frame.frame_bgs.len();
        frame.frame_bgs.push(geometry.bg_cells);
        index
    });
    let base = frame.instances.len() as u32;
    let batch_start = frame.batches.len();
    frame.instances.extend_from_slice(&geometry.instances);
    for batch in &geometry.batches {
        frame.batches.push(Batch {
            start: batch.start + base,
            ..*batch
        });
    }
    PaneDraw {
        batch_range: batch_start..frame.batches.len(),
        cursor: geometry.cursor.map(CursorState::drawn),
        bg_index,
        bg_cols: geometry.cols,
        bg_rows: geometry.row_count,
        cell_size: geometry.cell_size,
    }
}

fn collect_atlas_damage(pending: &mut Vec<(AtlasKind, u32, DirtyRegion)>, cache: &mut GlyphCache) {
    for (kind, page, region) in cache.take_dirty() {
        if let Some((_, _, dirty)) = pending
            .iter_mut()
            .find(|(k, p, _)| *k == kind && *p == page)
        {
            *dirty = dirty.union(region);
        } else {
            pending.push((kind, page, region));
        }
    }
}

/// Encode the background kind in A; shader mode 4 resolves the actual opacity.
const fn cell_background(color: RGB, explicit: bool, highlighted: bool) -> [u8; 4] {
    if highlighted {
        rgba(color, 255)
    } else if explicit {
        rgba(color, 1)
    } else {
        [0; 4]
    }
}

/// Style colors before inversion and selection, retaining an explicit background.
fn style_colors(
    state: &RenderState,
    colors: &ColorConfig,
    style: Style,
    raw: &PageCell,
) -> (RGB, Option<RGB>) {
    let bg = style.bg(raw, &state.colors.palette);
    let fg = style.fg(Fg {
        default: state.colors.foreground,
        palette: &state.colors.palette,
        bold: colors.bold,
    });
    (fg, bg)
}

/// Convert a `0.0..=1.0` opacity to an 8-bit alpha.
fn unit_alpha(opacity: f32) -> u8 {
    (opacity.clamp(0.0, 1.0) * 255.0).round() as u8
}

const fn cell_color(
    runtime: CellColorOverride,
    configured: Option<CellColor>,
    dynamic: CellColor,
) -> Option<CellColor> {
    match runtime {
        CellColorOverride::Default => configured,
        CellColorOverride::Rgb(rgb) => Some(CellColor::Rgb(rgb)),
        CellColorOverride::Dynamic => Some(dynamic),
    }
}

const fn rgba(color: RGB, alpha: u8) -> [u8; 4] {
    [color.r, color.g, color.b, alpha]
}

fn assemble_pane_geometry(
    geometry: &mut PaneGeometry,
    cursor_items: &[(Layer, BatchKind, Instance)],
) {
    let mut builders: Vec<BatchBuilder> = Vec::new();
    for row in &geometry.rows {
        for &(layer, kind, instance) in &row.items {
            let index = builder_index(&mut builders, layer, kind);
            builders[index].instances.push(instance);
        }
    }
    for &(layer, kind, instance) in cursor_items {
        let index = builder_index(&mut builders, layer, kind);
        builders[index].instances.push(instance);
    }
    builders.sort_by_key(|builder| {
        (
            builder.layer as u8,
            match builder.kind {
                BatchKind::Atlas { kind, .. } => match kind {
                    AtlasKind::Alpha => 0u8,
                    AtlasKind::Color => 1u8,
                },
                BatchKind::Solid | BatchKind::OpaqueSolid => 2u8,
            },
            match builder.kind {
                BatchKind::Atlas { page, .. } => page,
                BatchKind::Solid | BatchKind::OpaqueSolid => 0,
            },
        )
    });

    geometry.instances.clear();
    geometry.batches.clear();
    for builder in builders {
        let start = geometry.instances.len() as u32;
        let count = builder.instances.len() as u32;
        if count == 0 {
            continue;
        }
        geometry.instances.extend_from_slice(&builder.instances);
        geometry.batches.push(Batch {
            layer: builder.layer,
            kind: builder.kind,
            start,
            count,
        });
    }
}

const fn solid_instance(position: [f32; 2], size: [f32; 2], color: [u8; 4]) -> Instance {
    Instance {
        position,
        size,
        uv: [0.0, 0.0, 1.0, 1.0],
        color,
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct CellGlyphPaint {
    fg: [u8; 4],
    selected: bool,
    cursor_block: bool,
}

#[derive(Default)]
struct CellGlyphRun {
    text: String,
    start: usize,
    style: Style,
    paint: CellGlyphPaint,
}

impl CellGlyphRun {
    fn flush(
        &mut self,
        cache: &mut GlyphCache,
        [cell_width, baseline]: [f32; 2],
        items: &mut Vec<(Layer, BatchKind, Instance)>,
    ) {
        if self.text.is_empty() {
            return;
        }
        let style = crate::font::Attributes::from(self.style);
        let cell_x_offset = cache.metrics().cell_x_offset();
        if self.text.len() == 1
            && !cache.has_terminal_features()
            && let Some(glyph) =
                cache.simple_glyph_region(char::from(self.text.as_bytes()[0]), style)
        {
            push_simple_glyph(
                glyph,
                self.start as f32 * cell_width,
                baseline,
                glyph_x_offset(cell_x_offset, 1),
                self.paint.fg,
                items,
            );
            self.text.clear();
            return;
        }
        let anchor = [self.start as f32 * cell_width, baseline];
        // Printable ASCII is the common case. Cached runs skip face parsing
        // and shaping for text that has already been drawn.
        if let Some(runs) = cache.shape_ascii_cached(&self.text, style) {
            position_cell_run(
                cache,
                &runs,
                style,
                anchor,
                cell_width,
                self.paint.fg,
                items,
            );
        } else {
            let runs = cache.shape_terminal(&self.text, style);
            position_cell_run(
                cache,
                &runs,
                style,
                anchor,
                cell_width,
                self.paint.fg,
                items,
            );
        }
        self.text.clear();
    }
}

fn push_terminal_glyphs(
    cache: &mut GlyphCache,
    run: Option<&mut CellGlyphRun>,
    cell: &RenderCell<'_>,
    x: usize,
    [cell_width, baseline]: [f32; 2],
    paint: CellGlyphPaint,
    items: &mut Vec<(Layer, BatchKind, Instance)>,
) {
    if let Some(run) = run {
        // One byte per cell keeps HarfBuzz's cluster indices directly mapped
        // to grid columns. Wide cells and graphemes keep their cell shaper.
        let codepoint = cell.raw.codepoint();
        if (0x21..=0x7e).contains(&codepoint)
            && cell.raw.wide() == Wide::Narrow
            && cell.grapheme.is_empty()
        {
            if !run.text.is_empty()
                && (x != run.start + run.text.len()
                    || run.style != cell.style
                    || run.paint != paint)
            {
                run.flush(cache, [cell_width, baseline], items);
            }
            if run.text.is_empty() {
                run.start = x;
                run.style = cell.style;
                run.paint = paint;
            }
            run.text.push(char::from(codepoint as u8));
            return;
        }
        run.flush(cache, [cell_width, baseline], items);
    }
    push_cell_glyphs(
        cache,
        cell,
        [x as f32 * cell_width, baseline],
        cell_width,
        paint.fg,
        items,
    );
}

fn push_cell_glyphs(
    cache: &mut GlyphCache,
    cell: &RenderCell<'_>,
    [cell_origin_x, baseline]: [f32; 2],
    cell_width: f32,
    fg: [u8; 4],
    items: &mut Vec<(Layer, BatchKind, Instance)>,
) {
    if cell.raw.codepoint() == crate::terminal::kitty::graphics_unicode::PLACEHOLDER {
        return;
    }
    let style = crate::font::Attributes::from(cell.style);
    let metrics = *cache.metrics();
    let width_cells = if matches!(cell.raw.wide(), Wide::Wide) {
        2
    } else {
        1
    };
    // OSC 66 can store a naturally wide grapheme in one grid cell. Infer that
    // width override from the stored shape and keep it inside its cell.
    let fit = cell.raw.wide() == Wide::Narrow && {
        use crate::terminal::unicode;
        let cp = cell.raw.codepoint();
        if cell.grapheme.is_empty() {
            cp > 0xff && unicode::width_standalone(cp) > 1
        } else {
            let mut cps = Vec::with_capacity(1 + cell.grapheme.len());
            cps.push(cp);
            cps.extend_from_slice(cell.grapheme);
            unicode::grapheme_width(&cps).width > 1
        }
    };
    // A fitted glyph is scaled to the full cell width, so it is already
    // centered and must not receive the adjustment offset again.
    let x_offset = if fit {
        0.0
    } else {
        glyph_x_offset(metrics.cell_x_offset(), width_cells)
    };

    // Fast path: one codepoint and no combining marks.
    if !fit
        && !cache.has_terminal_features()
        && cell.grapheme.is_empty()
        && let Some(ch) = char::from_u32(cell.raw.codepoint())
        && ch != '\0'
        && ch != ' '
        && let Some(glyph) = cache.simple_glyph_region(ch, style)
    {
        push_simple_glyph(glyph, cell_origin_x, baseline, x_offset, fg, items);
        return;
    }

    let runs = cell_shaped_runs(cache, cell);
    let first_instance = items.len();
    position_glyph_runs(
        |face, id| cache.glyph(face, id, style),
        &runs,
        [cell_origin_x, baseline],
        None,
        x_offset,
        fg,
        |kind, instance| {
            items.push((Layer::Text, kind, instance));
        },
    );
    if fit {
        let cells = &mut items[first_instance..];
        let left = cells.iter().fold(cell_origin_x, |left, (_, _, instance)| {
            left.min(instance.position[0])
        });
        let right = cells
            .iter()
            .fold(cell_origin_x + cell_width, |right, (_, _, instance)| {
                right.max(instance.position[0] + instance.size[0])
            });
        let scale = cell_width / (right - left);
        for (_, _, instance) in cells {
            instance.position[0] = cell_origin_x + (instance.position[0] - left) * scale;
            instance.size[0] *= scale;
        }
    }
}

fn push_simple_glyph(
    glyph: crate::font::SimpleGlyph,
    x: f32,
    baseline: f32,
    x_offset: f32,
    color: [u8; 4],
    items: &mut Vec<(Layer, BatchKind, Instance)>,
) {
    items.push((
        Layer::Text,
        BatchKind::Atlas {
            kind: glyph.kind,
            page: glyph.page,
        },
        Instance {
            position: [
                x.round() + glyph.left + x_offset,
                baseline.round() - glyph.top,
            ],
            size: glyph.size,
            uv: glyph.uv,
            color,
        },
    ));
}

/// Scale glyph quads about the top-left of their grid allocation. Grid
/// backgrounds, selection, and cursor geometry remain at the original size.
fn scale_cell_glyphs(
    items: &mut [(Layer, BatchKind, Instance)],
    origin: [f32; 2],
    cell: [f32; 2],
    size: FractionalSize,
) {
    let scale = size.factor();
    let align = alignment(size);
    let target = [
        origin[0] + cell[0] * (1.0 - scale) * align[0],
        origin[1] + cell[1] * (1.0 - scale) * align[1],
    ];
    transform_glyphs(items, origin, target, [scale; 2]);
}

fn transform_glyphs(
    items: &mut [(Layer, BatchKind, Instance)],
    origin: [f32; 2],
    target: [f32; 2],
    scale: [f32; 2],
) {
    for (_, _, glyph) in items {
        for axis in 0..2 {
            glyph.position[axis] =
                target[axis] + (glyph.position[axis] - origin[axis]) * scale[axis];
            glyph.size[axis] *= scale[axis];
        }
    }
}

fn position_cell_run(
    cache: &mut GlyphCache,
    runs: &[ShapedRun],
    style: crate::font::Attributes,
    anchor: [f32; 2],
    cell_width: f32,
    color: [u8; 4],
    items: &mut Vec<(Layer, BatchKind, Instance)>,
) {
    let cell_x_offset = cache.metrics().cell_x_offset();
    position_glyph_runs(
        |face, id| cache.glyph(face, id, style),
        runs,
        anchor,
        Some(cell_width),
        cell_x_offset,
        color,
        |kind, instance| items.push((Layer::Text, kind, instance)),
    );
}

/// In grid mode, `x_offset` is applied per grid column and each glyph's span
/// is derived from its cluster; otherwise it is a fixed offset for the cell.
fn position_glyph_runs<'a>(
    mut glyph_region: impl FnMut(crate::font::FaceId, u16) -> Option<crate::font::AtlasRegion>,
    runs: impl IntoIterator<Item = &'a ShapedRun>,
    anchor: [f32; 2],
    grid_width: Option<f32>,
    x_offset: f32,
    color: [u8; 4],
    mut push: impl FnMut(BatchKind, Instance),
) {
    let [mut pen_x, baseline] = anchor;
    let mut cluster = None;
    let fixed_offset = x_offset;
    for run in runs {
        for (index, glyph) in run.glyphs.iter().enumerate() {
            if let Some(cell_width) = grid_width
                && cluster != Some(glyph.cluster)
            {
                cluster = Some(glyph.cluster);
                pen_x = anchor[0] + glyph.cluster as f32 * cell_width;
            }
            let offset = if grid_width.is_some() {
                // A ligature spans until the next cluster (or the end of the
                // shaped text); otherwise the caller supplies a fixed offset.
                let end = run.glyphs[index + 1..]
                    .iter()
                    .find(|next| next.cluster > glyph.cluster)
                    .map_or_else(
                        || u32::try_from(run.byte_range.end).unwrap_or(u32::MAX),
                        |next| next.cluster,
                    );
                glyph_x_offset(x_offset, end.saturating_sub(glyph.cluster).max(1))
            } else {
                fixed_offset
            };
            if let Some(region) = glyph_region(run.face, glyph.glyph_id) {
                push(
                    BatchKind::Atlas {
                        kind: region.kind,
                        page: region.page,
                    },
                    Instance {
                        position: [
                            (pen_x + glyph.x_offset).round() + region.left as f32 + offset,
                            (baseline - glyph.y_offset).round() - region.top as f32,
                        ],
                        size: [region.width as f32, region.height as f32],
                        uv: region.uv(),
                        color,
                    },
                );
            }
            pen_x += glyph.x_advance;
        }
    }
}

fn builder_index(builders: &mut Vec<BatchBuilder>, layer: Layer, kind: BatchKind) -> usize {
    match builders
        .iter()
        .position(|builder| builder.layer == layer && builder.kind == kind)
    {
        Some(index) => index,
        None => {
            builders.push(BatchBuilder {
                layer,
                kind,
                instances: Vec::new(),
            });
            builders.len() - 1
        }
    }
}

/// Bar cursor width in pixels.
const BAR_WIDTH: f32 = 2.0;
/// Underline cursor thickness in pixels.
const UNDERLINE_THICKNESS: f32 = 2.0;

#[derive(Clone, Copy, PartialEq)]
struct CursorState {
    /// Visible cells covered by the cursor: left, top, right, bottom.
    bounds: [u16; 4],
    style: cursor::Style,
    color: [u8; 4],
    text_color: Option<CellColor>,
    cell_width: f32,
    cell_height: f32,
    /// Blink phase suppresses drawing while keeping trail geometry.
    hidden: bool,
}

impl CursorState {
    fn new(
        state: &RenderState,
        colors: &ColorConfig,
        [cell_width, cell_height]: [f32; 2],
        focused: bool,
    ) -> Option<Self> {
        if !focused || !state.cursor.visible {
            return None;
        }
        let viewport = state.cursor.viewport?;
        let width_cells = if viewport.wide_tail || matches!(state.cursor.cell.wide(), Wide::Wide) {
            2
        } else {
            1
        };
        let x = if viewport.wide_tail {
            viewport.x.saturating_sub(1)
        } else {
            viewport.x
        };
        let color = state.colors.cursor.unwrap_or_else(|| {
            colors
                .cursor_color
                .map_or(state.colors.foreground, |color| {
                    let style = state.cursor.style;
                    let (fg, bg) = style_colors(state, colors, style, &state.cursor.cell);
                    let bg = bg.unwrap_or(state.colors.background);
                    color.resolve(fg, bg, style.inverse())
                })
        });
        let style = state.cursor.visual_style;
        let text_color = if style == cursor::Style::Block {
            cell_color(
                state.colors.cursor_text,
                colors.cursor_text,
                CellColor::CellBackground,
            )
        } else {
            None
        };
        let bounds = state.cursor.text_block.unwrap_or([
            x,
            viewport.y,
            x.saturating_add(width_cells),
            viewport.y.saturating_add(1),
        ]);
        Some(Self {
            bounds,
            style,
            color: rgba(color, unit_alpha(colors.cursor_opacity)),
            text_color,
            cell_width,
            cell_height,
            hidden: state.cursor.blinking && state.blink_hidden,
        })
    }

    fn is_block(&self) -> bool {
        self.style == cursor::Style::Block && !self.hidden
    }

    fn covers_row(&self, y: u32) -> bool {
        (u32::from(self.bounds[1])..u32::from(self.bounds[3])).contains(&y)
    }

    fn covers(&self, x: u32, y: u32) -> bool {
        self.covers_row(y) && (u32::from(self.bounds[0])..u32::from(self.bounds[2])).contains(&x)
    }

    fn grid_rect(&self) -> [f32; 4] {
        let [left, top, right, bottom] = self.bounds.map(f32::from);
        [
            left * self.cell_width,
            top * self.cell_height,
            right * self.cell_width,
            bottom * self.cell_height,
        ]
    }

    /// The bounding rectangle of what [`Self::push_items`] draws.
    fn drawn(self) -> DrawnCursor {
        let [x, y, right, bottom] = self.grid_rect();
        let width = right - x;
        let height = bottom - y;
        let rect = match self.style {
            cursor::Style::Block | cursor::Style::BlockHollow => [x, y, right, bottom],
            cursor::Style::Bar => [x, y, x + BAR_WIDTH.min(width), bottom],
            cursor::Style::Underline => {
                let thickness = UNDERLINE_THICKNESS.min(height);
                [x, bottom - thickness, right, bottom]
            }
        };
        DrawnCursor {
            rect,
            color: [self.color[0], self.color[1], self.color[2]],
        }
    }

    fn push_items(&self, items: &mut Vec<(Layer, BatchKind, Instance)>) {
        if self.hidden {
            return;
        }
        let [x, y, right, bottom] = self.grid_rect();
        let width = right - x;
        let height = bottom - y;

        match self.style {
            cursor::Style::Block => {
                items.push((
                    Layer::Background,
                    BatchKind::Solid,
                    solid_instance([x, y], [width, height], self.color),
                ));
            }
            cursor::Style::BlockHollow => {
                let thickness = 1.0;
                items.push((
                    Layer::Overlay,
                    BatchKind::Solid,
                    solid_instance([x, y], [width, thickness], self.color),
                ));
                items.push((
                    Layer::Overlay,
                    BatchKind::Solid,
                    solid_instance([x, y + height - thickness], [width, thickness], self.color),
                ));
                items.push((
                    Layer::Overlay,
                    BatchKind::Solid,
                    solid_instance([x, y], [thickness, height], self.color),
                ));
                items.push((
                    Layer::Overlay,
                    BatchKind::Solid,
                    solid_instance([x + width - thickness, y], [thickness, height], self.color),
                ));
            }
            cursor::Style::Bar => {
                items.push((
                    Layer::Overlay,
                    BatchKind::Solid,
                    solid_instance([x, y], [BAR_WIDTH.min(width), height], self.color),
                ));
            }
            cursor::Style::Underline => {
                let thickness = UNDERLINE_THICKNESS.min(height);
                items.push((
                    Layer::Overlay,
                    BatchKind::Solid,
                    solid_instance([x, y + height - thickness], [width, thickness], self.color),
                ));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::font::FontStack;
    use crate::terminal::terminal::{Options, Terminal};

    fn geometry_for(family: &str, ligatures: bool, text: &str) -> Vec<Instance> {
        let mut terminal = Terminal::init(Options {
            cols: 20,
            rows: 2,
            ..Options::default()
        })
        .unwrap();
        let mut stream = unsafe { terminal.vt_stream() };
        stream.next_slice_with(text.as_bytes(), &mut terminal);
        let mut state = RenderState::new();
        state.update(&mut terminal);
        let mut cache =
            GlyphCache::new(FontStack::load_with_ligatures(Some(family), 16.0, ligatures).unwrap());
        cache.set_terminal_shaping(ligatures, &[]);
        let geometry = build_pane_geometry(
            &mut cache,
            &state,
            &ColorConfig::default(),
            false,
            &mut Vec::new(),
            1.0,
            false,
        )
        .unwrap();
        geometry.rows[0]
            .items
            .iter()
            .filter(|(layer, _, _)| *layer == Layer::Text)
            .map(|(_, _, inst)| *inst)
            .collect()
    }

    fn state_for(text: &str) -> RenderState {
        let mut terminal = Terminal::init(Options {
            cols: 20,
            rows: 2,
            ..Options::default()
        })
        .unwrap();
        let mut stream = unsafe { terminal.vt_stream() };
        stream.next_slice_with(text.as_bytes(), &mut terminal);
        let mut state = RenderState::new();
        state.update(&mut terminal);
        state
    }

    #[test]
    fn blinking_cursor_keeps_trail_geometry_but_skips_drawing() {
        use crate::terminal::render::CursorViewport;

        let mut state = RenderState::new();
        state.cursor.viewport = Some(CursorViewport {
            x: 1,
            y: 1,
            wide_tail: false,
        });
        state.cursor.blinking = true;
        let colors = ColorConfig::default();
        let visible = CursorState::new(&state, &colors, [8.0, 16.0], true).unwrap();
        let mut items = Vec::new();
        visible.push_items(&mut items);
        assert!(!items.is_empty());
        assert!(visible.is_block());

        state.blink_hidden = true;
        let hidden = CursorState::new(&state, &colors, [8.0, 16.0], true).unwrap();
        let mut items = Vec::new();
        hidden.push_items(&mut items);
        assert!(items.is_empty());
        assert!(!hidden.is_block());
        assert_eq!(hidden.drawn(), visible.drawn());
    }

    #[test]
    fn blink_hidden_cursor_restores_cell_colors_and_preserves_trail_rect() {
        use crate::terminal::ansi::CursorStyle;

        let mut terminal = Terminal::init(Options {
            cols: 8,
            rows: 2,
            ..Options::default()
        })
        .unwrap();
        terminal.set_cursor_style(CursorStyle::BlinkingBlock);
        let mut stream = unsafe { terminal.vt_stream() };
        stream.next_slice_with(b"A\x1b[1;1H", &mut terminal);
        let mut state = RenderState::new();
        state.update(&mut terminal);
        state.clean();
        let colors = ColorConfig {
            cursor_text: Some(CellColor::Rgb(RGB::new(10, 11, 12))),
            ..Default::default()
        };
        let mut cache = GlyphCache::new(FontStack::load(None, 16.0).unwrap());
        let mut geometry = build_pane_geometry(
            &mut cache,
            &state,
            &colors,
            true,
            &mut Vec::new(),
            1.0,
            false,
        )
        .unwrap();
        let glyph_color = |geometry: &PaneGeometry| {
            geometry.rows[0]
                .items
                .iter()
                .find(|(layer, _, _)| *layer == Layer::Text)
                .unwrap()
                .2
                .color
        };
        let cursor = geometry.cursor.unwrap();
        assert_eq!(glyph_color(&geometry), [10, 11, 12, 255]);

        state.blink_hidden = true;
        fill_pane_geometry(
            &mut cache,
            &state,
            &colors,
            true,
            &mut geometry,
            &mut Vec::new(),
            false,
            1.0,
            false,
        )
        .unwrap();
        assert_eq!(glyph_color(&geometry), rgba(state.colors.foreground, 255));
        assert_eq!(geometry.cursor.unwrap().drawn(), cursor.drawn());
        let mut items = Vec::new();
        geometry.cursor.unwrap().push_items(&mut items);
        assert!(items.is_empty());

        state.blink_hidden = false;
        fill_pane_geometry(
            &mut cache,
            &state,
            &colors,
            true,
            &mut geometry,
            &mut Vec::new(),
            false,
            1.0,
            false,
        )
        .unwrap();
        assert_eq!(glyph_color(&geometry), [10, 11, 12, 255]);
    }

    #[test]
    fn skipped_submission_preserves_atlas_damage_across_rebuilds() {
        let mut cache = GlyphCache::new(FontStack::load(None, 16.).unwrap());
        let mut panes = PaneCache::new();
        panes.cache_enabled = true;
        let region = DirtyRegion {
            x: 1,
            y: 2,
            width: 3,
            height: 4,
        };
        let damage = (AtlasKind::Alpha, 0, region);
        panes.frame.pending_uploads.push(damage);
        for _ in 0..2 {
            build_frame(
                &mut panes,
                &mut cache,
                &[],
                &ColorConfig::default(),
                12.,
                1.,
                1.,
                false,
            )
            .unwrap();
            assert_eq!(panes.frame.pending_uploads, [damage]);
        }
        let bg = Arc::new(vec![[0; 4]; 100]);
        panes.frame.frame_bgs.push(bg.clone());
        panes.invalidate_geometry();
        assert_eq!(Arc::strong_count(&bg), 1);
        assert_eq!(panes.frame.pending_uploads, [damage]);
    }

    #[test]
    fn osc_text_sizing_clips_and_follows_the_visible_rows() {
        let mut terminal = Terminal::init(Options {
            cols: 12,
            rows: 4,
            ..Options::default()
        })
        .unwrap();
        // SAFETY: the terminal stays alive; the stream rebinds it for each feed.
        let mut stream = unsafe { terminal.vt_stream() };
        stream.next_slice_with(
            b"\x1b[1;2H\x1b]66;s=3:w=1;M\x07\x1b[2;8H\x1b]66;s=3:w=1:x=1:y=1:c=1:r=1;M\x1b\\",
            &mut terminal,
        );
        let mut state = RenderState::new();
        let mut cache = GlyphCache::new(FontStack::load(None, 16.0).unwrap());
        let colors = ColorConfig::default();
        let mut build = |state: &RenderState, focused| {
            build_pane_geometry(
                &mut cache,
                state,
                &colors,
                focused,
                &mut Vec::new(),
                1.0,
                false,
            )
            .unwrap()
        };
        state.update(&mut terminal);
        let original = build(&state, false);
        let [w, h] = original.cell_size;
        assert_eq!(original.rows[1].items.len(), 2);
        // The part repeats the second column of the full glyph's second row,
        // moved to its own cell.
        let full = original.rows[1].items[0].2;
        let mut expected = full;
        assert!(crate::renderer::text_sizing::clip_quad(
            &mut expected.position,
            &mut expected.size,
            &mut expected.uv,
            [2.0 * w, h, 3.0 * w, 2.0 * h]
        ));
        expected.position[0] += 5.0 * w;
        let partial = original.rows[1]
            .items
            .iter()
            .map(|item| item.2)
            .find(|instance| instance.position[0] > 6.0 * w)
            .expect("partial glyph");
        assert_eq!(partial.position, expected.position);
        assert_eq!(partial.size, expected.size);
        for (a, b) in partial.uv.into_iter().zip(expected.uv) {
            assert!((a - b).abs() <= f32::EPSILON);
        }
        assert!(partial.size[0] < full.size[0]);

        // Scrolling the anchor row away keeps the lower rows at the same look.
        stream.next_slice_with(b"\x1b[4;1H\n\x1b[1;2H", &mut terminal);
        state.update(&mut terminal);
        let scrolled = build(&state, false);
        for (before, after) in original.rows[1..3].iter().zip(&scrolled.rows[..2]) {
            assert_eq!(before.items.len(), after.items.len());
            for ((_, _, old), (_, _, new)) in before.items.iter().zip(&after.items) {
                assert_eq!(new.position, [old.position[0], old.position[1] - h]);
                assert_eq!(new.size, old.size);
                assert_eq!(new.uv, old.uv);
            }
        }

        state.cursor.visual_style = cursor::Style::Block;
        assert_eq!(
            build(&state, true).cursor.unwrap().drawn().rect,
            [w, 0.0, 4.0 * w, 2.0 * h]
        );
    }

    #[test]
    fn patched_pane_matches_full_rebuild() {
        let mut cache = GlyphCache::new(FontStack::load_with_ligatures(None, 16.0, false).unwrap());
        let colors = ColorConfig::default();
        let first = state_for("aaa\r\nbbb");
        let mut second = state_for("AAA\r\nbbb");
        // Only the first viewport row changed; the cache must reuse row 1.
        second.dirty = Dirty::Partial;
        let start = second.viewport_start();
        for (index, row) in second.row_data[start..].iter_mut().enumerate() {
            row.dirty = index == 0;
        }

        let mut begin = Vec::new();
        let mut geometry =
            build_pane_geometry(&mut cache, &first, &colors, false, &mut begin, 1.0, false)
                .unwrap();
        patch_pane_geometry(
            &mut cache,
            &second,
            &colors,
            false,
            &mut geometry,
            &mut begin,
            1.0,
            false,
        )
        .unwrap();
        let full = build_pane_geometry(
            &mut cache,
            &second,
            &colors,
            false,
            &mut Vec::new(),
            1.0,
            false,
        )
        .unwrap();

        let key = |geometry: &PaneGeometry| {
            let instances: Vec<_> = geometry
                .instances
                .iter()
                .map(|instance| {
                    (
                        instance.position,
                        instance.size,
                        instance.uv,
                        instance.color,
                    )
                })
                .collect();
            let batches: Vec<_> = geometry
                .batches
                .iter()
                .map(|batch| (batch.layer, batch.kind, batch.start, batch.count))
                .collect();
            (
                instances,
                batches,
                geometry.bg_cells.as_slice().to_vec(),
                geometry.bg_row_count,
                geometry.cols,
                geometry.row_count,
                geometry.cell_size,
            )
        };
        assert_eq!(key(&geometry), key(&full));
    }

    /// First candidate family installed on this machine whose shaping of
    /// "->" differs from its cmap glyphs, if any.
    fn ligating_family() -> Option<&'static str> {
        [
            "CaskaydiaCove Nerd Font Mono",
            "Cascadia Code",
            "FiraCode Nerd Font Mono",
            "JetBrains Mono",
            "Fira Code",
        ]
        .into_iter()
        .find(|family| {
            let Ok(mut stack) = FontStack::load(Some(family), 16.0) else {
                return false;
            };
            let primary = stack.primary_face().id;
            let (Some(minus), Some(gt)) =
                (stack.glyph_id(primary, '-'), stack.glyph_id(primary, '>'))
            else {
                return false;
            };
            let runs = stack.shape("->");
            let glyphs: Vec<u16> = runs
                .iter()
                .flat_map(|run| run.glyphs.iter().map(|glyph| glyph.glyph_id))
                .collect();
            glyphs != [minus, gt]
        })
    }

    #[test]
    fn linux_pane_shapes_ligatures_across_cells() {
        let Some(family) = ligating_family() else {
            return;
        };
        let key = |instances: &[Instance]| {
            instances
                .iter()
                .map(|instance| (instance.position, instance.size, instance.uv))
                .collect::<Vec<_>>()
        };
        let without = geometry_for(family, false, "a->b x==y");
        let with = geometry_for(family, true, "a->b x==y");
        assert_ne!(
            key(&with),
            key(&without),
            "{family} has ligatures, so enabling them on Linux must change the shaped glyphs",
        );
    }

    #[test]
    fn adjusted_cell_width_offsets_runs_and_spanning_glyphs() {
        use crate::font::{AtlasKind, AtlasRegion, FaceId, ShapedGlyph, ShapedRun};

        let region = AtlasRegion {
            page: 0,
            x: 0,
            y: 0,
            width: 4,
            height: 4,
            left: 1,
            top: 1,
            kind: AtlasKind::Alpha,
        };
        let place = |run: &ShapedRun, grid_width: Option<f32>, x_offset: f32| {
            let mut positions = Vec::new();
            position_glyph_runs(
                |_, _| Some(region),
                std::iter::once(run),
                [0.0, 10.0],
                grid_width,
                x_offset,
                [255; 4],
                |_, instance| positions.push(instance.position),
            );
            positions
        };
        let glyph = |cluster, x_advance| ShapedGlyph {
            glyph_id: 1,
            cluster,
            x_advance,
            x_offset: 0.0,
            y_offset: 0.0,
        };
        let run = |byte_range, glyphs| ShapedRun {
            face: FaceId(0),
            byte_range,
            glyphs,
        };

        let regular = run(0..3, vec![glyph(0, 10.0), glyph(1, 10.0), glyph(2, 10.0)]);
        assert_eq!(
            place(&regular, Some(10.0), 1.0),
            [[2.0, 9.0], [12.0, 9.0], [22.0, 9.0]]
        );

        let ligature = run(0..3, vec![glyph(0, 20.0), glyph(2, 10.0)]);
        assert_eq!(place(&ligature, Some(10.0), 1.0), [[3.0, 9.0], [22.0, 9.0]]);

        let spanning = run(0..3, vec![glyph(0, 30.0)]);
        assert_eq!(place(&spanning, Some(10.0), 1.0), [[4.0, 9.0]]);

        let negative = run(0..2, vec![glyph(0, 10.0), glyph(1, 10.0)]);
        assert_eq!(
            place(&negative, Some(10.0), -0.5),
            [[0.0, 9.0], [10.0, 9.0]]
        );

        let wide = run(0..2, vec![glyph(0, 10.0), glyph(0, 3.0)]);
        assert_eq!(place(&wide, None, 2.0), [[3.0, 9.0], [13.0, 9.0]]);
    }

    #[test]
    fn simple_glyph_offset_is_applied_after_pixel_rounding() {
        let glyph = crate::font::SimpleGlyph {
            kind: AtlasKind::Alpha,
            page: 0,
            uv: [0.0, 0.0, 1.0, 1.0],
            size: [4.0, 4.0],
            left: 1.0,
            top: 1.0,
        };
        let position = |x_offset| {
            let mut items = Vec::new();
            push_simple_glyph(glyph, 10.0, 20.0, x_offset, [255; 4], &mut items);
            items[0].2.position
        };
        assert_eq!(position(0.0), [11.0, 19.0]);
        assert_eq!(position(2.0), [13.0, 19.0]);
    }

    #[test]
    fn adjusted_cell_width_centers_text_without_shifting_cell_art() {
        let mut config = crate::config::Config::default();
        config.load_str("[font.adjust]\ncell_width = '2'\n", None);
        assert!(config.diagnostics().is_empty());
        let options = crate::font::FaceOptions::from(&config.font);
        let mut adjusted =
            GlyphCache::new(FontStack::load_configured(None, 16.0, false, &options).unwrap());
        let mut plain = GlyphCache::new(FontStack::load(None, 16.0).unwrap());
        plain.set_terminal_shaping(true, &[]);
        adjusted.set_terminal_shaping(true, &[]);
        let base_width = plain.metrics().cell_width as f32;
        let width = adjusted.metrics().cell_width as f32;
        let offset = adjusted.metrics().cell_x_offset();
        assert_eq!(width - base_width, 2.0);
        assert_eq!(offset, 1.0);

        let build = |cache: &mut GlyphCache, text: &str| {
            let state = state_for(text);
            build_pane_geometry(
                cache,
                &state,
                &ColorConfig::default(),
                false,
                &mut Vec::new(),
                1.0,
                false,
            )
            .unwrap()
        };
        let base = build(&mut plain, "AA─▀");
        let shifted = build(&mut adjusted, "AA─▀");
        let items = |geometry: &PaneGeometry, atlas: bool| {
            let mut items = geometry.rows[0]
                .items
                .iter()
                .filter(|(layer, kind, _)| {
                    *layer == Layer::Text && matches!(kind, BatchKind::Atlas { .. }) == atlas
                })
                .map(|(_, _, instance)| *instance)
                .collect::<Vec<_>>();
            items.sort_by(|a, b| a.position[0].total_cmp(&b.position[0]));
            items
        };
        let base_glyphs = items(&base, true);
        let shifted_glyphs = items(&shifted, true);
        assert_eq!(base_glyphs.len(), 2);
        assert_eq!(shifted_glyphs.len(), 2);
        assert_eq!(
            shifted_glyphs[0].position[0],
            base_glyphs[0].position[0] + offset
        );
        assert_eq!(
            shifted_glyphs[1].position[0] - shifted_glyphs[0].position[0],
            width
        );
        let base_art = items(&base, false);
        let shifted_art = items(&shifted, false);
        assert_eq!(base_art.len(), 2);
        assert_eq!(shifted_art.len(), 2);
        assert_eq!(shifted_art[0].position[0], 2.0 * width);
        assert_eq!(shifted_art[0].size[0], width);
        assert_eq!(shifted_art[1].position[0], 3.0 * width);
        assert_eq!(shifted_art[1].size[0], width);

        let wide = |cache: &mut GlyphCache| {
            let state = state_for("界");
            build_pane_geometry(
                cache,
                &state,
                &ColorConfig::default(),
                false,
                &mut Vec::new(),
                1.0,
                false,
            )
            .unwrap()
        };
        let base = wide(&mut plain);
        let shifted = wide(&mut adjusted);
        let position = |geometry: &PaneGeometry| {
            geometry.rows[0]
                .items
                .iter()
                .find_map(|(layer, kind, instance)| {
                    (*layer == Layer::Text && matches!(kind, BatchKind::Atlas { .. }))
                        .then_some(instance.position[0])
                })
        };
        if let (Some(base_x), Some(shifted_x)) = (position(&base), position(&shifted)) {
            assert_eq!(shifted_x, base_x + 2.0 * offset);
        }
    }
}
