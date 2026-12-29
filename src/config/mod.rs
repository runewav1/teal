//! Configuration loading and values.
//!
//! This is a port of Ghostty's `src/config/Config.zig`. It covers the entire
//! configuration surface, grouped into modules:
//!
//! - colors, palette, and themes ([`color`])
//! - font families, styles, features, variations, codepoint maps, and metric
//!   adjustments ([`font`])
//! - window title, size, padding, decorations, tabs, and appearance
//!   ([`window`])
//! - keybindings ([`keybind`])
//! - terminal behavior ([`terminal`])
//! - background image and split appearance ([`background`])
//! - quick terminal ([`quick_terminal`])
//! - process, command, notification, bell, and update options ([`app`])
//! - macOS, GTK, and Linux options ([`platform`])
//! - conditional state ([`conditional`])
//! - TOML configuration ([`toml`]), theme syntax and default paths ([`file`])
//!
//! Loading order mirrors Ghostty: defaults, then the default file, then
//! recursive `include` files, then CLI overrides. Themes supply missing colors.
//!
//! # Divergence from Ghostty
//!
//! - TOML paths and CLI overrides address typed application fields directly.
//! - Light/dark theme selection uses [`conditional::State`], initialized from
//!   `TEAL_THEME=light|dark`; the default is dark because Teal has no system
//!   appearance integration yet. [`Config::change_conditional_state`] rebuilds
//!   the configuration and re-reads the variant's theme file.
//! - Theme lookup searches [`file::theme_dirs`]: the user theme directory, the
//!   pre-rebrand user theme directory, and then the installed resources
//!   directory. Windows uses `~/.teal/themes` and `<exe>/resources/themes`;
//!   other platforms keep `TEAL_RESOURCES_DIR/themes` or
//!   `<prefix>/share/teal/themes`. Ghostty ships built-in themes; Teal does
//!   not.
//! - Diagnostics are recoverable: a bad entry is recorded and loading
//!   continues. `Config::load_file` still returns I/O errors, like upstream.

pub mod app;
pub mod background;
mod codec;
pub mod codepoint_map;
pub mod color;
pub mod conditional;
pub mod cursor_trail;
pub mod file;
pub mod font;
pub mod keybind;
pub mod link;
pub mod path;
pub mod platform;
pub(crate) mod profiles;
pub mod quick_terminal;
pub(crate) mod settings;
pub mod terminal;
pub(crate) mod themes;
pub(crate) mod toml;
pub mod value;
pub(crate) mod watch;
pub mod window;

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

use app::AppConfig;
use background::BackgroundConfig;
use color::{BoldColor, Color, Palette, TerminalColor, Theme};
use conditional::{State, Theme as ConditionalTheme};
use font::FontConfig;
use keybind::Keybinds;
use link::LinkPreviews;
use platform::PlatformConfig;
use quick_terminal::QuickTerminalConfig;
use terminal::TerminalConfig;
use window::{BackgroundBlur, WindowConfig};

use self::value::ValueError;

#[test]
fn pane_borders_follow_effective_colors_and_round_trip() {
    let mut config = Config::default();
    config.load_str("[pane.border]\ncolor = 'theme'\nfocused = 'theme'\n", None);
    assert!(config.diagnostics().is_empty());
    let border = |c: &Config, focus| c.background.resolve_border(&c.colors, focus);
    assert_eq!(border(&config, false), Some(Color::new(94, 97, 103)));
    assert_eq!(border(&config, true), Some(config.colors.foreground));
    let formatted = config.format_config();
    assert!(formatted.contains("[pane.border]"));
    let mut copy = Config::default();
    copy.load_str(&formatted, None);
    assert_eq!(copy.background, config.background);
    copy.load_str(
        "colors.background = 'ffffff'\ncolors.foreground = '000000'\ncursor.color = '0066cc'\n",
        None,
    );
    assert_eq!(border(&copy, false), Some(Color::from_u32(0xbfbfbf)));
    assert_eq!(border(&copy, true), Some(Color::from_u32(0x0066cc)));
    copy.background.border_color = None;
    copy.load_str("cursor.color = 'ffffff'\n", None);
    assert_eq!(border(&copy, true), Some(copy.colors.foreground));
    assert_eq!(border(&copy, false), None);
    assert!(copy.diagnostics().is_empty());
}

