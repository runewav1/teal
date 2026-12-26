//! Shared renderer contracts and target-selected backend.
//!
//! Shared frame descriptions and rendering math have no graphics API dependency.
//! Windows uses Direct3D 12; Linux uses a native Vulkan surface; other targets
//! currently use the placeholder backend.

use crate::config::Config;
use crate::config::window::{PaddingBalance, PaddingColor};
use crate::terminal::color::RGB;
use crate::terminal::style::BoldColor;

pub(crate) mod animation;

/// Cell-aligned shapes for built-in terminal glyphs.
pub mod cell_glyph;

/// Terminal grid padding color policy.
pub mod padding;

#[cfg(any(target_os = "windows", target_os = "linux"))]
mod text_sizing;
#[cfg(any(target_os = "windows", target_os = "linux"))]
mod underline;

// The trail compares floating-point decays directly to mirror Kitty; the
// negated comparisons deliberately treat NaN as "no motion".
#[allow(clippy::neg_cmp_op_on_partial_ord)]
pub mod cursor_trail;

pub use cursor_trail::CursorTrailOptions;

/// Backend-independent in-window effects.
pub mod effects;
pub use effects::BackdropBlur;

/// A pixel rectangle in the render surface.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SurfaceRect {
    /// Left edge.
    pub x: u32,
    /// Top edge.
    pub y: u32,
    /// Width.
    pub width: u32,
    /// Height.
    pub height: u32,
}

impl SurfaceRect {
    /// True when either dimension is zero.
    pub const fn is_empty(self) -> bool {
        self.width == 0 || self.height == 0
    }

    /// Pixel coverage of a translated rectangle, rounded outward for scissors.
    pub(crate) fn translated(self, [dx, dy]: [f32; 2]) -> Self {
        if dx == 0.0 && dy == 0.0 {
            return self;
        }
        let left = (f64::from(self.x) + f64::from(dx)).floor() as u32;
        let top = (f64::from(self.y) + f64::from(dy)).floor() as u32;
        let right = (f64::from(self.x) + f64::from(self.width) + f64::from(dx)).ceil() as u32;
        let bottom = (f64::from(self.y) + f64::from(self.height) + f64::from(dy)).ceil() as u32;
        Self {
            x: left,
            y: top,
            width: if self.width == 0 {
                0
            } else {
                right.saturating_sub(left)
            },
            height: if self.height == 0 {
                0
            } else {
                bottom.saturating_sub(top)
            },
        }
    }

    /// Intersect two rectangles without overflowing their edges.
    pub fn intersection(self, other: Self) -> Self {
        let x = self.x.max(other.x);
        let y = self.y.max(other.y);
        Self {
            x,
            y,
            width: self
                .x
                .saturating_add(self.width)
                .min(other.x.saturating_add(other.width))
                .saturating_sub(x),
            height: self
                .y
                .saturating_add(self.height)
                .min(other.y.saturating_add(other.height))
                .saturating_sub(y),
        }
    }
}
/// One independently cached texture in a viewer resolution level.
#[derive(Clone)]
pub struct ViewerTile {
    pub generation: u64,
    pub pixels: crate::terminal::render::ImagePixels,
    /// Texture origin, including the one-texel filter margin.
    pub origin: [u32; 2],
    /// Non-overlapping portion in level coordinates.
    pub core: SurfaceRect,
}

/// Full image in window coordinates, independent of the source grid.
#[derive(Clone, Copy)]
pub struct ViewerImage<'a> {
    pub tiles: &'a [ViewerTile],
    pub level_size: [u32; 2],
    pub dst: [f32; 4],
    pub clip: SurfaceRect,
}

impl<'a> ViewerImage<'a> {
    /// Use identical bounds for upload and draw, including partial edge tiles.
    pub(crate) fn visible(self) -> impl Iterator<Item = (&'a ViewerTile, [f32; 4], SurfaceRect)> {
        let [x, y, w, h] = self.dst;
        let sx = w / self.level_size[0] as f32;
        let sy = h / self.level_size[1] as f32;
        self.tiles.iter().filter_map(move |tile| {
            // Adjacent tiles sample overlapping texels. Round each shared edge
            // once in surface coordinates so alpha is applied exactly once.
            let core = tile.core;
            let x_edge = |i: u32| (x + i as f32 * sx).round() as u32;
            let y_edge = |j: u32| (y + j as f32 * sy).round() as u32;
            let left = x_edge(core.x);
            let top = y_edge(core.y);
            let clip = SurfaceRect {
                x: left,
                y: top,
                width: x_edge(core.x + core.width).saturating_sub(left),
                height: y_edge(core.y + core.height).saturating_sub(top),
            }
            .intersection(self.clip);
            if clip.is_empty() {
                return None;
            }
            let [i, j] = tile.origin;
            let left = x + i as f32 * sx;
            let top = y + j as f32 * sy;
            let right = x + (i + tile.pixels.width) as f32 * sx;
            let bottom = y + (j + tile.pixels.height) as f32 * sy;
            Some((tile, [left, top, right - left, bottom - top], clip))
        })
    }

