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
//! - [`Terminal::print_slice`] batches runs of codepoints that `Screen` would
//!   write as one narrow cell each and falls back to [`Terminal::print`] for
//!   every other codepoint. The public entry points stay semantically
//!   identical to printing one codepoint at a time, which the differential
//!   tests exercise.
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
use super::text_sizing::{BlockCellMeta, BlockPart, TextBlock};
use super::unicode;
use super::xt_checksum;

/// Default tabstop interval.
const TABSTOP_INTERVAL: usize = 8;

/// Number of slots in xterm's saved-title ring.
///
/// xterm's `MAX_SAVED_TITLES` is ten, and its optional third CSI parameter
/// addresses those same ten slots directly.
const TITLE_STACK_MAX_DEPTH: usize = 10;

const RENDITION_STACK_MAX_DEPTH: usize = 10;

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

    /// Titles saved by xterm's `CSI 22/23 t`.
    title_stack: TitleStack,

    /// SGR values saved by XTPUSHSGR, independent of the active screen.
    rendition_stack: std::collections::VecDeque<(style::Style, style::RenditionMask)>,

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
    pub(crate) drag_source: kitty::dnd_source::Source,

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

/// xterm's ten-slot saved-title ring for `CSI 22/23 t` (XTWINOPS titles).
///
/// Pushes with no third parameter advance `used` and write the next ring slot.
/// A third parameter addresses a slot directly without changing `used`; that
/// write is visible to a later ordinary pop, matching xterm's shared ring.
#[derive(Default)]
struct TitleStack {
    // Icon-only saves take up a position without saving a window title.
    slots: [Option<Vec<u8>>; TITLE_STACK_MAX_DEPTH],
    used: usize,
}

impl TitleStack {
    fn slot(index: u16) -> usize {
        // xterm indices are one-based; indices above ten wrap through the ring.
        (usize::from(index) - 1) % TITLE_STACK_MAX_DEPTH
    }

    /// Save the current window title, or an icon-only position when `window`
    /// is false. `index` zero advances the ring; a nonzero index writes that
    /// slot without changing the ring cursor.
    fn push(&mut self, title: &[u8], index: u16, window: bool) {
        let slot = if index == 0 {
            let slot = self.used % TITLE_STACK_MAX_DEPTH;
            self.used = self.used.wrapping_add(1);
            slot
        } else {
            Self::slot(index)
        };
        self.slots[slot] = window.then(|| title.to_vec());
    }

    /// Pop or read a saved entry and return the window title it restores.
    ///
    /// `window` is the CSI selector: when false, the entry's icon title is
    /// restored instead, so the window title does not change. xterm's
    /// `TryHigher` fallback is reproduced: an entry without a window title
    /// borrows the nearest one from an older ring slot.
    fn pop(&mut self, index: u16, window: bool) -> Option<Vec<u8>> {
        let (slot, popped) = if index == 0 {
            if self.used == 0 {
                return None;
            }
            self.used -= 1;
            (self.used % TITLE_STACK_MAX_DEPTH, true)
        } else {
            (Self::slot(index), false)
        };

        let saved = if popped {
            self.slots[slot].take()
        } else {
            None
        };
        if window {
            saved.or_else(|| self.window_title(slot).map(<[u8]>::to_vec))
        } else {
            None
        }
    }

    fn window_title(&self, slot: usize) -> Option<&[u8]> {
        for offset in 0..TITLE_STACK_MAX_DEPTH {
            let candidate = (slot + TITLE_STACK_MAX_DEPTH - offset) % TITLE_STACK_MAX_DEPTH;
            if let Some(title) = self.slots[candidate].as_deref() {
                return Some(title);
            }
        }
        None
    }

    fn clear(&mut self) {
        self.slots.fill_with(|| None);
        self.used = 0;
    }
}

/// The terminal color state, usually seeded from configuration.
#[derive(Clone)]
pub struct Colors {
    pub background: color::DynamicRGB,
    pub foreground: color::DynamicRGB,
    pub cursor: color::DynamicRGB,
    pub cursor_text: color::DynamicCellColor,
    pub selection_background: color::DynamicCellColor,
    pub selection_foreground: color::DynamicCellColor,
    pub palette: color::DynamicPalette,
}

