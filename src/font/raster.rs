//! Glyph rasterization into CPU masks.
//!
//! `swash` handles outlines, color outlines, and embedded bitmaps. The output
//! is either an 8-bit alpha mask or RGBA pixels, ready to be copied into an
//! atlas page.

use std::collections::HashMap;

use swash::scale::image::{Content, Image};
use swash::scale::{Render, ScaleContext, Source, StrikeWith};
use swash::zeno::{Angle, Format, Transform};

use super::{FaceData, FaceId};

/// Pixel size quantized to quarter-pixel steps for cache keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PixelSize(u32);

impl PixelSize {
    /// Quantize a pixel size for use as a cache key.
    pub fn from_px(px: f32) -> Self {
        Self((px.max(0.0) * 4.0).round() as u32)
    }

    /// The represented size in pixels.
    pub fn to_px(self) -> f32 {
        self.0 as f32 / 4.0
    }

    /// The underlying quarter-pixel value.
    pub const fn raw(self) -> u32 {
        self.0
    }
}

/// Cache key for a rasterized glyph.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct GlyphKey {
    /// Face containing the glyph.
    pub face: FaceId,

    /// Glyph id within the face.
    pub glyph_id: u16,

    /// Requested pixel size.
    pub size: PixelSize,

    /// Whether synthetic bold was requested.
    pub bold: bool,
    /// Shear an upright outline about its baseline.
    pub italic: bool,
}

/// Storage format of a rasterized glyph.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GlyphContent {
    /// One byte of coverage per pixel.
    Alpha,

    /// Four bytes of RGBA per pixel.
    Color,
}

impl GlyphContent {
    /// Bytes per pixel in the atlas.
    pub const fn bytes_per_pixel(self) -> usize {
        match self {
            Self::Alpha => 1,
            Self::Color => 4,
        }
    }
}

/// A rasterized glyph plus its placement relative to the baseline origin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RasterizedGlyph {
    /// Bitmap width in pixels.
    pub width: u32,

    /// Bitmap height in pixels.
    pub height: u32,

    /// Horizontal offset from the pen origin.
    pub left: i32,

    /// Vertical offset from the baseline to the top of the bitmap.
    pub top: i32,

    /// Pixel format of `data`.
    pub content: GlyphContent,

    /// Pixel data, row-major and tightly packed.
    pub data: Vec<u8>,
}

impl RasterizedGlyph {
    /// Whether this is an empty glyph, such as a space.
    pub const fn is_empty(&self) -> bool {
        self.width == 0 || self.height == 0
    }

    /// Bytes per row.
    pub const fn stride(&self) -> usize {
        self.width as usize * self.content.bytes_per_pixel()
    }
}

/// Glyph rasterizer with an internal cache.
pub struct Rasterizer {
    context: ScaleContext,
    cache: HashMap<GlyphKey, RasterizedGlyph>,
    hinting: bool,
}

impl Rasterizer {
    /// Create an empty rasterizer.
    pub fn new() -> Self {
        Self::with_hinting(true)
    }

    /// Create a rasterizer with the given outline hinting policy.
    pub fn with_hinting(hinting: bool) -> Self {
        Self {
            context: ScaleContext::new(),
            cache: HashMap::new(),
            hinting,
        }
    }

    /// Rasterize a glyph, returning the cached result if present.
    pub fn rasterize(&mut self, face: &FaceData, key: GlyphKey) -> Option<&RasterizedGlyph> {
        if !self.cache.contains_key(&key) {
            let glyph = self.rasterize_uncached(face, key)?;
            self.cache.insert(key, glyph);
        }
        self.cache.get(&key)
    }

    /// Rasterize without caching, for callers that own their own cache.
    pub fn rasterize_uncached(
        &mut self,
        face: &FaceData,
        key: GlyphKey,
    ) -> Option<RasterizedGlyph> {
        render(&mut self.context, face, key, self.hinting)
    }

    /// Drop every cached glyph, for example after a font size change.
    pub fn clear(&mut self) {
        self.cache.clear();
    }

    /// Number of cached glyphs.
    pub fn len(&self) -> usize {
        self.cache.len()
    }

    /// Whether the cache is empty.
    pub fn is_empty(&self) -> bool {
        self.cache.is_empty()
    }
}

impl Default for Rasterizer {
    fn default() -> Self {
        Self::new()
    }
}

const SOURCES: &[Source] = &[
    Source::ColorOutline(0),
    Source::ColorBitmap(StrikeWith::BestFit),
    Source::Outline,
    Source::Bitmap(StrikeWith::BestFit),
];

fn render(
    context: &mut ScaleContext,
    face: &FaceData,
    key: GlyphKey,
    hinting: bool,
) -> Option<RasterizedGlyph> {
    let font = face.swash_ref();
    let size_px = key.size.to_px();
    let mut scaler = context
        .builder(font)
        .size(size_px)
        .hint(hinting)
        .normalized_coords(&face.coords)
        .build();

    let mut render = Render::new(SOURCES);
    render.format(Format::Alpha);
    if key.italic {
        render.transform(Some(Transform::skew(Angle::from_degrees(12.), Angle::ZERO)));
    }
    if key.bold {
        // Match Ghostty's FreeType synthetic bold: ceil(height_26_6 * 64/2048)
        // in 26.6 units ≈ size_px/32 device pixels when height ≈ size.
        // The previous size/24 amount was ~33% heavier than Ghostty/WT peers.
        render.embolden((size_px / 32.0).max(0.25));
    }

    let image = render.render(&mut scaler, key.glyph_id)?;

    convert_image(image)
}

const fn swash_bytes_per_pixel(content: Content) -> usize {
    match content {
        Content::Mask => 1,
        Content::SubpixelMask | Content::Color => 4,
    }
}

fn convert_image(image: Image) -> Option<RasterizedGlyph> {
    if image.placement.width == 0 || image.placement.height == 0 {
        return Some(RasterizedGlyph {
            width: 0,
            height: 0,
            left: image.placement.left,
            top: image.placement.top,
            content: GlyphContent::Alpha,
            data: Vec::new(),
        });
    }

    let expected = image.placement.width as usize
        * image.placement.height as usize
        * swash_bytes_per_pixel(image.content);
    if image.data.len() < expected {
        return None;
    }

    let (content, data) = match image.content {
        Content::Mask => (GlyphContent::Alpha, image.data),
        Content::Color => (GlyphContent::Color, image.data),
        Content::SubpixelMask => {
            // We ask for alpha outlines, but a color/bitmap source can still
            // produce a subpixel mask. Collapse it to coverage for the
            // terminal's monochrome glyph atlas.
            let mut alpha = Vec::with_capacity(
                image.placement.width as usize * image.placement.height as usize,
            );
            for pixel in image.data.as_chunks::<4>().0 {
                alpha.push(pixel[0].max(pixel[1]).max(pixel[2]));
            }
            (GlyphContent::Alpha, alpha)
        }
    };

    Some(RasterizedGlyph {
        width: image.placement.width,
        height: image.placement.height,
        left: image.placement.left,
        top: image.placement.top,
        content,
        data,
    })
}
