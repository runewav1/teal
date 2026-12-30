//! Resolve physical faces and variable instances before synthesizing missing styles.
use super::{Database, FaceData, FaceId, Family, FontStack, Query, Style, Weight};
use crate::config::codepoint_map::FontCodepointMap;
use crate::config::font::{
    FontConfig, FontStyle, FontSyntheticStyle, FontVariation, MetricModifier,
};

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
    pub(super) families: [Vec<String>; 4],
    pub(super) names: [FontStyle; 4],
    pub(super) axes: [Vec<FontVariation>; 4],
    synthetic: FontSyntheticStyle,
    pub(super) maps: FontCodepointMap,
    pub(super) cell_width: Option<MetricModifier>,
    pub(super) cell_height: Option<MetricModifier>,
}

impl From<&FontConfig> for FaceOptions {
    fn from(f: &FontConfig) -> Self {
        Self {
            fallbacks: f.family.iter().skip(1).cloned().collect(),
            families: [
                vec![],
                f.family_bold.clone(),
                f.family_italic.clone(),
                f.family_bold_italic.clone(),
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
            cell_width: f.adjust_cell_width,
            cell_height: f.adjust_cell_height,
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
        let subfamily = normalize(name);
        if let Some(face) = db.faces().find(|f| {
            if !f
                .families
                .iter()
                .any(|(n, _)| n.eq_ignore_ascii_case(family))
            {
                return false;
            }
            normalize(&f.post_script_name) == wanted
                || db
                    .with_face_data(f.id, |bytes, index| {
                        use swash::StringId::{SubFamily, TypographicSubFamily};
                        swash::FontRef::from_index(bytes, index as usize).is_some_and(|font| {
                            font.localized_strings().any(|s| {
                                matches!(s.id(), SubFamily | TypographicSubFamily)
                                    && normalize(&s.to_string()) == subfamily
                            })
                        })
                    })
                    .unwrap_or(false)
        }) {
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
        let id = query_face(&self.db, &self.face(base).family, style, name);
        let source = id
            .and_then(|id| self.activate_face(id, None))
            .unwrap_or(base);
        let face = self.instance(source, style);
        self.variants.insert((base, style), face);
        face
    }

    pub(super) fn instance(&mut self, source: FaceId, style: Attributes) -> FaceId {
        if let Some(&face) = self.instances.get(&(source, style)) {
            return face;
        }
        let mut face = source;
        let mut instance = self.face(face).clone();
        instance.apply_axes(style, &self.options.axes[style.index()]);
        // Each instance needs a distinct shaping plan and atlas identity.
        if instance.variations != self.face(face).variations {
            face = FaceId(self.faces.len());
            instance.id = face;
            self.faces.push(instance);
        }
        self.instances.insert((source, style), face);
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
        // An explicit lighter weight or upright axis is intentional. Don't
        // undo it with a second, synthetic transformation during rasterization.
        let overridden = |tag: &[u8; 4]| {
            self.options.axes[style.index()].iter().any(|setting| {
                setting.id == *tag
                    && setting.value.is_finite()
                    && f.swash_ref()
                        .variations()
                        .any(|a| a.tag() == u32::from_be_bytes(*tag))
            })
        };
        Attributes {
            bold: style.bold && !f.attributes.bold && !overridden(b"wght"),
            italic: style.italic
                && !f.attributes.italic
                && !overridden(b"ital")
                && !overridden(b"slnt"),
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
            let explicit = settings
                .iter()
                .rev()
                .find(|v| v.id == id && v.value.is_finite());
            let value = explicit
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

#[cfg(test)]
mod tests {
    use super::*;

    const ITALIC: Attributes = Attributes {
        bold: false,
        italic: true,
    };

    #[test]
    fn cell_adjustments_follow_the_configured_stack_across_sizes() {
        let mut config = crate::config::Config::default();
        let defaults = FaceOptions::from(&config.font);
        config.load_str(
            "[font.adjust]\ncell_width = '-1'\ncell_height = '50%'\n",
            None,
        );
        assert!(config.diagnostics().is_empty());
        let options = FaceOptions::from(&config.font);
        assert_ne!(options, defaults);

        let mut stack = FontStack::load_configured(None, 16., false, &options).unwrap();
        for size in [16., 24., 16.] {
            let base = crate::font::Metrics::from_face(stack.primary_face(), size).unwrap();
            let expected = stack.metrics_at(size).unwrap();
            stack.set_size(size).unwrap();
            let actual = stack.metrics();
            assert_eq!(actual.cell_width, base.cell_width - 1);
            assert_eq!(
                actual.cell_height,
                (base.cell_height as f64 * 1.5).round() as u32
            );
            assert_eq!(actual.cell_width, expected.cell_width);
            assert_eq!(actual.cell_height, expected.cell_height);
        }
    }

    #[test]
    fn explicit_variable_weight_survives_shaping_and_raster_selection() {
        let mut options = FaceOptions::default();
        options.axes[1].push(FontVariation {
            id: *b"wght",
            value: 500.,
        });
        let mut stack =
            FontStack::load_configured(Some("Ubuntu Sans Mono"), 16., false, &options).unwrap();
        let primary = stack.primary();
        let Some(axis) = stack.face(primary).swash_ref().variations().find(|a| {
            a.tag() == u32::from_be_bytes(*b"wght")
                && a.min_value() <= 500.
                && a.max_value() >= 500.
        }) else {
            return;
        };
        let expected = axis.normalize(500.);
        let face = stack.instance(primary, true.into());
        assert!(stack.face(face).coords.contains(&expected));
        assert!(!stack.synthetic(face, true.into()).bold);
        if expected != 0 {
            assert_ne!(face, primary);
            assert!(
                stack
                    .face(face)
                    .variations
                    .iter()
                    .any(|v| v.tag.to_bytes() == *b"wght" && v.value == 500.)
            );
        }
    }

    #[test]
    fn disabling_italic_suppresses_both_real_and_synthetic_slant() {
        let mut options = FaceOptions::default();
        options.names[2] = FontStyle::Disabled;
        let mut stack = FontStack::load_configured(None, 16., false, &options).unwrap();
        let face = stack.face_for_cluster_style("A", ITALIC);
        assert_eq!(face, stack.primary());
        assert_eq!(stack.synthetic(face, ITALIC), Attributes::default());
    }

    #[test]
    fn configured_fallback_mapping_and_oblique_faces_survive_shaping() {
        #[cfg(windows)]
        let (primary, alternate) = ("Consolas", "Arial");
        #[cfg(not(windows))]
        let (primary, alternate) = ("DejaVu Sans Mono", "DejaVu Serif");
        let mut config = FontConfig::default();
        config.family = vec!["Missing-Teal-Test-Family".into(), primary.into()];
        config
            .codepoint_map
            .parse(&format!("U+0042={alternate}"))
            .unwrap();
        config.finalize();
        let mut stack =
            FontStack::load_configured(Some(&config.family[0]), 16., false, &(&config).into())
                .unwrap();
        if super::super::query_family(&stack.db, primary).is_none()
            || super::super::query_family(&stack.db, alternate).is_none()
        {
            return;
        }
        assert_eq!(stack.primary_face().family, primary);
        let runs = stack.shape_style("ABA", ITALIC);
        assert_eq!(runs.len(), 3);
        assert_eq!(stack.face(runs[0].face).family, primary);
        assert_eq!(stack.face(runs[1].face).family, alternate);
        assert_eq!(runs[0].face, runs[2].face);
        for run in runs {
            let face = stack.face(run.face);
            let id = query_face(&stack.db, &face.family, ITALIC, &FontStyle::Default).unwrap();
            if stack.db.face(id).unwrap().style != Style::Normal {
                assert!(face.attributes.italic);
                assert!(!stack.synthetic(run.face, ITALIC).italic);
            }
        }
    }
}
