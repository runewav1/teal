//! The primary terminal emulation structure.
//!
//! This is a port of `src/terminal/Terminal.zig`. A [`Terminal`] owns the
//! primary and alternate screens, the scrolling region, tabstops, and the
//! terminal-level state that is shared by both screens (modes, colors, title,
//! cursor defaults, and the previous printed character).
//!
//! # Divergence from Ghostty
//!
//! - Ghostty allocates through an explicit allocator. Rust owns its data in
//!   `Vec`s and page-list allocations, so fallible allocation is mostly
//!   invisible here. Methods still return [`pagelist::IncreaseCapacityError`]
//!   when an operation can grow a terminal page.
//! - `ScreenSet` stores both screens by value and tracks the active key instead
//!   of using raw pointers. Methods that upstream returns an old `*Screen` use
//!   a boolean or a copied cursor instead, because returning a borrow into
//!   `self` alongside a mutable borrow is not expressible.
//! - The pwd and title are plain byte vectors. Upstream keeps a trailing NUL
//!   sentinel; [`Terminal::get_pwd`] and [`Terminal::get_title`] return borrowed
//!   byte slices instead of sentinel-terminated slices.
//! - The optimized SIMD `printSlice` batching is not reproduced. The public
//!   entry points are semantically identical to calling [`Terminal::print`] for
//!   each codepoint, which is the documented contract upstream and what the
//!   differential tests exercise.
//! - `xt_checksum` uses the concurrently ported [`super::xt_checksum`] types.
//!   [`Terminal::rect_xt_checksum`] resolves the request against the active
//!   screen and honors origin mode.
//! - The VT stream handler (`vtStream` upstream) is deferred with
//!   [`super::stream`]; this module does not implement it.
//! - `deccolm` and `switch_screen_mode` keep their upstream behavior, but
//!   `resize` recovers from alternate-screen failures by dropping the inactive
//!   alternate screen, matching the active-screen rules upstream as closely as
//!   Rust ownership allows. The allocation-failure tripwire tests are not
//!   portable without an allocator fault injector.
//! - Kitty graphics scaffolding follows the adapted
//!   [`super::kitty::graphics_exec`] API, which takes explicit cell metrics and
//!   a scroll region instead of a `Terminal`. Scrolling marks image placements
//!   dirty, but the two-phase placement-margin adjustment around partial
//!   scroll regions is not ported; row contents and text scrolling are
//!   unaffected.

use super::ansi;
use super::apc::glyph;
use super::charsets;
use super::color;
use super::csi;
use super::kitty;
use super::modes::{Mode, ModePacked, ModeState};
use super::mouse;
use super::osc;
use super::page::{Cell, Wide};
use super::pagelist::{self, Pin};
use super::point::{Coordinate, Point, Tag};
use super::screen::{
    PrintOptions, SavedCursor, ScreenScroll, SemanticClear, SemanticContentUpdate,
};
use super::screen_set::{Key, ScreenSet};
use super::size::CellCountInt;
use super::style;
use super::tabstops::Tabstops;
use super::xt_checksum;

/// Default tabstop interval.
const TABSTOP_INTERVAL: usize = 8;

/// The set of screens behind this terminal (primary and alternate).
pub struct Terminal {
    /// The terminal screens.
    pub screens: ScreenSet,

    /// Whether we're currently writing to the status line (DECSASD/DECSSDT).
    /// The status line itself is not supported; data written there is dropped.
    pub status_display: ansi::StatusDisplay,

    /// Where the tabstops are.
    pub tabstops: Tabstops,

    /// The size of the terminal in cells.
    pub rows: CellCountInt,
    pub cols: CellCountInt,

    /// The size of the screen in pixels.
    pub width_px: u32,
    pub height_px: u32,

    /// The current scrolling region.
    pub scrolling_region: ScrollingRegion,

    /// The last reported pwd, if any.
    pub pwd: Vec<u8>,

    /// The title set by escape sequences (OSC 0/2).
    pub title: Vec<u8>,

    /// The color state for this terminal.
    pub colors: Colors,

    /// The previous printed character, used by CSI b (REP).
    pub previous_char: Option<u32>,

    /// The modes active on this terminal.
    pub modes: ModeState,

    /// Terminal-level cursor state shared by all screens.
    pub cursor: Cursor,

    /// The checksum variant restored by RIS and DECSTR.
    pub default_xt_checksum: xt_checksum::Flags,

    /// The most recently set mouse shape.
    pub mouse_shape: mouse::Shape,

    /// Per-session Glyph Protocol registrations.
    pub glyph_glossary: glyph::Glossary,

    /// Kitty drag and drop protocol state. Allocated when a client registers
    /// with `t=a` and freed when it unregisters.
    pub kitty_dnd: Option<Box<kitty::dnd::State>>,

    /// Packed terminal flags.
    pub flags: Flags,

    /// Count of explicit cursor positionings by the client: CUP/HVP and VPA,
    /// but not CHA/HPA or relative movement. Wraps on overflow; compare for
    /// equality only.
    ///
    /// Not part of upstream Ghostty. Renderers debounce the cursor trail on
    /// changes to this, mirroring Kitty's `position_changed_by_client_at`.
    pub cursor_positioned_by_client: u64,
}

/// The terminal color state, usually seeded from configuration.
#[derive(Clone)]
pub struct Colors {
    pub background: color::DynamicRGB,
    pub foreground: color::DynamicRGB,
    pub cursor: color::DynamicRGB,
    pub palette: color::DynamicPalette,
}

impl Colors {
    /// Colors with no overrides and the built-in palette.
    pub fn default_colors() -> Self {
        Self {
            background: color::DynamicRGB::UNSET,
            foreground: color::DynamicRGB::UNSET,
            cursor: color::DynamicRGB::UNSET,
            palette: color::DynamicPalette::new_builtin(),
        }
    }
}

impl Default for Colors {
    fn default() -> Self {
        Self::default_colors()
    }
}

/// Terminal-level dirty flags. These are separate from the per-screen flags.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Dirty {
    /// The palette changed.
    pub palette: bool,
    /// Reverse colors mode changed.
    pub reverse_colors: bool,
    /// The screen was cleared by a screen change or erase.
    pub clear: bool,
    /// The pre-edit changed.
    pub preedit: bool,
    /// Glyph Protocol registrations may have changed.
    pub glyph_glossary: bool,
}

/// The scrolling region. Top/bottom and left/right are inclusive and
/// zero-indexed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScrollingRegion {
    /// Top margin row.
    pub top: CellCountInt,
    /// Bottom margin row.
    pub bottom: CellCountInt,
    /// Left margin column.
    pub left: CellCountInt,
    /// Right margin column.
    pub right: CellCountInt,
}

impl ScrollingRegion {
    /// The full-screen region for the given dimensions.
    pub const fn full(cols: CellCountInt, rows: CellCountInt) -> Self {
        Self {
            top: 0,
            bottom: rows.saturating_sub(1),
            left: 0,
            right: cols.saturating_sub(1),
        }
    }
}

/// Terminal-level cursor state shared by all screens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cursor {
    /// Whether the visible cursor follows the configured defaults.
    pub is_default: bool,
    /// Configured style restored by DECSCUSR default, RIS and DECSTR.
    pub default_style: screen::CursorStyle,
    /// Configured blink restored by DECSCUSR default, RIS and DECSTR.
    pub default_blink: Option<bool>,
}

impl Default for Cursor {
    fn default() -> Self {
        Self {
            is_default: true,
            default_style: screen::CursorStyle::Block,
            default_blink: Some(false),
        }
    }
}

/// Terminal got its name from the field, so this alias keeps the ported type
/// local without shadowing `super::screen::CursorStyle` elsewhere.
use super::screen;

/// The mouse shift capture setting (XTSHIFTESCAPE).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum MouseShiftCapture {
    /// No explicit setting.
    #[default]
    Null,
    /// Capture disabled.
    False,
    /// Capture enabled.
    True,
}

/// Packed terminal flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Flags {
    /// Whether the shell redraws prompts on resize (OSC 133 `redraw`).
    pub shell_redraws_prompt: osc::semantic_prompt::Redraw,
    /// Set via `ESC[4;2m`.
    pub modify_other_keys_2: bool,
    /// The last mouse event mode.
    pub mouse_event: mouse::Event,
    /// The last mouse format.
    pub mouse_format: mouse::Format,
    /// Whether shift is captured for the mouse protocol.
    pub mouse_shift_capture: MouseShiftCapture,
    /// DECRQCRA checksum variant.
    pub xt_checksum: xt_checksum::Flags,
    /// Whether the window is focused.
    pub focused: bool,
    /// Whether the terminal view may be visible.
    pub visible: bool,
    /// Whether a resize may pull rows out of scrollback.
    pub resize_pull_scrollback: bool,
    /// Password entry mode (from termios).
    pub password_input: bool,
    /// Whether selection scrolling is enabled.
    pub selection_scroll: bool,
    /// Renderer/search dirty hint.
    pub search_viewport_dirty: bool,
    /// Renderer dirty flags.
    pub dirty: Dirty,
}

impl Default for Flags {
    fn default() -> Self {
        Self {
            shell_redraws_prompt: osc::semantic_prompt::Redraw::True,
            modify_other_keys_2: false,
            mouse_event: mouse::Event::None,
            mouse_format: mouse::Format::X10,
            mouse_shift_capture: MouseShiftCapture::Null,
            xt_checksum: xt_checksum::Flags::default(),
            focused: true,
            visible: true,
            resize_pull_scrollback: true,
            password_input: false,
            selection_scroll: false,
            search_viewport_dirty: false,
            dirty: Dirty::default(),
        }
    }
}

/// Terminal construction options.
#[derive(Clone)]
pub struct Options {
    /// Grid columns. Must be at least one.
    pub cols: CellCountInt,
    /// Grid rows. Must be at least one.
    pub rows: CellCountInt,
    /// Maximum scrollback bytes. `None` is unlimited, zero disables it.
    pub max_scrollback_bytes: Option<usize>,
    /// Maximum physical scrollback rows. `None` is unlimited.
    pub max_scrollback_lines: Option<usize>,
    /// Initial colors.
    pub colors: Colors,
    /// Default modes, restored by a reset.
    pub default_modes: ModePacked,
    /// Cursor style restored by DECSCUSR default, RIS and DECSTR.
    pub default_cursor_style: screen::CursorStyle,
    /// Cursor blink restored by DECSCUSR default, RIS and DECSTR.
    pub default_cursor_blink: Option<bool>,
    /// Checksum variant restored by RIS and DECSTR.
    pub default_xt_checksum: xt_checksum::Flags,
    /// Total Kitty image storage limit in bytes.
    pub kitty_image_storage_limit: usize,
    /// Allowed Kitty image loading media.
    pub kitty_image_loading_limits: kitty::graphics_image::Limits,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            cols: 80,
            rows: 24,
            max_scrollback_bytes: Some(10_000),
            max_scrollback_lines: None,
            colors: Colors::default(),
            default_modes: ModePacked::default(),
            default_cursor_style: screen::CursorStyle::Block,
            default_cursor_blink: Some(false),
            default_xt_checksum: xt_checksum::Flags::default(),
            kitty_image_storage_limit: screen::DEFAULT_KITTY_IMAGE_STORAGE_LIMIT,
            kitty_image_loading_limits: kitty::graphics_image::Limits::direct(),
        }
    }
}

/// Failure to initialize a terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InitError {
    /// `cols` or `rows` was zero.
    InvalidValue,
    /// The page list could not be allocated.
    Page(pagelist::PageError),
}

impl From<screen::InitError> for InitError {
    fn from(value: screen::InitError) -> Self {
        Self::Page(value)
    }
}

/// Resize request, with optional per-cell pixel geometry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Resize {
    pub cols: CellCountInt,
    pub rows: CellCountInt,
    pub cell_size_px: Option<CellSizePx>,
}

/// Pixel dimensions of one cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CellSizePx {
    pub width: u32,
    pub height: u32,
}

/// Failure to resize.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResizeError {
    /// Allocation failed.
    OutOfMemory,
    /// A dimension was zero.
    InvalidValue,
}

impl From<pagelist::ResizeError> for ResizeError {
    fn from(value: pagelist::ResizeError) -> Self {
        match value {
            pagelist::ResizeError::OutOfMemory => Self::OutOfMemory,
        }
    }
}

/// Amount of compression work requested from [`Terminal::compress`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompressionMode {
    /// One bounded step.
    Incremental,
    /// A full pass.
    Full,
}

/// Scheduling result of [`Terminal::compress`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompressionResult {
    /// Compression is unavailable.
    Unsupported,
    /// More work remains.
    Pending,
    /// Compression completed.
    Complete,
}

/// DECCOLM width modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeccolmMode {
    /// 80 columns.
    Cols80,
    /// 132 columns.
    Cols132,
}

/// Legacy alternate-screen mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwitchScreenMode {
    /// Mode 47.
    Mode47,
    /// Mode 1047.
    Mode1047,
    /// Mode 1049.
    Mode1049,
}

/// The type of a semantic prompt row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SemanticPrompt {
    /// A primary prompt.
    Prompt,
    /// A continuation of a prompt.
    PromptContinuation,
    /// User input.
    Input,
    /// Command output.
    Command,
}

/// A viewport scroll request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScrollViewport {
    Top,
    Bottom,
    Delta(isize),
    Row(usize),
    DeltaPrompt(isize),
}

impl Terminal {
    /// Initialize a terminal.
    pub fn init(opts: Options) -> Result<Self, InitError> {
        if opts.cols == 0 || opts.rows == 0 {
            return Err(InitError::InvalidValue);
        }

        let mut screens = ScreenSet::init(screen::Options {
            cols: opts.cols,
            rows: opts.rows,
            max_scrollback_bytes: opts.max_scrollback_bytes,
            max_scrollback_lines: opts.max_scrollback_lines,
        })?;
        {
            let primary = screens.get_mut(Key::Primary).expect("primary screen");
            primary.set_kitty_image_limit(opts.kitty_image_storage_limit);
            primary.kitty_images.image_limits = opts.kitty_image_loading_limits.clone();
        }

        let mut result = Self {
            screens,
            status_display: ansi::StatusDisplay::Main,
            tabstops: Tabstops::init(usize::from(opts.cols), TABSTOP_INTERVAL),
            rows: opts.rows,
            cols: opts.cols,
            width_px: 0,
            height_px: 0,
            scrolling_region: ScrollingRegion::full(opts.cols, opts.rows),
            pwd: Vec::new(),
            title: Vec::new(),
            colors: opts.colors,
            previous_char: None,
            modes: ModeState {
                values: opts.default_modes,
                saved: ModePacked::default(),
                default: opts.default_modes,
            },
            cursor: Cursor {
                is_default: true,
                default_style: opts.default_cursor_style,
                default_blink: opts.default_cursor_blink,
            },
            default_xt_checksum: opts.default_xt_checksum,
            mouse_shape: mouse::Shape::Text,
            glyph_glossary: glyph::Glossary::new(),
            kitty_dnd: None,
            flags: Flags::default(),
            cursor_positioned_by_client: 0,
        };
        result.flags.xt_checksum = opts.default_xt_checksum;
        result.set_cursor_style(ansi::CursorStyle::Default);
        Ok(result)
    }

    /// Release terminal resources. Owned Rust values are released on drop.
    pub fn deinit(self) {}

    /// Create a new VT parser stream bound to this terminal.
    ///
    /// Important: this creates a new stream each time with fresh parser
    /// state. Store and reuse the returned stream when escape sequences may
    /// be split across write boundaries.
    pub fn vt_stream(&mut self) -> super::stream_terminal::Stream {
        let mut options = super::stream::Options::new(super::stream_terminal::Handler::new(self));
        options.allocator = true;
        super::stream_terminal::Stream::new(options)
    }

    /// Create the handler used by [`Terminal::vt_stream`].
    pub fn vt_handler(&mut self) -> super::stream_terminal::Handler {
        super::stream_terminal::Handler::new(self)
    }

    // -----------------------------------------------------------------
    // Colors
    // -----------------------------------------------------------------

    /// Return the current color for an xterm OSC color target.
    ///
    /// Unsupported dynamic and special colors return `None`. The cursor color
    /// falls back to the foreground color when unset, matching xterm.
    pub fn color_for_xterm(&self, target: osc::color::Target) -> Option<color::RGB> {
        match target {
            osc::color::Target::Palette(i) => Some(self.colors.palette.current[usize::from(i)]),
            osc::color::Target::Dynamic(dynamic) => match dynamic {
                color::Dynamic::Foreground => self.colors.foreground.get(),
                color::Dynamic::Background => self.colors.background.get(),
                color::Dynamic::Cursor => self
                    .colors
                    .cursor
                    .get()
                    .or_else(|| self.colors.foreground.get()),
                _ => None,
            },
            osc::color::Target::Special(_) => None,
        }
    }

    /// Return the current color for a Kitty color protocol key.
    pub fn color_for_kitty(&self, key: kitty::color::Kind) -> Option<color::RGB> {
        match key {
            kitty::color::Kind::Palette(i) => Some(self.colors.palette.current[usize::from(i)]),
            kitty::color::Kind::Special(special) => match special {
                kitty::color::Special::Foreground => self.colors.foreground.get(),
                kitty::color::Special::Background => self.colors.background.get(),
                kitty::color::Special::Cursor => self.colors.cursor.get(),
                _ => None,
            },
        }
    }

    // -----------------------------------------------------------------
    // Checksum
    // -----------------------------------------------------------------

    /// Set the checksum variant restored by RIS and DECSTR. This also changes
    /// the current variant, like [`ModeState::set_default`].
    pub fn set_default_xt_checksum(&mut self, flags: xt_checksum::Flags) {
        self.default_xt_checksum = flags;
        self.flags.xt_checksum = flags;
    }

    /// Compute the DECRQCRA checksum of a rectangle of the active area.
    pub fn rect_xt_checksum(&self, req: xt_checksum::Request) -> u16 {
        let origin = if self.modes.get(Mode::Origin) {
            Some(xt_checksum::ScrollingRegion {
                top: self.scrolling_region.top,
                bottom: self.scrolling_region.bottom,
                left: self.scrolling_region.left,
                right: self.scrolling_region.right,
            })
        } else {
            None
        };
        let screen = self.screens.active();
        xt_checksum::compute(
            screen,
            req.selection(&screen.pages, origin),
            self.flags.xt_checksum,
        )
    }

    // -----------------------------------------------------------------
    // Cursor appearance
    // -----------------------------------------------------------------

    /// Change the cursor shape and blink behavior.
    pub fn set_cursor_style(&mut self, value: ansi::CursorStyle) {
        self.cursor.is_default = value == ansi::CursorStyle::Default;

        self.modes.set(
            Mode::CursorBlinking,
            match value {
                ansi::CursorStyle::Default => self.cursor.default_blink.unwrap_or(true),
                ansi::CursorStyle::SteadyBlock
                | ansi::CursorStyle::SteadyBar
                | ansi::CursorStyle::SteadyUnderline => false,
                ansi::CursorStyle::BlinkingBlock
                | ansi::CursorStyle::BlinkingBar
                | ansi::CursorStyle::BlinkingUnderline => true,
            },
        );

        self.screens.active_mut().cursor.cursor_style = match value {
            ansi::CursorStyle::Default => self.cursor.default_style,
            ansi::CursorStyle::BlinkingBlock | ansi::CursorStyle::SteadyBlock => {
                screen::CursorStyle::Block
            }
            ansi::CursorStyle::BlinkingBar | ansi::CursorStyle::SteadyBar => {
                screen::CursorStyle::Bar
            }
            ansi::CursorStyle::BlinkingUnderline | ansi::CursorStyle::SteadyUnderline => {
                screen::CursorStyle::Underline
            }
        };
    }

    /// Change the default cursor shape.
    pub fn set_default_cursor_style(&mut self, style: screen::CursorStyle) {
        self.cursor.default_style = style;
        if self.cursor.is_default {
            self.set_cursor_style(ansi::CursorStyle::Default);
        }
    }

    /// Change the default cursor blink behavior.
    pub fn set_default_cursor_blink(&mut self, blink: Option<bool>) {
        self.cursor.default_blink = blink;
        if self.cursor.is_default {
            self.set_cursor_style(ansi::CursorStyle::Default);
        }
    }

    // -----------------------------------------------------------------
    // Scrollback limits
    // -----------------------------------------------------------------

    /// Change the primary screen's maximum scrollback bytes.
    pub fn set_scrollback_max_bytes(&mut self, max: Option<usize>) {
        let primary = self.screens.get_mut(Key::Primary).expect("primary screen");
        primary.pages.set_max_bytes(max);
        primary.no_scrollback = max == Some(0);
        primary.kitty_images.mark_dirty();
        if primary.no_scrollback {
            primary.erase_history(None);
        }
    }

    /// Change the primary screen's maximum physical scrollback rows.
    pub fn set_scrollback_max_lines(&mut self, max: Option<usize>) {
        let primary = self.screens.get_mut(Key::Primary).expect("primary screen");
        primary.pages.set_max_lines(max);
        primary.kitty_images.mark_dirty();
    }

    // -----------------------------------------------------------------
    // Printing
    // -----------------------------------------------------------------

    /// Print a UTF-8 encoded string.
    pub fn print_string(&mut self, str: &[u8]) -> Result<(), PrintStringError> {
        let str = std::str::from_utf8(str).map_err(|_| PrintStringError::InvalidUtf8)?;
        for ch in str.chars() {
            match ch {
                '\n' => {
                    self.carriage_return();
                    self.linefeed()?;
                }
                _ => self.print(ch as u32)?,
            }
        }
        Ok(())
    }

    /// Print the previous character `count_req` times.
    pub fn print_repeat(
        &mut self,
        count_req: usize,
    ) -> Result<(), pagelist::IncreaseCapacityError> {
        let Some(c) = self.previous_char else {
            return Ok(());
        };
        for _ in 0..count_req.max(1) {
            self.print(c)?;
        }
        Ok(())
    }

    /// Print multiple codepoints.
    pub fn print_slice(&mut self, cps: &[u32]) -> Result<(), pagelist::IncreaseCapacityError> {
        for &cp in cps {
            self.print(cp)?;
        }
        Ok(())
    }

