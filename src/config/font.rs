//! Font configuration values.
//!
//! This ports the font-related types from Ghostty's `src/config/Config.zig`.
//! The fields keep Ghostty's config key names minus the `font-` prefix, so
//! `font-family-bold` maps to [`FontConfig::family_bold`].
//!
//! # Divergence from Ghostty
//!
//! - Lists own `String`s instead of arena-allocated sentinel slices.
//! - `parseCLI` is [`RepeatableString::parse`] etc., returning [`ValueError`]
//!   instead of Zig's comptime-dispatched error set.
//! - [`FontStyle::Disabled`] is named after its meaning rather than using the
//!   keyword `false`.
//! - Codepoint maps live in [`super::codepoint_map`]; the family is stored as a
//!   plain name rather than a font descriptor.
//! - `font-feature` keeps its raw entries here; the renderer parses them into
//!   shaper features when it builds terminal text.

use std::fmt;

use super::codepoint_map::{ClipboardCodepointMap, FontCodepointMap};
use super::value::{
    ValueError, config_enum, flags_struct, parse_bool, parse_f64, parse_i32, parse_u32,
};

/// A repeatable string list.
///
/// An empty value clears the list; any other value appends.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RepeatableString(pub Vec<String>);

impl RepeatableString {
    /// Apply one configured value.
    pub fn parse(&mut self, value: Option<&str>) -> Result<(), ValueError> {
        let value = super::value::required(value)?;
        if value.is_empty() {
            self.0.clear();
            return Ok(());
        }
        self.0.push(value.to_owned());
        Ok(())
    }
}

/// The named font style to select for a terminal style.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum FontStyle {
    /// Use whatever style font discovery finds.
    #[default]
    Default,
    /// Disable this style and fall back to the regular face.
    Disabled,
    /// Select a style by its advertised name.
    Name(String),
}

impl FontStyle {
    /// Parse `default`, `false`, or a style name.
    pub fn parse(value: Option<&str>) -> Result<Self, ValueError> {
        let value = super::value::required(value)?;
        match value {
            "default" => Ok(Self::Default),
            "false" => Ok(Self::Disabled),
            name => Ok(Self::Name(name.to_owned())),
        }
    }

    /// The style name passed to font discovery, if any.
    pub fn name_value(&self) -> Option<&str> {
        match self {
            Self::Name(name) => Some(name),
            Self::Default | Self::Disabled => None,
        }
    }
}

impl fmt::Display for FontStyle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Default => f.write_str("default"),
            Self::Disabled => f.write_str("false"),
            Self::Name(name) => f.write_str(name),
        }
    }
}

/// Which missing styles may be synthesized.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FontSyntheticStyle {
    pub bold: bool,
    pub italic: bool,
    pub bold_italic: bool,
}

impl Default for FontSyntheticStyle {
    fn default() -> Self {
        Self {
            bold: true,
            italic: true,
            bold_italic: true,
        }
    }
}

impl FontSyntheticStyle {
    /// Parse `true`/`false` for all styles, or a comma-separated list such as
    /// `no-bold,no-italic`.
    pub fn parse(value: &str) -> Result<Self, ValueError> {
        if let Ok(all) = parse_bool(value) {
            return Ok(Self {
                bold: all,
                italic: all,
                bold_italic: all,
            });
        }

        let mut result = Self::default();
        for part in value.split(',') {
            let part = part.trim_matches([' ', '\t']);
            let (name, enabled) = match part.strip_prefix("no-") {
                Some(name) => (name, false),
                None => (part, true),
            };
            match name {
                "bold" => result.bold = enabled,
                "italic" => result.italic = enabled,
                "bold-italic" => result.bold_italic = enabled,
                _ => return Err(ValueError::InvalidValue),
            }
        }
        Ok(result)
    }
}

/// One variable-font axis assignment.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FontVariation {
    /// The four-character axis identifier, such as `wght`.
    pub id: [u8; 4],
    /// The requested axis value.
    pub value: f64,
}

