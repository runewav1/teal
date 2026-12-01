//! Font discovery, shaping, rasterization, and glyph atlases.
//!
//! This layer is deliberately independent of the renderer backend. It takes
//! UTF-8 text, resolves a primary/fallback face for each grapheme cluster,
//! shapes it into glyphs with `rustybuzz`, and rasterizes glyphs with `swash`.
//! The resulting masks are packed into CPU atlases that a platform backend can
//! upload to a texture.
//!
//! The public types follow the shape of Ghostty's font layer where it matters
//! for the terminal (cell metrics, per-cluster fallback, face identity), but
//! discovery and rasterization are implemented with Rust font crates rather
//! than ported FreeType/CoreText code.

mod atlas;
mod cache;
mod metrics;
mod raster;
mod shape;

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::{Context, Result};
use fontdb::{Database, Family, Query, Stretch, Style, Weight};

pub use atlas::{Atlas, AtlasKind, AtlasPage, AtlasRegion, AtlasSet, DirtyRegion, PAGE_SIZE};
pub use cache::{GlyphCache, SimpleGlyph};
pub use metrics::{FaceMetrics, Metrics};
pub use raster::{GlyphContent, GlyphKey, PixelSize, RasterizedGlyph, Rasterizer};
pub use shape::{ShapedGlyph, ShapedRun};

/// Families tried in order when the user has not configured a font.
const DEFAULT_PRIMARY_FAMILIES: &[&str] = &[
    "Cascadia Mono",
    "Cascadia Code",
    "Consolas",
    "Courier New",
    "JetBrains Mono",
    "Fira Code",
    "Source Code Pro",
    "Hack",
    "DejaVu Sans Mono",
    "Liberation Mono",
    "Noto Sans Mono",
    "SF Mono",
    "Menlo",
    "Monaco",
    "Ubuntu Mono",
];

/// Families loaded for characters the primary face does not cover.
const FALLBACK_FAMILIES: &[&str] = &[
    "Segoe UI Emoji",
    "Segoe UI Symbol",
    "Noto Color Emoji",
    "Noto Emoji",
    "Apple Color Emoji",
    "Symbola",
    "Segoe UI",
    "Tahoma",
    "Arial",
    "Arial Unicode MS",
    "DejaVu Sans",
    "Noto Sans",
    "Microsoft YaHei UI",
    "Microsoft YaHei",
    "SimSun",
    "SimHei",
    "MS Gothic",
    "Yu Gothic",
    "Meiryo",
    "Malgun Gothic",
    "PingFang SC",
    "PingFang TC",
    "Hiragino Sans",
    "Apple SD Gothic Neo",
    "Noto Sans CJK SC",
    "Noto Sans CJK JP",
    "Noto Sans CJK KR",
    "Nirmala UI",
    "Leelawadee UI",
    "Noto Sans Thai",
    "Noto Sans Arabic",
    "Noto Sans Devanagari",
    "Noto Sans Hebrew",
];

/// Stable identity of a face within a [`FontStack`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FaceId(pub usize);

/// One loaded face and its backing data.
pub struct FaceData {
    /// Identity inside the owning stack.
    pub id: FaceId,

    /// Family name as reported by `fontdb`.
    pub family: String,

    /// The complete font file.
    pub data: Arc<[u8]>,

    /// Face index within a font collection.
    pub index: u32,

    /// Whether the face is monospaced.
    pub monospace: bool,

    /// Whether this face is a color emoji/symbol face.
    pub emoji: bool,
}

/// A loaded primary face plus its fallback faces.
pub struct FontStack {
    db: Database,
    source_ids: Vec<fontdb::ID>,
    faces: Vec<FaceData>,
    primary: FaceId,
    /// Bold face for the primary family, when a real bold weight exists.
    /// Prefer this over synthetic embolden so SGR bold matches other terminals.
    bold: Option<FaceId>,
    emoji_faces: Vec<FaceId>,
    size_px: f32,
    metrics: Metrics,
    coverage_cache: HashMap<(u32, bool), FaceId>,
}

