//! Platform renderer backends.
//!
//! The host and terminal layers are platform-neutral. Only the Direct3D 12
//! backend exists today; Linux and macOS will get backends alongside the
//! Ghostty OpenGL/Metal ports.

use crate::config::Config;

// The trail compares floating-point decays directly to mirror Kitty; the
// negated comparisons deliberately treat NaN as "no motion".
#[allow(clippy::neg_cmp_op_on_partial_ord)]
pub mod cursor_trail;

pub use cursor_trail::CursorTrailOptions;

/// Default tint opacity for the acrylic backdrop when it is enabled by
/// environment variable without an explicit opacity.
pub const DEFAULT_BACKDROP_OPACITY: f32 = 0.85;

/// Window backdrop configuration.
///
/// This is intentionally platform-neutral so the host can feed it from the
/// configuration file on every backend. [`BackdropOptions::from_config`] maps
/// the Ghostty options; the Direct3D 12 backend implements the result with
/// DirectComposition plus a Windows acrylic material.
///
/// Configuration mapping:
///
/// - `background-blur` (any enabled value, including `true` or a radius) —
///   enables the backdrop. On Windows this is the acrylic material.
/// - `background-opacity` — tint/clear opacity in `0.0..=1.0`. A value of `1.0`
///   is opaque, so acrylic is only visible below `1.0`.
/// - `background` — the tint color. The terminal background is still used by
///   the renderer if a caller leaves [`BackdropOptions::tint`] as `None`.
///
/// The `MINA_*` environment variables remain as overrides for development and
/// for the pre-config behavior:
///
/// - `MINA_ACRYLIC` — `1`/`true`/`yes`/`on` enables the backdrop.
/// - `MINA_BACKGROUND_OPACITY` — tint/clear opacity in `0.0..=1.0`.
/// - `MINA_ACRYLIC_TINT` — optional `RRGGBB` tint override.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BackdropOptions {
    /// Whether the platform backdrop should be attempted.
    pub enabled: bool,
    /// Opacity of the terminal background tint, from 0 to 1.
    pub opacity: f32,
    /// Optional tint override; `None` follows the terminal background color.
    pub tint: Option<[u8; 3]>,
}

impl Default for BackdropOptions {
    fn default() -> Self {
        Self {
            enabled: false,
            opacity: DEFAULT_BACKDROP_OPACITY,
            tint: None,
        }
    }
}

impl BackdropOptions {
    /// Build backdrop options from the loaded configuration.
    ///
    /// The environment variables listed on the type override the file values,
    /// so existing `MINA_ACRYLIC=1` invocations keep working.
    pub fn from_config(config: &Config) -> Self {
        let mut options = Self::for_config(config);
        options.apply_env_overrides();
        options.normalized()
    }

    /// The configuration-only mapping, without environment overrides.
    fn for_config(config: &Config) -> Self {
        Self {
            enabled: config.background_blur.enabled(),
            opacity: config.background_opacity as f32,
            tint: Some([
                config.colors.background.r,
                config.colors.background.g,
                config.colors.background.b,
            ]),
        }
    }

    /// Build options from the environment only.
    ///
    /// This is kept for callers that do not load a configuration, such as
    /// renderer tests and tools.
    pub fn from_env() -> Self {
        let mut options = Self::default();
        options.apply_env_overrides();
        options.normalized()
    }

    fn apply_env_overrides(&mut self) {
        if let Some(value) = std::env::var_os("MINA_ACRYLIC") {
            let value = value.to_string_lossy();
            self.enabled = matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            );
        }

        if let Some(value) = std::env::var_os("MINA_BACKGROUND_OPACITY") {
            let value = value.to_string_lossy();
            match value.trim().parse::<f32>() {
                Ok(opacity) if opacity.is_finite() => {
                    self.opacity = opacity.clamp(0.0, 1.0);
                }
                _ => eprintln!(
                    "mina: ignoring invalid MINA_BACKGROUND_OPACITY={value:?} \
                     (expected 0.0..=1.0); using {}",
                    self.opacity
                ),
            }
        }

        if let Some(value) = std::env::var_os("MINA_ACRYLIC_TINT") {
            let value = value.to_string_lossy();
            match parse_hex_color(value.trim()) {
                Some(tint) => self.tint = Some(tint),
                None => eprintln!(
                    "mina: ignoring invalid MINA_ACRYLIC_TINT={value:?} \
                     (expected RRGGBB); using the configured background"
                ),
            }
        }
    }

    /// Clamp opacity and disable the backdrop for a fully opaque background.
    ///
    /// Keeping `enabled` distinct from opacity makes `opacity = 1.0` valid
    /// (opaque content on a composition surface) while still allowing the
    /// caller to explicitly turn the backdrop off.
    pub fn normalized(mut self) -> Self {
        self.opacity = if self.opacity.is_finite() {
            self.opacity.clamp(0.0, 1.0)
        } else {
            DEFAULT_BACKDROP_OPACITY
        };
        self
    }
}

/// Padding between the window edge and the terminal grid, in physical pixels.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Insets {
    pub top: u32,
    pub right: u32,
    pub bottom: u32,
    pub left: u32,
}

