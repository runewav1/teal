//! Renderer-facing placement of a Kitty graphics image.
//!
//! This is a port of `src/terminal/kitty/graphics_render.zig`.

use super::super::pagelist::Pin;

/// A render placement positions a Kitty graphics image on the screen.
///
/// It is broken down into the fields a renderer needs: a grid anchor plus a
/// pixel offset, a source rectangle in the image, and a destination size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Placement {
    /// The top-left corner of the image in grid coordinates.
    pub top_left: Pin,

    /// The offset in pixels from the top-left corner of the grid cell.
    pub offset_x: u32,
    pub offset_y: u32,

    /// The source rectangle of the image to render.
    ///
    /// This does not have to match the destination size; the renderer is
    /// expected to scale the image to fit.
    pub source_x: u32,
    pub source_y: u32,
    pub source_width: u32,
    pub source_height: u32,

    /// The final width and height of the image in pixels.
    pub dest_width: u32,
    pub dest_height: u32,
}

impl Placement {
    /// A placement anchored at `top_left` with all optional fields zeroed.
    pub const fn new(top_left: Pin) -> Self {
        Self {
            top_left,
            offset_x: 0,
            offset_y: 0,
            source_x: 0,
            source_y: 0,
            source_width: 0,
            source_height: 0,
            dest_width: 0,
            dest_height: 0,
        }
    }
}
