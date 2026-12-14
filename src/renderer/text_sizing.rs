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

#[derive(Clone, Copy)]
pub(super) enum QuadKind {
    Glyph(AtlasKind, u32),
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
    let bold = paint.style.bold();
    let layout = block.layout;
    let factor = f32::from(layout.scale);
    let fraction = layout.fraction.map_or(1.0, FractionalSize::factor);
    let font_size = cache.stack().size_px();
    // Use at most one atlas size per integer scale. Fractions only affect quads.
    let raster_scale = if font_size * factor <= crate::font::PAGE_SIZE as f32 / 4.0 {
        factor
    } else {
        1.0
    };
    let metrics = *cache.metrics();
    let baseline = (metrics.cell_height - metrics.cell_baseline) as f32 * raster_scale;
    let (mut pen_x, mut left, mut right) = (0.0_f32, 0.0_f32, 0.0_f32);
    for run in cell_shaped_runs(cache, &block.cell(paint.style)) {
        for glyph in run.glyphs {
            if let Some(region) =
                cache.glyph_at_size(run.face, glyph.glyph_id, bold, font_size * raster_scale)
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

    let width = metrics.cell_width.max(1) as f32 * f32::from(layout.columns());
    let height = metrics.cell_height.max(1) as f32 * factor;
    let scale = factor * fraction;
    let scale_y = scale / raster_scale;
    let ink_width = (right.max(pen_x) - left).max(1.0);
    let scale_x = scale_y.min(width / ink_width);
    let align = layout.fraction.map_or([0.0; 2], alignment);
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
    let decoration = |position: f32, thickness: u32, color, kind| Quad {
        kind,
        position: [target[0], target[1] + position * scale],
        size: [width * fraction, (thickness.max(1) as f32 * scale).max(1.0)],
        uv: [0.0; 4],
        color,
    };
    if paint.link || paint.style.underline() != crate::terminal::sgr::Underline::None {
        glyphs.push(decoration(
            metrics.underline_position as f32,
            metrics.underline_thickness,
            paint.underline_color,
            QuadKind::Decoration,
        ));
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

pub(super) fn cell_shaped_runs(cache: &mut GlyphCache, cell: &RenderCell<'_>) -> Vec<ShapedRun> {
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
        return cache.shape_terminal(ch.encode_utf8(&mut tmp), bold);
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
        && bold
        && text.chars().count() == 1
        && let Some(ch) = text.chars().next()
        && let Some(run) = cache.shape_simple_style(ch, true)
    {
        return vec![run];
    }
    cache.shape_terminal(&text, bold)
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