    /// Overlay the label inside the bottom left corner without reserving space.
    pub(crate) fn label_origin(self, cell: (u32, u32)) -> [f32; 2] {
        [
            cell.0 as f32,
            self.clip.height.saturating_sub(cell.1 + cell.1 / 2) as f32,
        ]
    }
}

/// One pane to draw in a multi-pane frame.
#[derive(Clone, Copy)]
pub struct PaneFrame<'a> {
    /// Stable pane identity, [`crate::workspace::PaneId::get`].
    ///
    /// Sessions are independent, so their generations are not unique across
    /// panes. The renderer keys its per-pane geometry cache by this id to
    /// avoid reusing one pane's cached instances for another.
    pub id: u64,
    /// Session viewport generation, used to reset the trail after scrolling.
    pub viewport_generation: u64,
    /// Terminal render state.
    pub state: &'a crate::terminal::render::RenderState,
    /// Only set on the topmost image viewer layer.
    pub viewer: Option<ViewerImage<'a>>,
    /// [`crate::session::Session::render_generation`] for this pane.
    pub generation: u64,
    /// Destination rectangle in surface pixels.
    pub rect: SurfaceRect,
    /// Size used to fit the backing grid, independent of the animated clip.
    pub layout_size: [u32; 2],
    /// Back-to-front order. Equal values keep submission order.
    pub z_index: u64,
    /// Whether the pane overlays other terminal content.
    pub floating: bool,
    /// Interpolation between tiled and floating materials.
    pub float_mix: f32,
    /// Background alpha for a floating pane. Unset uses window background alpha.
    pub floating_opacity: Option<f32>,
    /// Blur radius for the layers underneath this floating pane, in physical pixels.
    pub backdrop_blur: f32,
    /// Interpolated mask radius in physical pixels.
    pub corner_radius: f32,
    /// Normalized sRGB and physical stroke width, drawn inside the mask.
    pub border: [f32; 4],
    /// Space returned to the grid where a neighbor shares the stroke.
    pub shared: Insets,
    /// Whether the workspace is presenting an animated layout.
    pub moving: bool,
    /// Opacity of the complete pane during presentation, independent of its material.
    pub opacity: f32,
    /// Optional pane-specific font size in logical pixels.
    pub font_size: Option<f32>,
    /// Visual scale around the pane's grid origin, used during font zoom.
    pub font_scale: f32,
    /// Transient zoom origin in pane-local pixels. Settled grids use fitted padding.
    pub font_origin: Option<[f32; 2]>,
    /// Physical pixels by which the scrollback grid is translated upward.
    pub scroll_offset: u32,
    /// Whether this pane has keyboard focus and may draw a cursor and trail.
    pub focused: bool,
}

impl PaneFrame<'_> {
    pub(crate) fn image_sources(
        &self,
    ) -> impl Iterator<Item = (u64, &crate::terminal::render::ImagePixels)> {
        self.state
            .image_pixels()
            .iter()
            .map(|(&id, pixels)| (id, pixels))
            .chain(
                self.viewer
                    .into_iter()
                    .flat_map(ViewerImage::visible)
                    .map(|(tile, _, _)| (tile.generation, &tile.pixels)),
            )
    }

    pub(crate) fn border_widths(&self) -> [f32; 4] {
        border_widths(self.border[3], self.shared)
    }

    /// Effective background opacity, including a floating pane's override.
    pub fn background_opacity(&self, window_opacity: f32) -> f32 {
        let floating = self
            .floating_opacity
            .filter(|alpha| alpha.is_finite())
            .map_or(window_opacity, |alpha| alpha.clamp(0.0, 1.0));
        window_opacity * (1.0 - self.float_mix) + floating * self.float_mix
    }

    /// Tiles replace the background even during layout motion. Only floats
    /// stack their material opacity on top of the panes beneath them.
    pub(crate) fn replaces_clear(&self) -> bool {
        self.float_mix == 0.0
    }

    /// Whether the pane needs an isolated layer.
    pub fn is_composited(&self, window_opacity: f32) -> bool {
        self.border[3] > 0.0
            || self.corner_radius > 0.0
            || self.opacity < 1.0
            || (self.float_mix > 0.0
                && self.background_opacity(window_opacity) < 1.0
                && (self.floating_opacity.is_some()
                    || BackdropBlur::new(self.backdrop_blur).enabled()))
    }

    pub(crate) fn blur(&self, window_opacity: f32) -> BackdropBlur {
        if self.float_mix > 0.0 && self.background_opacity(window_opacity) < 1.0 {
            BackdropBlur::with_strength(self.backdrop_blur, self.opacity * self.float_mix)
        } else {
            BackdropBlur::default()
        }
    }
}