    /// Print printable ASCII bytes.
    pub fn print_slice_ascii(
        &mut self,
        bytes: &[u8],
    ) -> Result<(), pagelist::IncreaseCapacityError> {
        for &b in bytes {
            debug_assert!(
                (0x20..=0x7F).contains(&b),
                "non-printable byte in printSliceAscii"
            );
            self.print(u32::from(b))?;
        }
        Ok(())
    }

    /// Print one codepoint.
    pub fn print(&mut self, c: u32) -> Result<(), pagelist::IncreaseCapacityError> {
        if self.status_display != ansi::StatusDisplay::Main {
            return Ok(());
        }

        let full_width =
            self.scrolling_region.left == 0 && self.scrolling_region.right == self.cols - 1;
        let insert = self.modes.get(Mode::Insert);
        let grapheme = self.modes.get(Mode::GraphemeCluster);
        let wraparound = self.modes.get(Mode::Wraparound);

        // The simple full-width path is entirely handled by `Screen`. Insert
        // mode and horizontal margins need terminal-level cursor control, so
        // those take the path below.
        if full_width && !insert {
            let width = if c <= 0xFF {
                1
            } else {
                screen::codepoint_width(c)
            };
            let can_cluster = c > 255 && grapheme && self.screens.active().cursor.x > 0;
            if width > 0 && !can_cluster {
                if !self.screens.active().cursor.pending_wrap || !wraparound {
                    self.clear_wide_at_cursor();
                }
                self.previous_char = Some(c);
            }
            let opts = PrintOptions {
                grapheme_cluster: grapheme,
                wraparound,
            };
            self.screens.active_mut().print_with_options(c, opts)?;
            if c == kitty::graphics::PLACEHOLDER {
                self.mark_cursor_kitty_placeholder();
            }
            return Ok(());
        }

        // Consume a single shift. The charset applies to exactly one
        // character, including one that attaches to the previous cell.
        let charset = {
            let state = &mut self.screens.active_mut().charset;
            let key = state.single_shift.take().unwrap_or(state.gl);
            state.charsets.get(key)
        };

        // Grapheme clustering and zero-width attachment depend on horizontal
        // cell neighbors and are fully implemented by the screen printer. With
        // margins those cases are rare; delegate them so they remain correct.
        let width = if c <= 0xFF {
            1
        } else {
            screen::codepoint_width(c)
        };
        if width == 0 || (c > 255 && grapheme && self.screens.active().cursor.x > 0) {
            if width > 0 {
                self.previous_char = Some(c);
            }
            let opts = PrintOptions {
                grapheme_cluster: grapheme,
                wraparound,
            };
            self.screens.active_mut().print_with_options(c, opts)?;
            return Ok(());
        }

        self.previous_char = Some(c);

        let mut right_limit = if self.screens.active().cursor.x > self.scrolling_region.right {
            self.cols
        } else {
            self.scrolling_region.right + 1
        };

        if self.screens.active().cursor.pending_wrap {
            if wraparound {
                self.print_wrap()?;
                right_limit = self.scrolling_region.right + 1;
            } else {
                self.screens.active_mut().cursor.pending_wrap = false;
            }
        }

        if insert && usize::from(self.screens.active().cursor.x) + width < usize::from(self.cols) {
            self.insert_blanks(width);
        }

        self.clear_wide_at_cursor();

        match width {
            1 => {
                self.screens
                    .active_mut()
                    .print_cell(c, Wide::Narrow, charset);
            }
            2 => {
                if right_limit - self.scrolling_region.left > 1 {
                    if self.screens.active().cursor.x == right_limit - 1 {
                        if !wraparound {
                            return Ok(());
                        }

                        if right_limit == self.cols {
                            let pin = self.screens.active().cursor_pin();
                            let rac = self.screens.active_mut().pages.pin_row_and_cell(pin);
                            // SAFETY: the row belongs to the cursor's page.
                            unsafe { (*rac.row).set_wrap(true) };
                            self.print_cell_wide(0, Wide::SpacerHead);
                        } else {
                            self.print_cell_wide(0, Wide::Narrow);
                        }
                        self.print_wrap()?;
                        right_limit = self.scrolling_region.right + 1;
                    }

                    self.print_cell_wide(c, Wide::Wide);
                    self.screens.active_mut().cursor_right(1);
                    self.print_cell_wide(0, Wide::SpacerTail);
                } else {
                    self.print_cell_wide(0, Wide::Narrow);
                }
            }
            _ => unreachable!("codepoint width is at most two"),
        }

        if c == kitty::graphics::PLACEHOLDER {
            self.mark_cursor_kitty_placeholder();
        }

        if self.screens.active().cursor.x == right_limit - 1 {
            self.screens.active_mut().cursor.pending_wrap = true;
        } else {
            self.screens.active_mut().cursor_right(1);
        }

        Ok(())
    }

    fn print_cell_wide(&mut self, c: u32, wide: Wide) {
        self.screens
            .active_mut()
            .print_cell(c, wide, charsets::Charset::Utf8);
    }

    /// Clear either half of a wide character under the cursor before a
    /// printable codepoint overwrites it. `Screen`'s simplified write path
    /// does not do this cleanup itself.
    fn clear_wide_at_cursor(&mut self) {
        let pin = self.screens.active().cursor_pin();
        let cols = self.screens.active().pages.node_cols(pin.node);
        let blank = self.screens.active().blank_cell();
        let page = self.screens.active_mut().pages.page(pin.node);
        let row = page.get_row(usize::from(pin.y));
        let x = usize::from(pin.x);
        // SAFETY: the cursor cell belongs to this page's row.
        let wide = unsafe { (*row).cells().ptr(page.memory).add(x).read().wide() };
        match wide {
            Wide::Wide => {
                if x + 1 < cols {
                    // SAFETY: the spacer tail is the next cell in the row.
                    unsafe { page.clear_cells(row, x + 1, x + 2, blank) };
                }
                self.clear_previous_row_spacer_head(pin);
            }
            Wide::SpacerTail => {
                if x > 0 {
                    // SAFETY: the wide base is the previous cell in the row.
                    unsafe { page.clear_cells(row, x - 1, x, blank) };
                }
                self.clear_previous_row_spacer_head(pin);
            }
            Wide::Narrow | Wide::SpacerHead => {}
        }
    }

    fn clear_previous_row_spacer_head(&mut self, pin: Pin) {
        let cursor = self.screens.active().cursor.clone();
        if cursor.y == 0 || cursor.x > 1 {
            return;
        }
        let Some(prev) = self.screens.active().pages.pin_up(pin, 1) else {
            return;
        };
        let cols = self.screens.active().pages.node_cols(prev.node);
        let blank = self.screens.active().blank_cell();
        let page = self.screens.active_mut().pages.page(prev.node);
        let row = page.get_row(usize::from(prev.y));
        // SAFETY: the last cell belongs to the previous row.
        let wide = unsafe { (*row).cells().ptr(page.memory).add(cols - 1).read().wide() };
        if wide == Wide::SpacerHead {
            // SAFETY: the last cell belongs to the previous row.
            unsafe { page.clear_cells(row, cols - 1, cols, blank) };
        }
    }

    fn mark_cursor_kitty_placeholder(&mut self) {
        let pin = self.screens.active().cursor_pin();
        let rac = self.screens.active_mut().pages.pin_row_and_cell(pin);
        // SAFETY: the row belongs to the cursor's page.
        unsafe { (*rac.row).set_kitty_virtual_placeholder(true) };
    }

    fn print_wrap(&mut self) -> Result<(), pagelist::IncreaseCapacityError> {
        let mark_wrap = self.screens.active().cursor.x == self.cols - 1;
        if mark_wrap {
            let pin = self.screens.active().cursor_pin();
            let rac = self.screens.active_mut().pages.pin_row_and_cell(pin);
            // SAFETY: the row belongs to the cursor's page.
            unsafe { (*rac.row).set_wrap(true) };
        }

        let old_semantic = self.screens.active().cursor.semantic_content;
        let old_semantic_clear = self.screens.active().cursor.semantic_content_clear_eol;

        self.index()?;
        self.screens
            .active_mut()
            .cursor_horizontal_absolute(self.scrolling_region.left);

        let screen = self.screens.active_mut();
        screen.cursor.semantic_content = old_semantic;
        screen.cursor.semantic_content_clear_eol = old_semantic_clear;
        if old_semantic == super::page::SemanticContent::Prompt {
            let pin = screen.cursor_pin();
            let rac = screen.pages.pin_row_and_cell(pin);
            // SAFETY: the row belongs to the cursor's page.
            unsafe {
                (*rac.row).set_semantic_prompt(super::page::SemanticPrompt::PromptContinuation)
            };
        }

        if mark_wrap {
            let pin = screen.cursor_pin();
            let rac = screen.pages.pin_row_and_cell(pin);
            // SAFETY: the row belongs to the cursor's page.
            unsafe { (*rac.row).set_wrap_continuation(true) };
        }

        screen.assert_integrity();
        Ok(())
    }

    // -----------------------------------------------------------------
    // Charsets
    // -----------------------------------------------------------------

    /// Set a charset into the given slot.
    pub fn configure_charset(&mut self, slot: charsets::Slots, set: charsets::Charset) {
        self.screens.active_mut().charset.charsets.set(slot, set);
    }

    /// Invoke a charset in a slot. With `single` true this applies to exactly
    /// one character and must target GL.
    pub fn invoke_charset(
        &mut self,
        active: charsets::ActiveSlot,
        slot: charsets::Slots,
        single: bool,
    ) {
        if single {
            debug_assert!(active == charsets::ActiveSlot::GL);
            self.screens.active_mut().charset.single_shift = Some(slot);
            return;
        }

        match active {
            charsets::ActiveSlot::GL => self.screens.active_mut().charset.gl = slot,
            charsets::ActiveSlot::GR => self.screens.active_mut().charset.gr = slot,
        }
    }

    // -----------------------------------------------------------------
    // Cursor movement
    // -----------------------------------------------------------------

    /// Carriage return moves the cursor to the first column.
    pub fn carriage_return(&mut self) {
        self.screens.active_mut().cursor.pending_wrap = false;
        let x = self.screens.active().cursor.x;
        let target = if self.modes.get(Mode::Origin) || x >= self.scrolling_region.left {
            self.scrolling_region.left
        } else {
            0
        };
        self.screens.active_mut().cursor_horizontal_absolute(target);
    }

    /// Linefeed moves the cursor to the next line.
    pub fn linefeed(&mut self) -> Result<(), pagelist::IncreaseCapacityError> {
        self.index()?;
        if self.modes.get(Mode::Linefeed) {
            self.carriage_return();
        }
        Ok(())
    }

    /// Backspace moves the cursor back one column.
    pub fn backspace(&mut self) {
        self.cursor_left(1);
    }

    /// Move the cursor up, clamped by the scrolling region.
    pub fn cursor_up(&mut self, count_req: usize) {
        self.screens.active_mut().cursor.pending_wrap = false;
        let cy = self.screens.active().cursor.y;
        let max = if cy >= self.scrolling_region.top {
            cy - self.scrolling_region.top
        } else {
            cy
        };
        let count = cell_count(count_req.max(1)).min(max);
        self.screens.active_mut().cursor_up(count);
    }

    /// Move the cursor down, clamped by the scrolling region. Does not scroll.
    pub fn cursor_down(&mut self, count_req: usize) {
        self.screens.active_mut().cursor.pending_wrap = false;
        let cy = self.screens.active().cursor.y;
        let max = if cy <= self.scrolling_region.bottom {
            self.scrolling_region.bottom - cy
        } else {
            self.rows - cy - 1
        };
        let count = cell_count(count_req.max(1)).min(max);
        self.screens.active_mut().cursor_down(count);
    }

    /// Move the cursor right, clamped by the scrolling region. Does not scroll.
    pub fn cursor_right(&mut self, count_req: usize) {
        self.screens.active_mut().cursor.pending_wrap = false;
        let cx = self.screens.active().cursor.x;
        let max = if cx <= self.scrolling_region.right {
            self.scrolling_region.right - cx
        } else {
            self.cols - cx - 1
        };
        let count = cell_count(count_req.max(1)).min(max);
        self.screens.active_mut().cursor_right(count);
    }

    /// Move the cursor left. Reverse-wrap modes move between soft-wrapped rows.
    pub fn cursor_left(&mut self, count_req: usize) {
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum WrapMode {
            None,
            Reverse,
            ReverseExtended,
        }

        let wrap_mode = if !self.modes.get(Mode::Wraparound) {
            WrapMode::None
        } else if self.modes.get(Mode::ReverseWrapExtended) {
            WrapMode::ReverseExtended
        } else if self.modes.get(Mode::ReverseWrap) {
            WrapMode::Reverse
        } else {
            WrapMode::None
        };

        let mut count = count_req.max(1);

        if wrap_mode == WrapMode::None {
            let x = self.screens.active().cursor.x;
            let left_margin = if x < self.scrolling_region.left {
                0
            } else {
                self.scrolling_region.left
            };
            let amount = count.min(usize::from(x - left_margin)) as CellCountInt;
            let screen = self.screens.active_mut();
            screen.cursor_left(amount);
            screen.cursor.pending_wrap = false;
            return;
        }

        if self.screens.active().cursor.pending_wrap {
            count -= 1;
            self.screens.active_mut().cursor.pending_wrap = false;
            if count == 0 {
                return;
            }
        }

        let top = self.scrolling_region.top;
        let bottom = self.scrolling_region.bottom;
        let right_margin = self.scrolling_region.right;
        let left_margin = if self.screens.active().cursor.x < self.scrolling_region.left {
            0
        } else {
            self.scrolling_region.left
        };

        if self.screens.active().cursor.x == left_margin
            && wrap_mode == WrapMode::Reverse
            && self.screens.active().cursor.y <= top
        {
            self.screens.active_mut().cursor_absolute(left_margin, top);
            return;
        }

        loop {
            let max = self.screens.active().cursor.x - left_margin;
            let amount = usize::from(max).min(count) as CellCountInt;
            count -= usize::from(amount);
            self.screens.active_mut().cursor_left(amount);
            if count == 0 {
                break;
            }

            if self.screens.active().cursor.y == top {
                if wrap_mode != WrapMode::ReverseExtended {
                    break;
                }
                self.screens
                    .active_mut()
                    .cursor_absolute(right_margin, bottom);
                count -= 1;
                continue;
            }

            if self.screens.active().cursor.y == 0 {
                debug_assert_eq!(self.screens.active().cursor.x, left_margin);
                break;
            }

            if wrap_mode != WrapMode::ReverseExtended {
                let row = self.screens.active_mut().cursor_row_up(1);
                // SAFETY: `cursor_row_up` returns a row in the cursor page.
                if !unsafe { (*row).wrap() } {
                    break;
                }
            }

            let y = self.screens.active().cursor.y - 1;
            self.screens.active_mut().cursor_absolute(right_margin, y);
            count -= 1;
        }
    }

    /// Save cursor position and related state for the active screen.
    pub fn save_cursor(&mut self) {
        let origin = self.modes.get(Mode::Origin);
        self.screens.active_mut().save_cursor(origin);
    }

    /// Restore cursor position and related state for the active screen.
    pub fn restore_cursor(&mut self) {
        let saved = self.screens.active().saved_cursor.unwrap_or(SavedCursor {
            x: 0,
            y: 0,
            style: style::Style::DEFAULT,
            protected: false,
            pending_wrap: false,
            origin: false,
            charset: screen::CharsetState::default(),
        });

        {
            let screen = self.screens.active_mut();
            screen.cursor.style = saved.style;
            if screen.manual_style_update().is_err() {
                screen.cursor.style = style::Style::DEFAULT;
                let _ = screen.manual_style_update();
            }
            screen.charset = saved.charset;
            screen.cursor.pending_wrap = saved.pending_wrap;
            screen.cursor.protected = saved.protected;
        }

        self.modes.set(Mode::Origin, saved.origin);
        let x = saved.x.min(self.cols - 1);
        let y = saved.y.min(self.rows - 1);
        self.screens.active_mut().cursor_absolute(x, y);
        self.screens.active().assert_integrity();
    }

    /// Set the character protection mode.
    pub fn set_protected_mode(&mut self, mode: ansi::ProtectedMode) {
        match mode {
            ansi::ProtectedMode::Off => {
                self.screens.active_mut().cursor.protected = false;
            }
            ansi::ProtectedMode::Iso => {
                let screen = self.screens.active_mut();
                screen.cursor.protected = true;
                screen.protected_mode = ansi::ProtectedMode::Iso;
            }
            ansi::ProtectedMode::Dec => {
                let screen = self.screens.active_mut();
                screen.cursor.protected = true;
                screen.protected_mode = ansi::ProtectedMode::Dec;
            }
        }
    }

    // -----------------------------------------------------------------
    // Semantic prompts
    // -----------------------------------------------------------------

    /// Perform an OSC 133 semantic prompt command.
    pub fn semantic_prompt(
        &mut self,
        cmd: osc::semantic_prompt::Command,
    ) -> Result<(), pagelist::IncreaseCapacityError> {
        use osc::semantic_prompt::{Action, ClickEvents, PromptKind, Redraw};

        match cmd.action {
            Action::FreshLine => self.semantic_prompt_fresh_line()?,

            Action::FreshLineNewPrompt => {
                self.semantic_prompt_fresh_line()?;
                let kind = cmd.prompt_kind().unwrap_or(PromptKind::Initial);
                self.screens
                    .active_mut()
                    .cursor_set_semantic_content(SemanticContentUpdate::Prompt(kind));

                if let Some(redraw) = cmd.redraw() {
                    self.flags.shell_redraws_prompt = redraw;
                }

                if let Some(click_events) = cmd.click_events() {
                    self.screens.active_mut().semantic_prompt.click =
                        screen::SemanticClick::ClickEvents(click_events);
                } else if let Some(click) = cmd.cl() {
                    self.screens.active_mut().semantic_prompt.click =
                        screen::SemanticClick::Cl(click);
                }
            }

            Action::NewCommand => {
                let command = osc::semantic_prompt::Command {
                    action: Action::FreshLineNewPrompt,
                    options_unvalidated: cmd.options_unvalidated.clone(),
                };
                self.semantic_prompt(command)?;
            }

            Action::PromptStart => {
                let kind = cmd.prompt_kind().unwrap_or(PromptKind::Initial);
                self.screens
                    .active_mut()
                    .cursor_set_semantic_content(SemanticContentUpdate::Prompt(kind));
            }

            Action::EndPromptStartInput => {
                self.screens.active_mut().cursor_set_semantic_content(
                    SemanticContentUpdate::Input(SemanticClear::Explicit),
                );
            }

            Action::EndPromptStartInputTerminateEol => {
                self.screens
                    .active_mut()
                    .cursor_set_semantic_content(SemanticContentUpdate::Input(SemanticClear::Eol));
            }

            Action::EndInputStartOutput => {
                self.screens
                    .active_mut()
                    .cursor_set_semantic_content(SemanticContentUpdate::Output);

                let pin = self.screens.active().cursor_pin();
                let screen = self.screens.active_mut();
                let rac = screen.pages.pin_row_and_cell(pin);
                // SAFETY: the row belongs to the cursor's page.
                if unsafe { (*rac.row).semantic_prompt() } != super::page::SemanticPrompt::None
                    && screen.cursor.x == 0
                {
                    unsafe { (*rac.row).set_semantic_prompt(super::page::SemanticPrompt::None) };
                }
            }

            Action::EndCommand => {
                self.screens
                    .active_mut()
                    .cursor_set_semantic_content(SemanticContentUpdate::Output);
            }
        }

        let _ = (ClickEvents::Absolute, Redraw::Last);
        Ok(())
    }

    fn semantic_prompt_fresh_line(&mut self) -> Result<(), pagelist::IncreaseCapacityError> {
        let left_margin = if self.screens.active().cursor.x < self.scrolling_region.left {
            0
        } else {
            self.scrolling_region.left
        };
        if self.screens.active().cursor.x == left_margin {
            return Ok(());
        }
        self.carriage_return();
        self.index()
    }

    /// True if the cursor is at a semantic prompt.
    pub fn cursor_is_at_prompt(&self) -> bool {
        if self.screens.active_key() == Key::Alternate {
            return false;
        }

        let screen = self.screens.active();
        let pin = screen.cursor_pin();
        // Read the row through a shared borrow by using the page list's
        // read-only accessor.
        let row = unsafe { screen.pages.pin_row_and_cell_ro(pin).row };
        // SAFETY: the row belongs to the cursor's page.
        if unsafe { (*row).semantic_prompt() } != super::page::SemanticPrompt::None {
            return true;
        }

        matches!(
            screen.cursor.semantic_content,
            super::page::SemanticContent::Input | super::page::SemanticContent::Prompt
        )
    }

    // -----------------------------------------------------------------
    // Tabs
    // -----------------------------------------------------------------

    /// Move to the next tabstop.
    pub fn horizontal_tab(&mut self) {
        while self.screens.active().cursor.x < self.scrolling_region.right {
            self.screens.active_mut().cursor_right(1);
            if self
                .tabstops
                .get(usize::from(self.screens.active().cursor.x))
            {
                return;
            }
        }
    }

    /// Move to the previous tabstop.
    pub fn horizontal_tab_back(&mut self) {
        let left_limit = if self.modes.get(Mode::Origin) {
            self.scrolling_region.left
        } else {
            0
        };

        loop {
            if self.screens.active().cursor.x <= left_limit {
                return;
            }
            self.screens.active_mut().cursor_left(1);
            if self
                .tabstops
                .get(usize::from(self.screens.active().cursor.x))
            {
                return;
            }
        }
    }

    /// Clear one or all tabstops.
    pub fn tab_clear(&mut self, cmd: csi::TabClear) {
        match cmd {
            csi::TabClear::Current => {
                let x = usize::from(self.screens.active().cursor.x);
                self.tabstops.unset(x);
            }
            csi::TabClear::All => self.tabstops.reset(0),
            _ => {}
        }
    }

    /// Set a tabstop at the cursor.
    pub fn tab_set(&mut self) {
        let x = usize::from(self.screens.active().cursor.x);
        self.tabstops.set(x);
    }

    /// Reset the tabstops to the default interval.
    pub fn tab_reset(&mut self) {
        self.tabstops.reset(TABSTOP_INTERVAL);
    }

