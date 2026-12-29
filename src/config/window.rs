//! Window and background configuration values.
//!
//! This ports the window-related types from Ghostty's `src/config/Config.zig`.
//! Field names drop Ghostty's `window-`/`background-` config prefixes where the
//! section already supplies the context.
//!
//! # Divergence from Ghostty
//!
//! - [`PaddingBalance`] lives here instead of `renderer::size`; the renderer
//!   can reuse this type once it needs balanced padding.
//! - Platform-only window options (`macos-*`, `gtk-*`) live in
//!   [`super::platform`].
//! - `window-width`/`window-height` keep Ghostty's cell units; pixel sizing is
//!   not ported because Ghostty does not have it either.

use super::color::Color;
use super::value::{Duration, ValueError, config_enum, parse_bool, parse_f64, parse_u32};

/// Horizontal or vertical window padding.
///
/// A single value applies to both sides; `left,right` (or `top,bottom`) sets
/// them separately. This mirrors `Config.WindowPadding`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WindowPadding {
    /// Left padding for `window-padding-x`, top padding for
    /// `window-padding-y`.
    pub top_left: u32,
    /// Right padding for `window-padding-x`, bottom padding for
    /// `window-padding-y`.
    pub bottom_right: u32,
}

impl WindowPadding {
    /// Parse `N` or `A,B`.
    pub fn parse(value: Option<&str>) -> Result<Self, ValueError> {
        let value = super::value::required(value)?;
        if let Some((left, right)) = value.split_once(',') {
            return Ok(Self {
                top_left: parse_u32(left)?,
                bottom_right: parse_u32(right)?,
            });
        }
        let value = parse_u32(value)?;
        Ok(Self {
            top_left: value,
            bottom_right: value,
        })
    }
}

/// How leftover space is distributed around the terminal grid.
///
/// This mirrors `renderer.size.PaddingBalance`, with `equal` as Teal's default.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PaddingBalance {
    /// Apply the configured padding as-is.
    False,
    /// Balance, but cap the top padding so the first row does not drift down.
    True,
    /// Center the grid by distributing leftover space equally.
    #[default]
    Equal,
}

impl PaddingBalance {
    /// Parse `false`, `true`, or `equal`.
    pub fn parse(value: Option<&str>) -> Result<Self, ValueError> {
        let value = super::value::required(value)?;
        match value {
            "false" => Ok(Self::False),
            "true" => Ok(Self::True),
            "equal" => Ok(Self::Equal),
            _ => Err(ValueError::InvalidValue),
        }
    }
}

/// Which color fills the padding area.
///
/// This mirrors `Config.WindowPaddingColor`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PaddingColor {
    /// Use the terminal background color.
    #[default]
    Background,
    /// Extend cell backgrounds into the padding.
    Extend,
    /// Extend cell backgrounds even into the top and bottom padding.
    ExtendAlways,
}

impl PaddingColor {
    /// Parse `background`, `extend`, or `extend-always`.
    pub fn parse(value: Option<&str>) -> Result<Self, ValueError> {
        let value = super::value::required(value)?;
        match value {
            "background" => Ok(Self::Background),
            "extend" => Ok(Self::Extend),
            "extend-always" => Ok(Self::ExtendAlways),
            _ => Err(ValueError::InvalidValue),
        }
    }
}

/// Whether the window manager draws decorations.
///
/// This mirrors `Config.WindowDecoration`. `true` and `false` are accepted as
/// aliases for `auto` and `none`, matching upstream.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum WindowDecoration {
    /// No titlebar or borders.
    None,
    /// Let the platform decide.
    #[default]
    Auto,
    /// Prefer client-side decorations.
    Client,
    /// Prefer server-side decorations.
    Server,
}

impl WindowDecoration {
    /// Parse `none`, `auto`, `client`, `server`, `true`, or `false`.
    pub fn parse(value: Option<&str>) -> Result<Self, ValueError> {
        let Some(value) = value else {
            return Ok(Self::Auto);
        };
        match value {
            "none" => Ok(Self::None),
            "auto" => Ok(Self::Auto),
            "client" => Ok(Self::Client),
            "server" => Ok(Self::Server),
            _ => match parse_bool(value) {
                Ok(true) => Ok(Self::Auto),
                Ok(false) => Ok(Self::None),
                Err(err) => Err(err),
            },
        }
    }

