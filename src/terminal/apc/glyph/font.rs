//! Minimal subset of `src/font/Glyph.zig` used by the Glyph Protocol.
//!
//! The glossary stores authoring metrics and a renderer-neutral constraint for
//! each registered outline. The actual rasterizer will consume these values
//! later; this module only defines the data model.

/// Metrics describing the authored glyph coordinate space.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DesignMetrics {
    /// Units-per-em for outline/design coordinates.
    pub units_per_em: u32,

    /// Authored advance width in design units.
    pub advance_width: u32,

    /// Authored line height in design units.
    pub line_height: u32,
}

/// Constraint and alignment properties for a glyph.
///
/// See the `constraint` field on [`super::glossary::Entry`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Constraint {
    /// Sizing rule.
    pub size: Size,

    /// Vertical alignment rule.
    pub align_vertical: Align,

    /// Horizontal alignment rule.
    pub align_horizontal: Align,

    /// Top padding when resizing.
    pub pad_top: f64,

    /// Left padding when resizing.
    pub pad_left: f64,

    /// Right padding when resizing.
    pub pad_right: f64,

    /// Bottom padding when resizing.
    pub pad_bottom: f64,
}

impl Constraint {
    /// Don't constrain the glyph in any way.
    pub const NONE: Constraint = Constraint {
        size: Size::None,
        align_vertical: Align::None,
        align_horizontal: Align::None,
        pad_top: 0.0,
        pad_left: 0.0,
        pad_right: 0.0,
        pad_bottom: 0.0,
    };
}

impl Default for Constraint {
    fn default() -> Self {
        Self::NONE
    }
}

/// Sizing rule for a constrained glyph.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Size {
    /// Don't change the size of this glyph.
    None,

    /// Scale the glyph down if needed to fit within the bounds,
    /// preserving aspect ratio.
    Fit,

    /// Scale the glyph up or down to exactly match the bounds,
    /// preserving aspect ratio.
    Cover,

    /// Scale the glyph down if needed to fit within the bounds,
    /// preserving aspect ratio. If the glyph doesn't cover a single cell,
    /// scale up. If the glyph exceeds a single cell but is within the
    /// bounds, do nothing. (Nerd Font specific rule.)
    FitCover1,

    /// Stretch the glyph to exactly fit the bounds in both directions,
    /// disregarding aspect ratio.
    Stretch,
}

/// Alignment rule for a constrained glyph.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Align {
    /// Don't move the glyph on this axis.
    None,

    /// Move the glyph so that its leading (bottom/left) edge aligns with
    /// the leading edge of the axis.
    Start,

    /// Move the glyph so that its trailing (top/right) edge aligns with
    /// the trailing edge of the axis.
    End,

    /// Move the glyph so that it is centered on this axis.
    Center,

    /// Move the glyph so that it is centered on this axis, but always with
    /// respect to the first cell even for multi-cell constraints.
    /// (Nerd Font specific rule.)
    Center1,
}