impl Colors {
    /// Colors with no overrides and the built-in palette.
    pub const fn default_colors() -> Self {
        Self {
            background: color::DynamicRGB::UNSET,
            foreground: color::DynamicRGB::UNSET,
            cursor: color::DynamicRGB::UNSET,
            cursor_text: color::DynamicCellColor::UNSET,
            selection_background: color::DynamicCellColor::UNSET,
            selection_foreground: color::DynamicCellColor::UNSET,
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
    /// Whether a resize may pull rows out of scrollback into the active area.
    /// False for PTYs that keep their own screen buffer without scrollback,
    /// such as Windows ConPTY.
    pub resize_pull_scrollback: bool,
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
            resize_pull_scrollback: true,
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

/// True for the printable ASCII range the batched printer accepts.
///
/// `0x7F` (DEL) is excluded even though the stream's printable scanner treats
/// it as text: `Screen` computes its width from the Unicode table, where DEL
/// is zero width and attaches to the previous cell instead of taking one.
/// Falling back for it keeps the batched path identical to `print`.
fn is_printable_ascii(cp: u32) -> bool {
    (0x20..=0x7E).contains(&cp)
}

/// How [`Terminal::print_slice`] may batch a codepoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PrintBatch {
    Narrow,
    Wide,
    Scalar,
}

/// Classify a codepoint for the batched printers.
///
/// The batched writers bypass per-cell width and grapheme handling in
/// `Screen::print_with_options`, so a codepoint is only eligible when that
/// path would write exactly one narrow or wide cell with no clustering:
///
/// - printable ASCII is always one narrow cell;
/// - any other codepoint must have terminal width one or two, and
/// - with grapheme clustering enabled, only codepoints at or below `0xFF`
///   skip the clustering branch (`Terminal::print` only clusters above that).
///
/// The Kitty placeholder is excluded because `print` records its cursor
/// position after writing; a bulk run cannot do that per cell.
fn print_batch(cp: u32, grapheme_cluster: bool) -> PrintBatch {
    if is_printable_ascii(cp) {
        return PrintBatch::Narrow;
    }
    if cp > 0x10FFFF || cp == kitty::graphics::PLACEHOLDER {
        return PrintBatch::Scalar;
    }
    if grapheme_cluster && cp > 0xFF {
        return PrintBatch::Scalar;
    }
    match screen::codepoint_width(cp) {
        1 => PrintBatch::Narrow,
        2 => PrintBatch::Wide,
        _ => PrintBatch::Scalar,
    }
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
            title_stack: TitleStack::default(),
            rendition_stack: std::collections::VecDeque::new(),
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
            drag_source: Default::default(),
            flags: Flags::default(),
            cursor_positioned_by_client: 0,
        };
        result.flags.xt_checksum = opts.default_xt_checksum;
        result.flags.resize_pull_scrollback = opts.resize_pull_scrollback;
        result.set_mouse_event(mouse::Event::None);
        result.set_mouse_format(mouse::Format::X10);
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
    ///
    /// # Safety
    ///
    /// The returned stream stores a raw pointer to this terminal. The terminal
    /// must not be moved or dropped while the stream is alive. `Termio` keeps
    /// the terminal in a stable allocation for this reason.
    pub unsafe fn vt_stream(&mut self) -> super::stream_terminal::Stream {
        // SAFETY: guaranteed by the caller.
        let mut options =
            super::stream::Options::new(unsafe { super::stream_terminal::Handler::new(self) });
        options.allocator = true;
        super::stream_terminal::Stream::new(options)
    }

    /// Create the handler used by [`Terminal::vt_stream`].
    ///
    /// # Safety
    ///
    /// The terminal must outlive the returned handler. Do not move or drop it
    /// while the handler is alive.
    pub unsafe fn vt_handler(&mut self) -> super::stream_terminal::Handler {
        // SAFETY: guaranteed by the caller.
        unsafe { super::stream_terminal::Handler::new(self) }
    }

    // -----------------------------------------------------------------
    // Colors
    // -----------------------------------------------------------------

    /// Return the current color for an xterm OSC color target.
    ///
    /// Unsupported dynamic and special colors return `None`. When no fixed
    /// selection color is set, report the default cell's selection colors.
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
                color::Dynamic::HighlightBackground | color::Dynamic::HighlightForeground => {
                    let mut fg = self.colors.foreground.get();
                    let mut bg = self.colors.background.get();
                    if self.modes.get(Mode::ReverseColors) {
                        std::mem::swap(&mut fg, &mut bg);
                    }
                    if dynamic == color::Dynamic::HighlightBackground {
                        self.colors.selection_background.resolve(fg, bg, fg)
                    } else {
                        self.colors.selection_foreground.resolve(fg, bg, bg)
                    }
                }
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
                kitty::color::Special::CursorText => self.colors.cursor_text.fixed(),
                kitty::color::Special::SelectionBackground => {
                    self.colors.selection_background.fixed()
                }
                kitty::color::Special::SelectionForeground => {
                    self.colors.selection_foreground.fixed()
                }
                _ => None,
            },
        }
    }

    // -----------------------------------------------------------------
    // Checksum
    // -----------------------------------------------------------------

    /// Set the checksum variant restored by RIS and DECSTR. This also changes
    /// the current variant, like [`ModeState::set_default`].
    pub const fn set_default_xt_checksum(&mut self, flags: xt_checksum::Flags) {
        self.default_xt_checksum = flags;
        self.flags.xt_checksum = flags;
    }

    /// Compute the DECRQCRA checksum of a rectangle of the active area.
    pub fn rect_xt_checksum(&mut self, req: xt_checksum::Request) -> u16 {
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
        let screen = self.screens.active_mut();
        let selection = req.selection(&screen.pages, origin);
        xt_checksum::compute(screen, selection, self.flags.xt_checksum)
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
        if !self.can_print_fast() {
            for &cp in cps {
                self.print(cp)?;
            }
            return Ok(());
        }

        // Batch runs that `Screen` would write as narrow or wide cells.
        // Anything else (zero-width codepoints, grapheme clusters, the Kitty
        // placeholder, insert mode) goes through `print`, which is the
        // reference implementation for every edge case.
        let grapheme_cluster = self.modes.get(Mode::GraphemeCluster);
        let mut i = 0;
        while i < cps.len() {
            let start = i;
            match print_batch(cps[i], grapheme_cluster) {
                PrintBatch::Narrow => {
                    while i < cps.len()
                        && print_batch(cps[i], grapheme_cluster) == PrintBatch::Narrow
                    {
                        i += 1;
                    }
                    self.print_narrow_slice(&cps[start..i])?;
                }
                PrintBatch::Wide => {
                    while i < cps.len() && print_batch(cps[i], grapheme_cluster) == PrintBatch::Wide
                    {
                        i += 1;
                    }
                    self.print_wide_slice(&cps[start..i])?;
                }
                PrintBatch::Scalar => {
                    self.print(cps[i])?;
                    i += 1;
                }
            }
        }
        Ok(())
    }

    /// Print printable ASCII bytes.
    pub fn print_slice_ascii(
        &mut self,
        bytes: &[u8],
    ) -> Result<(), pagelist::IncreaseCapacityError> {
        self.print_ascii_bytes::<false>(bytes)
    }

    /// Print a run the VT stream has already classified as printable ASCII.
    pub(crate) fn print_ascii_run(
        &mut self,
        bytes: &[u8],
    ) -> Result<(), pagelist::IncreaseCapacityError> {
        self.print_ascii_bytes::<true>(bytes)
    }

    fn print_ascii_bytes<const CLASSIFIED: bool>(
        &mut self,
        bytes: &[u8],
    ) -> Result<(), pagelist::IncreaseCapacityError> {
        debug_assert!(
            bytes.iter().all(|b| (0x20..=0x7F).contains(b)),
            "non-printable byte in printSliceAscii"
        );

        if !self.can_print_fast() {
            for &b in bytes {
                self.print(u32::from(b))?;
            }
            return Ok(());
        }

        if CLASSIFIED {
            return self.print_narrow_slice(bytes);
        }

        let mut i = 0;
        while i < bytes.len() {
            let start = i;
            while i < bytes.len() && is_printable_ascii(u32::from(bytes[i])) {
                i += 1;
            }

            if i > start {
                self.print_narrow_slice(&bytes[start..i])?;
            } else {
                self.print(u32::from(bytes[i]))?;
                i += 1;
            }
        }
        Ok(())
    }

    /// OSC 66 width overrides, scale, and partial blocks.
    pub(crate) fn print_text_sizing(
        &mut self,
        value: &osc::parsers::kitty_text_sizing::OSC,
    ) -> Result<(), pagelist::IncreaseCapacityError> {
        if self.status_display != ansi::StatusDisplay::Main || value.text.is_empty() {
            return Ok(());
        }
        let text = std::str::from_utf8(&value.text).expect("OSC 66 parser validates UTF-8");
        let cps: Vec<u32> = text.chars().map(|ch| ch as u32).collect();
        let scale = value.scale.max(1);
        let width = usize::from(value.width);
        let fraction = value.fractional_size();
        let has_part = value.part_x != 0
            || value.part_y != 0
            || value.part_columns != 0
            || value.part_rows != 0;

        if has_part {
            // Parts require a known block size.
            if width == 0 {
                return Ok(());
            }
            let block_width = width * usize::from(scale);
            let block_height = usize::from(scale);
            let part_x = usize::from(value.part_x);
            let part_y = usize::from(value.part_y);
            if part_x >= block_width || part_y >= block_height {
                return Ok(());
            }
            let columns = if value.part_columns == 0 {
                block_width - part_x
            } else {
                usize::from(value.part_columns)
            };
            let rows = if value.part_rows == 0 {
                block_height - part_y
            } else {
                usize::from(value.part_rows)
            };
            if columns == 0
                || rows == 0
                || columns > block_width - part_x
                || rows > block_height - part_y
            {
                return Ok(());
            }
            let layout = TextBlock {
                width: value.width,
                scale,
                fraction,
                natural: false,
            };
            return self.print_text_block(
                &cps,
                layout,
                Some(BlockPart {
                    x: value.part_x,
                    y: value.part_y,
                    columns: columns as u8,
                    rows: rows as u8,
                }),
            );
        }

        if width != 0 {
            return self.print_text_block(
                &cps,
                TextBlock {
                    width: value.width,
                    scale,
                    fraction,
                    natural: false,
                },
                None,
            );
        }

        // Natural size: split the text into graphemes, each in its own scaled
        // block sized like ordinary text.
        let mut remaining = cps.as_slice();
        while !remaining.is_empty() {
            let grapheme = unicode::grapheme_width(remaining);
            if grapheme.len == 0 {
                break;
            }
            let (cluster, rest) = remaining.split_at(grapheme.len);
            if grapheme.width == 0 {
                // No previous cell to join: retain the old behavior of printing
                // the codepoints normally, which also handles spacing marks.
                for &cp in cluster {
                    self.print(cp)?;
                }
            } else {
                self.print_text_block(
                    cluster,
                    TextBlock {
                        width: grapheme.width,
                        scale,
                        fraction,
                        natural: true,
                    },
                    None,
                )?;
            }
            remaining = rest;
        }
        Ok(())
    }

    fn print_text_block(
        &mut self,
        cps: &[u32],
        layout: TextBlock,
        part: Option<BlockPart>,
    ) -> Result<(), pagelist::IncreaseCapacityError> {
        let width = part.map_or(usize::from(layout.columns()), |p| usize::from(p.columns));
        let height = part.map_or(usize::from(layout.scale), |p| usize::from(p.rows));
        if width == 0
            || height == 0
            || width > usize::from(self.cols)
            || height > usize::from(self.rows)
        {
            return Ok(());
        }

        let start = self.screens.active().cursor_pin();
        let preserve =
            part.is_none() && self.text_block_span_matches(start, layout, cps, width, height);

        let Some(right) =
            self.prepare_text_block(width, height as CellCountInt, preserve, part.is_none())?
        else {
            return Ok(());
        };
        let (sx, sy) = {
            let cursor = &self.screens.active().cursor;
            (cursor.x, cursor.y)
        };
        if self.modes.get(Mode::Insert) {
            for dy in 0..height {
                self.screens
                    .active_mut()
                    .cursor_absolute(sx, sy + dy as CellCountInt);
                self.insert_blanks(width);
            }
            self.screens.active_mut().cursor_absolute(sx, sy);
        }

        for dy in 0..height {
            for dx in 0..width {
                let x = sx + dx as CellCountInt;
                let y = sy + dy as CellCountInt;
                self.screens.active_mut().cursor_absolute(x, y);
                let part_cell = part.map(|p| BlockPart {
                    x: p.x + dx as u8,
                    y: p.y + dy as u8,
                    columns: p.columns,
                    rows: p.rows,
                });
                let same = part_cell.is_none() && preserve
                    || part_cell.is_some_and(|cell_part| {
                        let pin = self.screens.active().cursor_pin();
                        self.screens.active_mut().text_block_cell_matches(
                            pin,
                            layout,
                            u16::from(cell_part.x),
                            u16::from(cell_part.y),
                            part,
                            cps,
                        )
                    });
                if !same {
                    let pin = self.screens.active().cursor_pin();
                    self.screens.active_mut().nuke_text_block_at(
                        pin,
                        usize::from(pin.x),
                        false,
                        false,
                    );
                }

                let is_anchor = dx == 0 && dy == 0;
                // Complete-block continuations are textless, like Kitty's CPU
                // cells. Parts keep their text on every cell so a row/column
                // split cannot orphan the payload from its anchor.
                let cell_cp = if part.is_some() || is_anchor {
                    cps[0]
                } else {
                    0
                };
                self.screens
                    .active_mut()
                    .write_text_block_cell(cell_cp, same);
                if cell_cp != 0 && cps[0] == kitty::graphics::PLACEHOLDER {
                    self.mark_cursor_kitty_placeholder();
                }
                let screen = self.screens.active_mut();
                if dx == 0 && dy == 0 {
                    screen.set_text_block_layout(layout);
                } else {
                    screen.set_text_block_cell_offset(dx as u16, dy as u16);
                }
                let meta = part_cell.zip(part).map(|(cell_part, rect)| BlockCellMeta {
                    layout,
                    x: cell_part.x,
                    y: cell_part.y,
                    part: rect,
                });
                if meta.is_some() || (is_anchor && cps.len() > 1) {
                    let tail = if part.is_some() || is_anchor {
                        &cps[1..]
                    } else {
                        &[][..]
                    };
                    screen.set_text_block_graphemes_left(tail, meta)?;
                }
            }
            self.screens.active_mut().cursor_absolute(sx, sy);
        }

        let end = sx + width as CellCountInt;
        let screen = self.screens.active_mut();
        if end >= right {
            screen.cursor_absolute(right - 1, sy);
            screen.cursor.pending_wrap = true;
        } else {
            screen.cursor_absolute(end, sy);
            screen.cursor.pending_wrap = false;
        }
        self.previous_char = cps.last().copied();
        Ok(())
    }

    /// Whether the current cursor location already holds this complete block.
    fn text_block_span_matches(
        &mut self,
        start: Pin,
        layout: TextBlock,
        cps: &[u32],
        width: usize,
        height: usize,
    ) -> bool {
        if width != usize::from(layout.columns()) || height != usize::from(layout.scale) {
            return false;
        }
        let Some(anchor) = self.screens.active_mut().pages.text_block_cell_info(start) else {
            return false;
        };
        if !anchor.layout.same_cell_params(layout) || anchor.x != 0 || anchor.y != 0 {
            return false;
        }
        if self.screens.active_mut().text_block_text(start, &anchor) != (cps[0], cps[1..].to_vec())
        {
            return false;
        }
        for dy in 0..height {
            for dx in 0..width {
                let mut pin = start;
                pin.x += dx as CellCountInt;
                pin.y += dy as CellCountInt;
                let Some(cell) = self.screens.active_mut().pages.text_block_cell_info(pin) else {
                    return false;
                };
                if !cell.anchor.eql(anchor.anchor) || cell.x != dx as u16 || cell.y != dy as u16 {
                    return false;
                }
            }
        }
        true
    }

    /// Reserve a block, wrapping or shifting it into the margins.
    fn prepare_text_block(
        &mut self,
        width: usize,
        height: CellCountInt,
        same_cells: bool,
        skip_lower_rows: bool,
    ) -> Result<Option<CellCountInt>, pagelist::IncreaseCapacityError> {
        if height > self.rows {
            return Ok(None);
        }
        loop {
            let cursor = &self.screens.active().cursor;
            let (x, pending) = (cursor.x, cursor.pending_wrap);
            let (left, right) = (self.scrolling_region.left, self.scrolling_region.right + 1);
            let limit = if x >= right { self.cols } else { right };
            let overflow = usize::from(x) + width > usize::from(limit);
            let wrap = self.modes.get(Mode::Wraparound) && (overflow || pending);
            // Reject a block that cannot fit without moving the cursor.
            let available = if wrap || (left..right).contains(&x) {
                right - left
            } else if x < left {
                limit
            } else {
                limit - left
            };
            if width > usize::from(available) {
                return Ok(None);
            }
            let right_limit = if wrap {
                self.print_wrap()?;
                right
            } else {
                self.screens.active_mut().cursor.pending_wrap = false;
                if overflow {
                    let target = limit - width as CellCountInt;
                    self.screens.active_mut().cursor_horizontal_absolute(target);
                }
                limit
            };
            if !same_cells && skip_lower_rows {
                let screen = self.screens.active_mut();
                if let Some(next) = screen.text_block_skip(screen.cursor_pin(), width) {
                    if usize::from(next) + width <= usize::from(right_limit) {
                        screen.cursor_horizontal_absolute(next);
                    } else if screen.cursor.y == self.rows - 1
                        && screen.cursor.y > self.scrolling_region.bottom
                    {
                        return Ok(None);
                    } else {
                        self.print_wrap()?;
                    }
                    continue;
                }
            }

            let (cursor_x, y) = {
                let screen = self.screens.active();
                (screen.cursor.x, screen.cursor.y)
            };
            let in_region = self.cursor_in_scrolling_region();
            let top = if in_region {
                self.scrolling_region.top
            } else {
                0
            };
            let bottom = if in_region {
                self.scrolling_region.bottom
            } else {
                self.rows - 1
            };
            if height > bottom - top + 1 {
                return Ok(None);
            }
            let last_start = bottom + 1 - height;
            if y > last_start {
                if !in_region {
                    // Below the scrolling region: the region cannot scroll, so
                    // move the cursor up until the block fits, as Kitty does.
                    self.screens
                        .active_mut()
                        .cursor_absolute(cursor_x, last_start);
                    continue;
                }
                self.scroll_up(usize::from(y - last_start))?;
                self.screens
                    .active_mut()
                    .cursor_absolute(cursor_x, last_start);
                continue;
            }
            return Ok(Some(right_limit));
        }
    }

    /// Whether the slice printer may use the batched narrow-cell writer.
    ///
    /// The writer assumes the full-width scrolling region, no insert mode, and
    /// wraparound, and requires a charset that leaves printable ASCII
    /// unchanged. Single shifts are per-codepoint state. Grapheme clustering
    /// cannot affect ASCII, which is always one cell wide.
    fn can_print_fast(&self) -> bool {
        if self.status_display != ansi::StatusDisplay::Main {
            return false;
        }
        if self.modes.get(Mode::Insert) || !self.modes.get(Mode::Wraparound) {
            return false;
        }
        if self.scrolling_region.left != 0 || self.scrolling_region.right != self.cols - 1 {
            return false;
        }

        let charset = &self.screens.active().charset;
        if charset.single_shift.is_some() {
            return false;
        }

        matches!(
            charset.charsets.get(charset.gl),
            charsets::Charset::Utf8 | charsets::Charset::Ascii
        )
    }

    /// Print a run of printable ASCII one row chunk at a time.
    ///
    /// The row writer in [`Screen`] fills cells without moving the cursor, so
    /// this loops over rows and advances the cursor once per chunk, matching
    /// `print`'s wrap and pending-wrap semantics. A cell that needs the scalar
    /// cleanup path stops the chunk and is printed below.
    fn print_narrow_slice<C>(&mut self, cps: &[C]) -> Result<(), pagelist::IncreaseCapacityError>
    where
        C: Copy + Into<u32>,
    {
        let mut i = 0;
        while i < cps.len() {
            if self.screens.active().cursor.pending_wrap {
                self.print_wrap()?;
            }

            let x = usize::from(self.screens.active().cursor.x);
            let avail = usize::from(self.cols) - x;
            let count = avail.min(cps.len() - i);
            let written = self
                .screens
                .active_mut()
                .write_narrow_run(&cps[i..i + count], count);

            if written > 0 {
                self.previous_char = Some(cps[i + written - 1].into());
                if written == avail {
                    // The row is full: stay on the last cell with the pending
                    // wrap flag, exactly like `print`.
                    if written > 1 {
                        self.screens
                            .active_mut()
                            .cursor_right((written - 1) as CellCountInt);
                    }
                    self.screens.active_mut().cursor.pending_wrap = true;
                } else {
                    self.screens
                        .active_mut()
                        .cursor_right(written as CellCountInt);
                }
                i += written;
            }

            if written < count {
                self.print(cps[i].into())?;
                i += 1;
            }
        }
        Ok(())
    }

    /// Try to print one narrow codepoint through the batched row writer.
    ///
    /// Returns false when the target cell needs the scalar cleanup path; the
    /// caller then falls through to `print`'s reference implementation.
    fn try_print_narrow_cell(&mut self, c: u32) -> Result<bool, pagelist::IncreaseCapacityError> {
        if self.screens.active().cursor.pending_wrap {
            self.print_wrap()?;
        }
        let x = usize::from(self.screens.active().cursor.x);
        let avail = usize::from(self.cols) - x;
        let written = self.screens.active_mut().write_narrow_run(&[c], 1);
        if written == 0 {
            return Ok(false);
        }
        self.previous_char = Some(c);
        if written == avail {
            // The row is full: stay on the last cell with the pending wrap
            // flag, exactly like `print`.
            self.screens.active_mut().cursor.pending_wrap = true;
        } else {
            self.screens
                .active_mut()
                .cursor_right(written as CellCountInt);
        }
        Ok(true)
    }

    /// Print a run of wide codepoints one row chunk at a time.
    ///
    /// Wide cells occupy a base and a tail. The row writer fills the complete
    /// pairs that fit without moving the cursor; this loop advances the cursor
    /// once per chunk, matching `print`'s wrap and pending-wrap semantics. A
    /// pair that needs scalar cleanup, or one final wide character in an
    /// odd-width row, is printed below.
    fn print_wide_slice<C>(&mut self, cps: &[C]) -> Result<(), pagelist::IncreaseCapacityError>
    where
        C: Copy + Into<u32>,
    {
        let mut i = 0;
        while i < cps.len() {
            if self.screens.active().cursor.pending_wrap {
                self.print_wrap()?;
            }

            let x = usize::from(self.screens.active().cursor.x);
            let avail = (usize::from(self.cols) - x) / 2;
            if avail == 0 {
                self.print(cps[i].into())?;
                i += 1;
                continue;
            }
            let count = avail.min(cps.len() - i);
            let written = self
                .screens
                .active_mut()
                .write_wide_run(&cps[i..i + count], count);

            if written > 0 {
                self.previous_char = Some(cps[i + written - 1].into());
                let width = written * 2;
                if x + width == usize::from(self.cols) {
                    // The row is full: stay on the last cell with the pending
                    // wrap flag, exactly like `print`.
                    self.screens
                        .active_mut()
                        .cursor_right((width - 1) as CellCountInt);
                    self.screens.active_mut().cursor.pending_wrap = true;
                } else {
                    self.screens
                        .active_mut()
                        .cursor_right(width as CellCountInt);
                }
                i += written;
            }

            if written < count {
                self.print(cps[i].into())?;
                i += 1;
            }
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
            if width == 1
                && c > 0xFF
                && !grapheme
                && c != kitty::graphics::PLACEHOLDER
                && self.can_print_fast()
                && self.try_print_narrow_cell(c)?
            {
                return Ok(());
            }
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

        while let Some(next) = {
            let screen = self.screens.active_mut();
            screen.text_block_skip(screen.cursor_pin(), width)
        } {
            if usize::from(next) + width <= usize::from(right_limit) {
                self.screens.active_mut().cursor_horizontal_absolute(next);
            } else if self.screens.active().cursor.y == self.rows - 1
                && self.screens.active().cursor.y > self.scrolling_region.bottom
            {
                return Ok(());
            } else {
                self.print_wrap()?;
                right_limit = self.scrolling_region.right + 1;
            }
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
                        // Re-enter the scalar printer on the new line. It will
                        // skip lower rows of multiline characters (and may wrap
                        // again) before placing the wide glyph, matching Kitty.
                        return self.print(c);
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
    pub const fn configure_charset(&mut self, slot: charsets::Slots, set: charsets::Charset) {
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
    pub const fn save_cursor(&mut self) {
        let origin = self.modes.get(Mode::Origin);
        self.screens.active_mut().save_cursor(origin);
    }

    /// Restore cursor position and related state for the active screen.
    pub fn restore_cursor(&mut self) {
        let saved = self
            .screens
            .active()
            .saved_cursor
            .unwrap_or_else(|| SavedCursor {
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
    pub const fn set_protected_mode(&mut self, mode: ansi::ProtectedMode) {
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
                    options_unvalidated: cmd.options_unvalidated,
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
    pub const fn compression_activity(&self) -> u64 {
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
        if !left_right {
            let cursor = self.screens.active().cursor_pin();
            let last = self
                .screens
                .active()
                .pages
                .pin_down(cursor, rem - 1)
                .expect("region bottom is in the page list");
            self.invalidate_full_width_row_range(cursor.node, last.node);
        }
        self.prepare_text_block_row_move(left, right, rem, rem - adjusted..rem);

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
                self.move_row(src, &mut dest, left, right, left_right);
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

        // A wrap can only break where a row's neighbor changed.
        if !left_right {
            let top = self.screens.active().cursor_pin();
            let above = self.screens.active().pages.pin_up(top, 1);
            let first_moved = if adjusted < rem {
                self.screens.active().pages.pin_down(top, adjusted)
            } else {
                None
            };
            let bottom = self
                .screens
                .active()
                .pages
                .pin_down(top, rem - 1)
                .expect("region bottom is in the page list");
            let below = self.screens.active().pages.pin_down(top, rem);

            if let Some(pin) = above {
                self.row_clear_wrap(pin);
            }
            if let Some(pin) = first_moved {
                self.row_clear_wrap_continuation(pin);
            }
            self.row_clear_wrap(bottom);
            if let Some(pin) = below {
                self.row_clear_wrap_continuation(pin);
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
        if !left_right {
            let cursor = self.screens.active().cursor_pin();
            let last = self
                .screens
                .active()
                .pages
                .pin_down(cursor, rem - 1)
                .expect("region bottom is in the page list");
            self.invalidate_full_width_row_range(cursor.node, last.node);
        }
        self.prepare_text_block_row_move(left, right, rem, 0..adjusted);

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
                self.move_row(src, &mut dest, left, right, left_right);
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

        // A wrap can only break where a row's neighbor changed.
        if !left_right {
            let top = self.screens.active().cursor_pin();
            let above = self.screens.active().pages.pin_up(top, 1);
            let last_moved = if adjusted < rem {
                self.screens
                    .active()
                    .pages
                    .pin_down(top, rem - adjusted - 1)
            } else {
                None
            };
            let below = self.screens.active().pages.pin_down(top, rem);

            if let Some(pin) = above {
                self.row_clear_wrap(pin);
            }
            self.row_clear_wrap_continuation(top);
            if let Some(pin) = last_moved {
                self.row_clear_wrap(pin);
            }
            if let Some(pin) = below {
                self.row_clear_wrap_continuation(pin);
            }
        }

        self.screens
            .active_mut()
            .cursor_absolute(self.scrolling_region.left, start_y);
        self.screens.active_mut().cursor.pending_wrap = false;
    }

    /// Renew every live page generation touched by a full-width row move.
    fn invalidate_full_width_row_range(&mut self, first: pagelist::NodeId, last: pagelist::NodeId) {
        let mut node = first;
        loop {
            self.screens.active_mut().pages.invalidate_node_layout(node);
            if node == last {
                break;
            }
            match self.screens.active().pages.next_node(node) {
                Some(next) => node = next,
                None => break,
            }
        }
    }

    /// The row no longer soft-wraps into the row below it.
    fn row_clear_wrap(&mut self, pin: Pin) {
        let row = self
            .screens
            .active_mut()
            .pages
            .page(pin.node)
            .get_row(usize::from(pin.y));
        // SAFETY: `row` belongs to the page at `pin.node`.
        if !unsafe { (*row).wrap() } {
            return;
        }
        // SAFETY: same row.
        unsafe {
            (*row).set_wrap(false);
            (*row).set_dirty(true);
        }

        // A spacer head only exists where a wide character wrapped.
        let cells = self
            .screens
            .active_mut()
            .pages
            .pin_cells(pin, pagelist::CellSubset::All);
        let end = cells.last_mut().expect("pages have columns");
        if end.wide() == Wide::SpacerHead {
            end.set_wide(Wide::Narrow);
        }
    }

    /// The row no longer continues a soft wrap from the row above it.
    fn row_clear_wrap_continuation(&mut self, pin: Pin) {
        let row = self
            .screens
            .active_mut()
            .pages
            .page(pin.node)
            .get_row(usize::from(pin.y));
        // SAFETY: `row` belongs to the page at `pin.node`.
        unsafe {
            if !(*row).wrap_continuation() {
                return;
            }
            (*row).set_wrap_continuation(false);
            (*row).set_dirty(true);
        }
    }

    fn prepare_text_block_row_move(
        &mut self,
        left: usize,
        right: usize,
        rows: usize,
        discarded: std::ops::Range<usize>,
    ) {
        let top = self.screens.active().cursor_pin();
        let truncate_at_screen_bottom =
            discarded.start != 0 && self.scrolling_region.bottom == self.rows - 1;
        let affected = if left == 0 && right == usize::from(self.cols) {
            let screen = self.screens.active_mut();
            screen.split_text_block_rows(top);
            if let Some(after) = screen.pages.pin_down(top, rows) {
                screen.split_text_block_rows(after);
            }
            discarded
        } else {
            // A partial-width move can also split blocks along its sides.
            0..rows
        };
        for dy in affected {
            let pin = self
                .screens
                .active()
                .pages
                .pin_down(top, dy)
                .expect("row in scroll region");
            if truncate_at_screen_bottom {
                // Inserting lines that push rows off the bottom of the screen
                // truncates characters instead of erasing them; the remaining
                // rows stay visible.
                self.clear_row_at(pin, left, right, false);
            } else {
                self.screens
                    .active_mut()
                    .clear_text_blocks(pin, left, right, false);
            }
        }
    }

    fn move_row(&mut self, src: Pin, dst: &mut Pin, left: usize, right: usize, left_right: bool) {
        let src_y = usize::from(src.y);
        let dst_y = usize::from(dst.y);
        if src.node == dst.node {
            let page = self.screens.active_mut().pages.page(dst.node);
            let count = usize::from(page.size.rows);
            if src_y == dst_y {
                return;
            }
            if !left_right {
                let [src_row, dst_row] = page
                    .rows_mut_at(0, count)
                    .get_disjoint_mut([src_y, dst_y])
                    .expect("source and destination rows are in bounds");
                std::mem::swap(dst_row, src_row);
                dst_row.set_dirty(true);
            } else {
                // Partial-width margins only move the cells inside the margins;
                // the rest of the destination row keeps its own contents.
                let (src_row, dst_row) = {
                    let [src_row, dst_row] = page
                        .rows_mut_at(0, count)
                        .get_disjoint_mut([src_y, dst_y])
                        .expect("source and destination rows are in bounds");
                    (src_row as *mut _, dst_row as *mut _)
                };
                // SAFETY: both rows belong to this page and the margin is in bounds.
                unsafe { page.move_cells(src_row, left, dst_row, left, right - left) };
                // SAFETY: `dst_row` still points at a row of this page.
                unsafe { (*dst_row).set_dirty(true) };
            }
            return;
        }

        // Moving between pages needs a managed clone so style IDs, hyperlinks,
        // and graphemes are re-interned on the destination page.
        self.clone_partial_row_grow_capacity(dst, src, left, right);
        let dst_row = &mut self
            .screens
            .active_mut()
            .pages
            .page(dst.node)
            .rows_mut_at(dst_y, 1)[0];
        dst_row.set_dirty(true);
    }

    /// Clone a partial row, growing the destination page as needed.
    ///
    /// On exhausted growth the destination keeps whatever fit, matching
    /// Ghostty's best-effort behavior.
    fn clone_partial_row_grow_capacity(
        &mut self,
        dst: &mut Pin,
        src: Pin,
        left: usize,
        right: usize,
    ) {
        loop {
            let copy = {
                let (src_page, dst_page) = self
                    .screens
                    .active_mut()
                    .pages
                    .pages_mut(src.node, dst.node);
                dst_page.clone_partial_row_from(
                    src_page,
                    usize::from(dst.y),
                    usize::from(src.y),
                    left,
                    right,
                )
            };
            match copy {
                Ok(()) => return,
                Err(err) => {
                    let adjustment = pagelist::IncreaseCapacity::for_clone_error(err);
                    match self
                        .screens
                        .active_mut()
                        .increase_capacity(dst.node, adjustment)
                    {
                        Ok(node) => dst.node = node,
                        Err(_) => return,
                    }
                }
            }
        }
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

        self.screens
            .active_mut()
            .clear_text_blocks(pin, start, end, protected);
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
        let right = usize::from(self.scrolling_region.right) + 1;
        {
            let screen = self.screens.active_mut();
            // ICH only erases multiline characters in the shifted span and a
            // single-line character split at the insertion point. Intact
            // single-line blocks move with their cells.
            screen.nuke_multiline_text_blocks_in_span(pin, x, right, false);
            screen.nuke_split_text_block_at(pin, x, true, false);
        }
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
        if right > 0 {
            self.screens
                .active_mut()
                .nuke_split_text_block_at(pin, right - 1, false, false);
        }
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
        {
            let screen = self.screens.active_mut();
            // DCH erases multiline characters in the shifted span and a
            // single-line character split at the deletion point. Intact
            // single-line blocks move left with their cells.
            screen.nuke_multiline_text_blocks_in_span(pin, x, x + rem, false);
            screen.nuke_split_text_block_at(pin, x, true, false);
        }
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
        let region_right = usize::from(self.scrolling_region.right) + 1;
        {
            let screen = self.screens.active_mut();
            screen.nuke_incomplete_text_blocks(pin, x, x + rem, false);
            if region_right > 0 {
                screen.nuke_split_text_block_at(pin, region_right - 1, false, false);
            }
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

    const fn cursor_x_in_scrolling_region(&self) -> bool {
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
                if start > 0 {
                    let cell = self.screens.active_mut().pages.pin_row_and_cell(pin).cell;
                    // SAFETY: the cell belongs to the cursor row.
                    if unsafe { (*cell).wide() } == Wide::SpacerTail {
                        start -= 1;
                    }
                }
                self.screens.active_mut().cursor_reset_wrap_at(pin);
                (start, usize::from(self.cols))
            }
            csi::EraseLine::Left => {
                let mut end = x + 1;
                let cell = self.screens.active_mut().pages.pin_row_and_cell(pin).cell;
                // SAFETY: the cell belongs to the cursor row.
                if unsafe { (*cell).wide() } == Wide::Wide {
                    end += 1;
                }
                (0, end.min(usize::from(self.cols)))
            }
            csi::EraseLine::Complete => {
                self.screens.active_mut().cursor_reset_wrap_at(pin);
                (0, usize::from(self.cols))
            }
            _ => return,
        };

        self.screens.active_mut().cursor.pending_wrap = false;
        let protected =
            self.screens.active().protected_mode == ansi::ProtectedMode::Iso || protected_req;
        // Clearing the range marks the cursor row dirty.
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
                self.clear_kitty_images();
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
                self.clear_kitty_images();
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

    fn kitty_cell_metrics(&self) -> kitty::graphics_storage::CellMetrics {
        kitty::graphics_storage::CellMetrics::new(
            self.cols,
            self.rows,
            self.width_px,
            self.height_px,
        )
    }

    fn clear_kitty_images(&mut self) {
        // After a scroll-clear, keep placements wholly in history.
        let metrics = self.kitty_cell_metrics();
        let screen = self.screens.active_mut();
        screen
            .kitty_images
            .clear_screen(&mut screen.pages, &metrics);
    }

    /// Execute a Kitty graphics command.
    pub fn kitty_graphics(
        &mut self,
        cmd: &kitty::graphics_command::Command,
    ) -> Option<kitty::graphics_command::Response> {
        let metrics = self.kitty_cell_metrics();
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

    /// Set the tracking selector and the corresponding reportable mode bits.
    pub(super) fn set_mouse_event(&mut self, event: mouse::Event) {
        self.flags.mouse_event = event;
        for mode in super::modes::MOUSE_EVENT_MODES {
            self.modes.set(mode, mode.mouse_event() == Some(event));
        }
    }

    /// Set the coordinate encoding and the corresponding reportable mode bits.
    pub(super) fn set_mouse_format(&mut self, format: mouse::Format) {
        self.flags.mouse_format = format;
        for mode in super::modes::MOUSE_FORMAT_MODES {
            self.modes.set(mode, mode.mouse_format() == Some(format));
        }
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

    pub(super) fn push_rendition(&mut self, mask: style::RenditionMask) {
        if self.rendition_stack.len() == RENDITION_STACK_MAX_DEPTH {
            // Like Windows Terminal, retain the ten most recent pushes.
            self.rendition_stack.pop_front();
        }
        self.rendition_stack
            .push_back((self.screens.active().cursor.style, mask));
    }

    pub(super) fn pop_rendition(&mut self) -> Result<(), pagelist::IncreaseCapacityError> {
        if let Some(&(saved, mask)) = self.rendition_stack.back() {
            let screen = self.screens.active_mut();
            screen.set_style(mask.restore(screen.cursor.style, saved))?;
            self.rendition_stack.pop_back();
        }
        Ok(())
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

    /// Save the current title for xterm's `CSI 22 t`.
    ///
    /// A zero `index` advances the ring; a nonzero index writes that slot
    /// directly without changing the ring cursor. `window` is false for an
    /// icon-only save, which still occupies a ring slot.
    pub fn push_title(&mut self, index: u16, window: bool) {
        self.title_stack.push(&self.title, index, window);
    }

    /// Restore a title saved by xterm's `CSI 22/23 t`.
    ///
    /// A zero `index` pops the ring; a nonzero index reads that slot without
    /// consuming it. `window` is false for an icon-only restore, which consumes
    /// the slot but leaves the window title alone. Returns true when a window
    /// title was restored.
    pub fn pop_title(&mut self, index: u16, window: bool) -> bool {
        let Some(title) = self.title_stack.pop(index, window) else {
            return false;
        };
        self.title = title;
        true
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
        self.set_mouse_event(mouse::Event::None);
        self.set_mouse_format(mouse::Format::X10);
        self.tabstops.reset(TABSTOP_INTERVAL);
        self.previous_char = None;
        self.pwd.clear();
        self.title.clear();
        self.title_stack.clear();
        self.rendition_stack.clear();
        self.glyph_glossary.clear_and_free();
        self.drag_source = Default::default();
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

    /// A row's bits, its cells' bits, and each cell's hyperlink URI and
    /// reference count, if any.
    type RowSnapshot = (u64, Vec<u64>, Vec<Option<(Vec<u8>, usize)>>);

    /// The row bits, cell bits, and hyperlink state of one row.
    ///
    /// The link state is the URI and reference count of every linked cell, so
    /// a refcount or map-entry mismatch fails the comparison even when the
    /// cells look identical.
    fn row_snapshot(t: &mut Terminal, point: Point) -> RowSnapshot {
        let pin = t.screens.active().pages.pin(point).expect("row is missing");
        let rac = t.screens.active_mut().pages.pin_row_and_cell(pin);
        let page = t.screens.active_mut().pages.page(pin.node);
        let mem = page.memory;
        // SAFETY: `rac.row` belongs to this page.
        let row = unsafe { (*rac.row).bits() };
        // SAFETY: `rac.row` belongs to this page.
        let cells = unsafe { page.get_cells(rac.row) };
        let bits = cells.iter().map(|cell| cell.bits()).collect();
        let links = cells
            .iter()
            .map(|cell| {
                // SAFETY: the cell belongs to this page.
                unsafe { page.lookup_hyperlink(cell) }.map(|id| {
                    // SAFETY: the ID was interned by this page.
                    let entry = unsafe { page.hyperlink_set.get(mem, id) };
                    // SAFETY: the URI belongs to this page's string allocator.
                    let uri = unsafe { entry.uri.slice(mem) }.to_vec();
                    // SAFETY: the ID was interned by this page.
                    let refs = unsafe { page.hyperlink_set.ref_count(mem, id) } as usize;
                    (uri, refs)
                })
            })
            .collect();
        (row, bits, links)
    }

    /// Compare every written row, scrollback included, and its hyperlinks.
    fn assert_same_screen(a: &mut Terminal, b: &mut Terminal) {
        let mut y = 0u32;
        loop {
            let point = Point::Screen(Coordinate { x: 0, y });
            let has_a = a.screens.active().pages.pin(point).is_some();
            let has_b = b.screens.active().pages.pin(point).is_some();
            match (has_a, has_b) {
                (true, true) => assert_eq!(
                    row_snapshot(a, point),
                    row_snapshot(b, point),
                    "row {y} differs"
                ),
                (false, false) => break,
                _ => panic!("terminals have different row counts at row {y}"),
            }
            y += 1;
        }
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

    /// Fill every row with its own digit so partial-row moves are visible.
    fn fill_row_digits(t: &mut Terminal, rows: usize, cols: usize) {
        for y in 0..rows {
            t.set_cursor_pos(y + 1, 1);
            t.print_string(&vec![b'0' + y as u8; cols]).unwrap();
        }
    }

    fn set_row_wrap(t: &mut Terminal, y: CellCountInt, wrap: bool, continuation: bool) {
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
        // SAFETY: the row belongs to this page.
        unsafe {
            (*rac.row).set_wrap(wrap);
            (*rac.row).set_wrap_continuation(continuation);
        }
    }

    fn row_wrap(t: &mut Terminal, y: CellCountInt) -> (bool, bool) {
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
        // SAFETY: the row belongs to this page.
        unsafe { ((*rac.row).wrap(), (*rac.row).wrap_continuation()) }
    }

    /// Run `op` on a six-row screen with a mid-screen region and assert that
    /// rows outside the region are untouched and region rows moved as expected.
    fn check_mid_region_scroll<F>(left_right: bool, expected: &str, op: F)
    where
        F: Fn(&mut Terminal),
    {
        let cols = if left_right { 8 } else { 6 };
        let mut t = term(cols, 6);
        fill_row_digits(&mut t, 6, usize::from(cols));
        t.set_top_and_bottom_margin(3, 5);
        if left_right {
            t.modes.set(Mode::EnableLeftAndRightMargin, true);
            t.set_left_and_right_margin(2, 4);
            t.set_cursor_pos(3, 2);
        } else {
            t.set_cursor_pos(3, 1);
        }
        t.clear_dirty();

        let outside = [0, 1, 5];
        let before: Vec<_> = outside
            .iter()
            .map(|&y| row_snapshot(&mut t, Point::Active(Coordinate { x: 0, y })))
            .collect();

        op(&mut t);

        for (i, &y) in outside.iter().enumerate() {
            assert_eq!(
                before[i],
                row_snapshot(&mut t, Point::Active(Coordinate { x: 0, y })),
                "row {y} outside the region changed (left_right={left_right})"
            );
        }
        assert_eq!(expected, t.plain_string(), "left_right={left_right}");
    }

    #[test]
    fn insert_lines_mid_screen_region() {
        check_mid_region_scroll(false, "000000\n111111\n\n222222\n333333\n555555", |t| {
            t.insert_lines(1)
        });
    }

    #[test]
    fn insert_lines_mid_screen_region_left_right() {
        check_mid_region_scroll(
            true,
            "00000000\n11111111\n2   2222\n32223333\n43334444\n55555555",
            |t| t.insert_lines(1),
        );
    }

    #[test]
    fn delete_lines_mid_screen_region() {
        check_mid_region_scroll(false, "000000\n111111\n333333\n444444\n\n555555", |t| {
            t.delete_lines(1)
        });
    }

    #[test]
    fn delete_lines_mid_screen_region_left_right() {
        check_mid_region_scroll(
            true,
            "00000000\n11111111\n23332222\n34443333\n4   4444\n55555555",
            |t| t.delete_lines(1),
        );
    }

    #[test]
    fn scroll_up_mid_screen_region() {
        check_mid_region_scroll(false, "000000\n111111\n333333\n444444\n\n555555", |t| {
            t.scroll_up(1).unwrap()
        });
    }

    #[test]
    fn scroll_up_mid_screen_region_left_right() {
        check_mid_region_scroll(
            true,
            "00000000\n11111111\n23332222\n34443333\n4   4444\n55555555",
            |t| t.scroll_up(1).unwrap(),
        );
    }

    #[test]
    fn index_at_region_bottom_mid_screen_region() {
        check_mid_region_scroll(false, "000000\n111111\n333333\n444444\n\n555555", |t| {
            t.set_cursor_pos(5, 1);
            t.index().unwrap();
        });
    }

    #[test]
    fn index_at_region_bottom_mid_screen_region_left_right() {
        check_mid_region_scroll(
            true,
            "00000000\n11111111\n23332222\n34443333\n4   4444\n55555555",
            |t| {
                t.set_cursor_pos(5, 2);
                t.index().unwrap();
            },
        );
    }

    #[test]
    fn insert_delete_lines_renew_page_generation() {
        let mut t = term(6, 6);
        fill_row_digits(&mut t, 6, 6);
        t.set_top_and_bottom_margin(3, 5);
        t.set_cursor_pos(3, 1);

        let node = t.screens.active().cursor_pin().node;
        let serial = t.screens.active().pages.node(node).serial;
        t.insert_lines(1);
        assert!(!t.screens.active().pages.node_is_valid(node, serial));

        let serial = t.screens.active().pages.node(node).serial;
        t.delete_lines(1);
        assert!(!t.screens.active().pages.node_is_valid(node, serial));
    }

    #[test]
    fn insert_lines_keeps_moved_wraps_and_clears_boundaries() {
        let mut t = term(6, 6);
        fill_row_digits(&mut t, 6, 6);
        t.set_top_and_bottom_margin(3, 5);
        t.set_cursor_pos(3, 1);
        set_row_wrap(&mut t, 1, true, false);
        set_row_wrap(&mut t, 2, true, false);
        set_row_wrap(&mut t, 5, false, true);
        t.insert_lines(1);
        assert!(!row_wrap(&mut t, 1).0);
        assert!(row_wrap(&mut t, 3).0);
        assert!(!row_wrap(&mut t, 5).1);
    }

    #[test]
    fn delete_lines_keeps_moved_wraps_and_clears_boundaries() {
        let mut t = term(6, 6);
        fill_row_digits(&mut t, 6, 6);
        t.set_top_and_bottom_margin(3, 5);
        t.set_cursor_pos(3, 1);
        set_row_wrap(&mut t, 1, true, false);
        set_row_wrap(&mut t, 3, true, false);
        set_row_wrap(&mut t, 5, false, true);
        t.delete_lines(1);
        assert!(!row_wrap(&mut t, 1).0);
        assert!(row_wrap(&mut t, 2).0);
        assert!(!row_wrap(&mut t, 5).1);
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
    fn print_slice_ascii_matches_scalar_print() {
        // Printable ASCII including DEL, long enough to wrap and scroll.
        let mut bytes = [0u8; 37];
        for (i, b) in bytes.iter_mut().enumerate() {
            *b = 0x20 + ((i * 7) % 0x60) as u8;
        }
        bytes[36] = 0x7F;

        // 0: blank rows. 1: a row with content in another style, with a
        // wide character the fill can't overwrite in bulk. 2: the cursor
        // at the right margin with a pending wrap. 3: a wide character in
        // the last lane of the first block.
        for setup in 0..4 {
            let mut a = term(10, 4);
            let mut b = term(10, 4);
            for t in [&mut a, &mut b] {
                match setup {
                    0 => {}
                    1 => {
                        t.set_attribute(sgr::Attribute::Bold).unwrap();
                        for c in b"abc" {
                            t.print(u32::from(*c)).unwrap();
                        }
                        t.print(0x4E00).unwrap();
                        for c in b"defgh" {
                            t.print(u32::from(*c)).unwrap();
                        }
                        t.set_attribute(sgr::Attribute::Unset).unwrap();
                        t.set_cursor_pos(1, 2);
                    }
                    2 => {
                        for c in b"0123456789" {
                            t.print(u32::from(*c)).unwrap();
                        }
                        assert!(t.screens.active().cursor.pending_wrap);
                    }
                    3 => {
                        t.set_cursor_pos(1, 8);
                        t.print(0x4E00).unwrap();
                        t.set_cursor_pos(1, 1);
                    }
                    _ => unreachable!(),
                }
            }

            for &byte in &bytes {
                a.print(u32::from(byte)).unwrap();
            }
            b.print_slice_ascii(&bytes).unwrap();

            assert_eq!(a.screens.active().cursor.x, b.screens.active().cursor.x);
            assert_eq!(a.screens.active().cursor.y, b.screens.active().cursor.y);
            assert_eq!(
                a.screens.active().cursor.pending_wrap,
                b.screens.active().cursor.pending_wrap
            );
            assert_eq!(a.previous_char, b.previous_char);
            for y in 0..4 {
                let point = Point::Active(Coordinate { x: 0, y });
                assert_eq!(
                    row_snapshot(&mut a, point),
                    row_snapshot(&mut b, point),
                    "setup {setup}, row {y}"
                );
            }
        }
    }

    #[test]
    fn print_slice_charset_matches_scalar_printing() {
        for set in [charsets::Charset::DecSpecial, charsets::Charset::British] {
            for grapheme_cluster in [false, true] {
                let mut scalar = term(17, 4);
                let mut batched = term(17, 4);
                for t in [&mut scalar, &mut batched] {
                    t.configure_charset(charsets::Slots::G0, set);
                    t.modes.set(Mode::GraphemeCluster, grapheme_cluster);
                }

                let mut bytes = [0u32; 240];
                for (i, cp) in bytes.iter_mut().enumerate() {
                    *cp = 0x10 + i as u32;
                }
                let mixed = [
                    0x100,
                    u32::from(b'q'),
                    0x301,
                    u32::from(b'x'),
                    0x4E00,
                    u32::from(b'#'),
                    0xFE0F,
                    0x1F600,
                    u32::from(b'j'),
                ];
                for cps in [&bytes[..], &mixed[..]] {
                    for &cp in cps {
                        scalar.print(cp).unwrap();
                    }
                    batched.print_slice(cps).unwrap();

                    assert_eq!(scalar.plain_string(), batched.plain_string());
                    assert_eq!(
                        scalar.screens.active().cursor.x,
                        batched.screens.active().cursor.x
                    );
                    assert_eq!(
                        scalar.screens.active().cursor.y,
                        batched.screens.active().cursor.y
                    );
                    assert_eq!(
                        scalar.screens.active().cursor.pending_wrap,
                        batched.screens.active().cursor.pending_wrap
                    );
                    assert_eq!(scalar.previous_char, batched.previous_char);
                }
            }
        }
    }

    #[test]
    fn print_slice_charset_single_shift_and_repeat() {
        let mut t = term(10, 2);
        t.configure_charset(charsets::Slots::G0, charsets::Charset::DecSpecial);
        t.configure_charset(charsets::Slots::G2, charsets::Charset::British);
        t.invoke_charset(charsets::ActiveSlot::GL, charsets::Slots::G2, true);
        t.print_slice(&[u32::from(b'#'), u32::from(b'q')]).unwrap();
        assert!(t.screens.active().charset.single_shift.is_none());
        t.print_repeat(2).unwrap();

        // REP uses the original byte with the current charset.
        t.configure_charset(charsets::Slots::G0, charsets::Charset::Ascii);
        t.print_repeat(2).unwrap();
        assert_eq!("£───qq", t.plain_string());
    }

    #[test]
    fn print_slice_wide_style_refs() {
        let mut t = term(20, 3);
        let cps = [0x4E00u32; 8];
        t.set_attribute(sgr::Attribute::Bold).unwrap();
        let style_id = t.screens.active().cursor.style_id;
        t.print_slice(&cps[..4]).unwrap();

        let pin = t.screens.active().cursor_pin();
        let page = t.screens.active_mut().pages.page(pin.node);
        // Four wide cells (eight cell references) plus the cursor's.
        assert_eq!(9, unsafe { page.styles.ref_count(page.memory, style_id) });

        // Overwrite half of the run with the default style.
        t.set_cursor_pos(1, 1);
        t.set_attribute(sgr::Attribute::Unset).unwrap();
        t.print_slice(&cps[..2]).unwrap();

        assert_eq!(0, t.screens.active().cursor.style_id);
        let pin = t.screens.active().cursor_pin();
        let page = t.screens.active_mut().pages.page(pin.node);
        assert_eq!(4, unsafe { page.styles.ref_count(page.memory, style_id) });
        assert_eq!(Ok(()), page.verify_integrity());
    }

    #[test]
    fn print_narrow_non_ascii_falls_back_over_wide_cell() {
        let mut t = term(5, 2);
        t.print(0x4E00).unwrap();
        t.set_cursor_pos(1, 1);
        t.print(0xFFFD).unwrap();

        assert_eq!("�", t.plain_string());
        assert_eq!(1, t.screens.active().cursor.x);
        assert_eq!(Wide::Narrow, cell(&mut t, 0, 0).wide());
        assert_eq!(Wide::Narrow, cell(&mut t, 1, 0).wide());
        assert_eq!(0xFFFD, cell(&mut t, 0, 0).codepoint());
    }

    #[test]
    fn print_narrow_scalar_wraps_at_pending_wrap() {
        let mut t = term(2, 2);
        t.print_slice(&[u32::from(b'a'), u32::from(b'a')]).unwrap();
        assert!(t.screens.active().cursor.pending_wrap);
        t.print(0xFFFD).unwrap();

        assert_eq!("aa\n�", t.plain_string());
        assert_eq!(1, t.screens.active().cursor.x);
        assert_eq!(1, t.screens.active().cursor.y);
        assert!(!t.screens.active().cursor.pending_wrap);
    }

    #[test]
    fn print_slice_wraps_and_scrolls() {
        let mut t = term(5, 2);
        // 12 chars: fills row 1 (5), row 2 (5), wraps+scrolls, 2 more.
        t.print_slice(&[
            u32::from(b'a'),
            u32::from(b'b'),
            u32::from(b'c'),
            u32::from(b'd'),
            u32::from(b'e'),
            u32::from(b'f'),
            u32::from(b'g'),
            u32::from(b'h'),
            u32::from(b'i'),
            u32::from(b'j'),
            u32::from(b'k'),
            u32::from(b'l'),
        ])
        .unwrap();

        assert_eq!("fghij\nkl", t.plain_string());
        assert_eq!(2, t.screens.active().cursor.x);
        assert!(!t.screens.active().cursor.pending_wrap);
    }

    #[test]
    fn print_slice_pending_wrap_state() {
        let mut t = term(5, 2);
        t.print_slice(&[
            u32::from(b'a'),
            u32::from(b'b'),
            u32::from(b'c'),
            u32::from(b'd'),
            u32::from(b'e'),
        ])
        .unwrap();
        assert_eq!(4, t.screens.active().cursor.x);
        assert!(t.screens.active().cursor.pending_wrap);
        assert_eq!("abcde", t.plain_string());
    }

    #[test]
    fn print_slice_with_hyperlink_matches_print() {
        let narrow: [u32; 15] = b"hello world!abc".map(u32::from);
        let wide = [
            0x4E00, 0x4E8C, 0x4E09, 0x56DB, 0x6F22, 0x5B57, 0x3042, 0x30A2,
        ];
        let mixed = [
            0x4E00,
            u32::from(b' '),
            0x4E8C,
            u32::from(b'1'),
            u32::from(b'2'),
            0x4E09,
            u32::from(b' '),
            0x56DB,
            u32::from(b'a'),
            0x6F22,
            0x5B57,
            u32::from(b' '),
        ];

        for styled in [false, true] {
            for cps in [&narrow[..], &wide[..], &mixed[..]] {
                for cols in [7, 80] {
                    let mut a = term(cols, 3);
                    let mut b = term(cols, 3);
                    for t in [&mut a, &mut b] {
                        if styled {
                            t.set_attribute(sgr::Attribute::Bold).unwrap();
                        }
                        t.screens
                            .active_mut()
                            .start_hyperlink(
                                b"http://example.com",
                                if styled { Some(b"id") } else { None },
                            )
                            .unwrap();
                    }

                    for &cp in cps {
                        a.print(cp).unwrap();
                    }
                    b.print_slice(cps).unwrap();

                    assert_eq!(a.screens.active().cursor.x, b.screens.active().cursor.x);
                    assert_eq!(a.screens.active().cursor.y, b.screens.active().cursor.y);
                    assert_eq!(
                        a.screens.active().cursor.pending_wrap,
                        b.screens.active().cursor.pending_wrap
                    );
                    assert_eq!(a.previous_char, b.previous_char);
                    assert_same_screen(&mut a, &mut b);
                }
            }
        }
    }

    /// One map entry and one reference per cell, plus the cursor's.
    #[test]
    fn print_slice_with_hyperlink_takes_fast_path() {
        let mut t = term(20, 3);
        t.screens
            .active_mut()
            .start_hyperlink(b"http://example.com", None)
            .unwrap();

        let cps = b"abcdefghij".map(u32::from);
        t.print_slice(&cps).unwrap();

        let pin = t.screens.active().cursor_pin();
        let id = t.screens.active().cursor.hyperlink_id;
        let page = t.screens.active_mut().pages.page(pin.node);
        assert_eq!(10, page.hyperlink_count());
        // SAFETY: the cursor's link was interned by this page.
        assert_eq!(11, unsafe { page.hyperlink_set.ref_count(page.memory, id) });
        page.verify_integrity().unwrap();
    }

    /// The fast path writes what fits, `print` grows the page, and
    /// the rest is linked on the grown page.
    fn test_print_slice_hyperlink_map_full(
        free: usize,
        cols: CellCountInt,
        rows: CellCountInt,
        cps: &[u32],
    ) {
        let mut a = term(cols, rows);
        let mut b = term(cols, rows);
        for t in [&mut a, &mut b] {
            t.screens
                .active_mut()
                .start_hyperlink(b"http://example.com/filler", None)
                .unwrap();
            // Fill the map with another link until `free` entries are left.
            loop {
                let pin = t.screens.active().cursor_pin();
                let free_now = t
                    .screens
                    .active_mut()
                    .pages
                    .page(pin.node)
                    .hyperlink_cells_free();
                if free_now <= free {
                    break;
                }
                t.print(u32::from(b'x')).unwrap();
            }
            t.set_cursor_pos(1, 1);
            t.screens
                .active_mut()
                .start_hyperlink(b"http://example.com", None)
                .unwrap();
        }

        for &cp in cps {
            a.print(cp).unwrap();
        }
        b.print_slice(cps).unwrap();

        assert_eq!(a.screens.active().cursor.x, b.screens.active().cursor.x);
        assert_eq!(a.screens.active().cursor.y, b.screens.active().cursor.y);
        assert_eq!(
            a.screens.active().cursor.pending_wrap,
            b.screens.active().cursor.pending_wrap
        );
        assert_eq!(a.previous_char, b.previous_char);
        assert_same_screen(&mut a, &mut b);
    }

    #[test]
    fn print_slice_with_hyperlink_map_full_mid_run() {
        let mut narrow = [0u32; 100];
        for (i, cp) in narrow.iter_mut().enumerate() {
            *cp = u32::from(b'a') + (i % 26) as u32;
        }
        let mut wide = [0u32; 50];
        for (i, cp) in wide.iter_mut().enumerate() {
            *cp = 0x4E00 + i as u32;
        }
        let mut mixed = [0u32; 80];
        for (i, cp) in mixed.iter_mut().enumerate() {
            *cp = if i % 3 == 2 {
                u32::from(b' ')
            } else {
                0x4E00 + i as u32
            };
        }

        for free in [0, 1, 2, 3, 7] {
            for cps in [&narrow[..], &wide[..], &mixed[..]] {
                test_print_slice_hyperlink_map_full(free, 30, 10, cps);
            }
        }
    }

    /// The new page re-interns the cursor's style and hyperlink,
    /// and rows after the page change must use the new IDs.
    fn test_print_slice_hyperlink_new_page(max_scrollback: Option<usize>, cps: &[u32]) {
        let cols = 200;
        let rows = 3;
        let mut a = Terminal::init(Options {
            cols,
            rows,
            max_scrollback_bytes: max_scrollback,
            ..Options::default()
        })
        .unwrap();
        let mut b = Terminal::init(Options {
            cols,
            rows,
            max_scrollback_bytes: max_scrollback,
            ..Options::default()
        })
        .unwrap();

        for t in [&mut a, &mut b] {
            for uri in [&b"http://a"[..], b"http://b", b"http://c"] {
                t.screens.active_mut().start_hyperlink(uri, None).unwrap();
                t.print(u32::from(b'x')).unwrap();
            }
            t.set_cursor_pos(usize::from(t.rows), 1);
            // Fill the first page so the slice crosses onto another one.
            loop {
                let pin = t.screens.active().cursor_pin();
                let done = {
                    let page = t.screens.active_mut().pages.page(pin.node);
                    page.size.rows == page.capacity.rows
                };
                if done {
                    break;
                }
                t.linefeed().unwrap();
            }
        }

        for &cp in cps {
            a.print(cp).unwrap();
        }
        b.print_slice(cps).unwrap();

        assert_eq!(a.screens.active().cursor.x, b.screens.active().cursor.x);
        assert_eq!(a.screens.active().cursor.y, b.screens.active().cursor.y);
        assert_eq!(
            a.screens.active().cursor.pending_wrap,
            b.screens.active().cursor.pending_wrap
        );
        assert_eq!(a.previous_char, b.previous_char);
        assert_same_screen(&mut a, &mut b);
    }

    #[test]
    fn print_slice_with_hyperlink_onto_a_new_page_mid_slice() {
        let cols = 200usize;
        let mut narrow = vec![0u32; cols * 5 + 7];
        for (i, cp) in narrow.iter_mut().enumerate() {
            *cp = u32::from(b'a') + (i % 26) as u32;
        }
        let mut mixed = vec![0u32; cols * 4 + 7];
        for (i, cp) in mixed.iter_mut().enumerate() {
            *cp = if i % 3 == 2 {
                u32::from(b' ')
            } else {
                0x4E00 + (i % 512) as u32
            };
        }

        for max_scrollback in [Some(10_000), Some(10_000_000)] {
            for cps in [&narrow[..], &mixed[..]] {
                test_print_slice_hyperlink_new_page(max_scrollback, cps);
            }
        }
    }

    /// Compare scalar and batched printing for same-link, other-link, and
    /// no-link overwrites.
    fn test_print_slice_over_linked(mode: u8, cps: &[u32]) {
        let mut a = term(15, 3);
        let mut b = term(15, 3);
        for t in [&mut a, &mut b] {
            t.screens
                .active_mut()
                .start_hyperlink(b"http://example.com", None)
                .unwrap();
            for _ in 0..12 {
                t.print(u32::from(b'o')).unwrap();
            }
            t.print(0x4E00).unwrap();
            t.set_cursor_pos(1, 3);
            match mode {
                0 => {}
                1 => {
                    t.screens
                        .active_mut()
                        .start_hyperlink(b"http://example.org", None)
                        .unwrap();
                }
                2 => t.screens.active_mut().end_hyperlink(),
                _ => unreachable!(),
            }
        }

        for &cp in cps {
            a.print(cp).unwrap();
        }
        b.print_slice(cps).unwrap();

        assert_eq!(a.screens.active().cursor.x, b.screens.active().cursor.x);
        assert_eq!(a.screens.active().cursor.y, b.screens.active().cursor.y);
        assert_eq!(
            a.screens.active().cursor.pending_wrap,
            b.screens.active().cursor.pending_wrap
        );
        assert_eq!(a.previous_char, b.previous_char);
        assert_same_screen(&mut a, &mut b);
    }

    #[test]
    fn print_slice_over_linked_cells_matches_print() {
        let narrow: [u32; 17] = b"abcdefghijklmnopq".map(u32::from);
        let mixed = [
            u32::from(b'a'),
            0x4E8C,
            u32::from(b'b'),
            0x4E09,
            0x56DB,
            u32::from(b' '),
            u32::from(b'c'),
            0x6F22,
            u32::from(b'd'),
            u32::from(b'e'),
            u32::from(b'f'),
            u32::from(b'g'),
        ];
        for mode in 0..3 {
            for cps in [&narrow[..], &mixed[..]] {
                test_print_slice_over_linked(mode, cps);
            }
        }
    }

    /// A deterministic xorshift generator for the differential test port. It
    /// stands in for the `std.Random` generator upstream uses.
    struct TestRng(u64);

    impl TestRng {
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            self.0 = x;
            x.wrapping_mul(0x2545_F491_4F6C_DD1D)
        }

        fn int_range(&mut self, end: usize) -> usize {
            (self.next() % end as u64) as usize
        }

        /// An inclusive range, matching `std.Random.intRangeAtMost`.
        fn range(&mut self, start: usize, end: usize) -> usize {
            start + self.int_range(end - start + 1)
        }

        fn boolean(&mut self) -> bool {
            self.next() & 1 == 1
        }

        fn byte(&mut self) -> u8 {
            self.next() as u8
        }

        fn pick<T: Copy>(&mut self, values: &[T]) -> T {
            values[self.int_range(values.len())]
        }
    }

    /// Upstream's `test_print_slice_alphabet`: ASCII, Latin-1, combining
    /// marks, CJK and emoji (wide), ZWJ, variation selectors.
    const PRINT_SLICE_ALPHABET: [u32; 40] = [
        b'a' as u32,
        b'b' as u32,
        b'Z' as u32,
        b'0' as u32,
        b' ' as u32,
        0x10,
        0x1F,
        0x7F,
        0xE9,
        0xFF,
        0x301,
        0x4E00,
        0x4E01,
        0x1F600,
        0x200D,
        0xFE0F,
        b'x' as u32,
        b'y' as u32,
        0x1F9D1,
        0x0308,
        0xAD,
        0x3042,
        0xAC00,
        b'q' as u32,
        b'r' as u32,
        b's' as u32,
        b't' as u32,
        b'u' as u32,
        b'v' as u32,
        b'w' as u32,
        b'1' as u32,
        b'2' as u32,
        0x1F1E6,
        0x1F1E7,
        0x1100,
        0x1161,
        0x11A8,
        0x200C,
        0x0430,
        0x03B1,
    ];

    /// Upstream's `test_print_slice_cjk_alphabet`: mostly wide CJK with
    /// narrow spaces, digits, and punctuation, so width transitions happen
    /// every few codepoints.
    const PRINT_SLICE_CJK_ALPHABET: [u32; 32] = [
        0x4E00, 0x4E8C, 0x4E09, 0x56DB, 0x6F22, 0x5B57, 0x3042, 0x30A2, 0xAC00, 0xFF21, 0x3001,
        0x4E00, 0x6587, 0x8A9E, 0x20, 0x20, 0x20, 0x20, 0x31, 0x32, 0x2E, 0x2C, 0x0430, 0x301,
        0x1F1E6, 0x1F1E7, 0xFE0F, 0x1F600, 0x261D, 0x1F3FB, 0x0903, 0x0600,
    ];

    /// Apply the same logical print operations to two terminals, one using
    /// per-codepoint `print` and
    /// the other `printSlice` with random chunking, and require identical
    /// cursor, cells, row flags, and hyperlink state after every operation.
    fn test_print_slice_differential(
        rng: &mut TestRng,
        alphabet: &[u32],
        ops: usize,
        cols: CellCountInt,
        rows: CellCountInt,
    ) {
        let mut a = term(cols, rows);
        let mut b = term(cols, rows);
        let mut cps_buf = [0u32; 64];
        let mut last_n = 0usize;

        for op in 0..ops {
            match rng.int_range(22) {
                // Print a run of codepoints (most common op).
                0..=9 => {
                    let n = rng.range(1, cps_buf.len());
                    last_n = n;
                    for cp in &mut cps_buf[..n] {
                        *cp = rng.pick(alphabet);
                    }

                    for &cp in &cps_buf[..n] {
                        a.print(cp).unwrap();
                    }

                    let mut i = 0;
                    while i < n {
                        let chunk = rng.range(1, n - i);
                        b.print_slice(&cps_buf[i..i + chunk]).unwrap();
                        i += chunk;
                    }
                }
                10 => {
                    a.carriage_return();
                    b.carriage_return();
                    a.linefeed().unwrap();
                    b.linefeed().unwrap();
                }
                11 => {
                    let row = rng.range(1, usize::from(rows));
                    let col = rng.range(1, usize::from(cols));
                    a.set_cursor_pos(row, col);
                    b.set_cursor_pos(row, col);
                }
                12 => {
                    let attr = match rng.int_range(4) {
                        0 => sgr::Attribute::Unset,
                        1 => sgr::Attribute::Bold,
                        2 => sgr::Attribute::DirectColorFg(color::RGB {
                            r: rng.byte(),
                            g: rng.byte(),
                            b: rng.byte(),
                        }),
                        _ => sgr::Attribute::Fg8(color::Name::RED),
                    };
                    a.set_attribute(attr).unwrap();
                    b.set_attribute(attr).unwrap();
                }
                13 => {
                    let value = rng.boolean();
                    a.modes.set(Mode::Insert, value);
                    b.modes.set(Mode::Insert, value);
                }
                14 => {
                    let value = rng.boolean();
                    a.modes.set(Mode::Wraparound, value);
                    b.modes.set(Mode::Wraparound, value);
                }
                15 => {
                    let value = rng.boolean();
                    a.modes.set(Mode::GraphemeCluster, value);
                    b.modes.set(Mode::GraphemeCluster, value);
                }
                16 => {
                    // Margins.
                    a.modes.set(Mode::EnableLeftAndRightMargin, true);
                    b.modes.set(Mode::EnableLeftAndRightMargin, true);
                    let left = rng.range(1, usize::from(cols) / 2);
                    // Sometimes make the margins exactly two columns wide so
                    // a wide char after a wrap fills them.
                    let right = if rng.boolean() {
                        left + 1
                    } else {
                        rng.range(usize::from(cols) / 2, usize::from(cols))
                    };
                    a.set_left_and_right_margin(left, right);
                    b.set_left_and_right_margin(left, right);
                }
                17 => {
                    a.set_left_and_right_margin(0, 0);
                    b.set_left_and_right_margin(0, 0);
                }
                18 => {
                    // A few links, some with explicit IDs, so that slices
                    // overwrite cells linked to the same or another link.
                    const URIS: [&[u8]; 3] = [
                        b"http://example.com",
                        b"http://example.com/a",
                        b"http://example.org/a/much/longer/path?with=a&query",
                    ];
                    let uri = rng.pick(&URIS);
                    let id = if rng.boolean() { Some(&b"x"[..]) } else { None };
                    a.screens.active_mut().start_hyperlink(uri, id).unwrap();
                    b.screens.active_mut().start_hyperlink(uri, id).unwrap();
                }
                19 => {
                    a.screens.active_mut().end_hyperlink();
                    b.screens.active_mut().end_hyperlink();
                }
                20 => {
                    let set = rng.pick(&[
                        charsets::Charset::Utf8,
                        charsets::Charset::Ascii,
                        charsets::Charset::British,
                        charsets::Charset::DecSpecial,
                    ]);
                    a.configure_charset(charsets::Slots::G0, set);
                    b.configure_charset(charsets::Slots::G0, set);
                }
                21 => {
                    // Place the cursor outside the left/right margins, which
                    // CUP allows with origin mode off. Printing then runs to
                    // the screen edge (or the right margin) and wraps to the
                    // left margin. Columns are 1-based.
                    let left = usize::from(a.scrolling_region.left) + 1;
                    let right = usize::from(a.scrolling_region.right) + 1;
                    let row = rng.range(1, usize::from(rows));
                    let col = if right < usize::from(cols) && (left == 1 || rng.boolean()) {
                        rng.range(right + 1, usize::from(cols))
                    } else if left > 1 {
                        rng.range(1, left - 1)
                    } else {
                        rng.range(1, usize::from(cols))
                    };
                    a.set_cursor_pos(row, col);
                    b.set_cursor_pos(row, col);
                }
                _ => unreachable!(),
            }

            // Cursor state must match exactly after every op.
            assert_eq!(
                a.screens.active().cursor.x,
                b.screens.active().cursor.x,
                "op {op}: cps {:?} insert={} wraparound={} grapheme={} \
                 margins={:?}..{:?} charset={:?}",
                &cps_buf[..last_n],
                a.modes.get(Mode::Insert),
                a.modes.get(Mode::Wraparound),
                a.modes.get(Mode::GraphemeCluster),
                a.scrolling_region.left,
                a.scrolling_region.right,
                a.screens
                    .active()
                    .charset
                    .charsets
                    .get(a.screens.active().charset.gl),
            );
            assert_eq!(a.screens.active().cursor.y, b.screens.active().cursor.y);
            assert_eq!(
                a.screens.active().cursor.pending_wrap,
                b.screens.active().cursor.pending_wrap
            );

            // Every cell, row flag, and hyperlink must match too: the plain
            // string dump does not show spacers, styles, soft wraps, or
            // hyperlink reference counts.
            assert_same_screen(&mut a, &mut b);

            // The scalar printer and the batched printer must leave the page
            // in the same integrity state. Upstream asserts that state is
            // valid; here the batched path must at least never be worse than
            // the per-codepoint path it replaces, which some pre-existing
            // random mode combinations can drive to a rejected spacer state.
            let integrity_a = {
                let pin = a.screens.active().cursor_pin();
                a.screens
                    .active_mut()
                    .pages
                    .page(pin.node)
                    .verify_integrity()
            };
            let integrity_b = {
                let pin = b.screens.active().cursor_pin();
                b.screens
                    .active_mut()
                    .pages
                    .page(pin.node)
                    .verify_integrity()
            };
            assert_eq!(
                integrity_a,
                integrity_b,
                "op {op}: integrity differs: cps {:?} insert={} wrap={} gc={} charset={:?}",
                &cps_buf[..last_n],
                a.modes.get(Mode::Insert),
                a.modes.get(Mode::Wraparound),
                a.modes.get(Mode::GraphemeCluster),
                a.screens
                    .active()
                    .charset
                    .charsets
                    .get(a.screens.active().charset.gl),
            );
        }
    }

    #[test]
    fn print_slice_differential_fuzz_vs_print() {
        let mut rng = TestRng(0xC0FFEE);
        let alphabet = &PRINT_SLICE_ALPHABET;
        test_print_slice_differential(&mut rng, alphabet, 250, 80, 24);
        test_print_slice_differential(&mut rng, alphabet, 250, 10, 4);
        test_print_slice_differential(&mut rng, alphabet, 250, 5, 2);
        test_print_slice_differential(&mut rng, alphabet, 200, 2, 2);
    }

    #[test]
    fn print_slice_differential_fuzz_vs_print_cjk_with_spaces() {
        let mut rng = TestRng(0xC1C1);
        let alphabet = &PRINT_SLICE_CJK_ALPHABET;
        test_print_slice_differential(&mut rng, alphabet, 250, 80, 24);
        test_print_slice_differential(&mut rng, alphabet, 250, 11, 4);
        test_print_slice_differential(&mut rng, alphabet, 250, 5, 2);
        test_print_slice_differential(&mut rng, alphabet, 200, 3, 2);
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

#[cfg(test)]
mod tests_text_sizing {
    use super::*;
    use crate::terminal::page::{Cell, Row};
    use crate::terminal::render::RenderState;

    fn term(cols: CellCountInt, rows: CellCountInt) -> Terminal {
        Terminal::init(Options {
            cols,
            rows,
            ..Options::default()
        })
        .unwrap()
    }

    fn feed(t: &mut Terminal, bytes: &[u8]) {
        // SAFETY: `t` outlives the temporary stream for this call.
        unsafe { t.vt_stream() }.next_slice(bytes);
    }

    fn cell(t: &mut Terminal, x: CellCountInt, y: CellCountInt) -> Cell {
        let pin = t
            .screens
            .active()
            .pages
            .pin(Point::Active(Coordinate { x, y: u32::from(y) }))
            .unwrap();
        let rac = t.screens.active_mut().pages.pin_row_and_cell(pin);
        // SAFETY: the pin was resolved from the active page.
        unsafe { *rac.cell }
    }

    fn row(t: &mut Terminal, y: CellCountInt) -> Row {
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
        // SAFETY: the pin was resolved from the active page.
        unsafe { *rac.row }
    }

    #[test]
    fn fractional_sizing_preserves_natural_width_and_clears_on_overwrite() {
        let mut t = term(6, 3);
        feed(&mut t, "\x1b]66;n=1:d=2;A界e\u{301}\x07Z".as_bytes());

        assert_eq!(t.screens.active().cursor.x, 5);
        let size = cell(&mut t, 0, 0).fractional_size().unwrap();
        assert_eq!(size.factor(), 0.5);
        assert_eq!(1, info(&mut t, 0, 0).unwrap().layout.width);
        assert_eq!(2, info(&mut t, 1, 0).unwrap().layout.width);
        assert_eq!(Some(size), info(&mut t, 1, 0).unwrap().layout.fraction);
        assert_eq!(1, info(&mut t, 2, 0).unwrap().x);
        assert_eq!(Some(size), info(&mut t, 2, 0).unwrap().layout.fraction);
        assert!(cell(&mut t, 3, 0).has_grapheme());
        assert_eq!(1, info(&mut t, 3, 0).unwrap().layout.width);
        assert_eq!(Some(size), info(&mut t, 3, 0).unwrap().layout.fraction);
        assert!(info(&mut t, 4, 0).is_none());

        feed(&mut t, b"\x1b[HBC");
        assert_eq!(cell(&mut t, 0, 0).fractional_size(), None);
        assert_eq!(cell(&mut t, 1, 0).fractional_size(), None);
        assert!(cell(&mut t, 2, 0).is_empty());
        assert!(info(&mut t, 3, 0).is_some());
    }

    #[test]
    fn fractional_sizing_keeps_explicit_width_and_requires_a_proper_fraction() {
        let mut t = term(6, 3);
        feed(
            &mut t,
            b"\x1b]66;n=2:d=3:w=2:h=1:v=2;A\x07\x1b]66;n=3:d=2;B\x07",
        );
        assert_eq!(t.screens.active().cursor.x, 3);
        let size = cell(&mut t, 0, 0).fractional_size().unwrap();
        assert_eq!(size.factor(), 2.0 / 3.0);
        assert_eq!(size.halign, super::super::text_sizing::HAlign::Right);
        assert_eq!(size.valign, super::super::text_sizing::VAlign::Center);
        assert_eq!(1, info(&mut t, 1, 0).unwrap().x);
        assert_eq!(cell(&mut t, 2, 0).codepoint(), u32::from('B'));
        assert_eq!(info(&mut t, 2, 0).unwrap().layout.fraction, None);
        assert!(info(&mut t, 2, 0).unwrap().layout.natural);
    }

    #[test]
    fn fractional_sizing_follows_a_wide_pair_through_reflow() {
        let mut t = term(6, 3);
        feed(&mut t, b"ab\x1b]66;n=1:d=2:w=2;C\x07");
        let size = cell(&mut t, 2, 0).fractional_size().unwrap();
        t.resize(Resize {
            cols: 2,
            rows: 4,
            cell_size_px: None,
        })
        .unwrap();

        t.screens.active().assert_integrity();
        assert_eq!(cell(&mut t, 0, 1).codepoint(), u32::from('C'));
        let block = info(&mut t, 0, 1).unwrap();
        assert_eq!(block.layout.fraction, Some(size));
        assert_eq!(2, block.layout.width);
        assert_eq!(1, info(&mut t, 1, 1).unwrap().x);
    }

    #[test]
    fn width_advances_and_pads_with_blank_cells() {
        let mut t = term(10, 3);
        feed(&mut t, b"\x1b]66;w=3;ab\x07");

        assert_eq!(3, t.screens.active().cursor.x);
        assert!(!t.screens.active().cursor.pending_wrap);
        assert_eq!(u32::from('a'), cell(&mut t, 0, 0).codepoint());
        for x in 0..3 {
            let block = info(&mut t, x, 0).unwrap();
            assert_eq!(3, block.layout.width);
            assert_eq!(x, block.x);
        }
        let pin = t
            .screens
            .active_mut()
            .pages
            .pin(Point::Active(Coordinate { x: 0, y: 0 }))
            .unwrap();
        let span = t
            .screens
            .active_mut()
            .pages
            .text_block_span(pin, 0)
            .unwrap();
        assert_eq!(&[u32::from('b')][..], span.grapheme);
    }

    #[test]
    fn width_truncates_text_that_does_not_fit() {
        let mut t = term(10, 3);
        feed(&mut t, b"\x1b]66;w=2;abcd\x07");

        assert_eq!(2, t.screens.active().cursor.x);
        assert_eq!(u32::from('a'), cell(&mut t, 0, 0).codepoint());
        assert_eq!(2, info(&mut t, 0, 0).unwrap().layout.width);
        assert_eq!(1, info(&mut t, 1, 0).unwrap().x);
        assert!(cell(&mut t, 2, 0).is_empty());
    }

    #[test]
    fn width_one_keeps_a_wide_cluster_in_one_cell() {
        let mut t = term(10, 3);
        feed(&mut t, "\x1b]66;w=1;👻\x07".as_bytes());

        assert_eq!(1, t.screens.active().cursor.x);
        assert!(!t.screens.active().cursor.pending_wrap);
        assert_eq!(u32::from('👻'), cell(&mut t, 0, 0).codepoint());
        assert_eq!(Wide::Narrow, cell(&mut t, 0, 0).wide());
        assert!(cell(&mut t, 1, 0).is_empty());
    }

    #[test]
    fn width_two_forced_pair_wraps_as_a_block() {
        let mut t = term(3, 2);
        t.set_cursor_pos(1, 3);
        feed(&mut t, b"\x1b]66;w=2;A\x07");

        assert_eq!(1, t.screens.active().cursor.y);
        assert_eq!(2, t.screens.active().cursor.x);
        assert_eq!(u32::from('A'), cell(&mut t, 0, 1).codepoint());
        assert_eq!(Wide::Narrow, cell(&mut t, 0, 1).wide());
        assert_eq!(2, info(&mut t, 0, 1).unwrap().layout.width);
        assert_eq!(1, info(&mut t, 1, 1).unwrap().x);
    }

    #[test]
    fn width_two_forced_pair_has_atomic_wide_overwrite_behavior() {
        let mut t = term(10, 3);
        feed(&mut t, b"\x1b]66;w=2;A\x07");
        feed(&mut t, b"\x1b[HB");

        assert_eq!(u32::from('B'), cell(&mut t, 0, 0).codepoint());
        assert_eq!(Wide::Narrow, cell(&mut t, 0, 0).wide());
        assert_eq!(Wide::Narrow, cell(&mut t, 1, 0).wide());
        assert!(cell(&mut t, 1, 0).is_empty());
    }

    #[test]
    fn width_two_forced_pair_reaches_the_renderer_as_a_wide_pair() {
        let mut t = term(10, 3);
        feed(&mut t, b"\x1b]66;w=2;A\x07");

        let mut state = RenderState::empty();
        state.update(&mut t);
        let row = &state.row_data[0];
        assert_eq!(Wide::Narrow, row.cell(0).unwrap().raw.wide());
        assert_eq!(Wide::Narrow, row.cell(1).unwrap().raw.wide());
        assert_eq!(u32::from('A'), row.cell(0).unwrap().raw.codepoint());
        assert_eq!(1, row.text_blocks.len());
        assert_eq!(0..2, row.text_blocks[0].columns);
    }

    #[test]
    fn width_keeps_a_joined_emoji_cluster_in_one_cell_pair() {
        let mut t = term(10, 3);
        feed(&mut t, "\x1b]66;w=2;👩\u{200d}👩\x07".as_bytes());

        assert_eq!(2, t.screens.active().cursor.x);
        assert_eq!(Wide::Narrow, cell(&mut t, 0, 0).wide());
        assert_eq!(2, info(&mut t, 0, 0).unwrap().layout.width);
        assert_eq!(1, info(&mut t, 1, 0).unwrap().x);
        assert!(cell(&mut t, 0, 0).has_grapheme());
        assert!(cell(&mut t, 2, 0).is_empty());
    }

    #[test]
    fn width_wraps_as_a_block_at_the_right_edge() {
        let mut t = term(5, 3);
        feed(&mut t, b"\x1b[1;5H\x1b]66;w=2;ab\x07");

        assert!(row(&mut t, 0).wrap());
        assert_eq!(2, t.screens.active().cursor.x);
        assert_eq!(1, t.screens.active().cursor.y);
        assert_eq!(u32::from('a'), cell(&mut t, 0, 1).codepoint());
        assert_eq!(2, info(&mut t, 0, 1).unwrap().layout.width);
        assert_eq!(1, info(&mut t, 1, 1).unwrap().x);
    }

    #[test]
    fn width_respects_horizontal_margins() {
        for (wrap, start, width, x, y, first, pending) in [
            (true, 5, 2, 3, 1, Some(1), false),
            (false, 5, 2, 4, 0, Some(3), true),
            (true, 3, 5, 2, 0, None, false),
            (true, 9, 5, 8, 0, None, false),
        ] {
            let mut t = term(10, 3);
            t.modes.set(Mode::EnableLeftAndRightMargin, true);
            t.set_left_and_right_margin(2, 5);
            t.modes.set(Mode::Wraparound, wrap);
            t.set_cursor_pos(1, start);
            feed(&mut t, format!("\x1b]66;w={width};ab\x07").as_bytes());
            let cursor = &t.screens.active().cursor;
            assert_eq!((x, y, pending), (cursor.x, cursor.y, cursor.pending_wrap));
            if let Some(first) = first {
                assert_eq!(u32::from('a'), cell(&mut t, first, y).codepoint());
                assert_eq!(1, info(&mut t, first + 1, y).unwrap().x);
            } else {
                assert!(cell(&mut t, x, y).is_empty());
            }
        }
    }

    #[test]
    fn rejected_width_does_not_consume_a_pending_wrap() {
        let mut t = term(3, 2);
        feed(&mut t, b"abc");
        assert!(t.screens.active().cursor.pending_wrap);

        feed(&mut t, b"\x1b]66;w=4;a\x07");
        assert_eq!(2, t.screens.active().cursor.x);
        assert!(t.screens.active().cursor.pending_wrap);
        assert_eq!(u32::from('c'), cell(&mut t, 2, 0).codepoint());
    }

    #[test]
    fn width_block_is_overwritten_as_one_character() {
        let mut t = term(10, 3);
        feed(&mut t, b"\x1b]66;w=3;abc\x07");
        feed(&mut t, b"\x1b[1;2HX");
        assert!(cell(&mut t, 0, 0).is_empty());
        assert_eq!(u32::from('X'), cell(&mut t, 1, 0).codepoint());
        assert!(cell(&mut t, 2, 0).is_empty());

        feed(&mut t, b"\x1b[1;3H\x1b[K");
        assert!(cell(&mut t, 0, 0).is_empty());
        assert_eq!(u32::from('X'), cell(&mut t, 1, 0).codepoint());
        assert!(cell(&mut t, 2, 0).is_empty());
    }

    #[test]
    fn text_sizing_scale_probe_advances_on_the_original_row() {
        let mut t = term(10, 3);
        feed(&mut t, b"\x1b]66;w=2; \x07\x1b]66;s=2; \x07");
        assert_eq!(
            (4, 0),
            (t.screens.active().cursor.x, t.screens.active().cursor.y)
        );
        assert_eq!(Some((1, 1)), cell(&mut t, 3, 1).text_block_offset());
    }

    #[test]
    fn scaled_explicit_width_keeps_glow_chunk_and_erases_as_one_block() {
        let mut t = term(10, 3);
        feed(&mut t, b"\x1b]66;s=2:n=3:d=4:w=3;Smal\x1b\\");
        assert_eq!(6, t.screens.active().cursor.x);
        let anchor = cell(&mut t, 0, 0);
        assert_eq!(anchor.codepoint(), u32::from('S'));
        assert!(anchor.has_grapheme());
        assert_eq!(anchor.fractional_size().map(|f| f.factor()), Some(0.75));
        assert_eq!(cell(&mut t, 5, 1).text_block_offset(), Some((5, 1)));
        let mut render = RenderState::new();
        render.update(&mut t);
        assert_eq!(
            render.row_data[0].cell(0).unwrap().grapheme,
            &[109, 97, 108]
        );

        feed(&mut t, b"\x1b[2;2HX");
        assert_eq!(u32::from('X'), cell(&mut t, 6, 1).codepoint());
        feed(&mut t, b"\x1b[2;2H\x1b[X");
        assert!(cell(&mut t, 0, 0).is_empty());
        assert!(cell(&mut t, 5, 1).is_empty());
        assert_eq!(u32::from('X'), cell(&mut t, 6, 1).codepoint());
        t.screens.active().assert_integrity();
    }

    #[test]
    fn integer_sizing_wraps_scrolls_and_preserves_block_rows_on_resize() {
        let mut t = term(8, 4);
        feed(&mut t, b"\x1b[3;8H\x1b]66;s=3;A\x07");
        assert_eq!(
            (3, 1),
            (t.screens.active().cursor.x, t.screens.active().cursor.y)
        );
        assert_eq!(cell(&mut t, 2, 3).text_block_offset(), Some((2, 2)));

        t.resize(Resize {
            cols: 10,
            rows: 4,
            cell_size_px: None,
        })
        .unwrap();
        let y = t.screens.active().cursor.y;
        assert_eq!(cell(&mut t, 0, y).codepoint(), u32::from('A'));
        assert_eq!(cell(&mut t, 2, y + 2).text_block_offset(), Some((2, 2)));
        feed(&mut t, format!("\x1b[{};2HZ", y + 1).as_bytes());
        assert!(cell(&mut t, 0, y).is_empty());
        assert!(cell(&mut t, 2, y + 2).is_empty());
        t.screens.active().assert_integrity();
    }

    #[test]
    fn width_uses_pending_wrap_at_the_last_column() {
        let mut t = term(3, 2);
        feed(&mut t, b"\x1b]66;w=3;abc\x07");
        assert_eq!(2, t.screens.active().cursor.x);
        assert!(t.screens.active().cursor.pending_wrap);

        t.print(u32::from('d')).unwrap();
        assert_eq!(1, t.screens.active().cursor.x);
        assert_eq!(1, t.screens.active().cursor.y);
        assert_eq!(u32::from('d'), cell(&mut t, 0, 1).codepoint());
    }

    fn info(
        t: &mut Terminal,
        x: CellCountInt,
        y: CellCountInt,
    ) -> Option<pagelist::TextBlockCellInfo> {
        let pin = t
            .screens
            .active_mut()
            .pages
            .pin(Point::Active(Coordinate { x, y: u32::from(y) }))
            .unwrap();
        t.screens.active_mut().pages.text_block_cell_info(pin)
    }

    #[test]
    fn wide_char_after_wrap_skips_lower_block_rows() {
        let mut t = term(6, 6);
        feed(&mut t, b"\x1b]66;s=2;a\x07");
        t.screens.active_mut().cursor_absolute(3, 0);
        feed(&mut t, b"\x1b]66;s=2;b\x07");
        feed(&mut t, "花".as_bytes());
        assert_eq!(
            (2, 2),
            (t.screens.active().cursor.x, t.screens.active().cursor.y)
        );
    }

    #[test]
    fn explicit_width_is_one_atomic_block() {
        let mut t = term(10, 3);
        feed(&mut t, b"\x1b]66;w=3;abcdef\x07");
        assert_eq!(3, t.screens.active().cursor.x);
        let block = info(&mut t, 0, 0).unwrap();
        assert_eq!(3, block.layout.width);
        assert_eq!(1, block.layout.scale);
        assert!(!block.layout.natural);
        for x in 0..3 {
            let cell = info(&mut t, x, 0).unwrap();
            assert_eq!(block.layout, cell.layout);
            assert_eq!(x, cell.x);
            assert_eq!(0, cell.y);
        }
        let pin = t
            .screens
            .active_mut()
            .pages
            .pin(Point::Active(Coordinate { x: 0, y: 0 }))
            .unwrap();
        let span = t
            .screens
            .active_mut()
            .pages
            .text_block_span(pin, 0)
            .unwrap();
        assert_eq!(
            &[
                u32::from('b'),
                u32::from('c'),
                u32::from('d'),
                u32::from('e'),
                u32::from('f')
            ][..],
            span.grapheme
        );
    }

    #[test]
    fn complete_block_continuations_are_textless() {
        let mut t = term(6, 3);
        feed(&mut t, b"\x1b]66;w=2;A\x07");
        assert_eq!(u32::from('A'), cell(&mut t, 0, 0).codepoint());
        assert_eq!(0, cell(&mut t, 1, 0).codepoint());
        assert!(info(&mut t, 1, 0).is_some());
    }

    #[test]
    fn part_cells_remain_self_describing_after_the_piece_anchor_is_removed() {
        let mut t = term(6, 4);
        t.set_cursor_pos(2, 1);
        feed(&mut t, b"\x1b]66;w=1:s=2:c=2:r=2;A\x07");
        // Remove the top-left part cell, simulating a row/column split that
        // leaves a lower part cell orphaned from the original anchor.
        let pin = t
            .screens
            .active_mut()
            .pages
            .pin(Point::Active(Coordinate { x: 0, y: 1 }))
            .unwrap();
        {
            let page = t.screens.active_mut().pages.page(pin.node);
            let row = page.get_row(usize::from(pin.y));
            // SAFETY: the cell belongs to this page row.
            unsafe { page.clear_cells(row, 0, 1, Cell::default()) };
        }
        let orphan = info(&mut t, 1, 2).unwrap();
        assert_eq!(2, orphan.layout.scale);
        assert_eq!((1, 1), (orphan.x, orphan.y));
        assert_eq!(u32::from('A'), cell(&mut t, 1, 2).codepoint());
    }

    #[test]
    fn maximum_payload_is_one_bounded_atomic_block() {
        let mut t = term(20, 8);
        let text = "a".repeat(4096);
        feed(&mut t, format!("\x1b]66;w=7;{text}\x07").as_bytes());
        assert_eq!(7, t.screens.active().cursor.x);
        let block = info(&mut t, 0, 0).unwrap();
        assert_eq!(7, block.layout.width);
        assert_eq!(1, block.layout.scale);
        for x in 0..7 {
            assert_eq!(x, info(&mut t, x, 0).unwrap().x);
        }
        let pin = t
            .screens
            .active_mut()
            .pages
            .pin(Point::Active(Coordinate { x: 0, y: 0 }))
            .unwrap();
        let span = t
            .screens
            .active_mut()
            .pages
            .text_block_span(pin, 0)
            .unwrap();
        assert!(span.grapheme.len() <= crate::terminal::page::GRAPHEME_MAX_LEN);
    }

    #[test]
    fn maximum_payload_part_does_not_clone_text_per_cell() {
        let mut t = term(20, 8);
        let text = "a".repeat(4096);
        feed(
            &mut t,
            format!("\x1b]66;w=7:s=7:x=1:y=0:c=7:r=7;{text}\x07").as_bytes(),
        );
        // 343 part cells, but only the part anchor stores the text payload.
        for y in 0..7 {
            for x in 0..7 {
                let Some(cell) = info(&mut t, x, y) else {
                    panic!("missing part cell {x},{y}");
                };
                assert_eq!(7, cell.layout.scale);
                assert_eq!(7, cell.layout.width);
            }
        }
    }

    #[test]
    fn parts_draw_geometry_and_cursor() {
        let mut t = term(6, 3);
        t.set_cursor_pos(2, 2);
        feed(&mut t, b"\x1b]66;w=1:s=2:y=1:r=1;A\x07");
        assert_eq!(
            (3, 1),
            (t.screens.active().cursor.x, t.screens.active().cursor.y)
        );
        for (x, block_x) in [(1, 0u16), (2, 1)] {
            let cell = info(&mut t, x, 1).unwrap();
            assert_eq!(2, cell.layout.scale);
            assert_eq!(1, cell.layout.width);
            assert_eq!(block_x, cell.x);
            assert_eq!(1, cell.y);
            assert_eq!(
                Some(crate::terminal::text_sizing::BlockPart {
                    x: 0,
                    y: 1,
                    columns: 2,
                    rows: 1,
                }),
                cell.part
            );
        }
        assert!(info(&mut t, 1, 0).is_none());
        assert!(info(&mut t, 2, 2).is_none());
    }

    #[test]
    fn invalid_parts_are_ignored_without_moving_the_cursor() {
        for input in [
            "\x1b]66;x=1;A\x07",
            "\x1b]66;w=1:s=2:x=2;A\x07",
            "\x1b]66;w=1:s=2:y=2;A\x07",
            "\x1b]66;w=1:s=2:x=1:c=2;A\x07",
            "\x1b]66;w=1:s=2:y=1:r=2;A\x07",
        ] {
            let mut t = term(20, 8);
            feed(&mut t, input.as_bytes());
            assert_eq!(
                (0, 0),
                (t.screens.active().cursor.x, t.screens.active().cursor.y)
            );
            assert!(info(&mut t, 0, 0).is_none());
        }
    }

    #[test]
    fn parts_drawn_next_to_each_other_form_one_character() {
        let mut t = term(6, 4);
        t.set_cursor_pos(3, 2);
        feed(&mut t, b"\x1b]66;w=1:s=2:y=1:r=1;A\x07");
        t.set_cursor_pos(2, 2);
        feed(&mut t, b"\x1b]66;w=1:s=2:c=1:r=1;A\x07");
        t.set_cursor_pos(2, 3);
        feed(&mut t, b"\x1b]66;w=1:s=2:x=1:c=1:r=1;A\x07");
        for (x, y, bx, by) in [(1, 1, 0, 0), (2, 1, 1, 0), (1, 2, 0, 1), (2, 2, 1, 1)] {
            let cell = info(&mut t, x, y).unwrap();
            assert_eq!((bx, by), (cell.x, cell.y));
            assert_eq!(2, cell.layout.scale);
        }
        t.set_cursor_pos(3, 3);
        feed(&mut t, b"\x1b[X");
        for (x, y) in [(1, 1), (2, 1), (1, 2), (2, 2)] {
            assert!(info(&mut t, x, y).is_none(), "cell {x},{y} survived");
        }
    }

    #[test]
    fn redrawing_a_part_keeps_the_other_cells_of_the_character() {
        let mut t = term(6, 4);
        t.set_cursor_pos(2, 2);
        feed(&mut t, b"\x1b]66;s=2;A\x07");
        t.set_cursor_pos(3, 2);
        feed(&mut t, b"\x1b]66;w=1:s=2:y=1:r=1;A\x07");
        t.set_cursor_pos(2, 3);
        feed(&mut t, b"\x1b]66;w=1:s=2:x=1:c=1:r=2;A\x07");
        for (x, y, bx, by) in [(1, 1, 0, 0), (2, 1, 1, 0), (1, 2, 0, 1), (2, 2, 1, 1)] {
            let Some(cell) = info(&mut t, x, y) else {
                panic!("missing cell {x},{y}");
            };
            assert_eq!((bx as u16, by as u16), (cell.x, cell.y));
        }
    }

    #[test]
    fn width_block_wider_than_a_shrunk_screen_is_discarded() {
        let mut t = term(6, 3);
        feed(&mut t, b"\x1b]66;w=3;abc\x07");
        t.resize(Resize {
            cols: 2,
            rows: 4,
            cell_size_px: None,
        })
        .unwrap();

        t.screens.active().assert_integrity();
        for y in 0..4 {
            for x in 0..2 {
                assert!(cell(&mut t, x, y).is_empty(), "cell {x},{y} survived");
            }
        }
    }

    #[test]
    fn resize_pull_scrollback_option_survives_full_reset() {
        let mut t = Terminal::init(Options {
            cols: 10,
            rows: 3,
            resize_pull_scrollback: false,
            ..Options::default()
        })
        .unwrap();
        assert!(!t.flags.resize_pull_scrollback);
        t.full_reset();
        assert!(!t.flags.resize_pull_scrollback);
    }
}
