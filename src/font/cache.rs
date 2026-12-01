//! Convenience bridge between shaping, rasterization, and the atlas.
//!
//! The renderer asks for a glyph by face and glyph id; this cache rasterizes
//! it on first use, places it in the correct atlas, and returns the region.
//! Shaping stays on the owned [`FontStack`], so callers never need to juggle
//! the three pieces separately.

use super::{
    AtlasKind, AtlasRegion, AtlasSet, DirtyRegion, FaceId, FontStack, GlyphKey, Metrics, PixelSize,
    Rasterizer, ShapedGlyph, ShapedRun,
};

/// Precomputed instance fields for a single-codepoint ASCII glyph.
///
/// The UV rectangle, pixel size, and baseline/pen offsets depend only on the
/// atlas region and the selected size, so the renderer can build a quad every
/// repaint without repeating the float conversions.
#[derive(Debug, Clone, Copy)]
pub struct SimpleGlyph {
    /// Atlas containing the glyph.
    pub kind: AtlasKind,
    /// Page index inside that atlas.
    pub page: u32,
    /// Normalized texture coordinates.
    pub uv: [f32; 4],
    /// Pixel size of the glyph bitmap.
    pub size: [f32; 2],
    /// Horizontal offset from the pen origin.
    pub left: f32,
    /// Vertical offset from the baseline to the top of the bitmap.
    pub top: f32,
}

/// Owns the font stack, rasterizer, and atlases for one surface.
pub struct GlyphCache {
    stack: FontStack,
    rasterizer: Rasterizer,
    atlas: AtlasSet,
    /// Resolved `(face, glyph id)` for single-codepoint ASCII cells.
    ///
    /// Indexed by `[bold][codepoint]`. Face selection and the cmap lookup are
    /// stable for a loaded stack, so the cell walk can skip the emoji/fallback
    /// checks and the charmap query on every full repaint.
    simple_ascii: [[Option<(FaceId, u16)>; 128]; 2],
    /// Atlas region for the same ASCII cells at [`Self::ascii_region_px`].
    ///
    /// Saves the per-cell glyph-key hash during full repaints. Cleared when
    /// the shaping size changes or the atlas is reset.
    ascii_region: [[Option<SimpleGlyph>; 128]; 2],
    ascii_region_px: f32,
}

impl GlyphCache {
    /// Create a cache around an already-loaded font stack.
    pub fn new(stack: FontStack) -> Self {
        Self::with_hinting(stack, true)
    }

    pub(crate) fn with_hinting(stack: FontStack, hinting: bool) -> Self {
        Self {
            stack,
            rasterizer: Rasterizer::with_hinting(hinting),
            atlas: AtlasSet::new(),
            simple_ascii: [[None; 128]; 2],
            ascii_region: [[None; 128]; 2],
            ascii_region_px: 0.0,
        }
    }

    /// Replace both caches: masks with different hinting share glyph keys.
    #[cfg(windows)]
    pub(crate) fn set_hinting(&mut self, hinting: bool) {
        self.rasterizer = Rasterizer::with_hinting(hinting);
        self.atlas = AtlasSet::new();
        self.simple_ascii = [[None; 128]; 2];
        self.ascii_region = [[None; 128]; 2];
        self.ascii_region_px = 0.0;
    }

    /// The font stack.
    pub const fn stack(&self) -> &FontStack {
        &self.stack
    }

    /// The mutable font stack, for size changes or face queries.
    pub const fn stack_mut(&mut self) -> &mut FontStack {
        &mut self.stack
    }

    /// The current primary metrics.
    pub const fn metrics(&self) -> &Metrics {
        self.stack.metrics()
    }

    /// The atlases.
    pub const fn atlas(&self) -> &AtlasSet {
        &self.atlas
    }

    /// Shape text with per-cluster fallback.
    pub fn shape(&mut self, text: &str) -> Vec<ShapedRun> {
        self.stack.shape(text)
    }

    /// Shape styled text with per-cluster fallback.
    pub fn shape_style(&mut self, text: &str, bold: bool) -> Vec<ShapedRun> {
        self.stack.shape_style(text, bold)
    }

    /// Fast path for a single cell codepoint with no combining marks.
    ///
    /// Skips HarfBuzz and returns one cmap glyph on the resolved face. The
    /// advance is the grid cell width so the glyph stays column-aligned.
    pub fn shape_simple(&mut self, ch: char) -> Option<ShapedRun> {
        self.shape_simple_style(ch, false)
    }