pub(crate) fn border_widths(width: f32, shared: Insets) -> [f32; 4] {
    [shared.left, shared.top, shared.right, shared.bottom].map(|cut| (width - cut as f32).max(0.0))
}

pub(crate) fn pane_border(config: &Config, focused: bool, scale: f32) -> [f32; 4] {
    let style = &config.background;
    let Some(color) = style.resolve_border(&config.colors, focused) else {
        return [0.0; 4];
    };
    let width = (style.border_width as f32 * scale).round();
    [
        f32::from(color.r) / 255.0,
        f32::from(color.g) / 255.0,
        f32::from(color.b) / 255.0,
        width,
    ]
}

/// Optional tab-bar chrome for a multi-pane frame.
#[derive(Debug, Clone)]
pub struct TabBarFrame {
    /// Full tab bar rectangle.
    pub rect: SurfaceRect,
    /// Per-tab rectangles in order.
    pub tabs: Vec<SurfaceRect>,
    /// Active tab index.
    pub active: usize,
    /// Background for inactive tabs.
    pub inactive: [u8; 3],
    /// Background for the active tab.
    pub active_color: [u8; 3],
}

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
/// - `background-blur-unfocused` — keep the blur material while the window is
///   unfocused. Off by default so an inactive window does not keep paying for
///   GPU blur.
/// - `background-opacity` — tint/clear opacity in `0.0..=1.0`. A value of `1.0`
///   is opaque, so acrylic is only visible below `1.0`.
/// - `background` — the tint color. The terminal background is still used by
///   the renderer if a caller leaves [`BackdropOptions::tint`] as `None`.
///
/// On Windows the `TEAL_*` environment variables provide development overrides:
///
/// - `TEAL_ACRYLIC` — `1`/`true`/`yes`/`on` enables the backdrop.
/// - `TEAL_BACKGROUND_OPACITY` — tint/clear opacity in `0.0..=1.0`.
/// - `TEAL_ACRYLIC_TINT` — optional `RRGGBB` tint override.
/// - `TEAL_ACRYLIC_KEEP_UNFOCUSED` — keep the blur while unfocused.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BackdropOptions {
    /// Whether the platform backdrop should be attempted.
    pub enabled: bool,
    /// Opacity of the terminal background tint, from 0 to 1.
    pub opacity: f32,
    /// Optional tint override; `None` follows the terminal background color.
    pub tint: Option<[u8; 3]>,
    /// Keep the blur material active while the window is unfocused.
    pub keep_unfocused: bool,
}

impl Default for BackdropOptions {
    fn default() -> Self {
        Self {
            enabled: false,
            opacity: DEFAULT_BACKDROP_OPACITY,
            tint: None,
            keep_unfocused: false,
        }
    }
}

impl BackdropOptions {
    /// Build backdrop options from the loaded configuration.
    ///
    /// The environment variables listed on the type override the file values,
    /// so existing `TEAL_ACRYLIC=1` invocations keep working.
    pub fn from_config(config: &Config) -> Self {
        let mut options = Self::for_config(config);
        options.apply_env_overrides();
        options.normalized()
    }

