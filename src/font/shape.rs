//! Text shaping with per-grapheme fallback.
//!
//! Shaping is done with `rustybuzz` (HarfBuzz). The input is split into
//! grapheme clusters using the ported Unicode layer so that combining marks
//! stay with their base character, then consecutive clusters that resolve to
//! the same face are shaped as one run.

use std::ops::Range;

use rustybuzz::{Direction, Face as RustybuzzFace, UnicodeBuffer};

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
pub(super) fn shape_text(stack: &mut FontStack, text: &str, bold: bool) -> Vec<ShapedRun> {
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
        if let Some(run) = shape_run(stack, face, &text[start..end], start) {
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
) -> Option<ShapedRun> {
    let face = stack.face(face_id);
    let rb_face = RustybuzzFace::from_slice(&face.data, face.index)?;

    let mut buffer = UnicodeBuffer::new();
    buffer.push_str(run);
    buffer.set_direction(Direction::LeftToRight);
    // Preserve terminal cell order, but let HarfBuzz select the script's
    // substitution and mark-positioning tables.
    buffer.guess_segment_properties();

    let glyph_buffer = rustybuzz::shape(&rb_face, &[], buffer);
    let units_per_em = rb_face.units_per_em() as f32;
    let scale = if units_per_em > 0.0 {
        stack.size_px() / units_per_em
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

    Some(ShapedRun {
        face: face_id,
        byte_range: byte_offset..byte_offset + run.len(),
        glyphs,
    })
}

fn grapheme_ranges(text: &str) -> Vec<Range<usize>> {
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