#[test]
fn pane_interaction_and_cursor_trail_settings_round_trip() {
    let mut config = Config::default();
    config.load_str(
        r#"
        window.inherit_cwd = false
        tab.inherit_cwd = false
        [pane]
        focus_follows_mouse = true
        animation = "slow"
        swap_duration = "2s"
        inherit_cwd = false
        radius = 4
        gap = 7
        divider = "ff0080"
        unfocused_opacity = 0.8
        [pane.border]
        width = 2
        color = "223344"
        focused = "aabbcc"
        [pane.float]
        opacity = 0.3
        radius = 12
        [zoom]
        duration = 0
        scroll = false
        step = 0.25
        [cursor.trail]
        stationary = 3
        decay = [0.4, 0.1]
        threshold = [1, 3]
        color = "ff0080"
        hopping = true
        "#,
        None,
    );
    assert!(
        config.diagnostics().is_empty(),
        "{:?}",
        config.diagnostics()
    );
    assert!(config.window.focus_follows_mouse);
    assert_eq!(
        config.window.pane_animation_speed,
        window::PaneAnimationSpeed::Slow
    );
    assert_eq!(config.window.pane_swap_duration.as_millis(), 500);
    assert_eq!(config.window.pane_zoom_duration.as_millis(), 0);
    assert!(!config.mouse.scroll_to_zoom);
    assert_eq!(config.mouse.scroll_zoom_step, 0.25);
    assert!(!config.window.inherit_working_directory);
    assert!(!config.window.tab_inherit_working_directory);
    assert!(!config.window.split_inherit_working_directory);
    assert_eq!(config.cursor.trail.stationary.as_millis(), 3);
    assert_eq!(config.cursor.trail.decay, (0.4, 0.4));
    assert_eq!(config.cursor.trail.start_threshold, (1, 3));
    assert_eq!(config.cursor.trail.color, Some([255, 0, 128]));
    assert!(config.cursor.trail.terminal_hopping);
    assert_eq!(config.background.floating_pane_opacity, Some(0.3));
    assert_eq!(config.background.floating_pane_corner_radius, 12.0);
    assert_eq!(config.background.radius_px(0.0, 1.5), 6.0);
    assert_eq!(config.background.radius_px(0.5, 1.5), 12.0);
    assert_eq!(config.background.radius_px(1.0, 1.5), 18.0);
    assert_eq!(config.background.gap_px(1.5), 11);
    assert_eq!(config.background.outer_gap_px(1.5), 11);
    assert_eq!(config.background.shared_border_px(1.5), 3);
    config.load_str("pane.outer_gap = 0\n", None);
    assert_eq!(config.background.outer_gap_px(1.5), 0);
    let formatted = config.format_config();
    assert!(formatted.contains("[pane.float]"));
    assert!(formatted.contains("threshold = [1, 3]"));
    let mut copy = Config::default();
    copy.load_str(&formatted, None);
    assert!(copy.diagnostics().is_empty(), "{:?}", copy.diagnostics());
    assert_eq!(copy.window, config.window);
    assert_eq!(copy.mouse, config.mouse);
    assert_eq!(copy.cursor, config.cursor);
    assert_eq!(copy.background, config.background);
    let mut copy = Config::default();
    copy.load_str("pane.gap = 4\n", None);
    assert_eq!(copy.background.outer_gap_px(1.5), 6);
}

/// One location in a configuration source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Origin {
    /// The file being parsed.
    pub path: PathBuf,
    /// 1-based line number.
    pub line: usize,
}

impl fmt::Display for Origin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.path.display(), self.line)
    }
}

/// A recoverable configuration problem.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    /// Where the problem occurred, if it came from a file.
    pub origin: Option<Origin>,
    /// The configuration key, or a synthetic label for file-level problems.
    pub key: String,
    /// Human-readable message.
    pub message: String,
}

impl fmt::Display for Diagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(origin) = &self.origin {
            write!(f, "{origin}:")?;
        }
        if !self.key.is_empty() {
            write!(f, "{}: ", self.key)?;
        } else if self.origin.is_some() {
            f.write_str(" ")?;
        }
        f.write_str(&self.message)
    }
}

/// The terminal cursor style requested by configuration.
///
/// This mirrors `terminal.CursorStyle`. A running program can override it with
/// DECSCUSR.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CursorStyle {
    /// A filled block.
    #[default]
    Block,
    /// A vertical bar.
    Bar,
    /// An underline.
    Underline,
    /// A hollow block.
    BlockHollow,
}

impl CursorStyle {
    /// Parse `block`, `bar`, `underline`, or `block_hollow`.
    pub fn parse(value: &str) -> Result<Self, ValueError> {
        match value {
            "block" => Ok(Self::Block),
            "bar" => Ok(Self::Bar),
            "underline" => Ok(Self::Underline),
            "block_hollow" => Ok(Self::BlockHollow),
            _ => Err(ValueError::InvalidValue),
        }
    }
}