    /// Whether Teal draws the window frame instead of the platform.
    ///
    /// On Windows the default (`auto`) is client-side: Teal removes the native
    /// caption and hosts the drag region and controls itself. `server` keeps
    /// the native frame, and `none` is always borderless.
    #[must_use]
    pub const fn client_side(self) -> bool {
        match self {
            Self::None | Self::Client => true,
            Self::Auto => cfg!(windows),
            Self::Server => false,
        }
    }

    /// Whether Teal provides an invisible top drag band for a borderless
    /// window.
    ///
    /// Nothing is drawn in this band; the terminal remains the only visible
    /// surface. `none` deliberately has no drag band, `client` and Windows
    /// `auto` do.
    #[must_use]
    pub const fn client_chrome(self) -> bool {
        match self {
            Self::Client => true,
            Self::Auto => cfg!(windows),
            Self::None | Self::Server => false,
        }
    }
}

/// Native window corner preference on Windows 11.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum WindowCorners {
    #[default]
    Auto,
    Square,
    Round,
    Small,
}

impl WindowCorners {
    pub fn parse(value: Option<&str>) -> Result<Self, ValueError> {
        match super::value::required(value)? {
            "auto" => Ok(Self::Auto),
            "square" => Ok(Self::Square),
            "round" => Ok(Self::Round),
            "small" => Ok(Self::Small),
            _ => Err(ValueError::InvalidValue),
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Square => "square",
            Self::Round => "round",
            Self::Small => "small",
        }
    }
}

/// Which light/dark theme the window chrome follows.
///
/// This mirrors `Config.WindowTheme`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum WindowTheme {
    /// Follow the terminal theme.
    #[default]
    Auto,
    /// Follow the system appearance.
    System,
    /// Always use light chrome.
    Light,
    /// Always use dark chrome.
    Dark,
    /// Use Ghostty's own chrome colors.
    Ghostty,
}

impl WindowTheme {
    /// Parse `auto`, `system`, `light`, `dark`, or `ghostty`.
    pub fn parse(value: Option<&str>) -> Result<Self, ValueError> {
        let value = super::value::required(value)?;
        match value {
            "auto" => Ok(Self::Auto),
            "system" => Ok(Self::System),
            "light" => Ok(Self::Light),
            "dark" => Ok(Self::Dark),
            "ghostty" => Ok(Self::Ghostty),
            _ => Err(ValueError::InvalidValue),
        }
    }
}

/// Whether window state is persisted across runs.
///
/// This mirrors `Config.WindowSaveState`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum WindowSaveState {
    /// Save state only when the platform has a reliable session concept.
    #[default]
    Default,
    /// Never save state.
    Never,
    /// Always save state.
    Always,
}

impl WindowSaveState {
    /// Parse `default`, `never`, or `always`.
    pub fn parse(value: Option<&str>) -> Result<Self, ValueError> {
        let value = super::value::required(value)?;
        match value {
            "default" => Ok(Self::Default),
            "never" => Ok(Self::Never),
            "always" => Ok(Self::Always),
            _ => Err(ValueError::InvalidValue),
        }
    }
}

/// Background blur material.
///
/// This mirrors `Config.BackgroundBlur`. A bare key means `true`, matching
/// upstream's bool emulation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum BackgroundBlur {
    /// No blur.
    #[default]
    Disabled,
    /// Platform default blur.
    Enabled,
    /// macOS glass, regular variant.
    MacosGlassRegular,
    /// macOS glass, clear variant.
    MacosGlassClear,
    /// Explicit radius.
    Radius(u8),
}

impl BackgroundBlur {
    /// Parse a bool, an enum name, or a radius.
    pub fn parse(value: Option<&str>) -> Result<Self, ValueError> {
        let Some(value) = value else {
            return Ok(Self::Enabled);
        };

        if let Ok(value) = parse_bool(value) {
            return Ok(if value { Self::Enabled } else { Self::Disabled });
        }

        match value {
            "macos-glass-regular" => Ok(Self::MacosGlassRegular),
            "macos-glass-clear" => Ok(Self::MacosGlassClear),
            _ => super::value::parse_u32(value)
                .and_then(|value| u8::try_from(value).map_err(|_| ValueError::InvalidValue))
                .map(Self::Radius),
        }
    }

