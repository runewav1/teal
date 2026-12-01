//! Platform-specific configuration.
//!
//! This ports the `macos-*`, `gtk-*`, and `linux-cgroup-*` fields of Ghostty's
//! `src/config/Config.zig`.
//!
//! # Divergence from Ghostty
//!
//! - Values are stored on every platform. Ghostty parses them everywhere too;
//!   only the consuming runtime is platform-gated.
//! - `gtk-opengl-debug` defaults to `true` in debug builds, matching upstream's
//!   `builtin.mode == .debug`.
//! - `gtk-custom-css` paths are recorded but not loaded.
//! - `macos-option-as-alt` is the `input.OptionAsAlt` enum from Ghostty; Mina
//!   does not consume it yet.

use super::color::{Color, parse_color};
use super::path::PathValue;
use super::value::{ValueError, config_enum};

config_enum! {
    /// The non-native fullscreen mode on macOS.
    ///
    /// Mirrors `Config.NonNativeFullscreen`.
    pub enum NonNativeFullscreen {
        /// Use native fullscreen.
        #[default]
        False = "false",
        /// Use non-native fullscreen, hiding the menu bar.
        True = "true",
        /// Use non-native fullscreen with a visible menu bar.
        VisibleMenu = "visible-menu",
        /// Use non-native fullscreen with padding for the notch.
        PaddedNotch = "padded-notch",
    }
}

config_enum! {
    /// Whether macOS window buttons are visible.
    ///
    /// Mirrors `Config.MacWindowButtons`.
    pub enum MacWindowButtons {
        /// Show the traffic lights.
        #[default]
        Visible = "visible",
        /// Hide the traffic lights.
        Hidden = "hidden",
    }
}

config_enum! {
    /// The macOS titlebar style.
    ///
    /// Mirrors `Config.MacTitlebarStyle`.
    pub enum MacTitlebarStyle {
        /// The native titlebar.
        Native = "native",
        /// A transparent native titlebar.
        #[default]
        Transparent = "transparent",
        /// Tabs integrated into the titlebar.
        Tabs = "tabs",
        /// No titlebar.
        Hidden = "hidden",
    }
}

config_enum! {
    /// Whether the macOS proxy icon is visible.
    ///
    /// Mirrors `Config.MacTitlebarProxyIcon`.
    pub enum MacTitlebarProxyIcon {
        /// Show the proxy icon.
        #[default]
        Visible = "visible",
        /// Hide the proxy icon.
        Hidden = "hidden",
    }
}

config_enum! {
    /// What dropping a file on the macOS dock icon does.
    ///
    /// Mirrors `Config.MacOSDockDropBehavior`.
    pub enum MacosDockDropBehavior {
        /// Open a new tab.
        #[default]
        NewTab = "new-tab",
        /// Open a new window.
        NewWindow = "new-window",
    }
}

config_enum! {
    /// How the macOS option key behaves.
    ///
    /// Mirrors `input.OptionAsAlt`.
    pub enum OptionAsAlt {
        /// Treat option as a compose key.
        #[default]
        False = "false",
        /// Treat option as alt.
        True = "true",
        /// Treat the left option key as alt.
        Left = "left",
        /// Treat the right option key as alt.
        Right = "right",
    }
}

config_enum! {
    /// Whether the macOS application is hidden.
    ///
    /// Mirrors `Config.MacHidden`.
    pub enum MacHidden {
        /// Never hide.
        #[default]
        Never = "never",
        /// Always hide.
        Always = "always",
    }
}

config_enum! {
    /// The macOS application icon style.
    ///
    /// Mirrors `Config.MacAppIcon`.
    pub enum MacAppIcon {
        /// The official icon.
        #[default]
        Official = "official",
        /// Blueprint.
        Blueprint = "blueprint",
        /// Chalkboard.
        Chalkboard = "chalkboard",
        /// Microchip.
        Microchip = "microchip",
        /// Glass.
        Glass = "glass",
        /// Holographic.
        Holographic = "holographic",
        /// Paper.
        Paper = "paper",
        /// Retro.
        Retro = "retro",
        /// X-ray.
        Xray = "xray",
        /// A custom icon file.
        Custom = "custom",
        /// A custom styled icon.
        CustomStyle = "custom-style",
    }
}

config_enum! {
    /// The macOS application icon frame material.
    ///
    /// Mirrors `Config.MacAppIconFrame`.
    pub enum MacAppIconFrame {
        /// Brushed aluminum.
        #[default]
        Aluminum = "aluminum",
        /// Classic beige.
        Beige = "beige",
        /// Glossy dark plastic.
        Plastic = "plastic",
        /// Chrome.
        Chrome = "chrome",
    }
}