impl FontStack {
    /// Load system fonts and choose a primary face.
    ///
    /// `family` overrides the default monospace search. `size_px` is the
    /// requested pixel size; metrics are computed from it immediately.
    pub fn load(family: Option<&str>, size_px: f32) -> Result<Self> {
        let size_px = size_px.max(1.0);
        let mut db = Database::new();
        db.load_system_fonts();

        let primary_id = resolve_primary(&db, family)?;
        let mut faces = Vec::new();
        let mut source_ids = Vec::new();
        let primary = push_face(&db, primary_id, &mut faces)?;
        source_ids.push(primary_id);

        // Prefer a real bold weight for the primary family (Cascadia Mono Bold,
        // Consolas Bold, …). Ghostty and Windows Terminal do the same; only
        // fall back to synthetic embolden when no bold face exists.
        let bold = resolve_bold(&db, primary_id, family).and_then(|id| {
            if source_ids.contains(&id) {
                return None;
            }
            let face = push_face(&db, id, &mut faces).ok()?;
            source_ids.push(id);
            Some(face)
        });

        let mut emoji_faces = Vec::new();
        for family in FALLBACK_FAMILIES {
            let Some(id) = query_family(&db, family) else {
                continue;
            };
            if source_ids.contains(&id) {
                continue;
            }
            let Ok(face) = push_face(&db, id, &mut faces) else {
                continue;
            };
            source_ids.push(id);
            if faces[face.0].emoji {
                emoji_faces.push(face);
            }
        }

        // Always keep a generic monospace fallback available.
        if let Some(id) = db.query(&query(&[Family::Monospace]))
            && !source_ids.contains(&id)
            && push_face(&db, id, &mut faces).is_ok()
        {
            source_ids.push(id);
        }

        let metrics = Metrics::from_face(&faces[primary.0], size_px)
            .context("failed to compute metrics for the primary font face")?;

        Ok(Self {
            db,
            source_ids,
            faces,
            primary,
            bold,
            emoji_faces,
            size_px,
            metrics,
            coverage_cache: HashMap::new(),
        })
    }

    /// All loaded faces, primary first.
    pub fn faces(&self) -> &[FaceData] {
        &self.faces
    }

    /// The primary face.
    pub const fn primary(&self) -> FaceId {
        self.primary
    }

    /// The primary face data.
    pub fn primary_face(&self) -> &FaceData {
        &self.faces[self.primary.0]
    }

    /// The primary family's bold face, if one was loaded.
    pub const fn bold_face(&self) -> Option<FaceId> {
        self.bold
    }

    /// Whether `id` is the loaded primary bold face (not a synthetic bold).
    pub fn is_bold_face(&self, id: FaceId) -> bool {
        self.bold == Some(id)
    }

    /// A face by identity.
    pub fn face(&self, id: FaceId) -> &FaceData {
        &self.faces[id.0]
    }

    /// The current requested pixel size.
    pub const fn size_px(&self) -> f32 {
        self.size_px
    }

    /// Cell, underline, and cursor metrics for the primary face.
    pub const fn metrics(&self) -> &Metrics {
        &self.metrics
    }

    /// Metrics for another size without changing shaping state.
    pub fn metrics_at(&self, size_px: f32) -> Result<Metrics> {
        if self.size_px == size_px {
            return Ok(self.metrics);
        }
        Metrics::from_face(self.primary_face(), size_px.max(1.0))
            .context("failed to recompute metrics for the primary font face")
    }

    /// Change the requested pixel size and recompute the primary metrics.
    pub fn set_size(&mut self, size_px: f32) -> Result<()> {
        let size_px = size_px.max(1.0);
        if size_px == self.size_px {
            return Ok(());
        }
        let metrics = self.metrics_at(size_px)?;
        self.size_px = size_px;
        self.metrics = metrics;
        // Glyph coverage and fallback choice depend on faces, not their size.
        Ok(())
    }

    /// Whether a face has a glyph for `ch`.
    pub fn has_glyph(&self, face: FaceId, ch: char) -> bool {
        face_has_glyph(&self.faces[face.0], ch)
    }

    /// Look up the cmap glyph id for `ch` in `face`, if any.
    pub fn glyph_id(&self, face: FaceId, ch: char) -> Option<u16> {
        face_glyph_id(&self.faces[face.0], ch)
    }

    /// Resolve the face used for one grapheme cluster.
    ///
    /// Emoji clusters try the color emoji faces first so that a monochrome
    /// symbol in the primary face does not win over the color presentation.
    pub fn face_for_cluster(&mut self, cluster: &str) -> FaceId {
        self.face_for_cluster_style(cluster, false)
    }

    /// Resolve the face for a cluster, preferring the bold face when `bold`.
    pub fn face_for_cluster_style(&mut self, cluster: &str, bold: bool) -> FaceId {
        let Some(ch) = cluster.chars().next() else {
            return if bold {
                self.bold.unwrap_or(self.primary)
            } else {
                self.primary
            };
        };

        let emoji_pref = cluster.chars().any(|c| {
            let cp = c as u32;
            cp == 0xFE0F
                || cp == 0x200D
                || crate::terminal::unicode::is_emoji_presentation(cp)
                || crate::terminal::unicode::is_emoji_modifier(cp)
        });

        if bold
            && !emoji_pref
            && let Some(bold_face) = self.bold
            && self.has_glyph(bold_face, ch)
        {
            return bold_face;
        }

        self.face_for_char(ch, emoji_pref)
    }

    fn face_for_char(&mut self, ch: char, emoji_pref: bool) -> FaceId {
        let key = (ch as u32, emoji_pref);
        if let Some(&face) = self.coverage_cache.get(&key) {
            return face;
        }

        let mut candidates = Vec::with_capacity(self.faces.len());
        if emoji_pref {
            candidates.extend_from_slice(&self.emoji_faces);
        }
        candidates.push(self.primary);
        if !emoji_pref {
            candidates.extend_from_slice(&self.emoji_faces);
        }
        for index in 0..self.faces.len() {
            let id = FaceId(index);
            if !candidates.contains(&id) {
                candidates.push(id);
            }
        }

        let chosen = candidates
            .into_iter()
            .find(|&face| self.has_glyph(face, ch))
            .or_else(|| self.load_system_fallback(ch))
            .unwrap_or(self.primary);
        self.coverage_cache.insert(key, chosen);
        chosen
    }