    /// Whether the material implies any blur.
    pub const fn enabled(self) -> bool {
        match self {
            Self::Disabled => false,
            Self::Enabled | Self::MacosGlassRegular | Self::MacosGlassClear => true,
            Self::Radius(radius) => radius > 0,
        }
    }
}

config_enum! {
    /// Whether new windows start in fullscreen.
    ///
    /// Mirrors `Config.Fullscreen`. The non-native variants behave like `true`
    /// outside macOS.
    pub enum Fullscreen {
        /// Start windowed.
        #[default]
        False = "false",
        /// Start in native fullscreen.
        True = "true",
        /// Start in non-native fullscreen.
        NonNative = "non-native",
        /// Start in non-native fullscreen with a visible menu bar.
        NonNativeVisibleMenu = "non-native-visible-menu",
        /// Start in non-native fullscreen with padding for the notch.
        NonNativePaddedNotch = "non-native-padded-notch",
    }
}

config_enum! {
    /// What the window subtitle shows.
    ///
    /// Mirrors `Config.WindowSubtitle`.
    pub enum WindowSubtitle {
        /// No subtitle.
        #[default]
        False = "false",
        /// The working directory.
        WorkingDirectory = "working-directory",
    }
}

config_enum! {
    /// The window color space.
    ///
    /// Mirrors `Config.WindowColorspace`.
    pub enum WindowColorspace {
        /// sRGB.
        #[default]
        Srgb = "srgb",
        /// Display P3.
        DisplayP3 = "display-p3",
    }
}

config_enum! {
    /// Where a new tab is inserted.
    ///
    /// Mirrors `Config.WindowNewTabPosition`.
    pub enum WindowNewTabPosition {
        /// Next to the current tab.
        #[default]
        Current = "current",
        /// At the end of the tab list.
        End = "end",
    }
}

config_enum! {
    /// When the tab bar is shown.
    ///
    /// Mirrors `Config.WindowShowTabBar`.
    pub enum WindowShowTabBar {
        /// Always show the tab bar.
        Always = "always",
        /// Show it when more than one tab exists.
        #[default]
        Auto = "auto",
        /// Never show it.
        Never = "never",
    }
}

config_enum! {
    /// When the split drag handle is shown.
    ///
    /// Mirrors `Config.DragHandle`.
    pub enum DragHandle {
        /// Always show the handle.
        Always = "always",
        /// Show it automatically.
        #[default]
        Auto = "auto",
        /// Never show it.
        Never = "never",
    }
}

config_enum! {
    /// When resize overlays are shown.
    ///
    /// Mirrors `Config.ResizeOverlay`.
    pub enum ResizeOverlay {
        /// Always show the overlay.
        Always = "always",
        /// Never show the overlay.
        Never = "never",
        /// Show it after the first resize.
        #[default]
        AfterFirst = "after-first",
    }
}

config_enum! {
    /// Where the resize overlay appears.
    ///
    /// Mirrors `Config.ResizeOverlayPosition`.
    pub enum ResizeOverlayPosition {
        /// Center.
        #[default]
        Center = "center",
        /// Top left.
        TopLeft = "top-left",
        /// Top center.
        TopCenter = "top-center",
        /// Top right.
        TopRight = "top-right",
        /// Bottom left.
        BottomLeft = "bottom-left",
        /// Bottom center.
        BottomCenter = "bottom-center",
        /// Bottom right.
        BottomRight = "bottom-right",
    }
}