    /// The configuration-only mapping, without environment overrides.
    const fn for_config(config: &Config) -> Self {
        Self {
            enabled: config.background_blur.enabled(),
            opacity: config.background_opacity as f32,
            tint: Some([
                config.colors.background.r,
                config.colors.background.g,
                config.colors.background.b,
            ]),
            keep_unfocused: config.background_blur_unfocused,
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
        #[cfg(windows)]
        win::apply_backdrop_env_overrides(self);
    }

    /// Clamp opacity and disable the backdrop for a fully opaque background.
    ///
    /// Keeping `enabled` distinct from opacity makes `opacity = 1.0` valid
    /// (opaque content on a composition surface) while still allowing the
    /// caller to explicitly turn the backdrop off.
    pub const fn normalized(mut self) -> Self {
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
    /// Split a single physical stroke across adjacent tiles. The right/bottom
    /// strokes keep the extra pixel at odd widths. Floats have no neighbors.
    pub(crate) fn shared(
        pane: &crate::workspace::PaneRect,
        content: crate::workspace::RectPx,
        width: u32,
    ) -> Self {
        if pane.floating {
            return Self::default();
        }
        Self::shared_tile(pane.rect, content, width)
    }

    pub(crate) fn shared_tile(
        rect: crate::workspace::RectPx,
        content: crate::workspace::RectPx,
        width: u32,
    ) -> Self {
        Self {
            left: if rect.x > content.x {
                width.div_ceil(2)
            } else {
                0
            },
            top: if rect.y > content.y {
                width.div_ceil(2)
            } else {
                0
            },
            right: if rect.x + rect.width < content.x + content.width {
                width / 2
            } else {
                0
            },
            bottom: if rect.y + rect.height < content.y + content.height {
                width / 2
            } else {
                0
            },
        }
    }

    /// Available physical pixels after reserving the configured insets.
    pub const fn available(self, rect: SurfaceRect) -> (u32, u32) {
        (
            rect.width
                .saturating_sub(self.left.saturating_add(self.right)),
            rect.height
                .saturating_sub(self.top.saturating_add(self.bottom)),
        )
    }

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
        Self::logical(config).scaled(scale_factor)
    }

    fn logical(config: &Config) -> Self {
        let border = config.background.border_inset();
        Self {
            top: config.window.padding_y.top_left.saturating_add(border),
            right: config.window.padding_x.bottom_right.saturating_add(border),
            bottom: config.window.padding_y.bottom_right.saturating_add(border),
            left: config.window.padding_x.top_left.saturating_add(border),
        }
    }
}

/// Physical-pixel sizing and positioning for a terminal within its pane.
#[derive(Clone, Copy)]
pub(crate) struct GridFit {
    pub(crate) shared: Insets,
    pub(crate) rect: SurfaceRect,
    pub(crate) padding: Insets,
    pub(crate) balance: PaddingBalance,
    pub(crate) cell: (u32, u32),
}

impl GridFit {
    pub(crate) fn with_shared(mut self, shared: Insets) -> Self {
        self.shared = shared;
        self.padding.left = self.padding.left.saturating_sub(shared.left);
        self.padding.right = self.padding.right.saturating_sub(shared.right);
        self.padding.top = self.padding.top.saturating_sub(shared.top);
        self.padding.bottom = self.padding.bottom.saturating_sub(shared.bottom);
        self
    }

    pub(crate) fn grid_size(self) -> (u16, u16) {
        let (width, height) = self.padding.available(self.rect);
        (
            (width / self.cell.0.max(1)).clamp(1, u32::from(u16::MAX)) as u16,
            (height / self.cell.1.max(1)).clamp(1, u32::from(u16::MAX)) as u16,
        )
    }

