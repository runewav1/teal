//! CPU-side text geometry for the Linux Vulkan backend.
//!
//! This is a backend-neutral port of [`crate::renderer::win::text`]. It walks
//! the terminal render state and produces one instance/batch stream per frame,
//! plus the per-pane cell-color bitmaps and dirty atlas regions the Vulkan
//! backend uploads. All GPU state (descriptors, pipelines, staging buffers)
//! lives in [`super::vulkan`].
//!
//! Increment 2 deliberately rebuilds every pane on every frame. The API is
//! shaped like the DX12 `build_frame`/`build_pane_geometry` split so a
//! per-pane cache can be layered on later without changing the draw stream.

use std::ops::Range;

use anyhow::Result;

use crate::font::{AtlasKind, DirtyRegion, GlyphCache, ShapedRun};
use crate::renderer::{CellColor, ColorConfig, PaneFrame, SurfaceRect};
use crate::terminal::color::{CellColorOverride, RGB};
use crate::terminal::cursor;
use crate::terminal::page::{Cell as PageCell, ContentTag, Wide};
use crate::terminal::render::{RenderCell, RenderState};
use crate::terminal::style::{Fg, Style};
use crate::terminal::text_sizing::{FractionalSize, HAlign, VAlign};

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

/// The cursor as drawn in the last frame, for effects that track it.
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
    pub frame_bgs: Vec<Vec<[u8; 4]>>,
    /// Atlas regions that changed while building this frame.
    pub pending_uploads: Vec<(AtlasKind, u32, DirtyRegion)>,
}

impl TextFrame {
    fn new() -> Self {
        Self {
            instances: Vec::new(),
            batches: Vec::new(),
            panes: Vec::new(),
            frame_bgs: Vec::new(),
            pending_uploads: Vec::new(),
        }
    }
}