/// Colors used by the terminal and window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Colors {
    /// The default background color.
    pub background: Color,
    /// The default foreground color.
    pub foreground: Color,
    /// The cursor color; `None` chooses a default.
    pub cursor_color: Option<TerminalColor>,
    /// The text color under the cursor; `None` follows the cell.
    pub cursor_text: Option<TerminalColor>,
    /// Selection background; `None` derives it from the foreground.
    pub selection_background: Option<TerminalColor>,
    /// Selection foreground; `None` follows the cell.
    pub selection_foreground: Option<TerminalColor>,
    /// Bold text color; `None` follows the cell.
    pub bold_color: Option<BoldColor>,
    /// The 256-color palette and the indexes the user changed.
    pub palette: Palette,
}

impl Default for Colors {
    fn default() -> Self {
        Self {
            // Ghostty's defaults.
            background: Color {
                r: 0x28,
                g: 0x2C,
                b: 0x34,
            },
            foreground: Color {
                r: 0xFF,
                g: 0xFF,
                b: 0xFF,
            },
            cursor_color: None,
            cursor_text: None,
            selection_background: None,
            selection_foreground: None,
            bold_color: None,
            palette: Palette::default(),
        }
    }
}

/// Cursor appearance defaults.
#[derive(Debug, Clone, PartialEq)]
pub struct CursorConfig {
    /// The default cursor style.
    pub style: CursorStyle,
    /// Cursor opacity, clamped to `0.0..=1.0`.
    pub opacity: f64,
    /// The default blink state; `None` defers to DEC mode 12.
    pub blink: Option<bool>,
    /// Allow clicking the prompt to move the cursor.
    pub click_to_move: bool,
    /// Optional animated terminal cursor trail.
    pub trail: cursor_trail::CursorTrailConfig,
}

impl Default for CursorConfig {
    fn default() -> Self {
        Self {
            style: CursorStyle::Block,
            opacity: 1.0,
            blink: None,
            click_to_move: true,
            trail: cursor_trail::CursorTrailConfig::default(),
        }
    }
}

/// Mouse behavior options.
#[derive(Debug, Clone, PartialEq)]
pub struct MouseConfig {
    /// Hide the pointer while typing.
    pub hide_while_typing: bool,
    /// Whether Ctrl+wheel changes the focused pane's font size.
    pub scroll_to_zoom: bool,
    /// Font size change per Ctrl+wheel notch.
    pub scroll_zoom_step: f32,
    /// Multipliers for touchpad and wheel scrolling.
    pub scroll_multiplier: ScrollMultiplier,
    /// Move the scrollback viewport in physical pixels.
    pub pixel_scroll: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScrollMultiplier {
    pub precise: f64,
    pub discrete: f64,
}

impl Default for MouseConfig {
    fn default() -> Self {
        Self {
            hide_while_typing: false,
            scroll_to_zoom: true,
            scroll_zoom_step: 1.0,
            scroll_multiplier: ScrollMultiplier {
                precise: 1.0,
                discrete: 3.0,
            },
            pixel_scroll: false,
        }
    }
}

impl MouseConfig {
    pub(crate) const fn pixel_scroll_enabled(&self) -> bool {
        self.pixel_scroll
    }
}

/// The effective configuration.
#[derive(Debug, Clone)]
pub struct Config {
    /// The configured theme, if any.
    pub theme: Option<Theme>,
    /// Color options.
    pub colors: Colors,
    /// Font options.
    pub font: FontConfig,
    /// Window options.
    pub window: WindowConfig,
    /// Cursor options.
    pub cursor: CursorConfig,
    /// Mouse options that the input layer reads directly.
    pub mouse: MouseConfig,
    /// Terminal behavior options.
    pub terminal: TerminalConfig,
    /// Background image and split appearance options.
    pub background: BackgroundConfig,
    /// Quick terminal options.
    pub quick_terminal: QuickTerminalConfig,
    /// Process, command, notification, and update options.
    pub app: AppConfig,
    /// Platform-specific options.
    pub platform: PlatformConfig,
    /// `background-opacity`, clamped to `0.0..=1.0`.
    pub background_opacity: f64,
    /// `background-blur`.
    pub background_blur: BackgroundBlur,
    /// `background-blur-unfocused`: keep the blur material while the window is
    /// unfocused. Off by default because DWM stops rendering the blur for
    /// inactive windows, which saves GPU work.
    pub background_blur_unfocused: bool,
    /// `faint-opacity`, clamped to `0.0..=1.0`.
    pub faint_opacity: f64,
    /// `palette-generate`.
    pub palette_generate: bool,
    /// `palette-harmonious`.
    pub palette_harmonious: bool,
    /// `link-url`: detect URLs and paths in terminal text.
    pub link_url: bool,
    /// `link-osc8`.
    pub link_osc8: bool,
    /// `link-previews`.
    pub link_previews: LinkPreviews,
    /// `key-remap` entries, stored verbatim until the input layer consumes
    /// them.
    pub key_remap: Vec<String>,
    /// `input` entries, stored verbatim.
    pub input: Vec<String>,
    /// Keybindings, including platform defaults.
    pub keybinds: Keybinds,

