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
mod styles;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use fontdb::{Database, Family, Query, Source, Stretch, Style, Weight};

pub use atlas::{Atlas, AtlasKind, AtlasPage, AtlasRegion, AtlasSet, DirtyRegion, PAGE_SIZE};
pub use cache::{GlyphCache, SimpleGlyph};
pub use metrics::{FaceMetrics, Metrics};
pub use raster::{GlyphContent, GlyphKey, PixelSize, RasterizedGlyph, Rasterizer};
pub use shape::{ShapedGlyph, ShapedRun};
pub use styles::{Attributes, FaceOptions};

/// Families tried in order when the user has not configured a font.
///
/// The `* Nerd Font Mono` entries are the family names `fontdb` reports for
/// the Nerd Font patched builds that are common on Linux; without them an
/// exact-name query for e.g. "Fira Code" misses an installed
/// "FiraCode Nerd Font Mono" and resolution falls through to a ligature-less
/// generic monospace.
const DEFAULT_PRIMARY_FAMILIES: &[&str] = &[
    "Cascadia Mono",
    "CaskaydiaMono Nerd Font Mono",
    "Cascadia Code",
    "CaskaydiaCove Nerd Font Mono",
    "Consolas",
    "Courier New",
    "JetBrains Mono",
    "JetBrainsMono Nerd Font Mono",
    "Fira Code",
    "FiraCode Nerd Font Mono",
    "Source Code Pro",
    "Hack",
    "Hack Nerd Font Mono",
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
#[derive(Clone)]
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

    attributes: Attributes,
    variations: Vec<rustybuzz::Variation>,
    coords: Vec<swash::NormalizedCoord>,
    swash_offset: u32,
    swash_key: swash::CacheKey,
}

