//! Platform-neutral application shell drawing.
//!
//! The shell is the layer above terminal content. It owns window chrome and the
//! shared command island that Partty anchors below the tab area; the palette,
//! settings, theme picker, and find bar are later views of the same island.
//!
//! Items share a z-order with terminal panes. Panel colors are premultiplied;
//! text colors are straight RGBA so glyph coverage is applied exactly once.

use super::effects::RoundedMask;
use super::{BackdropBlur, SurfaceRect};

/// Stacking band for a shell panel.
///
/// These bands provide default z-indices above terminal panes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ShellLayer {
    /// Window chrome, such as the titlebar/tab strip.
    Chrome = 0,
    /// The shared command island (palette, settings, theme, find).
    Island = 1,
    /// Menus and tooltips above the island.
    Overlay = 2,
}

impl ShellLayer {
    /// Base z-index for items in this band.
    pub const fn z_index(self) -> u64 {
        (1 << 32) + self as u64
    }
}

/// One rounded, optionally bordered panel.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ShellPanel {
    /// Back-to-front order, shared with terminal panes.
    pub z_index: u64,
    /// Filter applied to layers below the panel.
    pub backdrop_blur: BackdropBlur,
    /// Pixel rectangle.
    pub rect: SurfaceRect,
    /// Optional axis-aligned clip in surface pixels.
    pub clip: Option<SurfaceRect>,
    /// Per-corner radius in pixels: top-left, top-right, bottom-right,
    /// bottom-left. The command island uses square top corners and rounded
    /// bottom corners so it joins the chrome edge, like Partty's island.
    pub radii: [f32; 4],
    /// Premultiplied RGBA fill.
    pub fill: [u8; 4],
    /// Premultiplied RGBA border.
    pub border: [u8; 4],
    /// Border width in pixels. Zero disables the border.
    pub border_width: f32,
}

impl ShellPanel {
    /// A panel with one radius on every corner.
    #[must_use]
    pub fn solid(
        layer: ShellLayer,
        rect: SurfaceRect,
        radius: f32,
        rgb: [u8; 3],
        alpha: f32,
    ) -> Self {
        Self {
            z_index: layer.z_index(),
            backdrop_blur: BackdropBlur::default(),
            rect,
            clip: None,
            radii: [radius; 4],
            fill: premultiply(rgb, alpha),
            border: [0; 4],
            border_width: 0.0,
        }
    }

    /// Override the default stacking band.
    #[must_use]
    pub const fn with_z_index(mut self, z_index: u64) -> Self {
        self.z_index = z_index;
        self
    }

    /// Blur the layers behind the rounded panel before drawing its tint and border.
    #[must_use]
    pub fn with_backdrop_blur(self, radius: f32) -> Self {
        self.with_backdrop(BackdropBlur::new(radius))
    }

    /// Set the backdrop radius and strength independently of the material.
    #[must_use]
    pub const fn with_backdrop(mut self, blur: BackdropBlur) -> Self {
        self.backdrop_blur = blur;
        self
    }

    /// Clip the material and its backdrop effect to the same visible region.
    #[must_use]
    pub const fn with_clip(mut self, clip: SurfaceRect) -> Self {
        self.clip = Some(clip);
        self
    }

    /// Replace the per-corner radii.
    #[must_use]
    pub const fn with_radii(mut self, radii: [f32; 4]) -> Self {
        self.radii = radii;
        self
    }

    /// Add a border with the given color, alpha, and pixel width.
    #[must_use]
    pub fn with_border(mut self, rgb: [u8; 3], alpha: f32, width: f32) -> Self {
        self.border = premultiply(rgb, alpha);
        self.border_width = width.max(0.0);
        self
    }

    /// True when this panel covers no pixels.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.rect.is_empty()
    }

    /// Mask shared by the panel material and any backdrop effect.
    pub const fn mask(&self) -> RoundedMask {
        RoundedMask {
            rect: self.rect,
            radii: self.radii,
            clip: self.clip,
        }
    }
}

/// Horizontal alignment around a text item's baseline anchor.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TextAlign {
    /// The anchor is at the left edge.
    #[default]
    Left,
    /// The anchor is at the center.
    Center,
    /// The anchor is at the right edge.
    Right,
}

/// A shaped, single-line label independent of the terminal grid.
#[derive(Debug, Clone, Copy)]
pub struct ShellText<'a> {
    /// Equal z-indices retain submission order.
    pub z_index: u64,
    /// Text to shape, using the renderer's configured font and fallback.
    pub text: &'a str,
    /// Horizontal anchor and baseline, in surface pixels.
    pub anchor: [f32; 2],
    /// Font size in logical pixels; the backend applies the window DPI.
    pub size: f32,
    /// Straight RGBA, including label opacity.
    pub color: [u8; 4],
    /// Optional axis-aligned clip in surface pixels.
    pub clip: Option<SurfaceRect>,
    /// Horizontal alignment around the anchor.
    pub align: TextAlign,
    /// Use the configured font's bold face.
    pub bold: bool,
}

