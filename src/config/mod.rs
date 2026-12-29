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
//! recursive `include` files, then themes (as a base with the user's
//! configuration replayed on top), then `finalize` clamping.
//!
//! # Divergence from Ghostty
//!
//! - There is no arena allocator and no comptime field dispatch. Values are
//!   owned `String`s and keys are dispatched in `Config::apply_key`.
//! - TOML paths and CLI overrides share the field validators used by themes.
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
//! - An empty value resets repeatable lists, optional values, and most scalar
//!   fields to their declared default. A few verbatim keys (`key-remap`,
//!   `input`) only clear their list.
//! - `window-padding-x` and `window-padding-y` reuse one
//!   [`window::WindowPadding`] type; Ghostty names the fields
//!   `top_left`/`bottom_right` for both.
//! - `link`, `key-remap`, and `input` are recorded but
//!   not interpreted. `link` reports `not implemented`, matching upstream's
//!   current parser. The other three are stored verbatim for a future input
//!   layer.
//! - `_xdg-terminal-exec` is an internal field in Ghostty that its parser
//!   skips, so it is not accepted here either.

pub mod app;
pub mod background;
pub mod codepoint_map;
pub mod color;
pub mod conditional;
pub mod cursor_trail;
pub mod file;
pub mod font;
pub mod formatter;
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

use self::value::{Limit, ValueError};

/// Resolve renamed keys before parsing or looking up formatted output.
pub(crate) fn canonical_key(key: &str) -> &str {
    match key {
        "focus-follows-mouse" => "pane:focus-follows-mouse",
        "pane-animation-speed" => "pane:animation-speed",
        "pane-swap-duration" => "pane:swap-duration",
        "floating-pane-opacity" => "pane:float-opacity",
        "floating-pane-blur" => "pane:float-blur",
        "floating-pane-corner-radius" => "pane:float-corner-radius",
        "unfocused-split-opacity" => "pane:unfocused-opacity",
        "unfocused-split-fill" => "pane:unfocused-fill",
        "split-divider-color" => "pane:divider-color",
        "split-preserve-zoom" => "pane:preserve-zoom",
        "pane-zoom-duration" => "zoom:duration",
        "scroll-to-zoom" => "zoom:scroll-to-zoom",
        "scroll-zoom-step" => "zoom:step",
        "cursor-trail" => "cursor-trail:stationary",
        "cursor-trail-decay" => "cursor-trail:decay",
        "cursor-trail-start-threshold" => "cursor-trail:start-threshold",
        "cursor-trail-color" => "cursor-trail:color",
        "cursor-trail-terminal-hopping" => "cursor-trail:terminal-hopping",
        _ => key,
    }
}

#[test]
fn pane_borders_follow_effective_colors_and_round_trip() {
    let mut config = Config::default();
    config.load_str(
        "pane:border-color = theme\npane:focus-border-color = theme\n",
        None,
    );
    assert!(config.diagnostics().is_empty());
    let border = |c: &Config, focus| c.background.resolve_border(&c.colors, focus);
    assert_eq!(border(&config, false), Some(Color::new(94, 97, 103)));
    assert_eq!(border(&config, true), Some(config.colors.foreground));
    let formatted = formatter::format(&config);
    assert!(formatted.contains("pane:border-color = theme"));
    assert!(formatted.contains("pane:focus-border-color = theme"));
    let mut copy = Config::default();
    copy.load_str(&formatted, None);
    assert_eq!(copy.background, config.background);
    copy.load_str(
        "background = ffffff\nforeground = 000000\ncursor-color = 0066cc\n",
        None,
    );
    assert_eq!(border(&copy, false), Some(Color::from_u32(0xbfbfbf)));
    assert_eq!(border(&copy, true), Some(Color::from_u32(0x0066cc)));
    copy.load_str("cursor-color = ffffff\npane:border-color =\n", None);
    assert_eq!(border(&copy, true), Some(copy.colors.foreground));
    assert_eq!(border(&copy, false), None);
    assert!(copy.diagnostics().is_empty());
}

#[test]
fn pane_interaction_and_cursor_trail_settings_round_trip() {
    let mut config = Config::default();
    config.load_str(
        "focus-follows-mouse = true\npane-animation-speed = slow\n\
         pane-swap-duration = 2s\npane-zoom-duration = 0\n\
         scroll-to-zoom = false\nscroll-zoom-step = 0.25\ncursor-trail = 3\n\
         cursor-trail-decay = 0.4 0.1\ncursor-trail-start-threshold = 1,3\n\
         cursor-trail-color = ff0080\ncursor-trail-terminal-hopping = true\n\
         floating-pane-opacity = 0.5\npane:float-opacity = 0.3\n\
         floating-pane-corner-radius = 12\npane:corner-radius = 4\npane:gap = 7\n\
         pane:border-width = 2\npane:border-color = 223344\npane:focus-border-color = aabbcc\n\
         split-divider-color = ff0080\nunfocused-split-opacity = 0.8\n\
         window-inherit-working-directory = false\n\
         tab-inherit-working-directory = false\n\
         split-inherit-working-directory = false\n",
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
    config.load_str("pane:outer-gap = 0\n", None);
    assert_eq!(config.background.outer_gap_px(1.5), 0);
    let formatted = formatter::format(&config);
    assert!(formatted.contains("pane:float-opacity = 0.3"));
    assert!(formatted.contains("pane:float-corner-radius = 12"));
    assert!(formatted.contains("pane:corner-radius = 4"));
    assert!(formatted.contains("pane:gap = 7"));
    assert!(formatted.contains("pane:outer-gap = 0"));
    assert!(formatted.contains("zoom:step = 0.25"));
    assert!(formatted.contains("cursor-trail:stationary = 3ms"));
    assert!(formatted.contains("window-inherit-working-directory = false"));
    assert!(formatted.contains("tab-inherit-working-directory = false"));
    assert!(formatted.contains("split-inherit-working-directory = false"));
    assert!(!formatted.contains("floating-pane-opacity"));
    let mut copy = Config::default();
    copy.load_str(&formatted, None);
    assert!(copy.diagnostics().is_empty(), "{:?}", copy.diagnostics());
    assert_eq!(copy.window, config.window);
    assert_eq!(copy.mouse, config.mouse);
    assert_eq!(copy.cursor, config.cursor);
    assert_eq!(copy.background, config.background);
    copy.load_str("pane:outer-gap =\npane:gap = 4\n", None);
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
    /// Multiplier for precise (touchpad) scroll deltas.
    pub scroll_multiplier_precise: f64,
    /// Multiplier for discrete wheel notches.
    pub scroll_multiplier_discrete: f64,
    /// Move the scrollback viewport in physical pixels.
    pub pixel_scroll: bool,
}

impl Default for MouseConfig {
    fn default() -> Self {
        Self {
            hide_while_typing: false,
            scroll_to_zoom: true,
            scroll_zoom_step: 1.0,
            scroll_multiplier_precise: 1.0,
            scroll_multiplier_discrete: 3.0,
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
    replay: Vec<Entry>,
    includes: Vec<path::PathValue>,
    loaded_paths: std::collections::HashSet<PathBuf>,
    sources: std::collections::HashMap<PathBuf, file::SourceStamp>,
    theme_loaded: bool,
    conditional_state: State,
    conditional_theme: bool,
    theme_condition: Option<ConditionalTheme>,
    /// True when recorded entries have not been applied yet (conditional
    /// rebuilds), so `finalize` must apply them even without a theme.
    pending_replay: bool,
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
            replay: Vec::new(),
            includes: Vec::new(),
            loaded_paths: std::collections::HashSet::new(),
            sources: std::collections::HashMap::new(),
            theme_loaded: false,
            conditional_state: State {
                theme: ConditionalTheme::from_env(),
                ..State::default()
            },
            conditional_theme: false,
            theme_condition: None,
            pending_replay: false,
            cli_args: Vec::new(),
        }
    }
}

/// Loading phase. Theme files ignore `theme` and `config-file`, like upstream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Config,
    Theme,
}

/// One effective configuration entry, recorded for the theme replay.
#[derive(Debug, Clone)]
struct Entry {
    key: String,
    value: Option<String>,
    binding: Option<Box<toml::Binding>>,
    origin: Option<Origin>,
    phase: Phase,
    /// Set for entries loaded from a theme for a specific appearance. Such
    /// entries are only re-applied when the conditional state matches.
    condition: Option<ConditionalTheme>,
}

/// Internal apply failure with a user-facing message.
#[derive(Debug, Clone, Copy)]
enum ApplyError {
    Value(ValueError),
    UnknownField,
    Invalid,
    NotImplemented,
}

impl From<ValueError> for ApplyError {
    fn from(value: ValueError) -> Self {
        Self::Value(value)
    }
}