    diagnostics: Vec<Diagnostic>,
    user_colors: Option<Box<Colors>>,
    explicit_background: bool,
    explicit_foreground: bool,
    includes: Vec<path::PathValue>,
    loaded_paths: std::collections::HashSet<PathBuf>,
    sources: std::collections::HashMap<PathBuf, file::SourceStamp>,
    theme_loaded: bool,
    conditional_state: State,
    conditional_theme: bool,
    /// Successful `--key[=value]` CLI overrides, replayed by [`Self::reload`].
    cli_args: Vec<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            theme: None,
            colors: Colors::default(),
            font: FontConfig::default(),
            window: WindowConfig::default(),
            cursor: CursorConfig::default(),
            mouse: MouseConfig::default(),
            terminal: TerminalConfig::default(),
            background: BackgroundConfig::default(),
            quick_terminal: QuickTerminalConfig::default(),
            app: AppConfig::default(),
            platform: PlatformConfig::default(),
            background_opacity: 1.0,
            background_blur: BackgroundBlur::Disabled,
            background_blur_unfocused: false,
            faint_opacity: 0.5,
            palette_generate: false,
            palette_harmonious: false,
            link_url: true,
            link_osc8: true,
            link_previews: LinkPreviews::True,
            key_remap: Vec::new(),
            input: Vec::new(),
            keybinds: Keybinds::default(),
            diagnostics: Vec::new(),
            user_colors: None,
            explicit_background: false,
            explicit_foreground: false,
            includes: Vec::new(),
            loaded_paths: std::collections::HashSet::new(),
            sources: std::collections::HashMap::new(),
            theme_loaded: false,
            conditional_state: State {
                theme: ConditionalTheme::from_env(),
                ..State::default()
            },
            conditional_theme: false,
            cli_args: Vec::new(),
        }
    }
}

impl Config {
    /// Load the default configuration and finalize it.
    #[must_use]
    pub fn load() -> Self {
        Self::load_with_cli_args(&[])
    }

    /// Read the files and command-line overrides before resolving the final theme.
    #[must_use]
    pub fn load_with_cli_args(args: &[String]) -> Self {
        let mut config = Self::default();
        config.load_default_files();
        config.load_pending_includes();
        config.load_cli_args(args);
        config.load_pending_includes();
        config.finalize();
        config
    }

