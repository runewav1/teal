//! Cell and decoration metrics derived from a font face.
//!
//! This follows Ghostty's `src/font/Metrics.zig` calculation: the line gap is
//! split evenly above and below the face, the cell dimensions are rounded to
//! whole pixels, and decoration positions are derived from the rounded cell.
//! The values are intentionally kept in the same units (pixels, +Y up for
//! font-relative positions) so a later port of the remaining Ghostty metric
//! heuristics can slot in without changing callers.

use swash::FontRef;

use super::FaceData;

/// Metrics extracted directly from a font face, before grid rounding.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FaceMetrics {
    /// Pixels per em used for every length in this struct.
    pub px_per_em: f64,

    /// The widest advance among printable ASCII glyphs.
    pub cell_width: f64,

    /// Typographic ascent relative to the baseline, +Y up.
    pub ascent: f64,

    /// Typographic descent relative to the baseline, +Y up (usually negative).
    pub descent: f64,

    /// Additional line spacing recommended by the font.
    pub line_gap: f64,

    /// Top of the underline stroke relative to the baseline, +Y up.
    pub underline_position: Option<f64>,

    /// Underline stroke thickness.
    pub underline_thickness: Option<f64>,

    /// Top of the strikethrough stroke relative to the baseline, +Y up.
    pub strikethrough_position: Option<f64>,

    /// Strikethrough stroke thickness.
    pub strikethrough_thickness: Option<f64>,

    /// Height of capital letters.
    pub cap_height: Option<f64>,

    /// Height of lowercase letters.
    pub ex_height: Option<f64>,
}

impl FaceMetrics {
    /// Read metrics from a loaded face at `size_px`.
    pub fn from_face(face: &FaceData, size_px: f32) -> Option<Self> {
        let font = FontRef::from_index(&face.data, face.index as usize)?;
        let metrics = font.metrics(&[]).scale(size_px);
        let glyph_metrics = font.glyph_metrics(&[]).scale(size_px);
        let charmap = font.charmap();

        let mut cell_width = 0.0f32;
        for cp in 0x20u32..=0x7E {
            let glyph = charmap.map(cp);
            if glyph != 0 {
                cell_width = cell_width.max(glyph_metrics.advance_width(glyph));
            }
        }
        if cell_width <= 0.0 {
            cell_width = size_px * 0.6;
        }

        Some(Self {
            px_per_em: f64::from(size_px),
            cell_width: f64::from(cell_width),
            ascent: f64::from(metrics.ascent),
            // swash reports descent as a positive distance below the
            // baseline; Ghostty's metric types use +Y up, so store it
            // negative.
            descent: -f64::from(metrics.descent),
            line_gap: f64::from(metrics.leading),
            underline_position: (metrics.underline_offset != 0.0)
                .then_some(f64::from(metrics.underline_offset)),
            underline_thickness: (metrics.stroke_size > 0.0)
                .then_some(f64::from(metrics.stroke_size)),
            strikethrough_position: (metrics.strikeout_offset != 0.0)
                .then_some(f64::from(metrics.strikeout_offset)),
            strikethrough_thickness: (metrics.stroke_size > 0.0)
                .then_some(f64::from(metrics.stroke_size)),
            cap_height: (metrics.cap_height > 0.0).then_some(f64::from(metrics.cap_height)),
            ex_height: (metrics.x_height > 0.0).then_some(f64::from(metrics.x_height)),
        })
    }

    /// The unrounded line height.
    pub fn line_height(&self) -> f64 {
        self.ascent - self.descent + self.line_gap
    }

    /// Cap height, estimated from the ascent when the font omits it.
    pub fn cap_height(&self) -> f64 {
        self.cap_height
            .filter(|value| *value > 0.0)
            .unwrap_or(0.75 * self.ascent)
    }

    /// x-height, estimated from the ascent when the font omits it.
    pub fn ex_height(&self) -> f64 {
        self.ex_height
            .filter(|value| *value > 0.0)
            .unwrap_or(0.5 * self.ascent)
    }

    /// Underline thickness, estimated as 15% of the x-height.
    pub fn underline_thickness(&self) -> f64 {
        self.underline_thickness
            .filter(|value| *value > 0.0)
            .unwrap_or_else(|| 0.15 * self.ex_height())
    }