impl FontVariation {
    /// Parse `id=value`. The id must be exactly four characters.
    pub fn parse(value: Option<&str>) -> Result<Self, ValueError> {
        let value = super::value::required(value)?;
        let (id, value) = value.split_once('=').ok_or(ValueError::InvalidValue)?;
        let id = id.trim_matches([' ', '\t']);
        let bytes = id.as_bytes();
        if bytes.len() != 4 {
            return Err(ValueError::InvalidValue);
        }
        Ok(Self {
            id: [bytes[0], bytes[1], bytes[2], bytes[3]],
            value: parse_f64(value)?,
        })
    }
}

/// A delta applied to a font metric.
///
/// This mirrors `font.Metrics.Modifier`: `20%` means 20% larger, while `20`
/// means 20 pixels larger.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MetricModifier {
    /// A multiplicative factor, already including the base value (`1.2`).
    Percent(f64),
    /// An absolute pixel delta.
    Absolute(i32),
}

impl MetricModifier {
    /// Parse a percentage or an absolute pixel delta.
    pub fn parse(value: &str) -> Result<Self, ValueError> {
        let value = value.trim_matches([' ', '\t']);
        if value.is_empty() {
            return Err(ValueError::InvalidValue);
        }

        if let Some(number) = value.strip_suffix('%') {
            let percent = parse_f64(number)? / 100.0;
            if !percent.is_finite() {
                return Err(ValueError::InvalidValue);
            }
            if percent <= -1.0 {
                return Ok(Self::Percent(0.0));
            }
            return Ok(Self::Percent(1.0 + percent));
        }

        Ok(Self::Absolute(parse_i32(value)?))
    }
}

flags_struct! {
    /// Locations to break font shaping into separate runs.
    ///
    /// Mirrors `Config.FontShapingBreak`.
    pub struct FontShapingBreak {
        /// Break shaping under the cursor.
        cursor = "cursor" : false,
    }
}

config_enum! {
    /// The color space used for alpha blending.
    ///
    /// Mirrors `Config.AlphaBlending`.
    pub enum AlphaBlending {
        /// Blend in the platform's native color space.
        Native = "native",
        /// Blend in linear space.
        Linear = "linear",
        /// Blend in linear space with a text correction step.
        #[default]
        LinearCorrected = "linear-corrected",
    }
}

impl AlphaBlending {
    /// Whether blending happens in linear space.
    pub const fn is_linear(self) -> bool {
        match self {
            Self::Native => false,
            Self::Linear | Self::LinearCorrected => true,
        }
    }
}

config_enum! {
    /// The method used to calculate grapheme cell width.
    ///
    /// Mirrors `Config.GraphemeWidthMethod`.
    pub enum GraphemeWidthMethod {
        /// Legacy `wcswidth`-style width.
        Legacy = "legacy",
        /// Unicode-standard width.
        #[default]
        Unicode = "unicode",
    }
}

flags_struct! {
    /// FreeType load flags.
    ///
    /// Mirrors `Config.FreetypeLoadFlags`.
    pub struct FreetypeLoadFlags {
        /// Enable hinting.
        hinting = "hinting" : true,
        /// Always use the auto-hinter.
        force_autohint = "force-autohint" : false,
        /// Use 1-bit monochrome rendering.
        monochrome = "monochrome" : false,
        /// Enable the auto-hinter.
        autohint = "autohint" : true,
        /// Use light hinting.
        light = "light" : true,
    }
}