/// Window title, size, decorations, padding, and theme.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowConfig {
    /// `title`. `None` means programs may set the title.
    pub title: Option<String>,
    /// `window-width` in cells; `0` means use the default.
    pub width: u32,
    /// `window-height` in cells; `0` means use the default.
    pub height: u32,
    /// `window-padding-x`.
    pub padding_x: WindowPadding,
    /// `window-padding-y`.
    pub padding_y: WindowPadding,
    /// `window-padding-balance`.
    pub padding_balance: PaddingBalance,
    /// `window-padding-color`.
    pub padding_color: PaddingColor,
    /// `window-decoration`.
    pub decorations: WindowDecoration,
    /// `window-shadow`: native shadow for client-side frames on Windows.
    pub shadow: bool,
    /// `window-corners`: native corner preference.
    pub corners: WindowCorners,
    /// `window-theme`.
    pub theme: WindowTheme,
    /// `window-save-state`.
    pub save_state: WindowSaveState,
    /// `window-inherit-font-size`.
    pub inherit_font_size: bool,
    /// `window-inherit-working-directory`.
    pub inherit_working_directory: bool,
    /// `tab-inherit-working-directory`.
    pub tab_inherit_working_directory: bool,
    /// `split-inherit-working-directory`.
    pub split_inherit_working_directory: bool,
    /// `window-vsync`.
    pub vsync: bool,
    /// `window-title-font-family`.
    pub title_font_family: Option<String>,
    /// `window-subtitle`.
    pub subtitle: WindowSubtitle,
    /// `window-colorspace`.
    pub colorspace: WindowColorspace,
    /// `window-position-x`.
    pub position_x: Option<i16>,
    /// `window-position-y`.
    pub position_y: Option<i16>,
    /// `window-step-resize`.
    pub step_resize: bool,
    /// `window-new-tab-position`.
    pub new_tab_position: WindowNewTabPosition,
    /// `window-show-tab-bar`.
    pub show_tab_bar: WindowShowTabBar,
    /// `window-titlebar-background`.
    pub titlebar_background: Option<Color>,
    /// `window-titlebar-foreground`.
    pub titlebar_foreground: Option<Color>,
    /// `drag-handle`.
    pub drag_handle: DragHandle,
    /// `resize-overlay`.
    pub resize_overlay: ResizeOverlay,
    /// `resize-overlay-position`.
    pub resize_overlay_position: ResizeOverlayPosition,
    /// `resize-overlay-duration`.
    pub resize_overlay_duration: Duration,
    /// `pane:focus-follows-mouse`.
    pub focus_follows_mouse: bool,
    /// `pane:animation-speed`.
    pub pane_animation_speed: PaneAnimationSpeed,
    /// `pane:swap-duration`.
    pub pane_swap_duration: Duration,
    /// `zoom:duration`.
    pub pane_zoom_duration: Duration,
    /// `maximize`.
    pub maximize: bool,
    /// `fullscreen`.
    pub fullscreen: Fullscreen,
}

impl Default for WindowConfig {
    fn default() -> Self {
        Self {
            title: None,
            width: 0,
            height: 0,
            padding_x: WindowPadding {
                top_left: 2,
                bottom_right: 2,
            },
            padding_y: WindowPadding {
                top_left: 2,
                bottom_right: 2,
            },
            padding_balance: PaddingBalance::default(),
            padding_color: PaddingColor::Background,
            decorations: WindowDecoration::Auto,
            shadow: false,
            corners: WindowCorners::Auto,
            theme: WindowTheme::Auto,
            save_state: WindowSaveState::Default,
            inherit_font_size: true,
            inherit_working_directory: true,
            tab_inherit_working_directory: true,
            split_inherit_working_directory: true,
            vsync: true,
            title_font_family: None,
            subtitle: WindowSubtitle::False,
            colorspace: WindowColorspace::Srgb,
            position_x: None,
            position_y: None,
            step_resize: false,
            new_tab_position: WindowNewTabPosition::Current,
            show_tab_bar: WindowShowTabBar::Auto,
            titlebar_background: None,
            titlebar_foreground: None,
            drag_handle: DragHandle::Auto,
            resize_overlay: ResizeOverlay::AfterFirst,
            resize_overlay_position: ResizeOverlayPosition::Center,
            resize_overlay_duration: Duration::from_millis(750),
            focus_follows_mouse: false,
            pane_animation_speed: PaneAnimationSpeed::default(),
            pane_swap_duration: PANE_SWAP_DURATION,
            pane_zoom_duration: PANE_ZOOM_DURATION,
            maximize: false,
            fullscreen: Fullscreen::False,
        }
    }
}

impl WindowConfig {
    /// Clamp values that Ghostty clamps during `Config.finalize`.
    pub fn finalize(&mut self) {
        if self.width > 0 {
            self.width = self.width.max(10);
        }
        if self.height > 0 {
            self.height = self.height.max(4);
        }
    }
}

config_enum! {
    /// Timing preset for pane layout and font zoom transitions.
    pub enum PaneAnimationSpeed {
        Off = "off",
        Fast = "fast",
        #[default]
        Smooth = "smooth",
        Slow = "slow",
    }
}

pub(crate) const PANE_SWAP_DURATION: Duration = Duration::from_millis(150);
pub(crate) const PANE_ZOOM_DURATION: Duration = Duration::from_millis(120);
pub(crate) const MAX_PANE_MOTION_MS: u64 = 500;