    /// Position the committed grid, or a scaled preview of it. Clip the preview
    /// to the padded viewport until the PTY can commit the new grid.
    pub(crate) fn place(self, grid: (u16, u16), scale: f32) -> GridPlacement {
        let (available_width, available_height) = self.padding.available(self.rect);
        let scaled = |px| {
            if scale == 1.0 {
                px
            } else {
                (px as f32 * scale).ceil() as u32
            }
        };
        let balanced = self.balance != PaddingBalance::False;
        let (clip_width, clip_height) = if balanced {
            let width = scaled(u32::from(grid.0).saturating_mul(self.cell.0));
            let height = scaled(u32::from(grid.1).saturating_mul(self.cell.1));
            (width.min(available_width), height.min(available_height))
        } else {
            (available_width, available_height)
        };
        let mut padding = self.padding;
        if balanced {
            // Ghostty first fits with the explicit padding, then centers
            // within the pane. Preserve both edges on odd pixel counts.
            if available_width > 0 {
                let remaining = self.rect.width - clip_width;
                let full = remaining + self.shared.left + self.shared.right;
                padding.left = (full / 2).saturating_sub(self.shared.left).min(remaining);
                padding.right = remaining - padding.left;
            }
            if available_height > 0 {
                let remaining = self.rect.height - clip_height;
                let full = remaining + self.shared.top + self.shared.bottom;
                padding.top = (full / 2).saturating_sub(self.shared.top).min(remaining);
                if self.balance == PaddingBalance::True {
                    let cap = self
                        .padding
                        .left
                        .saturating_add(self.padding.right)
                        .saturating_add(self.shared.left)
                        .saturating_add(self.shared.right)
                        .saturating_add(scaled(self.cell.0))
                        / 2;
                    padding.top = padding.top.min(cap.saturating_sub(self.shared.top));
                }
                padding.bottom = remaining - padding.top;
            }
        }
        GridPlacement {
            #[cfg(any(windows, test))]
            clip: SurfaceRect {
                x: self
                    .rect
                    .x
                    .saturating_add(padding.left.min(self.rect.width)),
                y: self
                    .rect
                    .y
                    .saturating_add(padding.top.min(self.rect.height)),
                width: clip_width,
                height: clip_height,
            },
            padding,
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct GridPlacement {
    #[cfg(any(windows, test))]
    pub(crate) clip: SurfaceRect,
    pub(crate) padding: Insets,
}

#[cfg(test)]
#[test]
fn zoom_fit_keeps_padding_and_balances_only_after_sizing_the_grid() {
    let fit = GridFit {
        shared: Insets::default(),
        rect: SurfaceRect {
            x: 50,
            y: 20,
            width: 123,
            height: 97,
        },
        padding: Insets {
            left: 9,
            right: 13,
            top: 17,
            bottom: 25,
        },
        balance: PaddingBalance::Equal,
        cell: (10, 16),
    };
    assert_eq!(fit.grid_size(), (10, 3));
    let placed = fit.place(fit.grid_size(), 1.0);
    assert_eq!(
        placed.clip,
        SurfaceRect {
            x: 61,
            y: 44,
            width: 100,
            height: 48
        }
    );
    assert_eq!(
        placed.padding,
        Insets {
            left: 11,
            right: 12,
            top: 24,
            bottom: 25
        }
    );
    let capped = GridFit {
        balance: PaddingBalance::True,
        ..fit
    };
    assert_eq!(capped.place(capped.grid_size(), 1.0).padding.top, 16);

    let smaller = GridFit {
        cell: (8, 12),
        balance: PaddingBalance::False,
        ..fit
    };
    assert_eq!(smaller.grid_size(), (12, 4));
    let preview = smaller.place(smaller.grid_size(), 1.5);
    assert_eq!(preview.padding, fit.padding);
    assert_eq!(
        preview.clip,
        SurfaceRect {
            x: 59,
            y: 37,
            width: 101,
            height: 55
        }
    );

    let tiny = GridFit {
        rect: SurfaceRect {
            width: 5,
            height: 8,
            ..fit.rect
        },
        ..fit
    };
    assert_eq!(tiny.grid_size(), (1, 1));
    let placed = tiny.place(tiny.grid_size(), 1.0);
    assert_eq!((placed.clip.width, placed.clip.height), (0, 0));
}

/// A color that is fixed or follows the cell it is drawn on, Ghostty's
/// `Config.TerminalColor`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CellColor {
    /// A fixed color.
    Rgb(RGB),
    /// The cell's foreground (its background when the cell is inverse).
    CellForeground,
    /// The cell's background (its foreground when the cell is inverse).
    CellBackground,
}

impl CellColor {
    const fn from_config(color: crate::config::color::TerminalColor) -> Self {
        use crate::config::color::TerminalColor;
        match color {
            TerminalColor::Rgb(c) => Self::Rgb(RGB::new(c.r, c.g, c.b)),
            TerminalColor::CellForeground => Self::CellForeground,
            TerminalColor::CellBackground => Self::CellBackground,
        }
    }

    /// Resolve against a cell's style colors. `fg` and `bg` are the cell's
    /// own foreground and background before inversion.
    pub const fn resolve(self, fg: RGB, bg: RGB, inverse: bool) -> RGB {
        match self {
            Self::Rgb(color) => color,
            Self::CellForeground if inverse => bg,
            Self::CellForeground => fg,
            Self::CellBackground if inverse => fg,
            Self::CellBackground => bg,
        }
    }
}

/// Cell, selection, and cursor color options, Ghostty's renderer-side color
/// configuration.
///
/// `cursor-color` set to a fixed color reaches the renderer through the
/// terminal's dynamic cursor color, so an OSC 12 override still wins; only the
/// cell references are needed here.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ColorConfig {
    /// `cursor-color` when it is `cell-foreground` or `cell-background`.
    pub cursor_color: Option<CellColor>,
    /// `cursor-text`: the text color under a block cursor; `None` uses the
    /// terminal background.
    pub cursor_text: Option<CellColor>,
    /// `selection-background`; `None` uses the terminal foreground.
    pub selection_background: Option<CellColor>,
    /// `selection-foreground`; `None` uses the terminal background.
    pub selection_foreground: Option<CellColor>,
    /// `bold-color`.
    pub bold: Option<BoldColor>,
    /// `faint-opacity`, `0.0..=1.0`.
    pub faint_opacity: f32,
    /// `cursor-opacity`, `0.0..=1.0`.
    pub cursor_opacity: f32,
}

impl Default for ColorConfig {
    fn default() -> Self {
        Self {
            cursor_color: None,
            cursor_text: None,
            selection_background: None,
            selection_foreground: None,
            bold: None,
            faint_opacity: 0.5,
            cursor_opacity: 1.0,
        }
    }
}

impl ColorConfig {
    pub fn from_config(config: &Config) -> Self {
        use crate::config::color::{BoldColor as ConfigBold, TerminalColor};
        let colors = &config.colors;
        let unit = |value: f64| {
            if value.is_finite() {
                value.clamp(0.0, 1.0) as f32
            } else {
                1.0
            }
        };
        Self {
            cursor_color: colors.cursor_color.and_then(|color| match color {
                TerminalColor::Rgb(_) => None,
                cell => Some(CellColor::from_config(cell)),
            }),
            cursor_text: colors.cursor_text.map(CellColor::from_config),
            selection_background: colors.selection_background.map(CellColor::from_config),
            selection_foreground: colors.selection_foreground.map(CellColor::from_config),
            bold: colors.bold_color.map(|bold| match bold {
                ConfigBold::Rgb(c) => BoldColor::Color(RGB::new(c.r, c.g, c.b)),
                ConfigBold::Bright => BoldColor::Bright,
            }),
            faint_opacity: unit(config.faint_opacity),
            cursor_opacity: unit(config.cursor.opacity),
        }
    }
}

/// Bound the physical em size used by both layout and the glyph atlas, even
/// when the configured size or monitor scale is unusually large.
pub fn raster_font_px(size: f32, scale: f32) -> f32 {
    if size.is_nan() {
        12.0 * scale
    } else {
        size * scale
    }
    .clamp(4.0, 128.0)
}

#[test]
fn physical_font_size_is_bounded_after_scaling() {
    assert_eq!(raster_font_px(12.0, 1.5), 18.0);
    assert_eq!(raster_font_px(32.0, 5.0), 128.0);
    assert_eq!(raster_font_px(0.5, 2.0), 4.0);
}

/// The dimming overlay for inactive panes. Opacity here describes how much
/// of the pane remains visible, not the opacity of the window backdrop.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SplitAppearance {
    pub unfocused_opacity: f64,
    pub unfocused_fill: Option<[u8; 3]>,
}

impl Default for SplitAppearance {
    fn default() -> Self {
        Self {
            unfocused_opacity: crate::config::background::BackgroundConfig::default()
                .unfocused_split_opacity,
            unfocused_fill: None,
        }
    }
}

impl SplitAppearance {
    /// Resolve the RGBA dimming fill for an inactive pane.
    pub fn overlay(self, focused: bool, pane_count: usize, background: [u8; 3]) -> Option<[u8; 4]> {
        if focused || pane_count <= 1 || !self.unfocused_opacity.is_finite() {
            return None;
        }
        let alpha = ((1.0 - self.unfocused_opacity.clamp(0.15, 1.0)) * 255.0).round() as u8;
        let [r, g, b] = self.unfocused_fill.unwrap_or(background);
        (alpha != 0).then_some([r, g, b, alpha])
    }
}

/// This is the platform-neutral subset of [`Config`] the renderer consumes at
/// startup. The backdrop stays separate in [`BackdropOptions`] because the
/// host must resolve it before creating the window.
#[derive(Debug, Clone, PartialEq)]
pub struct RendererConfig {
    /// The first configured font family, or `None` for the default search.
    pub font_family: Option<String>,
    /// Styled faces, fallback families, codepoint maps and variation axes.
    pub font_faces: crate::font::FaceOptions,
    /// The requested font size in logical pixels.
    pub font_size: f32,
    /// Whether Swash hints glyph outlines.
    pub font_hinting: bool,
    /// Whether the terminal may shape across cell boundaries.
    pub font_ligatures: bool,
    /// OpenType feature overrides for terminal text.
    pub font_features: Vec<String>,
    /// Window padding, in logical units before the scale factor is applied.
    pub padding: Insets,
    /// Distribution of leftover pixels around the grid.
    pub padding_balance: PaddingBalance,
    /// How to paint the area surrounding the terminal grid.
    pub padding_color: PaddingColor,
    /// Cell, selection, and cursor colors.
    pub colors: ColorConfig,
    /// Apply the backdrop opacity to explicit cell background fills.
    pub background_opacity_cells: bool,
    /// Window clear color visible between tiles.
    pub divider_color: Option<[u8; 3]>,
    /// Dimming of unfocused panes in a multi-pane workspace.
    pub splits: SplitAppearance,
    /// Terminal cursor trail settings.
    pub cursor_trail: cursor_trail::CursorTrailOptions,
}

impl Default for RendererConfig {
    fn default() -> Self {
        // Preserve the pre-config defaults: a 16 px font and an 8 px margin at
        // scale factor 1.
        Self {
            font_family: None,
            font_faces: Default::default(),
            font_size: 16.0,
            font_hinting: true,
            font_ligatures: false,
            font_features: Vec::new(),
            padding: Insets {
                top: 8,
                right: 8,
                bottom: 8,
                left: 8,
            },
            padding_balance: PaddingBalance::default(),
            padding_color: PaddingColor::default(),
            colors: ColorConfig::default(),
            background_opacity_cells: false,
            divider_color: None,
            splits: SplitAppearance::default(),
            cursor_trail: cursor_trail::CursorTrailOptions::default(),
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
            font_faces: (&config.font).into(),
            font_size: config.font.size,
            font_hinting: config.font.freetype_load_flags.hinting,
            font_ligatures: config.font.ligatures,
            font_features: config.font.feature.0.clone(),
            padding: Insets::logical(config),
            padding_balance: config.window.padding_balance,
            padding_color: config.window.padding_color,
            colors: ColorConfig::from_config(config),
            background_opacity_cells: config.background.opacity_cells,
            divider_color: config
                .background
                .split_divider_color
                .filter(|_| {
                    config.background.pane_gap > 0
                        || config.background.pane_outer_gap.unwrap_or(0) > 0
                        || config.background.pane_corner_radius > 0.0
                })
                .map(|color| [color.r, color.g, color.b]),
            cursor_trail: cursor_trail::CursorTrailOptions::from_config(config.cursor.trail),
            splits: SplitAppearance {
                unfocused_opacity: config.background.unfocused_split_opacity,
                unfocused_fill: config
                    .background
                    .unfocused_split_fill
                    .map(|color| [color.r, color.g, color.b]),
            },
        }
    }
}

#[cfg(windows)]
mod win;

#[cfg(target_os = "linux")]
mod linux;

#[cfg(not(any(windows, target_os = "linux")))]
mod unsupported;

#[cfg(target_os = "linux")]
use linux as backend;
#[cfg(not(any(windows, target_os = "linux")))]
use unsupported as backend;
#[cfg(windows)]
use win as backend;

pub use backend::Renderer;
pub(crate) use backend::os_reduced_motion;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pane_borders_reserve_space_without_resizing_on_focus() {
        let mut config = Config::default();
        let original = Insets::from_config(&config, 1.0);
        assert_eq!(pane_border(&config, true, 1.0), [0.0; 4]);
        config.load_str(
            "pane:focus-border-color = ff0000\npane:border-width = 2\n",
            None,
        );
        assert!(config.diagnostics().is_empty());
        assert_eq!(pane_border(&config, false, 1.5), [0.0; 4]);
        assert_eq!(pane_border(&config, true, 1.5), [1.0, 0.0, 0.0, 3.0]);
        assert_eq!(config.background.shared_border_px(1.5), 0);
        let padding = RendererConfig::from_config(&config).padding;
        assert_eq!(padding.left, original.left + 2);
        assert_eq!(padding.top, original.top + 2);
        assert_eq!(padding.scaled(1.5), Insets::from_config(&config, 1.5));
        config.load_str("pane:border-color = 00ff00\n", None);
        assert_eq!(config.background.shared_border_px(1.5), 3);
        assert_eq!(pane_border(&config, false, 1.0), [0.0, 1.0, 0.0, 2.0]);
        assert_eq!(pane_border(&config, true, 1.0), [1.0, 0.0, 0.0, 2.0]);
        config.load_str("pane:focus-border-color =\n", None);
        assert_eq!(
            pane_border(&config, true, 1.0),
            pane_border(&config, false, 1.0)
        );
        config.load_str("pane:border-width = 0\n", None);
        assert_eq!(Insets::from_config(&config, 1.0), original);
    }

