//! CPU-side image placement math for the Linux Vulkan backend.
//!
//! This is a backend-neutral port of [`crate::renderer::win::image`]. It turns
//! the protocol-resolved [`ImagePlacement`] list in a [`RenderState`] into
//! surface-pixel quads per [`ImageLayer`]. Texture ownership, uploads, and
//! descriptors live in [`super::vulkan`].

use crate::renderer::SurfaceRect;
use crate::terminal::render::{ImageLayer, ImagePixels, ImagePlacement, RenderState};

/// One image rectangle ready for the Vulkan recorder.
#[derive(Debug, Clone, Copy)]
pub(super) struct ImageQuad {
    pub(super) tile_clip: Option<SurfaceRect>,
    /// Globally unique image-content generation, the texture cache key.
    pub(super) generation: u64,
    pub(super) layer: ImageLayer,
    /// Destination rectangle in surface pixels: `x, y, width, height`.
    pub(super) dst: [f32; 4],
    /// Source rectangle in texture pixels: `x, y, width, height`.
    pub(super) src: [f32; 4],
    /// `1 / texture size`, used to convert source pixels to UVs.
    pub(super) texel: [f32; 2],
    /// Opacity multiplier; texture pixels are already premultiplied.
    pub(super) alpha: f32,
}

/// Every image quad for one pane, plus the scissor they share.
pub(super) struct ImageDraws {
    /// Grid-clamped clip rectangle in surface pixels.
    pub(super) clip: SurfaceRect,
    pub(super) quads: Vec<ImageQuad>,
}

impl ImageDraws {
    pub(super) fn viewer(image: crate::renderer::ViewerImage<'_>) -> Self {
        Self {
            clip: image.clip,
            quads: image
                .visible()
                .map(|(tile, dst, clip)| {
                    let width = tile.pixels.width as f32;
                    let height = tile.pixels.height as f32;
                    ImageQuad {
                        tile_clip: Some(clip),
                        generation: tile.generation,
                        layer: ImageLayer::BelowText,
                        dst,
                        src: [0.0, 0.0, width, height],
                        texel: [1.0 / width, 1.0 / height],
                        alpha: 1.0,
                    }
                })
                .collect(),
        }
    }

    /// Collect one pane's image quads, mirroring the DX12 placement math.
    ///
    /// `grid_origin` is the unscrolled grid origin; `scroll_offset` is already
    /// scaled to surface pixels. Fractional pane/font motion is honored by
    /// `scale`, exactly like the text instances.
    pub(super) fn new(
        state: &RenderState,
        _surface: SurfaceRect,
        mut clip: SurfaceRect,
        grid_origin: [f32; 2],
        scale: f32,
        cell: [f32; 2],
        scroll_offset: f32,
    ) -> Self {
        // The text scissor can include leftover space beyond the last cell.
        // Clip images to the grid as well, including during pane/font motion.
        let grid_right = (grid_origin[0] + f32::from(state.cols) * cell[0] * scale).ceil() as u32;
        let grid_bottom = (grid_origin[1] + f32::from(state.rows) * cell[1] * scale).ceil() as u32;
        let right = clip
            .x
            .saturating_add(clip.width)
            .min(grid_right.max(clip.x));
        let bottom = clip
            .y
            .saturating_add(clip.height)
            .min(grid_bottom.max(clip.y));
        clip.width = right.saturating_sub(clip.x);
        clip.height = bottom.saturating_sub(clip.y);

        let origin = [grid_origin[0], grid_origin[1] - scroll_offset];
        let mut quads = Vec::new();
        if clip.width > 0 && clip.height > 0 && !state.image_pixels().is_empty() {
            let mut placements: Vec<_> = state.image_placement_iterator().collect();
            // The three layers are monotonic in z. Within each layer, draw in
            // increasing z, with image ID as the Kitty tie-breaker.
            placements.sort_by_key(|p| (p.z, p.image_id, p.protocol.kitty().placement_id));
            for placement in placements {
                let Some(pixels) = state.image_pixels().get(&placement.image_generation) else {
                    continue;
                };
                if let Some(quad) = quad(placement, pixels, clip, origin, scale, cell) {
                    quads.push(quad);
                }
            }
        }
        Self { clip, quads }
    }
}

fn quad(
    placement: ImagePlacement,
    pixels: &ImagePixels,
    clip: SurfaceRect,
    origin: [f32; 2],
    scale: f32,
    cell: [f32; 2],
) -> Option<ImageQuad> {
    let x = origin[0] + (placement.x as f32 * cell[0] + placement.offset_x as f32) * scale;
    let y = origin[1] + (placement.y as f32 * cell[1] + placement.offset_y as f32) * scale;
    let width = placement.width as f32 * scale;
    let height = placement.height as f32 * scale;
    if width <= 0.0
        || height <= 0.0
        || x + width <= clip.x as f32
        || y + height <= clip.y as f32
        || x >= clip.x as f32 + clip.width as f32
        || y >= clip.y as f32 + clip.height as f32
        || placement.source_width == 0
        || placement.source_height == 0
        || pixels.width == 0
        || pixels.height == 0
    {
        return None;
    }
    Some(ImageQuad {
        tile_clip: None,
        generation: placement.image_generation,
        layer: placement.layer,
        dst: [x, y, width, height],
        src: [
            placement.source_x as f32,
            placement.source_y as f32,
            placement.source_width as f32,
            placement.source_height as f32,
        ],
        texel: [1.0 / pixels.width as f32, 1.0 / pixels.height as f32],
        alpha: 1.0,
    })
}
