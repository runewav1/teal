//! Font discovery, shaping, rasterization, and glyph atlases.
//!
//! This layer is deliberately independent of the renderer backend. It takes
//! UTF-8 text, resolves a primary/fallback face for each grapheme cluster,
//! shapes it into glyphs with `rustybuzz`, and rasterizes glyphs with `swash`.
//! The resulting masks are packed into CPU atlases that a platform backend can
//! upload to a texture.

mod atlas;
mod cache;
mod metrics;
mod raster;
mod shape;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use fontdb::{Database, Family, Query, Source, Stretch, Style, Weight};

pub use atlas::{Atlas, AtlasKind, AtlasPage, AtlasRegion, AtlasSet, DirtyRegion, PAGE_SIZE};
pub use cache::{GlyphCache, SimpleGlyph};
pub use metrics::{FaceMetrics, Metrics};
pub use raster::{GlyphContent, GlyphKey, PixelSize, RasterizedGlyph, Rasterizer};
pub(crate) use shape::grapheme_ranges;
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

/// Families considered for characters the primary face does not cover.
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

#[derive(Clone, Copy)]
struct Fallback {
    id: fontdb::ID,
    emoji: bool,
}

#[derive(PartialEq, Eq, Hash)]
enum SourceKey {
    File(PathBuf),
    // The database retains the Arc for the lifetime of the cache.
    Binary(usize),
}