impl ApplyError {
    const fn message(self) -> &'static str {
        match self {
            Self::Value(err) => match err {
                ValueError::ValueRequired => "value required",
                ValueError::InvalidValue => "invalid value",
            },
            Self::UnknownField => "unknown field",
            Self::Invalid => "invalid value",
            Self::NotImplemented => "not implemented",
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
                "config-file",
                format!("error opening {}: {err}", path.display()),
            ),
        }
    }

    /// Load a configuration file.
    ///
    /// The file is loaded but not finalized. `config-file` entries are queued;
    /// call [`Self::load_pending_includes`], then [`Self::finalize`], after all
    /// sources are loaded.
    pub fn load_file(&mut self, path: &Path) -> io::Result<()> {
        let path = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
        self.load_file_phase(&path, Phase::Config)
    }

    /// Exercise individual field validators with flat test fixtures.
    #[cfg(test)]
    pub(crate) fn load_str(&mut self, source: &str, origin: Option<&Path>) {
        self.load_str_phase(source, origin, Phase::Config);
    }

    fn load_str_phase(&mut self, source: &str, origin: Option<&Path>, phase: Phase) {
        let source = file::strip_bom(source);
        for line in file::lines(source) {
            let entry = Entry {
                key: line.key.to_owned(),
                value: line.value.map(str::to_owned),
                binding: None,
                origin: origin.map(|path| Origin {
                    path: path.to_path_buf(),
                    line: line.number,
                }),
                phase,
                condition: if phase == Phase::Theme {
                    self.theme_condition
                } else {
                    None
                },
            };

            // Every effective entry is replayed on top of a theme. Theme and
            // include directives are not replayed: their effect is already in
            // the entry list, and re-running them would duplicate includes.
            if entry.key != "config-file" && entry.key != "theme" {
                self.replay.push(entry.clone());
            }

            if let Err(err) = self.apply_entry(&entry, true) {
                self.push_diagnostic(entry.origin.clone(), &entry.key, err.message());
            }
        }
    }

    /// Load all pending `config-file` includes, recursively.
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
                    "config-file",
                    format!("cycle detected: {}", path.display()),
                );
                continue;
            }

            match self.load_file_phase(&path, Phase::Config) {
                Ok(()) => {}
                Err(err) => {
                    if include.is_optional() && err.kind() == io::ErrorKind::NotFound {
                        continue;
                    }
                    self.push_diagnostic(
                        None,
                        "config-file",
                        format!("error opening {}: {err}", path.display()),
                    );
                }
            }
        }
        self.includes.clear();
    }

    /// Apply clamping and load the theme overlay.
    ///
    /// The configured theme is loaded first, then the user's entries are
    /// replayed and values clamped. Theme entries are tagged with the appearance
    /// that selected it so [`Self::change_conditional_state`] can rebuild the
    /// configuration.
    pub fn finalize(&mut self) {
        if self.theme_loaded {
            self.clamp();
            return;
        }
        self.theme_loaded = true;

        // Remove the user's entries so the theme applies first.
        let user_entries = std::mem::take(&mut self.replay);

        let mut theme_applied = false;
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
                    theme_applied = true;
                    // The first pass already applied the user settings. Start
                    // from defaults before replay so lists aren't appended twice.
                    *self = Self {
                        theme: Some(theme),
                        theme_loaded: true,
                        theme_condition: Some(variant),
                        conditional_state: self.conditional_state,
                        conditional_theme: self.conditional_theme,
                        diagnostics: std::mem::take(&mut self.diagnostics),
                        sources: std::mem::take(&mut self.sources),
                        includes: std::mem::take(&mut self.includes),
                        loaded_paths: std::mem::take(&mut self.loaded_paths),
                        cli_args: std::mem::take(&mut self.cli_args),
                        ..Self::default()
                    };
                    if let Err(err) = self.load_file_phase(&path, Phase::Theme) {
                        self.push_diagnostic(
                            None,
                            "theme",
                            format!("error opening {}: {err}", path.display()),
                        );
                    }
                    self.theme_condition = None;
                }
                None => self.push_diagnostic(None, "theme", format!("theme not found: {name}")),
            }
        }

        // Replay the user's entries on top of the theme. Theme-file entries are
        // conditional on the theme variant they came from and must not be
        // re-applied when a different theme is loaded.
        let reapply = theme_applied || self.pending_replay;
        for entry in &user_entries {
            self.replay.push(entry.clone());
            if reapply && entry.condition.is_none() {
                let _ = self.apply_entry(entry, false);
            }
        }
        self.pending_replay = false;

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

        let mut config = Self {
            conditional_state: new,
            theme: self.theme.clone(),
            pending_replay: true,
            ..Self::default()
        };

        // Non-theme entries are the user's configuration. Conditional theme
        // entries are skipped because `finalize` reloads the new variant.
        for entry in &self.replay {
            if entry.condition.is_some() {
                continue;
            }
            config.replay.push(entry.clone());
        }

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

    /// Apply one CLI override such as `--font-size=14` or `--font-thicken`.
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

        let entry = Entry {
            key: toml::field(key).unwrap_or(key).to_owned(),
            value: value.map(str::to_owned),
            binding: None,
            origin: None,
            phase: Phase::Config,
            condition: None,
        };

        if entry.key != "config-file" && entry.key != "theme" {
            self.replay.push(entry.clone());
        }

        match self.apply_entry(&entry, true) {
            Ok(()) => {
                if entry.key == "theme" {
                    // A CLI theme override must go through the theme overlay
                    // on the next finalize, even if the file was already
                    // finalized.
                    self.theme_loaded = false;
                }
                self.cli_args.push(arg.to_owned());
            }
            Err(err) => self.push_diagnostic(None, &entry.key, err.message()),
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
        toml::format(self, &defaults, formatter::Mode::ChangesOnly).to_string()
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

    fn load_file_phase(&mut self, path: &Path, phase: Phase) -> io::Result<()> {
        self.record_source(path);
        let source = file::read(path)?;
        match phase {
            Phase::Config => self.load_toml(&source, path),
            Phase::Theme => self.load_str_phase(&source, Some(path), phase),
        }
        Ok(())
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
        self.mouse.scroll_multiplier_precise =
            self.mouse.scroll_multiplier_precise.clamp(0.01, 10_000.0);
        self.mouse.scroll_multiplier_discrete =
            self.mouse.scroll_multiplier_discrete.clamp(0.01, 10_000.0);
    }

    fn push_diagnostic(&mut self, origin: Option<Origin>, key: &str, message: impl Into<String>) {
        self.diagnostics.push(Diagnostic {
            origin,
            key: key.to_owned(),
            message: message.into(),
        });
    }

    fn apply_entry(&mut self, entry: &Entry, record: bool) -> Result<(), ApplyError> {
        if let Some(binding) = &entry.binding {
            return binding
                .apply(&mut self.keybinds.set)
                .map_err(|_| ApplyError::Invalid);
        }
        // Theme files may set any option except these two; upstream silently
        // ignores them.
        if entry.phase == Phase::Theme && matches!(entry.key.as_str(), "theme" | "config-file") {
            return Ok(());
        }

        let result = self.apply_key(entry, record);
        if result.is_err() && self.apply_compatibility(entry) {
            return Ok(());
        }
        result
    }

    fn apply_key(&mut self, entry: &Entry, record: bool) -> Result<(), ApplyError> {
        let value = entry.value.as_deref();
        let origin = entry.origin.as_ref();

        match canonical_key(&entry.key) {
            // ---- Includes -------------------------------------------------
            "config-file" => {
                if !record {
                    return Ok(());
                }
                if value == Some("") {
                    self.includes.clear();
                    return Ok(());
                }
                let path =
                    path::PathValue::parse(value::required(value)?).ok_or(ApplyError::Invalid)?;
                let mut path = path;
                path.expand(
                    origin
                        .and_then(|o| o.path.parent())
                        .unwrap_or_else(|| Path::new(".")),
                );
                self.includes.push(path);
            }

            // ---- Theme ----------------------------------------------------
            "theme" => {
                if !record {
                    return Ok(());
                }
                if value == Some("") {
                    self.theme = None;
                    return Ok(());
                }
                let theme = Theme::parse(value::required(value)?)?;
                self.theme = Some(theme);
            }

            // ---- Colors ---------------------------------------------------
            "background" => {
                self.colors.background =
                    or_default(value, Colors::default().background, color::parse_color)?;
            }
            "foreground" => {
                self.colors.foreground =
                    or_default(value, Colors::default().foreground, color::parse_color)?;
            }
            "cursor-color" => self.colors.cursor_color = optional_terminal_color(value)?,
            "cursor-text" => self.colors.cursor_text = optional_terminal_color(value)?,
            "selection-background" => {
                self.colors.selection_background = optional_terminal_color(value)?;
            }
            "selection-foreground" => {
                self.colors.selection_foreground = optional_terminal_color(value)?;
            }
            "bold-color" => {
                self.colors.bold_color = match value {
                    None => return Err(ValueError::ValueRequired.into()),
                    Some("") => None,
                    Some(value) => Some(BoldColor::parse(value)?),
                };
            }
            "palette" => {
                if value == Some("") {
                    self.colors.palette = Palette::default();
                } else {
                    self.colors.palette.parse(value::required(value)?)?;
                }
            }
            "palette-generate" => self.palette_generate = bool_value(value, false)?,
            "palette-harmonious" => self.palette_harmonious = bool_value(value, false)?,
            "search-foreground" => {
                self.terminal.search_foreground = or_default(
                    value,
                    TerminalConfig::default().search_foreground,
                    TerminalColor::parse,
                )?;
            }
            "search-background" => {
                self.terminal.search_background = or_default(
                    value,
                    TerminalConfig::default().search_background,
                    TerminalColor::parse,
                )?;
            }
            "search-selected-foreground" => {
                self.terminal.search_selected_foreground = or_default(
                    value,
                    TerminalConfig::default().search_selected_foreground,
                    TerminalColor::parse,
                )?;
            }
            "search-selected-background" => {
                self.terminal.search_selected_background = or_default(
                    value,
                    TerminalConfig::default().search_selected_background,
                    TerminalColor::parse,
                )?;
            }
            "minimum-contrast" => {
                self.terminal.minimum_contrast = or_default(value, 1.0, value::parse_f64)?;
            }
            "faint-opacity" => self.faint_opacity = or_default(value, 0.5, value::parse_f64)?,

            // ---- Font -----------------------------------------------------
            "font-family" => self.font.family.parse(value)?,
            "font-family-bold" => self.font.family_bold.parse(value)?,
            "font-family-italic" => self.font.family_italic.parse(value)?,
            "font-family-bold-italic" => self.font.family_bold_italic.parse(value)?,
            "font-style" => {
                self.font.style =
                    or_default_some(value, font::FontStyle::Default, font::FontStyle::parse)?;
            }
            "font-style-bold" => {
                self.font.style_bold =
                    or_default_some(value, font::FontStyle::Default, font::FontStyle::parse)?;
            }
            "font-style-italic" => {
                self.font.style_italic =
                    or_default_some(value, font::FontStyle::Default, font::FontStyle::parse)?;
            }
            "font-style-bold-italic" => {
                self.font.style_bold_italic =
                    or_default_some(value, font::FontStyle::Default, font::FontStyle::parse)?;
            }
            "font-size" => {
                self.font.size = or_default(value, FontConfig::default().size, value::parse_f32)?;
            }
            "font-ligatures" => self.font.ligatures = bool_value(value, false)?,
            // Accept settings from configs written before the palette was removed.
            "ui:font-family" | "ui:font-size" | "command-palette-entry" => {}
            "font-feature" => self.font.feature.parse(value)?,
            "font-variation" => {
                if value == Some("") {
                    self.font.variation.clear();
                } else {
                    self.font.variation.push(font::FontVariation::parse(value)?);
                }
            }
            "font-variation-bold" => {
                if value == Some("") {
                    self.font.variation_bold.clear();
                } else {
                    self.font
                        .variation_bold
                        .push(font::FontVariation::parse(value)?);
                }
            }
            "font-variation-italic" => {
                if value == Some("") {
                    self.font.variation_italic.clear();
                } else {
                    self.font
                        .variation_italic
                        .push(font::FontVariation::parse(value)?);
                }
            }
            "font-variation-bold-italic" => {
                if value == Some("") {
                    self.font.variation_bold_italic.clear();
                } else {
                    self.font
                        .variation_bold_italic
                        .push(font::FontVariation::parse(value)?);
                }
            }
            "font-synthetic-style" => {
                self.font.synthetic_style = or_default(
                    value,
                    font::FontSyntheticStyle::default(),
                    font::FontSyntheticStyle::parse,
                )?;
            }
            "font-thicken" => self.font.thicken = bool_value(value, false)?,
            "font-thicken-strength" => {
                self.font.thicken_strength = or_default(value, 255, font::parse_thicken_strength)?;
            }
            "font-codepoint-map" => {
                if value == Some("") {
                    self.font.codepoint_map.entries.clear();
                } else {
                    self.font.codepoint_map.parse(value::required(value)?)?;
                }
            }
            "clipboard-codepoint-map" => {
                if value == Some("") {
                    self.font.clipboard_codepoint_map.entries.clear();
                } else {
                    self.font
                        .clipboard_codepoint_map
                        .parse(value::required(value)?)?;
                }
            }
            "font-shaping-break" => {
                self.font.shaping_break = or_default(
                    value,
                    font::FontShapingBreak::default(),
                    font::FontShapingBreak::parse,
                )?;
            }
            "alpha-blending" => {
                self.font.alpha_blending = or_default(
                    value,
                    font::AlphaBlending::default(),
                    font::AlphaBlending::parse,
                )?;
            }
            "grapheme-width-method" => {
                self.font.grapheme_width_method = or_default(
                    value,
                    font::GraphemeWidthMethod::default(),
                    font::GraphemeWidthMethod::parse,
                )?;
            }
            "freetype-load-flags" => {
                self.font.freetype_load_flags = or_default(
                    value,
                    font::FreetypeLoadFlags::default(),
                    font::FreetypeLoadFlags::parse,
                )?;
            }
            "adjust-cell-width" => self.font.adjust_cell_width = optional_modifier(value)?,
            "adjust-cell-height" => self.font.adjust_cell_height = optional_modifier(value)?,
            "adjust-font-baseline" => self.font.adjust_font_baseline = optional_modifier(value)?,
            "adjust-underline-position" => {
                self.font.adjust_underline_position = optional_modifier(value)?;
            }
            "adjust-underline-thickness" => {
                self.font.adjust_underline_thickness = optional_modifier(value)?;
            }
            "adjust-strikethrough-position" => {
                self.font.adjust_strikethrough_position = optional_modifier(value)?;
            }
            "adjust-strikethrough-thickness" => {
                self.font.adjust_strikethrough_thickness = optional_modifier(value)?;
            }
            "adjust-overline-position" => {
                self.font.adjust_overline_position = optional_modifier(value)?;
            }
            "adjust-overline-thickness" => {
                self.font.adjust_overline_thickness = optional_modifier(value)?;
            }
            "adjust-cursor-thickness" => {
                self.font.adjust_cursor_thickness = optional_modifier(value)?;
            }
            "adjust-cursor-height" => self.font.adjust_cursor_height = optional_modifier(value)?,
            "adjust-box-thickness" => self.font.adjust_box_thickness = optional_modifier(value)?,
            "adjust-icon-height" => self.font.adjust_icon_height = optional_modifier(value)?,

            // ---- Background image and splits ------------------------------
            "background-image" => self.background.image = optional_path(value, origin)?,
            "background-image-opacity" => {
                self.background.image_opacity = or_default(value, 1.0, value::parse_f32)?;
            }
            "background-image-position" => {
                self.background.image_position = or_default(
                    value,
                    background::BackgroundImagePosition::default(),
                    background::BackgroundImagePosition::parse,
                )?;
            }
            "background-image-fit" => {
                self.background.image_fit = or_default(
                    value,
                    background::BackgroundImageFit::default(),
                    background::BackgroundImageFit::parse,
                )?;
            }
            "background-image-repeat" => self.background.image_repeat = bool_value(value, false)?,
            "background-opacity-cells" => self.background.opacity_cells = bool_value(value, false)?,
            "pane:unfocused-opacity" => {
                self.background.unfocused_split_opacity = or_default(value, 0.7, value::parse_f64)?;
            }
            "pane:unfocused-fill" => self.background.unfocused_split_fill = optional_color(value)?,
            "pane:divider-color" => self.background.split_divider_color = optional_color(value)?,
            "pane:border-color" => {
                self.background.border_color = optional_enum(value, color::BorderColor::parse)?
            }
            "pane:focus-border-color" => {
                self.background.focus_border_color =
                    optional_enum(value, color::BorderColor::parse)?
            }
            "pane:border-width" => {
                self.background.border_width = or_default(value, 1, value::parse_u32)?.min(32)
            }
            "pane:preserve-zoom" => {
                self.background.split_preserve_zoom = or_default(
                    value,
                    background::SplitPreserveZoom::default(),
                    background::SplitPreserveZoom::parse,
                )?;
            }

            // ---- Window ---------------------------------------------------
            "title" => self.window.title = optional_string(value)?,
            "window-width" => {
                self.window.width = or_default(value, 0, value::parse_u32)?;
            }
            "window-height" => {
                self.window.height = or_default(value, 0, value::parse_u32)?;
            }
            "window-padding-x" => {
                self.window.padding_x = if value == Some("") {
                    WindowConfig::default().padding_x
                } else {
                    window::WindowPadding::parse(value)?
                };
            }
            "window-padding-y" => {
                self.window.padding_y = if value == Some("") {
                    WindowConfig::default().padding_y
                } else {
                    window::WindowPadding::parse(value)?
                };
            }
            "window-padding-balance" => {
                self.window.padding_balance = or_default_some(
                    value,
                    window::PaddingBalance::default(),
                    window::PaddingBalance::parse,
                )?;
            }
            "window-padding-color" => {
                self.window.padding_color = or_default_some(
                    value,
                    window::PaddingColor::Background,
                    window::PaddingColor::parse,
                )?;
            }
            "window-decoration" => {
                self.window.decorations = or_default_some(
                    value,
                    window::WindowDecoration::Auto,
                    window::WindowDecoration::parse,
                )?;
            }
            "window-shadow" => self.window.shadow = bool_value(value, false)?,
            "window-corners" => {
                self.window.corners = or_default_some(
                    value,
                    window::WindowCorners::Auto,
                    window::WindowCorners::parse,
                )?;
            }
            "window-theme" => {
                self.window.theme =
                    or_default_some(value, window::WindowTheme::Auto, window::WindowTheme::parse)?;
            }
            "window-save-state" => {
                self.window.save_state = or_default_some(
                    value,
                    window::WindowSaveState::Default,
                    window::WindowSaveState::parse,
                )?;
            }
            "window-inherit-font-size" => {
                self.window.inherit_font_size = bool_value(value, true)?;
            }
            "window-vsync" => self.window.vsync = bool_value(value, true)?,
            "window-inherit-working-directory" => {
                self.window.inherit_working_directory = bool_value(value, true)?;
            }
            "tab-inherit-working-directory" => {
                self.window.tab_inherit_working_directory = bool_value(value, true)?;
            }
            "split-inherit-working-directory" => {
                self.window.split_inherit_working_directory = bool_value(value, true)?;
            }
            "window-title-font-family" => {
                self.window.title_font_family = optional_string(value)?;
            }
            "window-subtitle" => {
                self.window.subtitle = or_default(
                    value,
                    window::WindowSubtitle::False,
                    window::WindowSubtitle::parse,
                )?;
            }
            "window-colorspace" => {
                self.window.colorspace = or_default(
                    value,
                    window::WindowColorspace::Srgb,
                    window::WindowColorspace::parse,
                )?;
            }
            "window-position-x" => self.window.position_x = optional_i16(value)?,
            "window-position-y" => self.window.position_y = optional_i16(value)?,
            "window-step-resize" => self.window.step_resize = bool_value(value, false)?,
            "window-new-tab-position" => {
                self.window.new_tab_position = or_default(
                    value,
                    window::WindowNewTabPosition::Current,
                    window::WindowNewTabPosition::parse,
                )?;
            }
            "window-show-tab-bar" => {
                self.window.show_tab_bar = or_default(
                    value,
                    window::WindowShowTabBar::Auto,
                    window::WindowShowTabBar::parse,
                )?;
            }
            "window-titlebar-background" => {
                self.window.titlebar_background = optional_color(value)?;
            }
            "window-titlebar-foreground" => {
                self.window.titlebar_foreground = optional_color(value)?;
            }
            "drag-handle" => {
                self.window.drag_handle =
                    or_default(value, window::DragHandle::Auto, window::DragHandle::parse)?;
            }
            "resize-overlay" => {
                self.window.resize_overlay = or_default(
                    value,
                    window::ResizeOverlay::AfterFirst,
                    window::ResizeOverlay::parse,
                )?;
            }
            "resize-overlay-position" => {
                self.window.resize_overlay_position = or_default(
                    value,
                    window::ResizeOverlayPosition::Center,
                    window::ResizeOverlayPosition::parse,
                )?;
            }
            "resize-overlay-duration" => {
                self.window.resize_overlay_duration = or_default(
                    value,
                    value::Duration::from_millis(750),
                    value::Duration::parse,
                )?;
            }
            "pane:focus-follows-mouse" => {
                self.window.focus_follows_mouse = bool_value(value, false)?
            }
            "pane:animation-speed" => {
                self.window.pane_animation_speed = or_default(
                    value,
                    window::PaneAnimationSpeed::default(),
                    window::PaneAnimationSpeed::parse,
                )?;
            }
            "pane:swap-duration" => {
                self.window.pane_swap_duration = or_default(
                    value,
                    window::PANE_SWAP_DURATION,
                    window::parse_pane_motion_duration,
                )?;
            }
            "zoom:duration" => {
                self.window.pane_zoom_duration = or_default(
                    value,
                    window::PANE_ZOOM_DURATION,
                    window::parse_pane_motion_duration,
                )?;
            }
            "maximize" => self.window.maximize = bool_value(value, false)?,
            "fullscreen" => {
                self.window.fullscreen =
                    or_default(value, window::Fullscreen::False, window::Fullscreen::parse)?;
            }

            // ---- Background ----------------------------------------------
            "background-opacity" => {
                self.background_opacity = or_default(value, 1.0, window::parse_opacity)?;
            }
            "pane:float-opacity" => {
                self.background.floating_pane_opacity = match value {
                    Some("") => None,
                    _ => Some(window::parse_opacity(value::required(value)?)?),
                };
            }
            "pane:float-blur" => {
                self.background.floating_pane_blur =
                    or_default(value, 0, value::parse_u32)?.min(32);
            }
            "pane:gap" => self.background.pane_gap = or_default(value, 0, value::parse_u32)?,
            "pane:outer-gap" => {
                self.background.pane_outer_gap = optional_enum(value, value::parse_u32)?
            }
            key @ ("pane:corner-radius" | "pane:float-corner-radius") => {
                let radius = or_default(value, 0.0, value::parse_f64)?;
                let radius = if radius.is_finite() {
                    radius.max(0.0)
                } else {
                    0.0
                };
                if key == "pane:corner-radius" {
                    self.background.pane_corner_radius = radius;
                } else {
                    self.background.floating_pane_corner_radius = radius;
                }
            }
            "background-blur" => {
                self.background_blur = if value == Some("") {
                    BackgroundBlur::Disabled
                } else {
                    BackgroundBlur::parse(value)?
                };
            }
            "background-blur-unfocused" => {
                self.background_blur_unfocused = bool_value(value, false)?;
            }

            // ---- Cursor ---------------------------------------------------
            "cursor-style" => {
                self.cursor.style = or_default(value, CursorStyle::Block, CursorStyle::parse)?;
            }
            "cursor-opacity" => {
                self.cursor.opacity = or_default(value, 1.0, value::parse_f64)?;
            }
            "cursor-style-blink" => self.cursor.blink = optional_bool(value)?,
            "cursor-click-to-move" => self.cursor.click_to_move = bool_value(value, true)?,
            "cursor-trail:stationary" => {
                self.cursor.trail.stationary =
                    or_default(value, value::Duration::from_millis(0), |input| {
                        input
                            .parse::<u64>()
                            .map(value::Duration::from_millis)
                            .or_else(|_| value::Duration::parse(input))
                    })?;
            }
            "cursor-trail:decay" => {
                self.cursor.trail.decay =
                    or_default(value, cursor_trail::DEFAULT_DECAY, |input| {
                        cursor_trail::parse_decay(input).ok_or(ValueError::InvalidValue)
                    })?;
            }
            "cursor-trail:start-threshold" => {
                self.cursor.trail.start_threshold =
                    or_default(value, cursor_trail::DEFAULT_THRESHOLD, |input| {
                        cursor_trail::parse_start_threshold(input).ok_or(ValueError::InvalidValue)
                    })?;
            }
            "cursor-trail:color" => {
                self.cursor.trail.color = or_default(value, None, |input| {
                    cursor_trail::parse_color(input).ok_or(ValueError::InvalidValue)
                })?;
            }
            "cursor-trail:terminal-hopping" => {
                self.cursor.trail.terminal_hopping = bool_value(value, false)?;
            }
            "zoom:scroll-to-zoom" => self.mouse.scroll_to_zoom = bool_value(value, true)?,
            "zoom:step" => {
                self.mouse.scroll_zoom_step = or_default(value, 1.0, |input| {
                    let step = value::parse_f32(input)?;
                    if !(0.05..=4.0).contains(&step) {
                        return Err(ValueError::InvalidValue);
                    }
                    Ok(step)
                })?;
            }

            // ---- Mouse ----------------------------------------------------
            "mouse-hide-while-typing" => {
                self.mouse.hide_while_typing = bool_value(value, false)?;
            }
            "scrollback:pixel-scroll" => self.mouse.pixel_scroll = bool_value(value, false)?,
            "mouse-scroll-multiplier" => {
                let (precise, discrete) = if value == Some("") {
                    (1.0, 3.0)
                } else {
                    parse_scroll_multiplier(
                        value::required(value)?,
                        self.mouse.scroll_multiplier_precise,
                        self.mouse.scroll_multiplier_discrete,
                    )?
                };
                self.mouse.scroll_multiplier_precise = precise;
                self.mouse.scroll_multiplier_discrete = discrete;
            }
            "mouse-shift-capture" => {
                self.terminal.mouse_shift_capture = or_default(
                    value,
                    terminal::MouseShiftCapture::False,
                    terminal::MouseShiftCapture::parse,
                )?;
            }
            "mouse-reporting" => self.terminal.mouse_reporting = bool_value(value, true)?,
            "image-click" => {
                self.terminal.image_click = or_default(
                    value,
                    terminal::ImageClick::Primary,
                    terminal::ImageClick::parse,
                )?;
            }
            "click-repeat-interval" => {
                self.terminal.click_repeat_interval = or_default(value, 0, value::parse_u32)?;
            }

            // ---- Scroll and terminal behavior -----------------------------
            "scroll-to-bottom" => {
                self.terminal.scroll_to_bottom = or_default(
                    value,
                    terminal::ScrollToBottom::default(),
                    terminal::ScrollToBottom::parse,
                )?;
            }
            "scrollback-limit-bytes" => {
                self.terminal.scrollback_limit_bytes =
                    or_default(value, Limit::new(50_000_000), Limit::parse)?;
            }
            "scrollback-limit-lines" => {
                self.terminal.scrollback_limit_lines =
                    or_default(value, Limit::unlimited(), Limit::parse)?;
            }
            "scrollback-compression" => {
                self.terminal.scrollback_compression = bool_value(value, true)?;
            }
            "scrollbar" => {
                self.terminal.scrollbar = or_default(
                    value,
                    terminal::Scrollbar::System,
                    terminal::Scrollbar::parse,
                )?;
            }
            "clipboard-read" => {
                self.terminal.clipboard_read = or_default(
                    value,
                    terminal::ClipboardAccess::Deny,
                    terminal::ClipboardAccess::parse,
                )?;
            }
            "clipboard-write" => {
                self.terminal.clipboard_write = or_default(
                    value,
                    terminal::ClipboardAccess::Allow,
                    terminal::ClipboardAccess::parse,
                )?;
            }
            "clipboard-write-limit-bytes" => {
                self.terminal.clipboard_write_limit_bytes =
                    or_default(value, Limit::new(64 * 1024 * 1024), Limit::parse)?;
            }
            "clipboard-trim-trailing-spaces" => {
                self.terminal.clipboard_trim_trailing_spaces = bool_value(value, true)?;
            }
            "clipboard-paste-protection" => {
                self.terminal.clipboard_paste_protection = bool_value(value, true)?;
            }
            "clipboard-paste-bracketed-safe" => {
                self.terminal.clipboard_paste_bracketed_safe = bool_value(value, true)?;
            }
            "copy-on-select" => {
                self.terminal.copy_on_select = or_default(
                    value,
                    TerminalConfig::default().copy_on_select,
                    terminal::CopyOnSelect::parse,
                )?;
            }
            "right-click-action" => {
                self.terminal.right_click_action = or_default(
                    value,
                    terminal::RightClickAction::ContextMenu,
                    terminal::RightClickAction::parse,
                )?;
            }
            "middle-click-action" => {
                self.terminal.middle_click_action = or_default(
                    value,
                    terminal::MiddleClickAction::PrimaryPaste,
                    terminal::MiddleClickAction::parse,
                )?;
            }
            "selection-clear-on-typing" => {
                self.terminal.selection_clear_on_typing = bool_value(value, true)?;
            }
            "selection-clear-on-copy" => {
                self.terminal.selection_clear_on_copy = bool_value(value, false)?;
            }
            "selection-word-chars" => {
                if value == Some("") {
                    self.terminal.selection_word_chars = terminal::SelectionWordChars::default();
                } else {
                    self.terminal
                        .selection_word_chars
                        .parse(value::required(value)?)?;
                }
            }
            "title-report" => self.terminal.title_report = bool_value(value, false)?,
            "image-storage-limit" => {
                self.terminal.image_storage_limit =
                    or_default(value, 320 * 1000 * 1000, value::parse_u32)?;
            }
            "osc-color-report-format" => {
                self.terminal.osc_color_report_format = or_default(
                    value,
                    terminal::OscColorReportFormat::SixteenBit,
                    terminal::OscColorReportFormat::parse,
                )?;
            }
            "desktop-notifications" => {
                self.terminal.desktop_notifications = bool_value(value, true)?;
            }
            "progress-style" => self.terminal.progress_style = bool_value(value, true)?,
            "wait-after-command" => self.terminal.wait_after_command = bool_value(value, false)?,
            "abnormal-command-exit-runtime" => {
                self.terminal.abnormal_command_exit_runtime =
                    or_default(value, 250, value::parse_u32)?;
            }
            "term" => {
                self.terminal.term = if value == Some("") {
                    TerminalConfig::default().term
                } else {
                    value::required(value)?.to_owned()
                };
            }
            "enquiry-response" => {
                self.terminal.enquiry_response = value::required(value)?.to_owned();
            }
            "vt-kam-allowed" => self.terminal.vt_kam_allowed = bool_value(value, false)?,
            "vt-window-resize-allowed" => {
                self.terminal.vt_window_resize_allowed = bool_value(value, false)?;
            }
            "vt-xt-checksum-report" => {
                self.terminal.vt_xt_checksum_report = bool_value(value, false)?;
            }
            "vt-xt-checksum-extension" => {
                self.terminal.vt_xt_checksum_extension = or_default(
                    value,
                    terminal::XtChecksumExtension::default(),
                    terminal::XtChecksumExtension::parse,
                )?;
            }

            // ---- Link -----------------------------------------------------
            "link" => {
                // An empty value resets the list, which is also a no-op for the
                // unimplemented link list. Any other value reports
                // `not implemented`, matching upstream's parser.
                if value != Some("") {
                    return Err(ApplyError::NotImplemented);
                }
            }
            "link-url" => self.link_url = bool_value(value, true)?,
            "link-osc8" => self.link_osc8 = bool_value(value, true)?,
            "link-previews" => {
                self.link_previews = or_default(value, LinkPreviews::True, LinkPreviews::parse)?;
            }

            // ---- Process and commands -------------------------------------
            "language" => self.app.language = optional_string(value)?,
            "class" => self.app.class = optional_string(value)?,
            "x11-instance-name" => self.app.x11_instance_name = optional_string(value)?,
            "working-directory" => self.app.working_directory = optional_working_directory(value)?,
            "command" => self.app.command = optional_command(value)?,
            "initial-command" => self.app.initial_command = optional_command(value)?,
            "editor" => self.app.editor = optional_string(value)?,
            "env" => self.app.env.parse(value::required(value)?)?,
            "notify-on-command-finish" => {
                self.app.notify_on_command_finish = or_default(
                    value,
                    app::NotifyOnCommandFinish::Never,
                    app::NotifyOnCommandFinish::parse,
                )?;
            }
            "notify-on-command-finish-action" => {
                self.app.notify_on_command_finish_action = or_default(
                    value,
                    app::NotifyOnCommandFinishAction::default(),
                    app::NotifyOnCommandFinishAction::parse,
                )?;
            }
            "notify-on-command-finish-after" => {
                self.app.notify_on_command_finish_after =
                    or_default(value, value::Duration::from_secs(5), value::Duration::parse)?;
            }
            "bell-features" => {
                self.app.bell_features = or_default(
                    value,
                    app::BellFeatures::default(),
                    app::BellFeatures::parse,
                )?;
            }
            "bell-audio-path" => self.app.bell_audio_path = optional_path(value, origin)?,
            "bell-audio-volume" => {
                self.app.bell_audio_volume = or_default(value, 0.5, value::parse_f64)?;
            }
            "app-notifications" => {
                self.app.app_notifications = or_default(
                    value,
                    app::AppNotifications::default(),
                    app::AppNotifications::parse,
                )?;
            }
            "custom-shader" => {
                parse_repeatable_path(&mut self.app.custom_shader, value, origin)?;
            }
            "custom-shader-animation" => {
                self.app.custom_shader_animation = or_default(
                    value,
                    app::CustomShaderAnimation::True,
                    app::CustomShaderAnimation::parse,
                )?;
            }
            "auto-update" => {
                self.app.auto_update = optional_enum(value, app::AutoUpdate::parse)?;
            }
            "auto-update-channel" => {
                self.app.auto_update_channel = optional_enum(value, app::AutoUpdateChannel::parse)?;
            }
            "ssh-auth" => {
                self.app.ssh_auth =
                    or_default(value, app::SshAuth::default(), app::SshAuth::parse)?;
            }
            "ssh-backend" => {
                self.app.ssh_backend =
                    or_default(value, app::SshBackend::default(), app::SshBackend::parse)?;
            }
            "ssh-authorization-lifetime" => {
                self.app.ssh_authorization_lifetime = match value {
                    Some("never") => None,
                    _ => {
                        let duration = or_default(
                            value,
                            value::Duration::from_secs(12 * 3600),
                            value::Duration::parse,
                        )?;
                        if duration.as_millis() < 60_000 {
                            return Err(ApplyError::Invalid);
                        }
                        Some(duration)
                    }
                };
            }
            "shell-integration" => {
                self.app.shell_integration = or_default(
                    value,
                    app::ShellIntegration::Detect,
                    app::ShellIntegration::parse,
                )?;
            }
            "shell-integration-features" => {
                self.app.shell_integration_features = or_default(
                    value,
                    app::ShellIntegrationFeatures::default(),
                    app::ShellIntegrationFeatures::parse,
                )?;
            }
            "config-default-files" => self.app.config_default_files = bool_value(value, true)?,
            "confirm-close-surface" => {
                self.app.confirm_close_surface = or_default(
                    value,
                    app::ConfirmCloseSurface::True,
                    app::ConfirmCloseSurface::parse,
                )?;
            }
            "quit-after-last-window-closed" => {
                self.app.quit_after_last_window_closed =
                    bool_value(value, cfg!(target_os = "linux"))?;
            }
            "quit-after-last-window-closed-delay" => {
                self.app.quit_after_last_window_closed_delay = optional_duration(value)?;
            }
            "initial-window" => self.app.initial_window = bool_value(value, true)?,
            "undo-timeout" => {
                self.app.undo_timeout =
                    or_default(value, value::Duration::from_secs(5), value::Duration::parse)?;
            }

            // ---- Quick terminal -------------------------------------------
            "quick-terminal-position" => {
                self.quick_terminal.position = or_default(
                    value,
                    quick_terminal::QuickTerminalPosition::Top,
                    quick_terminal::QuickTerminalPosition::parse,
                )?;
            }
            "quick-terminal-size" => {
                if value == Some("") {
                    self.quick_terminal.size = quick_terminal::QuickTerminalSize::default();
                } else {
                    self.quick_terminal.size.parse(value::required(value)?)?;
                }
            }
            "gtk-quick-terminal-layer" => {
                self.quick_terminal.gtk_layer = or_default(
                    value,
                    quick_terminal::QuickTerminalLayer::Top,
                    quick_terminal::QuickTerminalLayer::parse,
                )?;
            }
            "gtk-quick-terminal-namespace" => {
                self.quick_terminal.gtk_namespace = match value {
                    None => return Err(ValueError::ValueRequired.into()),
                    Some("") => QuickTerminalConfig::default().gtk_namespace,
                    Some(value) => value.to_owned(),
                };
            }
            "quick-terminal-screen" => {
                self.quick_terminal.screen = or_default(
                    value,
                    quick_terminal::QuickTerminalScreen::Main,
                    quick_terminal::QuickTerminalScreen::parse,
                )?;
            }
            "quick-terminal-animation-duration" => {
                self.quick_terminal.animation_duration = or_default(value, 0.2, value::parse_f64)?;
            }
            "quick-terminal-autohide" => {
                self.quick_terminal.autohide =
                    bool_value(value, QuickTerminalConfig::default().autohide)?;
            }
            "quick-terminal-space-behavior" => {
                self.quick_terminal.space_behavior = or_default(
                    value,
                    quick_terminal::QuickTerminalSpaceBehavior::Move,
                    quick_terminal::QuickTerminalSpaceBehavior::parse,
                )?;
            }
            "quick-terminal-keyboard-interactivity" => {
                self.quick_terminal.keyboard_interactivity = or_default(
                    value,
                    quick_terminal::QuickTerminalKeyboardInteractivity::OnDemand,
                    quick_terminal::QuickTerminalKeyboardInteractivity::parse,
                )?;
            }

            // ---- Platform: macOS ------------------------------------------
            "macos-non-native-fullscreen" => {
                self.platform.macos_non_native_fullscreen = or_default(
                    value,
                    platform::NonNativeFullscreen::False,
                    platform::NonNativeFullscreen::parse,
                )?;
            }
            "macos-window-buttons" => {
                self.platform.macos_window_buttons = or_default(
                    value,
                    platform::MacWindowButtons::Visible,
                    platform::MacWindowButtons::parse,
                )?;
            }
            "macos-titlebar-style" => {
                self.platform.macos_titlebar_style = or_default(
                    value,
                    platform::MacTitlebarStyle::Transparent,
                    platform::MacTitlebarStyle::parse,
                )?;
            }
            "macos-titlebar-proxy-icon" => {
                self.platform.macos_titlebar_proxy_icon = or_default(
                    value,
                    platform::MacTitlebarProxyIcon::Visible,
                    platform::MacTitlebarProxyIcon::parse,
                )?;
            }
            "macos-dock-drop-behavior" => {
                self.platform.macos_dock_drop_behavior = or_default(
                    value,
                    platform::MacosDockDropBehavior::NewTab,
                    platform::MacosDockDropBehavior::parse,
                )?;
            }
            "macos-option-as-alt" => {
                self.platform.macos_option_as_alt =
                    optional_enum(value, platform::OptionAsAlt::parse)?;
            }
            "macos-window-shadow" => self.platform.macos_window_shadow = bool_value(value, true)?,
            "macos-hidden" => {
                self.platform.macos_hidden = or_default(
                    value,
                    platform::MacHidden::Never,
                    platform::MacHidden::parse,
                )?;
            }
            "macos-auto-secure-input" => {
                self.platform.macos_auto_secure_input = bool_value(value, true)?;
            }
            "macos-secure-input-indication" => {
                self.platform.macos_secure_input_indication = bool_value(value, true)?;
            }
            "macos-applescript" => self.platform.macos_applescript = bool_value(value, true)?,
            "macos-icon" => {
                self.platform.macos_icon = or_default(
                    value,
                    platform::MacAppIcon::Official,
                    platform::MacAppIcon::parse,
                )?;
            }
            "macos-custom-icon" => self.platform.macos_custom_icon = optional_string(value)?,
            "macos-icon-frame" => {
                self.platform.macos_icon_frame = or_default(
                    value,
                    platform::MacAppIconFrame::Aluminum,
                    platform::MacAppIconFrame::parse,
                )?;
            }
            "macos-icon-ghost-color" => {
                self.platform.macos_icon_ghost_color = optional_color(value)?;
            }
            "macos-icon-screen-color" => {
                self.platform.macos_icon_screen_color = match value {
                    None => return Err(ValueError::ValueRequired.into()),
                    Some("") => None,
                    Some(value) => Some(platform::ColorList::parse(value)?),
                };
            }
            "macos-shortcuts" => {
                self.platform.macos_shortcuts = or_default(
                    value,
                    platform::MacShortcuts::Ask,
                    platform::MacShortcuts::parse,
                )?;
            }

            // ---- Platform: Linux and GTK ---------------------------------
            "linux-cgroup" => {
                self.platform.linux_cgroup = or_default(
                    value,
                    PlatformConfig::default().linux_cgroup,
                    platform::LinuxCgroup::parse,
                )?;
            }
            "linux-cgroup-memory-limit" => {
                self.platform.linux_cgroup_memory_limit = optional_u64(value)?;
            }
            "linux-cgroup-processes-limit" => {
                self.platform.linux_cgroup_processes_limit = optional_u64(value)?;
            }
            "linux-cgroup-hard-fail" => {
                self.platform.linux_cgroup_hard_fail = bool_value(value, false)?;
            }
            "gtk-opengl-debug" => {
                self.platform.gtk_opengl_debug =
                    bool_value(value, PlatformConfig::default().gtk_opengl_debug)?;
            }
            "gtk-single-instance" => {
                self.platform.gtk_single_instance = or_default(
                    value,
                    platform::GtkSingleInstance::Detect,
                    platform::GtkSingleInstance::parse,
                )?;
            }
            "gtk-titlebar" => self.platform.gtk_titlebar = bool_value(value, true)?,
            "gtk-tabs-location" => {
                self.platform.gtk_tabs_location = or_default(
                    value,
                    platform::GtkTabsLocation::Top,
                    platform::GtkTabsLocation::parse,
                )?;
            }
            "gtk-tabs-inverted" => self.platform.gtk_tabs_inverted = bool_value(value, false)?,
            "gtk-titlebar-hide-when-maximized" => {
                self.platform.gtk_titlebar_hide_when_maximized = bool_value(value, false)?;
            }
            "gtk-toolbar-style" => {
                self.platform.gtk_toolbar_style = or_default(
                    value,
                    platform::GtkToolbarStyle::Raised,
                    platform::GtkToolbarStyle::parse,
                )?;
            }
            "gtk-titlebar-style" => {
                self.platform.gtk_titlebar_style = or_default(
                    value,
                    platform::GtkTitlebarStyle::Native,
                    platform::GtkTitlebarStyle::parse,
                )?;
            }
            "gtk-wide-tabs" => self.platform.gtk_wide_tabs = bool_value(value, true)?,
            "gtk-horizontal-tab-scroll" => {
                self.platform.gtk_horizontal_tab_scroll = bool_value(value, true)?;
            }
            "gtk-custom-css" => {
                parse_repeatable_path(&mut self.platform.gtk_custom_css, value, origin)?;
            }
            "async-backend" => {
                self.platform.async_backend = or_default(
                    value,
                    platform::AsyncBackend::Auto,
                    platform::AsyncBackend::parse,
                )?;
            }

            // ---- Keybinds and verbatim lists -----------------------------
            "keybind" => {
                if value == Some("") {
                    self.keybinds = Keybinds::default();
                } else {
                    self.keybinds
                        .parse(value::required(value)?)
                        .map_err(|_| ApplyError::Invalid)?;
                }
            }
            "key-remap" => {
                if value == Some("") {
                    self.key_remap.clear();
                } else {
                    self.key_remap.push(value::required(value)?.to_owned());
                }
            }
            "input" => {
                if value == Some("") {
                    self.input.clear();
                } else {
                    self.input.push(value::required(value)?.to_owned());
                }
            }

            _ => return Err(ApplyError::UnknownField),
        }

        Ok(())
    }

    /// Apply a backwards-compatibility handler for a renamed or removed key.
    ///
    /// Returns `true` when the key was handled. Handlers run only after normal
    /// parsing fails, matching `cli.args.parse`.
    fn apply_compatibility(&mut self, entry: &Entry) -> bool {
        let value = entry.value.as_deref();

        match entry.key.as_str() {
            // Renamed: `background-blur-radius` -> `background-blur`.
            "background-blur-radius" => {
                self.background_blur = if value == Some("") {
                    BackgroundBlur::Disabled
                } else {
                    match BackgroundBlur::parse(value) {
                        Ok(blur) => blur,
                        Err(_) => return false,
                    }
                };
                true
            }

            // Renamed: `adw-toolbar-style` -> `gtk-toolbar-style`.
            "adw-toolbar-style" => {
                if value == Some("") {
                    self.platform.gtk_toolbar_style = platform::GtkToolbarStyle::Raised;
                    return true;
                }
                match platform::GtkToolbarStyle::parse(value.unwrap_or("")) {
                    Ok(style) => {
                        self.platform.gtk_toolbar_style = style;
                        true
                    }
                    Err(_) => false,
                }
            }

            // `gtk-tabs-location = hidden` moved to `window-show-tab-bar`.
            "gtk-tabs-location" => {
                if value == Some("hidden") {
                    self.window.show_tab_bar = window::WindowShowTabBar::Never;
                    true
                } else {
                    false
                }
            }

            // `cursor-invert-fg-bg` -> `cursor-color`/`cursor-text`.
            "cursor-invert-fg-bg" => {
                let set = match value.unwrap_or("t") {
                    "t" | "T" | "true" | "1" => true,
                    "f" | "F" | "false" | "0" => false,
                    _ => return false,
                };
                if set {
                    self.colors.cursor_color = Some(TerminalColor::CellForeground);
                    self.colors.cursor_text = Some(TerminalColor::CellBackground);
                }
                true
            }

            // `selection-invert-fg-bg` -> selection colors.
            "selection-invert-fg-bg" => {
                let set = match value.unwrap_or("t") {
                    "t" | "T" | "true" | "1" => true,
                    "f" | "F" | "false" | "0" => false,
                    _ => return false,
                };
                if set {
                    self.colors.selection_foreground = Some(TerminalColor::CellBackground);
                    self.colors.selection_background = Some(TerminalColor::CellForeground);
                }
                true
            }

            // `bold-is-bright` merged into `bold-color = bright`.
            "bold-is-bright" => {
                let set = match value.unwrap_or("t") {
                    "t" | "T" | "true" | "1" => true,
                    "f" | "F" | "false" | "0" => false,
                    _ => return false,
                };
                if set {
                    self.colors.bold_color = Some(BoldColor::Bright);
                }
                true
            }

            // `gtk-single-instance = desktop` renamed to `detect`.
            "gtk-single-instance" => {
                if value == Some("desktop") {
                    self.platform.gtk_single_instance = platform::GtkSingleInstance::Detect;
                    true
                } else {
                    false
                }
            }

            // `macos-dock-drop-behavior = window` renamed to `new-window`.
            "macos-dock-drop-behavior" => {
                if value == Some("window") {
                    self.platform.macos_dock_drop_behavior =
                        platform::MacosDockDropBehavior::NewWindow;
                    true
                } else {
                    false
                }
            }

            // Renamed: `scrollback-limit` -> `scrollback-limit-bytes`.
            "scrollback-limit" => {
                if value == Some("") {
                    self.terminal.scrollback_limit_bytes = Limit::new(50_000_000);
                    return true;
                }
                match Limit::parse(value.unwrap_or("")) {
                    Ok(limit) => {
                        self.terminal.scrollback_limit_bytes = limit;
                        true
                    }
                    Err(_) => false,
                }
            }

            // `copy-on-select` booleans mapped to the new enum.
            "copy-on-select" => {
                let target = match value {
                    Some("true") => {
                        if cfg!(any(
                            target_os = "linux",
                            target_os = "freebsd",
                            target_os = "macos"
                        )) {
                            terminal::CopyOnSelect::Primary
                        } else {
                            terminal::CopyOnSelect::Clipboard
                        }
                    }
                    Some("false") => terminal::CopyOnSelect::None,
                    _ => return false,
                };
                self.terminal.copy_on_select = target;
                true
            }

            _ => false,
        }
    }
}