/// Font families, styles, shaping options, and metric adjustment.
#[derive(Debug, Clone, PartialEq)]
pub struct FontConfig {
    /// `font-family`, in fallback order.
    pub family: RepeatableString,
    /// `font-family-bold`.
    pub family_bold: RepeatableString,
    /// `font-family-italic`.
    pub family_italic: RepeatableString,
    /// `font-family-bold-italic`.
    pub family_bold_italic: RepeatableString,
    /// `font-style`.
    pub style: FontStyle,
    /// `font-style-bold`.
    pub style_bold: FontStyle,
    /// `font-style-italic`.
    pub style_italic: FontStyle,
    /// `font-style-bold-italic`.
    pub style_bold_italic: FontStyle,
    /// `font-size`, in logical pixels (one physical pixel at 96 DPI).
    pub size: f32,
    /// `font-ligatures`: enable shaping across terminal cells.
    pub ligatures: bool,
    /// `font-feature`, in application order.
    pub feature: RepeatableString,
    /// `font-variation`.
    pub variation: Vec<FontVariation>,
    /// `font-variation-bold`.
    pub variation_bold: Vec<FontVariation>,
    /// `font-variation-italic`.
    pub variation_italic: Vec<FontVariation>,
    /// `font-variation-bold-italic`.
    pub variation_bold_italic: Vec<FontVariation>,
    /// `font-synthetic-style`.
    pub synthetic_style: FontSyntheticStyle,
    /// `font-thicken`.
    pub thicken: bool,
    /// `font-thicken-strength`, `0..=255`.
    pub thicken_strength: u8,
    /// `adjust-cell-width`.
    pub adjust_cell_width: Option<MetricModifier>,
    /// `adjust-cell-height`.
    pub adjust_cell_height: Option<MetricModifier>,
    /// `adjust-font-baseline`.
    pub adjust_font_baseline: Option<MetricModifier>,
    /// `adjust-underline-position`.
    pub adjust_underline_position: Option<MetricModifier>,
    /// `adjust-underline-thickness`.
    pub adjust_underline_thickness: Option<MetricModifier>,
    /// `adjust-strikethrough-position`.
    pub adjust_strikethrough_position: Option<MetricModifier>,
    /// `adjust-strikethrough-thickness`.
    pub adjust_strikethrough_thickness: Option<MetricModifier>,
    /// `adjust-overline-position`.
    pub adjust_overline_position: Option<MetricModifier>,
    /// `adjust-overline-thickness`.
    pub adjust_overline_thickness: Option<MetricModifier>,
    /// `adjust-cursor-thickness`.
    pub adjust_cursor_thickness: Option<MetricModifier>,
    /// `adjust-cursor-height`.
    pub adjust_cursor_height: Option<MetricModifier>,
    /// `adjust-box-thickness`.
    pub adjust_box_thickness: Option<MetricModifier>,
    /// `adjust-icon-height`.
    pub adjust_icon_height: Option<MetricModifier>,
    /// `font-codepoint-map`.
    pub codepoint_map: FontCodepointMap,
    /// `clipboard-codepoint-map`.
    pub clipboard_codepoint_map: ClipboardCodepointMap,
    /// `font-shaping-break`.
    pub shaping_break: FontShapingBreak,
    /// `alpha-blending`.
    pub alpha_blending: AlphaBlending,
    /// `grapheme-width-method`.
    pub grapheme_width_method: GraphemeWidthMethod,
    /// `freetype-load-flags`.
    pub freetype_load_flags: FreetypeLoadFlags,
}

impl Default for FontConfig {
    fn default() -> Self {
        Self {
            family: RepeatableString::default(),
            family_bold: RepeatableString::default(),
            family_italic: RepeatableString::default(),
            family_bold_italic: RepeatableString::default(),
            style: FontStyle::default(),
            style_bold: FontStyle::default(),
            style_italic: FontStyle::default(),
            style_bold_italic: FontStyle::default(),
            size: if cfg!(target_os = "macos") {
                13.0
            } else {
                12.0
            },
            ligatures: false,
            feature: RepeatableString::default(),
            variation: Vec::new(),
            variation_bold: Vec::new(),
            variation_italic: Vec::new(),
            variation_bold_italic: Vec::new(),
            synthetic_style: FontSyntheticStyle::default(),
            thicken: false,
            thicken_strength: 255,
            adjust_cell_width: None,
            adjust_cell_height: None,
            adjust_font_baseline: None,
            adjust_underline_position: None,
            adjust_underline_thickness: None,
            adjust_strikethrough_position: None,
            adjust_strikethrough_thickness: None,
            adjust_overline_position: None,
            adjust_overline_thickness: None,
            adjust_cursor_thickness: None,
            adjust_cursor_height: None,
            adjust_box_thickness: None,
            adjust_icon_height: None,
            codepoint_map: FontCodepointMap::default(),
            clipboard_codepoint_map: ClipboardCodepointMap::default(),
            shaping_break: FontShapingBreak::default(),
            alpha_blending: if cfg!(target_os = "macos") {
                AlphaBlending::Native
            } else {
                AlphaBlending::LinearCorrected
            },
            grapheme_width_method: GraphemeWidthMethod::Unicode,
            freetype_load_flags: FreetypeLoadFlags::default(),
        }
    }
}