config_enum! {
    /// Whether macOS Shortcuts may control the application.
    ///
    /// Mirrors `Config.MacShortcuts`.
    pub enum MacShortcuts {
        /// Allow without asking.
        Allow = "allow",
        /// Deny.
        Deny = "deny",
        /// Ask the user.
        #[default]
        Ask = "ask",
    }
}

config_enum! {
    /// GTK single-instance behavior.
    ///
    /// Mirrors `Config.GtkSingleInstance`.
    pub enum GtkSingleInstance {
        /// Disable single-instance mode.
        False = "false",
        /// Enable single-instance mode.
        True = "true",
        /// Detect from the environment.
        #[default]
        Detect = "detect",
    }
}

config_enum! {
    /// Where GTK tabs are shown.
    ///
    /// Mirrors `Config.GtkTabsLocation`. The removed `hidden` value is handled
    /// as a compatibility alias for `window-show-tab-bar = never`.
    pub enum GtkTabsLocation {
        /// Above the terminal.
        #[default]
        Top = "top",
        /// Below the terminal.
        Bottom = "bottom",
    }
}

config_enum! {
    /// The GTK toolbar style.
    ///
    /// Mirrors `Config.GtkToolbarStyle`.
    pub enum GtkToolbarStyle {
        /// Flat bars.
        Flat = "flat",
        /// Raised bars.
        #[default]
        Raised = "raised",
        /// Raised bars with a border.
        RaisedBorder = "raised-border",
    }
}

config_enum! {
    /// The GTK titlebar style.
    ///
    /// Mirrors `Config.GtkTitlebarStyle`.
    pub enum GtkTitlebarStyle {
        /// A traditional titlebar.
        #[default]
        Native = "native",
        /// Tabs integrated into the titlebar.
        Tabs = "tabs",
    }
}

config_enum! {
    /// When to place terminal processes in systemd cgroups.
    ///
    /// Mirrors `Config.LinuxCgroup`.
    pub enum LinuxCgroup {
        /// Never use cgroups.
        #[default]
        Never = "never",
        /// Always use cgroups.
        Always = "always",
        /// Use cgroups only for single-instance applications.
        SingleInstance = "single-instance",
    }
}

/// A comma-separated list of colors, used by `macos-icon-screen-color`.
///
/// Mirrors `Config.ColorList`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColorList {
    /// Colors from bottom to top.
    pub colors: Vec<Color>,
}

impl ColorList {
    /// Parse up to 64 comma-separated colors. The list is replaced.
    pub fn parse(value: &str) -> Result<Self, ValueError> {
        if value.is_empty() {
            return Err(ValueError::ValueRequired);
        }

        let mut colors = Vec::new();
        for raw in value.split(',') {
            if colors.len() >= 64 {
                return Err(ValueError::InvalidValue);
            }
            let raw = raw.trim_matches([' ', '\t']);
            colors.push(parse_color(raw)?);
        }

        if colors.is_empty() {
            return Err(ValueError::InvalidValue);
        }
        Ok(Self { colors })
    }
}

config_enum! {
    /// The low-level async I/O backend.
    ///
    /// Mirrors `Config.AsyncBackend`. Only Linux has multiple options; other
    /// platforms ignore this value.
    pub enum AsyncBackend {
        /// Choose the best available backend.
        #[default]
        Auto = "auto",
        /// Use epoll.
        Epoll = "epoll",
        /// Use io_uring.
        IoUring = "io_uring",
    }
}