    /// Load the file at [`file::default_path`], if it exists.
    ///
    /// A missing file is not an error; other I/O errors are recorded as
    /// diagnostics. `TEAL_CONFIG` overrides the location.
    pub fn load_default_files(&mut self) {
        let Some(path) = file::default_path() else {
            return;
        };
        match self.load_file(&path) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => self.push_diagnostic(
                None,
                "config.toml",
                format!("error opening {}: {err}", path.display()),
            ),
        }
    }

    /// Load a configuration file.
    ///
    /// The file is loaded but not finalized. `include` entries are queued;
    /// call [`Self::load_pending_includes`], then [`Self::finalize`], after all
    /// sources are loaded.
    pub fn load_file(&mut self, path: &Path) -> io::Result<()> {
        let path = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
        debug!(Config, "reading {}", path.display());
        self.record_source(&path);
        self.load_toml(&file::read(&path)?, &path);
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn load_str(&mut self, source: &str, origin: Option<&Path>) {
        self.load_toml(source, origin.unwrap_or(Path::new("config.toml")));
    }

    /// Load all pending TOML includes, recursively.
    ///
    /// Each unique file is loaded at most once. Repeating a path is reported as
    /// a cycle. Optional (`?path`) files may be missing.
    pub fn load_pending_includes(&mut self) {
        let mut index = 0;
        while index < self.includes.len() {
            let include = self.includes[index].clone();
            index += 1;

            let path = include.path().to_path_buf();
            if !self.loaded_paths.insert(path.clone()) {
                self.push_diagnostic(
                    None,
                    "include",
                    format!("cycle detected: {}", path.display()),
                );
                continue;
            }

            match self.load_file(&path) {
                Ok(()) => {}
                Err(err) => {
                    if include.is_optional() && err.kind() == io::ErrorKind::NotFound {
                        continue;
                    }
                    self.push_diagnostic(
                        None,
                        "include",
                        format!("error opening {}: {err}", path.display()),
                    );
                }
            }
        }
        self.includes.clear();
    }

    /// Apply clamping and load the theme overlay.
    ///
    /// Only colors need to be restored when changing the theme variant.
    pub fn finalize(&mut self) {
        if self.theme_loaded {
            self.clamp();
            return;
        }
        self.theme_loaded = true;

        if let Some(theme) = self.theme.clone() {
            let variant = self.conditional_state.theme;
            let name = match variant {
                ConditionalTheme::Light => theme.light.clone(),
                ConditionalTheme::Dark => theme.dark.clone(),
            };

            if theme.light != theme.dark {
                self.conditional_theme = true;
            }

            let path = theme_candidates(&name).into_iter().find(|path| {
                // Watch higher-priority candidates too, in case a user theme
                // is created over a resource theme or a missing theme appears.
                self.record_source(path);
                path.is_file()
            });
            match path {
                Some(path) => {
                    debug!(Config, "theme {name} from {}", path.display());
                    self.user_colors = Some(Box::new(self.colors.clone()));
                    if let Err(err) = self.load_theme(&path) {
                        self.push_diagnostic(
                            None,
                            "appearance.theme",
                            format!("error opening {}: {err}", path.display()),
                        );
                    }
                }
                None => self.push_diagnostic(
                    None,
                    "appearance.theme",
                    format!("theme not found: {name}"),
                ),
            }
        }

        self.clamp();
    }

    /// Rebuild the configuration for a new conditional state.
    ///
    /// Returns `None` when the new state cannot affect this configuration,
    /// matching upstream's `changeConditionalState`. Unlike upstream, the
    /// light/dark theme file for the new state is re-read so switching
    /// appearance loads the other theme.
    #[must_use]
    pub fn change_conditional_state(&self, new: State) -> Option<Self> {
        let relevant = self.conditional_theme && self.conditional_state.theme != new.theme;
        if !relevant {
            return None;
        }

        let mut config = self.clone();
        config.conditional_state = new;
        config.reset_theme();
        config.finalize();
        Some(config)
    }

    /// The conditional state this configuration was built with.
    #[must_use]
    pub const fn conditional_state(&self) -> State {
        self.conditional_state
    }

    /// Recoverable problems found while loading.
    #[must_use]
    pub fn diagnostics(&self) -> &[Diagnostic] {
        &self.diagnostics
    }

    /// Apply one CLI override such as `--font.size=14` or `--font.thicken`.
    ///
    /// Only the `--key` / `--key=value` form is accepted, matching Ghostty's
    /// CLI. Special arguments (`-e`, `+<command>`, `--help`) belong to the CLI
    /// layer and are not handled here. Problems are recorded as diagnostics.
    pub fn apply_cli_arg(&mut self, arg: &str) {
        let Some(rest) = arg.strip_prefix("--") else {
            self.push_diagnostic(None, arg, "invalid field");
            return;
        };

        let (key, value) = match rest.split_once('=') {
            Some((key, value)) => (key, Some(value)),
            None => (rest, None),
        };

        let value = match value {
            Some(raw) => raw
                .parse::<toml_edit::Value>()
                .unwrap_or_else(|_| raw.into()),
            None => true.into(),
        };
        match self.set_value(key, &value, Path::new(".")) {
            Ok(()) => self.cli_args.push(arg.to_owned()),
            Err(err) => self.push_diagnostic(None, key, err.to_string()),
        }
    }

    /// Apply a sequence of CLI overrides.
    pub fn load_cli_args<I, S>(&mut self, args: I)
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        for arg in args {
            self.apply_cli_arg(arg.as_ref());
        }
    }

    /// Format effective changes from the defaults as TOML.
    #[must_use]
    pub fn format_config(&self) -> String {
        let mut defaults = Self::default();
        defaults.finalize();
        toml::format(self, &defaults, toml::Mode::ChangesOnly).to_string()
    }

    /// Reload the configuration from disk, preserving CLI overrides.
    ///
    /// After re-reading files and themes, apply the original `--key[=value]`
    /// arguments again so they take precedence over file values.
    pub fn reload(&mut self) {
        *self = self.reloaded();
    }

    /// Load a prospective config without changing the running configuration.
    pub(crate) fn reloaded(&self) -> Self {
        Self::load_with_cli_args(&self.cli_args)
    }

    pub(crate) fn source_paths(&self) -> impl Iterator<Item = &Path> {
        self.sources.keys().map(PathBuf::as_path)
    }

    pub(crate) fn sources_changed(&self) -> bool {
        self.sources
            .iter()
            .any(|(path, stamp)| file::SourceStamp::read(path) != *stamp)
    }

    fn record_source(&mut self, path: &Path) {
        self.sources
            .entry(path.to_path_buf())
            .or_insert_with(|| file::SourceStamp::read(path));
    }

    fn reset_theme(&mut self) {
        if let Some(colors) = self.user_colors.take() {
            self.colors = *colors;
        }
        self.theme_loaded = false;
        self.conditional_theme = false;
    }

    fn clamp(&mut self) {
        self.font.finalize();
        self.window.finalize();
        self.terminal.finalize();
        self.background.finalize();
        self.app.finalize();
        self.background_opacity = window::clamp_opacity(self.background_opacity);
        self.cursor.opacity = window::clamp_opacity(self.cursor.opacity);
        self.faint_opacity = window::clamp_opacity(self.faint_opacity);
        self.mouse.scroll_multiplier.precise =
            self.mouse.scroll_multiplier.precise.clamp(0.01, 10_000.0);
        self.mouse.scroll_multiplier.discrete =
            self.mouse.scroll_multiplier.discrete.clamp(0.01, 10_000.0);
    }

    fn push_diagnostic(&mut self, origin: Option<Origin>, key: &str, message: impl Into<String>) {
        self.diagnostics.push(Diagnostic {
            origin,
            key: key.to_owned(),
            message: message.into(),
        });
    }
}