    #[test]
    fn shared_borders_split_the_configured_width_and_balance_padding() {
        use crate::workspace::{PaneId, PaneRect, RectPx};
        let content = RectPx {
            x: 0,
            y: 0,
            width: 1000,
            height: 600,
        };
        let pane = |rect, floating| PaneRect {
            id: PaneId::FIRST,
            rect,
            z: 0,
            floating,
        };
        let left = pane(
            RectPx {
                width: 500,
                height: 600,
                ..content
            },
            false,
        );
        let right = pane(
            RectPx {
                x: 500,
                width: 500,
                height: 600,
                ..content
            },
            false,
        );
        let split = |pane, width| Insets::shared(&pane, content, width);
        assert_eq!(
            split(left, 10),
            Insets {
                right: 5,
                ..Insets::default()
            }
        );
        assert_eq!(
            split(right, 10),
            Insets {
                left: 5,
                ..Insets::default()
            }
        );
        assert_eq!(
            border_widths(10.0, split(left, 10)),
            [10.0, 10.0, 5.0, 10.0]
        );
        assert_eq!(
            border_widths(10.0, split(right, 10)),
            [5.0, 10.0, 10.0, 10.0]
        );
        let odd_left = split(left, 9);
        let odd_right = split(right, 9);
        assert_eq!(
            border_widths(9.0, odd_left)[2] + border_widths(9.0, odd_right)[0],
            9.0
        );
        assert_eq!(
            split(pane(left.rect, true), 10),
            Insets::default(),
            "a float has no neighboring stroke to share"
        );

        let fit = |shared| {
            GridFit {
                rect: SurfaceRect {
                    width: 500,
                    height: 400,
                    ..SurfaceRect::default()
                },
                padding: Insets {
                    left: 10,
                    right: 10,
                    top: 10,
                    bottom: 10,
                },
                balance: PaddingBalance::Equal,
                cell: (10, 16),
                shared,
            }
            .with_shared(shared)
        };
        assert_eq!(fit(split(left, 10)).grid_size(), (48, 23));
        let left_placed = fit(split(left, 10)).place((48, 23), 1.0);
        assert_eq!(
            left_placed.padding,
            Insets {
                left: 12,
                right: 8,
                top: 16,
                bottom: 16,
            }
        );
        let right_placed = fit(split(right, 10)).place((48, 23), 1.0);
        assert_eq!(
            right_placed.padding,
            Insets {
                left: 7,
                right: 13,
                top: 16,
                bottom: 16,
            }
        );
        assert_eq!(left_placed.padding.left - 10, right_placed.padding.left - 5);
        assert_eq!(
            left_placed.padding.right - 5,
            right_placed.padding.right - 10
        );
    }