/// macOS, GTK, and Linux options.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlatformConfig {
    /// `macos-non-native-fullscreen`.
    pub macos_non_native_fullscreen: NonNativeFullscreen,
    /// `macos-window-buttons`.
    pub macos_window_buttons: MacWindowButtons,
    /// `macos-titlebar-style`.
    pub macos_titlebar_style: MacTitlebarStyle,
    /// `macos-titlebar-proxy-icon`.
    pub macos_titlebar_proxy_icon: MacTitlebarProxyIcon,
    /// `macos-dock-drop-behavior`.
    pub macos_dock_drop_behavior: MacosDockDropBehavior,
    /// `macos-option-as-alt`.
    pub macos_option_as_alt: Option<OptionAsAlt>,
    /// `macos-window-shadow`.
    pub macos_window_shadow: bool,
    /// `macos-hidden`.
    pub macos_hidden: MacHidden,
    /// `macos-auto-secure-input`.
    pub macos_auto_secure_input: bool,
    /// `macos-secure-input-indication`.
    pub macos_secure_input_indication: bool,
    /// `macos-applescript`.
    pub macos_applescript: bool,
    /// `macos-icon`.
    pub macos_icon: MacAppIcon,
    /// `macos-custom-icon`.
    pub macos_custom_icon: Option<String>,
    /// `macos-icon-frame`.
    pub macos_icon_frame: MacAppIconFrame,
    /// `macos-icon-ghost-color`.
    pub macos_icon_ghost_color: Option<Color>,
    /// `macos-icon-screen-color`.
    pub macos_icon_screen_color: Option<ColorList>,
    /// `macos-shortcuts`.
    pub macos_shortcuts: MacShortcuts,
    /// `linux-cgroup`.
    pub linux_cgroup: LinuxCgroup,
    /// `linux-cgroup-memory-limit`.
    pub linux_cgroup_memory_limit: Option<u64>,
    /// `linux-cgroup-processes-limit`.
    pub linux_cgroup_processes_limit: Option<u64>,
    /// `linux-cgroup-hard-fail`.
    pub linux_cgroup_hard_fail: bool,
    /// `gtk-opengl-debug`.
    pub gtk_opengl_debug: bool,
    /// `gtk-single-instance`.
    pub gtk_single_instance: GtkSingleInstance,
    /// `gtk-titlebar`.
    pub gtk_titlebar: bool,
    /// `gtk-tabs-location`.
    pub gtk_tabs_location: GtkTabsLocation,
    /// `gtk-tabs-inverted`.
    pub gtk_tabs_inverted: bool,
    /// `gtk-titlebar-hide-when-maximized`.
    pub gtk_titlebar_hide_when_maximized: bool,
    /// `gtk-toolbar-style`.
    pub gtk_toolbar_style: GtkToolbarStyle,
    /// `gtk-titlebar-style`.
    pub gtk_titlebar_style: GtkTitlebarStyle,
    /// `gtk-wide-tabs`.
    pub gtk_wide_tabs: bool,
    /// `gtk-horizontal-tab-scroll`.
    pub gtk_horizontal_tab_scroll: bool,
    /// `gtk-custom-css`.
    pub gtk_custom_css: Vec<PathValue>,
    /// `async-backend`.
    pub async_backend: AsyncBackend,
}

impl Default for PlatformConfig {
    fn default() -> Self {
        Self {
            macos_non_native_fullscreen: NonNativeFullscreen::False,
            macos_window_buttons: MacWindowButtons::Visible,
            macos_titlebar_style: MacTitlebarStyle::Transparent,
            macos_titlebar_proxy_icon: MacTitlebarProxyIcon::Visible,
            macos_dock_drop_behavior: MacosDockDropBehavior::NewTab,
            macos_option_as_alt: None,
            macos_window_shadow: true,
            macos_hidden: MacHidden::Never,
            macos_auto_secure_input: true,
            macos_secure_input_indication: true,
            macos_applescript: true,
            macos_icon: MacAppIcon::Official,
            macos_custom_icon: None,
            macos_icon_frame: MacAppIconFrame::Aluminum,
            macos_icon_ghost_color: None,
            macos_icon_screen_color: None,
            macos_shortcuts: MacShortcuts::Ask,
            linux_cgroup: if cfg!(target_os = "linux") {
                LinuxCgroup::SingleInstance
            } else {
                LinuxCgroup::Never
            },
            linux_cgroup_memory_limit: None,
            linux_cgroup_processes_limit: None,
            linux_cgroup_hard_fail: false,
            gtk_opengl_debug: cfg!(debug_assertions),
            gtk_single_instance: GtkSingleInstance::Detect,
            gtk_titlebar: true,
            gtk_tabs_location: GtkTabsLocation::Top,
            gtk_tabs_inverted: false,
            gtk_titlebar_hide_when_maximized: false,
            gtk_toolbar_style: GtkToolbarStyle::Raised,
            gtk_titlebar_style: GtkTitlebarStyle::Native,
            gtk_wide_tabs: true,
            gtk_horizontal_tab_scroll: true,
            gtk_custom_css: Vec::new(),
            async_backend: AsyncBackend::Auto,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Mirrors `Config.ColorList` parsing: whitespace is trimmed and the list
    // is reset on every parse.
    #[test]
    fn parses_color_lists() {
        assert_eq!(
            ColorList::parse("#000000, #FFFFFF"),
            Ok(ColorList {
                colors: vec![
                    Color { r: 0, g: 0, b: 0 },
                    Color {
                        r: 0xFF,
                        g: 0xFF,
                        b: 0xFF
                    }
                ]
            })
        );
        assert_eq!(ColorList::parse(""), Err(ValueError::ValueRequired));
        assert_eq!(ColorList::parse("nope"), Err(ValueError::InvalidValue));
    }

    #[test]
    fn parses_gtk_single_instance() {
        assert_eq!(
            GtkSingleInstance::parse("detect"),
            Ok(GtkSingleInstance::Detect)
        );
        assert_eq!(
            GtkSingleInstance::parse("desktop"),
            Err(ValueError::InvalidValue)
        );
    }
}