impl Insets {
    /// Scale logical padding into physical pixels.
    pub fn scaled(self, scale_factor: f32) -> Self {
        let scale = if scale_factor.is_finite() && scale_factor > 0.0 {
            scale_factor
        } else {
            1.0
        };
        let px = |value: u32| (value as f32 * scale).round() as u32;
        Self {
            top: px(self.top),
            right: px(self.right),
            bottom: px(self.bottom),
            left: px(self.left),
        }
    }

    /// Convert configured logical padding to physical pixels.
    ///
    /// `window-padding-x`/`window-padding-y` use Ghostty's point units, so the
    /// scale factor is applied here and the result is rounded once. Rounding
    /// keeps the grid and glyphs pixel-aligned on fractional DPI scales.
    pub fn from_config(config: &Config, scale_factor: f32) -> Self {
        let scale = if scale_factor.is_finite() && scale_factor > 0.0 {
            scale_factor
        } else {
            1.0
        };
        let px = |value: u32| (value as f32 * scale).round() as u32;
        Self {
            top: px(config.window.padding_y.top_left),
            right: px(config.window.padding_x.bottom_right),
            bottom: px(config.window.padding_y.bottom_right),
            left: px(config.window.padding_x.top_left),
        }
    }
}

/// Renderer text and layout configuration.
///
/// This is the platform-neutral subset of [`Config`] the renderer consumes at
/// startup. The backdrop stays separate in [`BackdropOptions`] because the
/// host must resolve it before creating the window.
#[derive(Debug, Clone, PartialEq)]
pub struct RendererConfig {
    /// The first configured font family, or `None` for the default search.
    pub font_family: Option<String>,
    /// The requested font size in points.
    pub font_size: f32,
    /// Window padding, in logical units before the scale factor is applied.
    pub padding: Insets,
}

impl Default for RendererConfig {
    fn default() -> Self {
        // Preserve the pre-config defaults: a 16 px font and an 8 px margin at
        // scale factor 1.
        Self {
            font_family: None,
            font_size: 16.0,
            padding: Insets {
                top: 8,
                right: 8,
                bottom: 8,
                left: 8,
            },
        }
    }
}

impl RendererConfig {
    /// Build the renderer configuration from a loaded configuration.
    ///
    /// `Insets` in this value are still logical units; the backend applies the
    /// window scale factor when it loads the font and computes the grid.
    pub fn from_config(config: &Config) -> Self {
        Self {
            font_family: config.font.family.0.first().cloned(),
            font_size: config.font.size,
            padding: Insets {
                top: config.window.padding_y.top_left,
                right: config.window.padding_x.bottom_right,
                bottom: config.window.padding_y.bottom_right,
                left: config.window.padding_x.top_left,
            },
        }
    }
}

fn parse_hex_color(value: &str) -> Option<[u8; 3]> {
    let value = value.strip_prefix('#').unwrap_or(value);
    if value.len() != 6 || !value.is_ascii() {
        return None;
    }
    let r = u8::from_str_radix(&value[0..2], 16).ok()?;
    let g = u8::from_str_radix(&value[2..4], 16).ok()?;
    let b = u8::from_str_radix(&value[4..6], 16).ok()?;
    Some([r, g, b])
}

#[cfg(windows)]
mod dx12;

#[cfg(windows)]
pub use dx12::Renderer;

#[cfg(not(windows))]
mod unsupported;

#[cfg(not(windows))]
pub use unsupported::Renderer;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hex_colors() {
        assert_eq!(parse_hex_color("ff8000"), Some([0xff, 0x80, 0x00]));
        assert_eq!(parse_hex_color("#00FF10"), Some([0x00, 0xff, 0x10]));
        assert_eq!(parse_hex_color("12345"), None);
        assert_eq!(parse_hex_color("gg0000"), None);
        assert_eq!(parse_hex_color(""), None);
    }

    #[test]
    fn normalizes_opacity() {
        let options = BackdropOptions {
            opacity: 2.0,
            ..BackdropOptions::default()
        }
        .normalized();
        assert_eq!(options.opacity, 1.0);

        let options = BackdropOptions {
            opacity: -1.0,
            ..BackdropOptions::default()
        }
        .normalized();
        assert_eq!(options.opacity, 0.0);

        let options = BackdropOptions {
            opacity: f32::NAN,
            ..BackdropOptions::default()
        }
        .normalized();
        assert_eq!(options.opacity, DEFAULT_BACKDROP_OPACITY);
    }

    #[test]
    fn maps_configuration_to_backdrop_options() {
        use crate::config::Config;
        use crate::config::window::BackgroundBlur;

        let mut config = Config::default();
        assert!(!BackdropOptions::for_config(&config).enabled);
        assert_eq!(BackdropOptions::for_config(&config).opacity, 1.0);
        assert_eq!(
            BackdropOptions::for_config(&config).tint,
            Some([0x28, 0x2C, 0x34])
        );

        config.background_blur = BackgroundBlur::Enabled;
        config.background_opacity = 0.75;
        config.colors.background = crate::config::color::Color {
            r: 0x10,
            g: 0x20,
            b: 0x30,
        };

        let options = BackdropOptions::for_config(&config);
        assert!(options.enabled);
        assert!((options.opacity - 0.75).abs() < f32::EPSILON);
        assert_eq!(options.tint, Some([0x10, 0x20, 0x30]));
    }
}