impl FontConfig {
    /// Clamp values that Ghostty clamps during `Config.finalize`.
    pub fn finalize(&mut self) {
        if !self.size.is_finite() || self.size <= 0.0 {
            self.size = 12.0;
        }

        // If a font family is set, default the styled families to it so that
        // stylistic variants are searched in the same family.
        let family = self.family.clone();
        if !family.0.is_empty() {
            for target in [
                &mut self.family_bold,
                &mut self.family_italic,
                &mut self.family_bold_italic,
            ] {
                if target.0.is_empty() {
                    *target = family.clone();
                }
            }
        }
    }
}

/// Parse a `font-thicken-strength` value.
pub fn parse_thicken_strength(value: &str) -> Result<u8, ValueError> {
    parse_u32(value).and_then(|value| u8::try_from(value).map_err(|_| ValueError::InvalidValue))
}

#[cfg(test)]
mod tests {
    use super::*;

    // Mirrors `Config.RepeatableString` semantics.
    #[test]
    fn repeatable_string_clears_on_empty() {
        let mut value = RepeatableString::default();
        value.parse(Some("A")).unwrap();
        value.parse(Some("B")).unwrap();
        assert_eq!(value.0, vec!["A".to_owned(), "B".to_owned()]);
        value.parse(Some("")).unwrap();
        assert!(value.0.is_empty());
        assert_eq!(value.parse(None), Err(ValueError::ValueRequired));
    }

    // Mirrors `Config.FontStyle.parseCLI`.
    #[test]
    fn parses_font_styles() {
        assert_eq!(FontStyle::parse(Some("default")), Ok(FontStyle::Default));
        assert_eq!(FontStyle::parse(Some("false")), Ok(FontStyle::Disabled));
        assert_eq!(
            FontStyle::parse(Some("bold")),
            Ok(FontStyle::Name("bold".into()))
        );
        assert_eq!(FontStyle::parse(None), Err(ValueError::ValueRequired));
    }

    // Mirrors `cli.args.parsePackedStruct` for `font-synthetic-style`.
    #[test]
    fn parses_synthetic_style_flags() {
        assert_eq!(
            FontSyntheticStyle::parse("false"),
            Ok(FontSyntheticStyle {
                bold: false,
                italic: false,
                bold_italic: false,
            })
        );
        assert_eq!(
            FontSyntheticStyle::parse("no-bold,no-italic"),
            Ok(FontSyntheticStyle {
                bold: false,
                italic: false,
                bold_italic: true,
            })
        );
        assert_eq!(
            FontSyntheticStyle::parse("bold"),
            Ok(FontSyntheticStyle::default())
        );
        assert_eq!(
            FontSyntheticStyle::parse("no-unknown"),
            Err(ValueError::InvalidValue)
        );
    }

    // Mirrors `Config.RepeatableFontVariation.parseCLI`.
    #[test]
    fn parses_font_variations() {
        assert_eq!(
            FontVariation::parse(Some("wght=200")),
            Ok(FontVariation {
                id: *b"wght",
                value: 200.0
            })
        );
        assert_eq!(
            FontVariation::parse(Some("slnt=-15")),
            Ok(FontVariation {
                id: *b"slnt",
                value: -15.0
            })
        );
        assert_eq!(
            FontVariation::parse(Some("wght=-15")),
            Ok(FontVariation {
                id: *b"wght",
                value: -15.0
            })
        );
        assert_eq!(
            FontVariation::parse(Some("abc=1")),
            Err(ValueError::InvalidValue)
        );
        assert_eq!(
            FontVariation::parse(Some("wght")),
            Err(ValueError::InvalidValue)
        );
    }

    // Mirrors `font.Metrics.Modifier.parse`.
    #[test]
    fn parses_metric_modifiers() {
        assert_eq!(
            MetricModifier::parse("20%"),
            Ok(MetricModifier::Percent(1.2))
        );
        assert_eq!(
            MetricModifier::parse("-20%"),
            Ok(MetricModifier::Percent(0.8))
        );
        assert_eq!(
            MetricModifier::parse("-100%"),
            Ok(MetricModifier::Percent(0.0))
        );
        assert_eq!(
            MetricModifier::parse("20"),
            Ok(MetricModifier::Absolute(20))
        );
        assert_eq!(MetricModifier::parse(""), Err(ValueError::InvalidValue));
    }
}
