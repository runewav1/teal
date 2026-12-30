//! Cell and decoration metrics derived from a font face.
//!
//! The line gap is split evenly above and below the face, cell dimensions are
//! rounded to whole pixels, and decoration positions are derived from the
//! rounded cell. Font-relative positions use pixels with positive Y up.

use swash::FontRef;

use super::FaceData;
use crate::config::font::MetricModifier;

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
        let metrics = font.metrics(&face.coords).scale(size_px);
        let glyph_metrics = font.glyph_metrics(&face.coords).scale(size_px);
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

    cell_x_offset: f32,
}

impl Metrics {
    /// Compute grid metrics from a loaded face at `size_px`.
    pub fn from_face(face: &FaceData, size_px: f32) -> Option<Self> {
        Some(Self::calc(FaceMetrics::from_face(face, size_px)?))
    }

    pub(super) fn adjusted(
        mut self,
        cell_width: Option<MetricModifier>,
        cell_height: Option<MetricModifier>,
    ) -> Self {
        if let Some(modifier) = cell_width {
            let original = self.cell_width;
            self.cell_width = apply_modifier(original, modifier);
            self.cell_x_offset = (self.cell_width as f32 - original as f32) / 2.0;
        }

        if let Some(modifier) = cell_height {
            let original = self.cell_height;
            let adjusted = apply_modifier(original, modifier);
            if adjusted != original {
                let diff = f64::from(adjusted) - f64::from(original);
                let half = diff / 2.0;
                let top_gets_extra =
                    self.face_y - (f64::from(original) - self.face_height) / 2.0 > 0.0;
                let (top, bottom) = if top_gets_extra {
                    (half.ceil(), half.floor())
                } else {
                    (half.floor(), half.ceil())
                };

                self.cell_height = adjusted;
                self.cell_baseline = add_offset(self.cell_baseline, bottom).min(adjusted);
                self.face_y += bottom;
                self.underline_position = add_offset(self.underline_position, top).min(adjusted);
                self.strikethrough_position =
                    add_offset(self.strikethrough_position, top).min(adjusted);
                self.overline_position = add_signed_offset(self.overline_position, top);
            }
        }

        self
    }

    pub const fn cell_x_offset(&self) -> f32 {
        self.cell_x_offset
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
            cell_x_offset: 0.0,
        }
    }
}

// Keep extreme modifiers from producing grids that overflow surface math.
const MAX_CELL_DIMENSION: u32 = 1024;

fn apply_modifier(value: u32, modifier: MetricModifier) -> u32 {
    let adjusted = match modifier {
        MetricModifier::Percent(factor) => f64::from(value) * factor.max(0.0),
        MetricModifier::Absolute(delta) => f64::from(value) + f64::from(delta),
    };
    if adjusted.is_nan() {
        value
    } else {
        adjusted.round().clamp(1.0, f64::from(MAX_CELL_DIMENSION)) as u32
    }
}

fn add_offset(value: u32, offset: f64) -> u32 {
    (f64::from(value) + offset).clamp(0.0, f64::from(u32::MAX)) as u32
}