/// A primary face and a list of fallback candidates loaded on demand.
pub struct FontStack {
    db: Database,
    source_faces: HashMap<fontdb::ID, FaceId>,
    source_data: HashMap<SourceKey, Arc<[u8]>>,
    faces: Vec<FaceData>,
    primary: FaceId,
    /// Bold face for the primary family, when a real bold weight exists.
    /// Prefer this over synthetic embolden so SGR bold matches other terminals.
    bold: Option<FaceId>,
    fallbacks: Vec<Fallback>,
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
        Self::load_with_primary(size_px, |db| resolve_primary(db, family), family)
    }

    #[cfg(windows)]
    pub(crate) fn load_ui(family: Option<&str>, system_family: &str, size_px: f32) -> Result<Self> {
        Self::load_with_primary(
            size_px,
            |db| {
                [family, Some(system_family), Some("Segoe UI")]
                    .into_iter()
                    .flatten()
                    .find_map(|family| query_family(db, family))
                    .or_else(|| db.query(&query(&[Family::SansSerif])))
                    .context("no UI font is available")
            },
            None,
        )
    }

    fn load_with_primary(
        size_px: f32,
        resolve: impl FnOnce(&Database) -> Result<fontdb::ID>,
        family: Option<&str>,
    ) -> Result<Self> {
        let size_px = size_px.max(1.0);
        let mut db = Database::new();
        db.load_system_fonts();

        let primary_id = resolve(&db)?;
        let mut source_data = HashMap::new();
        let primary = FaceId(0);
        let primary_face = load_face(&db, &mut source_data, primary_id, primary, None)
            .context("failed to read the primary font face")?;
        let metrics = Metrics::from_face(&primary_face, size_px)
            .context("failed to compute metrics for the primary font face")?;
        let mut stack = Self {
            db,
            source_faces: HashMap::from([(primary_id, primary)]),
            source_data,
            faces: vec![primary_face],
            primary,
            bold: None,
            fallbacks: Vec::new(),
            size_px,
            metrics,
            coverage_cache: HashMap::new(),
        };

        // Prefer a real bold weight for the primary family (Cascadia Mono Bold,
        // Consolas Bold, …). Ghostty and Windows Terminal do the same; only
        // fall back to synthetic embolden when no bold face exists.
        if let Some(id) = resolve_bold(&stack.db, primary_id, family)
            && let Some(face) = stack.activate_face(id, None)
        {
            stack.bold = Some(face);
            // Keep the pre-existing order: bold can cover characters missing
            // from the regular face, but does not join the emoji priority list.
            stack.fallbacks.push(Fallback { id, emoji: false });
        }
        for family in FALLBACK_FAMILIES {
            if let Some(id) = query_family(&stack.db, family)
                && id != primary_id
                && !stack.fallbacks.iter().any(|fallback| fallback.id == id)
            {
                let emoji = is_emoji_family(face_family(&stack.db, id));
                stack.fallbacks.push(Fallback { id, emoji });
            }
        }

        // Always keep a generic monospace fallback available.
        if let Some(id) = stack.db.query(&query(&[Family::Monospace]))
            && id != primary_id
            && !stack.fallbacks.iter().any(|fallback| fallback.id == id)
        {
            stack.fallbacks.push(Fallback { id, emoji: false });
        }

        Ok(stack)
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

        let chosen = self
            .find_fallback(ch, emoji_pref)
            .or_else(|| self.load_system_fallback(ch))
            .unwrap_or(self.primary);
        self.coverage_cache.insert(key, chosen);
        chosen
    }

    fn find_fallback(&mut self, ch: char, emoji_pref: bool) -> Option<FaceId> {
        let primary_covers = self.has_glyph(self.primary, ch);
        if primary_covers && !emoji_pref {
            return Some(self.primary);
        }
        for index in 0..self.fallbacks.len() {
            let fallback = self.fallbacks[index];
            if fallback.emoji
                && let Some(face) = self.activate_face(fallback.id, Some(ch))
            {
                return Some(face);
            }
        }
        if primary_covers {
            return Some(self.primary);
        }
        for index in 0..self.fallbacks.len() {
            let fallback = self.fallbacks[index];
            if !fallback.emoji
                && let Some(face) = self.activate_face(fallback.id, Some(ch))
            {
                return Some(face);
            }
        }
        None
    }

    /// Search the full system font database for a face covering `ch`.
    ///
    /// This is a last resort after the curated fallback list. Results are
    /// cached by [`Self::face_for_char`], so a missing script pays the scan
    /// only once.
    fn load_system_fallback(&mut self, ch: char) -> Option<FaceId> {
        let mut candidates = Vec::new();
        let is_new = |id| {
            !self.source_faces.contains_key(&id)
                && !self.fallbacks.iter().any(|fallback| fallback.id == id)
        };
        for family in [
            Family::SansSerif,
            Family::Serif,
            Family::Monospace,
            Family::Cursive,
            Family::Fantasy,
        ] {
            if let Some(id) = self.db.query(&query(&[family]))
                && is_new(id)
            {
                candidates.push(id);
            }
        }

        for info in self.db.faces() {
            if info.style != Style::Normal || info.weight != Weight::NORMAL {
                continue;
            }
            if is_new(info.id) {
                candidates.push(info.id);
            }
        }

        for id in candidates {
            if let Some(face) = self.activate_face(id, Some(ch)) {
                let emoji = self.face(face).emoji;
                self.fallbacks.push(Fallback { id, emoji });
                return Some(face);
            }
        }

        None
    }

    fn activate_face(&mut self, id: fontdb::ID, required: Option<char>) -> Option<FaceId> {
        if let Some(&face) = self.source_faces.get(&id) {
            return required
                .is_none_or(|ch| self.has_glyph(face, ch))
                .then_some(face);
        }
        let face_id = FaceId(self.faces.len());
        let face = load_face(&self.db, &mut self.source_data, id, face_id, required)?;
        self.faces.push(face);
        self.source_faces.insert(id, face_id);
        Some(face_id)
    }

    /// Shape `text` into runs of glyphs with per-cluster fallback.
    pub fn shape(&mut self, text: &str) -> Vec<ShapedRun> {
        self.shape_style(text, false)
    }

    /// Shape complete graphemes with the same face preference as simple cells.
    pub fn shape_style(&mut self, text: &str, bold: bool) -> Vec<ShapedRun> {
        shape::shape_text(self, text, bold, &[])
    }

    #[cfg(any(windows, test))]
    pub(crate) fn shape_ui(&mut self, text: &str, bold: bool) -> Vec<(ShapedRun, bool)> {
        shape::shape_ui(self, text, bold)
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

fn load_face(
    db: &Database,
    sources: &mut HashMap<SourceKey, Arc<[u8]>>,
    id: fontdb::ID,
    face_id: FaceId,
    required: Option<char>,
) -> Option<FaceData> {
    let info = db.face(id)?;
    let covers =
        |data: &[u8]| required.is_none_or(|ch| face_glyph_id_bytes(data, info.index, ch).is_some());
    let key = match &info.source {
        Source::File(path) | Source::SharedFile(path, _) => SourceKey::File(path.clone()),
        Source::Binary(data) => SourceKey::Binary(Arc::as_ptr(data).cast::<()>() as usize),
    };
    let data = match sources.get(&key) {
        Some(data) => covers(data).then(|| Arc::clone(data))?,
        None => {
            // fontdb exposes a temporary view of the file. Copy it only when
            // selecting a face, and retain one owned snapshot per collection.
            let data = db.with_face_data(id, |data, _| covers(data).then(|| Arc::from(data)))??;
            sources.insert(key, Arc::clone(&data));
            data
        }
    };
    let family = face_family(db, id).to_owned();
    let emoji = is_emoji_family(&family);
    Some(FaceData {
        id: face_id,
        family,
        data,
        index: info.index,
        monospace: info.monospaced,
        emoji,
    })
}

fn face_family(db: &Database, id: fontdb::ID) -> &str {
    db.face(id)
        .and_then(|face| face.families.first())
        .map_or("", |(name, _)| name)
}

fn is_emoji_family(family: &str) -> bool {
    let family = family.to_ascii_lowercase();
    family.contains("emoji") || family.contains("symbola")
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
