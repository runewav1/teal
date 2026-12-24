//! Background image and split appearance configuration.
//!
//! This ports the background-image and split-related fields of Ghostty's
//! `src/config/Config.zig`.
//!
//! # Divergence from Ghostty
//!
//! - `background-opacity` itself stays on [`super::Config`] because the
//!   renderer already reads it there.
//! - Image data is not loaded or validated here; only the path and display
//!   options are stored.

use super::color::{BorderColor, Color, TerminalColor};
use super::path::PathValue;
use super::value::{config_enum, flags_struct};

config_enum! {
    /// Where a background image is anchored.
    ///
    /// Mirrors `Config.BackgroundImagePosition`. `center` is accepted as an
    /// alias for `center-center`.
    pub enum BackgroundImagePosition {
        /// Top left corner.
        TopLeft = "top-left",
        /// Top center.
        TopCenter = "top-center",
        /// Top right corner.
        TopRight = "top-right",
        /// Center left.
        CenterLeft = "center-left",
        /// Center.
        CenterCenter = "center-center",
        /// Center right.
        CenterRight = "center-right",
        /// Bottom left corner.
        BottomLeft = "bottom-left",
        /// Bottom center.
        BottomCenter = "bottom-center",
        /// Bottom right corner.
        BottomRight = "bottom-right",
        /// Center, matching the upstream `center` spelling.
        #[default]
        Center = "center",
    }
}

config_enum! {
    /// How a background image is scaled.
    ///
    /// Mirrors `Config.BackgroundImageFit`.
    pub enum BackgroundImageFit {
        /// Scale to fit inside the terminal.
        #[default]
        Contain = "contain",
        /// Scale to cover the terminal.
        Cover = "cover",
        /// Stretch to the terminal size.
        Stretch = "stretch",
        /// Do not scale.
        None = "none",
    }
}

flags_struct! {
    /// When a zoomed split survives layout changes.
    ///
    /// Mirrors `Config.SplitPreserveZoom`.
    pub struct SplitPreserveZoom {
        /// Preserve zoom when navigating to another split.
        navigation = "navigation" : false,
    }
}

/// Background image and split appearance options.
#[derive(Debug, Clone, PartialEq)]
pub struct BackgroundConfig {
    /// `background-image`.
    pub image: Option<PathValue>,
    /// `background-image-opacity`.
    pub image_opacity: f32,
    /// `background-image-position`.
    pub image_position: BackgroundImagePosition,
    /// `background-image-fit`.
    pub image_fit: BackgroundImageFit,
    /// `background-image-repeat`.
    pub image_repeat: bool,
    /// `background-opacity-cells`.
    pub opacity_cells: bool,
    /// `pane:float-opacity`; unset uses the normal window background.
    pub floating_pane_opacity: Option<f64>,
    /// `pane:float-blur`, in logical pixels; zero disables in-window blur.
    pub floating_pane_blur: u32,
    /// `pane:float-corner-radius`, in logical pixels; zero is square corners.
    pub floating_pane_corner_radius: f64,
    /// `pane:corner-radius`, in logical pixels for tiled terminals.
    pub pane_corner_radius: f64,
    /// `pane:gap`, in logical pixels between adjacent tiles.
    pub pane_gap: u32,
    /// `pane:outer-gap`, in logical pixels. Unset follows `pane:gap`.
    pub pane_outer_gap: Option<u32>,
    /// `pane:border-width`, in logical pixels: outer width; adjacent tiles
    /// share the configured total stroke.
    pub border_width: u32,
    /// `pane:border-color`, also used for focus unless overridden.
    pub border_color: Option<BorderColor>,
    /// `pane:focus-border-color`, may be set alone for a focus-only outline.
    pub focus_border_color: Option<BorderColor>,
    /// `pane:unfocused-opacity`, clamped to `0.15..=1.0`.
    pub unfocused_split_opacity: f64,
    /// `pane:unfocused-fill`.
    pub unfocused_split_fill: Option<Color>,
    /// `pane:divider-color`.
    pub split_divider_color: Option<Color>,
    /// `pane:preserve-zoom`.
    pub split_preserve_zoom: SplitPreserveZoom,
}

impl Default for BackgroundConfig {
    fn default() -> Self {
        Self {
            image: None,
            image_opacity: 1.0,
            image_position: BackgroundImagePosition::Center,
            image_fit: BackgroundImageFit::Contain,
            image_repeat: false,
            opacity_cells: false,
            floating_pane_opacity: None,
            floating_pane_blur: 0,
            floating_pane_corner_radius: 0.0,
            pane_corner_radius: 0.0,
            pane_gap: 0,
            pane_outer_gap: None,
            border_width: 1,
            border_color: None,
            focus_border_color: None,
            unfocused_split_opacity: 0.7,
            unfocused_split_fill: None,
            split_divider_color: None,
            split_preserve_zoom: SplitPreserveZoom::default(),
        }
    }
}

impl BackgroundConfig {
    pub(crate) fn resolve_border(&self, colors: &super::Colors, focused: bool) -> Option<Color> {
        let bg = colors.background;
        let fg = colors.foreground;
        if focused && let Some(border) = self.focus_border_color {
            return Some(match border {
                BorderColor::Rgb(color) => color,
                BorderColor::Theme => match colors.cursor_color {
                    Some(TerminalColor::Rgb(cursor)) if cursor != bg => cursor,
                    _ => fg,
                },
            });
        }
        // A quarter-strength foreground works on both light and dark themes.
        let mix = |b: u8, f: u8| ((3 * u16::from(b) + u16::from(f) + 2) / 4) as u8;
        Some(match self.border_color? {
            BorderColor::Rgb(color) => color,
            BorderColor::Theme => Color::new(mix(bg.r, fg.r), mix(bg.g, fg.g), mix(bg.b, fg.b)),
        })
    }

    /// Reserve the same space in both focus states to keep grid sizes stable.
    pub(crate) fn border_inset(&self) -> u32 {
        if self.border_color.is_some() || self.focus_border_color.is_some() {
            self.border_width
        } else {
            0
        }
    }

    pub(crate) fn radius_px(&self, float_mix: f32, scale: f32) -> f32 {
        let mix = f64::from(float_mix);
        ((1.0 - mix) * self.pane_corner_radius + mix * self.floating_pane_corner_radius) as f32
            * scale
    }

    pub(crate) fn gap_px(&self, scale: f64) -> u32 {
        (f64::from(self.pane_gap) * scale).round() as u32
    }

    pub(crate) fn outer_gap_px(&self, scale: f64) -> u32 {
        (f64::from(self.pane_outer_gap.unwrap_or(self.pane_gap)) * scale).round() as u32
    }

    /// Total stroke shared by two adjacent tiles. Focus-only outlines have no
    /// neighboring stroke to combine with.
    pub(crate) fn shared_border_px(&self, scale: f64) -> u32 {
        if self.border_color.is_some() {
            (f64::from(self.border_width) * scale).round() as u32
        } else {
            0
        }
    }

    pub(crate) fn divider_slop(&self, scale: f64) -> f64 {
        (4.0 * scale).max(f64::from(self.gap_px(scale).div_ceil(2)))
    }

    /// Clamp values that Ghostty clamps during `Config.finalize`.
    pub const fn finalize(&mut self) {
        self.unfocused_split_opacity = self.unfocused_split_opacity.clamp(0.15, 1.0);
    }
}