fn theme_candidates(name: &str) -> Vec<PathBuf> {
    let expanded = if let Some(rest) = name.strip_prefix("~/") {
        path::home_dir()
            .map(|home| home.join(rest).to_string_lossy().into_owned())
            .unwrap_or_else(|| name.to_owned())
    } else if let Some(rest) = name.strip_prefix("~\\") {
        path::home_dir()
            .map(|home| home.join(rest).to_string_lossy().into_owned())
            .unwrap_or_else(|| name.to_owned())
    } else {
        name.to_owned()
    };

    let path = Path::new(&expanded);
    if path.is_absolute() {
        return vec![path.to_path_buf()];
    }

    // Upstream rejects relative paths containing separators so a theme name is
    // always resolved through the theme directories.
    if expanded.contains('/') || expanded.contains('\\') {
        return Vec::new();
    }

    file::theme_dirs()
        .into_iter()
        .map(|dir| dir.join(&expanded))
        .collect()
}

/// Parse `mouse-scroll-multiplier` as `precision:N,discrete:N` or a bare number
/// applied to both, matching upstream.
fn parse_scroll_multiplier(
    value: &str,
    default_precise: f64,
    default_discrete: f64,
) -> Result<(f64, f64), ValueError> {
    let value = value.trim_matches([' ', '\t']);
    if value.is_empty() {
        return Err(ValueError::InvalidValue);
    }

    // A bare number applies to both axes. Upstream tries the inline struct
    // syntax first and falls back only when the whole value has no field.
    if !value.contains(':') {
        let both = value::parse_f64(value)?;
        return Ok((both, both));
    }

    let mut precise = default_precise;
    let mut discrete = default_discrete;
    for part in value::split_comma(value) {
        let (key, value) = part.split_once(':').ok_or(ValueError::InvalidValue)?;
        match key.trim() {
            "precision" => precise = value::parse_f64(value)?,
            "discrete" => discrete = value::parse_f64(value)?,
            _ => return Err(ValueError::InvalidValue),
        }
    }

    Ok((precise, discrete))
}

#[cfg(test)]
mod tests {
    use super::*;

    // Mirrors `Config.loadReader`'s "handle bom in config files" test.
    #[test]
    fn handles_utf8_bom() {
        for source in ["\u{feff}window.padding.x = 5\n", "window.padding.x = 5\n"] {
            let mut config = Config::default();
            config.load_str(source, Some(Path::new("/tmp/teal-config/config")));
            config.finalize();
            assert!(
                config.diagnostics().is_empty(),
                "{:?}",
                config.diagnostics()
            );
            assert_eq!(config.window.padding_x.top_left, 5);
        }
    }