    /// Search the full system font database for a face covering `ch`.
    ///
    /// This is a last resort after the curated fallback list. Results are
    /// cached by [`Self::face_for_char`], so a missing script pays the scan
    /// only once.
    fn load_system_fallback(&mut self, ch: char) -> Option<FaceId> {
        let mut candidates = Vec::new();
        for family in [
            Family::SansSerif,
            Family::Serif,
            Family::Monospace,
            Family::Cursive,
            Family::Fantasy,
        ] {
            if let Some(id) = self.db.query(&query(&[family]))
                && !self.source_ids.contains(&id)
            {
                candidates.push(id);
            }
        }

        for info in self.db.faces() {
            if info.style != Style::Normal || info.weight != Weight::NORMAL {
                continue;
            }
            if !self.source_ids.contains(&info.id) {
                candidates.push(info.id);
            }
        }

        for id in candidates {
            let covers = self
                .db
                .with_face_data(id, |data, index| {
                    face_glyph_id_bytes(data, index, ch).is_some()
                })
                .unwrap_or(false);
            if covers && let Ok(face) = self.push_source_face(id) {
                return Some(face);
            }
        }

        None
    }

    fn push_source_face(&mut self, id: fontdb::ID) -> Result<FaceId> {
        let face = push_face(&self.db, id, &mut self.faces)?;
        self.source_ids.push(id);
        if self.faces[face.0].emoji {
            self.emoji_faces.push(face);
        }
        Ok(face)
    }

    /// Shape `text` into runs of glyphs with per-cluster fallback.
    pub fn shape(&mut self, text: &str) -> Vec<ShapedRun> {
        self.shape_style(text, false)
    }

    /// Shape complete graphemes with the same face preference as simple cells.
    pub fn shape_style(&mut self, text: &str, bold: bool) -> Vec<ShapedRun> {
        shape::shape_text(self, text, bold)
    }
}

fn resolve_primary(db: &Database, family: Option<&str>) -> Result<fontdb::ID> {
    let mut candidates = Vec::new();
    if let Some(family) = family {
        candidates.push(family);
    }
    candidates.extend_from_slice(DEFAULT_PRIMARY_FAMILIES);

    for family in candidates {
        if let Some(id) = query_family(db, family) {
            return Ok(id);
        }
    }

    db.query(&query(&[Family::Monospace]))
        .context("no monospace font is available")
}

/// Find a bold weight for the same family as the primary face.
fn resolve_bold(db: &Database, primary: fontdb::ID, family: Option<&str>) -> Option<fontdb::ID> {
    let family_name = family.map(str::to_owned).or_else(|| {
        db.face(primary)?
            .families
            .first()
            .map(|(name, _)| name.clone())
    })?;
    let bold = db.query(&Query {
        families: &[Family::Name(family_name.as_str())],
        weight: Weight::BOLD,
        stretch: Stretch::Normal,
        style: Style::Normal,
    })?;
    if bold == primary {
        return None;
    }
    Some(bold)
}

fn query_family(db: &Database, family: &str) -> Option<fontdb::ID> {
    db.query(&query(&[Family::Name(family)]))
}

const fn query<'a>(families: &'a [Family<'a>]) -> Query<'a> {
    Query {
        families,
        weight: Weight::NORMAL,
        stretch: Stretch::Normal,
        style: Style::Normal,
    }
}

fn push_face(db: &Database, id: fontdb::ID, faces: &mut Vec<FaceData>) -> Result<FaceId> {
    let info = db
        .face(id)
        .context("font database returned an unknown face id")?;
    let (data, index) = db
        .with_face_data(id, |data, index| (data.to_vec(), index))
        .context("failed to read font face data")?;
    let family = info
        .families
        .first()
        .map(|(name, _)| name.clone())
        .unwrap_or_default();
    let face_id = FaceId(faces.len());
    let emoji = family.to_ascii_lowercase().contains("emoji")
        || family.to_ascii_lowercase().contains("symbola");
    faces.push(FaceData {
        id: face_id,
        family,
        data: Arc::from(data),
        index,
        monospace: info.monospaced,
        emoji,
    });
    Ok(face_id)
}

fn face_has_glyph(face: &FaceData, ch: char) -> bool {
    face_glyph_id(face, ch).is_some()
}

fn face_glyph_id(face: &FaceData, ch: char) -> Option<u16> {
    face_glyph_id_bytes(&face.data, face.index, ch)
}

fn face_glyph_id_bytes(data: &[u8], index: u32, ch: char) -> Option<u16> {
    rustybuzz::ttf_parser::Face::parse(data, index)
        .ok()
        .and_then(|font| font.glyph_index(ch))
        .map(|gid| gid.0)
}
