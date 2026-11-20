//! Convenience bridge between shaping, rasterization, and the atlas.
//!
//! The renderer asks for a glyph by face and glyph id; this cache rasterizes
//! it on first use, places it in the correct atlas, and returns the region.
//! Shaping stays on the owned [`FontStack`], so callers never need to juggle
//! the three pieces separately.

use super::{
    AtlasKind, AtlasRegion, AtlasSet, DirtyRegion, FaceId, FontStack, GlyphKey, Metrics, PixelSize,
    Rasterizer, ShapedRun,
};

/// Owns the font stack, rasterizer, and atlases for one surface.
pub struct GlyphCache {
    stack: FontStack,
    rasterizer: Rasterizer,
    atlas: AtlasSet,
}

impl GlyphCache {
    /// Create a cache around an already-loaded font stack.
    pub fn new(stack: FontStack) -> Self {
        Self {
            stack,
            rasterizer: Rasterizer::new(),
            atlas: AtlasSet::new(),
        }
    }

    /// The font stack.
    pub fn stack(&self) -> &FontStack {
        &self.stack
    }

    /// The mutable font stack, for size changes or face queries.
    pub fn stack_mut(&mut self) -> &mut FontStack {
        &mut self.stack
    }

    /// The current primary metrics.
    pub fn metrics(&self) -> &Metrics {
        self.stack.metrics()
    }

    /// The atlases.
    pub fn atlas(&self) -> &AtlasSet {
        &self.atlas
    }

    /// Shape text with per-cluster fallback.
    pub fn shape(&mut self, text: &str) -> Vec<ShapedRun> {
        self.stack.shape(text)
    }

    /// Get or rasterize a glyph and place it in the atlas.
    pub fn glyph(&mut self, face: FaceId, glyph_id: u16, bold: bool) -> Option<AtlasRegion> {
        let key = GlyphKey {
            face,
            glyph_id,
            size: PixelSize::from_px(self.stack.size_px()),
            bold,
        };

        if let Some(region) = self.atlas.get(&key) {
            return Some(*region);
        }

        let face_data = self.stack.face(face);
        let raster = self.rasterizer.rasterize(face_data, key)?;
        self.atlas.insert(key, raster)
    }

    /// Whether a glyph is already in the atlas.
    pub fn contains(&self, face: FaceId, glyph_id: u16, bold: bool) -> bool {
        let key = GlyphKey {
            face,
            glyph_id,
            size: PixelSize::from_px(self.stack.size_px()),
            bold,
        };
        self.atlas.get(&key).is_some()
    }

    /// Take dirty atlas regions for upload.
    pub fn take_dirty(&mut self) -> Vec<(AtlasKind, u32, DirtyRegion)> {
        self.atlas.take_dirty()
    }

    /// Change the font size, dropping every dependent cache entry.
    pub fn set_size(&mut self, size_px: f32) -> anyhow::Result<()> {
        self.stack.set_size(size_px)?;
        self.rasterizer.clear();
        self.atlas = AtlasSet::new();
        Ok(())
    }
}
