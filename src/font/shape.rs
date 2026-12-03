//! Text shaping with per-grapheme fallback.
//!
//! Shaping is done with `rustybuzz` (HarfBuzz). The input is split into
//! grapheme clusters using the ported Unicode layer so that combining marks
//! stay with their base character, then consecutive clusters that resolve to
//! the same face are shaped as one run.

use std::ops::Range;

use rustybuzz::{Direction, Face as RustybuzzFace, Feature, UnicodeBuffer};

use crate::terminal::unicode::{self, BreakState};

use super::{FaceId, FontStack};

/// One shaped glyph, positioned in pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ShapedGlyph {
    /// Glyph id in the face's glyph set.
    pub glyph_id: u16,

    /// Byte offset of the originating cluster in the original string.
    pub cluster: u32,

    /// Horizontal advance in pixels.
    pub x_advance: f32,

    /// Horizontal offset from the pen position in pixels.
    pub x_offset: f32,

    /// Vertical offset from the pen position in pixels.
    pub y_offset: f32,
}

/// A run of glyphs shaped with one face.
#[derive(Debug, Clone, PartialEq)]
pub struct ShapedRun {
    /// Face used for every glyph in this run.
    pub face: FaceId,

    /// Byte range of the original string covered by this run.
    pub byte_range: Range<usize>,

    /// Shaped glyphs in visual order.
    pub glyphs: Vec<ShapedGlyph>,
}

/// Shape `text` into face-homogeneous runs.
pub(super) fn shape_text(
    stack: &mut FontStack,
    text: &str,
    bold: bool,
    features: &[Feature],
) -> Vec<ShapedRun> {
    shape_direction(stack, text, bold, features, Direction::LeftToRight)
}

#[cfg(any(windows, test))]
pub(super) fn shape_ui(stack: &mut FontStack, text: &str, bold: bool) -> Vec<(ShapedRun, bool)> {
    let bidi = unicode_bidi::BidiInfo::new(text, None);
    let mut result = Vec::new();
    for paragraph in &bidi.paragraphs {
        let (levels, runs) = bidi.visual_runs(paragraph, paragraph.range.clone());
        for range in runs.into_iter().filter(|range| !range.is_empty()) {
            let rtl = levels[range.start].is_rtl();
            let direction = if rtl {
                Direction::RightToLeft
            } else {
                Direction::LeftToRight
            };
            let mut shaped = shape_direction(stack, &text[range.clone()], bold, &[], direction);
            if rtl {
                shaped.reverse();
            }
            for run in &mut shaped {
                run.byte_range.start += range.start;
                run.byte_range.end += range.start;
                for glyph in &mut run.glyphs {
                    glyph.cluster += range.start as u32;
                }
            }
            result.extend(shaped.into_iter().map(|run| (run, rtl)));
        }
    }
    result
}

fn shape_direction(
    stack: &mut FontStack,
    text: &str,
    bold: bool,
    features: &[Feature],
    direction: Direction,
) -> Vec<ShapedRun> {
    if text.is_empty() {
        return Vec::new();
    }

    let mut runs: Vec<(FaceId, usize, usize)> = Vec::new();
    for range in grapheme_ranges(text) {
        let face = stack.face_for_cluster_style(&text[range.clone()], bold);
        if let Some(last) = runs.last_mut()
            && last.0 == face
            && last.2 == range.start
        {
            last.2 = range.end;
            continue;
        }
        runs.push((face, range.start, range.end));
    }

    let mut result = Vec::with_capacity(runs.len());
    for (face, start, end) in runs {
        if let Some(run) = shape_run(stack, face, &text[start..end], start, features, direction) {
            result.push(run);
        }
    }
    result
}

fn shape_run(
    stack: &FontStack,
    face_id: FaceId,
    run: &str,
    byte_offset: usize,
    features: &[Feature],
    direction: Direction,
) -> Option<ShapedRun> {
    let face = stack.face(face_id);
    let rb_face = RustybuzzFace::from_slice(&face.data, face.index)?;

    let mut buffer = UnicodeBuffer::new();
    buffer.push_str(run);
    buffer.set_direction(direction);
    buffer.guess_segment_properties();

    let glyph_buffer = rustybuzz::shape(&rb_face, features, buffer);
    Some(shaped_run(
        stack.size_px(),
        face_id,
        rb_face.units_per_em(),
        glyph_buffer,
        byte_offset,
        run.len(),
    ))
}

/// A shape plan for printable ASCII terminal text.
///
/// Building a plan is much slower than shaping with one, so the cache builds
/// this once per face and reuses it for every row.
#[cfg(windows)]
pub(super) fn ascii_plan(face: &RustybuzzFace<'_>, features: &[Feature]) -> rustybuzz::ShapePlan {
    rustybuzz::ShapePlan::new(
        face,
        Direction::LeftToRight,
        Some(rustybuzz::script::LATIN),
        None,
        features,
    )
}

/// Shape printable ASCII with a cached plan.
#[cfg(windows)]
pub(super) fn shape_ascii(
    size_px: f32,
    face_id: FaceId,
    face: &RustybuzzFace<'_>,
    plan: &rustybuzz::ShapePlan,
    run: &str,
) -> ShapedRun {
    let mut buffer = UnicodeBuffer::new();
    buffer.push_str(run);
    buffer.set_direction(Direction::LeftToRight);
    buffer.set_script(rustybuzz::script::LATIN);
    let glyph_buffer = rustybuzz::shape_with_plan(face, plan, buffer);
    shaped_run(
        size_px,
        face_id,
        face.units_per_em(),
        glyph_buffer,
        0,
        run.len(),
    )
}

fn shaped_run(
    size_px: f32,
    face_id: FaceId,
    units_per_em: i32,
    glyph_buffer: rustybuzz::GlyphBuffer,
    byte_offset: usize,
    run_len: usize,
) -> ShapedRun {
    let units_per_em = units_per_em as f32;
    let scale = if units_per_em > 0.0 {
        size_px / units_per_em
    } else {
        1.0
    };

    let infos = glyph_buffer.glyph_infos();
    let positions = glyph_buffer.glyph_positions();
    let mut glyphs = Vec::with_capacity(infos.len());
    for (info, position) in infos.iter().zip(positions) {
        glyphs.push(ShapedGlyph {
            glyph_id: u16::try_from(info.glyph_id).unwrap_or(0),
            cluster: info.cluster + byte_offset as u32,
            x_advance: position.x_advance as f32 * scale,
            x_offset: position.x_offset as f32 * scale,
            y_offset: position.y_offset as f32 * scale,
        });
    }

    ShapedRun {
        face: face_id,
        byte_range: byte_offset..byte_offset + run_len,
        glyphs,
    }
}

pub(crate) fn grapheme_ranges(text: &str) -> Vec<Range<usize>> {
    let mut ranges = Vec::new();
    let mut state = BreakState::default();
    let mut start = 0;
    let mut previous = None;

    for (index, ch) in text.char_indices() {
        let property = unicode::grapheme_break_property(ch as u32);
        if let Some(previous) = previous
            && unicode::grapheme_break(previous, property, &mut state)
            && start < index
        {
            ranges.push(start..index);
            start = index;
        }
        previous = Some(property);
    }

    if start < text.len() {
        ranges.push(start..text.len());
    }
    ranges
}