    #[test]
    fn padding_balance_defaults_to_equal_and_can_be_overridden() {
        use window::PaddingBalance;

        let mut config = Config::default();
        assert_eq!(config.window.padding_balance, PaddingBalance::Equal);

        config.load_str("window.padding.balance = false\n", None);
        assert_eq!(config.window.padding_balance, PaddingBalance::False);

        config.load_str("window.padding.balance = true\n", None);
        assert_eq!(config.window.padding_balance, PaddingBalance::True);

        config.load_str("window.padding.balance = 'equal'\n", None);
        assert_eq!(config.window.padding_balance, PaddingBalance::Equal);
        assert!(config.diagnostics().is_empty());
    }

    #[test]
    fn pixel_scroll_enabled_follows_the_config_value() {
        let mut config = Config::default();
        assert!(!config.mouse.pixel_scroll_enabled());
        config.load_str("scrollback.pixel_scroll = true\n", None);
        assert!(config.mouse.pixel_scroll_enabled());
    }

    #[test]
    fn window_effects_are_independent_and_resettable() {
        let mut config = Config::default();
        assert!(!config.window.shadow);
        for corners in ["auto", "round", "square", "small"] {
            config.load_str(
                &format!("window.shadow = true\nwindow.corners = '{corners}'\n"),
                None,
            );
            assert!(config.diagnostics().is_empty());
            assert!(config.window.shadow);
            assert_eq!(config.window.corners.as_str(), corners);
        }
        config.load_str("window.shadow = false\nwindow.corners = 'auto'\n", None);
        assert!(!config.window.shadow);
        assert_eq!(config.window.corners, window::WindowCorners::Auto);
        config.load_str("window.corners = 'invalid'\n", None);
        assert_eq!(config.diagnostics().len(), 1);
    }

    #[test]
    fn parses_ported_sections() {
        let mut config = Config::default();
        config.load_str(
            r#"
colors.background = '#101010'
colors.foreground = 'white'
font.family = ['Iosevka', 'JetBrains Mono']
font.size = 14
window.padding.x = [4,8]
window.padding.balance = 'equal'
window.decoration = false
keys.'ctrl+shift+x' = 'ignore'
colors.palette = ['0=#112233']
"#,
            None,
        );
        config.finalize();

        assert!(
            config.diagnostics().is_empty(),
            "{:?}",
            config.diagnostics()
        );
        assert_eq!(
            config.colors.background,
            Color {
                r: 0x10,
                g: 0x10,
                b: 0x10
            }
        );
        assert_eq!(config.font.family, ["Iosevka", "JetBrains Mono"]);
        assert_eq!(config.font.size, 14.0);
        assert_eq!(
            config.window.padding_x,
            window::WindowPadding {
                top_left: 4,
                bottom_right: 8
            }
        );
        assert_eq!(config.window.decorations, window::WindowDecoration::None);
        assert_eq!(config.colors.palette.colors[0].r, 0x11);
    }

    #[test]
    fn reports_unknown_fields() {
        let mut config = Config::default();
        config.load_str("not-a-real-option = 1\n", None);
        assert_eq!(config.diagnostics().len(), 1);
        assert_eq!(config.diagnostics()[0].message, "unknown field");
    }