    /// Underline position relative to the baseline, +Y up.
    pub fn underline_position(&self) -> f64 {
        self.underline_position
            .unwrap_or_else(|| -self.underline_thickness())
    }

    /// Strikethrough thickness, falling back to the underline thickness.
    pub fn strikethrough_thickness(&self) -> f64 {
        self.strikethrough_thickness
            .filter(|value| *value > 0.0)
            .unwrap_or_else(|| self.underline_thickness())
    }

    /// Strikethrough position, centered on the x-height by default.
    pub fn strikethrough_position(&self) -> f64 {
        self.strikethrough_position
            .unwrap_or_else(|| (self.ex_height() + self.strikethrough_thickness()) * 0.5)
    }
}

/// Integer grid metrics used by the renderer.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Metrics {
    /// Cell width in pixels.
    pub cell_width: u32,

    /// Cell height in pixels.
    pub cell_height: u32,

    /// Distance from the bottom of the cell to the text baseline.
    pub cell_baseline: u32,

    /// Distance from the top of the cell to the top of the underline.
    pub underline_position: u32,

    /// Underline thickness in pixels.
    pub underline_thickness: u32,

    /// Distance from the top of the cell to the top of the strikethrough.
    pub strikethrough_position: u32,

    /// Strikethrough thickness in pixels.
    pub strikethrough_thickness: u32,

    /// Distance from the top of the cell to the top of the overline.
    /// May be negative to place the overline above the cell.
    pub overline_position: i32,

    /// Overline thickness in pixels.
    pub overline_thickness: u32,

    /// Thickness of box-drawing characters in pixels.
    pub box_thickness: u32,

    /// Cursor stroke thickness in pixels.
    pub cursor_thickness: u32,

    /// Cursor height in pixels.
    pub cursor_height: u32,

    /// Constraint height for Nerd Font icons.
    pub icon_height: f64,

    /// Constraint height for single-cell Nerd Font icons.
    pub icon_height_single: f64,

    /// Unrounded face width.
    pub face_width: f64,

    /// Unrounded face height.
    pub face_height: f64,

    /// Offset from the bottom of the cell to the bottom of the face box.
    pub face_y: f64,
}

impl Metrics {
    /// Compute grid metrics from a loaded face at `size_px`.
    pub fn from_face(face: &FaceData, size_px: f32) -> Option<Self> {
        Some(Self::calc(FaceMetrics::from_face(face, size_px)?))
    }

    /// Round face metrics to the terminal grid.
    pub fn calc(face: FaceMetrics) -> Self {
        let face_width = face.cell_width;
        let face_height = face.line_height();

        let cell_width = face_width.round().max(1.0);
        let cell_height = face_height.round().max(1.0);

        let half_line_gap = face.line_gap / 2.0;
        let face_baseline = half_line_gap - face.descent;
        let cell_baseline = (face_baseline - (cell_height - face_height) / 2.0)
            .round()
            .clamp(0.0, cell_height);
        let top_to_baseline = cell_height - cell_baseline;
        let face_y = cell_baseline - face_baseline;

        let underline_thickness = face.underline_thickness().ceil().max(1.0);
        let strikethrough_thickness = face.strikethrough_thickness().ceil().max(1.0);
        let underline_position = (top_to_baseline - face.underline_position())
            .round()
            .max(0.0);
        let strikethrough_position = (top_to_baseline - face.strikethrough_position())
            .round()
            .max(0.0);

        let icon_height = face.ascent.min(2.0 * face_width).max(1.0);
        let icon_height_single = face.ascent.min(face_width).max(1.0);

        Self {
            cell_width: cell_width as u32,
            cell_height: cell_height as u32,
            cell_baseline: cell_baseline as u32,
            underline_position: underline_position as u32,
            underline_thickness: underline_thickness as u32,
            strikethrough_position: strikethrough_position as u32,
            strikethrough_thickness: strikethrough_thickness as u32,
            overline_position: 0,
            overline_thickness: underline_thickness as u32,
            box_thickness: underline_thickness as u32,
            cursor_thickness: 1,
            cursor_height: cell_height as u32,
            icon_height,
            icon_height_single,
            face_width,
            face_height,
            face_y,
        }
    }
}
