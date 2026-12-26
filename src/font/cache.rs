//! Convenience bridge between shaping, rasterization, and the atlas.
//!
//! The renderer asks for a glyph by face and glyph id; this cache rasterizes
//! it on first use, places it in the correct atlas, and returns the region.
//! Shaping stays on the owned [`FontStack`], so callers never need to juggle
//! the three pieces separately.

use super::{
    AtlasKind, AtlasRegion, AtlasSet, Attributes, DirtyRegion, FaceId, FontStack, GlyphKey,
    Metrics, PixelSize, Rasterizer, ShapedGlyph, ShapedRun,
};

/// Parse `font-feature` entries, which may hold several comma-separated
/// features. Entries the shaper does not understand are ignored.
fn parse_terminal_features(features: &[String]) -> Vec<rustybuzz::Feature> {
    features
        .iter()
        .flat_map(|entry| entry.split(','))
        .filter_map(|feature| feature.trim().parse().ok())
        .collect()
}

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

// Keep the four style tables off the Windows event thread's stack when
// moving the renderer through initialization and shutdown.
type AsciiTable<T> = Box<[[Option<T>; 128]]>;

/// Owns the font stack, rasterizer, and atlases for one surface.
pub struct GlyphCache {
    stack: FontStack,
    rasterizer: Rasterizer,
    atlas: AtlasSet,
    first_frame_pages: Option<usize>,
    /// Resolved `(face, glyph id)` for single-codepoint ASCII cells.
    ///
    /// Indexed by `[style][codepoint]`. Face selection and the cmap lookup are
    /// stable for a loaded stack, so the cell walk can skip the emoji/fallback
    /// checks and the charmap query on every full repaint.
    simple_ascii: AsciiTable<(FaceId, u16)>,
    /// Atlas region for the same ASCII cells at [`Self::ascii_region_px`].
    ///
    /// Saves the per-cell glyph-key hash during full repaints. Cleared when
    /// the shaping size changes or the atlas is reset.
    ascii_region: AsciiTable<SimpleGlyph>,
    ascii_region_px: f32,
    terminal_ligatures: bool,
    terminal_features: Vec<rustybuzz::Feature>,
    /// One reusable ASCII shape plan per face. Plans are costly to build and
    /// depend only on the face and the terminal features.
    ascii_plans: std::collections::HashMap<FaceId, rustybuzz::ShapePlan>,
    /// Recently shaped ASCII runs, keyed by their text. Terminal output often
    /// repeats whole words or lines; a hit skips face parsing and shaping.
    shaped_ascii: std::collections::HashMap<Box<str>, (Attributes, std::sync::Arc<[ShapedRun]>)>,
}