    // -----------------------------------------------------------------
    // Index / margins / scrolling
    // -----------------------------------------------------------------

    /// Move the cursor to the next line, scrolling inside the region if needed.
    pub fn index(&mut self) -> Result<(), pagelist::IncreaseCapacityError> {
        self.screens.active_mut().cursor.pending_wrap = false;

        let semantic = self.screens.active().cursor.semantic_content;
        let semantic_clear = self.screens.active().cursor.semantic_content_clear_eol;

        let cy = self.screens.active().cursor.y;
        let cx = self.screens.active().cursor.x;

        let result = if cy < self.scrolling_region.top || cy > self.scrolling_region.bottom {
            // Outside of the scroll region we move the cursor one line down.
            if cy < self.rows - 1 {
                self.screens.active_mut().cursor_down(1);
            }
            Ok(())
        } else if cy == self.scrolling_region.bottom
            && cx >= self.scrolling_region.left
            && cx <= self.scrolling_region.right
        {
            self.screens.active_mut().kitty_images.mark_dirty();

            if self.scrolling_region.top == 0
                && self.scrolling_region.left == 0
                && self.scrolling_region.right == self.cols - 1
                && (!self.screens.active().no_scrollback || self.scrolling_region.bottom == 0)
            {
                self.screens.active_mut().cursor_scroll_above()
            } else if self.scrolling_region.left != 0
                || self.scrolling_region.right != self.cols - 1
            {
                self.scroll_up(1)
            } else {
                self.screens
                    .active_mut()
                    .cursor_scroll_region_up(usize::from(
                        self.scrolling_region.bottom - self.scrolling_region.top,
                    ))
            }
        } else {
            // Increase the cursor by one, up to the bottom of the scroll region.
            if cy < self.scrolling_region.bottom {
                self.screens.active_mut().cursor_down(1);
            }
            Ok(())
        };

        // The semantic prompt update applies to the row the cursor ends up on,
        // matching upstream's `defer` placement after the move/scroll.
        if semantic != super::page::SemanticContent::Output {
            if semantic_clear {
                let screen = self.screens.active_mut();
                screen.cursor.semantic_content = super::page::SemanticContent::Output;
                screen.cursor.semantic_content_clear_eol = false;
            } else {
                let pin = self.screens.active().cursor_pin();
                let screen = self.screens.active_mut();
                let rac = screen.pages.pin_row_and_cell(pin);
                // SAFETY: the row belongs to the cursor's page.
                unsafe {
                    (*rac.row).set_semantic_prompt(super::page::SemanticPrompt::PromptContinuation)
                };
            }
        } else {
            debug_assert!(!semantic_clear);
        }

        result
    }

    /// Move to the previous line, scrolling down if at the top margin.
    pub fn reverse_index(&mut self) {
        let cursor = self.screens.active().cursor.clone();
        if cursor.y != self.scrolling_region.top
            || cursor.x < self.scrolling_region.left
            || cursor.x > self.scrolling_region.right
        {
            self.cursor_up(1);
            return;
        }
        self.scroll_down(1);
    }

    /// Set the cursor position (1-indexed, origin-relative in origin mode).
    pub fn set_cursor_pos(&mut self, row_req: usize, col_req: usize) {
        let origin = self.modes.get(Mode::Origin);
        let (x_offset, y_offset, x_max, y_max) = if origin {
            (
                self.scrolling_region.left,
                self.scrolling_region.top,
                self.scrolling_region.right + 1,
                self.scrolling_region.bottom + 1,
            )
        } else {
            (0, 0, self.cols, self.rows)
        };

        self.screens.active_mut().cursor.pending_wrap = false;
        let row = if row_req == 0 { 1 } else { row_req };
        let col = if col_req == 0 { 1 } else { col_req };
        let x = usize::from(x_max).min(col.saturating_add(usize::from(x_offset))) - 1;
        let y = usize::from(y_max).min(row.saturating_add(usize::from(y_offset))) - 1;

        let cursor = self.screens.active().cursor.clone();
        if y == usize::from(cursor.y) {
            if x > usize::from(cursor.x) {
                self.screens
                    .active_mut()
                    .cursor_right((x - usize::from(cursor.x)) as CellCountInt);
            } else {
                self.screens
                    .active_mut()
                    .cursor_left((usize::from(cursor.x) - x) as CellCountInt);
            }
            return;
        }

        self.screens
            .active_mut()
            .cursor_absolute(x as CellCountInt, y as CellCountInt);
    }

    fn cursor_pos_for_set(&self) -> (usize, usize) {
        let cursor = self.screens.active().cursor.clone();
        let origin = self.modes.get(Mode::Origin);
        let row = usize::from(cursor.y.saturating_sub(if origin {
            self.scrolling_region.top
        } else {
            0
        })) + 1;
        let col = usize::from(cursor.x.saturating_sub(if origin {
            self.scrolling_region.left
        } else {
            0
        })) + 1;
        (row, col)
    }

    /// Move to the given row (1-indexed), keeping the column (VPA).
    pub fn set_cursor_row(&mut self, row: usize) {
        let (_, col) = self.cursor_pos_for_set();
        self.set_cursor_pos(row, col);
    }

    /// Move to the given column (1-indexed), keeping the row (CHA/HPA).
    pub fn set_cursor_col(&mut self, col: usize) {
        let (row, _) = self.cursor_pos_for_set();
        self.set_cursor_pos(row, col);
    }

    /// Move down by count rows, keeping the column (VPR).
    pub fn cursor_row_relative(&mut self, count: usize) {
        let (row, col) = self.cursor_pos_for_set();
        self.set_cursor_pos(row.saturating_add(count), col);
    }

    /// Move right by count columns, keeping the row (HPR).
    pub fn cursor_col_relative(&mut self, count: usize) {
        let (row, col) = self.cursor_pos_for_set();
        self.set_cursor_pos(row, col.saturating_add(count));
    }

    /// Set the top and bottom margins (1-indexed).
    pub fn set_top_and_bottom_margin(&mut self, top_req: usize, bottom_req: usize) {
        let top = top_req.max(1);
        let bottom = usize::from(self.rows).min(if bottom_req == 0 {
            usize::from(self.rows)
        } else {
            bottom_req
        });
        if top >= bottom {
            return;
        }

        self.scrolling_region.top = (top - 1) as CellCountInt;
        self.scrolling_region.bottom = (bottom - 1) as CellCountInt;
        self.set_cursor_pos(1, 1);
    }

    /// Set the left and right margins (1-indexed).
    pub fn set_left_and_right_margin(&mut self, left_req: usize, right_req: usize) {
        if !self.modes.get(Mode::EnableLeftAndRightMargin) {
            return;
        }

        let left = left_req.max(1);
        let right = usize::from(self.cols).min(if right_req == 0 {
            usize::from(self.cols)
        } else {
            right_req
        });
        if left >= right {
            return;
        }

        self.scrolling_region.left = (left - 1) as CellCountInt;
        self.scrolling_region.right = (right - 1) as CellCountInt;
        self.set_cursor_pos(1, 1);
    }

    /// Scroll the region down by inserting blank lines at the top.
    pub fn scroll_down(&mut self, count: usize) {
        let x = self.screens.active().cursor.x;
        let y = self.screens.active().cursor.y;
        let wrap = self.screens.active().cursor.pending_wrap;

        let kitty = !self.screens.active().kitty_images.placements.is_empty();
        if kitty {
            let region_height =
                usize::from(self.scrolling_region.bottom - self.scrolling_region.top) + 1;
            // Kitty margin adjustment is deferred with the rest of placement
            // scrolling; the row movement below remains correct.
            let _ = region_height;
            self.screens.active_mut().kitty_images.mark_dirty();
        }

        self.screens
            .active_mut()
            .cursor_absolute(self.scrolling_region.left, self.scrolling_region.top);
        self.insert_lines(count);

        self.screens.active_mut().cursor_absolute(x, y);
        self.screens.active_mut().cursor.pending_wrap = wrap;
    }

    /// Scroll the region up by deleting lines from the top.
    pub fn scroll_up(&mut self, count: usize) -> Result<(), pagelist::IncreaseCapacityError> {
        let x = self.screens.active().cursor.x;
        let y = self.screens.active().cursor.y;
        let wrap = self.screens.active().cursor.pending_wrap;

        let full_left_right =
            self.scrolling_region.left == 0 && self.scrolling_region.right == self.cols - 1;
        if self.scrolling_region.top == 0
            && full_left_right
            && (!self.screens.active().no_scrollback
                || self.scrolling_region.bottom == self.rows - 1)
        {
            self.screens.active_mut().kitty_images.mark_dirty();
            let region_height = self.scrolling_region.bottom + 1;
            let adjusted = count.min(usize::from(region_height));
            self.screens
                .active_mut()
                .cursor_absolute(0, self.scrolling_region.bottom);
            for _ in 0..adjusted {
                self.screens.active_mut().cursor_scroll_above()?;
            }
            self.screens.active_mut().cursor_absolute(x, y);
            self.screens.active_mut().cursor.pending_wrap = wrap;
            return Ok(());
        }

        self.screens
            .active_mut()
            .cursor_absolute(self.scrolling_region.left, self.scrolling_region.top);
        self.delete_lines(count);
        self.screens.active_mut().cursor_absolute(x, y);
        self.screens.active_mut().cursor.pending_wrap = wrap;
        Ok(())
    }

    /// Scroll the viewport.
    pub fn scroll_viewport(&mut self, behavior: ScrollViewport) {
        self.screens.active_mut().scroll(match behavior {
            ScrollViewport::Top => ScreenScroll::Top,
            ScrollViewport::Bottom => ScreenScroll::Active,
            ScrollViewport::Delta(delta) => ScreenScroll::DeltaRow(delta),
            ScrollViewport::Row(row) => ScreenScroll::Row(row),
            ScrollViewport::DeltaPrompt(delta) => ScreenScroll::DeltaPrompt(delta),
        });
    }

    /// Current compression activity token.
    pub fn compression_activity(&self) -> u64 {
        self.screens
            .get(Key::Primary)
            .expect("primary screen")
            .pages
            .compression_activity()
    }

    /// Compress cold scrollback memory.
    pub fn compress(&mut self, mode: CompressionMode) -> CompressionResult {
        let pages = &mut self
            .screens
            .get_mut(Key::Primary)
            .expect("primary screen")
            .pages;
        let result = pages.compress(match mode {
            CompressionMode::Incremental => pagelist::CompressionMode::Incremental,
            CompressionMode::Full => pagelist::CompressionMode::Full,
        });

        match result {
            pagelist::IncrementalCompressionResult::Unsupported => CompressionResult::Unsupported,
            pagelist::IncrementalCompressionResult::Pending => CompressionResult::Pending,
            pagelist::IncrementalCompressionResult::Complete => CompressionResult::Complete,
        }
    }

    // -----------------------------------------------------------------
    // Line and character editing
    // -----------------------------------------------------------------

    /// Insert blank lines at the cursor row, shifting rows down.
    pub fn insert_lines(&mut self, count: usize) {
        if count == 0 || !self.cursor_in_scrolling_region() {
            return;
        }

        self.screens.active_mut().kitty_images.mark_dirty();
        let start_y = self.screens.active().cursor.y;
        let left = usize::from(self.scrolling_region.left);
        let right = usize::from(self.scrolling_region.right) + 1;
        let left_right =
            self.scrolling_region.left > 0 || self.scrolling_region.right < self.cols - 1;
        let rem = usize::from(self.scrolling_region.bottom - start_y + 1);
        let adjusted = count.min(rem);

        let mut dest = self.screens.active().cursor_pin();
        dest.x = 0;
        let bottom = self
            .screens
            .active()
            .pages
            .pin_down(dest, rem - 1)
            .expect("cursor row is in the page list");
        dest = bottom;

        let mut remaining = rem;
        while remaining > 0 {
            if remaining > adjusted {
                let src = self
                    .screens
                    .active()
                    .pages
                    .pin_up(dest, adjusted)
                    .expect("source row is in the scrolling region");
                self.move_row(src, dest, left, right, left_right);
            } else {
                self.clear_row_at(dest, left, right, !left_right);
            }
            self.screens.active_mut().pages.pin_mark_dirty(dest);

            remaining -= 1;
            if remaining > 0 {
                dest = self
                    .screens
                    .active()
                    .pages
                    .pin_up(dest, 1)
                    .expect("previous row is in the page list");
            }
        }

        self.screens
            .active_mut()
            .cursor_absolute(self.scrolling_region.left, start_y);
        self.screens.active_mut().cursor.pending_wrap = false;
    }

    /// Delete lines at the cursor row, shifting rows up.
    pub fn delete_lines(&mut self, count: usize) {
        if count == 0 || !self.cursor_in_scrolling_region() {
            return;
        }

        self.screens.active_mut().kitty_images.mark_dirty();
        let start_y = self.screens.active().cursor.y;
        let left = usize::from(self.scrolling_region.left);
        let right = usize::from(self.scrolling_region.right) + 1;
        let left_right =
            self.scrolling_region.left > 0 || self.scrolling_region.right < self.cols - 1;
        let rem = usize::from(self.scrolling_region.bottom - start_y + 1);
        let adjusted = count.min(rem);

        let mut dest = self.screens.active().cursor_pin();
        dest.x = 0;
        let mut remaining = rem;
        while remaining > 0 {
            if remaining > adjusted {
                let src = self
                    .screens
                    .active()
                    .pages
                    .pin_down(dest, adjusted)
                    .expect("source row is in the scrolling region");
                self.move_row(src, dest, left, right, left_right);
            } else {
                self.clear_row_at(dest, left, right, !left_right);
            }
            self.screens.active_mut().pages.pin_mark_dirty(dest);

            remaining -= 1;
            if remaining > 0 {
                dest = self
                    .screens
                    .active()
                    .pages
                    .pin_down(dest, 1)
                    .expect("next row is in the page list");
            }
        }

        self.screens
            .active_mut()
            .cursor_absolute(self.scrolling_region.left, start_y);
        self.screens.active_mut().cursor.pending_wrap = false;
    }

    fn move_row(&mut self, src: Pin, dst: Pin, left: usize, right: usize, left_right: bool) {
        if src.node == dst.node {
            let page = self.screens.active_mut().pages.page(dst.node);
            let src_row = page.get_row(usize::from(src.y));
            let dst_row = page.get_row(usize::from(dst.y));
            if !left_right {
                // SAFETY: both rows belong to this page.
                unsafe {
                    (*src_row).set_wrap(false);
                    (*src_row).set_wrap_continuation(false);
                    (*dst_row).set_wrap(false);
                    (*dst_row).set_wrap_continuation(false);
                }
            }
            // SAFETY: both rows belong to this page.
            unsafe {
                std::ptr::swap(dst_row, src_row);
                (*dst_row).set_dirty(true);
            }
            return;
        }

        // Moving between pages needs a managed clone so style IDs, hyperlinks,
        // and graphemes are re-interned on the destination page.
        let src_page = self.screens.active_mut().pages.page(src.node) as *const super::page::Page;
        // SAFETY: `src_page` remains alive for the duration of the clone.
        let src_row = unsafe { (*src_page).get_row(usize::from(src.y)) };
        if !left_right {
            // SAFETY: the source row belongs to the source page.
            unsafe {
                (*src_row).set_wrap(false);
                (*src_row).set_wrap_continuation(false);
            }
        }

        let dst_page = self.screens.active_mut().pages.page(dst.node);
        let dst_row = dst_page.get_row(usize::from(dst.y));
        // SAFETY: both rows belong to their respective pages and the source
        // page is distinct from the destination page.
        let _ = unsafe { dst_page.clone_partial_row_from(src_page, dst_row, src_row, left, right) };
        // SAFETY: the destination row belongs to the destination page.
        unsafe { (*dst_row).set_dirty(true) };
    }

    fn clear_row_at(&mut self, pin: Pin, left: usize, right: usize, reset_meta: bool) {
        let blank = self.screens.active().blank_cell();
        let page = self.screens.active_mut().pages.page(pin.node);
        let row = page.get_row(usize::from(pin.y));
        // SAFETY: the row belongs to this page and the range is in bounds.
        unsafe {
            page.clear_cells(row, left, right, blank);
            if reset_meta {
                (*row).reset();
            } else {
                (*row).set_dirty(true);
            }
        }
    }

    fn clear_cells_at(
        &mut self,
        pin: Pin,
        start: usize,
        end: usize,
        protected: bool,
        reset_meta: bool,
    ) {
        if start >= end {
            return;
        }

        let blank = self.screens.active().blank_cell();
        let page = self.screens.active_mut().pages.page(pin.node);
        let row = page.get_row(usize::from(pin.y));

        if protected {
            let ranges = {
                // SAFETY: the row belongs to this page.
                let cells = unsafe { page.get_cells(row) };
                let mut ranges = Vec::new();
                let mut x0 = start;
                while x0 < end {
                    while x0 < end && cells[x0].is_protected() {
                        x0 += 1;
                    }
                    let run_start = x0;
                    while x0 < end && !cells[x0].is_protected() {
                        x0 += 1;
                    }
                    if run_start < x0 {
                        ranges.push((run_start, x0));
                    }
                }
                ranges
            };
            for (run_start, run_end) in ranges {
                // SAFETY: the range is inside the row.
                unsafe { page.clear_cells(row, run_start, run_end, blank) };
            }
        } else {
            // SAFETY: the range is inside the row.
            unsafe { page.clear_cells(row, start, end, blank) };
        }

        // SAFETY: the row belongs to this page.
        unsafe {
            if reset_meta {
                (*row).reset();
            } else {
                (*row).set_dirty(true);
            }
        }
    }

    /// Insert blanks at the cursor, shifting the rest of the line right.
    pub fn insert_blanks(&mut self, count: usize) {
        self.screens.active_mut().cursor.pending_wrap = false;
        if count == 0 || !self.cursor_x_in_scrolling_region() {
            return;
        }

        let pin = self.screens.active().cursor_pin();
        let x = usize::from(pin.x);
        let blank = self.screens.active().blank_cell();
        let page = self.screens.active_mut().pages.page(pin.node);
        let row = page.get_row(usize::from(pin.y));
        // SAFETY: the row belongs to this page and the range is in bounds.
        let cells = unsafe { (*row).cells().ptr(page.memory) };
        // SAFETY: the cursor cell belongs to the row.
        if unsafe { (*cells.add(x)).wide() } == Wide::SpacerTail {
            debug_assert!(x > 0);
            // SAFETY: the pair `[x-1, x+1)` is in bounds.
            unsafe {
                page.clear_cells(row, x - 1, x + 1, blank);
            }
        }

        let rem = usize::from(self.scrolling_region.right) - x + 1;
        let right_cell = x + rem - 1;
        // SAFETY: `right_cell` is in bounds.
        if unsafe { (*cells.add(right_cell)).wide() } == Wide::Wide {
            // SAFETY: a wide cell has a spacer tail at `right_cell + 1`, and
            // the right margin is inside the page.
            unsafe {
                page.clear_cells(row, right_cell, right_cell + 2, blank);
            }
        }

        let adjusted = count.min(rem);
        let scroll_amount = rem - adjusted;
        if scroll_amount > 0 {
            // SAFETY: the last shifted cell is in bounds.
            let end = x + scroll_amount - 1;
            if unsafe { (*cells.add(end)).wide() } == Wide::Wide {
                // SAFETY: the pair is in bounds because the wide cell straddles
                // the right margin inside the page.
                unsafe {
                    page.clear_cells(row, end, end + 2, blank);
                }
            }

            let mut i = scroll_amount;
            while i > 0 {
                i -= 1;
                // SAFETY: both cells are within the scrolling region.
                unsafe {
                    page.swap_cells(cells.add(x + i), cells.add(x + i + adjusted));
                }
            }
        }

        // SAFETY: the inserted range is in bounds.
        unsafe { page.clear_cells(row, x, x + adjusted, blank) };
        self.screens.active_mut().cursor_mark_dirty();
    }

    /// Delete characters at the cursor, shifting the rest of the line left.
    pub fn delete_chars(&mut self, count_req: usize) {
        if count_req == 0 || !self.cursor_x_in_scrolling_region() {
            return;
        }

        let pin = self.screens.active().cursor_pin();
        let x = usize::from(pin.x);
        let rem = usize::from(self.scrolling_region.right) - x + 1;
        let count = count_req.min(rem);
        let blank = self.screens.active().blank_cell();

        {
            let screen = self.screens.active_mut();
            screen.split_cell_boundary(pin.x);
            screen.split_cell_boundary(pin.x + count as CellCountInt);
            screen.split_cell_boundary(self.scrolling_region.right + 1);
        }

        let page = self.screens.active_mut().pages.page(pin.node);
        let row = page.get_row(usize::from(pin.y));
        // SAFETY: the row belongs to this page and the range is in bounds.
        let cells = unsafe { (*row).cells().ptr(page.memory) };
        let scroll_amount = rem - count;
        for i in 0..scroll_amount {
            // SAFETY: both cells are within the scrolling region.
            unsafe {
                page.swap_cells(cells.add(x + i + count), cells.add(x + i));
            }
        }

        // SAFETY: the vacated range is in bounds.
        unsafe {
            page.clear_cells(row, x + scroll_amount, x + rem, blank);
        }

        self.screens.active_mut().cursor_reset_wrap();
        self.screens.active_mut().cursor_mark_dirty();
    }

    /// Insert blank columns across the scrolling region (DECIC).
    pub fn insert_columns(&mut self, count: usize) {
        if !self.cursor_in_scrolling_region() {
            return;
        }

        let x = self.screens.active().cursor.x;
        let y = self.screens.active().cursor.y;
        let mut row = self.scrolling_region.top;
        while row <= self.scrolling_region.bottom {
            self.screens.active_mut().cursor_absolute(x, row);
            self.insert_blanks(count);
            row += 1;
        }
        self.screens.active_mut().cursor_absolute(x, y);
    }

    /// Delete columns across the scrolling region (DECDC).
    pub fn delete_columns(&mut self, count: usize) {
        if !self.cursor_in_scrolling_region() {
            return;
        }

        let x = self.screens.active().cursor.x;
        let y = self.screens.active().cursor.y;
        let mut row = self.scrolling_region.top;
        while row <= self.scrolling_region.bottom {
            self.screens.active_mut().cursor_absolute(x, row);
            self.delete_chars(count);
            row += 1;
        }
        self.screens.active_mut().cursor_absolute(x, y);
    }

