//! Platform-neutral in-window effects.

use super::SurfaceRect;

/// Screen-space mask for a panel or isolated layer.
#[derive(Debug, Clone, Copy)]
pub struct RoundedMask {
    /// Shape bounds in physical pixels.
    pub rect: SurfaceRect,
    /// Fractional translation in physical pixels.
    pub offset: [f32; 2],
    /// Radius and local Y of the circle centers for top-edge shoulders.
    pub shoulders: [f32; 2],
    /// Top-left, top-right, bottom-right, and bottom-left corner radii.
    pub radii: [f32; 4],
    /// Optional axis-aligned clip, independent of the shape bounds.
    pub clip: Option<SurfaceRect>,
}

impl RoundedMask {
    /// A square-cornered mask with no additional clip.
    pub const fn rectangle(rect: SurfaceRect) -> Self {
        Self {
            rect,
            offset: [0.0; 2],
            shoulders: [0.0; 2],
            radii: [0.0; 4],
            clip: None,
        }
    }

    /// The pixel region that could be drawn, before testing the rounded corners.
    pub fn visible_in(self, surface: SurfaceRect) -> SurfaceRect {
        let mut bounds = self.rect.translated(self.offset);
        let [radius, _] = self.shoulders;
        if !bounds.is_empty() && radius > 0.0 {
            let x = self.rect.x as f32 + self.offset[0];
            let left = (x - radius).floor() as u32;
            let right = (x + self.rect.width as f32 + radius).ceil() as u32;
            bounds.x = left;
            bounds.width = right.saturating_sub(left);
        }
        bounds
            .intersection(self.clip.unwrap_or(surface))
            .intersection(surface)
    }
}

/// Blur the already-drawn layers behind a shape. Radius is in physical pixels;
/// strength controls how much of the filtered image replaces the original.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct BackdropBlur {
    radius: f32,
    strength: f32,
}

impl BackdropBlur {
    /// Largest supported sample radius in physical pixels.
    pub const MAX_RADIUS: f32 = 64.0;

    /// A full-strength blur at the given radius.
    pub const fn new(radius: f32) -> Self {
        Self::with_strength(radius, 1.0)
    }

    /// Construct a blur with independent radius and strength.
    #[allow(
        clippy::manual_clamp,
        reason = "max maps NaN to zero before upload to the shader"
    )]
    pub const fn with_strength(radius: f32, strength: f32) -> Self {
        Self {
            radius: radius.max(0.0).min(Self::MAX_RADIUS),
            strength: strength.max(0.0).min(1.0),
        }
    }

    /// Sample radius in physical pixels.
    pub const fn radius(self) -> f32 {
        self.radius
    }

    /// Fraction of the filtered image to use, from zero to one.
    pub const fn strength(self) -> f32 {
        self.strength
    }

    /// A zero radius or zero strength leaves the backdrop unchanged.
    pub const fn enabled(self) -> bool {
        self.radius > 0.0 && self.strength > 0.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blur_normalizes_inputs_and_disables_zero_strength() {
        let blur = BackdropBlur::with_strength(100.0, 0.25);
        assert_eq!(blur.radius(), BackdropBlur::MAX_RADIUS);
        assert_eq!(blur.strength(), 0.25);
        assert!(blur.enabled());
        assert!(!BackdropBlur::new(f32::NAN).enabled());
        assert!(!BackdropBlur::with_strength(5.0, 0.0).enabled());
    }

    #[test]
    fn mask_clip_preserves_the_original_shape() {
        let rect = |x, y, width, height| SurfaceRect {
            x,
            y,
            width,
            height,
        };
        let mask = RoundedMask {
            offset: [0.0; 2],
            shoulders: [0.0; 2],
            rect: rect(10, 20, 60, 50),
            radii: [8.0; 4],
            clip: Some(rect(25, 10, 40, 30)),
        };
        assert_eq!(mask.visible_in(rect(0, 0, 40, 90)), rect(25, 20, 15, 20));
        assert!(mask.visible_in(rect(0, 0, 20, 90)).is_empty());
        assert_eq!(mask.rect, rect(10, 20, 60, 50));
    }
}