/// Return a value, or fail with `ValueRequired`.
fn required(value: Option<&str>) -> Result<&str, ApplyError> {
    value::required(value).map_err(ApplyError::from)
}

/// Parse a scalar, resetting to `default` for an empty value.
///
/// This mirrors `cli.args.parseIntoField`: an empty value is intercepted before
/// the field parser runs, so any field with a declared default is reset to it
/// rather than producing an error.
fn or_default<T>(
    value: Option<&str>,
    default: T,
    parse: impl FnOnce(&str) -> Result<T, ValueError>,
) -> Result<T, ApplyError> {
    match value {
        None => Err(ValueError::ValueRequired.into()),
        Some("") => Ok(default),
        Some(value) => Ok(parse(value)?),
    }
}

/// Parse a value whose parser accepts an optional input, resetting on empty.
fn or_default_some<T>(
    value: Option<&str>,
    default: T,
    parse: impl FnOnce(Option<&str>) -> Result<T, ValueError>,
) -> Result<T, ApplyError> {
    match value {
        None => Ok(parse(None)?),
        Some("") => Ok(default),
        Some(_) => Ok(parse(value)?),
    }
}

/// Parse a boolean flag, resetting to `default` for an empty value.
fn bool_value(value: Option<&str>, default: bool) -> Result<bool, ApplyError> {
    match value {
        None => Ok(true),
        Some("") => Ok(default),
        Some(value) => Ok(value::parse_bool(value)?),
    }
}