    /// DECBI - Back Index.
    pub fn back_index(&mut self) {
        self.screens.active_mut().cursor.pending_wrap = false;
        if self.screens.active().cursor.x == self.scrolling_region.left {
            self.insert_columns(1);
            return;
        }
        if self.screens.active().cursor.x > 0 {
            self.screens.active_mut().cursor_left(1);
        }
    }

    /// DECFI - Forward Index.
    pub fn forward_index(&mut self) {
        self.screens.active_mut().cursor.pending_wrap = false;
        if self.screens.active().cursor.x == self.scrolling_region.right {
            let x = self.screens.active().cursor.x;
            let y = self.screens.active().cursor.y;
            self.screens
                .active_mut()
                .cursor_absolute(self.scrolling_region.left, y);
            self.delete_columns(1);
            self.screens.active_mut().cursor_absolute(x, y);
            return;
        }
        if self.screens.active().cursor.x < self.cols - 1 {
            self.screens.active_mut().cursor_right(1);
        }
    }

    fn cursor_in_scrolling_region(&self) -> bool {
        let cursor = self.screens.active().cursor.clone();
        cursor.x >= self.scrolling_region.left
            && cursor.x <= self.scrolling_region.right
            && cursor.y >= self.scrolling_region.top
            && cursor.y <= self.scrolling_region.bottom
    }

    fn cursor_x_in_scrolling_region(&self) -> bool {
        let x = self.screens.active().cursor.x;
        x >= self.scrolling_region.left && x <= self.scrolling_region.right
    }

    /// Erase characters starting at the cursor (ECH).
    pub fn erase_chars(&mut self, count_req: usize) {
        let pin = self.screens.active().cursor_pin();
        let x = usize::from(pin.x);
        let remaining = usize::from(self.cols) - x;
        let mut count = remaining.min(count_req.max(1));

        if count != remaining {
            let last = self
                .screens
                .active_mut()
                .cursor_cell_right((count - 1) as CellCountInt);
            // SAFETY: the cell belongs to the cursor row.
            if unsafe { (*last).wide() } == Wide::Wide {
                count += 1;
            }
        }

        {
            let screen = self.screens.active_mut();
            screen.split_cell_boundary(pin.x);
            screen.split_cell_boundary(pin.x + count as CellCountInt);
            screen.cursor_reset_wrap();
            screen.cursor_mark_dirty();
        }

        let protected = self.screens.active().protected_mode == ansi::ProtectedMode::Iso;
        self.clear_cells_at(pin, x, x + count, protected, false);
    }

    /// Erase the line (EL).
    pub fn erase_line(&mut self, mode: csi::EraseLine, protected_req: bool) {
        let pin = self.screens.active().cursor_pin();
        let x = usize::from(pin.x);
        let (start, end) = match mode {
            csi::EraseLine::Right => {
                let mut start = x;
                let row = self.screens.active_mut().cursor_row_and_cell();
                // SAFETY: the cell belongs to the cursor row.
                if start > 0 && unsafe { (*row.cell).wide() } == Wide::SpacerTail {
                    start -= 1;
                }
                self.screens.active_mut().cursor_reset_wrap();
                (start, usize::from(self.cols))
            }
            csi::EraseLine::Left => {
                let mut end = x + 1;
                let row = self.screens.active_mut().cursor_row_and_cell();
                // SAFETY: the cell belongs to the cursor row.
                if unsafe { (*row.cell).wide() } == Wide::Wide {
                    end += 1;
                }
                (0, end.min(usize::from(self.cols)))
            }
            csi::EraseLine::Complete => {
                self.screens.active_mut().cursor_reset_wrap();
                (0, usize::from(self.cols))
            }
            _ => return,
        };

        self.screens.active_mut().cursor.pending_wrap = false;
        self.screens.active_mut().cursor_mark_dirty();
        let protected =
            self.screens.active().protected_mode == ansi::ProtectedMode::Iso || protected_req;
        self.clear_cells_at(pin, start, end, protected, false);
    }

    /// Erase the display (ED).
    pub fn erase_display(&mut self, mode: csi::EraseDisplay, protected_req: bool) {
        let protected =
            self.screens.active().protected_mode == ansi::ProtectedMode::Iso || protected_req;

        match mode {
            csi::EraseDisplay::ScrollComplete => {
                if self.screens.active_mut().scroll_clear().is_err() {
                    self.erase_display(csi::EraseDisplay::Complete, protected_req);
                    return;
                }
                self.screens.active_mut().cursor.pending_wrap = false;
            }

            csi::EraseDisplay::Complete => {
                let maybe_prompt = self.screens.active_key() == Key::Primary
                    && self.screens.active().semantic_prompt.seen
                    && self.last_nonblank_row_is_prompt();
                if maybe_prompt {
                    let _ = self.screens.active_mut().scroll_clear();
                }

                self.screens.active_mut().clear_rows(
                    Point::Active(Coordinate::default()),
                    None,
                    protected,
                );
                self.screens.active_mut().cursor.pending_wrap = false;
                self.flags.dirty.clear = true;
            }

            csi::EraseDisplay::Below => {
                self.erase_line(csi::EraseLine::Right, protected_req);
                let y = self.screens.active().cursor.y;
                if y + 1 < self.rows {
                    self.screens.active_mut().clear_rows(
                        Point::Active(Coordinate::new(0, u32::from(y + 1))),
                        None,
                        protected,
                    );
                }
            }

            csi::EraseDisplay::Above => {
                self.erase_line(csi::EraseLine::Left, protected_req);
                let y = self.screens.active().cursor.y;
                if y > 0 {
                    self.screens.active_mut().clear_rows(
                        Point::Active(Coordinate::default()),
                        Some(Point::Active(Coordinate::new(0, u32::from(y - 1)))),
                        protected,
                    );
                }
            }

            csi::EraseDisplay::Scrollback => {
                self.screens.active_mut().erase_history(None);
            }
        }
    }

    fn last_nonblank_row_is_prompt(&mut self) -> bool {
        let screen = self.screens.active_mut();
        let Some(br) = screen.pages.get_bottom_right(Tag::Active) else {
            return false;
        };
        let tl = screen.pages.get_top_left(Tag::Active);
        let mut it =
            screen
                .pages
                .pin_row_iterator(br, super::pagelist::Direction::LeftUp, Some(tl));
        while let Some(pin) = it.next(&screen.pages) {
            let row = screen.pages.pin_row_and_cell(pin).row;
            // SAFETY: the row belongs to the pin's page.
            match unsafe { (*row).semantic_prompt() } {
                super::page::SemanticPrompt::Prompt
                | super::page::SemanticPrompt::PromptContinuation => return true,
                super::page::SemanticPrompt::None => {
                    // SAFETY: the row belongs to the pin's page.
                    if unsafe { (*row).blank() } {
                        continue;
                    }
                    let cells = screen.pages.pin_cells(pin, pagelist::CellSubset::All);
                    if !Cell::has_text_any(cells) {
                        continue;
                    }
                    return false;
                }
            }
        }
        false
    }

    /// Fill the screen with 'E' and reset margins (DECALN).
    pub fn decaln(&mut self) -> Result<(), pagelist::IncreaseCapacityError> {
        let old_style = self.screens.active().cursor.style;
        let mut reset = style::Style::DEFAULT;
        reset.set_bg_color(old_style.bg_color());
        reset.set_fg_color(old_style.fg_color());
        self.screens.active_mut().cursor.style = reset;
        self.screens.active_mut().manual_style_update()?;

        self.scrolling_region = ScrollingRegion::full(self.cols, self.rows);
        self.modes.set(Mode::Origin, false);
        self.screens
            .active_mut()
            .clear_rows(Point::Active(Coordinate::default()), None, false);
        self.set_cursor_pos(1, 1);

        for y in 0..self.rows {
            for x in 0..self.cols {
                self.screens.active_mut().cursor_absolute(x, y);
                self.print_cell_wide(u32::from(b'E'), Wide::Narrow);
            }
        }

        self.set_cursor_pos(1, 1);
        Ok(())
    }

    // -----------------------------------------------------------------
    // Kitty graphics and Glyph Protocol
    // -----------------------------------------------------------------

    /// Execute a Kitty graphics command.
    pub fn kitty_graphics(
        &mut self,
        cmd: &kitty::graphics_command::Command,
    ) -> Option<kitty::graphics_command::Response> {
        let metrics = kitty::graphics_storage::CellMetrics {
            cols: self.cols,
            rows: self.rows,
            width_px: self.width_px,
            height_px: self.height_px,
        };
        let scroll = kitty::graphics_storage::ScrollRegion {
            top: i64::from(self.scrolling_region.top),
            bottom: i64::from(self.scrolling_region.bottom),
            left: i64::from(self.scrolling_region.left),
            right: i64::from(self.scrolling_region.right),
        };
        self.screens
            .active_mut()
            .execute_kitty_graphics(&metrics, scroll, cmd)
    }

    /// Execute a Glyph Protocol APC request.
    pub fn glyph_protocol(&mut self, req: &glyph::Request) -> Option<glyph::Response> {
        let resp = glyph::execute(&mut self.glyph_glossary, req);
        match req {
            glyph::Request::Register(_) | glyph::Request::Clear(_) => {
                self.flags.dirty.glyph_glossary = true;
            }
            glyph::Request::Support | glyph::Request::Query(_) => {}
        }
        resp
    }

    /// Set the Kitty graphics storage limit for all screens.
    pub fn set_kitty_graphics_size_limit(&mut self, limit: usize) {
        for key in [Key::Primary, Key::Alternate] {
            if let Some(screen) = self.screens.get_mut(key) {
                screen.set_kitty_image_limit(limit);
            }
        }
    }

    /// Set the allowed medium types for Kitty image loading on all screens.
    pub fn set_kitty_graphics_loading_limits(&mut self, limits: kitty::graphics_image::Limits) {
        for key in [Key::Primary, Key::Alternate] {
            if let Some(screen) = self.screens.get_mut(key) {
                screen.kitty_images.image_limits = limits.clone();
            }
        }
    }

    // -----------------------------------------------------------------
    // Attributes
    // -----------------------------------------------------------------

    /// Set one SGR attribute.
    pub fn set_attribute(
        &mut self,
        attr: super::sgr::Attribute<'_>,
    ) -> Result<(), pagelist::IncreaseCapacityError> {
        self.screens.active_mut().set_attribute(attr)
    }

    /// Set all attributes of one SGR sequence.
    pub fn set_attributes(
        &mut self,
        parser: super::sgr::Parser<'_>,
    ) -> Result<(), pagelist::IncreaseCapacityError> {
        self.screens.active_mut().set_attributes(parser)
    }

    /// Format the current pen as a DECRQSS SGR response.
    pub fn print_attributes(&self) -> String {
        use std::fmt::Write;

        let pen = self.screens.active().cursor.style;
        let mut out = String::from("0");

        let attrs = [
            (pen.bold(), 1u8),
            (pen.faint(), 2),
            (pen.italic(), 3),
            (pen.underline() != super::sgr::Underline::None, 4),
            (pen.overline(), 53),
            (pen.blink(), 5),
            (pen.inverse(), 7),
            (pen.invisible(), 8),
            (pen.strikethrough(), 9),
        ];
        for (enabled, attr) in attrs {
            if !enabled {
                continue;
            }
            if attr == 4 && pen.underline() != super::sgr::Underline::Single {
                let _ = write!(&mut out, ";4:{}", pen.underline() as u8);
            } else {
                let _ = write!(&mut out, ";{attr}");
            }
        }

        match pen.fg_color().value() {
            style::ColorValue::None => {}
            style::ColorValue::Palette(idx) => {
                if idx >= 16 {
                    let _ = write!(&mut out, ";38:5:{idx}");
                } else if idx >= 8 {
                    let _ = write!(&mut out, ";9{}", idx - 8);
                } else {
                    let _ = write!(&mut out, ";3{idx}");
                }
            }
            style::ColorValue::Rgb(rgb) => {
                let _ = write!(&mut out, ";38:2::{}:{}:{}", rgb.r, rgb.g, rgb.b);
            }
        }

        match pen.bg_color().value() {
            style::ColorValue::None => {}
            style::ColorValue::Palette(idx) => {
                if idx >= 16 {
                    let _ = write!(&mut out, ";48:5:{idx}");
                } else if idx >= 8 {
                    let _ = write!(&mut out, ";10{}", idx - 8);
                } else {
                    let _ = write!(&mut out, ";4{idx}");
                }
            }
            style::ColorValue::Rgb(rgb) => {
                let _ = write!(&mut out, ";48:2::{}:{}:{}", rgb.r, rgb.g, rgb.b);
            }
        }

        out
    }

    // -----------------------------------------------------------------
    // DECCOLM and resize
    // -----------------------------------------------------------------

    /// DECCOLM width switching.
    pub fn deccolm(&mut self, mode: DeccolmMode) -> Result<(), ResizeError> {
        if !self.modes.get(Mode::EnableMode3) {
            self.modes.set(Mode::Column132, false);
            return Ok(());
        }

        self.modes
            .set(Mode::Column132, mode == DeccolmMode::Cols132);
        let cols = match mode {
            DeccolmMode::Cols132 => 132,
            DeccolmMode::Cols80 => 80,
        };
        self.resize(Resize {
            cols,
            rows: self.rows,
            cell_size_px: None,
        })?;
        self.erase_display(csi::EraseDisplay::Complete, false);
        self.set_cursor_pos(1, 1);
        Ok(())
    }

    /// Resize the terminal.
    pub fn resize(&mut self, opts: Resize) -> Result<(), ResizeError> {
        if opts.cols == 0 || opts.rows == 0 {
            return Err(ResizeError::InvalidValue);
        }

        let old_width = self.width_px;
        let old_height = self.height_px;
        let old_sync = self.modes.get(Mode::SynchronizedOutput);

        if let Some(cell) = opts.cell_size_px {
            self.width_px = u32::from(opts.cols).saturating_mul(cell.width);
            self.height_px = u32::from(opts.rows).saturating_mul(cell.height);
        }
        self.modes.set(Mode::SynchronizedOutput, false);

        if (self.cols, self.rows) == (opts.cols, opts.rows) {
            return Ok(());
        }

        let reflow = self.modes.get(Mode::Wraparound);
        let pull = self.flags.resize_pull_scrollback;

        let primary_result = self
            .screens
            .get_mut(Key::Primary)
            .expect("primary screen")
            .resize(screen::Resize {
                cols: opts.cols,
                rows: opts.rows,
                reflow,
                pull_scrollback: pull,
            });
        if let Err(err) = primary_result {
            self.width_px = old_width;
            self.height_px = old_height;
            self.modes.set(Mode::SynchronizedOutput, old_sync);
            return Err(err.into());
        }

        if self.screens.get(Key::Alternate).is_some() {
            let alt_result = self
                .screens
                .get_mut(Key::Alternate)
                .expect("alternate screen")
                .resize(screen::Resize {
                    cols: opts.cols,
                    rows: opts.rows,
                    reflow: false,
                    pull_scrollback: pull,
                });

            if alt_result.is_err() {
                if self.screens.active_key() != Key::Alternate {
                    self.screens.remove(Key::Alternate);
                } else {
                    let charset = self
                        .screens
                        .get(Key::Alternate)
                        .expect("alternate screen")
                        .charset;
                    self.screens.switch_to(Key::Primary);
                    self.screens.remove(Key::Alternate);
                    let limit = self
                        .screens
                        .get(Key::Primary)
                        .expect("primary screen")
                        .kitty_images
                        .total_limit;
                    if let Ok(replacement) = self.screens.get_init(
                        Key::Alternate,
                        screen::Options {
                            cols: opts.cols,
                            rows: opts.rows,
                            max_scrollback_bytes: Some(0),
                            max_scrollback_lines: None,
                        },
                    ) {
                        replacement.charset = charset;
                        replacement.set_kitty_image_limit(limit);
                        self.screens.switch_to(Key::Alternate);
                    }
                }
            }
        }

        if self.cols != opts.cols {
            self.tabstops = Tabstops::init(usize::from(opts.cols), TABSTOP_INTERVAL);
        }

        self.flags.dirty.clear = true;
        self.cols = opts.cols;
        self.rows = opts.rows;
        self.scrolling_region = ScrollingRegion::full(opts.cols, opts.rows);
        Ok(())
    }

    // -----------------------------------------------------------------
    // Titles and pwd
    // -----------------------------------------------------------------

    /// Set the pwd for the terminal. Empty clears it.
    pub fn set_pwd(&mut self, pwd: &[u8]) {
        self.pwd.clear();
        self.pwd.extend_from_slice(pwd);
    }

    /// The current pwd, if any.
    pub fn get_pwd(&self) -> Option<&[u8]> {
        if self.pwd.is_empty() {
            None
        } else {
            Some(&self.pwd)
        }
    }

    /// Set the title for the terminal. Empty clears it.
    pub fn set_title(&mut self, title: &[u8]) {
        self.title.clear();
        self.title.extend_from_slice(title);
    }

    /// The current title, if any.
    pub fn get_title(&self) -> Option<&[u8]> {
        if self.title.is_empty() {
            None
        } else {
            Some(&self.title)
        }
    }

    // -----------------------------------------------------------------
    // Screen switching
    // -----------------------------------------------------------------

    /// Switch to the given screen key. Returns true if the screen changed.
    ///
    /// This does not clear the screen or copy the cursor; callers handle those
    /// behaviors, as with upstream `switchScreen`.
    pub fn switch_screen(&mut self, key: Key) -> bool {
        if self.screens.active_key() == key {
            return false;
        }

        let old_key = self.screens.active_key();
        self.screens.active_mut().end_hyperlink();
        let old_charset = self.screens.active().charset;
        let old_kitty_dirty = self.screens.active().kitty_images.dirty;

        if self.screens.get(key).is_none() {
            let primary = self.screens.get(Key::Primary).expect("primary screen");
            let max_bytes = Some(0);
            let limit = primary.kitty_images.total_limit;
            let limits = primary.kitty_images.image_limits.clone();
            let _ = old_key;

            if self
                .screens
                .get_init(
                    key,
                    screen::Options {
                        cols: self.cols,
                        rows: self.rows,
                        max_scrollback_bytes: max_bytes,
                        max_scrollback_lines: None,
                    },
                )
                .is_err()
            {
                return false;
            }

            let new = self.screens.get_mut(key).expect("new screen");
            new.set_kitty_image_limit(limit);
            new.kitty_images.image_limits = limits;
        }

        {
            let new = self.screens.get_mut(key).expect("target screen");
            new.charset = old_charset;
            new.clear_selection();
            new.kitty_images.dirty = new.kitty_images.dirty.max(old_kitty_dirty).wrapping_add(1);
        }

        self.flags.dirty.clear = true;
        self.screens.switch_to(key);
        true
    }

    /// Switch screens via an alternate-screen mode.
    pub fn switch_screen_mode(
        &mut self,
        mode: SwitchScreenMode,
        enabled: bool,
    ) -> Result<(), pagelist::IncreaseCapacityError> {
        match mode {
            SwitchScreenMode::Mode47 => {}
            SwitchScreenMode::Mode1047 => {
                if !enabled && self.screens.active_key() == Key::Alternate {
                    self.erase_display(csi::EraseDisplay::Complete, false);
                }
            }
            SwitchScreenMode::Mode1049 => {
                if enabled {
                    self.save_cursor();
                }
            }
        }

        let to = if enabled {
            Key::Alternate
        } else {
            Key::Primary
        };
        let old_cursor = if mode != SwitchScreenMode::Mode1049 || enabled {
            Some(self.screens.active().cursor.clone())
        } else {
            None
        };
        let changed = self.switch_screen(to);

        match mode {
            SwitchScreenMode::Mode47 | SwitchScreenMode::Mode1047 => {
                if changed && let Some(old) = old_cursor {
                    let _ = self.screens.active_mut().cursor_copy(&old, false);
                }
            }
            SwitchScreenMode::Mode1049 => {
                if enabled {
                    debug_assert_eq!(self.screens.active_key(), Key::Alternate);
                    self.erase_display(csi::EraseDisplay::Complete, false);
                    if let Some(old) = old_cursor {
                        let _ = self.screens.active_mut().cursor_copy(&old, false);
                    }
                } else {
                    debug_assert_eq!(self.screens.active_key(), Key::Primary);
                    self.restore_cursor();
                }
            }
        }

        Ok(())
    }

    // -----------------------------------------------------------------
    // Plain text and resets
    // -----------------------------------------------------------------

    /// Return the viewport as plain text.
    pub fn plain_string(&mut self) -> String {
        self.screens.active_mut().dump_string_alloc(Tag::Viewport)
    }

    /// Return the viewport as plain text, joining soft-wrapped rows.
    pub fn plain_string_unwrapped(&mut self) -> String {
        self.screens
            .active_mut()
            .dump_string_alloc_unwrapped(Tag::Viewport)
    }

    /// Full reset (RIS).
    pub fn full_reset(&mut self) {
        self.screens.switch_to(Key::Primary);
        self.screens.remove(Key::Alternate);
        self.screens.active_mut().reset();

        self.flags = Flags {
            visible: self.flags.visible,
            resize_pull_scrollback: self.flags.resize_pull_scrollback,
            xt_checksum: self.default_xt_checksum,
            ..Flags::default()
        };
        self.modes.reset();
        self.tabstops.reset(TABSTOP_INTERVAL);
        self.previous_char = None;
        self.pwd.clear();
        self.title.clear();
        self.glyph_glossary.clear_and_free();
        if let Some(dnd) = self.kitty_dnd.as_mut() {
            dnd.chunking = kitty::dnd::Chunking::default();
        }
        self.status_display = ansi::StatusDisplay::Main;
        self.scrolling_region = ScrollingRegion::full(self.cols, self.rows);
        self.set_cursor_style(ansi::CursorStyle::Default);
        self.colors.palette.reset_all();
        self.flags.dirty.clear = true;
    }