/// One pane's instances and batches, with batch starts relative to the pane.
struct PaneGeometry {
    rows: Vec<RowGeometry>,
    bg_cells: Vec<[u8; 4]>,
    bg_row_count: u16,
    cols: u16,
    row_count: u16,
    cell_size: [f32; 2],
    cursor: Option<DrawnCursor>,
    instances: Vec<Instance>,
    batches: Vec<Batch>,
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

/// Build every pane into one frame. Rebuilds all geometry.
#[allow(clippy::too_many_arguments)]
pub(super) fn build_frame(
    cache: &mut GlyphCache,
    panes: &[PaneFrame<'_>],
    colors: &ColorConfig,
    base_font_size: f32,
    dpi: f32,
    surface_opacity: f32,
    background_opacity_cells: bool,
) -> Result<TextFrame> {
    let mut frame = TextFrame::new();
    for pane in panes {
        let font_px =
            crate::renderer::raster_font_px(pane.font_size.unwrap_or(base_font_size), dpi);
        let pane_opacity = pane.background_opacity(surface_opacity);
        cache.select_size(font_px)?;
        let geometry = build_pane_geometry(
            cache,
            pane.state,
            colors,
            pane.focused,
            &mut frame.pending_uploads,
            pane_opacity,
            background_opacity_cells,
        )?;
        append_geometry(&mut frame, geometry);
    }
    Ok(frame)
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
        bg_cells: Vec::new(),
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
        surface_opacity,
        background_opacity_cells,
    )?;
    Ok(geometry)
}

/// Walk every viewport row into `geometry`.
#[allow(clippy::too_many_arguments)]
fn fill_pane_geometry(
    cache: &mut GlyphCache,
    state: &RenderState,
    colors: &ColorConfig,
    focused: bool,
    geometry: &mut PaneGeometry,
    pending_uploads: &mut Vec<(AtlasKind, u32, DirtyRegion)>,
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

    let mut ligature_run = cache.terminal_ligatures().then(CellGlyphRun::default);
    for (y, row) in state
        .row_data
        .iter()
        .skip(state.viewport_start())
        .take(usize::from(geometry.row_count))
        .enumerate()
    {
        let y = y as u32;
        let row_top = y as f32 * cell_height;
        let baseline = row_top + baseline_in_cell;
        // One glyph instance per cell is the common case; reserve that plus a
        // few decoration slots so a row does not grow its vector repeatedly.
        let mut items = Vec::with_capacity(cols.saturating_add(8));
        let row_start = y as usize * cols;
        let had_background = geometry.rows[y as usize].has_background;
        if had_background {
            geometry.bg_cells[row_start..][..cols].fill([0; 4]);
        }
        let mut has_background = false;
        let cursor_block_row = cursor
            .as_ref()
            .is_some_and(|cursor| cursor.is_block() && cursor.y == y);
        let plain_row = row.selection.is_none() && !cursor_block_row;
        let plain_fg = rgba(state.colors.foreground, 255);

        for (x, cell) in row.cells().enumerate().take(cols) {
            let x_u = x as u32;
            let wide = cell.raw.wide();
            // Only a tail shares the wide base's fill. A head occupies the
            // last column of the previous row and owns that cell's fill.
            if wide == Wide::SpacerTail {
                continue;
            }
            let text_block = cell.raw.text_block();
            let fractional_size = if cell.raw.is_text_block() {
                None
            } else {
                cell.raw.fractional_size()
            };

            let link = !state.link_highlight.is_empty()
                && state
                    .link_highlight
                    .contains(&crate::terminal::point::Coordinate { x: x as u16, y });
            let codepoint = cell.raw.codepoint();
            let plain = plain_row
                && !link
                && !cell.raw.is_text_block()
                && fractional_size.is_none()
                && cell.style == Style::DEFAULT
                && !matches!(
                    cell.raw.content_tag(),
                    ContentTag::BgColorPalette | ContentTag::BgColorRgb
                )
                && wide != Wide::SpacerHead
                && !((0x2500..=0x259F).contains(&codepoint) && cell.grapheme.is_empty());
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
                .unwrap_or(false);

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
                if geometry.bg_cells.is_empty() {
                    geometry
                        .bg_cells
                        .resize(cols * usize::from(geometry.row_count), [0; 4]);
                }
                has_background = true;
                geometry.bg_cells[row_start + x] = cell_bg;
                if width_cells == 2 && x + 1 < cols {
                    geometry.bg_cells[row_start + x + 1] = cell_bg;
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

            if wide == Wide::SpacerHead
                || cell.style.invisible()
                || cell.raw.text_block_offset().is_some()
            {
                continue;
            }

            let cell_origin_x = x_u as f32 * cell_width;
            let cell_width_px = cell_width * width_cells as f32;

            if let Some(block) = text_block {
                if let Some(run) = ligature_run.as_mut() {
                    run.flush(cache, [cell_width, baseline], &mut items);
                }
                push_text_block(
                    cache,
                    &cell,
                    block,
                    [cell_origin_x, row_top],
                    [cell_width, cell_height],
                    baseline,
                    fg,
                    &mut items,
                );
                continue;
            }

            if link || cell.style.underline() != crate::terminal::sgr::Underline::None {
                let color = cell
                    .style
                    .resolved_underline_color(&state.colors.palette)
                    .map(|color| rgba(color, alpha))
                    .unwrap_or(fg);
                items.push((
                    Layer::Background,
                    BatchKind::Solid,
                    solid_instance(
                        [cell_origin_x, row_top + metrics.underline_position as f32],
                        [cell_width_px, metrics.underline_thickness.max(1) as f32],
                        color,
                    ),
                ));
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
            let codepoint = cell.raw.codepoint();
            let builtin = (0x2500..=0x259F).contains(&codepoint)
                && cell.grapheme.is_empty()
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
                if (0x256D..=0x2573).contains(&codepoint)
                    && cell.grapheme.is_empty()
                    && let Some(region) =
                        cache.cell_mask(codepoint, cell_size, metrics.box_thickness, || {
                            if codepoint <= 0x2570 {
                                crate::renderer::cell_glyph::rounded_corner(
                                    codepoint,
                                    cell_size,
                                    metrics.box_thickness,
                                )
                            } else {
                                crate::renderer::cell_glyph::diagonal(
                                    codepoint,
                                    cell_size,
                                    metrics.box_thickness,
                                )
                            }
                        })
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

        geometry.bg_row_count =
            geometry.bg_row_count - u16::from(had_background) + u16::from(has_background);
        geometry.rows[y as usize] = RowGeometry {
            items,
            has_background,
        };
    }

    // Default cells keep the pane clear. Release the bitmap once the last
    // explicit fill or highlight is gone.
    if geometry.bg_row_count == 0 && !geometry.bg_cells.is_empty() {
        geometry.bg_cells.clear();
    }

    let mut cursor_items = Vec::new();
    if let Some(cursor) = cursor {
        cursor.push_items(&mut cursor_items);
        geometry.cursor = Some(cursor.drawn());
    }
    assemble_pane_geometry(geometry, &cursor_items);

    collect_atlas_damage(pending_uploads, cache);

    Ok(())
}

/// Append a freshly built pane to the frame.
fn append_geometry(frame: &mut TextFrame, geometry: PaneGeometry) {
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
    frame.panes.push(PaneDraw {
        batch_range: batch_start..frame.batches.len(),
        cursor: geometry.cursor,
        bg_index,
        bg_cols: geometry.cols,
        bg_rows: geometry.row_count,
        cell_size: geometry.cell_size,
    });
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
        let bold = self.style.bold();
        if self.text.len() == 1
            && !cache.has_terminal_features()
            && let Some(glyph) =
                cache.simple_glyph_region(char::from(self.text.as_bytes()[0]), bold)
        {
            push_simple_glyph(
                glyph,
                self.start as f32 * cell_width,
                baseline,
                self.paint.fg,
                items,
            );
            self.text.clear();
            return;
        }
        let anchor = [self.start as f32 * cell_width, baseline];
        // Printable ASCII is the common case. Cached runs skip face parsing
        // and shaping for text that has already been drawn.
        if let Some(runs) = cache.shape_ascii_cached(&self.text, bold) {
            position_cell_run(cache, &runs, bold, anchor, cell_width, self.paint.fg, items);
        } else {
            let runs = cache.shape_terminal(&self.text, bold);
            position_cell_run(cache, &runs, bold, anchor, cell_width, self.paint.fg, items);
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
    let bold = cell.style.bold();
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

    // Fast path: one codepoint and no combining marks.
    if !fit
        && !cache.has_terminal_features()
        && cell.grapheme.is_empty()
        && let Some(ch) = char::from_u32(cell.raw.codepoint())
        && ch != '\0'
        && ch != ' '
        && let Some(glyph) = cache.simple_glyph_region(ch, bold)
    {
        push_simple_glyph(glyph, cell_origin_x, baseline, fg, items);
        return;
    }

    let runs = cell_shaped_runs(cache, cell);
    let first_instance = items.len();
    position_glyph_runs(
        |face, id| cache.glyph(face, id, bold),
        &runs,
        [cell_origin_x, baseline],
        None,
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
            position: [x.round() + glyph.left, baseline.round() - glyph.top],
            size: glyph.size,
            uv: glyph.uv,
            color,
        },
    ));
}

#[allow(clippy::too_many_arguments)]
fn push_text_block(
    cache: &mut GlyphCache,
    cell: &RenderCell<'_>,
    block: crate::terminal::text_sizing::TextBlock,
    origin: [f32; 2],
    cell_size: [f32; 2],
    baseline: f32,
    color: [u8; 4],
    items: &mut Vec<(Layer, BatchKind, Instance)>,
) {
    let bold = cell.style.bold();
    let factor = f32::from(block.scale);
    let fraction = block.fraction.map_or(1.0, FractionalSize::factor);
    let base_size = cache.stack().size_px();
    // Use at most one additional atlas size for each integer scale. The
    // fraction only changes geometry, so it cannot multiply the cache keys.
    let raster_scale = if base_size * factor <= crate::font::PAGE_SIZE as f32 / 4.0 {
        factor
    } else {
        1.0
    };
    let mut runs = cell_shaped_runs(cache, cell);
    for glyph in runs.iter_mut().flat_map(|run| &mut run.glyphs) {
        glyph.x_advance *= raster_scale;
        glyph.x_offset *= raster_scale;
        glyph.y_offset *= raster_scale;
    }
    let advance: f32 = runs
        .iter()
        .flat_map(|run| &run.glyphs)
        .map(|glyph| glyph.x_advance)
        .sum();
    let start = items.len();
    position_glyph_runs(
        |face, id| cache.glyph_at_size(face, id, bold, base_size * raster_scale),
        &runs,
        [origin[0], origin[1] + (baseline - origin[1]) * raster_scale],
        None,
        color,
        |kind, instance| items.push((Layer::Text, kind, instance)),
    );

    let size = [
        cell_size[0] * f32::from(block.columns()),
        cell_size[1] * factor,
    ];
    let scale = factor * fraction / raster_scale;
    let glyphs = &mut items[start..];
    let left = glyphs
        .iter()
        .fold(origin[0], |left, (_, _, glyph)| left.min(glyph.position[0]));
    let right = glyphs
        .iter()
        .fold(origin[0] + advance, |right, (_, _, glyph)| {
            right.max(glyph.position[0] + glyph.size[0])
        });
    let scale_x = scale.min(size[0] / (right - left).max(1.0));
    let mut offset = [0.0, 0.0];
    if let Some(alignment) = block.fraction {
        let align = text_alignment(alignment);
        offset = [
            (size[0] * (1.0 - fraction)).min((size[0] - (right - left) * scale_x).max(0.0))
                * align[0],
            size[1] * (1.0 - fraction) * align[1],
        ];
    }
    transform_glyphs(
        glyphs,
        [left, origin[1]],
        [origin[0] + offset[0], origin[1] + offset[1]],
        [scale_x, scale],
    );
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
    let align = text_alignment(size);
    let target = [
        origin[0] + cell[0] * (1.0 - scale) * align[0],
        origin[1] + cell[1] * (1.0 - scale) * align[1],
    ];
    transform_glyphs(items, origin, target, [scale; 2]);
}

fn text_alignment(size: FractionalSize) -> [f32; 2] {
    let horizontal = match size.halign {
        HAlign::Left => 0.0,
        HAlign::Right => 1.0,
        HAlign::Center => 0.5,
    };
    let vertical = match size.valign {
        VAlign::Top => 0.0,
        VAlign::Bottom => 1.0,
        VAlign::Center => 0.5,
    };
    [horizontal, vertical]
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
    bold: bool,
    anchor: [f32; 2],
    cell_width: f32,
    color: [u8; 4],
    items: &mut Vec<(Layer, BatchKind, Instance)>,
) {
    position_glyph_runs(
        |face, id| cache.glyph(face, id, bold),
        runs,
        anchor,
        Some(cell_width),
        color,
        |kind, instance| items.push((Layer::Text, kind, instance)),
    );
}

fn position_glyph_runs<'a>(
    mut glyph_region: impl FnMut(crate::font::FaceId, u16) -> Option<crate::font::AtlasRegion>,
    runs: impl IntoIterator<Item = &'a ShapedRun>,
    anchor: [f32; 2],
    grid_width: Option<f32>,
    color: [u8; 4],
    mut push: impl FnMut(BatchKind, Instance),
) {
    let [mut pen_x, baseline] = anchor;
    let mut cluster = None;
    for run in runs {
        for glyph in &run.glyphs {
            if let Some(cell_width) = grid_width
                && cluster != Some(glyph.cluster)
            {
                cluster = Some(glyph.cluster);
                pen_x = anchor[0] + glyph.cluster as f32 * cell_width;
            }
            if let Some(region) = glyph_region(run.face, glyph.glyph_id) {
                push(
                    BatchKind::Atlas {
                        kind: region.kind,
                        page: region.page,
                    },
                    Instance {
                        position: [
                            (pen_x + glyph.x_offset).round() + region.left as f32,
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

fn cell_shaped_runs(cache: &mut GlyphCache, cell: &RenderCell<'_>) -> Vec<ShapedRun> {
    let bold = cell.style.bold();
    let codepoint = cell.raw.codepoint();
    if cell.grapheme.is_empty() {
        let Some(ch) = char::from_u32(codepoint) else {
            return Vec::new();
        };
        if ch == '\0' || ch == ' ' {
            return Vec::new();
        }
        if !cache.has_terminal_features()
            && let Some(run) = cache.shape_simple_style(ch, bold)
        {
            return vec![run];
        }
        let mut tmp = [0u8; 4];
        let text = ch.encode_utf8(&mut tmp);
        return cache.shape_terminal(text, bold);
    }

    let text = cell_text(cell);
    if text.is_empty() || text == " " {
        return Vec::new();
    }
    if !cache.has_terminal_features()
        && bold
        && text.chars().count() == 1
        && let Some(ch) = text.chars().next()
        && let Some(run) = cache.shape_simple_style(ch, true)
    {
        return vec![run];
    }
    cache.shape_terminal(&text, bold)
}

fn cell_text(cell: &RenderCell<'_>) -> String {
    let mut text = String::new();
    let codepoint = cell.raw.codepoint();
    if codepoint != 0
        && let Some(ch) = char::from_u32(codepoint)
    {
        text.push(ch);
    }
    for codepoint in cell.grapheme {
        if let Some(ch) = char::from_u32(*codepoint) {
            text.push(ch);
        }
    }
    text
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
    x: u32,
    y: u32,
    width_cells: u32,
    style: cursor::Style,
    color: [u8; 4],
    text_color: Option<CellColor>,
    cell_width: f32,
    cell_height: f32,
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
        Some(Self {
            x: u32::from(x),
            y: u32::from(viewport.y),
            width_cells,
            style,
            color: rgba(color, unit_alpha(colors.cursor_opacity)),
            text_color,
            cell_width,
            cell_height,
        })
    }

    fn is_block(&self) -> bool {
        self.style == cursor::Style::Block
    }

    const fn covers(&self, x: u32, y: u32) -> bool {
        y == self.y && x >= self.x && x < self.x + self.width_cells
    }

    /// The bounding rectangle of what [`Self::push_items`] draws.
    fn drawn(self) -> DrawnCursor {
        let x = self.x as f32 * self.cell_width;
        let y = self.y as f32 * self.cell_height;
        let width = self.cell_width * self.width_cells as f32;
        let height = self.cell_height;
        let rect = match self.style {
            cursor::Style::Block | cursor::Style::BlockHollow => [x, y, x + width, y + height],
            cursor::Style::Bar => [x, y, x + BAR_WIDTH.min(width), y + height],
            cursor::Style::Underline => {
                let thickness = UNDERLINE_THICKNESS.min(height);
                [x, y + height - thickness, x + width, y + height]
            }
        };
        DrawnCursor {
            rect,
            color: [self.color[0], self.color[1], self.color[2]],
        }
    }

    fn push_items(&self, items: &mut Vec<(Layer, BatchKind, Instance)>) {
        let x = self.x as f32 * self.cell_width;
        let y = self.y as f32 * self.cell_height;
        let width = self.cell_width * self.width_cells as f32;
        let height = self.cell_height;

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
}