    #[test]
    fn split_overlay_is_only_drawn_on_inactive_panes() {
        let background = [10, 20, 30];
        let appearance = SplitAppearance {
            unfocused_opacity: 0.5,
            unfocused_fill: None,
        };
        assert_eq!(
            appearance.overlay(false, 2, background),
            Some([10, 20, 30, 128])
        );
        assert_eq!(appearance.overlay(true, 2, background), None);
        assert_eq!(appearance.overlay(false, 1, background), None);
        let explicit = SplitAppearance {
            unfocused_fill: Some([40, 50, 60]),
            ..appearance
        };
        assert_eq!(
            explicit.overlay(false, 2, background),
            Some([40, 50, 60, 128])
        );
        assert_eq!(
            SplitAppearance {
                unfocused_opacity: 1.0,
                ..explicit
            }
            .overlay(false, 2, background),
            None
        );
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
        assert!(!BackdropOptions::for_config(&config).keep_unfocused);
        assert_eq!(
            BackdropOptions::for_config(&config).tint,
            Some([0x28, 0x2C, 0x34])
        );

        config.background_blur = BackgroundBlur::Enabled;
        config.background_blur_unfocused = true;
        config.background_opacity = 0.75;
        config.colors.background = crate::config::color::Color {
            r: 0x10,
            g: 0x20,
            b: 0x30,
        };

        let options = BackdropOptions::for_config(&config);
        assert!(options.enabled);
        assert!(options.keep_unfocused);
        assert!((options.opacity - 0.75).abs() < f32::EPSILON);
        assert_eq!(options.tint, Some([0x10, 0x20, 0x30]));
    }