pub(crate) fn parse_pane_motion_duration(value: &str) -> Result<Duration, ValueError> {
    let duration = Duration::parse(value)?;
    Ok(Duration::from_nanos(
        duration
            .duration
            .min(Duration::from_millis(MAX_PANE_MOTION_MS).duration),
    ))
}

/// Clamp `background-opacity` to `0.0..=1.0`, preserving non-finite values as
/// `1.0`.
pub const fn clamp_opacity(opacity: f64) -> f64 {
    if opacity.is_finite() {
        opacity.clamp(0.0, 1.0)
    } else {
        1.0
    }
}

/// Parse a `background-opacity` value.
pub fn parse_opacity(value: &str) -> Result<f64, ValueError> {
    parse_f64(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Mirrors `Config.WindowPadding.parseCLI` tests.
    #[test]
    fn parses_window_padding() {
        assert_eq!(
            WindowPadding::parse(Some("100")),
            Ok(WindowPadding {
                top_left: 100,
                bottom_right: 100
            })
        );
        assert_eq!(
            WindowPadding::parse(Some("1, 2")),
            Ok(WindowPadding {
                top_left: 1,
                bottom_right: 2
            })
        );
        assert_eq!(
            WindowPadding::parse(Some(" 100 , 200 ")),
            Ok(WindowPadding {
                top_left: 100,
                bottom_right: 200
            })
        );
        assert_eq!(
            WindowPadding::parse(Some("")),
            Err(ValueError::InvalidValue)
        );
        assert_eq!(WindowPadding::parse(None), Err(ValueError::ValueRequired));
    }

    #[test]
    fn parses_window_decorations() {
        assert_eq!(WindowDecoration::parse(None), Ok(WindowDecoration::Auto));
        assert_eq!(
            WindowDecoration::parse(Some("true")),
            Ok(WindowDecoration::Auto)
        );
        assert_eq!(
            WindowDecoration::parse(Some("false")),
            Ok(WindowDecoration::None)
        );
        assert_eq!(
            WindowDecoration::parse(Some("client")),
            Ok(WindowDecoration::Client)
        );
        assert_eq!(
            WindowDecoration::parse(Some("bogus")),
            Err(ValueError::InvalidValue)
        );
    }

    // Mirrors `Config.BackgroundBlur.parseCLI`.
    #[test]
    fn parses_background_blur() {
        assert_eq!(
            BackgroundBlur::parse(Some("false")),
            Ok(BackgroundBlur::Disabled)
        );
        assert_eq!(
            BackgroundBlur::parse(Some("true")),
            Ok(BackgroundBlur::Enabled)
        );
        assert_eq!(BackgroundBlur::parse(None), Ok(BackgroundBlur::Enabled));
        assert_eq!(
            BackgroundBlur::parse(Some("20")),
            Ok(BackgroundBlur::Radius(20))
        );
        assert_eq!(
            BackgroundBlur::parse(Some("macos-glass-clear")),
            Ok(BackgroundBlur::MacosGlassClear)
        );
        assert_eq!(
            BackgroundBlur::parse(Some("words")),
            Err(ValueError::InvalidValue)
        );
        assert_eq!(
            BackgroundBlur::parse(Some("")),
            Err(ValueError::InvalidValue)
        );
        assert_eq!(
            BackgroundBlur::parse(Some("aaaa")),
            Err(ValueError::InvalidValue)
        );
        assert_eq!(
            BackgroundBlur::parse(Some("420")),
            Err(ValueError::InvalidValue)
        );
    }

    #[test]
    fn clamps_opacity() {
        assert_eq!(clamp_opacity(1.5), 1.0);
        assert_eq!(clamp_opacity(-0.5), 0.0);
        assert_eq!(clamp_opacity(0.85), 0.85);
        assert_eq!(clamp_opacity(f64::NAN), 1.0);
    }

    #[test]
    fn enforces_minimum_window_size() {
        let mut window = WindowConfig {
            width: 1,
            height: 1,
            ..WindowConfig::default()
        };
        window.finalize();
        assert_eq!(window.width, 10);
        assert_eq!(window.height, 4);

        let mut window = WindowConfig::default();
        window.finalize();
        assert_eq!(window.width, 0);
        assert_eq!(window.height, 0);
    }
}