    /// Soft terminal reset (DECSTR).
    pub fn soft_reset(&mut self) {
        use Mode::*;
        for mode in [
            CursorVisible,
            Insert,
            Origin,
            Wraparound,
            ReverseWrap,
            ReverseWrapExtended,
            DisableKeyboard,
            CursorKeys,
            KeypadKeys,
            EnableLeftAndRightMargin,
        ] {
            self.modes.set(mode, self.modes.get_default(mode));
        }

        self.scrolling_region = ScrollingRegion::full(self.cols, self.rows);

        {
            let screen = self.screens.active_mut();
            screen.cursor.style = style::Style::DEFAULT;
            let _ = screen.manual_style_update();
            screen.cursor.protected = false;
            screen.protected_mode = ansi::ProtectedMode::Off;
            screen.charset = screen::CharsetState::default();
            screen.saved_cursor = None;
        }

        self.status_display = ansi::StatusDisplay::Main;
        self.flags.modify_other_keys_2 = false;
        self.flags.xt_checksum = self.default_xt_checksum;
        self.set_cursor_style(ansi::CursorStyle::Default);

        if self.colors.palette.mask().count() > 0 {
            self.colors.palette.reset_all();
            self.flags.dirty.palette = true;
        }
    }

    /// True if the point is dirty. Testing helper.
    pub fn is_dirty(&mut self, pt: Point) -> bool {
        let Some(pin) = self.screens.active().pages.pin(pt) else {
            return false;
        };
        self.screens.active_mut().pages.pin_is_dirty(pin)
    }

    /// Clear all dirty bits. Testing helper.
    pub fn clear_dirty(&mut self) {
        self.screens.active_mut().pages.clear_dirty();
    }
}

/// Clamp a requested count to the cell count integer range.
fn cell_count(count: usize) -> CellCountInt {
    CellCountInt::try_from(count).unwrap_or(CellCountInt::MAX)
}

/// Failure to print a UTF-8 string.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrintStringError {
    /// The input was not valid UTF-8.
    InvalidUtf8,
    /// A terminal page needed to grow and could not.
    IncreaseCapacity(pagelist::IncreaseCapacityError),
}