    #[test]
    fn ligatures_are_opt_in_and_features_keep_their_entries() {
        let mut config = Config::default();
        config.load_str("", None);
        assert!(!config.font.ligatures, "ligatures must default to off");

        let mut config = Config::default();
        config.load_str(
            "font.ligatures = true\nfont.features = ['calt', '-liga,ss01']\n",
            None,
        );
        config.finalize();
        assert!(config.font.ligatures);
        assert_eq!(config.font.feature, ["calt", "-liga,ss01"]);
        let formatted = config.format_config();
        assert!(formatted.contains("ligatures = true"));
        assert!(formatted.contains(r#"features = ["calt", "-liga,ss01"]"#));

        let mut config = Config::default();
        config.load_str("font.ligatures = false\n", None);
        assert!(!config.font.ligatures);
    }

    #[test]
    fn clamps_opacity_in_finalize() {
        let mut config = Config::default();
        config.load_str("appearance.opacity = 2.0\ncursor.opacity = -1\n", None);
        config.finalize();
        assert_eq!(config.background_opacity, 1.0);
        assert_eq!(config.cursor.opacity, 0.0);
    }

    #[test]
    fn parses_background_blur_unfocused() {
        let mut config = Config::default();
        config.load_str(
            "appearance.blur = true\nappearance.blur_unfocused = true\n",
            None,
        );
        assert!(config.background_blur.enabled());
        assert!(config.background_blur_unfocused);

        // A bare key means true, matching the boolean flag form.
        let mut config = Config::default();
        config.apply_cli_arg("--appearance.blur_unfocused");
        assert!(config.background_blur_unfocused);

        config.load_str("appearance.blur_unfocused = false\n", None);
        assert!(!config.background_blur_unfocused);
    }

    // Mirrors `Config.MouseScrollMultiplier` "parse".
    #[test]
    fn parses_mouse_scroll_multiplier() {
        let epsilon = 0.00001;

        let (precise, discrete) = parse_scroll_multiplier("3", 0.1, 3.0).unwrap();
        assert!((precise - 3.0).abs() < epsilon);
        assert!((discrete - 3.0).abs() < epsilon);

        let (precise, discrete) = parse_scroll_multiplier("precision:1", 0.1, 3.0).unwrap();
        assert!((precise - 1.0).abs() < epsilon);
        assert!((discrete - 3.0).abs() < epsilon);

        let (precise, discrete) = parse_scroll_multiplier("discrete:5", 0.1, 3.0).unwrap();
        assert!((precise - 0.1).abs() < epsilon);
        assert!((discrete - 5.0).abs() < epsilon);

        let (precise, discrete) =
            parse_scroll_multiplier("precision:3,discrete:7", 0.1, 3.0).unwrap();
        assert!((precise - 3.0).abs() < epsilon);
        assert!((discrete - 7.0).abs() < epsilon);

        let (precise, discrete) =
            parse_scroll_multiplier("discrete:8,precision:6", 0.1, 3.0).unwrap();
        assert!((precise - 6.0).abs() < epsilon);
        assert!((discrete - 8.0).abs() < epsilon);

        assert_eq!(
            parse_scroll_multiplier("foo:1", 1.0, 3.0),
            Err(ValueError::InvalidValue)
        );
        assert_eq!(
            parse_scroll_multiplier("precision:bar", 1.0, 3.0),
            Err(ValueError::InvalidValue)
        );
        assert_eq!(
            parse_scroll_multiplier("precision:1,discrete:3,foo:5", 1.0, 3.0),
            Err(ValueError::InvalidValue)
        );
        assert_eq!(
            parse_scroll_multiplier("precision:1,,discrete:3", 1.0, 3.0),
            Err(ValueError::InvalidValue)
        );
        assert_eq!(
            parse_scroll_multiplier(",precision:1,discrete:3", 1.0, 3.0),
            Err(ValueError::InvalidValue)
        );
    }

    // Mirrors "changeConditionalState ignores irrelevant changes".
    #[test]
    fn change_conditional_state_ignores_irrelevant_changes() {
        let mut config = Config::default();
        config.load_str("appearance.theme = 'foo'\n", None);
        config.finalize();

        assert!(
            config
                .change_conditional_state(State {
                    theme: ConditionalTheme::Dark,
                    ..State::default()
                })
                .is_none()
        );
    }

    // Mirrors "changeConditionalState applies relevant changes".
    #[test]
    fn change_conditional_state_applies_relevant_changes() {
        let mut config = Config {
            conditional_state: State {
                theme: ConditionalTheme::Light,
                ..State::default()
            },
            ..Config::default()
        };
        config.load_str("appearance.theme = 'light:foo,dark:bar'\n", None);
        config.finalize();

        let config = config
            .change_conditional_state(State {
                theme: ConditionalTheme::Dark,
                ..State::default()
            })
            .expect("conditional theme should be relevant");
        assert_eq!(config.conditional_state().theme, ConditionalTheme::Dark);
    }

    #[test]
    fn invalid_toml_does_not_partially_apply() {
        let mut config = Config::default();
        config.load_str(
            "font.size = 20\nfont.thicken = true\nfont.family = ['Test']\nfont.size =\n",
            None,
        );
        config.finalize();

        assert_eq!(config.diagnostics().len(), 1);
        assert_eq!(config.font.size, FontConfig::default().size);
        assert!(!config.font.thicken);
        assert!(config.font.family.is_empty());
    }

    #[test]
    fn optional_boolean_distinguishes_absent_from_false() {
        let mut config = Config::default();

        assert_eq!(config.cursor.blink, None);
        config.load_str("cursor.blink = true\n", None);
        assert_eq!(config.cursor.blink, Some(true));

        config.load_str("cursor.blink = false\n", None);
        assert_eq!(config.cursor.blink, Some(false));
    }
}
