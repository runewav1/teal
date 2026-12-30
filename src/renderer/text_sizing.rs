//! Glyph layout and clipping for OSC 66, independent of the graphics API.

use crate::font::{AtlasKind, GlyphCache, ShapedRun};
use crate::terminal::render::{RenderCell, RenderTextBlock};
use crate::terminal::style::Style;
use crate::terminal::text_sizing::{FractionalSize, HAlign, VAlign};

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct BlockPaint {
    pub style: Style,
    pub color: [u8; 4],
    pub underline_color: [u8; 4],
    pub link: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum QuadKind {
    Glyph(AtlasKind, u32),
    /// A cell-aligned solid shape, such as a block element or box stroke.
    Cell,
    Decoration,
    Strike,
}

#[derive(Clone, Copy)]
pub(super) struct Quad {
    pub kind: QuadKind,
    pub position: [f32; 2],
    pub size: [f32; 2],
    pub uv: [f32; 4],
    pub color: [u8; 4],
}

pub(super) fn draw_row(
    cache: &mut GlyphCache,
    blocks: &[RenderTextBlock],
    paint: &[BlockPaint],
    [cell_width, cell_height]: [f32; 2],
    row_top: f32,
    mut emit: impl FnMut(Quad),
) {
    let mut glyphs = Vec::new();
    for block in blocks {
        let left = usize::from(block.columns.start);
        let right = usize::from(block.columns.end);
        let origin = [
            (left as f32 - f32::from(block.offset[0])) * cell_width,
            row_top - f32::from(block.offset[1]) * cell_height,
        ];
        let mut x = left;
        for run in paint[left..right].chunk_by(|a, b| a == b) {
            let start_x = x;
            x += run.len();
            if run[0].style.invisible() {
                continue;
            }
            glyphs.clear();
            draw_character(cache, block, run[0], origin, &mut glyphs);
            let bounds = [
                start_x as f32 * cell_width,
                row_top,
                x as f32 * cell_width,
                row_top + cell_height,
            ];
            for mut quad in glyphs.iter().copied() {
                if clip_quad(&mut quad.position, &mut quad.size, &mut quad.uv, bounds) {
                    emit(quad);
                }
            }
        }
    }
}

fn draw_character(
    cache: &mut GlyphCache,
    block: &RenderTextBlock,
    paint: BlockPaint,
    origin: [f32; 2],
    glyphs: &mut Vec<Quad>,
) {
    let style = paint.style.into();
    let layout = block.layout;
    let factor = f32::from(layout.scale);
    let fraction = layout.fraction.map_or(1.0, FractionalSize::factor);
    let metrics = *cache.metrics();
    let width = metrics.cell_width.max(1) as f32 * f32::from(layout.columns());
    let height = metrics.cell_height.max(1) as f32 * factor;
    let scale = factor * fraction;
    let align = layout.fraction.map_or([0.0; 2], alignment);
    let cell = block.cell(paint.style);

    // Block and box characters are cell-aligned by design. Drawing their font
    // glyphs at a scale leaves the font's side bearings visible as seams
    // between adjacent cells, so synthesize the same shapes as ordinary grid
    // cells, sized to the scaled block.
    let builtin = cell.grapheme.is_empty()
        && crate::renderer::cell_glyph::builtin(cache, cell.raw.codepoint())
        && push_cell_glyph(
            cache,
            cell.raw.codepoint(),
            origin,
            width,
            height,
            metrics.box_thickness,
            fraction,
            scale,
            align,
            paint.color,
            glyphs,
        );
    let target = if builtin {
        let draw_width = width * fraction;
        let draw_height = height * fraction;
        [
            origin[0] + (width - draw_width) * align[0],
            origin[1] + (height - draw_height) * align[1],
        ]
    } else {
        let font_size = cache.stack().size_px();
        // Use at most one atlas size per integer scale. Fractions only affect quads.
        let raster_scale = if font_size * factor <= crate::font::PAGE_SIZE as f32 / 4.0 {
            factor
        } else {
            1.0
        };
        let baseline = (metrics.cell_height - metrics.cell_baseline) as f32 * raster_scale;
        let (mut pen_x, mut left, mut right) = (0.0_f32, 0.0_f32, 0.0_f32);
        for run in cell_shaped_runs(cache, &cell) {
            for glyph in run.glyphs {
                if let Some(region) =
                    cache.glyph_at_size(run.face, glyph.glyph_id, style, font_size * raster_scale)
                {
                    let x = (pen_x + glyph.x_offset * raster_scale).round() + region.left as f32;
                    let y = (baseline - glyph.y_offset * raster_scale).round() - region.top as f32;
                    left = left.min(x);
                    right = right.max(x + region.width as f32);
                    glyphs.push(Quad {
                        kind: QuadKind::Glyph(region.kind, region.page),
                        position: [x, y],
                        size: [region.width as f32, region.height as f32],
                        uv: region.uv(),
                        color: paint.color,
                    });
                }
                pen_x += glyph.x_advance * raster_scale;
            }
        }

        let scale_y = scale / raster_scale;
        let ink_width = (right.max(pen_x) - left).max(1.0);
        let scale_x = scale_y.min(width / ink_width);
        let target = [
            origin[0] + (width - ink_width * scale_x).max(0.0) * align[0],
            origin[1] + height * (1.0 - fraction) * align[1],
        ];
        for glyph in glyphs.iter_mut() {
            glyph.position = [
                target[0] + (glyph.position[0] - left) * scale_x,
                target[1] + glyph.position[1] * scale_y,
            ];
            glyph.size[0] *= scale_x;
            glyph.size[1] *= scale_y;
        }
        target
    };
    let decoration = |position: f32, thickness: u32, color, kind| Quad {
        kind,
        position: [target[0], target[1] + position * scale],
        size: [width * fraction, (thickness.max(1) as f32 * scale).max(1.0)],
        uv: [0.0; 4],
        color,
    };
    if paint.link || paint.style.underline() != crate::terminal::sgr::Underline::None {
        super::underline::draw(
            paint.style.underline(),
            &metrics,
            target,
            width * fraction,
            scale,
            |position, size| {
                glyphs.push(Quad {
                    kind: QuadKind::Decoration,
                    position,
                    size,
                    uv: [0.; 4],
                    color: paint.underline_color,
                })
            },
        );
    }
    if paint.style.overline() {
        glyphs.push(decoration(
            metrics.overline_position as f32,
            metrics.overline_thickness,
            paint.color,
            QuadKind::Decoration,
        ));
    }
    if paint.style.strikethrough() {
        glyphs.push(decoration(
            metrics.strikethrough_position as f32,
            metrics.strikethrough_thickness,
            paint.color,
            QuadKind::Strike,
        ));
    }
}

/// Push cell-aligned rectangles or a cached mask, falling back to the font
/// when the shape is unsupported or too large for an atlas page.
#[allow(clippy::too_many_arguments)]
fn push_cell_glyph(
    cache: &mut GlyphCache,
    codepoint: u32,
    origin: [f32; 2],
    block_width: f32,
    block_height: f32,
    box_thickness: u32,
    fraction: f32,
    scale: f32,
    align: [f32; 2],
    color: [u8; 4],
    glyphs: &mut Vec<Quad>,
) -> bool {
    let draw_width = (block_width * fraction).round().max(1.0);
    let draw_height = (block_height * fraction).round().max(1.0);
    let left = origin[0] + (block_width - draw_width) * align[0];
    let top = origin[1] + (block_height - draw_height) * align[1];
    let thickness = (box_thickness.max(1) as f32 * scale).round().max(1.0) as u32;
    let mut emitted = false;
    let handled = crate::renderer::cell_glyph::rectangles(
        codepoint,
        [draw_width as u32, draw_height as u32],
        thickness,
        |[l, t, r, b], coverage| {
            emitted = true;
            let alpha = ((u16::from(color[3]) * u16::from(coverage) + 127) / 255) as u8;
            glyphs.push(Quad {
                kind: QuadKind::Cell,
                position: [left + l as f32, top + t as f32],
                size: [(r - l) as f32, (b - t) as f32],
                uv: [0.0; 4],
                color: [color[0], color[1], color[2], alpha],
            });
        },
    );
    if handled {
        return emitted || codepoint == 0x2800;
    }
    if let Some(region) = super::cell_glyph::mask(
        cache,
        codepoint,
        [draw_width as u32, draw_height as u32],
        thickness,
    ) {
        glyphs.push(Quad {
            kind: QuadKind::Glyph(region.kind, region.page),
            position: [left, top],
            size: [draw_width, draw_height],
            uv: region.uv(),
            color,
        });
        return true;
    }
    false
}

pub(super) fn cell_shaped_runs(cache: &mut GlyphCache, cell: &RenderCell<'_>) -> Vec<ShapedRun> {
    let style = crate::font::Attributes::from(cell.style);
    let codepoint = cell.raw.codepoint();
    if cell.grapheme.is_empty() {
        let Some(ch) = char::from_u32(codepoint) else {
            return Vec::new();
        };
        if ch == '\0' || ch == ' ' {
            return Vec::new();
        }
        if !cache.has_terminal_features()
            && let Some(run) = cache.shape_simple_style(ch, style)
        {
            return vec![run];
        }
        let mut tmp = [0u8; 4];
        return cache.shape_terminal(ch.encode_utf8(&mut tmp), style);
    }

    let text: String = std::iter::once(codepoint)
        .filter(|&cp| cp != 0)
        .chain(cell.grapheme.iter().copied())
        .filter_map(char::from_u32)
        .collect();
    if text.is_empty() || text == " " {
        return Vec::new();
    }
    if !cache.has_terminal_features()
        && style.bold
        && text.chars().count() == 1
        && let Some(ch) = text.chars().next()
        && let Some(run) = cache.shape_simple_style(ch, style)
    {
        return vec![run];
    }
    cache.shape_terminal(&text, style)
}

pub(super) fn alignment(size: FractionalSize) -> [f32; 2] {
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

/// Pixel-snapped horizontal shift centering a glyph spanning `cells` grid
/// columns after a cell-width adjustment.
pub(super) fn glyph_x_offset(cell_x_offset: f32, cells: u32) -> f32 {
    (cell_x_offset * cells as f32).round()
}

/// Clip a glyph to the cells that own its ink, preserving its atlas mapping.
pub(super) fn clip_quad(
    position: &mut [f32; 2],
    size: &mut [f32; 2],
    uv: &mut [f32; 4],
    bounds: [f32; 4],
) -> bool {
    for axis in 0..2 {
        let start = position[axis].max(bounds[axis]);
        let end = (position[axis] + size[axis]).min(bounds[axis + 2]);
        if end <= start {
            return false;
        }
        let uv_start = uv[axis];
        let uv_scale = (uv[axis + 2] - uv_start) / size[axis];
        uv[axis] = uv_start + (start - position[axis]) * uv_scale;
        uv[axis + 2] = uv_start + (end - position[axis]) * uv_scale;
        position[axis] = start;
        size[axis] = end - start;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cache() -> GlyphCache {
        GlyphCache::new(crate::font::FontStack::load(None, 16.).unwrap())
    }

    fn cell_quads(codepoint: u32, width: f32, height: f32) -> Vec<Quad> {
        let mut quads = Vec::new();
        assert!(push_cell_glyph(
            &mut cache(),
            codepoint,
            [0.0, 0.0],
            width,
            height,
            1,
            1.0,
            2.0,
            [0.0, 0.0],
            [255; 4],
            &mut quads,
        ));
        quads
    }

    #[test]
    fn scaled_block_cells_cover_their_full_block() {
        let quads = cell_quads('█' as u32, 14.0, 28.0);
        assert_eq!(quads.len(), 1);
        assert_eq!(quads[0].position, [0.0, 0.0]);
        assert_eq!(quads[0].size, [14.0, 28.0]);
        assert_eq!(quads[0].kind, QuadKind::Cell);

        // A block placed at the right edge starts exactly where this one ends.
        let mut next = Vec::new();
        assert!(push_cell_glyph(
            &mut cache(),
            '█' as u32,
            [14.0, 0.0],
            14.0,
            28.0,
            1,
            1.0,
            2.0,
            [0.0, 0.0],
            [255; 4],
            &mut next,
        ));
        assert_eq!(next[0].position[0], quads[0].position[0] + quads[0].size[0]);
    }

    #[test]
    fn scaled_half_blocks_meet_between_rows() {
        let upper = cell_quads('▀' as u32, 14.0, 28.0);
        let lower = cell_quads('▄' as u32, 14.0, 28.0);
        assert_eq!(upper.len(), 1);
        assert_eq!(lower.len(), 1);
        assert_eq!(upper[0].position, [0.0, 0.0]);
        assert_eq!(upper[0].size, [14.0, 14.0]);
        assert_eq!(lower[0].position, [0.0, 14.0]);
        assert_eq!(lower[0].size, [14.0, 14.0]);
    }

    #[test]
    fn scaled_box_strokes_reach_their_cell_edges() {
        let quads = cell_quads('─' as u32, 14.0, 28.0);
        assert!(quads.iter().all(|quad| quad.position[0] == 0.0));
        assert_eq!(quads[0].size[0], 14.0);
        assert_eq!(quads[0].size[1], 2.0);

        let vertical = cell_quads('│' as u32, 14.0, 28.0);
        assert!(vertical.iter().all(|quad| quad.position[1] == 0.0));
        assert_eq!(vertical[0].size[1], 28.0);
        assert_eq!(vertical[0].size[0], 2.0);
    }

    #[test]
    fn fractional_block_cells_stay_inside_the_block() {
        let mut quads = Vec::new();
        assert!(push_cell_glyph(
            &mut cache(),
            '█' as u32,
            [0.0, 0.0],
            14.0,
            28.0,
            1,
            0.5,
            2.0,
            [0.5, 0.5],
            [255; 4],
            &mut quads,
        ));
        assert_eq!(quads.len(), 1);
        assert_eq!(quads[0].position, [3.5, 7.0]);
        assert_eq!(quads[0].size, [7.0, 14.0]);
    }

    #[test]
    fn scaled_corners_use_the_same_cell_mask_as_normal_text() {
        let mut quads = Vec::new();
        assert!(push_cell_glyph(
            &mut cache(),
            '╭' as u32,
            [0.0, 0.0],
            14.0,
            28.0,
            1,
            1.0,
            2.0,
            [0.0, 0.0],
            [255; 4],
            &mut quads,
        ));
        assert_eq!(quads[0].size, [14., 28.]);
        assert!(matches!(
            quads[0].kind,
            QuadKind::Glyph(AtlasKind::Alpha, _)
        ));
    }

    #[test]
    fn glyph_offset_follows_adjusted_width_and_span() {
        assert_eq!(glyph_x_offset(0.0, 1), 0.0);
        assert_eq!(glyph_x_offset(1.0, 1), 1.0);
        assert_eq!(glyph_x_offset(1.0, 2), 2.0);
        assert_eq!(glyph_x_offset(0.5, 1), 1.0);
        assert_eq!(glyph_x_offset(0.5, 2), 1.0);
        assert_eq!(glyph_x_offset(-0.5, 1), -1.0);
        assert_eq!(glyph_x_offset(-1.5, 2), -3.0);
    }

    #[test]
    fn glyph_clipping_preserves_atlas_coordinates() {
        let mut position = [-8.0, -16.0];
        let mut size = [32.0, 32.0];
        let mut uv = [0.25, 0.5, 0.75, 1.0];
        assert!(clip_quad(
            &mut position,
            &mut size,
            &mut uv,
            [0.0, 0.0, 16.0, 16.0]
        ));
        assert_eq!(position, [0.0, 0.0]);
        assert_eq!(size, [16.0, 16.0]);
        assert_eq!(uv, [0.375, 0.75, 0.625, 1.0]);
        assert!(!clip_quad(
            &mut position,
            &mut size,
            &mut uv,
            [16.0, 0.0, 32.0, 16.0]
        ));
    }
}
