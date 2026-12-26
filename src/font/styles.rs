//! Resolve physical faces and variable instances before synthesizing missing styles.
use super::{Database, FaceData, FaceId, Family, FontStack, Query, Style, Weight};
use crate::config::codepoint_map::FontCodepointMap;
use crate::config::font::{FontConfig, FontStyle, FontSyntheticStyle, FontVariation};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Attributes {
    pub bold: bool,
    pub italic: bool,
}

impl Attributes {
    pub(super) fn index(self) -> usize {
        usize::from(self.bold) + 2 * usize::from(self.italic)
    }
}

impl From<bool> for Attributes {
    fn from(bold: bool) -> Self {
        Self {
            bold,
            italic: false,
        }
    }
}

impl From<crate::terminal::style::Style> for Attributes {
    fn from(style: crate::terminal::style::Style) -> Self {
        Self {
            bold: style.bold(),
            italic: style.italic(),
        }
    }
}

/// Settings that require reloading the face stack, in regular, bold, italic,
/// bold-italic order. Size and shaping features can change independently.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct FaceOptions {
    pub(super) fallbacks: Vec<String>,
    families: [Vec<String>; 4],
    pub(super) names: [FontStyle; 4],
    pub(super) axes: [Vec<FontVariation>; 4],
    synthetic: FontSyntheticStyle,
    pub(super) maps: FontCodepointMap,
}

impl From<&FontConfig> for FaceOptions {
    fn from(f: &FontConfig) -> Self {
        Self {
            fallbacks: f.family.0.iter().skip(1).cloned().collect(),
            families: [
                vec![],
                f.family_bold.0.clone(),
                f.family_italic.0.clone(),
                f.family_bold_italic.0.clone(),
            ],
            names: [
                f.style.clone(),
                f.style_bold.clone(),
                f.style_italic.clone(),
                f.style_bold_italic.clone(),
            ],
            axes: [
                f.variation.clone(),
                f.variation_bold.clone(),
                f.variation_italic.clone(),
                f.variation_bold_italic.clone(),
            ],
            synthetic: f.synthetic_style,
            maps: f.codepoint_map.clone(),
        }
    }
}

impl FaceOptions {
    pub(super) fn enabled(&self, style: Attributes) -> Attributes {
        if self.names[style.index()] == FontStyle::Disabled {
            Attributes::default()
        } else {
            style
        }
    }
}

pub(super) fn query_face(
    db: &Database,
    family: &str,
    style: Attributes,
    name: &FontStyle,
) -> Option<fontdb::ID> {
    if let FontStyle::Name(name) = name {
        let normalize = |s: &str| s.replace([' ', '-'], "").to_lowercase();
        let wanted = normalize(&format!("{family}{name}"));
        if let Some(face) = db
            .faces()
            .find(|f| normalize(&f.post_script_name) == wanted)
        {
            return Some(face.id);
        }
    }
    db.query(&Query {
        weight: if style.bold {
            Weight::BOLD
        } else {
            Weight::NORMAL
        },
        style: if style.italic {
            Style::Italic
        } else {
            Style::Normal
        },
        ..super::query(&[Family::Name(family)])
    })
}

impl FontStack {
    pub(super) fn variant(&mut self, base: FaceId, style: Attributes) -> FaceId {
        if style == Attributes::default() {
            return base;
        }
        if let Some(&face) = self.variants.get(&(base, style)) {
            return face;
        }
        let i = style.index();
        let name = &self.options.names[i];
        let configured = self.options.families[i]
            .iter()
            .filter(|_| base == self.primary)
            .find_map(|family| query_face(&self.db, family, style, name));
        let id = configured.or_else(|| query_face(&self.db, &self.face(base).family, style, name));
        let mut face = id
            .and_then(|id| self.activate_face(id, None))
            .unwrap_or(base);
        let mut instance = self.face(face).clone();
        instance.apply_axes(style, &self.options.axes[i]);
        // Each instance needs a distinct shaping plan and atlas identity.
        if instance.variations != self.face(face).variations {
            face = FaceId(self.faces.len());
            instance.id = face;
            self.faces.push(instance);
        }
        self.variants.insert((base, style), face);
        face
    }

    pub(super) fn synthetic(&self, face: FaceId, style: Attributes) -> Attributes {
        let f = self.face(face);
        let allowed = match (style.bold, style.italic) {
            (true, true) => self.options.synthetic.bold_italic,
            (true, false) => self.options.synthetic.bold,
            (false, true) => self.options.synthetic.italic,
            _ => false,
        };
        if !allowed || f.emoji || self.options.enabled(style) != style {
            return Attributes::default();
        }
        Attributes {
            bold: style.bold && !f.attributes.bold,
            italic: style.italic && !f.attributes.italic,
        }
    }
}

impl FaceData {
    pub(super) fn shaping_face(&self) -> Option<rustybuzz::Face<'_>> {
        let mut face = rustybuzz::Face::from_slice(&self.data, self.index)?;
        face.set_variations(&self.variations);
        Some(face)
    }

    pub(super) fn apply_axes(&mut self, style: Attributes, settings: &[FontVariation]) {
        let font = self.swash_ref();
        let mut variations = Vec::new();
        let mut coords = Vec::new();
        let mut attributes = self.attributes;
        let has_ital = font
            .variations()
            .any(|a| a.tag() == u32::from_be_bytes(*b"ital"));
        for axis in font.variations() {
            let id = axis.tag().to_be_bytes();
            let automatic = match &id {
                b"wght" if style.bold => 700.,
                b"ital" if style.italic => 1.,
                b"slnt" if style.italic && !has_ital => -12.,
                _ => axis.default_value(),
            };
            let value = settings
                .iter()
                .rev()
                .find(|v| v.id == id && v.value.is_finite())
                .map_or(automatic, |v| v.value as f32)
                .clamp(axis.min_value(), axis.max_value());
            match &id {
                b"wght" => attributes.bold = value >= 600.,
                b"ital" | b"slnt" if value != 0. => attributes.italic = true,
                _ => {}
            }
            coords.push(axis.normalize(value));
            if value != axis.default_value() {
                variations.push(rustybuzz::Variation {
                    tag: rustybuzz::ttf_parser::Tag::from_bytes(&id),
                    value,
                });
            }
        }
        self.attributes = attributes;
        self.coords = coords;
        self.variations = variations;
    }
}