/// An optional string: absent is an error, empty clears it.
fn optional_string(value: Option<&str>) -> Result<Option<String>, ApplyError> {
    match value {
        None => Err(ValueError::ValueRequired.into()),
        Some("") => Ok(None),
        Some(value) => Ok(Some(value.to_owned())),
    }
}

/// An optional boolean: absent means true (the bare-flag form), empty clears
/// it.
fn optional_bool(value: Option<&str>) -> Result<Option<bool>, ApplyError> {
    match value {
        None => Ok(Some(true)),
        Some("") => Ok(None),
        Some(value) => Ok(Some(value::parse_bool(value)?)),
    }
}

/// An optional `i16`: absent is an error, empty clears it.
fn optional_i16(value: Option<&str>) -> Result<Option<i16>, ApplyError> {
    match value {
        None => Err(ValueError::ValueRequired.into()),
        Some("") => Ok(None),
        Some(value) => {
            let parsed = value::parse_i32(value)?;
            Ok(Some(
                i16::try_from(parsed).map_err(|_| ValueError::InvalidValue)?,
            ))
        }
    }
}

/// An optional `u64`: absent is an error, empty clears it.
fn optional_u64(value: Option<&str>) -> Result<Option<u64>, ApplyError> {
    match value {
        None => Err(ValueError::ValueRequired.into()),
        Some("") => Ok(None),
        Some(value) => Ok(Some(value::parse_u64(value)?)),
    }
}