/// Maximum shaped ASCII runs retained per surface.
const SHAPED_ASCII_CACHE_LIMIT: usize = 2048;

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
            first_frame_pages: None,
            simple_ascii: vec![[None; 128]; 4].into_boxed_slice(),
            ascii_region: vec![[None; 128]; 4].into_boxed_slice(),
            ascii_region_px: 0.0,
            terminal_ligatures: false,
            terminal_features: Vec::new(),
            ascii_plans: std::collections::HashMap::new(),
            shaped_ascii: std::collections::HashMap::new(),
        }
    }

    /// Replace both caches: masks with different hinting share glyph keys.
    #[cfg(windows)]
    pub(crate) fn set_hinting(&mut self, hinting: bool) {
        self.rasterizer = Rasterizer::with_hinting(hinting);
        self.clear_glyphs();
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

    #[cfg(any(windows, target_os = "linux"))]
    pub(crate) fn cell_mask(
        &mut self,
        codepoint: u32,
        size: [u32; 2],
        thickness: u32,
        rasterize: impl FnOnce() -> super::RasterizedGlyph,
    ) -> Option<AtlasRegion> {
        self.atlas.cell_mask(codepoint, size, thickness, rasterize)
    }

    /// Shape text with per-cluster fallback.
    pub fn shape(&mut self, text: &str) -> Vec<ShapedRun> {
        self.stack.shape(text)
    }

    /// Shape styled text with per-cluster fallback.
    pub fn shape_style(&mut self, text: &str, style: impl Into<Attributes>) -> Vec<ShapedRun> {
        self.stack.shape_style(text, style)
    }

    pub(crate) fn set_terminal_shaping(&mut self, ligatures: bool, features: &[String]) {
        self.terminal_ligatures = ligatures;
        self.terminal_features = parse_terminal_features(features);
        self.ascii_plans.clear();
        self.shaped_ascii.clear();
    }

    pub(crate) const fn terminal_ligatures(&self) -> bool {
        self.terminal_ligatures
    }

    pub(crate) const fn has_terminal_features(&self) -> bool {
        !self.terminal_features.is_empty()
    }

    pub(crate) fn shape_terminal(&mut self, text: &str, style: Attributes) -> Vec<ShapedRun> {
        super::shape::shape_text(&mut self.stack, text, style, &self.terminal_features)
    }

    /// Shape a run of printable ASCII, reusing a previous result for the same
    /// text. Returns `None` when the chosen face does not cover every
    /// character, so the caller can use per-cluster fallback shaping instead.
    pub(crate) fn shape_ascii_cached(
        &mut self,
        text: &str,
        style: Attributes,
    ) -> Option<std::sync::Arc<[ShapedRun]>> {
        if let Some((cached_style, runs)) = self.shaped_ascii.get(text)
            && *cached_style == style
        {
            return Some(std::sync::Arc::clone(runs));
        }
        let run = self.shape_ascii_run(text, style)?;
        let runs: std::sync::Arc<[ShapedRun]> = std::sync::Arc::from([run]);
        if self.shaped_ascii.len() >= SHAPED_ASCII_CACHE_LIMIT {
            self.shaped_ascii.clear();
        }
        self.shaped_ascii
            .insert(text.into(), (style, std::sync::Arc::clone(&runs)));
        Some(runs)
    }

    /// Shape a run of printable ASCII with one face and a cached plan.
    ///
    /// Returns `None` when the chosen face does not cover every character, so
    /// the caller can use per-cluster fallback shaping instead.
    fn shape_ascii_run(&mut self, text: &str, style: Attributes) -> Option<ShapedRun> {
        if !self.stack.mapped.is_empty() && text.bytes().any(|b| self.stack.has_mapping(b.into())) {
            return None;
        }
        let face = self.stack.face_for_cluster_style(text.get(..1)?, style);
        let data = self.stack.face(face);
        let rb_face = data.shaping_face()?;
        // Reuse the parsed face for coverage; parsing it per character would
        // dominate a row repaint.
        if !text.chars().all(|ch| rb_face.glyph_index(ch).is_some()) {
            return None;
        }
        let plan = match self.ascii_plans.entry(face) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(super::shape::ascii_plan(&rb_face, &self.terminal_features))
            }
        };
        Some(super::shape::shape_ascii(
            self.stack.size_px(),
            face,
            &rb_face,
            plan,
            text,
        ))
    }

    /// Fast path for a single cell codepoint with no combining marks.
    ///
    /// Skips HarfBuzz and returns one cmap glyph on the resolved face. The
    /// advance is the grid cell width so the glyph stays column-aligned.
    pub fn shape_simple(&mut self, ch: char) -> Option<ShapedRun> {
        self.shape_simple_style(ch, false)
    }

    /// Like [`Self::shape_simple`], with terminal weight and slant.
    pub fn shape_simple_style(
        &mut self,
        ch: char,
        style: impl Into<Attributes>,
    ) -> Option<ShapedRun> {
        let (face, glyph_id) = self.simple_glyph(ch, style)?;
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
    pub fn simple_glyph(
        &mut self,
        ch: char,
        style: impl Into<Attributes>,
    ) -> Option<(FaceId, u16)> {
        if ch == '\0' || ch == ' ' {
            return None;
        }
        let style = style.into();
        let index = style.index();
        if ch.is_ascii()
            && let Some((face, glyph_id)) = self.simple_ascii[index][ch as usize]
        {
            return Some((face, glyph_id));
        }

        let mut tmp = [0u8; 4];
        let cluster = ch.encode_utf8(&mut tmp);
        let face = self.stack.face_for_cluster_style(cluster, style);
        let glyph_id = self.stack.glyph_id(face, ch)?;
        if ch.is_ascii() {
            self.simple_ascii[index][ch as usize] = Some((face, glyph_id));
        }
        Some((face, glyph_id))
    }

    /// Atlas region for one ASCII codepoint, cached at the current size.
    ///
    /// Returns `None` for non-ASCII characters or glyphs that need the normal
    /// fallback path.
    pub fn simple_glyph_region(
        &mut self,
        ch: char,
        style: impl Into<Attributes>,
    ) -> Option<SimpleGlyph> {
        if !ch.is_ascii() || ch == '\0' || ch == ' ' {
            return None;
        }
        let style = style.into();
        let index = style.index();
        if let Some(glyph) = self.ascii_region[index][ch as usize] {
            return Some(glyph);
        }
        let (face, glyph_id) = self.simple_glyph(ch, style)?;
        let region = self.glyph(face, glyph_id, style)?;
        let glyph = SimpleGlyph {
            kind: region.kind,
            page: region.page,
            uv: region.uv(),
            size: [region.width as f32, region.height as f32],
            left: region.left as f32,
            top: region.top as f32,
        };
        self.ascii_region[index][ch as usize] = Some(glyph);
        Some(glyph)
    }

    /// Get or rasterize a glyph and place it in the atlas.
    ///
    /// Only synthesize attributes the selected face lacks.
    pub fn glyph(
        &mut self,
        face: FaceId,
        glyph_id: u16,
        style: impl Into<Attributes>,
    ) -> Option<AtlasRegion> {
        self.glyph_at_size(face, glyph_id, style.into(), self.stack.size_px())
    }

    pub(crate) fn glyph_at_size(
        &mut self,
        face: FaceId,
        glyph_id: u16,
        style: Attributes,
        size_px: f32,
    ) -> Option<AtlasRegion> {
        let synthetic = self.stack.synthetic(face, style);
        let key = GlyphKey {
            face,
            glyph_id,
            size: PixelSize::from_px(size_px),
            bold: synthetic.bold,
            italic: synthetic.italic,
        };

        if let Some(region) = self.atlas.get(&key) {
            return Some(*region);
        }

        let face_data = self.stack.face(face);
        // The atlas already caches the pixels by this exact key.
        let raster = self.rasterizer.rasterize_uncached(face_data, key)?;
        self.atlas.insert(key, &raster)
    }

    /// Whether a glyph is already in the atlas.
    pub fn contains(&self, face: FaceId, glyph_id: u16, style: impl Into<Attributes>) -> bool {
        let synthetic = self.stack.synthetic(face, style.into());
        let key = GlyphKey {
            face,
            glyph_id,
            size: PixelSize::from_px(self.stack.size_px()),
            bold: synthetic.bold,
            italic: synthetic.italic,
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
            self.ascii_region.fill([None; 128]);
            self.ascii_region_px = size_px;
            self.shaped_ascii.clear();
        }
        self.stack.set_size(size_px)
    }

    fn atlas_pages(&self) -> usize {
        self.atlas.alpha().pages().len() + self.atlas.color().pages().len()
    }

    /// A large visible grid may itself need the entire soft budget. Don't
    /// rebuild it on every cursor blink if no more pages have been allocated.
    pub(crate) fn finish_atlas_frame(&mut self) {
        if self.first_frame_pages.is_none() {
            self.first_frame_pages = Some(self.atlas_pages());
        }
    }

    pub(crate) fn atlas_near_capacity(&self) -> bool {
        // Leave room for a frame's new glyphs in the 64-slot DX12 heap.
        let pages = self.atlas_pages();
        pages >= 48 && pages > self.first_frame_pages.unwrap_or_default()
    }

    /// Drop size-keyed glyphs and reset the CPU atlas.
    pub fn clear_glyphs(&mut self) {
        self.rasterizer.clear();
        self.atlas = AtlasSet::new();
        self.first_frame_pages = None;
        self.simple_ascii.fill([None; 128]);
        self.ascii_region.fill([None; 128]);
        self.ascii_region_px = 0.0;
        self.shaped_ascii.clear();
    }

    /// Change the font size, dropping every dependent cache entry.
    pub fn set_size(&mut self, size_px: f32) -> anyhow::Result<()> {
        self.stack.set_size(size_px)?;
        self.clear_glyphs();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::parse_terminal_features;
    use crate::font::{Attributes, FontStack, GlyphCache};

    #[test]
    fn style_survives_ascii_cache_ligatures_and_graphemes() {
        let mut cache = GlyphCache::new(FontStack::load(None, 20.).unwrap());
        let grid = *cache.metrics();
        for bold in [false, true] {
            let italic = Attributes { bold, italic: true };
            let normal = cache.simple_glyph_region('f', bold).unwrap();
            let slanted = cache.simple_glyph_region('f', italic).unwrap();
            assert_ne!(normal.uv, slanted.uv);
            assert_eq!(normal.uv, cache.simple_glyph_region('f', bold).unwrap().uv);
            let face = cache.simple_glyph('f', italic).unwrap().0;
            cache.shape_ascii_cached("fi", bold.into()).unwrap();
            assert_eq!(
                cache.shape_ascii_cached("fi", italic).unwrap()[0].face,
                face
            );
            assert_eq!(cache.shape_terminal("f\u{301}", italic)[0].face, face);
            let actual = cache.stack.face(face).attributes;
            let synthetic = cache.stack.synthetic(face, italic);
            assert_ne!(actual.italic, synthetic.italic);
            assert_eq!(actual.bold || synthetic.bold, bold);
            assert_eq!(*cache.metrics(), grid);
        }
    }

    #[test]
    fn synthetic_italic_slants_upright_ink_to_the_right() {
        use crate::font::{GlyphKey, PixelSize, Rasterizer};
        let stack = FontStack::load(None, 32.).unwrap();
        let key = GlyphKey {
            face: stack.primary(),
            glyph_id: stack.glyph_id(stack.primary(), 'I').unwrap(),
            size: PixelSize::from_px(32.),
            bold: false,
            italic: true,
        };
        let glyph = Rasterizer::new()
            .rasterize_uncached(stack.primary_face(), key)
            .unwrap();
        let center = |row: &[u8]| {
            let sum: f32 = row.iter().map(|&v| v as f32).sum();
            row.iter()
                .enumerate()
                .map(|(x, &v)| x as f32 * v as f32)
                .sum::<f32>()
                / sum
        };
        let rows: Vec<_> = glyph
            .data
            .chunks(glyph.stride())
            .map(center)
            .filter(|x| x.is_finite())
            .collect();
        assert!(rows[1] > rows[rows.len() - 2] + 1.);
    }

    #[test]
    #[cfg(any(windows, target_os = "linux"))]
    fn fixed_size_output_reclaims_cold_pages_but_keeps_the_visible_grid() {
        use crate::font::{FontStack, GlyphCache, GlyphContent, RasterizedGlyph};
        let mut cache = GlyphCache::new(FontStack::load(None, 16.).unwrap());
        let fill = |cache: &mut GlyphCache| {
            for id in 0..48 {
                cache
                    .cell_mask(id, [512, 512], 1, || RasterizedGlyph {
                        width: 512,
                        height: 512,
                        left: 0,
                        top: 0,
                        content: GlyphContent::Alpha,
                        data: vec![255; 512 * 512],
                    })
                    .unwrap();
            }
            cache.finish_atlas_frame();
        };
        cache.finish_atlas_frame();
        fill(&mut cache);
        assert!(cache.atlas_near_capacity());
        cache.clear_glyphs();
        assert_eq!(cache.atlas_pages(), 0);
        fill(&mut cache);
        assert!(!cache.atlas_near_capacity());
    }

    #[test]
    fn atlas_is_the_only_bitmap_cache() {
        let mut cache = super::GlyphCache::new(super::FontStack::load(None, 16.).unwrap());
        let (face, id) = cache.simple_glyph('M', false).unwrap();
        cache.glyph(face, id, false).unwrap();
        assert!(cache.contains(face, id, false));
        assert!(cache.rasterizer.is_empty());
        assert!(!cache.take_dirty().is_empty());
        cache.glyph(face, id, false).unwrap();
        assert!(cache.take_dirty().is_empty());
    }

    #[test]
    fn parses_comma_separated_feature_entries() {
        let entries = ["calt".to_owned(), "-liga, ss01=2, toolong".to_owned()];
        let features = parse_terminal_features(&entries);
        assert_eq!(features.len(), 3);
        assert_eq!(features[0].value, 1);
        assert_eq!(features[1].value, 0);
        assert_eq!(features[2].value, 2);
        assert!(parse_terminal_features(&["".to_owned()]).is_empty());
    }
}