    /// Like [`Self::shape_simple`], preferring the bold face when `bold`.
    pub fn shape_simple_style(&mut self, ch: char, bold: bool) -> Option<ShapedRun> {
        let (face, glyph_id) = self.simple_glyph(ch, bold)?;
        Some(ShapedRun {
            face,
            byte_range: 0..ch.len_utf8(),
            glyphs: vec![ShapedGlyph {
                glyph_id,
                cluster: 0,
                x_advance: self.stack.metrics().cell_width as f32,
                x_offset: 0.0,
                y_offset: 0.0,
            }],
        })
    }

    /// Resolve one codepoint to a face and glyph id without shaping.
    ///
    /// This is the allocation-free half of [`Self::shape_simple_style`]; the
    /// renderer uses it for the common single-codepoint cell path so a
    /// full-screen repaint does not allocate two `Vec`s per cell.
    pub fn simple_glyph(&mut self, ch: char, bold: bool) -> Option<(FaceId, u16)> {
        if ch == '\0' || ch == ' ' {
            return None;
        }
        let bold_index = usize::from(bold);
        if ch.is_ascii()
            && let Some((face, glyph_id)) = self.simple_ascii[bold_index][ch as usize]
        {
            return Some((face, glyph_id));
        }

        let mut tmp = [0u8; 4];
        let cluster = ch.encode_utf8(&mut tmp);
        let face = self.stack.face_for_cluster_style(cluster, bold);
        let glyph_id = self.stack.glyph_id(face, ch)?;
        if ch.is_ascii() {
            self.simple_ascii[bold_index][ch as usize] = Some((face, glyph_id));
        }
        Some((face, glyph_id))
    }

    /// Atlas region for one ASCII codepoint, cached at the current size.
    ///
    /// Returns `None` for non-ASCII characters or glyphs that need the normal
    /// fallback path.
    pub fn simple_glyph_region(&mut self, ch: char, bold: bool) -> Option<SimpleGlyph> {
        if !ch.is_ascii() || ch == '\0' || ch == ' ' {
            return None;
        }
        let bold_index = usize::from(bold);
        if let Some(glyph) = self.ascii_region[bold_index][ch as usize] {
            return Some(glyph);
        }
        let (face, glyph_id) = self.simple_glyph(ch, bold)?;
        let region = self.glyph(face, glyph_id, bold)?;
        let glyph = SimpleGlyph {
            kind: region.kind,
            page: region.page,
            uv: region.uv(),
            size: [region.width as f32, region.height as f32],
            left: region.left as f32,
            top: region.top as f32,
        };
        self.ascii_region[bold_index][ch as usize] = Some(glyph);
        Some(glyph)
    }

    /// Get or rasterize a glyph and place it in the atlas.
    ///
    /// `bold` requests synthetic embolden only when `face` is not already the
    /// primary bold face (Ghostty / WT use a real bold weight when available).
    pub fn glyph(&mut self, face: FaceId, glyph_id: u16, bold: bool) -> Option<AtlasRegion> {
        let synthetic = bold && !self.stack.is_bold_face(face);
        let key = GlyphKey {
            face,
            glyph_id,
            size: PixelSize::from_px(self.stack.size_px()),
            bold: synthetic,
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
        let synthetic = bold && !self.stack.is_bold_face(face);
        let key = GlyphKey {
            face,
            glyph_id,
            size: PixelSize::from_px(self.stack.size_px()),
            bold: synthetic,
        };
        self.atlas.get(&key).is_some()
    }

    /// Take dirty atlas regions for upload.
    pub fn take_dirty(&mut self) -> Vec<(AtlasKind, u32, DirtyRegion)> {
        self.atlas.take_dirty()
    }

    /// Switch shaping size without discarding size-keyed atlas entries.
    pub fn select_size(&mut self, size_px: f32) -> anyhow::Result<()> {
        if (size_px - self.ascii_region_px).abs() > f32::EPSILON {
            self.ascii_region = [[None; 128]; 2];
            self.ascii_region_px = size_px;
        }
        self.stack.set_size(size_px)
    }

    /// Drop size-keyed glyphs and reset the CPU atlas.
    pub fn clear_glyphs(&mut self) {
        self.rasterizer.clear();
        self.atlas = AtlasSet::new();
        self.simple_ascii = [[None; 128]; 2];
        self.ascii_region = [[None; 128]; 2];
        self.ascii_region_px = 0.0;
    }

    /// Change the font size, dropping every dependent cache entry.
    pub fn set_size(&mut self, size_px: f32) -> anyhow::Result<()> {
        self.stack.set_size(size_px)?;
        self.clear_glyphs();
        Ok(())
    }
}