impl FaceData {
    /// Retain Swash's cache identity across transient borrows of this face.
    fn swash_ref(&self) -> swash::FontRef<'_> {
        swash::FontRef {
            data: &self.data,
            offset: self.swash_offset,
            key: self.swash_key,
        }
    }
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
    options: FaceOptions,
    variants: HashMap<(FaceId, Attributes), FaceId>,
    instances: HashMap<(FaceId, Attributes), FaceId>,
    styled_families: [Vec<fontdb::ID>; 4],
    mapped: Vec<(std::ops::RangeInclusive<u32>, fontdb::ID)>,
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
        Self::load_with_ligatures(family, size_px, false)
    }

    /// Load system fonts and choose a primary face for the given ligature
    /// setting.
    ///
    /// Resolution is exactly [`Self::load`]'s: the configured family always
    /// wins, even when it has no programming ligatures or is not monospace;
    /// choosing a different font is the user's decision, not the loader's.
    /// The only difference is validation: when `ligatures` is enabled and
    /// the resolved primary face cannot form any ligature (probed by
    /// shaping; see [`face_has_ligatures`]), a one-line `teal:` diagnostic
    /// is printed so the mismatch is visible instead of ligatures silently
    /// not appearing. When `ligatures` is off, nothing is printed: a font
    /// without ligatures is unremarkable if they were never requested.
    pub fn load_with_ligatures(
        family: Option<&str>,
        size_px: f32,
        ligatures: bool,
    ) -> Result<Self> {
        Self::load_configured(family, size_px, ligatures, &FaceOptions::default())
    }

    pub(crate) fn load_configured(
        family: Option<&str>,
        size_px: f32,
        ligatures: bool,
        options: &FaceOptions,
    ) -> Result<Self> {
        let size_px = size_px.max(1.0);
        let mut db = Database::new();
        db.load_system_fonts();

        let primary_id = family
            .into_iter()
            .chain(options.fallbacks.iter().map(String::as_str))
            .find_map(|name| {
                styles::query_face(&db, name, Attributes::default(), &options.names[0])
            })
            .map_or_else(|| resolve_primary(&db, None), Ok)?;
        let mut source_data = HashMap::new();
        let primary = FaceId(0);
        let mut primary_face = load_face(&db, &mut source_data, primary_id, primary, None)
            .context("failed to read the primary font face")?;
        primary_face.apply_axes(Attributes::default(), &options.axes[0]);
        let metrics = Metrics::from_face(&primary_face, size_px)
            .context("failed to compute metrics for the primary font face")?
            .adjusted(options.cell_width, options.cell_height);
        let mut stack = Self {
            options: options.clone(),
            variants: HashMap::new(),
            instances: HashMap::new(),
            styled_families: std::array::from_fn(|i| {
                let style = Attributes {
                    bold: i & 1 != 0,
                    italic: i & 2 != 0,
                };
                options.families[i]
                    .iter()
                    .filter_map(|name| styles::query_face(&db, name, style, &options.names[i]))
                    .collect()
            }),
            mapped: options
                .maps
                .entries
                .iter()
                .filter_map(|entry| {
                    Some((
                        entry.range.start..=entry.range.end,
                        query_family(&db, &entry.family)?,
                    ))
                })
                .collect(),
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

        for family in options
            .fallbacks
            .iter()
            .map(String::as_str)
            .chain(FALLBACK_FAMILIES.iter().copied())
        {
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

        let face = stack.face_for_cluster_style("M", true);
        if stack.is_bold_face(face) {
            stack.bold = Some(face);
        }
        if ligatures {
            stack.warn_if_missing_ligatures();
        }
        Ok(stack)
    }

    /// Print a one-line diagnostic when the primary face has no programming
    /// ligatures for the shaper to reach.
    ///
    /// Callers only invoke this when ligatures are actually enabled; it
    /// never changes the chosen face.
    pub(crate) fn warn_if_missing_ligatures(&self) {
        let primary = self.primary_face();
        if face_has_ligatures(&primary.data, primary.index) {
            return;
        }
        warn!("primary font does not support ligatures");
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
        self.face(id).attributes.bold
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
            .map(|metrics| metrics.adjusted(self.options.cell_width, self.options.cell_height))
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

    /// Resolve a styled face without changing the regular grid metrics.
    pub fn face_for_cluster_style(
        &mut self,
        cluster: &str,
        style: impl Into<Attributes>,
    ) -> FaceId {
        let style = self.options.enabled(style.into());
        let Some(ch) = cluster.chars().next() else {
            return self.variant(self.primary, style);
        };

        let emoji_pref = !cluster.contains('\u{fe0e}')
            && cluster.chars().any(|c| {
                let cp = c as u32;
                cp == 0xFE0F
                    || crate::terminal::unicode::is_emoji_presentation(cp)
                    || crate::terminal::unicode::is_emoji_modifier(cp)
            });

        let base = self.face_for_char(ch, emoji_pref);
        if !emoji_pref && !self.has_mapping(ch as u32) {
            let i = style.index();
            for n in 0..self.styled_families[i].len() {
                let id = self.styled_families[i][n];
                if let Some(source) = self.activate_face(id, Some(ch))
                    && self.face(source).covers_marks(cluster)
                {
                    return self.instance(source, style);
                }
            }
        }
        let mut selected = base;
        // A base glyph alone isn't enough when a different font covers the
        // whole grapheme. Keep the base as a last resort for composition.
        if !self.face(base).covers_marks(cluster) {
            for n in 0..self.fallbacks.len() {
                let fallback = self.fallbacks[n];
                if let Some(face) = self.activate_face(fallback.id, Some(ch))
                    && self.face(face).covers_marks(cluster)
                {
                    selected = face;
                    break;
                }
            }
        }
        if self.face(selected).emoji || style == Attributes::default() {
            return selected;
        }
        let face = self.variant(selected, style);
        if face != selected && self.has_glyph(face, ch) && self.face(face).covers_marks(cluster) {
            return face;
        }
        selected
    }

    pub(crate) fn has_mapping(&self, cp: u32) -> bool {
        self.mapped.iter().any(|(range, _)| range.contains(&cp))
    }

    fn face_for_char(&mut self, ch: char, emoji_pref: bool) -> FaceId {
        let key = (ch as u32, emoji_pref);
        if let Some(&face) = self.coverage_cache.get(&key) {
            return face;
        }

        let mapped = self
            .mapped
            .iter()
            .rev()
            .find(|(range, _)| range.contains(&(ch as u32)))
            .map(|(_, id)| *id);
        let chosen = mapped
            .and_then(|id| self.activate_face(id, Some(ch)))
            .or_else(|| self.find_fallback(ch, emoji_pref))
            .or_else(|| self.load_system_fallback(ch))
            .unwrap_or(self.primary);
        // Input can span the entire Unicode range, even for missing glyphs
        // that never allocate atlas space. Bound these lookups independently.
        if self.coverage_cache.len() >= 65_536 {
            self.coverage_cache.clear();
        }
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
            if fallback.emoji == emoji_pref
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
            if fallback.emoji != emoji_pref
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
    pub fn shape_style(&mut self, text: &str, style: impl Into<Attributes>) -> Vec<ShapedRun> {
        shape::shape_text(self, text, style.into(), &[])
    }
}

fn resolve_primary(db: &Database, family: Option<&str>) -> Result<fontdb::ID> {
    // An explicitly configured family always wins when it exists, whatever
    // its ligature support or monospace flag: those are user choices, and
    // other terminals likewise honor an explicit proportional/ligature-less
    // font (deriving cell metrics from it) rather than substituting another
    // family. The monospace query below is only the last resort when no
    // configured or default family matched at all.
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

/// Whether the face `id` in `db` substitutes any probe sequence with glyphs
/// other than the cmap glyphs -- i.e. whether it has programming ligatures
/// a terminal shaper can reach with default features (`calt`/`liga`).
#[cfg(test)]
fn db_face_has_ligatures(db: &Database, id: fontdb::ID) -> bool {
    let Some(info) = db.face(id) else {
        return false;
    };
    let index = info.index;
    db.with_face_data(id, |data, _| face_has_ligatures(data, index))
        .unwrap_or(false)
}

fn face_has_ligatures(data: &[u8], index: u32) -> bool {
    let Some(face) = rustybuzz::Face::from_slice(data, index) else {
        return false;
    };
    for probe in ["->", "==", "!=", "=>"] {
        let mut cmap = Vec::with_capacity(probe.len());
        let mut covered = true;
        for ch in probe.chars() {
            match face.glyph_index(ch) {
                Some(glyph) => cmap.push(u32::from(glyph.0)),
                None => {
                    covered = false;
                    break;
                }
            }
        }
        if !covered {
            continue;
        }
        let mut buffer = rustybuzz::UnicodeBuffer::new();
        buffer.push_str(probe);
        buffer.guess_segment_properties();
        let shaped = rustybuzz::shape(&face, &[], buffer);
        let infos = shaped.glyph_infos();
        if infos.len() != cmap.len()
            || infos
                .iter()
                .map(|info| info.glyph_id)
                .ne(cmap.iter().copied())
        {
            return true;
        }
    }
    false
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
    let font = swash::FontRef::from_index(&data, info.index as usize)?;
    let (swash_offset, swash_key) = (font.offset, font.key);
    let family = face_family(db, id).to_owned();
    let emoji = is_emoji_family(&family);
    Some(FaceData {
        id: face_id,
        family,
        data,
        index: info.index,
        monospace: info.monospaced,
        emoji,
        attributes: Attributes {
            bold: info.weight >= Weight::SEMIBOLD,
            italic: info.style != Style::Normal,
        },
        variations: Vec::new(),
        coords: Vec::new(),
        swash_offset,
        swash_key,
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

impl FaceData {
    fn covers_marks(&self, cluster: &str) -> bool {
        let mut marks = cluster.chars().skip(1).filter(|&ch| {
            !matches!(ch as u32,
            0x200c | 0x200d | 0xfe00..=0xfe0f | 0xe0020..=0xe007f | 0xe0100..=0xe01ef)
        });
        if let Some(first) = marks.next() {
            let map = self.swash_ref().charmap();
            return map.map(first) != 0 && marks.all(|ch| map.map(ch) != 0);
        }
        true
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    /// A system-font database, mirroring [`FontStack::load_with_ligatures`].
    fn system_db() -> Database {
        let mut db = Database::new();
        db.load_system_fonts();
        db
    }

    #[test]
    fn configured_ligature_less_family_is_respected_and_detected() {
        let db = system_db();
        let mono = query_family(&db, "CaskaydiaMono Nerd Font Mono");
        let cove = query_family(&db, "CaskaydiaCove Nerd Font Mono");
        let (Some(mono_id), Some(cove_id)) = (mono, cove) else {
            // The probe premise needs both Nerd Font variants installed.
            return;
        };
        // The premise of the original bug report: the Mono build really is
        // the ligature-less sibling, and the Cove build really ligates.
        assert!(!db_face_has_ligatures(&db, mono_id));
        assert!(db_face_has_ligatures(&db, cove_id));

        // Validation is diagnostic only: enabling ligatures must not
        // substitute another family for the configured one. Choosing the
        // Cove build is the user's configuration decision.
        let stack =
            FontStack::load_with_ligatures(Some("CaskaydiaMono Nerd Font Mono"), 16.0, true)
                .unwrap();
        assert!(
            stack
                .primary_face()
                .family
                .eq_ignore_ascii_case("CaskaydiaMono Nerd Font Mono"),
            "the configured family must be respected, got {:?}",
            stack.primary_face().family,
        );
        if let Some(bold) = stack.bold_face() {
            assert!(
                stack.face(bold).family.contains("Mono"),
                "bold must come from the configured family, got {:?}",
                stack.face(bold).family,
            );
        }
    }

    #[test]
    fn ligature_setting_does_not_change_resolution() {
        let plain = FontStack::load(None, 16.0).unwrap();
        let ligated = FontStack::load_with_ligatures(None, 16.0, true).unwrap();
        assert_eq!(
            plain.primary_face().family,
            ligated.primary_face().family,
            "enabling ligatures must not change which font resolves",
        );
    }
}