impl From<pagelist::IncreaseCapacityError> for PrintStringError {
    fn from(value: pagelist::IncreaseCapacityError) -> Self {
        Self::IncreaseCapacity(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn term(cols: CellCountInt, rows: CellCountInt) -> Terminal {
        Terminal::init(Options {
            cols,
            rows,
            ..Options::default()
        })
        .unwrap()
    }

    fn cell(t: &mut Terminal, x: CellCountInt, y: CellCountInt) -> super::super::page::Cell {
        let pin = t
            .screens
            .active()
            .pages
            .pin(Point::Active(Coordinate { x, y: u32::from(y) }))
            .unwrap();
        let rac = t.screens.active_mut().pages.pin_row_and_cell(pin);
        unsafe { *rac.cell }
    }

    fn dirty(t: &mut Terminal, x: CellCountInt, y: CellCountInt) -> bool {
        t.is_dirty(Point::Active(Coordinate { x, y: u32::from(y) }))
    }

    #[test]
    fn init_rejects_zero_dimensions() {
        assert_eq!(
            InitError::InvalidValue,
            match Terminal::init(Options {
                cols: 0,
                rows: 5,
                ..Options::default()
            }) {
                Ok(_) => panic!("zero columns accepted"),
                Err(err) => err,
            }
        );
        assert_eq!(
            InitError::InvalidValue,
            match Terminal::init(Options {
                cols: 10,
                rows: 0,
                ..Options::default()
            }) {
                Ok(_) => panic!("zero rows accepted"),
                Err(err) => err,
            }
        );
    }

    #[test]
    fn resize_updates_pixels_without_changing_cell_dimensions() {
        let mut t = term(10, 5);
        t.resize(Resize {
            cols: 10,
            rows: 5,
            cell_size_px: Some(CellSizePx {
                width: 9,
                height: 18,
            }),
        })
        .unwrap();
        assert_eq!(90, t.width_px);
        assert_eq!(90, t.height_px);
    }

    #[test]
    fn resize_preserves_pixel_dimensions_when_omitted() {
        let mut t = term(10, 5);
        t.width_px = 90;
        t.height_px = 90;
        t.resize(Resize {
            cols: 20,
            rows: 10,
            cell_size_px: None,
        })
        .unwrap();
        assert_eq!(90, t.width_px);
        assert_eq!(90, t.height_px);
    }

    #[test]
    fn resize_pixel_dimensions_saturate() {
        let mut t = term(2, 3);
        t.resize(Resize {
            cols: 2,
            rows: 3,
            cell_size_px: Some(CellSizePx {
                width: u32::MAX,
                height: u32::MAX,
            }),
        })
        .unwrap();
        assert_eq!(u32::MAX, t.width_px);
        assert_eq!(u32::MAX, t.height_px);
    }

    #[test]
    fn resize_resets_synchronized_output() {
        let mut t = term(10, 5);
        t.modes.set(Mode::SynchronizedOutput, true);
        t.resize(Resize {
            cols: 10,
            rows: 5,
            cell_size_px: None,
        })
        .unwrap();
        assert!(!t.modes.get(Mode::SynchronizedOutput));
    }

    #[test]
    fn resize_rejects_zero_dimensions_before_mutation() {
        let mut t = term(10, 5);
        t.width_px = 100;
        t.height_px = 100;
        t.flags.dirty.clear = false;
        assert_eq!(
            Err(ResizeError::InvalidValue),
            t.resize(Resize {
                cols: 0,
                rows: 5,
                cell_size_px: Some(CellSizePx {
                    width: 9,
                    height: 18
                }),
            })
        );
        assert_eq!(10, t.cols);
        assert_eq!(5, t.rows);
        assert_eq!(100, t.width_px);
        assert_eq!(100, t.height_px);
        assert!(!t.flags.dirty.clear);
    }

    #[test]
    fn pwd_accepts_its_current_value() {
        let mut t = term(5, 1);
        t.set_pwd(b"file:///tmp");
        let current = t.get_pwd().unwrap().to_vec();
        t.set_pwd(&current);
        assert_eq!(b"file:///tmp", t.get_pwd().unwrap());
    }

    #[test]
    fn title_accepts_its_current_value() {
        let mut t = term(5, 1);
        t.set_title(b"Ghostty");
        let current = t.get_title().unwrap().to_vec();
        t.set_title(&current);
        assert_eq!(b"Ghostty", t.get_title().unwrap());
    }

    #[test]
    fn input_with_no_control_characters() {
        let mut t = term(40, 40);
        for c in b"hello" {
            t.print(u32::from(*c)).unwrap();
        }
        assert_eq!(0, t.screens.active().cursor.y);
        assert_eq!(5, t.screens.active().cursor.x);
        assert_eq!("hello", t.plain_string());
        assert!(dirty(&mut t, 5, 0));
        assert!(!dirty(&mut t, 5, 1));
    }

    #[test]
    fn input_with_basic_wraparound() {
        let mut t = term(5, 40);
        for c in b"helloworldabc12" {
            t.print(u32::from(*c)).unwrap();
        }
        assert_eq!(2, t.screens.active().cursor.y);
        assert_eq!(4, t.screens.active().cursor.x);
        assert!(t.screens.active().cursor.pending_wrap);
        assert_eq!("hello\nworld\nabc12", t.plain_string());
    }

    #[test]
    fn input_with_basic_wraparound_dirty() {
        let mut t = term(5, 40);
        for c in b"hello" {
            t.print(u32::from(*c)).unwrap();
        }
        assert!(dirty(&mut t, 4, 0));
        t.clear_dirty();
        t.print(u32::from(b'w')).unwrap();
        assert!(dirty(&mut t, 4, 0));
        assert!(dirty(&mut t, 0, 1));
    }

    #[test]
    fn input_that_forces_scroll() {
        let mut t = term(1, 5);
        for c in b"abcdef" {
            t.print(u32::from(*c)).unwrap();
        }
        assert_eq!(4, t.screens.active().cursor.y);
        assert_eq!(0, t.screens.active().cursor.x);
        assert_eq!("b\nc\nd\ne\nf", t.plain_string());
    }

    #[test]
    fn zero_width_character_at_start() {
        let mut t = term(80, 80);
        t.print(0x200D).unwrap();
        assert_eq!(0, t.screens.active().cursor.y);
        assert_eq!(0, t.screens.active().cursor.x);
        assert!(!dirty(&mut t, 0, 0));
    }

    #[test]
    fn zero_width_character_attaches_to_pending_wrap_cell() {
        let mut t = term(2, 2);
        t.modes.set(Mode::GraphemeCluster, false);
        t.print(u32::from(b'x')).unwrap();
        t.print(u32::from('å')).unwrap();
        t.print(0x0332).unwrap();
        assert_eq!("xå\u{332}", t.plain_string());
    }

    #[test]
    fn print_single_very_long_line() {
        let mut t = term(5, 5);
        for _ in 0..1000 {
            t.print(u32::from(b'x')).unwrap();
        }
    }

    #[test]
    fn print_wide_char() {
        let mut t = term(80, 80);
        t.print(0x1F600).unwrap();
        assert_eq!(0, t.screens.active().cursor.y);
        assert_eq!(2, t.screens.active().cursor.x);
        assert_eq!(0x1F600, cell(&mut t, 0, 0).codepoint());
        assert_eq!(Wide::Wide, cell(&mut t, 0, 0).wide());
        assert_eq!(Wide::SpacerTail, cell(&mut t, 1, 0).wide());
        assert!(dirty(&mut t, 0, 0));
    }

    #[test]
    fn print_wide_char_at_edge_creates_spacer_head() {
        let mut t = term(10, 10);
        t.set_cursor_pos(1, 10);
        t.print(0x1F600).unwrap();
        assert_eq!(1, t.screens.active().cursor.y);
        assert_eq!(2, t.screens.active().cursor.x);
        assert_eq!(Wide::SpacerHead, cell(&mut t, 9, 0).wide());
        assert_eq!(0x1F600, cell(&mut t, 0, 1).codepoint());
        assert_eq!(Wide::Wide, cell(&mut t, 0, 1).wide());
        assert_eq!(Wide::SpacerTail, cell(&mut t, 1, 1).wide());
        assert!(dirty(&mut t, 0, 0));
        assert!(dirty(&mut t, 0, 1));
    }

    #[test]
    fn print_wide_char_in_single_width_terminal() {
        let mut t = term(1, 80);
        t.print(0x1F600).unwrap();
        assert_eq!(0, t.screens.active().cursor.y);
        assert_eq!(0, t.screens.active().cursor.x);
        assert!(t.screens.active().cursor.pending_wrap);
        assert_eq!(0, cell(&mut t, 0, 0).codepoint());
        assert_eq!(Wide::Narrow, cell(&mut t, 0, 0).wide());
        assert!(dirty(&mut t, 0, 0));
    }

    #[test]
    fn print_over_wide_char_at_origin() {
        let mut t = term(80, 80);
        t.print(0x1F600).unwrap();
        t.set_cursor_pos(0, 0);
        t.print(u32::from(b'A')).unwrap();
        assert_eq!(0, t.screens.active().cursor.y);
        assert_eq!(1, t.screens.active().cursor.x);
        assert_eq!(u32::from(b'A'), cell(&mut t, 0, 0).codepoint());
        assert_eq!(Wide::Narrow, cell(&mut t, 0, 0).wide());
        assert_eq!(0, cell(&mut t, 1, 0).codepoint());
        assert_eq!(Wide::Narrow, cell(&mut t, 1, 0).wide());
        assert!(dirty(&mut t, 0, 0));
        assert!(!dirty(&mut t, 0, 1));
    }

    #[test]
    fn print_over_wide_spacer_tail() {
        let mut t = term(5, 5);
        t.print(u32::from('橋')).unwrap();
        t.set_cursor_pos(1, 2);
        t.print(u32::from(b'X')).unwrap();
        assert_eq!(0, cell(&mut t, 0, 0).codepoint());
        assert_eq!(Wide::Narrow, cell(&mut t, 0, 0).wide());
        assert_eq!(u32::from(b'X'), cell(&mut t, 1, 0).codepoint());
        assert_eq!(Wide::Narrow, cell(&mut t, 1, 0).wide());
        assert_eq!(" X", t.plain_string());
        assert!(dirty(&mut t, 0, 0));
    }

    #[test]
    fn linefeed_and_carriage_return() {
        let mut t = term(80, 24);
        t.print_string(b"hello").unwrap();
        t.carriage_return();
        assert_eq!(0, t.screens.active().cursor.x);
        t.linefeed().unwrap();
        assert_eq!(1, t.screens.active().cursor.y);
    }

    #[test]
    fn linefeed_unsets_pending_wrap() {
        let mut t = term(2, 5);
        t.print(u32::from(b'a')).unwrap();
        t.print(u32::from(b'b')).unwrap();
        assert!(t.screens.active().cursor.pending_wrap);
        t.linefeed().unwrap();
        assert!(!t.screens.active().cursor.pending_wrap);
    }

    #[test]
    fn carriage_return_origin_mode_moves_to_left_margin() {
        let mut t = term(10, 10);
        t.scrolling_region.left = 3;
        t.modes.set(Mode::Origin, true);
        t.screens.active_mut().cursor.x = 5;
        t.carriage_return();
        assert_eq!(3, t.screens.active().cursor.x);
    }

    #[test]
    fn backspace() {
        let mut t = term(80, 24);
        t.print_string(b"hello").unwrap();
        t.backspace();
        assert_eq!(4, t.screens.active().cursor.x);
        for _ in 0..10 {
            t.backspace();
        }
        assert_eq!(0, t.screens.active().cursor.x);
    }

    #[test]
    fn horizontal_tabs() {
        let mut t = term(80, 24);
        assert_eq!(0, t.screens.active().cursor.x);
        t.horizontal_tab();
        assert_eq!(8, t.screens.active().cursor.x);
        t.horizontal_tab();
        assert_eq!(16, t.screens.active().cursor.x);
    }

    #[test]
    fn horizontal_tabs_back() {
        let mut t = term(20, 5);
        t.set_cursor_pos(1, 20);
        t.horizontal_tab_back();
        assert_eq!(16, t.screens.active().cursor.x);
        t.horizontal_tab_back();
        assert_eq!(8, t.screens.active().cursor.x);
        t.horizontal_tab_back();
        assert_eq!(0, t.screens.active().cursor.x);
        t.horizontal_tab_back();
        assert_eq!(0, t.screens.active().cursor.x);
    }

    #[test]
    fn cursor_pos_resets_wrap() {
        let mut t = term(5, 5);
        for _ in 0..5 {
            t.print(u32::from(b'x')).unwrap();
        }
        assert!(t.screens.active().cursor.pending_wrap);
        t.set_cursor_pos(1, 1);
        assert!(!t.screens.active().cursor.pending_wrap);
    }

    #[test]
    fn cursor_pos_off_the_screen() {
        let mut t = term(5, 5);
        t.set_cursor_pos(100, 100);
        assert_eq!(4, t.screens.active().cursor.y);
        assert_eq!(4, t.screens.active().cursor.x);
    }

    #[test]
    fn set_cursor_pos_relative_to_origin() {
        let mut t = term(10, 10);
        t.scrolling_region = ScrollingRegion {
            top: 2,
            bottom: 7,
            left: 3,
            right: 8,
        };
        t.modes.set(Mode::Origin, true);
        t.set_cursor_pos(1, 1);
        assert_eq!(2, t.screens.active().cursor.y);
        assert_eq!(3, t.screens.active().cursor.x);
        t.set_cursor_pos(2, 2);
        assert_eq!(3, t.screens.active().cursor.y);
        assert_eq!(4, t.screens.active().cursor.x);
    }

    #[test]
    fn set_cursor_pos_saturates_overflowing_origin_offsets() {
        let mut t = term(10, 10);
        t.scrolling_region = ScrollingRegion {
            top: 2,
            bottom: 7,
            left: 3,
            right: 8,
        };
        t.modes.set(Mode::Origin, true);
        t.set_cursor_pos(usize::MAX, usize::MAX);
        assert_eq!(8, t.screens.active().cursor.x);
        assert_eq!(7, t.screens.active().cursor.y);
    }

    #[test]
    fn set_cursor_row_and_col_in_origin_mode() {
        let mut t = term(10, 10);
        t.scrolling_region = ScrollingRegion {
            top: 2,
            bottom: 7,
            left: 3,
            right: 8,
        };
        t.modes.set(Mode::Origin, true);
        t.set_cursor_pos(2, 2);
        t.set_cursor_col(1);
        assert_eq!(3, t.screens.active().cursor.x);
        assert_eq!(3, t.screens.active().cursor.y);
        t.set_cursor_row(1);
        assert_eq!(3, t.screens.active().cursor.x);
        assert_eq!(2, t.screens.active().cursor.y);
    }

    #[test]
    fn cursor_row_and_col_relative_in_origin_mode() {
        let mut t = term(10, 10);
        t.scrolling_region = ScrollingRegion {
            top: 2,
            bottom: 7,
            left: 3,
            right: 8,
        };
        t.modes.set(Mode::Origin, true);
        t.set_cursor_pos(2, 2);
        t.cursor_col_relative(2);
        assert_eq!(6, t.screens.active().cursor.x);
        assert_eq!(3, t.screens.active().cursor.y);
        t.cursor_row_relative(2);
        assert_eq!(6, t.screens.active().cursor.x);
        assert_eq!(5, t.screens.active().cursor.y);
        t.cursor_col_relative(100);
        t.cursor_row_relative(100);
        assert_eq!(8, t.screens.active().cursor.x);
        assert_eq!(7, t.screens.active().cursor.y);
    }

    #[test]
    fn insert_lines_simple() {
        let mut t = term(5, 5);
        t.print_string(b"ABC").unwrap();
        t.carriage_return();
        t.linefeed().unwrap();
        t.print_string(b"DEF").unwrap();
        t.carriage_return();
        t.linefeed().unwrap();
        t.print_string(b"GHI").unwrap();
        t.set_cursor_pos(2, 2);
        t.clear_dirty();
        t.insert_lines(1);
        assert!(!dirty(&mut t, 0, 0));
        assert!(dirty(&mut t, 0, 1));
        assert!(dirty(&mut t, 0, 2));
        assert!(dirty(&mut t, 0, 3));
        assert_eq!("ABC\n\nDEF\nGHI", t.plain_string());
    }

    #[test]
    fn delete_lines_simple() {
        let mut t = term(5, 5);
        t.print_string(b"ABC").unwrap();
        t.carriage_return();
        t.linefeed().unwrap();
        t.print_string(b"DEF").unwrap();
        t.carriage_return();
        t.linefeed().unwrap();
        t.print_string(b"GHI").unwrap();
        t.set_cursor_pos(2, 2);
        t.clear_dirty();
        t.delete_lines(1);
        assert!(!dirty(&mut t, 0, 0));
        assert!(dirty(&mut t, 0, 1));
        assert!(dirty(&mut t, 0, 2));
        assert!(dirty(&mut t, 0, 3));
        assert_eq!("ABC\nGHI", t.plain_string());
    }

    #[test]
    fn insert_blanks() {
        let mut t = term(5, 2);
        t.print(u32::from(b'A')).unwrap();
        t.print(u32::from(b'B')).unwrap();
        t.print(u32::from(b'C')).unwrap();
        t.set_cursor_pos(1, 1);
        t.clear_dirty();
        t.insert_blanks(2);
        assert!(dirty(&mut t, 0, 0));
        assert!(!dirty(&mut t, 0, 1));
        assert_eq!("  ABC", t.plain_string());
    }

    #[test]
    fn insert_blanks_pushes_off_end() {
        let mut t = term(3, 2);
        t.print_string(b"ABC").unwrap();
        t.set_cursor_pos(1, 1);
        t.clear_dirty();
        t.insert_blanks(2);
        assert!(dirty(&mut t, 0, 0));
        assert_eq!("  A", t.plain_string());
    }

    #[test]
    fn insert_blanks_more_than_size() {
        let mut t = term(3, 2);
        t.print_string(b"ABC").unwrap();
        t.set_cursor_pos(1, 1);
        t.clear_dirty();
        t.insert_blanks(5);
        assert!(dirty(&mut t, 0, 0));
        assert_eq!("", t.plain_string());
    }

    #[test]
    fn delete_chars() {
        let mut t = term(5, 5);
        t.print_string(b"ABCDE").unwrap();
        t.set_cursor_pos(1, 2);
        t.clear_dirty();
        t.delete_chars(2);
        assert!(dirty(&mut t, 0, 0));
        assert_eq!("ADE", t.plain_string());
    }

    #[test]
    fn delete_chars_zero_count() {
        let mut t = term(5, 5);
        t.print_string(b"ABCDE").unwrap();
        t.set_cursor_pos(1, 2);
        t.clear_dirty();
        t.delete_chars(0);
        assert!(!dirty(&mut t, 0, 0));
        assert_eq!("ABCDE", t.plain_string());
    }

    #[test]
    fn delete_chars_more_than_line_width() {
        let mut t = term(5, 5);
        t.print_string(b"ABCDE").unwrap();
        t.set_cursor_pos(1, 2);
        t.delete_chars(10);
        assert_eq!("A", t.plain_string());
    }

    #[test]
    fn delete_chars_should_shift_left() {
        let mut t = term(5, 5);
        t.print_string(b"ABCDE").unwrap();
        t.set_cursor_pos(1, 2);
        t.delete_chars(1);
        assert_eq!("ACDE", t.plain_string());
    }
}

#[cfg(test)]
mod tests_margin_cursor {
    use super::*;

    fn term(cols: CellCountInt, rows: CellCountInt) -> Terminal {
        Terminal::init(Options {
            cols,
            rows,
            ..Options::default()
        })
        .unwrap()
    }

    fn cell(t: &mut Terminal, x: CellCountInt, y: CellCountInt) -> super::super::page::Cell {
        let pin = t
            .screens
            .active()
            .pages
            .pin(Point::Active(Coordinate { x, y: u32::from(y) }))
            .unwrap();
        let rac = t.screens.active_mut().pages.pin_row_and_cell(pin);
        unsafe { *rac.cell }
    }

    fn row(t: &mut Terminal, x: CellCountInt, y: CellCountInt) -> super::super::page::Row {
        let pin = t
            .screens
            .active()
            .pages
            .pin(Point::Active(Coordinate { x, y: u32::from(y) }))
            .unwrap();
        let rac = t.screens.active_mut().pages.pin_row_and_cell(pin);
        unsafe { *rac.row }
    }

    #[test]
    fn soft_wrap() {
        let mut t = term(3, 80);
        t.print_string(b"hello").unwrap();
        assert_eq!(1, t.screens.active().cursor.y);
        assert_eq!(2, t.screens.active().cursor.x);
        assert_eq!("hel\nlo", t.plain_string());
    }

    #[test]
    fn disabled_wraparound_with_wide_char_and_one_space() {
        let mut t = term(5, 5);
        t.modes.set(Mode::Wraparound, false);
        t.print_string(b"AAAA").unwrap();
        t.clear_dirty();
        t.print(0x1F6A8).unwrap();
        assert_eq!(0, t.screens.active().cursor.y);
        assert_eq!(4, t.screens.active().cursor.x);
        assert_eq!("AAAA", t.plain_string());
        assert_eq!(0, cell(&mut t, 4, 0).codepoint());
        assert_eq!(Wide::Narrow, cell(&mut t, 4, 0).wide());
        assert!(!t.is_dirty(Point::Active(Coordinate { x: 0, y: 0 })));
    }

    #[test]
    fn disabled_wraparound_with_wide_char_and_no_space() {
        let mut t = term(5, 5);
        t.modes.set(Mode::Wraparound, false);
        t.print_string(b"AAAAA").unwrap();
        t.clear_dirty();
        t.print(0x1F6A8).unwrap();
        assert_eq!(0, t.screens.active().cursor.y);
        assert_eq!(4, t.screens.active().cursor.x);
        assert_eq!("AAAAA", t.plain_string());
        assert_eq!(u32::from(b'A'), cell(&mut t, 4, 0).codepoint());
        assert!(!t.is_dirty(Point::Active(Coordinate { x: 0, y: 0 })));
    }

    #[test]
    fn print_right_margin_wrap() {
        let mut t = term(10, 5);
        t.print_string(b"123456789").unwrap();
        t.modes.set(Mode::EnableLeftAndRightMargin, true);
        t.set_left_and_right_margin(3, 5);
        t.set_cursor_pos(1, 5);
        t.print_string(b"XY").unwrap();
        assert_eq!("1234X6789\n  Y", t.plain_string());
        assert!(!row(&mut t, 0, 0).wrap());
    }

    #[test]
    fn print_right_margin_wrap_dirty_tracking() {
        let mut t = term(10, 5);
        t.print_string(b"123456789").unwrap();
        t.modes.set(Mode::EnableLeftAndRightMargin, true);
        t.set_left_and_right_margin(3, 5);
        t.set_cursor_pos(1, 5);
        t.clear_dirty();
        t.print(u32::from(b'X')).unwrap();
        assert!(t.is_dirty(Point::Active(Coordinate { x: 4, y: 0 })));
        assert!(!t.is_dirty(Point::Active(Coordinate { x: 2, y: 1 })));
        t.clear_dirty();
        t.print(u32::from(b'Y')).unwrap();
        assert!(t.is_dirty(Point::Active(Coordinate { x: 4, y: 0 })));
        assert!(t.is_dirty(Point::Active(Coordinate { x: 2, y: 1 })));
        assert_eq!("1234X6789\n  Y", t.plain_string());
    }

    #[test]
    fn print_right_margin_outside() {
        let mut t = term(10, 5);
        t.print_string(b"123456789").unwrap();
        t.modes.set(Mode::EnableLeftAndRightMargin, true);
        t.set_left_and_right_margin(3, 5);
        t.set_cursor_pos(1, 6);
        t.clear_dirty();
        t.print_string(b"XY").unwrap();
        assert_eq!("12345XY89", t.plain_string());
        assert!(t.is_dirty(Point::Active(Coordinate { x: 5, y: 0 })));
    }

    #[test]
    fn print_right_margin_outside_wrap() {
        let mut t = term(10, 5);
        t.print_string(b"123456789").unwrap();
        t.modes.set(Mode::EnableLeftAndRightMargin, true);
        t.set_left_and_right_margin(3, 5);
        t.set_cursor_pos(1, 10);
        t.print_string(b"XY").unwrap();
        assert_eq!("123456789X\n  Y", t.plain_string());
    }

    #[test]
    fn print_wide_after_pending_wrap_from_outside_right_margin() {
        let mut t = term(5, 3);
        t.modes.set(Mode::EnableLeftAndRightMargin, true);
        t.set_left_and_right_margin(1, 2);
        t.set_cursor_pos(1, 4);
        t.print(u32::from(b' ')).unwrap();
        t.print(u32::from(b' ')).unwrap();
        assert_eq!(4, t.screens.active().cursor.x);
        assert!(t.screens.active().cursor.pending_wrap);
        t.print(0x1F1E6).unwrap();
        assert_eq!(1, t.screens.active().cursor.y);
        assert_eq!(1, t.screens.active().cursor.x);
        assert!(t.screens.active().cursor.pending_wrap);
        t.print(u32::from(b'X')).unwrap();
        assert_eq!(2, t.screens.active().cursor.y);
        assert_eq!(1, t.screens.active().cursor.x);
        assert_eq!(0x1F1E6, cell(&mut t, 0, 1).codepoint());
        assert_eq!(Wide::Wide, cell(&mut t, 0, 1).wide());
        assert_eq!(Wide::SpacerTail, cell(&mut t, 1, 1).wide());
    }

    #[test]
    fn print_narrow_after_pending_wrap_from_outside_right_margin() {
        let mut t = term(5, 3);
        t.modes.set(Mode::EnableLeftAndRightMargin, true);
        t.set_left_and_right_margin(1, 2);
        t.set_cursor_pos(1, 5);
        t.print(u32::from(b'A')).unwrap();
        assert!(t.screens.active().cursor.pending_wrap);
        t.print(u32::from(b'B')).unwrap();
        assert_eq!(1, t.screens.active().cursor.y);
        assert_eq!(1, t.screens.active().cursor.x);
        assert!(!t.screens.active().cursor.pending_wrap);
        t.print(u32::from(b'C')).unwrap();
        assert_eq!(1, t.screens.active().cursor.x);
        assert!(t.screens.active().cursor.pending_wrap);
        t.print(u32::from(b'D')).unwrap();
        assert_eq!(2, t.screens.active().cursor.y);
        assert_eq!(1, t.screens.active().cursor.x);
        assert_eq!("    A\nBC\nD", t.plain_string());
    }

    #[test]
    fn print_wide_wrapping_from_outside_right_margin_lands_on_margin() {
        let mut t = term(5, 3);
        t.modes.set(Mode::EnableLeftAndRightMargin, true);
        t.set_left_and_right_margin(1, 2);
        t.set_cursor_pos(1, 5);
        t.print(0x1F1E6).unwrap();
        assert_eq!(1, t.screens.active().cursor.y);
        assert_eq!(1, t.screens.active().cursor.x);
        assert!(t.screens.active().cursor.pending_wrap);
        assert_eq!(Wide::SpacerHead, cell(&mut t, 4, 0).wide());
        assert!(row(&mut t, 4, 0).wrap());
    }

    #[test]
    fn print_wide_char_at_right_margin_does_not_create_spacer_head() {
        let mut t = term(10, 10);
        t.modes.set(Mode::EnableLeftAndRightMargin, true);
        t.set_left_and_right_margin(3, 5);
        t.set_cursor_pos(1, 5);
        t.print(0x1F600).unwrap();
        assert_eq!(1, t.screens.active().cursor.y);
        assert_eq!(4, t.screens.active().cursor.x);
        assert!(t.is_dirty(Point::Active(Coordinate { x: 4, y: 0 })));
        assert!(t.is_dirty(Point::Active(Coordinate { x: 4, y: 1 })));
        assert_eq!(0, cell(&mut t, 4, 0).codepoint());
        assert_eq!(Wide::Narrow, cell(&mut t, 4, 0).wide());
        assert!(!row(&mut t, 4, 0).wrap());
        assert_eq!(0x1F600, cell(&mut t, 2, 1).codepoint());
        assert_eq!(Wide::Wide, cell(&mut t, 2, 1).wide());
        assert_eq!(Wide::SpacerTail, cell(&mut t, 3, 1).wide());
    }

    #[test]
    fn linefeed_mode_automatic_carriage_return() {
        let mut t = term(10, 10);
        t.modes.set(Mode::Linefeed, true);
        t.print_string(b"123456").unwrap();
        t.linefeed().unwrap();
        t.print(u32::from(b'X')).unwrap();
        assert_eq!("123456\nX", t.plain_string());
    }

    #[test]
    fn cursor_pos_relative_to_origin_left_right() {
        let mut t = term(5, 5);
        t.scrolling_region = ScrollingRegion {
            top: 2,
            bottom: 3,
            left: 2,
            right: 4,
        };
        t.modes.set(Mode::Origin, true);
        t.set_cursor_pos(1, 1);
        t.print(u32::from(b'X')).unwrap();
        assert_eq!("\n\n  X", t.plain_string());
    }

    #[test]
    fn cursor_pos_limits_with_full_scroll_region() {
        let mut t = term(5, 5);
        t.scrolling_region = ScrollingRegion {
            top: 2,
            bottom: 3,
            left: 2,
            right: 4,
        };
        t.modes.set(Mode::Origin, true);
        t.set_cursor_pos(500, 500);
        t.print(u32::from(b'X')).unwrap();
        assert_eq!("\n\n\n    X", t.plain_string());
    }

    #[test]
    fn set_cursor_pos_original() {
        let mut t = term(80, 80);
        assert_eq!(0, t.screens.active().cursor.x);
        assert_eq!(0, t.screens.active().cursor.y);
        t.set_cursor_pos(0, 0);
        assert_eq!(0, t.screens.active().cursor.x);
        assert_eq!(0, t.screens.active().cursor.y);
        t.set_cursor_pos(81, 81);
        assert_eq!(79, t.screens.active().cursor.x);
        assert_eq!(79, t.screens.active().cursor.y);
        t.set_cursor_pos(0, 80);
        t.print(u32::from(b'c')).unwrap();
    }

    #[test]
    fn set_top_and_bottom_margin_simple() {
        let mut t = term(10, 10);
        t.set_top_and_bottom_margin(2, 5);
        assert_eq!(1, t.scrolling_region.top);
        assert_eq!(4, t.scrolling_region.bottom);
        assert_eq!(0, t.screens.active().cursor.x);
        assert_eq!(0, t.screens.active().cursor.y);
    }

    #[test]
    fn set_top_and_bottom_margin_top_only() {
        let mut t = term(10, 10);
        t.set_top_and_bottom_margin(2, 0);
        assert_eq!(1, t.scrolling_region.top);
        assert_eq!(9, t.scrolling_region.bottom);
    }

    #[test]
    fn set_top_and_bottom_margin_top_equal_bottom() {
        let mut t = term(10, 10);
        t.set_top_and_bottom_margin(5, 5);
        assert_eq!(0, t.scrolling_region.top);
        assert_eq!(9, t.scrolling_region.bottom);
    }

    #[test]
    fn set_left_and_right_margin_simple() {
        let mut t = term(10, 10);
        t.modes.set(Mode::EnableLeftAndRightMargin, true);
        t.set_left_and_right_margin(2, 5);
        assert_eq!(1, t.scrolling_region.left);
        assert_eq!(4, t.scrolling_region.right);
        assert_eq!(0, t.screens.active().cursor.x);
        assert_eq!(0, t.screens.active().cursor.y);
    }

    #[test]
    fn set_left_and_right_margin_mode_unset() {
        let mut t = term(10, 10);
        t.set_left_and_right_margin(2, 5);
        assert_eq!(0, t.scrolling_region.left);
        assert_eq!(9, t.scrolling_region.right);
    }
}

#[cfg(test)]
mod tests_scrolling {
    use super::*;

    fn term(cols: CellCountInt, rows: CellCountInt) -> Terminal {
        Terminal::init(Options {
            cols,
            rows,
            ..Options::default()
        })
        .unwrap()
    }

    fn dirty(t: &mut Terminal, x: CellCountInt, y: CellCountInt) -> bool {
        t.is_dirty(Point::Active(Coordinate { x, y: u32::from(y) }))
    }

    fn cell(t: &mut Terminal, x: CellCountInt, y: CellCountInt) -> super::super::page::Cell {
        let pin = t
            .screens
            .active()
            .pages
            .pin(Point::Active(Coordinate { x, y: u32::from(y) }))
            .unwrap();
        let rac = t.screens.active_mut().pages.pin_row_and_cell(pin);
        unsafe { *rac.cell }
    }

    #[test]
    fn insert_lines_legacy() {
        let mut t = term(2, 5);
        for c in b"ABCDE" {
            t.print(u32::from(*c)).unwrap();
            t.carriage_return();
            if *c != b'E' {
                t.linefeed().unwrap();
            }
        }
        t.set_cursor_pos(2, 1);
        t.insert_lines(2);
        assert_eq!("A\n\n\nB\nC", t.plain_string());
    }

    #[test]
    fn insert_lines_zero() {
        let mut t = term(2, 5);
        t.set_cursor_pos(1, 1);
        t.insert_lines(0);
    }

    #[test]
    fn insert_lines_with_scroll_region() {
        let mut t = term(2, 6);
        for c in b"ABCDE" {
            t.print(u32::from(*c)).unwrap();
            t.carriage_return();
            if *c != b'E' {
                t.linefeed().unwrap();
            }
        }
        t.set_top_and_bottom_margin(1, 2);
        t.set_cursor_pos(1, 1);
        t.clear_dirty();
        t.insert_lines(1);
        assert!(dirty(&mut t, 0, 0));
        assert!(dirty(&mut t, 0, 1));
        assert!(!dirty(&mut t, 0, 2));
        t.print(u32::from(b'X')).unwrap();
        assert_eq!("X\nA\nC\nD\nE", t.plain_string());
    }

    #[test]
    fn insert_lines_more_than_remaining() {
        let mut t = term(2, 5);
        for c in b"ABCDE" {
            t.print(u32::from(*c)).unwrap();
            t.carriage_return();
            if *c != b'E' {
                t.linefeed().unwrap();
            }
        }
        t.set_cursor_pos(2, 1);
        t.clear_dirty();
        t.insert_lines(20);
        assert!(!dirty(&mut t, 0, 0));
        assert!(dirty(&mut t, 0, 1));
        assert!(dirty(&mut t, 0, 2));
        assert_eq!("A", t.plain_string());
    }

    #[test]
    fn delete_lines_resets_pending_wrap() {
        let mut t = term(5, 5);
        t.print_string(b"ABCDE").unwrap();
        assert!(t.screens.active().cursor.pending_wrap);
        t.delete_lines(1);
        assert!(!t.screens.active().cursor.pending_wrap);
        t.print(u32::from(b'B')).unwrap();
        assert_eq!("B", t.plain_string());
    }

    #[test]
    fn delete_lines_resets_wrap() {
        let mut t = term(3, 3);
        t.print(u32::from(b'1')).unwrap();
        t.carriage_return();
        t.linefeed().unwrap();
        t.print_string(b"ABCDEF").unwrap();
        t.set_top_and_bottom_margin(1, 2);
        t.set_cursor_pos(1, 1);
        t.delete_lines(1);
        t.print(u32::from(b'X')).unwrap();
        assert_eq!("XBC\n\nDEF", t.plain_string());
        for y in 0..t.rows {
            let pin = t
                .screens
                .active()
                .pages
                .pin(Point::Active(Coordinate {
                    x: 0,
                    y: u32::from(y),
                }))
                .unwrap();
            let rac = t.screens.active_mut().pages.pin_row_and_cell(pin);
            assert!(!unsafe { (*rac.row).wrap() });
        }
    }

    #[test]
    fn scroll_up_simple() {
        let mut t = term(5, 5);
        t.print_string(b"ABC").unwrap();
        t.carriage_return();
        t.linefeed().unwrap();
        t.print_string(b"DEF").unwrap();
        t.carriage_return();
        t.linefeed().unwrap();
        t.print_string(b"GHI").unwrap();
        t.set_cursor_pos(2, 2);
        let cursor = t.screens.active().cursor.clone();
        let viewport_before = t.screens.active().pages.get_top_left(Tag::Viewport);
        t.scroll_up(1).unwrap();
        assert_eq!(cursor.x, t.screens.active().cursor.x);
        assert_eq!(cursor.y, t.screens.active().cursor.y);
        let viewport_after = t.screens.active().pages.get_top_left(Tag::Viewport);
        assert!(!viewport_before.eql(viewport_after));
        assert_eq!("DEF\nGHI", t.plain_string());
    }

    #[test]
    fn scroll_up_preserves_pending_wrap() {
        let mut t = term(5, 5);
        t.set_cursor_pos(1, 5);
        t.print(u32::from(b'A')).unwrap();
        t.set_cursor_pos(2, 5);
        t.print(u32::from(b'B')).unwrap();
        t.set_cursor_pos(3, 5);
        t.print(u32::from(b'C')).unwrap();
        t.scroll_up(1).unwrap();
        t.print(u32::from(b'X')).unwrap();
        assert_eq!("    B\n    C\n\nX", t.plain_string());
    }

    #[test]
    fn scroll_up_full_top_bottom_region() {
        let mut t = term(5, 5);
        t.print_string(b"top").unwrap();
        t.set_cursor_pos(5, 1);
        t.print_string(b"ABCDE").unwrap();
        t.set_top_and_bottom_margin(2, 5);
        t.clear_dirty();
        t.scroll_up(4).unwrap();
        assert!(dirty(&mut t, 0, 0));
        assert!(dirty(&mut t, 0, 1));
        assert_eq!("top", t.plain_string());
    }

    #[test]
    fn scroll_up_full_top_bottom_left_right_region() {
        let mut t = term(5, 5);
        t.print_string(b"top").unwrap();
        t.set_cursor_pos(5, 1);
        t.print_string(b"ABCDE").unwrap();
        t.modes.set(Mode::EnableLeftAndRightMargin, true);
        t.set_top_and_bottom_margin(2, 5);
        t.set_left_and_right_margin(2, 4);
        t.clear_dirty();
        t.scroll_up(4).unwrap();
        assert!(dirty(&mut t, 0, 0));
        for y in 1..5 {
            assert!(dirty(&mut t, 0, y));
        }
        assert_eq!("top\n\n\n\nA   E", t.plain_string());
    }

    #[test]
    fn scroll_down_simple() {
        let mut t = term(5, 5);
        t.print_string(b"ABC").unwrap();
        t.carriage_return();
        t.linefeed().unwrap();
        t.print_string(b"DEF").unwrap();
        t.carriage_return();
        t.linefeed().unwrap();
        t.print_string(b"GHI").unwrap();
        t.set_cursor_pos(2, 2);
        let cursor = t.screens.active().cursor.clone();
        t.clear_dirty();
        t.scroll_down(1);
        assert_eq!(cursor.x, t.screens.active().cursor.x);
        assert_eq!(cursor.y, t.screens.active().cursor.y);
        for y in 0..5 {
            assert!(dirty(&mut t, 0, y));
        }
        assert_eq!("\nABC\nDEF\nGHI", t.plain_string());
    }

    #[test]
    fn reverse_index() {
        let mut t = term(2, 5);
        t.print(u32::from(b'A')).unwrap();
        t.carriage_return();
        t.linefeed().unwrap();
        t.print(u32::from(b'B')).unwrap();
        t.carriage_return();
        t.linefeed().unwrap();
        t.print(u32::from(b'C')).unwrap();
        t.reverse_index();
        t.print(u32::from(b'D')).unwrap();
        t.carriage_return();
        t.linefeed().unwrap();
        t.carriage_return();
        t.linefeed().unwrap();
        assert_eq!("A\nBD\nC", t.plain_string());
    }

    #[test]
    fn reverse_index_top_of_scrolling_region() {
        let mut t = term(2, 10);
        t.set_cursor_pos(2, 1);
        t.print(u32::from(b'A')).unwrap();
        t.carriage_return();
        t.linefeed().unwrap();
        t.print(u32::from(b'B')).unwrap();
        t.carriage_return();
        t.linefeed().unwrap();
        t.print(u32::from(b'C')).unwrap();
        t.carriage_return();
        t.linefeed().unwrap();
        t.print(u32::from(b'D')).unwrap();
        t.carriage_return();
        t.linefeed().unwrap();
        t.set_top_and_bottom_margin(2, 5);
        t.set_cursor_pos(2, 1);
        t.reverse_index();
        t.print(u32::from(b'X')).unwrap();
        assert_eq!("\nX\nA\nB\nC", t.plain_string());
    }

    #[test]
    fn index_from_the_bottom() {
        let mut t = term(2, 5);
        t.set_cursor_pos(5, 1);
        t.print(u32::from(b'A')).unwrap();
        t.cursor_left(1);
        t.clear_dirty();
        t.index().unwrap();
        t.print(u32::from(b'B')).unwrap();
        assert!(dirty(&mut t, 0, 3));
        assert!(dirty(&mut t, 0, 4));
        assert_eq!("\n\n\nA\nB", t.plain_string());
    }

    #[test]
    fn index_outside_of_scrolling_region() {
        let mut t = term(5, 5);
        t.set_top_and_bottom_margin(2, 4);
        t.set_cursor_pos(1, 1);
        t.index().unwrap();
        assert_eq!(1, t.screens.active().cursor.y);
        t.set_cursor_pos(5, 1);
        t.index().unwrap();
        assert_eq!(4, t.screens.active().cursor.y);
    }

    #[test]
    fn cursor_up_basic() {
        let mut t = term(5, 5);
        t.set_cursor_pos(3, 3);
        t.cursor_up(1);
        assert_eq!(1, t.screens.active().cursor.y);
        t.cursor_up(10);
        assert_eq!(0, t.screens.active().cursor.y);
    }

    #[test]
    fn cursor_down_basic() {
        let mut t = term(5, 5);
        t.set_cursor_pos(2, 3);
        t.cursor_down(1);
        assert_eq!(2, t.screens.active().cursor.y);
        t.cursor_down(10);
        assert_eq!(4, t.screens.active().cursor.y);
    }

    #[test]
    fn cursor_right_to_edge_of_screen() {
        let mut t = term(5, 5);
        t.cursor_right(100);
        assert_eq!(4, t.screens.active().cursor.x);
    }

    #[test]
    fn cursor_left_stops_at_left_margin() {
        let mut t = term(5, 5);
        t.scrolling_region.left = 2;
        t.set_cursor_pos(1, 4);
        t.cursor_left(10);
        assert_eq!(2, t.screens.active().cursor.x);
    }

    #[test]
    fn cursor_left_no_wrap() {
        let mut t = term(5, 5);
        t.set_cursor_pos(1, 4);
        t.modes.set(Mode::Wraparound, false);
        t.cursor_left(10);
        assert_eq!(0, t.screens.active().cursor.x);
    }

    #[test]
    fn cursor_left_reverse_wrap() {
        let mut t = term(5, 5);
        t.modes.set(Mode::Wraparound, true);
        t.modes.set(Mode::ReverseWrap, true);
        t.print_string(b"ABCDE1").unwrap();
        t.cursor_left(2);
        t.print(u32::from(b'X')).unwrap();
        assert!(t.screens.active().cursor.pending_wrap);
        assert_eq!("ABCDX\n1", t.plain_string());
    }

    #[test]
    fn cursor_left_extended_reverse_wrap() {
        let mut t = term(5, 5);
        t.modes.set(Mode::Wraparound, true);
        t.modes.set(Mode::ReverseWrapExtended, true);
        t.print_string(b"ABCDE").unwrap();
        t.carriage_return();
        t.linefeed().unwrap();
        t.print(u32::from(b'1')).unwrap();
        t.cursor_left(2);
        t.print(u32::from(b'X')).unwrap();
        assert_eq!("ABCDX\n1", t.plain_string());
    }

    #[test]
    fn save_cursor_position() {
        let mut t = term(5, 5);
        t.set_cursor_pos(2, 3);
        t.save_cursor();
        t.set_cursor_pos(4, 4);
        t.restore_cursor();
        assert_eq!(1, t.screens.active().cursor.y);
        assert_eq!(2, t.screens.active().cursor.x);
    }

    #[test]
    fn save_cursor_pending_wrap_state() {
        let mut t = term(5, 5);
        t.print_string(b"abcde").unwrap();
        assert!(t.screens.active().cursor.pending_wrap);
        t.save_cursor();
        t.set_cursor_pos(2, 3);
        t.restore_cursor();
        assert!(t.screens.active().cursor.pending_wrap);
    }

    #[test]
    fn save_cursor_origin_mode() {
        let mut t = term(5, 5);
        t.modes.set(Mode::Origin, true);
        t.save_cursor();
        t.modes.set(Mode::Origin, false);
        t.restore_cursor();
        assert!(t.modes.get(Mode::Origin));
    }

    #[test]
    fn erase_chars_simple_operation() {
        let mut t = term(5, 5);
        t.print_string(b"ABCDE").unwrap();
        t.set_cursor_pos(1, 2);
        t.erase_chars(2);
        assert_eq!("A  DE", t.plain_string());
    }

    #[test]
    fn erase_chars_minimum_one() {
        let mut t = term(5, 5);
        t.print_string(b"ABCDE").unwrap();
        t.set_cursor_pos(1, 2);
        t.erase_chars(0);
        assert_eq!("A CDE", t.plain_string());
    }

    #[test]
    fn erase_chars_beyond_screen_edge() {
        let mut t = term(5, 5);
        t.print_string(b"ABCDE").unwrap();
        t.set_cursor_pos(1, 2);
        t.erase_chars(100);
        assert_eq!("A", t.plain_string());
    }

    #[test]
    fn erase_chars_resets_pending_wrap() {
        let mut t = term(5, 5);
        t.print_string(b"ABCDE").unwrap();
        t.erase_chars(1);
        assert!(!t.screens.active().cursor.pending_wrap);
    }

    #[test]
    fn erase_line_simple_right() {
        let mut t = term(5, 5);
        t.print_string(b"ABCDE").unwrap();
        t.carriage_return();
        t.linefeed().unwrap();
        t.print_string(b"FGHIJ").unwrap();
        t.set_cursor_pos(1, 2);
        t.erase_line(csi::EraseLine::Right, false);
        assert_eq!("A\nFGHIJ", t.plain_string());
    }

    #[test]
    fn erase_line_simple_left() {
        let mut t = term(5, 5);
        t.print_string(b"ABCDE").unwrap();
        t.carriage_return();
        t.linefeed().unwrap();
        t.print_string(b"FGHIJ").unwrap();
        t.set_cursor_pos(1, 2);
        t.erase_line(csi::EraseLine::Left, false);
        assert_eq!("  CDE\nFGHIJ", t.plain_string());
    }

    #[test]
    fn erase_line_complete() {
        let mut t = term(5, 5);
        t.print_string(b"ABCDE").unwrap();
        t.carriage_return();
        t.linefeed().unwrap();
        t.print_string(b"FGHIJ").unwrap();
        t.set_cursor_pos(1, 2);
        t.erase_line(csi::EraseLine::Complete, false);
        assert_eq!("\nFGHIJ", t.plain_string());
    }

    #[test]
    fn erase_display_below() {
        let mut t = term(5, 5);
        t.print_string(b"ABCDE").unwrap();
        t.carriage_return();
        t.linefeed().unwrap();
        t.print_string(b"FGHIJ").unwrap();
        t.set_cursor_pos(1, 2);
        t.erase_display(csi::EraseDisplay::Below, false);
        assert_eq!("A", t.plain_string());
    }

    #[test]
    fn erase_display_above() {
        let mut t = term(5, 5);
        t.print_string(b"ABC").unwrap();
        t.carriage_return();
        t.linefeed().unwrap();
        t.print_string(b"DEF").unwrap();
        t.carriage_return();
        t.linefeed().unwrap();
        t.print_string(b"GHI").unwrap();
        t.set_cursor_pos(2, 2);
        t.clear_dirty();
        t.erase_display(csi::EraseDisplay::Above, false);
        assert!(dirty(&mut t, 0, 0));
        assert!(dirty(&mut t, 0, 1));
        assert!(!dirty(&mut t, 0, 2));
        assert_eq!("\n  F\nGHI", t.plain_string());
    }

    #[test]
    fn erase_display_complete_preserves_cursor() {
        let mut t = term(5, 5);
        t.print_string(b"ABCDE").unwrap();
        t.carriage_return();
        t.linefeed().unwrap();
        t.print_string(b"FGHIJ").unwrap();
        t.set_cursor_pos(2, 3);
        t.erase_display(csi::EraseDisplay::Complete, false);
        assert_eq!(1, t.screens.active().cursor.y);
        assert_eq!(2, t.screens.active().cursor.x);
        assert_eq!("", t.plain_string());
    }

    #[test]
    fn erase_display_scroll_complete() {
        let mut t = term(5, 5);
        t.print_string(b"ABCDE").unwrap();
        t.carriage_return();
        t.linefeed().unwrap();
        t.print_string(b"FGHIJ").unwrap();
        t.set_cursor_pos(2, 3);
        t.erase_display(csi::EraseDisplay::ScrollComplete, false);
        assert_eq!("", t.plain_string());
    }

    #[test]
    fn insert_columns() {
        let mut t = term(5, 5);
        t.print_string(b"ABCDE").unwrap();
        t.carriage_return();
        t.linefeed().unwrap();
        t.print_string(b"FGHIJ").unwrap();
        t.set_cursor_pos(1, 2);
        t.insert_columns(2);
        assert_eq!("A  BC\nF  GH", t.plain_string());
    }

    #[test]
    fn delete_columns() {
        let mut t = term(5, 5);
        t.print_string(b"ABCDE").unwrap();
        t.carriage_return();
        t.linefeed().unwrap();
        t.print_string(b"FGHIJ").unwrap();
        t.set_cursor_pos(1, 2);
        t.delete_columns(2);
        assert_eq!("ADE\nFIJ", t.plain_string());
    }

    #[test]
    fn back_index_moves_cursor_left() {
        let mut t = term(5, 5);
        t.set_cursor_pos(1, 3);
        t.back_index();
        assert_eq!(1, t.screens.active().cursor.x);
    }

    #[test]
    fn forward_index_moves_cursor_right() {
        let mut t = term(5, 5);
        t.set_cursor_pos(1, 3);
        t.forward_index();
        assert_eq!(3, t.screens.active().cursor.x);
    }

    #[test]
    fn decaln() {
        let mut t = term(3, 3);
        t.decaln().unwrap();
        assert_eq!(0, t.screens.active().cursor.x);
        assert_eq!(0, t.screens.active().cursor.y);
        assert_eq!(u32::from(b'E'), cell(&mut t, 0, 0).codepoint());
        assert_eq!(u32::from(b'E'), cell(&mut t, 2, 2).codepoint());
    }

    #[test]
    fn decaln_reset_margins() {
        let mut t = term(10, 10);
        t.modes.set(Mode::Origin, true);
        t.scrolling_region = ScrollingRegion {
            top: 2,
            bottom: 7,
            left: 3,
            right: 8,
        };
        t.decaln().unwrap();
        assert_eq!(ScrollingRegion::full(10, 10), t.scrolling_region);
        assert!(!t.modes.get(Mode::Origin));
    }

    #[test]
    fn print_repeat_simple() {
        let mut t = term(5, 5);
        t.print(u32::from(b'A')).unwrap();
        t.print_repeat(3).unwrap();
        assert_eq!("AAAA", t.plain_string());
        assert_eq!(4, t.screens.active().cursor.x);
    }

    #[test]
    fn print_repeat_no_previous_character() {
        let mut t = term(5, 5);
        t.print_repeat(3).unwrap();
        assert_eq!("", t.plain_string());
        assert_eq!(0, t.screens.active().cursor.x);
    }

    #[test]
    fn print_slice_simple_ascii() {
        let mut t = term(10, 5);
        t.print_slice(&[
            u32::from(b'h'),
            u32::from(b'e'),
            u32::from(b'l'),
            u32::from(b'l'),
            u32::from(b'o'),
        ])
        .unwrap();
        assert_eq!("hello", t.plain_string());
        assert_eq!(5, t.screens.active().cursor.x);
    }

    #[test]
    fn print_slice_ascii_matches_print_slice() {
        let bytes = b"Hello, World!";
        let mut a = term(80, 5);
        a.print_slice_ascii(bytes).unwrap();
        let mut b = term(80, 5);
        let cps: Vec<u32> = bytes.iter().map(|b| u32::from(*b)).collect();
        b.print_slice(&cps).unwrap();
        assert_eq!(a.plain_string(), b.plain_string());
    }

    #[test]
    fn print_slice_wraps_and_scrolls() {
        let mut t = term(3, 2);
        t.print_slice(&[u32::from(b'a'); 8]).unwrap();
        assert_eq!(1, t.screens.active().cursor.y);
        assert_eq!(2, t.screens.active().cursor.x);
    }
}

#[cfg(test)]
mod tests_state {
    use super::super::sgr;
    use super::*;

    fn term(cols: CellCountInt, rows: CellCountInt) -> Terminal {
        Terminal::init(Options {
            cols,
            rows,
            ..Options::default()
        })
        .unwrap()
    }

    fn row(t: &mut Terminal, x: CellCountInt, y: CellCountInt) -> super::super::page::Row {
        let pin = t
            .screens
            .active()
            .pages
            .pin(Point::Active(Coordinate { x, y: u32::from(y) }))
            .unwrap();
        let rac = t.screens.active_mut().pages.pin_row_and_cell(pin);
        unsafe { *rac.row }
    }

    fn cell(t: &mut Terminal, x: CellCountInt, y: CellCountInt) -> super::super::page::Cell {
        let pin = t
            .screens
            .active()
            .pages
            .pin(Point::Active(Coordinate { x, y: u32::from(y) }))
            .unwrap();
        let rac = t.screens.active_mut().pages.pin_row_and_cell(pin);
        unsafe { *rac.cell }
    }

    fn prompt(action: osc::semantic_prompt::Action) -> osc::semantic_prompt::Command {
        osc::semantic_prompt::Command::new(action)
    }

    #[test]
    fn semantic_prompt() {
        let mut t = term(10, 5);
        t.semantic_prompt(prompt(osc::semantic_prompt::Action::FreshLineNewPrompt))
            .unwrap();
        t.print_string(b"hello").unwrap();
        assert_eq!(0, t.screens.active().cursor.y);
        assert_eq!(5, t.screens.active().cursor.x);
        assert_eq!(
            super::super::page::SemanticContent::Prompt,
            cell(&mut t, 4, 0).semantic_content()
        );
        assert_eq!(
            super::super::page::SemanticPrompt::Prompt,
            row(&mut t, 4, 0).semantic_prompt()
        );

        t.semantic_prompt(prompt(
            osc::semantic_prompt::Action::EndPromptStartInputTerminateEol,
        ))
        .unwrap();
        t.carriage_return();
        t.linefeed().unwrap();
        assert_eq!(1, t.screens.active().cursor.y);
        assert_eq!(0, t.screens.active().cursor.x);
        t.print_string(b"world").unwrap();
        assert_eq!(
            super::super::page::SemanticContent::Output,
            cell(&mut t, 4, 1).semantic_content()
        );
        assert_eq!(
            super::super::page::SemanticPrompt::None,
            row(&mut t, 4, 1).semantic_prompt()
        );
    }

    #[test]
    fn index_in_prompt_mode_marks_new_row_as_prompt_continuation() {
        let mut t = term(10, 5);
        t.semantic_prompt(prompt(osc::semantic_prompt::Action::PromptStart))
            .unwrap();
        t.print_string(b"hello").unwrap();
        assert_eq!(
            super::super::page::SemanticPrompt::Prompt,
            row(&mut t, 0, 0).semantic_prompt()
        );
        t.carriage_return();
        t.linefeed().unwrap();
        assert_eq!(
            super::super::page::SemanticPrompt::PromptContinuation,
            row(&mut t, 0, 1).semantic_prompt()
        );
        assert_eq!(
            super::super::page::SemanticContent::Prompt,
            t.screens.active().cursor.semantic_content
        );
    }

    #[test]
    fn index_in_output_mode_does_not_mark_new_row_as_prompt() {
        let mut t = term(10, 5);
        t.semantic_prompt(prompt(osc::semantic_prompt::Action::PromptStart))
            .unwrap();
        t.print_string(b"$ ").unwrap();
        t.semantic_prompt(prompt(osc::semantic_prompt::Action::EndPromptStartInput))
            .unwrap();
        t.print_string(b"ls").unwrap();
        t.semantic_prompt(prompt(osc::semantic_prompt::Action::EndInputStartOutput))
            .unwrap();
        t.carriage_return();
        t.linefeed().unwrap();
        assert_eq!(
            super::super::page::SemanticPrompt::None,
            row(&mut t, 0, 1).semantic_prompt()
        );
    }

    #[test]
    fn cursor_is_at_prompt() {
        let mut t = term(10, 3);
        assert!(!t.cursor_is_at_prompt());
        t.semantic_prompt(prompt(osc::semantic_prompt::Action::PromptStart))
            .unwrap();
        assert!(t.cursor_is_at_prompt());
        t.print_string(b"$ ").unwrap();
        t.semantic_prompt(prompt(osc::semantic_prompt::Action::EndPromptStartInput))
            .unwrap();
        assert!(t.cursor_is_at_prompt());
        t.print_string(b"ls").unwrap();
        t.semantic_prompt(prompt(osc::semantic_prompt::Action::EndInputStartOutput))
            .unwrap();
        assert!(t.cursor_is_at_prompt());
        t.linefeed().unwrap();
        assert!(!t.cursor_is_at_prompt());
        t.linefeed().unwrap();
        t.semantic_prompt(prompt(osc::semantic_prompt::Action::PromptStart))
            .unwrap();
        assert!(t.cursor_is_at_prompt());
    }

    #[test]
    fn cursor_is_at_prompt_alternate_screen() {
        let mut t = term(3, 2);
        assert!(!t.cursor_is_at_prompt());
        t.semantic_prompt(prompt(osc::semantic_prompt::Action::PromptStart))
            .unwrap();
        assert!(t.cursor_is_at_prompt());
        t.switch_screen_mode(SwitchScreenMode::Mode1049, true)
            .unwrap();
        assert!(!t.cursor_is_at_prompt());
        t.semantic_prompt(prompt(osc::semantic_prompt::Action::PromptStart))
            .unwrap();
        assert!(!t.cursor_is_at_prompt());
    }

    #[test]
    fn cursor_defaults_update_current_default_cursor() {
        let mut t = Terminal::init(Options {
            cols: 10,
            rows: 10,
            default_cursor_style: screen::CursorStyle::Bar,
            default_cursor_blink: Some(true),
            ..Options::default()
        })
        .unwrap();
        assert!(t.cursor.is_default);
        assert_eq!(
            screen::CursorStyle::Bar,
            t.screens.active().cursor.cursor_style
        );
        assert!(t.modes.get(Mode::CursorBlinking));
        t.set_default_cursor_style(screen::CursorStyle::Underline);
        t.set_default_cursor_blink(Some(false));
        assert!(t.cursor.is_default);
        assert_eq!(
            screen::CursorStyle::Underline,
            t.screens.active().cursor.cursor_style
        );
        assert!(!t.modes.get(Mode::CursorBlinking));
        t.set_default_cursor_blink(None);
        assert!(t.modes.get(Mode::CursorBlinking));
    }

    #[test]
    fn cursor_defaults_do_not_override_explicit_cursor() {
        let mut t = term(10, 10);
        t.set_cursor_style(ansi::CursorStyle::BlinkingBar);
        assert!(!t.cursor.is_default);
        assert_eq!(
            screen::CursorStyle::Bar,
            t.screens.active().cursor.cursor_style
        );
        assert!(t.modes.get(Mode::CursorBlinking));
        t.set_default_cursor_style(screen::CursorStyle::Underline);
        t.set_default_cursor_blink(Some(false));
        assert_eq!(screen::CursorStyle::Underline, t.cursor.default_style);
        assert_eq!(Some(false), t.cursor.default_blink);
        assert_eq!(
            screen::CursorStyle::Bar,
            t.screens.active().cursor.cursor_style
        );
        assert!(t.modes.get(Mode::CursorBlinking));
        t.set_cursor_style(ansi::CursorStyle::Default);
        assert!(t.cursor.is_default);
        assert_eq!(
            screen::CursorStyle::Underline,
            t.screens.active().cursor.cursor_style
        );
        assert!(!t.modes.get(Mode::CursorBlinking));
        t.set_cursor_style(ansi::CursorStyle::SteadyBlock);
        t.full_reset();
        assert!(t.cursor.is_default);
        assert_eq!(
            screen::CursorStyle::Underline,
            t.screens.active().cursor.cursor_style
        );
        assert!(!t.modes.get(Mode::CursorBlinking));
    }

    #[test]
    fn full_reset_with_a_non_empty_pen() {
        let mut t = term(80, 80);
        t.set_attribute(sgr::Attribute::DirectColorFg(color::RGB {
            r: 0xFF,
            g: 0,
            b: 0x7F,
        }))
        .unwrap();
        t.set_attribute(sgr::Attribute::DirectColorBg(color::RGB {
            r: 0xFF,
            g: 0,
            b: 0x7F,
        }))
        .unwrap();
        t.screens.active_mut().cursor.semantic_content = super::super::page::SemanticContent::Input;
        t.full_reset();
        let x = t.screens.active().cursor.x;
        let y = t.screens.active().cursor.y;
        assert_eq!(0, cell(&mut t, x, y).style_id());
        assert_eq!(0, t.screens.active().cursor.style_id);
        assert_eq!(
            super::super::page::SemanticContent::Output,
            t.screens.active().cursor.semantic_content
        );
    }

    #[test]
    fn full_reset_hyperlink() {
        let mut t = term(80, 80);
        t.screens
            .active_mut()
            .start_hyperlink(b"http://example.com", None)
            .unwrap();
        t.full_reset();
        assert_eq!(0, t.screens.active().cursor.hyperlink_id);
    }

    #[test]
    fn full_reset_origin_mode() {
        let mut t = term(10, 10);
        t.set_cursor_pos(3, 5);
        t.modes.set(Mode::Origin, true);
        t.full_reset();
        assert_eq!(0, t.screens.active().cursor.y);
        assert_eq!(0, t.screens.active().cursor.x);
        assert!(!t.modes.get(Mode::Origin));
    }

    #[test]
    fn full_reset_status_display() {
        let mut t = term(10, 10);
        t.status_display = ansi::StatusDisplay::StatusLine;
        t.full_reset();
        assert_eq!(ansi::StatusDisplay::Main, t.status_display);
    }

    #[test]
    fn default_xt_checksum_survives_resets() {
        let mut t = Terminal::init(Options {
            cols: 10,
            rows: 10,
            default_xt_checksum: xt_checksum::Flags {
                positive: true,
                ..xt_checksum::Flags::default()
            },
            ..Options::default()
        })
        .unwrap();
        assert_eq!(
            xt_checksum::Flags {
                positive: true,
                ..xt_checksum::Flags::default()
            },
            t.flags.xt_checksum
        );
        t.flags.xt_checksum = xt_checksum::Flags {
            full: true,
            ..xt_checksum::Flags::default()
        };
        t.full_reset();
        assert_eq!(
            xt_checksum::Flags {
                positive: true,
                ..xt_checksum::Flags::default()
            },
            t.flags.xt_checksum
        );
        t.set_default_xt_checksum(xt_checksum::Flags {
            no_trim: true,
            ..xt_checksum::Flags::default()
        });
        assert_eq!(
            xt_checksum::Flags {
                no_trim: true,
                ..xt_checksum::Flags::default()
            },
            t.flags.xt_checksum
        );
        t.full_reset();
        assert_eq!(
            xt_checksum::Flags {
                no_trim: true,
                ..xt_checksum::Flags::default()
            },
            t.flags.xt_checksum
        );
        t.flags.xt_checksum = xt_checksum::Flags {
            full: true,
            ..xt_checksum::Flags::default()
        };
        t.soft_reset();
        assert_eq!(
            xt_checksum::Flags {
                no_trim: true,
                ..xt_checksum::Flags::default()
            },
            t.flags.xt_checksum
        );
    }

    #[test]
    fn soft_reset_modes() {
        let mut t = term(10, 10);
        t.modes.set(Mode::Insert, true);
        t.modes.set(Mode::Origin, true);
        t.modes.set(Mode::Wraparound, false);
        t.modes.set(Mode::ReverseWrap, true);
        t.modes.set(Mode::CursorVisible, false);
        t.modes.set(Mode::CursorKeys, true);
        t.modes.set(Mode::KeypadKeys, true);
        t.modes.set(Mode::BracketedPaste, true);
        t.soft_reset();
        assert!(!t.modes.get(Mode::Insert));
        assert!(!t.modes.get(Mode::Origin));
        assert!(t.modes.get(Mode::Wraparound));
        assert!(!t.modes.get(Mode::ReverseWrap));
        assert!(t.modes.get(Mode::CursorVisible));
        assert!(!t.modes.get(Mode::CursorKeys));
        assert!(!t.modes.get(Mode::KeypadKeys));
        assert!(t.modes.get(Mode::BracketedPaste));
    }

    #[test]
    fn soft_reset_margins() {
        let mut t = term(10, 10);
        t.set_top_and_bottom_margin(3, 4);
        t.modes.set(Mode::EnableLeftAndRightMargin, true);
        t.set_left_and_right_margin(5, 6);
        t.soft_reset();
        assert!(!t.modes.get(Mode::EnableLeftAndRightMargin));
        assert_eq!(
            ScrollingRegion {
                top: 0,
                bottom: 9,
                left: 0,
                right: 9
            },
            t.scrolling_region
        );
    }

    #[test]
    fn soft_reset_keeps_the_cursor_and_screen() {
        let mut t = term(10, 10);
        t.print_string(b"hello").unwrap();
        t.set_cursor_pos(6, 5);
        t.soft_reset();
        assert_eq!(4, t.screens.active().cursor.x);
        assert_eq!(5, t.screens.active().cursor.y);
        assert_eq!("hello", t.plain_string());
    }

    #[test]
    fn soft_reset_saved_cursor() {
        let mut t = term(10, 10);
        t.set_cursor_pos(6, 5);
        t.set_attribute(sgr::Attribute::Bold).unwrap();
        t.save_cursor();
        t.soft_reset();
        t.restore_cursor();
        assert_eq!(0, t.screens.active().cursor.x);
        assert_eq!(0, t.screens.active().cursor.y);
        assert!(!t.screens.active().cursor.style.bold());
    }

    #[test]
    fn soft_reset_pen_protection_and_charsets() {
        let mut t = term(10, 10);
        t.set_attribute(sgr::Attribute::Bold).unwrap();
        t.set_protected_mode(ansi::ProtectedMode::Dec);
        t.configure_charset(charsets::Slots::G0, charsets::Charset::DecSpecial);
        t.soft_reset();
        assert_eq!(0, t.screens.active().cursor.style_id);
        assert!(!t.screens.active().cursor.protected);
        assert_eq!(
            charsets::Charset::Utf8,
            t.screens.active().charset.charsets.get(charsets::Slots::G0)
        );
    }

    #[test]
    fn soft_reset_ends_iso_protection_for_erase() {
        let mut t = term(10, 10);
        t.set_protected_mode(ansi::ProtectedMode::Iso);
        t.print(u32::from(b'A')).unwrap();
        t.set_protected_mode(ansi::ProtectedMode::Off);
        t.soft_reset();
        t.erase_display(csi::EraseDisplay::Complete, false);
        assert_eq!("", t.plain_string());
    }

    #[test]
    fn soft_reset_palette() {
        let mut t = term(10, 10);
        t.soft_reset();
        assert!(!t.flags.dirty.palette);
        let red = color::RGB {
            r: 0xff,
            g: 0,
            b: 0,
        };
        t.colors.palette.set(1, red);
        t.colors.palette.set(200, red);
        t.soft_reset();
        assert!(t.flags.dirty.palette);
        assert_eq!(0, t.colors.palette.mask().count());
        assert_eq!(color::DEFAULT[1], t.colors.palette.current[1]);
        assert_eq!(color::DEFAULT[200], t.colors.palette.current[200]);
    }

    #[test]
    fn print_attributes() {
        let mut t = term(10, 10);
        assert_eq!("0", t.print_attributes());
        t.set_attribute(sgr::Attribute::Bold).unwrap();
        assert_eq!("0;1", t.print_attributes());
        t.set_attribute(sgr::Attribute::Italic).unwrap();
        assert_eq!("0;1;3", t.print_attributes());
        t.set_attribute(sgr::Attribute::Underline(sgr::Underline::Double))
            .unwrap();
        assert_eq!("0;1;3;4:2", t.print_attributes());
        t.set_attribute(sgr::Attribute::DirectColorFg(color::RGB {
            r: 1,
            g: 2,
            b: 3,
        }))
        .unwrap();
        assert_eq!("0;1;3;4:2;38:2::1:2:3", t.print_attributes());
        t.set_attribute(sgr::Attribute::DirectColorBg(color::RGB {
            r: 4,
            g: 5,
            b: 6,
        }))
        .unwrap();
        assert_eq!("0;1;3;4:2;38:2::1:2:3;48:2::4:5:6", t.print_attributes());
    }

    #[test]
    fn deccolm_without_decmode40() {
        let mut t = term(10, 10);
        assert_eq!(10, t.cols);
        t.deccolm(DeccolmMode::Cols132).unwrap();
        assert_eq!(10, t.cols);
        assert!(!t.modes.get(Mode::Column132));
    }

    #[test]
    fn deccolm_resets_pending_wrap() {
        let mut t = term(10, 10);
        t.modes.set(Mode::EnableMode3, true);
        t.print_string(b"1234567890").unwrap();
        assert!(t.screens.active().cursor.pending_wrap);
        t.deccolm(DeccolmMode::Cols132).unwrap();
        assert!(!t.screens.active().cursor.pending_wrap);
    }

    #[test]
    fn deccolm_resets_scroll_region() {
        let mut t = term(10, 10);
        t.modes.set(Mode::EnableMode3, true);
        t.scrolling_region = ScrollingRegion {
            top: 2,
            bottom: 7,
            left: 1,
            right: 8,
        };
        t.deccolm(DeccolmMode::Cols132).unwrap();
        assert_eq!(ScrollingRegion::full(132, 10), t.scrolling_region);
    }

    #[test]
    fn mode_47_alt_screen_plain() {
        let mut t = term(10, 10);
        t.print_string(b"primary").unwrap();
        t.switch_screen_mode(SwitchScreenMode::Mode47, true)
            .unwrap();
        assert_eq!(Key::Alternate, t.screens.active_key());
        assert_eq!("", t.plain_string());
        t.print_string(b"alternate").unwrap();
        t.switch_screen_mode(SwitchScreenMode::Mode47, false)
            .unwrap();
        assert_eq!(Key::Primary, t.screens.active_key());
        assert_eq!("primary", t.plain_string());
    }

    #[test]
    fn mode_1049_alt_screen_plain() {
        let mut t = term(10, 10);
        t.print_string(b"primary").unwrap();
        t.set_cursor_pos(2, 3);
        t.switch_screen_mode(SwitchScreenMode::Mode1049, true)
            .unwrap();
        assert_eq!(Key::Alternate, t.screens.active_key());
        assert_eq!(1, t.screens.active().cursor.y);
        assert_eq!(2, t.screens.active().cursor.x);
        t.print_string(b"alternate").unwrap();
        t.switch_screen_mode(SwitchScreenMode::Mode1049, false)
            .unwrap();
        assert_eq!(Key::Primary, t.screens.active_key());
        assert_eq!(1, t.screens.active().cursor.y);
        assert_eq!(2, t.screens.active().cursor.x);
        assert_eq!("primary", t.plain_string());
    }

    #[test]
    fn set_scrollback_only_affects_primary_screen() {
        let mut t = term(80, 3);
        t.switch_screen_mode(SwitchScreenMode::Mode1049, true)
            .unwrap();
        t.set_scrollback_max_bytes(Some(123));
        t.set_scrollback_max_lines(Some(456));
        let primary = t.screens.get(Key::Primary).unwrap();
        assert!(!primary.no_scrollback);
        let alternate = t.screens.get(Key::Alternate).unwrap();
        assert!(alternate.no_scrollback);
    }
}

#[cfg(test)]
mod tests_protocol_metadata {
    use super::*;

    fn term(cols: CellCountInt, rows: CellCountInt) -> Terminal {
        Terminal::init(Options {
            cols,
            rows,
            ..Options::default()
        })
        .unwrap()
    }

    fn row(t: &mut Terminal, x: CellCountInt, y: CellCountInt) -> super::super::page::Row {
        let pin = t
            .screens
            .active()
            .pages
            .pin(Point::Active(Coordinate { x, y: u32::from(y) }))
            .unwrap();
        let rac = t.screens.active_mut().pages.pin_row_and_cell(pin);
        unsafe { *rac.row }
    }

    fn set_semantic_prompt(
        t: &mut Terminal,
        x: CellCountInt,
        y: CellCountInt,
        prompt: super::super::page::SemanticPrompt,
    ) {
        let pin = t
            .screens
            .active()
            .pages
            .pin(Point::Active(Coordinate { x, y: u32::from(y) }))
            .unwrap();
        let rac = t.screens.active_mut().pages.pin_row_and_cell(pin);
        unsafe { (*rac.row).set_semantic_prompt(prompt) };
    }

    #[test]
    fn glyph_apc_stores_session_glossary_entries() {
        let mut t = term(80, 24);
        let mut parser = glyph::CommandParser::new(1024 * 1024);
        parser.feed_slice(b"r;cp=e0a0;AAAAAAAAAAAAAA==").unwrap();
        let req = parser.complete().unwrap();
        let response = t.glyph_protocol(&req).unwrap();
        assert_eq!(
            glyph::Response::Register {
                cp: 0xE0A0,
                status: glyph::response::Status::OK,
                reason: None,
            },
            response
        );
        assert!(t.glyph_glossary.contains(0xE0A0));
        assert!(t.flags.dirty.glyph_glossary);

        let mut parser = glyph::CommandParser::new(1024 * 1024);
        parser.feed_slice(b"q;cp=e0a0").unwrap();
        let req = parser.complete().unwrap();
        assert_eq!(
            glyph::Response::Query {
                cp: 0xE0A0,
                status: glyph::response::Coverage {
                    system: false,
                    glossary: true
                },
            },
            t.glyph_protocol(&req).unwrap()
        );

        t.full_reset();
        assert!(!t.glyph_glossary.contains(0xE0A0));
    }

    #[test]
    fn insert_lines_count_over_region_blanks_row_metadata() {
        let mut t = term(5, 5);
        for _ in 0..12 {
            t.print(u32::from(b'A')).unwrap();
        }
        set_semantic_prompt(&mut t, 0, 1, super::super::page::SemanticPrompt::Prompt);
        t.set_cursor_pos(2, 1);
        t.insert_lines(10);
        for y in 1..5 {
            let r = row(&mut t, 0, y);
            assert!(!r.wrap());
            assert!(!r.wrap_continuation());
            assert_eq!(
                super::super::page::SemanticPrompt::None,
                r.semantic_prompt()
            );
        }
    }

    #[test]
    fn delete_lines_count_over_region_blanks_row_metadata() {
        let mut t = term(5, 5);
        for _ in 0..12 {
            t.print(u32::from(b'A')).unwrap();
        }
        set_semantic_prompt(&mut t, 0, 1, super::super::page::SemanticPrompt::Prompt);
        t.set_cursor_pos(2, 1);
        t.delete_lines(10);
        for y in 1..5 {
            let r = row(&mut t, 0, y);
            assert!(!r.wrap());
            assert!(!r.wrap_continuation());
            assert_eq!(
                super::super::page::SemanticPrompt::None,
                r.semantic_prompt()
            );
        }
    }

    #[test]
    fn delete_lines_blank_row_does_not_retain_semantic_prompt() {
        let mut t = term(5, 3);
        t.print(u32::from(b'$')).unwrap();
        set_semantic_prompt(&mut t, 0, 0, super::super::page::SemanticPrompt::Prompt);
        t.set_cursor_pos(1, 1);
        t.delete_lines(1);
        let r = row(&mut t, 0, 2);
        assert!(!r.wrap());
        assert!(!r.wrap_continuation());
        assert_eq!(
            super::super::page::SemanticPrompt::None,
            r.semantic_prompt()
        );
    }

    #[test]
    fn scroll_region_linefeed_recycled_row_has_default_metadata() {
        let mut t = term(5, 5);
        for _ in 0..12 {
            t.print(u32::from(b'A')).unwrap();
        }
        set_semantic_prompt(&mut t, 0, 1, super::super::page::SemanticPrompt::Prompt);
        t.set_top_and_bottom_margin(2, 4);
        t.set_cursor_pos(4, 1);
        t.linefeed().unwrap();
        let r = row(&mut t, 0, 3);
        assert!(!r.wrap());
        assert!(!r.wrap_continuation());
        assert_eq!(
            super::super::page::SemanticPrompt::None,
            r.semantic_prompt()
        );
    }

    #[test]
    fn alt_screen_scroll_up_recycled_row_has_default_metadata() {
        let mut t = term(5, 3);
        t.switch_screen_mode(SwitchScreenMode::Mode1049, true)
            .unwrap();
        for _ in 0..7 {
            t.print(u32::from(b'A')).unwrap();
        }
        set_semantic_prompt(&mut t, 0, 0, super::super::page::SemanticPrompt::Prompt);
        t.scroll_up(1).unwrap();
        let r = row(&mut t, 0, 2);
        assert!(!r.wrap());
        assert!(!r.wrap_continuation());
        assert_eq!(
            super::super::page::SemanticPrompt::None,
            r.semantic_prompt()
        );
    }

    #[test]
    fn kitty_graphics_limit_applies_to_all_screens() {
        let mut t = term(10, 10);
        t.switch_screen_mode(SwitchScreenMode::Mode1049, true)
            .unwrap();
        t.set_kitty_graphics_size_limit(1234);
        assert_eq!(
            1234,
            t.screens
                .get(Key::Primary)
                .unwrap()
                .kitty_images
                .total_limit
        );
        assert_eq!(
            1234,
            t.screens
                .get(Key::Alternate)
                .unwrap()
                .kitty_images
                .total_limit
        );
    }

    #[test]
    fn color_for_xterm_and_kitty() {
        use osc::color::Target;
        let mut t = term(10, 10);
        let red = color::RGB { r: 255, g: 0, b: 0 };
        let blue = color::RGB { r: 0, g: 0, b: 255 };
        t.colors.palette.set(1, red);
        t.colors.foreground.set(blue);
        assert_eq!(Some(red), t.color_for_xterm(Target::Palette(1)));
        assert_eq!(
            Some(blue),
            t.color_for_xterm(Target::Dynamic(color::Dynamic::Foreground))
        );
        assert_eq!(
            Some(blue),
            t.color_for_xterm(Target::Dynamic(color::Dynamic::Cursor))
        );
        assert_eq!(
            None,
            t.color_for_xterm(Target::Dynamic(color::Dynamic::PointerForeground))
        );
        assert_eq!(Some(red), t.color_for_kitty(kitty::color::Kind::Palette(1)));
        assert_eq!(
            Some(blue),
            t.color_for_kitty(kitty::color::Kind::Special(
                kitty::color::Special::Foreground
            ))
        );
    }
}

#[cfg(test)]
mod tests_extra {
    use super::*;

    fn term(cols: CellCountInt, rows: CellCountInt) -> Terminal {
        Terminal::init(Options {
            cols,
            rows,
            ..Options::default()
        })
        .unwrap()
    }

    #[test]
    fn plain_string_unwrapped_joins_soft_wrapped_rows() {
        let mut t = term(3, 5);
        t.print_string(b"hello").unwrap();
        assert_eq!("hel\nlo", t.plain_string());
        assert_eq!("hello", t.plain_string_unwrapped());
    }

    #[test]
    fn delete_chars_resets_pending_wrap() {
        let mut t = term(5, 5);
        t.print_string(b"ABCDE").unwrap();
        assert!(t.screens.active().cursor.pending_wrap);
        t.delete_chars(1);
        assert!(!t.screens.active().cursor.pending_wrap);
        t.print(u32::from(b'X')).unwrap();
        assert_eq!("ABCDX", t.plain_string());
    }

    #[test]
    fn delete_chars_resets_wrap() {
        let mut t = term(5, 5);
        t.print_string(b"ABCDE123").unwrap();
        let pin = t
            .screens
            .active()
            .pages
            .pin(Point::Active(Coordinate { x: 0, y: 0 }))
            .unwrap();
        let rac = t.screens.active_mut().pages.pin_row_and_cell(pin);
        assert!(unsafe { (*rac.row).wrap() });
        t.set_cursor_pos(1, 1);
        t.delete_chars(1);
        let rac = t.screens.active_mut().pages.pin_row_and_cell(pin);
        assert!(!unsafe { (*rac.row).wrap() });
    }

    #[test]
    fn erase_display_complete_ignores_stale_prompt_on_recycled_row() {
        let mut t = term(10, 3);
        t.print_string(b"hello").unwrap();
        let pin = t
            .screens
            .active()
            .pages
            .pin(Point::Active(Coordinate { x: 0, y: 1 }))
            .unwrap();
        let rac = t.screens.active_mut().pages.pin_row_and_cell(pin);
        unsafe { (*rac.row).set_semantic_prompt(super::super::page::SemanticPrompt::Prompt) };
        t.screens.active_mut().semantic_prompt.seen = true;
        t.set_top_and_bottom_margin(2, 3);
        t.set_cursor_pos(3, 1);
        t.linefeed().unwrap();
        t.set_top_and_bottom_margin(0, 0);
        t.erase_display(csi::EraseDisplay::Complete, false);
        assert_eq!(
            usize::from(t.screens.active().pages.rows),
            t.screens.active().pages.total_rows
        );
    }

    #[test]
    fn print_slice_uses_previous_char_for_repeat() {
        let mut t = term(10, 5);
        t.print_slice(&[u32::from(b'a'), u32::from(b'b')]).unwrap();
        t.print_repeat(2).unwrap();
        assert_eq!("abbb", t.plain_string());
    }
}

#[cfg(test)]
mod tests_prompt_erase {
    use super::*;

    fn term(cols: CellCountInt, rows: CellCountInt) -> Terminal {
        Terminal::init(Options {
            cols,
            rows,
            ..Options::default()
        })
        .unwrap()
    }

    fn prompt(action: osc::semantic_prompt::Action) -> osc::semantic_prompt::Command {
        osc::semantic_prompt::Command::new(action)
    }

    #[test]
    fn erase_display_complete_at_prompt_not_on_last_row_scrolls() {
        let mut t = term(10, 15);
        for _ in 0..10 {
            t.print_string(b"x").unwrap();
            t.carriage_return();
            t.linefeed().unwrap();
        }
        t.semantic_prompt(prompt(osc::semantic_prompt::Action::PromptStart))
            .unwrap();
        t.print_string(b"$ ").unwrap();
        t.semantic_prompt(prompt(osc::semantic_prompt::Action::EndPromptStartInput))
            .unwrap();
        t.set_cursor_pos(1, 1);
        t.erase_display(csi::EraseDisplay::Complete, false);
        assert!(t.screens.active().pages.total_rows > usize::from(t.screens.active().pages.rows));
    }

    #[test]
    fn erase_display_complete_at_input_only_prompt_scrolls() {
        let mut t = term(10, 15);
        for _ in 0..10 {
            t.print_string(b"x").unwrap();
            t.carriage_return();
            t.linefeed().unwrap();
        }
        t.semantic_prompt(prompt(osc::semantic_prompt::Action::EndPromptStartInput))
            .unwrap();
        t.print_string(b"echo hi").unwrap();
        t.carriage_return();
        t.linefeed().unwrap();
        t.print_string(b"more").unwrap();
        t.set_cursor_pos(1, 1);
        t.erase_display(csi::EraseDisplay::Complete, false);
        assert!(t.screens.active().pages.total_rows > usize::from(t.screens.active().pages.rows));
    }

    #[test]
    fn erase_display_complete_at_input_prompt_copied_from_alt_screen_scrolls() {
        let mut t = term(10, 15);
        for _ in 0..10 {
            t.print_string(b"x").unwrap();
            t.carriage_return();
            t.linefeed().unwrap();
        }
        t.switch_screen_mode(SwitchScreenMode::Mode1047, true)
            .unwrap();
        t.semantic_prompt(prompt(osc::semantic_prompt::Action::EndPromptStartInput))
            .unwrap();
        t.switch_screen_mode(SwitchScreenMode::Mode1047, false)
            .unwrap();
        assert_eq!(Key::Primary, t.screens.active_key());
        t.print_string(b"echo hi").unwrap();
        t.carriage_return();
        t.linefeed().unwrap();
        t.print_string(b"more").unwrap();
        t.set_cursor_pos(1, 1);
        t.erase_display(csi::EraseDisplay::Complete, false);
        assert!(t.screens.active().pages.total_rows > usize::from(t.screens.active().pages.rows));
    }

    #[test]
    fn resize_grows_rows_while_viewport_scrolled_up() {
        let mut t = term(2, 1);
        t.print_string(b"abcd").unwrap();
        t.print_string(b"e").unwrap();
        t.scroll_viewport(ScrollViewport::Delta(-1));
        t.print_string(b"fgh").unwrap();
        assert!(matches!(
            t.screens.active().pages.viewport(),
            pagelist::Viewport::Pin
        ));
        t.resize(Resize {
            cols: 4,
            rows: 4,
            cell_size_px: None,
        })
        .unwrap();
        assert!(matches!(
            t.screens.active().pages.viewport(),
            pagelist::Viewport::Active
        ));
    }

    #[test]
    fn resize_grows_rows_while_viewport_scrolled_up_cursor_not_at_bottom() {
        let mut t = term(5, 3);
        t.print_string(b"1\r\n2\r\n3\r\n4\r\n5\r\n6").unwrap();
        t.set_cursor_pos(1, 1);
        t.scroll_viewport(ScrollViewport::Delta(-1));
        assert!(matches!(
            t.screens.active().pages.viewport(),
            pagelist::Viewport::Pin
        ));
        t.resize(Resize {
            cols: 5,
            rows: 6,
            cell_size_px: None,
        })
        .unwrap();
        assert!(matches!(
            t.screens.active().pages.viewport(),
            pagelist::Viewport::Pin
        ));
    }
}