/// An optional enum: absent is an error, empty clears it.
fn optional_enum<T>(
    value: Option<&str>,
    parse: impl FnOnce(&str) -> Result<T, ValueError>,
) -> Result<Option<T>, ApplyError> {
    match value {
        None => Err(ValueError::ValueRequired.into()),
        Some("") => Ok(None),
        Some(value) => Ok(Some(parse(value)?)),
    }
}

/// An optional color: absent is an error, empty clears it.
fn optional_color(value: Option<&str>) -> Result<Option<Color>, ApplyError> {
    match value {
        None => Err(ValueError::ValueRequired.into()),
        Some("") => Ok(None),
        Some(value) => Ok(Some(color::parse_color(value)?)),
    }
}

/// An optional terminal color: absent is an error, empty clears it.
fn optional_terminal_color(value: Option<&str>) -> Result<Option<TerminalColor>, ApplyError> {
    match value {
        None => Err(ValueError::ValueRequired.into()),
        Some("") => Ok(None),
        Some(value) => Ok(Some(TerminalColor::parse(value)?)),
    }
}

/// An optional duration: absent is an error, empty clears it.
fn optional_duration(value: Option<&str>) -> Result<Option<value::Duration>, ApplyError> {
    match value {
        None => Err(ValueError::ValueRequired.into()),
        Some("") => Ok(None),
        Some(value) => Ok(Some(value::Duration::parse(value)?)),
    }
}