    #[test]
    fn cell_colors_follow_inverse() {
        let fg = RGB::new(1, 1, 1);
        let bg = RGB::new(2, 2, 2);
        let fixed = RGB::new(9, 9, 9);
        assert_eq!(CellColor::Rgb(fixed).resolve(fg, bg, false), fixed);
        assert_eq!(CellColor::CellForeground.resolve(fg, bg, false), fg);
        assert_eq!(CellColor::CellForeground.resolve(fg, bg, true), bg);
        assert_eq!(CellColor::CellBackground.resolve(fg, bg, false), bg);
        assert_eq!(CellColor::CellBackground.resolve(fg, bg, true), fg);
    }

    #[test]
    fn maps_configuration_to_color_options() {
        use crate::config::color::{BoldColor as ConfigBold, Color, TerminalColor};

        let defaults = ColorConfig::from_config(&Config::default());
        assert_eq!(defaults, ColorConfig::default());

        let mut config = Config::default();
        let red = Color {
            r: 0xFF,
            g: 0,
            b: 0,
        };
        // A fixed cursor color reaches the renderer through the terminal.
        config.colors.cursor_color = Some(TerminalColor::Rgb(red));
        config.colors.cursor_text = Some(TerminalColor::CellBackground);
        config.colors.selection_background = Some(TerminalColor::Rgb(red));
        config.colors.selection_foreground = Some(TerminalColor::CellForeground);
        config.colors.bold_color = Some(ConfigBold::Bright);
        config.faint_opacity = 0.25;
        config.cursor.opacity = 2.0;

        let colors = ColorConfig::from_config(&config);
        assert_eq!(colors.cursor_color, None);
        assert_eq!(colors.cursor_text, Some(CellColor::CellBackground));
        assert_eq!(
            colors.selection_background,
            Some(CellColor::Rgb(RGB::new(0xFF, 0, 0)))
        );
        assert_eq!(colors.selection_foreground, Some(CellColor::CellForeground));
        assert!(matches!(colors.bold, Some(BoldColor::Bright)));
        assert_eq!(colors.faint_opacity, 0.25);
        assert_eq!(colors.cursor_opacity, 1.0);

        config.colors.cursor_color = Some(TerminalColor::CellForeground);
        assert_eq!(
            ColorConfig::from_config(&config).cursor_color,
            Some(CellColor::CellForeground)
        );
    }
}