fn add_signed_offset(value: i32, offset: f64) -> i32 {
    (f64::from(value) + offset).clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    fn face() -> FaceMetrics {
        FaceMetrics {
            px_per_em: 16.0,
            cell_width: 10.0,
            ascent: 15.0,
            descent: -5.0,
            line_gap: 2.0,
            underline_position: Some(-2.0),
            underline_thickness: Some(1.0),
            strikethrough_position: Some(4.0),
            strikethrough_thickness: Some(1.0),
            cap_height: Some(10.0),
            ex_height: Some(6.0),
        }
    }

    #[test]
    fn cell_width_adjusts_and_offsets_glyphs_for_centering() {
        let base = Metrics::calc(face());
        assert_eq!(base.cell_width, 10);
        assert_eq!(base.cell_x_offset(), 0.0);

        let wide = base.adjusted(Some(MetricModifier::Absolute(4)), None);
        assert_eq!(wide.cell_width, 14);
        assert_eq!(wide.cell_x_offset(), 2.0);

        let percent = base.adjusted(Some(MetricModifier::Percent(1.2)), None);
        assert_eq!(percent.cell_width, 12);
        assert_eq!(percent.cell_x_offset(), 1.0);

        let narrow = base.adjusted(Some(MetricModifier::Absolute(-3)), None);
        assert_eq!(narrow.cell_width, 7);
        assert_eq!(narrow.cell_x_offset(), -1.5);
    }

    #[test]
    fn cell_height_adjusts_center_baseline_and_decorations() {
        let base = Metrics::calc(face());
        assert_eq!(base.cell_height, 22);
        assert_eq!(base.cell_baseline, 6);

        let tall = base.adjusted(None, Some(MetricModifier::Absolute(10)));
        assert_eq!(tall.cell_height, 32);
        assert_eq!(tall.cell_baseline, 11);
        assert_eq!(tall.face_y, 5.0);
        assert_eq!(tall.underline_position, 23);
        assert_eq!(tall.strikethrough_position, 17);
        assert_eq!(tall.overline_position, 5);
        assert_eq!(tall.cursor_height, base.cell_height);

        let half = base.adjusted(None, Some(MetricModifier::Percent(0.5)));
        assert_eq!(half.cell_height, 11);
        assert_eq!(half.cell_baseline, 1);
        assert_eq!(half.face_y, -5.0);
        assert_eq!(half.underline_position, 11);
        assert_eq!(half.strikethrough_position, 6);
        assert_eq!(half.overline_position, -6);
    }

    #[test]
    fn odd_height_growth_puts_extra_pixel_on_the_side_baseline_needs() {
        let mut face = face();
        face.ascent = 14.4;
        face.line_gap = 2.2;
        let base = Metrics::calc(face);
        assert_eq!(base.cell_height, 22);
        assert_eq!(base.cell_baseline, 6);
        assert!((base.face_y + 0.1).abs() < 1e-9);

        let adjusted = base.adjusted(None, Some(MetricModifier::Absolute(1)));
        assert_eq!(adjusted.cell_height, 23);
        assert_eq!(adjusted.cell_baseline, 7);
        assert!((adjusted.face_y - 0.9).abs() < 1e-9);
        assert_eq!(adjusted.underline_position, base.underline_position);
        assert_eq!(adjusted.strikethrough_position, base.strikethrough_position);
        assert_eq!(adjusted.overline_position, 0);
    }

    #[test]
    fn extreme_adjustments_stay_within_bounds() {
        let base = Metrics::calc(face());

        let minimal = base.adjusted(
            Some(MetricModifier::Percent(0.0)),
            Some(MetricModifier::Absolute(i32::MIN)),
        );
        assert_eq!(minimal.cell_width, 1);
        assert_eq!(minimal.cell_height, 1);
        assert_eq!(minimal.cell_x_offset(), -4.5);
        assert!(minimal.cell_baseline <= minimal.cell_height);
        assert!(minimal.underline_position <= minimal.cell_height);
        assert!(minimal.strikethrough_position <= minimal.cell_height);

        let large = base.adjusted(Some(MetricModifier::Absolute(i32::MAX)), None);
        assert_eq!(large.cell_width, MAX_CELL_DIMENSION);

        let huge = base.adjusted(
            Some(MetricModifier::Percent(1e300)),
            Some(MetricModifier::Percent(1e300)),
        );
        assert_eq!(huge.cell_width, MAX_CELL_DIMENSION);
        assert_eq!(huge.cell_height, MAX_CELL_DIMENSION);
        assert!(huge.cell_baseline <= huge.cell_height);
        assert!(huge.underline_position <= huge.cell_height);
        assert!(huge.strikethrough_position <= huge.cell_height);
    }
}