/// An optional command: absent is an error, empty clears it.
fn optional_command(value: Option<&str>) -> Result<Option<app::Command>, ApplyError> {
    match value {
        None => Err(ValueError::ValueRequired.into()),
        Some("") => Ok(None),
        Some(value) => Ok(Some(app::Command::parse(Some(value))?)),
    }
}

/// An optional working directory: absent is an error, empty clears it.
fn optional_working_directory(
    value: Option<&str>,
) -> Result<Option<app::WorkingDirectory>, ApplyError> {
    match value {
        None => Err(ValueError::ValueRequired.into()),
        Some("") => Ok(None),
        Some(value) => Ok(Some(app::WorkingDirectory::parse(value)?)),
    }
}

/// An optional metric modifier: absent is an error, empty clears it.
fn optional_modifier(value: Option<&str>) -> Result<Option<font::MetricModifier>, ApplyError> {
    match value {
        None => Err(ValueError::ValueRequired.into()),
        Some("") => Ok(None),
        Some(value) => Ok(Some(font::MetricModifier::parse(value)?)),
    }
}

/// An optional path resolved against the declaring file's directory.
fn optional_path(
    value: Option<&str>,
    origin: Option<&Origin>,
) -> Result<Option<path::PathValue>, ApplyError> {
    let value = required(value)?;
    let Some(mut path) = path::PathValue::parse(value) else {
        return Ok(None);
    };
    path.expand(&base_dir(origin));
    Ok(Some(path))
}