impl<'a> ShellText<'a> {
    /// Create a left-aligned label in the given stacking band.
    pub const fn new(
        layer: ShellLayer,
        text: &'a str,
        anchor: [f32; 2],
        size: f32,
        color: [u8; 4],
    ) -> Self {
        Self {
            z_index: layer.z_index(),
            text,
            anchor,
            size,
            color,
            clip: None,
            align: TextAlign::Left,
            bold: false,
        }
    }
}

/// One shell draw, ordered with other shell items and terminal panes.
#[derive(Debug, Clone, Copy)]
pub enum ShellItem<'a> {
    /// Rounded fill, border, and optional backdrop effect.
    Panel(ShellPanel),
    /// Single-line shaped text.
    Text(ShellText<'a>),
}

impl ShellItem<'_> {
    /// Back-to-front order; equal values keep submission order.
    pub const fn z_index(&self) -> u64 {
        match self {
            Self::Panel(panel) => panel.z_index,
            Self::Text(text) => text.z_index,
        }
    }
}

/// Premultiply an RGB color by `alpha` (`0.0..=1.0`).
#[must_use]
pub fn premultiply(rgb: [u8; 3], alpha: f32) -> [u8; 4] {
    let alpha = (alpha.clamp(0.0, 1.0) * 255.0).round() as u8;
    let channel = |value: u8| ((u16::from(value) * u16::from(alpha) + 127) / 255) as u8;
    [channel(rgb[0]), channel(rgb[1]), channel(rgb[2]), alpha]
}

/// One frame of shell geometry.
#[derive(Debug, Clone, Copy, Default)]
pub struct ShellFrame<'a> {
    /// Shapes and text in submission order. Equal z-indices keep this order.
    pub items: &'a [ShellItem<'a>],
}

impl<'a> ShellFrame<'a> {
    /// An empty frame; drawing it is a no-op.
    pub const EMPTY: Self = Self::new(&[]);

    /// Borrow a frame's items without allocating or copying them.
    pub const fn new(items: &'a [ShellItem<'a>]) -> Self {
        Self { items }
    }

    /// True when the frame has no items.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
}

/// The shared command-island geometry: centered at the top of `anchor`, with
/// square top corners and rounded bottom corners.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct IslandLayout {
    /// Pixel rectangle.
    pub rect: SurfaceRect,
    /// Per-corner radii: top-left, top-right, bottom-right, bottom-left.
    pub radii: [f32; 4],
}

/// Lay out the command island inside `anchor` (normally the content area just
/// below the chrome).
///
/// The island hangs from the anchor's top edge and is centered horizontally.
/// Its width is clamped to the anchor minus `inset` on both sides, and its
/// height to the anchor. The top corners stay square because the island joins
/// the chrome; the bottom corners are rounded.
#[must_use]
pub fn island_layout(
    anchor: SurfaceRect,
    width: u32,
    height: u32,
    inset: u32,
    radius: f32,
) -> IslandLayout {
    let max_width = anchor.width.saturating_sub(inset.saturating_mul(2)).max(1);
    let width = width.clamp(1, max_width);
    let height = height.min(anchor.height).max(1);
    IslandLayout {
        rect: SurfaceRect {
            x: anchor.x + (anchor.width.saturating_sub(width)) / 2,
            y: anchor.y,
            width,
            height,
        },
        radii: [0.0, 0.0, radius.max(0.0), radius.max(0.0)],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn premultiplies_alpha() {
        assert_eq!(premultiply([255, 128, 0], 0.5), [128, 64, 0, 128]);
        assert_eq!(premultiply([10, 20, 30], 1.0), [10, 20, 30, 255]);
        assert_eq!(premultiply([10, 20, 30], 0.0), [0, 0, 0, 0]);
    }

    #[test]
    fn island_is_centered_and_joins_the_top_edge() {
        let anchor = SurfaceRect {
            x: 10,
            y: 40,
            width: 800,
            height: 600,
        };
        let island = island_layout(anchor, 560, 220, 24, 18.0);
        assert_eq!(island.rect.x, 130);
        assert_eq!(island.rect.y, 40);
        assert_eq!(island.rect.width, 560);
        assert_eq!(island.rect.height, 220);
        assert_eq!(island.radii, [0.0, 0.0, 18.0, 18.0]);
    }

    #[test]
    fn island_clamps_to_the_anchor() {
        let anchor = SurfaceRect {
            x: 0,
            y: 0,
            width: 300,
            height: 100,
        };
        let island = island_layout(anchor, 900, 900, 24, 18.0);
        assert_eq!(island.rect.width, 252);
        assert_eq!(island.rect.height, 100);
        assert_eq!(island.rect.x, 24);
    }

    #[test]
    fn island_never_becomes_zero_sized() {
        let anchor = SurfaceRect {
            x: 0,
            y: 0,
            width: 0,
            height: 0,
        };
        let island = island_layout(anchor, 10, 10, 24, 18.0);
        assert_eq!(island.rect.width, 1);
        assert_eq!(island.rect.height, 1);
    }

    #[test]
    fn empty_frame_is_empty() {
        assert!(ShellFrame::EMPTY.is_empty());
        assert!(
            ShellPanel::solid(
                ShellLayer::Chrome,
                SurfaceRect {
                    x: 0,
                    y: 0,
                    width: 0,
                    height: 10,
                },
                0.0,
                [0, 0, 0],
                1.0,
            )
            .is_empty()
        );
    }
}