/// Apply a repeatable path value. An empty value clears the list.
fn parse_repeatable_path(
    list: &mut Vec<path::PathValue>,
    value: Option<&str>,
    origin: Option<&Origin>,
) -> Result<(), ApplyError> {
    let value = required(value)?;
    if value.is_empty() {
        list.clear();
        return Ok(());
    }
    if let Some(mut path) = path::PathValue::parse(value) {
        path.expand(&base_dir(origin));
        list.push(path);
    }
    Ok(())
}

/// The directory used to resolve relative paths from a configuration source.
fn base_dir(origin: Option<&Origin>) -> PathBuf {
    origin
        .and_then(|origin| origin.path.parent())
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf()
}

/// Theme files to try in search order, including paths that do not yet exist.
///
/// A `~/` path is expanded and absolute paths are used directly. Other names
/// must not contain a path separator and are looked up in [`file::theme_dirs`]
/// in priority order, matching upstream.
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
        for source in ["\u{feff}window-padding-x = 5\n", "window-padding-x = 5\n"] {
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

        config.load_str("window-padding-balance = false\n", None);
        assert_eq!(config.window.padding_balance, PaddingBalance::False);

        config.load_str("window-padding-balance = true\n", None);
        assert_eq!(config.window.padding_balance, PaddingBalance::True);

        config.load_str("window-padding-balance =\n", None);
        assert_eq!(config.window.padding_balance, PaddingBalance::Equal);
        assert!(config.diagnostics().is_empty());
    }

    #[test]
    fn pixel_scroll_enabled_follows_the_config_value() {
        let mut config = Config::default();
        assert!(!config.mouse.pixel_scroll_enabled());
        config.load_str("scrollback:pixel-scroll = true\n", None);
        assert!(config.mouse.pixel_scroll_enabled());
    }

    #[test]
    fn window_effects_are_independent_and_resettable() {
        let mut config = Config::default();
        assert!(!config.window.shadow);
        for corners in ["auto", "round", "square", "small"] {
            config.load_str(
                &format!("window-shadow = true\nwindow-corners = {corners}\n"),
                None,
            );
            assert!(config.diagnostics().is_empty());
            assert!(config.window.shadow);
            assert_eq!(config.window.corners.as_str(), corners);
        }
        config.load_str("window-shadow =\nwindow-corners =\n", None);
        assert!(!config.window.shadow);
        assert_eq!(config.window.corners, window::WindowCorners::Auto);
        config.load_str("window-corners = invalid\n", None);
        assert_eq!(config.diagnostics().len(), 1);
    }

    #[test]
    fn parses_ported_sections() {
        let mut config = Config::default();
        config.load_str(
            r#"
background = #101010
foreground = white
font-family = Iosevka
font-family = JetBrains Mono
font-size = 14
window-padding-x = 4,8
window-padding-balance = equal
window-decoration = false
keybind = ctrl+shift+x=ignore
palette = 0=#112233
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
        assert_eq!(config.font.family.0, vec!["Iosevka", "JetBrains Mono"]);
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
            "font-ligatures\nfont-feature = calt\nfont-feature = -liga,ss01\n",
            None,
        );
        config.finalize();
        assert!(config.font.ligatures, "a bare key enables ligatures");
        assert_eq!(config.font.feature.0, ["calt", "-liga,ss01"]);
        let formatted = config.format_config();
        assert!(formatted.contains("ligatures = true"));
        assert!(formatted.contains(r#"features = ["calt", "-liga,ss01"]"#));

        let mut config = Config::default();
        config.load_str("font-ligatures =\n", None);
        assert!(!config.font.ligatures, "an empty value resets the default");
    }

    #[test]
    fn clamps_opacity_in_finalize() {
        let mut config = Config::default();
        config.load_str("background-opacity = 2.0\ncursor-opacity = -1\n", None);
        config.finalize();
        assert_eq!(config.background_opacity, 1.0);
        assert_eq!(config.cursor.opacity, 0.0);
    }

    #[test]
    fn parses_background_blur_unfocused() {
        let mut config = Config::default();
        config.load_str(
            "background-blur = true\nbackground-blur-unfocused = true\n",
            None,
        );
        assert!(config.background_blur.enabled());
        assert!(config.background_blur_unfocused);

        // A bare key means true, matching the boolean flag form.
        let mut config = Config::default();
        config.load_str("background-blur-unfocused\n", None);
        assert!(config.background_blur_unfocused);

        // An empty value resets to the default (off).
        let mut config = Config::default();
        config.load_str("background-blur-unfocused =\n", None);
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
        config.load_str("theme = foo\n", None);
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
        config.load_str("theme = light:foo,dark:bar\n", None);
        config.finalize();

        let config = config
            .change_conditional_state(State {
                theme: ConditionalTheme::Dark,
                ..State::default()
            })
            .expect("conditional theme should be relevant");
        assert_eq!(config.conditional_state().theme, ConditionalTheme::Dark);
    }

    // Mirrors `cli/args.zig` "parse: empty value resets to default".
    #[test]
    fn empty_value_resets_to_default() {
        let mut config = Config::default();
        config.load_str(
            "font-size = 20\nfont-thicken = true\nfont-family = Test\n\
             font-size =\nfont-thicken =\nfont-family =\n\
             link =\nfont-feature =\nconfig-file =\n",
            None,
        );
        config.finalize();

        assert!(
            config.diagnostics().is_empty(),
            "{:?}",
            config.diagnostics()
        );
        assert_eq!(config.font.size, FontConfig::default().size);
        assert!(!config.font.thicken);
        assert!(config.font.family.0.is_empty());
    }

    // Mirrors `cli/args.zig` "parseIntoField: optional field".
    #[test]
    fn optional_empty_value_unsets() {
        let mut config = Config::default();

        config.load_str("cursor-style-blink = 1\n", None);
        assert_eq!(config.cursor.blink, Some(true));

        config.load_str("cursor-style-blink =\n", None);
        assert_eq!(config.cursor.blink, None);
    }
}
