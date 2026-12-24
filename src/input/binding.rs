//! Keybinding triggers, actions, and the binding set.
//!
//! This is a port of `src/input/Binding.zig`.
//!
//! # Divergence from Ghostty
//!
//! - There is no action execution in this module. [`Action`] is a data-only
//!   enum: parsing, formatting, cloning, equality, hashing, and scope
//!   classification live here; the host executes actions in [`crate::action`].
//! - The libghostty C ABI mirrors (`Trigger.C`, `Action.C`, `Flags.C`, and
//!   the GTK `getGObjectType` decl) are omitted. The packed [`Flags`] bit
//!   layout is still exposed through [`Flags::cval`].
//! - All action payloads use owned [`String`] instead of borrowed
//!   `[]const u8` slices, so an [`Action`] has no lifetime parameter and does
//!   not need an allocator. `Action::clone` is derived rather than
//!   allocator-aware. [`CursorKey`] and [`WriteScreen`] keep their upstream
//!   payload shape.
//! - [`Action::Scoped`], [`Action::scoped`], and the compile-time scoped union
//!   are omitted because they rely on Zig comptime reflection. [`Action::scope`]
//!   keeps the same `app`/`surface` classification.
//! - Formatting through the config `EntryFormatter`
//!   (`Binding.Set.Value.formatEntries`) is omitted because the config
//!   formatter is not ported. [`Trigger`] and [`Action`] implement [`Display`]
//!   so a binding can still be rendered in the `keybind = trigger=action`
//!   syntax. Physical keys are rendered using their W3C spelling (for example
//!   `KeyA`) because `key::Key`'s internal Zig tag names are private; both the
//!   W3C and upstream snake-case spellings parse identically.
//! - [`Set`] uses [`std::collections::HashMap`] instead of Ghostty's
//!   `ArrayHashMapUnmanaged`. Insertion order is therefore not observable, but
//!   lookup, overwrite, reverse-map fixup, and unbind behavior match upstream.
//!   When several bindings share an action, reverse-map fixup may keep a
//!   different duplicate than upstream's insertion-ordered map (upstream's own
//!   comment notes that it "chooses whatever" in this situation). Reverse-map
//!   removals compare the stored trigger directly instead of comparing hashes.
//!   There is no allocator, so `deinit` just resets the set and allocations
//!   cannot fail. Errors on insertion are consequently absent.
//! - The chain parent is recorded as the trigger path from the root set plus
//!   the final trigger, rather than as pointers into the hash map. This keeps
//!   [`Set`] free of self-referential pointers while preserving "chain applies
//!   to the most recently added binding" semantics.
//! - [`Set::parse_and_put`] materializes the parsed elements into a `Vec`
//!   after fully validating the input, then applies them. Upstream re-parses
//!   with a reset iterator to avoid allocation. Both approaches leave the set
//!   untouched when validation fails.
//! - [`Trigger`]'s [`PartialEq`]/[`Hash`] implement *folded* equality, which
//!   is the equality used by the binding set. [`Trigger::equal`] is the exact
//!   comparison and [`Trigger::folded_equal`] is available explicitly.
//! - `foldedCodepoint` uses Rust's `char::to_lowercase` for non-ASCII input.
//!   If the mapping produces more than one codepoint, the original codepoint
//!   is used, matching upstream's documented fallback (the full `uucode` case
//!   folding table is not available in this std-only port).
//! - When neither the produced text nor the platform unshifted codepoint is
//!   available, [`Set::get_event`] falls back to the US-QWERTY codepoint of
//!   physical letter and digit keys. This exists for Windows hosts that
//!   suppress text under Ctrl/Alt; layouts that report a different unshifted
//!   codepoint still match through that value first.
//! - `Action` float payloads are wrapped in [`ActionFloat`]. Equality and
//!   hashing compare the `f32` bit patterns so that [`Eq`] and [`Hash`] remain
//!   consistent. This means `-0.0` and `0.0` compare unequal, unlike
//!   upstream's `deepEqual`, and NaNs with the same bits compare equal.
//! - [`less_than`] handles `catch_all` triggers (sorting them after all other
//!   keys); the upstream switch over `Trigger.Key` does not mention it.
//! - The upstream `test` blocks are ported into one `#[cfg(test)] mod tests`.
//!   The three `formatEntries` tests are omitted because they depend on the
//!   unported config formatter.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::fmt;
use std::hash::{Hash, Hasher};

use crate::input::key::{Key, KeyEvent};
use crate::input::key_mods::{ALIASES, Mod, Mods};

/// Errors produced while parsing a binding or action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// The binding or trigger syntax is not valid.
    InvalidFormat,

    /// The action name or its parameter is not valid.
    InvalidAction,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidFormat => f.write_str("invalid binding format"),
            Self::InvalidAction => f.write_str("invalid binding action"),
        }
    }
}

impl std::error::Error for Error {}

/// Boolean flags that can be set per binding.
///
/// Fields can be read and written directly. [`Flags::cval`] preserves the
/// packed C bit layout: `consumed` is bit 0, `all` bit 1, `global` bit 2, and
/// `performable` bit 3. Teal's `local` condition uses bit 4.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Flags {
    /// True if this binding should consume the input when the action is
    /// triggered.
    pub consumed: bool,

    /// True if this binding should be forwarded to all active surfaces.
    pub all: bool,

    /// True if this binding is global (works system-wide).
    pub global: bool,

    /// True if this binding should only trigger if the action can be
    /// performed.
    pub performable: bool,

    /// Leave the key with the application when viewing a remote terminal.
    pub local: bool,
}

impl Default for Flags {
    fn default() -> Self {
        Self {
            consumed: true,
            all: false,
            global: false,
            performable: false,
            local: false,
        }
    }
}

impl Flags {
    /// Convert this to the C-compatible bit value.
    pub fn cval(self) -> u8 {
        u8::from(self.consumed)
            | (u8::from(self.all) << 1)
            | (u8::from(self.global) << 2)
            | (u8::from(self.performable) << 3)
            | (u8::from(self.local) << 4)
    }

    /// Build flags from [`Flags::cval`]'s bit layout.
    pub const fn from_cval(value: u8) -> Self {
        Self {
            consumed: value & 0b0001 != 0,
            all: value & 0b0010 != 0,
            global: value & 0b0100 != 0,
            performable: value & 0b1000 != 0,
            local: value & 0b1_0000 != 0,
        }
    }
}

/// A cursor-key action payload.
///
/// Upstream can never parse this action (it is only constructed by the app),
/// and its formatter panics. Here it is still a data-only value; [`Display`]
/// writes `cursor_key:<normal>,<application>` so no value is silently lost.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CursorKey {
    pub normal: String,
    pub application: String,
}

impl fmt::Display for CursorKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{},{}", self.normal, self.application)
    }
}

macro_rules! simple_enum {
    (
        $(#[$meta:meta])*
        $vis:vis enum $name:ident {
            $(
                $(#[$variant_meta:meta])*
                $variant:ident => $text:literal,
            )*
        }
    ) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        $vis enum $name {
            $(
                $(#[$variant_meta])*
                $variant,
            )*
        }

        impl $name {
            /// Parse the configuration spelling of this value.
            pub fn parse(input: &str) -> Result<Self, Error> {
                match input {
                    $($text => Ok(Self::$variant),)*
                    _ => Err(Error::InvalidFormat),
                }
            }

            /// The configuration spelling of this value.
            pub const fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $text,)*
                }
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.as_str())
            }
        }
    };
}

simple_enum! {
    /// Which search result to navigate to.
    pub enum NavigateSearch {
        Previous => "previous",
        Next => "next",
    }
}

simple_enum! {
    /// How to adjust the current selection.
    pub enum AdjustSelection {
        Left => "left",
        Right => "right",
        Up => "up",
        Down => "down",
        PageUp => "page_up",
        PageDown => "page_down",
        Home => "home",
        End => "end",
        BeginningOfLine => "beginning_of_line",
        EndOfLine => "end_of_line",
    }
}

simple_enum! {
    /// Direction for a new split.
    pub enum SplitDirection {
        Right => "right",
        Down => "down",
        Left => "left",
        Up => "up",
        /// Split along the larger direction.
        Auto => "auto",
    }
}

#[allow(clippy::derivable_impls)]
impl Default for SplitDirection {
    fn default() -> Self {
        Self::Auto
    }
}

/// Direction to move focus to in a split, or a creation-order neighbor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SplitFocusDirection {
    Previous,
    Next,
    Up,
    Left,
    Down,
    Right,
}

impl SplitFocusDirection {
    /// Parse a split focus direction. `top` and `bottom` are accepted as
    /// backwards-compatible spellings for `up` and `down`.
    pub fn parse(input: &str) -> Result<Self, Error> {
        match input {
            "previous" => Ok(Self::Previous),
            "next" => Ok(Self::Next),
            "up" | "top" => Ok(Self::Up),
            "left" => Ok(Self::Left),
            "down" | "bottom" => Ok(Self::Down),
            "right" => Ok(Self::Right),
            _ => Err(Error::InvalidFormat),
        }
    }
}

impl fmt::Display for SplitFocusDirection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Previous => "previous",
            Self::Next => "next",
            Self::Up => "up",
            Self::Left => "left",
            Self::Down => "down",
            Self::Right => "right",
        })
    }
}

simple_enum! {
    /// Direction to resize a split.
    pub enum SplitResizeDirection {
        Up => "up",
        Down => "down",
        Left => "left",
        Right => "right",
    }
}

simple_enum! {
    /// Which window to focus.
    pub enum GotoWindow {
        Previous => "previous",
        Next => "next",
    }
}

simple_enum! {
    /// Direction to move the window across the monitor list.
    pub enum MonitorDirection {
        Previous => "previous",
        Next => "next",
    }
}

/// Resize amount for a split: direction and pixel amount.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SplitResizeParameter(pub SplitResizeDirection, pub u16);

impl SplitResizeParameter {
    /// Parse `direction,amount`.
    pub fn parse(input: &str) -> Result<Self, Error> {
        let mut parts = input.split(',');
        let direction = SplitResizeDirection::parse(parts.next().ok_or(Error::InvalidFormat)?)?;
        let amount = parts
            .next()
            .ok_or(Error::InvalidFormat)?
            .parse::<u16>()
            .map_err(|_| Error::InvalidFormat)?;
        if parts.next().is_some() {
            return Err(Error::InvalidFormat);
        }
        Ok(Self(direction, amount))
    }
}

impl fmt::Display for SplitResizeParameter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{},{}", self.0, self.1)
    }
}

simple_enum! {
    /// Clipboard representation(s) to use when copying.
    pub enum CopyToClipboard {
        Plain => "plain",
        Vt => "vt",
        Html => "html",
        /// Mix multiple distinct content types so the receiver can choose.
        Mixed => "mixed",
    }
}

#[allow(clippy::derivable_impls)]
impl Default for CopyToClipboard {
    fn default() -> Self {
        Self::Mixed
    }
}

simple_enum! {
    /// What to do with a file created by a `write_*_file` action.
    pub enum WriteScreenAction {
        Copy => "copy",
        Paste => "paste",
        Open => "open",
    }
}

simple_enum! {
    /// Format of a file created by a `write_*_file` action.
    pub enum WriteScreenFormat {
        Plain => "plain",
        Vt => "vt",
        Html => "html",
    }
}

/// Payload shared by `write_scrollback_file`, `write_screen_file`, and
/// `write_selection_file`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WriteScreen {
    pub action: WriteScreenAction,
    pub emit: WriteScreenFormat,
}

impl WriteScreen {
    pub const COPY: Self = Self {
        action: WriteScreenAction::Copy,
        emit: WriteScreenFormat::Plain,
    };

    pub const PASTE: Self = Self {
        action: WriteScreenAction::Paste,
        emit: WriteScreenFormat::Plain,
    };

    pub const OPEN: Self = Self {
        action: WriteScreenAction::Open,
        emit: WriteScreenFormat::Plain,
    };

    /// Parse `action` or `action,format`. A missing format means `plain` for
    /// backwards compatibility.
    pub fn parse(input: &str) -> Result<Self, Error> {
        let Some(idx) = input.find(',') else {
            return Ok(Self {
                action: WriteScreenAction::parse(input)?,
                emit: WriteScreenFormat::Plain,
            });
        };

        Ok(Self {
            action: WriteScreenAction::parse(&input[..idx])?,
            emit: WriteScreenFormat::parse(&input[idx + 1..])?,
        })
    }
}

impl fmt::Display for WriteScreen {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{},{}", self.action, self.emit)
    }
}

simple_enum! {
    /// Inspector visibility mode.
    pub enum InspectorMode {
        Toggle => "toggle",
        Show => "show",
        Hide => "hide",
    }
}

simple_enum! {
    /// Which tabs to close.
    pub enum CloseTabMode {
        This => "this",
        Other => "other",
        Right => "right",
    }
}

#[allow(clippy::derivable_impls)]
impl Default for CloseTabMode {
    fn default() -> Self {
        Self::This
    }
}

simple_enum! {
    /// How to open the configuration file.
    pub enum OpenConfig {
        /// Open with the OS default editor.
        OsOpen => "os_open",
        /// Open in a new terminal window using `$EDITOR`/`$VISUAL`.
        NewWindow => "new_window",
    }
}

#[allow(clippy::derivable_impls)]
impl Default for OpenConfig {
    fn default() -> Self {
        Self::OsOpen
    }
}

simple_enum! {
    /// Window theme override.
    pub enum WindowTheme {
        Config => "config",
        System => "system",
        Light => "light",
        Dark => "dark",
    }
}

simple_enum! {
    /// Thread to crash for the `crash` action.
    pub enum CrashThread {
        Main => "main",
        Io => "io",
        Render => "render",
    }
}

/// An `f32` action payload.
///
/// Equality and hashing compare the bit pattern so that [`Eq`] and [`Hash`]
/// remain consistent. This means `-0.0` and `0.0` compare unequal, unlike
/// upstream's `deepEqual`, and NaNs with the same bits compare equal.
#[derive(Debug, Clone, Copy)]
pub struct ActionFloat(pub f32);

impl ActionFloat {
    /// The wrapped value.
    pub const fn get(self) -> f32 {
        self.0
    }
}

impl PartialEq for ActionFloat {
    fn eq(&self, other: &Self) -> bool {
        self.0.to_bits() == other.0.to_bits()
    }
}

impl Eq for ActionFloat {}

impl Hash for ActionFloat {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.to_bits().hash(state);
    }
}

impl From<f32> for ActionFloat {
    fn from(value: f32) -> Self {
        Self(value)
    }
}

impl fmt::Display for ActionFloat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// The set of actions that a keybinding can take.
///
/// This is data-only: see the module documentation for the unavailable
/// action-execution and app-runtime layers.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Action {
    /// Ignore this key combination.
    Ignore,

    /// Unbind a previously bound key binding.
    Unbind,

    /// Send a CSI sequence (without the `ESC [` header).
    Csi(String),

    /// Send an `ESC` sequence.
    Esc(String),

    /// Send the specified text.
    Text(String),

    /// Send cursor-key data based on cursor-key mode.
    CursorKey(CursorKey),

    /// Reset the terminal.
    Reset,

    /// Copy the selected text to the clipboard.
    CopyToClipboard(CopyToClipboard),

    /// Paste from the default clipboard.
    PasteFromClipboard,

    /// Save a clipboard image and paste its local path.
    PasteImagePath,

    /// Paste from the selection clipboard.
    PasteFromSelection,

    /// Copy the URL under the cursor to the clipboard.
    CopyUrlToClipboard,

    /// Copy the terminal title to the clipboard.
    CopyTitleToClipboard,

    /// Increase the font size by the given number of logical pixels.
    IncreaseFontSize(ActionFloat),

    /// Decrease the font size by the given number of logical pixels.
    DecreaseFontSize(ActionFloat),

    /// Reset the font size to the configured size.
    ResetFontSize,

    /// Set the font size to the given number of logical pixels.
    SetFontSize(ActionFloat),

    /// Start (or replace) a search.
    Search(String),

    /// Search for the current selection.
    SearchSelection,

    /// Navigate search results.
    NavigateSearch(NavigateSearch),

    /// Open the search UI without setting terms.
    StartSearch,

    /// End the current search.
    EndSearch,

    /// Clear the screen and scrollback.
    ClearScreen,

    /// Select all text on the screen.
    SelectAll,

    /// Scroll to the top of the screen.
    ScrollToTop,

    /// Scroll to the bottom of the screen.
    ScrollToBottom,

    /// Scroll to the selected text.
    ScrollToSelection,

    /// Scroll to an absolute row (0 is the first row).
    ScrollToRow(usize),

    /// Scroll up by one page.
    ScrollPageUp,

    /// Scroll down by one page.
    ScrollPageDown,

    /// Scroll by a fraction of a page.
    ScrollPageFractional(ActionFloat),

    /// Scroll by a number of lines.
    ScrollPageLines(i16),

    /// Adjust the current selection.
    AdjustSelection(AdjustSelection),

    /// Jump the viewport by the given number of prompts.
    JumpToPrompt(i16),

    /// Write scrollback to a temporary file.
    WriteScrollbackFile(WriteScreen),

    /// Write the screen contents to a temporary file.
    WriteScreenFile(WriteScreen),

    /// Write the selection to a temporary file.
    WriteSelectionFile(WriteScreen),

    /// Open a new window.
    NewWindow,

    /// Open a new tab.
    NewTab,

    /// Go to the previous tab.
    PreviousTab,

    /// Go to the next tab.
    NextTab,

    /// Go to the last tab.
    LastTab,

    /// Go to the most recently accessed tab other than the current one.
    LastAccessedTab,

    /// Go to the tab with the given 1-based index.
    GotoTab(usize),

    /// Move the current tab by a relative offset.
    MoveTab(isize),

    /// Move the current tab to a new window.
    MoveTabToNewWindow,

    /// Toggle the tab overview.
    ToggleTabOverview,

    /// Prompt for a surface title.
    PromptSurfaceTitle,

    /// Prompt for a tab title.
    PromptTabTitle,

    /// Prompt for a window title.
    PromptWindowTitle,

    /// Set the surface title.
    SetSurfaceTitle(String),

    /// Set the tab title.
    SetTabTitle(String),

    /// Set the window title.
    SetWindowTitle(String),

    /// Create a new split.
    NewSplit(SplitDirection),
    NewSplitProfile(SplitDirection, String),

    /// Focus a split.
    GotoSplit(SplitFocusDirection),
    /// Exchange the focused tiled pane with its neighbor.
    SwapSplit(SplitResizeDirection),

    /// Focus a window.
    GotoWindow(GotoWindow),

    /// Toggle split zoom.
    ToggleSplitZoom,

    /// Toggle read-only mode.
    ToggleReadonly,

    /// Resize the current split.
    ResizeSplit(SplitResizeParameter),

    /// Equalize all splits.
    EqualizeSplits,

    /// Toggle whether the focused pane is floating (Teal / Partty).
    ToggleFloat,

    /// Create a new floating pane (Teal / Partty).
    NewFloatingPane,
    NewFloatingPaneProfile(String),
    /// Edit session names on the focused pane's host.
    EditSessions(Option<String>),
    /// Run an action from the user's actions directory in a temporary pane.
    RunAction(String),

    /// Toggle whether a floating pane follows across tabs (Teal / Partty).
    ToggleFloatFollow,

    /// Reset the window to its default size.
    ResetWindowSize,

    /// Control inspector visibility.
    Inspector(InspectorMode),

    /// Show the GTK inspector.
    ShowGtkInspector,

    /// Show the on-screen keyboard.
    ShowOnScreenKeyboard,

    /// Open the configuration file.
    OpenConfig(OpenConfig),

    /// Reload the configuration.
    ReloadConfig,

    /// Set the application window theme.
    SetWindowTheme(WindowTheme),

    /// Close the current surface.
    CloseSurface,

    /// Close tabs according to the mode.
    CloseTab(CloseTabMode),

    /// Close the current window.
    CloseWindow,

    /// Close all windows.
    CloseAllWindows,

    /// Move the window to the previous or next monitor.
    MoveWindowToMonitor(MonitorDirection),

    /// Maximize or restore the current window.
    SetWindowMaximized(bool),

    /// Toggle maximize.
    ToggleMaximize,

    /// Toggle fullscreen.
    ToggleFullscreen,

    /// Toggle window decorations.
    ToggleWindowDecorations,

    /// Toggle float-on-top.
    ToggleWindowFloatOnTop,

    /// Toggle secure input mode.
    ToggleSecureInput,

    /// Toggle mouse reporting.
    ToggleMouseReporting,

    /// Toggle the quick terminal.
    ToggleQuickTerminal,

    /// Show or hide all windows.
    ToggleVisibility,

    /// Toggle background opacity.
    ToggleBackgroundOpacity,

    /// Check for updates.
    CheckForUpdates,

    /// Undo the last undoable action.
    Undo,

    /// Redo the last undone action.
    Redo,

    /// End the active key sequence.
    EndKeySequence,

    /// Activate a named key table.
    ActivateKeyTable(String),

    /// Activate a named key table for one use.
    ActivateKeyTableOnce(String),

    /// Deactivate the current key table.
    DeactivateKeyTable,

    /// Deactivate all key tables.
    DeactivateAllKeyTables,

    /// Quit the application.
    Quit,

    /// Crash in the selected thread.
    Crash(CrashThread),
}

/// The scope in which an action must be executed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Scope {
    App,
    Surface,
}

impl Action {
    /// Parse an action in the format `name` or `name:value`.
    pub fn parse(input: &str) -> Result<Self, Error> {
        let (name, param) = match input.find(':') {
            Some(idx) => (&input[..idx], Some(&input[idx + 1..])),
            None => (input, None),
        };

        if name.is_empty() {
            return Err(Error::InvalidFormat);
        }

        let no_param = |param: Option<&str>| -> Result<(), Error> {
            if param.is_some() {
                Err(Error::InvalidFormat)
            } else {
                Ok(())
            }
        };
        fn required(param: Option<&str>) -> Result<&str, Error> {
            param.ok_or(Error::InvalidFormat)
        }
        let string =
            |param: Option<&str>| -> Result<String, Error> { Ok(required(param)?.to_string()) };
        let float = |param: Option<&str>| -> Result<ActionFloat, Error> {
            required(param)?
                .parse::<f32>()
                .map(ActionFloat)
                .map_err(|_| Error::InvalidFormat)
        };

        match name {
            "ignore" => {
                no_param(param)?;
                Ok(Self::Ignore)
            }
            "unbind" => {
                no_param(param)?;
                Ok(Self::Unbind)
            }
            "csi" => Ok(Self::Csi(string(param)?)),
            "esc" => Ok(Self::Esc(string(param)?)),
            "text" => Ok(Self::Text(string(param)?)),
            // Cursor keys cannot be configured, matching upstream.
            "cursor_key" => Err(Error::InvalidAction),
            "reset" => {
                no_param(param)?;
                Ok(Self::Reset)
            }
            "copy_to_clipboard" => Ok(Self::CopyToClipboard(
                param
                    .map(CopyToClipboard::parse)
                    .transpose()?
                    .unwrap_or_default(),
            )),
            "paste_from_clipboard" => {
                no_param(param)?;
                Ok(Self::PasteFromClipboard)
            }
            "paste_image_path" => {
                no_param(param)?;
                Ok(Self::PasteImagePath)
            }
            "paste_from_selection" => {
                no_param(param)?;
                Ok(Self::PasteFromSelection)
            }
            "copy_url_to_clipboard" => {
                no_param(param)?;
                Ok(Self::CopyUrlToClipboard)
            }
            "copy_title_to_clipboard" => {
                no_param(param)?;
                Ok(Self::CopyTitleToClipboard)
            }
            "increase_font_size" => Ok(Self::IncreaseFontSize(float(param)?)),
            "decrease_font_size" => Ok(Self::DecreaseFontSize(float(param)?)),
            "reset_font_size" => {
                no_param(param)?;
                Ok(Self::ResetFontSize)
            }
            "set_font_size" => Ok(Self::SetFontSize(float(param)?)),
            "search" => Ok(Self::Search(string(param)?)),
            "search_selection" => {
                no_param(param)?;
                Ok(Self::SearchSelection)
            }
            "navigate_search" => Ok(Self::NavigateSearch(NavigateSearch::parse(required(
                param,
            )?)?)),
            "start_search" => {
                no_param(param)?;
                Ok(Self::StartSearch)
            }
            "end_search" => {
                no_param(param)?;
                Ok(Self::EndSearch)
            }
            "clear_screen" => {
                no_param(param)?;
                Ok(Self::ClearScreen)
            }
            "select_all" => {
                no_param(param)?;
                Ok(Self::SelectAll)
            }
            "scroll_to_top" => {
                no_param(param)?;
                Ok(Self::ScrollToTop)
            }
            "scroll_to_bottom" => {
                no_param(param)?;
                Ok(Self::ScrollToBottom)
            }
            "scroll_to_selection" => {
                no_param(param)?;
                Ok(Self::ScrollToSelection)
            }
            "scroll_to_row" => Ok(Self::ScrollToRow(
                required(param)?
                    .parse::<usize>()
                    .map_err(|_| Error::InvalidFormat)?,
            )),
            "scroll_page_up" => {
                no_param(param)?;
                Ok(Self::ScrollPageUp)
            }
            "scroll_page_down" => {
                no_param(param)?;
                Ok(Self::ScrollPageDown)
            }
            "scroll_page_fractional" => Ok(Self::ScrollPageFractional(float(param)?)),
            "scroll_page_lines" => Ok(Self::ScrollPageLines(
                required(param)?
                    .parse::<i16>()
                    .map_err(|_| Error::InvalidFormat)?,
            )),
            "adjust_selection" => Ok(Self::AdjustSelection(AdjustSelection::parse(required(
                param,
            )?)?)),
            "jump_to_prompt" => Ok(Self::JumpToPrompt(
                required(param)?
                    .parse::<i16>()
                    .map_err(|_| Error::InvalidFormat)?,
            )),
            "write_scrollback_file" => Ok(Self::WriteScrollbackFile(WriteScreen::parse(
                required(param)?,
            )?)),
            "write_screen_file" => Ok(Self::WriteScreenFile(WriteScreen::parse(required(param)?)?)),
            "write_selection_file" => Ok(Self::WriteSelectionFile(WriteScreen::parse(required(
                param,
            )?)?)),
            "new_window" => {
                no_param(param)?;
                Ok(Self::NewWindow)
            }
            "new_tab" => {
                no_param(param)?;
                Ok(Self::NewTab)
            }
            "previous_tab" => {
                no_param(param)?;
                Ok(Self::PreviousTab)
            }
            "next_tab" => {
                no_param(param)?;
                Ok(Self::NextTab)
            }
            "last_tab" => {
                no_param(param)?;
                Ok(Self::LastTab)
            }
            "last_accessed_tab" => {
                no_param(param)?;
                Ok(Self::LastAccessedTab)
            }
            "goto_tab" => Ok(Self::GotoTab(
                required(param)?
                    .parse::<usize>()
                    .map_err(|_| Error::InvalidFormat)?,
            )),
            "move_tab" => Ok(Self::MoveTab(
                required(param)?
                    .parse::<isize>()
                    .map_err(|_| Error::InvalidFormat)?,
            )),
            "move_tab_to_new_window" => {
                no_param(param)?;
                Ok(Self::MoveTabToNewWindow)
            }
            "toggle_tab_overview" => {
                no_param(param)?;
                Ok(Self::ToggleTabOverview)
            }
            "prompt_surface_title" => {
                no_param(param)?;
                Ok(Self::PromptSurfaceTitle)
            }
            "prompt_tab_title" => {
                no_param(param)?;
                Ok(Self::PromptTabTitle)
            }
            "prompt_window_title" => {
                no_param(param)?;
                Ok(Self::PromptWindowTitle)
            }
            "set_surface_title" => Ok(Self::SetSurfaceTitle(string(param)?)),
            "set_tab_title" => Ok(Self::SetTabTitle(string(param)?)),
            "set_window_title" => Ok(Self::SetWindowTitle(string(param)?)),
            "new_split" => Ok(Self::NewSplit(
                param
                    .map(SplitDirection::parse)
                    .transpose()?
                    .unwrap_or_default(),
            )),
            "new_split_profile" => {
                let value = required(param)?;
                let (direction, id) = match value.split_once(':') {
                    Some((direction, id)) => (SplitDirection::parse(direction)?, id),
                    None => (SplitDirection::default(), value),
                };
                Ok(Self::NewSplitProfile(direction, string(Some(id))?))
            }
            "goto_split" => Ok(Self::GotoSplit(SplitFocusDirection::parse(required(
                param,
            )?)?)),
            "goto_window" => Ok(Self::GotoWindow(GotoWindow::parse(required(param)?)?)),
            "swap_split" => Ok(Self::SwapSplit(SplitResizeDirection::parse(required(
                param,
            )?)?)),
            "toggle_split_zoom" => {
                no_param(param)?;
                Ok(Self::ToggleSplitZoom)
            }
            "toggle_readonly" => {
                no_param(param)?;
                Ok(Self::ToggleReadonly)
            }
            "resize_split" => Ok(Self::ResizeSplit(SplitResizeParameter::parse(required(
                param,
            )?)?)),
            "equalize_splits" => {
                no_param(param)?;
                Ok(Self::EqualizeSplits)
            }
            "toggle_float" => {
                no_param(param)?;
                Ok(Self::ToggleFloat)
            }
            "new_floating_pane" => {
                no_param(param)?;
                Ok(Self::NewFloatingPane)
            }
            "new_floating_pane_profile" => Ok(Self::NewFloatingPaneProfile(string(param)?)),
            "edit_sessions" => {
                if let Some(host) = param {
                    crate::remote::ssh::validate(host).map_err(|_| Error::InvalidFormat)?;
                }
                Ok(Self::EditSessions(param.map(str::to_owned)))
            }
            "run_action" => {
                let name = required(param)?;
                if !crate::user_actions::valid_name(name) {
                    return Err(Error::InvalidFormat);
                }
                Ok(Self::RunAction(name.to_owned()))
            }
            "toggle_float_follow" => {
                no_param(param)?;
                Ok(Self::ToggleFloatFollow)
            }
            "reset_window_size" => {
                no_param(param)?;
                Ok(Self::ResetWindowSize)
            }
            "inspector" => Ok(Self::Inspector(InspectorMode::parse(required(param)?)?)),
            "show_gtk_inspector" => {
                no_param(param)?;
                Ok(Self::ShowGtkInspector)
            }
            "show_on_screen_keyboard" => {
                no_param(param)?;
                Ok(Self::ShowOnScreenKeyboard)
            }
            "open_config" => Ok(Self::OpenConfig(
                param
                    .map(OpenConfig::parse)
                    .transpose()?
                    .unwrap_or_default(),
            )),
            "reload_config" => {
                no_param(param)?;
                Ok(Self::ReloadConfig)
            }
            "set_window_theme" => Ok(Self::SetWindowTheme(WindowTheme::parse(required(param)?)?)),
            "close_surface" => {
                no_param(param)?;
                Ok(Self::CloseSurface)
            }
            "close_tab" => Ok(Self::CloseTab(
                param
                    .map(CloseTabMode::parse)
                    .transpose()?
                    .unwrap_or_default(),
            )),
            "close_window" => {
                no_param(param)?;
                Ok(Self::CloseWindow)
            }
            "close_all_windows" => {
                no_param(param)?;
                Ok(Self::CloseAllWindows)
            }
            "window_move_next_monitor" => {
                no_param(param)?;
                Ok(Self::MoveWindowToMonitor(MonitorDirection::Next))
            }
            "window_move_prev_monitor" => {
                no_param(param)?;
                Ok(Self::MoveWindowToMonitor(MonitorDirection::Previous))
            }
            "window_maximize" => {
                no_param(param)?;
                Ok(Self::SetWindowMaximized(true))
            }
            "window_restore" => {
                no_param(param)?;
                Ok(Self::SetWindowMaximized(false))
            }
            "toggle_maximize" => {
                no_param(param)?;
                Ok(Self::ToggleMaximize)
            }
            "toggle_fullscreen" => {
                no_param(param)?;
                Ok(Self::ToggleFullscreen)
            }
            "toggle_window_decorations" => {
                no_param(param)?;
                Ok(Self::ToggleWindowDecorations)
            }
            "toggle_window_float_on_top" => {
                no_param(param)?;
                Ok(Self::ToggleWindowFloatOnTop)
            }
            "toggle_secure_input" => {
                no_param(param)?;
                Ok(Self::ToggleSecureInput)
            }
            "toggle_mouse_reporting" => {
                no_param(param)?;
                Ok(Self::ToggleMouseReporting)
            }
            "toggle_quick_terminal" => {
                no_param(param)?;
                Ok(Self::ToggleQuickTerminal)
            }
            "toggle_visibility" => {
                no_param(param)?;
                Ok(Self::ToggleVisibility)
            }
            "toggle_background_opacity" => {
                no_param(param)?;
                Ok(Self::ToggleBackgroundOpacity)
            }
            "check_for_updates" => {
                no_param(param)?;
                Ok(Self::CheckForUpdates)
            }
            "undo" => {
                no_param(param)?;
                Ok(Self::Undo)
            }
            "redo" => {
                no_param(param)?;
                Ok(Self::Redo)
            }
            "end_key_sequence" => {
                no_param(param)?;
                Ok(Self::EndKeySequence)
            }
            "activate_key_table" => Ok(Self::ActivateKeyTable(string(param)?)),
            "activate_key_table_once" => Ok(Self::ActivateKeyTableOnce(string(param)?)),
            "deactivate_key_table" => {
                no_param(param)?;
                Ok(Self::DeactivateKeyTable)
            }
            "deactivate_all_key_tables" => {
                no_param(param)?;
                Ok(Self::DeactivateAllKeyTables)
            }
            "quit" => {
                no_param(param)?;
                Ok(Self::Quit)
            }
            "crash" => Ok(Self::Crash(CrashThread::parse(required(param)?)?)),
            _ => Err(Error::InvalidAction),
        }
    }

    /// The scope in which this action must be executed.
    pub const fn scope(&self) -> Scope {
        match self {
            // Doesn't really matter, so use app.
            Self::Ignore | Self::Unbind => Scope::App,

            // Obviously app actions.
            Self::OpenConfig(_)
            | Self::ReloadConfig
            | Self::SetWindowTheme(_)
            | Self::CloseAllWindows
            | Self::Quit
            | Self::ToggleQuickTerminal
            | Self::ToggleVisibility
            | Self::CheckForUpdates
            | Self::ShowGtkInspector => Scope::App,

            // App actions that can be special-cased in a surface context.
            Self::NewWindow | Self::Undo | Self::Redo => Scope::App,

            // Obviously surface actions.
            Self::Csi(_)
            | Self::Esc(_)
            | Self::Text(_)
            | Self::CursorKey(_)
            | Self::Search(_)
            | Self::NavigateSearch(_)
            | Self::SearchSelection
            | Self::StartSearch
            | Self::EndSearch
            | Self::Reset
            | Self::CopyToClipboard(_)
            | Self::CopyUrlToClipboard
            | Self::CopyTitleToClipboard
            | Self::PasteFromClipboard
            | Self::PasteImagePath
            | Self::PasteFromSelection
            | Self::IncreaseFontSize(_)
            | Self::DecreaseFontSize(_)
            | Self::ResetFontSize
            | Self::SetFontSize(_)
            | Self::PromptSurfaceTitle
            | Self::PromptTabTitle
            | Self::PromptWindowTitle
            | Self::SetSurfaceTitle(_)
            | Self::SetTabTitle(_)
            | Self::SetWindowTitle(_)
            | Self::ClearScreen
            | Self::SelectAll
            | Self::ScrollToTop
            | Self::ScrollToBottom
            | Self::ScrollToSelection
            | Self::ScrollToRow(_)
            | Self::ScrollPageUp
            | Self::ScrollPageDown
            | Self::ScrollPageFractional(_)
            | Self::ScrollPageLines(_)
            | Self::AdjustSelection(_)
            | Self::JumpToPrompt(_)
            | Self::WriteScrollbackFile(_)
            | Self::WriteScreenFile(_)
            | Self::WriteSelectionFile(_)
            | Self::CloseSurface
            | Self::CloseTab(_)
            | Self::CloseWindow
            | Self::MoveWindowToMonitor(_)
            | Self::SetWindowMaximized(_)
            | Self::ToggleMaximize
            | Self::ToggleFullscreen
            | Self::ToggleWindowDecorations
            | Self::ToggleWindowFloatOnTop
            | Self::ToggleSecureInput
            | Self::ToggleMouseReporting
            | Self::ToggleBackgroundOpacity
            | Self::ShowOnScreenKeyboard
            | Self::ResetWindowSize
            | Self::ActivateKeyTable(_)
            | Self::ActivateKeyTableOnce(_)
            | Self::DeactivateKeyTable
            | Self::DeactivateAllKeyTables
            | Self::EndKeySequence
            | Self::Crash(_) => Scope::Surface,

            // These are surface actions because they are relevant to the
            // surface they come from (for example, `new_window` needs a
            // source surface for inheritance).
            Self::NewTab
            | Self::PreviousTab
            | Self::NextTab
            | Self::LastTab
            | Self::LastAccessedTab
            | Self::GotoTab(_)
            | Self::MoveTab(_)
            | Self::MoveTabToNewWindow
            | Self::ToggleTabOverview
            | Self::NewSplit(_)
            | Self::NewSplitProfile(..)
            | Self::GotoSplit(_)
            | Self::SwapSplit(_)
            | Self::GotoWindow(_)
            | Self::ToggleSplitZoom
            | Self::ToggleReadonly
            | Self::ResizeSplit(_)
            | Self::EqualizeSplits
            | Self::ToggleFloat
            | Self::NewFloatingPane
            | Self::NewFloatingPaneProfile(_)
            | Self::RunAction(_)
            | Self::EditSessions(_)
            | Self::ToggleFloatFollow
            | Self::Inspector(_) => Scope::Surface,
        }
    }
}

impl Action {
    /// The configuration name of this action.
    pub const fn name(&self) -> &'static str {
        match self {
            Self::Ignore => "ignore",
            Self::Unbind => "unbind",
            Self::Csi(_) => "csi",
            Self::Esc(_) => "esc",
            Self::Text(_) => "text",
            Self::CursorKey(_) => "cursor_key",
            Self::Reset => "reset",
            Self::CopyToClipboard(_) => "copy_to_clipboard",
            Self::PasteFromClipboard => "paste_from_clipboard",
            Self::PasteImagePath => "paste_image_path",
            Self::PasteFromSelection => "paste_from_selection",
            Self::CopyUrlToClipboard => "copy_url_to_clipboard",
            Self::CopyTitleToClipboard => "copy_title_to_clipboard",
            Self::IncreaseFontSize(_) => "increase_font_size",
            Self::DecreaseFontSize(_) => "decrease_font_size",
            Self::ResetFontSize => "reset_font_size",
            Self::SetFontSize(_) => "set_font_size",
            Self::Search(_) => "search",
            Self::SearchSelection => "search_selection",
            Self::NavigateSearch(_) => "navigate_search",
            Self::StartSearch => "start_search",
            Self::EndSearch => "end_search",
            Self::ClearScreen => "clear_screen",
            Self::SelectAll => "select_all",
            Self::ScrollToTop => "scroll_to_top",
            Self::ScrollToBottom => "scroll_to_bottom",
            Self::ScrollToSelection => "scroll_to_selection",
            Self::ScrollToRow(_) => "scroll_to_row",
            Self::ScrollPageUp => "scroll_page_up",
            Self::ScrollPageDown => "scroll_page_down",
            Self::ScrollPageFractional(_) => "scroll_page_fractional",
            Self::ScrollPageLines(_) => "scroll_page_lines",
            Self::AdjustSelection(_) => "adjust_selection",
            Self::JumpToPrompt(_) => "jump_to_prompt",
            Self::WriteScrollbackFile(_) => "write_scrollback_file",
            Self::WriteScreenFile(_) => "write_screen_file",
            Self::WriteSelectionFile(_) => "write_selection_file",
            Self::NewWindow => "new_window",
            Self::NewTab => "new_tab",
            Self::PreviousTab => "previous_tab",
            Self::NextTab => "next_tab",
            Self::LastTab => "last_tab",
            Self::LastAccessedTab => "last_accessed_tab",
            Self::GotoTab(_) => "goto_tab",
            Self::MoveTab(_) => "move_tab",
            Self::MoveTabToNewWindow => "move_tab_to_new_window",
            Self::ToggleTabOverview => "toggle_tab_overview",
            Self::PromptSurfaceTitle => "prompt_surface_title",
            Self::PromptTabTitle => "prompt_tab_title",
            Self::PromptWindowTitle => "prompt_window_title",
            Self::SetSurfaceTitle(_) => "set_surface_title",
            Self::SetTabTitle(_) => "set_tab_title",
            Self::SetWindowTitle(_) => "set_window_title",
            Self::NewSplit(_) => "new_split",
            Self::NewSplitProfile(..) => "new_split_profile",
            Self::GotoSplit(_) => "goto_split",
            Self::SwapSplit(_) => "swap_split",
            Self::GotoWindow(_) => "goto_window",
            Self::ToggleSplitZoom => "toggle_split_zoom",
            Self::ToggleReadonly => "toggle_readonly",
            Self::ResizeSplit(_) => "resize_split",
            Self::EqualizeSplits => "equalize_splits",
            Self::ToggleFloat => "toggle_float",
            Self::NewFloatingPane => "new_floating_pane",
            Self::NewFloatingPaneProfile(_) => "new_floating_pane_profile",
            Self::RunAction(_) => "run_action",
            Self::EditSessions(_) => "edit_sessions",
            Self::ToggleFloatFollow => "toggle_float_follow",
            Self::ResetWindowSize => "reset_window_size",
            Self::Inspector(_) => "inspector",
            Self::ShowGtkInspector => "show_gtk_inspector",
            Self::ShowOnScreenKeyboard => "show_on_screen_keyboard",
            Self::OpenConfig(_) => "open_config",
            Self::ReloadConfig => "reload_config",
            Self::SetWindowTheme(_) => "set_window_theme",
            Self::CloseSurface => "close_surface",
            Self::CloseTab(_) => "close_tab",
            Self::CloseWindow => "close_window",
            Self::CloseAllWindows => "close_all_windows",
            Self::MoveWindowToMonitor(MonitorDirection::Next) => "window_move_next_monitor",
            Self::MoveWindowToMonitor(MonitorDirection::Previous) => "window_move_prev_monitor",
            Self::SetWindowMaximized(true) => "window_maximize",
            Self::SetWindowMaximized(false) => "window_restore",
            Self::ToggleMaximize => "toggle_maximize",
            Self::ToggleFullscreen => "toggle_fullscreen",
            Self::ToggleWindowDecorations => "toggle_window_decorations",
            Self::ToggleWindowFloatOnTop => "toggle_window_float_on_top",
            Self::ToggleSecureInput => "toggle_secure_input",
            Self::ToggleMouseReporting => "toggle_mouse_reporting",
            Self::ToggleQuickTerminal => "toggle_quick_terminal",
            Self::ToggleVisibility => "toggle_visibility",
            Self::ToggleBackgroundOpacity => "toggle_background_opacity",
            Self::CheckForUpdates => "check_for_updates",
            Self::Undo => "undo",
            Self::Redo => "redo",
            Self::EndKeySequence => "end_key_sequence",
            Self::ActivateKeyTable(_) => "activate_key_table",
            Self::ActivateKeyTableOnce(_) => "activate_key_table_once",
            Self::DeactivateKeyTable => "deactivate_key_table",
            Self::DeactivateAllKeyTables => "deactivate_all_key_tables",
            Self::Quit => "quit",
            Self::Crash(_) => "crash",
        }
    }
}

impl fmt::Display for Action {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())?;
        match self {
            Self::Ignore
            | Self::Unbind
            | Self::Reset
            | Self::PasteFromClipboard
            | Self::PasteImagePath
            | Self::PasteFromSelection
            | Self::CopyUrlToClipboard
            | Self::CopyTitleToClipboard
            | Self::ResetFontSize
            | Self::SearchSelection
            | Self::StartSearch
            | Self::EndSearch
            | Self::ClearScreen
            | Self::SelectAll
            | Self::ScrollToTop
            | Self::ScrollToBottom
            | Self::ScrollToSelection
            | Self::ScrollPageUp
            | Self::ScrollPageDown
            | Self::NewWindow
            | Self::NewTab
            | Self::PreviousTab
            | Self::NextTab
            | Self::LastTab
            | Self::LastAccessedTab
            | Self::MoveTabToNewWindow
            | Self::ToggleTabOverview
            | Self::PromptSurfaceTitle
            | Self::PromptTabTitle
            | Self::PromptWindowTitle
            | Self::ToggleSplitZoom
            | Self::ToggleReadonly
            | Self::EqualizeSplits
            | Self::ToggleFloat
            | Self::NewFloatingPane
            | Self::EditSessions(None)
            | Self::ToggleFloatFollow
            | Self::ResetWindowSize
            | Self::ShowGtkInspector
            | Self::ShowOnScreenKeyboard
            | Self::ReloadConfig
            | Self::CloseSurface
            | Self::CloseWindow
            | Self::CloseAllWindows
            | Self::MoveWindowToMonitor(_)
            | Self::SetWindowMaximized(_)
            | Self::ToggleMaximize
            | Self::ToggleFullscreen
            | Self::ToggleWindowDecorations
            | Self::ToggleWindowFloatOnTop
            | Self::ToggleSecureInput
            | Self::ToggleMouseReporting
            | Self::ToggleQuickTerminal
            | Self::ToggleVisibility
            | Self::ToggleBackgroundOpacity
            | Self::CheckForUpdates
            | Self::Undo
            | Self::Redo
            | Self::EndKeySequence
            | Self::DeactivateKeyTable
            | Self::DeactivateAllKeyTables
            | Self::Quit => Ok(()),

            Self::Csi(v)
            | Self::Esc(v)
            | Self::Text(v)
            | Self::Search(v)
            | Self::SetSurfaceTitle(v)
            | Self::SetTabTitle(v)
            | Self::SetWindowTitle(v)
            | Self::ActivateKeyTable(v)
            | Self::ActivateKeyTableOnce(v) => write!(f, ":{v}"),

            Self::IncreaseFontSize(v)
            | Self::DecreaseFontSize(v)
            | Self::SetFontSize(v)
            | Self::ScrollPageFractional(v) => write!(f, ":{v}"),

            Self::ScrollToRow(v) | Self::GotoTab(v) => write!(f, ":{v}"),
            Self::ScrollPageLines(v) | Self::JumpToPrompt(v) => write!(f, ":{v}"),
            Self::MoveTab(v) => write!(f, ":{v}"),
            Self::RunAction(name) | Self::EditSessions(Some(name)) => write!(f, ":{name}"),

            Self::CopyToClipboard(v) => write!(f, ":{v}"),
            Self::NavigateSearch(v) => write!(f, ":{v}"),
            Self::AdjustSelection(v) => write!(f, ":{v}"),
            Self::WriteScrollbackFile(v)
            | Self::WriteScreenFile(v)
            | Self::WriteSelectionFile(v) => write!(f, ":{v}"),
            Self::NewSplit(v) => write!(f, ":{v}"),
            Self::NewSplitProfile(direction, id) => write!(f, ":{direction}:{id}"),
            Self::NewFloatingPaneProfile(id) => write!(f, ":{id}"),
            Self::GotoSplit(v) => write!(f, ":{v}"),
            Self::SwapSplit(v) => write!(f, ":{v}"),
            Self::GotoWindow(v) => write!(f, ":{v}"),
            Self::ResizeSplit(v) => write!(f, ":{v}"),
            Self::Inspector(v) => write!(f, ":{v}"),
            Self::OpenConfig(v) => write!(f, ":{v}"),
            Self::SetWindowTheme(v) => write!(f, ":{v}"),
            Self::CloseTab(v) => write!(f, ":{v}"),
            Self::Crash(v) => write!(f, ":{v}"),
            Self::CursorKey(v) => write!(f, ":{v}"),
        }
    }
}

/// The key portion of a trigger.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerKey {
    /// A layout-independent physical key.
    Physical(Key),

    /// A Unicode codepoint produced by the key.
    Unicode(u32),

    /// Matches any otherwise-unbound key press.
    CatchAll,
}

/// The key state that can trigger an action.
#[derive(Debug, Clone, Copy)]
pub struct Trigger {
    pub key: TriggerKey,
    pub mods: Mods,
}

impl Default for Trigger {
    fn default() -> Self {
        Self {
            key: TriggerKey::Physical(Key::Unidentified),
            mods: Mods::default(),
        }
    }
}

/// The values that were accepted by Ghostty 1.1.x and earlier.
///
/// Ghostty 1.2+ moved to W3C key codes; these remain for configuration
/// backwards compatibility.
pub const BACKWARDS_COMPATIBLE_KEYS: &[(&str, TriggerKey)] = &[
    ("zero", TriggerKey::Unicode('0' as u32)),
    ("one", TriggerKey::Unicode('1' as u32)),
    ("two", TriggerKey::Unicode('2' as u32)),
    ("three", TriggerKey::Unicode('3' as u32)),
    ("four", TriggerKey::Unicode('4' as u32)),
    ("five", TriggerKey::Unicode('5' as u32)),
    ("six", TriggerKey::Unicode('6' as u32)),
    ("seven", TriggerKey::Unicode('7' as u32)),
    ("eight", TriggerKey::Unicode('8' as u32)),
    ("nine", TriggerKey::Unicode('9' as u32)),
    ("plus", TriggerKey::Unicode('+' as u32)),
    ("apostrophe", TriggerKey::Unicode('\'' as u32)),
    ("grave_accent", TriggerKey::Physical(Key::Backquote)),
    ("left_bracket", TriggerKey::Physical(Key::BracketLeft)),
    ("right_bracket", TriggerKey::Physical(Key::BracketRight)),
    ("up", TriggerKey::Physical(Key::ArrowUp)),
    ("down", TriggerKey::Physical(Key::ArrowDown)),
    ("left", TriggerKey::Physical(Key::ArrowLeft)),
    ("right", TriggerKey::Physical(Key::ArrowRight)),
    ("kp_0", TriggerKey::Physical(Key::Numpad0)),
    ("kp_1", TriggerKey::Physical(Key::Numpad1)),
    ("kp_2", TriggerKey::Physical(Key::Numpad2)),
    ("kp_3", TriggerKey::Physical(Key::Numpad3)),
    ("kp_4", TriggerKey::Physical(Key::Numpad4)),
    ("kp_5", TriggerKey::Physical(Key::Numpad5)),
    ("kp_6", TriggerKey::Physical(Key::Numpad6)),
    ("kp_7", TriggerKey::Physical(Key::Numpad7)),
    ("kp_8", TriggerKey::Physical(Key::Numpad8)),
    ("kp_9", TriggerKey::Physical(Key::Numpad9)),
    ("kp_add", TriggerKey::Physical(Key::NumpadAdd)),
    ("kp_subtract", TriggerKey::Physical(Key::NumpadSubtract)),
    ("kp_multiply", TriggerKey::Physical(Key::NumpadMultiply)),
    ("kp_divide", TriggerKey::Physical(Key::NumpadDivide)),
    ("kp_decimal", TriggerKey::Physical(Key::NumpadDecimal)),
    ("kp_enter", TriggerKey::Physical(Key::NumpadEnter)),
    ("kp_equal", TriggerKey::Physical(Key::NumpadEqual)),
    ("kp_separator", TriggerKey::Physical(Key::NumpadSeparator)),
    ("kp_left", TriggerKey::Physical(Key::NumpadLeft)),
    ("kp_right", TriggerKey::Physical(Key::NumpadRight)),
    ("kp_up", TriggerKey::Physical(Key::NumpadUp)),
    ("kp_down", TriggerKey::Physical(Key::NumpadDown)),
    ("kp_page_up", TriggerKey::Physical(Key::NumpadPageUp)),
    ("kp_page_down", TriggerKey::Physical(Key::NumpadPageDown)),
    ("kp_home", TriggerKey::Physical(Key::NumpadHome)),
    ("kp_end", TriggerKey::Physical(Key::NumpadEnd)),
    ("kp_insert", TriggerKey::Physical(Key::NumpadInsert)),
    ("kp_delete", TriggerKey::Physical(Key::NumpadDelete)),
    ("kp_begin", TriggerKey::Physical(Key::NumpadBegin)),
    ("left_shift", TriggerKey::Physical(Key::ShiftLeft)),
    ("right_shift", TriggerKey::Physical(Key::ShiftRight)),
    ("left_control", TriggerKey::Physical(Key::ControlLeft)),
    ("right_control", TriggerKey::Physical(Key::ControlRight)),
    ("left_alt", TriggerKey::Physical(Key::AltLeft)),
    ("right_alt", TriggerKey::Physical(Key::AltRight)),
    ("left_super", TriggerKey::Physical(Key::MetaLeft)),
    ("right_super", TriggerKey::Physical(Key::MetaRight)),
    // Physical variants. This is glue for backwards compatibility.
    ("physical:zero", TriggerKey::Physical(Key::Digit0)),
    ("physical:one", TriggerKey::Physical(Key::Digit1)),
    ("physical:two", TriggerKey::Physical(Key::Digit2)),
    ("physical:three", TriggerKey::Physical(Key::Digit3)),
    ("physical:four", TriggerKey::Physical(Key::Digit4)),
    ("physical:five", TriggerKey::Physical(Key::Digit5)),
    ("physical:six", TriggerKey::Physical(Key::Digit6)),
    ("physical:seven", TriggerKey::Physical(Key::Digit7)),
    ("physical:eight", TriggerKey::Physical(Key::Digit8)),
    ("physical:nine", TriggerKey::Physical(Key::Digit9)),
    ("physical:apostrophe", TriggerKey::Physical(Key::Quote)),
    (
        "physical:grave_accent",
        TriggerKey::Physical(Key::Backquote),
    ),
    (
        "physical:left_bracket",
        TriggerKey::Physical(Key::BracketLeft),
    ),
    (
        "physical:right_bracket",
        TriggerKey::Physical(Key::BracketRight),
    ),
    ("physical:up", TriggerKey::Physical(Key::ArrowUp)),
    ("physical:down", TriggerKey::Physical(Key::ArrowDown)),
    ("physical:left", TriggerKey::Physical(Key::ArrowLeft)),
    ("physical:right", TriggerKey::Physical(Key::ArrowRight)),
    ("physical:kp_0", TriggerKey::Physical(Key::Numpad0)),
    ("physical:kp_1", TriggerKey::Physical(Key::Numpad1)),
    ("physical:kp_2", TriggerKey::Physical(Key::Numpad2)),
    ("physical:kp_3", TriggerKey::Physical(Key::Numpad3)),
    ("physical:kp_4", TriggerKey::Physical(Key::Numpad4)),
    ("physical:kp_5", TriggerKey::Physical(Key::Numpad5)),
    ("physical:kp_6", TriggerKey::Physical(Key::Numpad6)),
    ("physical:kp_7", TriggerKey::Physical(Key::Numpad7)),
    ("physical:kp_8", TriggerKey::Physical(Key::Numpad8)),
    ("physical:kp_9", TriggerKey::Physical(Key::Numpad9)),
    ("physical:kp_add", TriggerKey::Physical(Key::NumpadAdd)),
    (
        "physical:kp_subtract",
        TriggerKey::Physical(Key::NumpadSubtract),
    ),
    (
        "physical:kp_multiply",
        TriggerKey::Physical(Key::NumpadMultiply),
    ),
    (
        "physical:kp_divide",
        TriggerKey::Physical(Key::NumpadDivide),
    ),
    (
        "physical:kp_decimal",
        TriggerKey::Physical(Key::NumpadDecimal),
    ),
    ("physical:kp_enter", TriggerKey::Physical(Key::NumpadEnter)),
    ("physical:kp_equal", TriggerKey::Physical(Key::NumpadEqual)),
    (
        "physical:kp_separator",
        TriggerKey::Physical(Key::NumpadSeparator),
    ),
    ("physical:kp_left", TriggerKey::Physical(Key::NumpadLeft)),
    ("physical:kp_right", TriggerKey::Physical(Key::NumpadRight)),
    ("physical:kp_up", TriggerKey::Physical(Key::NumpadUp)),
    ("physical:kp_down", TriggerKey::Physical(Key::NumpadDown)),
    (
        "physical:kp_page_up",
        TriggerKey::Physical(Key::NumpadPageUp),
    ),
    (
        "physical:kp_page_down",
        TriggerKey::Physical(Key::NumpadPageDown),
    ),
    ("physical:kp_home", TriggerKey::Physical(Key::NumpadHome)),
    ("physical:kp_end", TriggerKey::Physical(Key::NumpadEnd)),
    (
        "physical:kp_insert",
        TriggerKey::Physical(Key::NumpadInsert),
    ),
    (
        "physical:kp_delete",
        TriggerKey::Physical(Key::NumpadDelete),
    ),
    ("physical:kp_begin", TriggerKey::Physical(Key::NumpadBegin)),
    ("physical:left_shift", TriggerKey::Physical(Key::ShiftLeft)),
    (
        "physical:right_shift",
        TriggerKey::Physical(Key::ShiftRight),
    ),
    (
        "physical:left_control",
        TriggerKey::Physical(Key::ControlLeft),
    ),
    (
        "physical:right_control",
        TriggerKey::Physical(Key::ControlRight),
    ),
    ("physical:left_alt", TriggerKey::Physical(Key::AltLeft)),
    ("physical:right_alt", TriggerKey::Physical(Key::AltRight)),
    ("physical:left_super", TriggerKey::Physical(Key::MetaLeft)),
    ("physical:right_super", TriggerKey::Physical(Key::MetaRight)),
];

impl TriggerKey {
    fn from_backwards_compatible(name: &str) -> Option<Self> {
        BACKWARDS_COMPATIBLE_KEYS
            .iter()
            .find(|(key, _)| *key == name)
            .map(|(_, value)| *value)
    }
}

impl Trigger {
    /// Parse a single trigger. The input must be only the trigger (for
    /// example `ctrl+a`), not a sequence and not an action.
    pub fn parse(input: &str) -> Result<Self, Error> {
        if input.is_empty() {
            return Err(Error::InvalidFormat);
        }

        let mut result = Self::default();
        let mut rem = input;

        'outer: while !rem.is_empty() {
            let idx = rem.find('+').unwrap_or(rem.len());
            let part = &rem[..idx];
            rem = if idx >= rem.len() {
                ""
            } else {
                &rem[idx + 1..]
            };

            // Check if this part is a modifier.
            if let Some(slot) = modifier_slot(&mut result.mods, part) {
                if *slot {
                    return Err(Error::InvalidFormat);
                }
                *slot = true;
                continue;
            }

            // Check modifier aliases.
            if let Some((_, modifier)) = ALIASES.iter().find(|(alias, _)| *alias == part) {
                let slot = match modifier {
                    Mod::Shift => &mut result.mods.shift,
                    Mod::Ctrl => &mut result.mods.ctrl,
                    Mod::Alt => &mut result.mods.alt,
                    Mod::Super => &mut result.mods.super_key,
                };
                if *slot {
                    return Err(Error::InvalidFormat);
                }
                *slot = true;
                continue;
            }

            // Everything after this point is a key, and only one key is
            // allowed.
            if !result.is_key_unset() {
                return Err(Error::InvalidFormat);
            }

            // An empty part means a literal '+'.
            if part.is_empty() {
                result.key = TriggerKey::Unicode('+' as u32);
                continue 'outer;
            }

            // Physical key names, including W3C names (KeyA, ArrowUp, ...)
            // and upstream snake-case tag names (key_a, arrow_up, ...).
            if let Some(key) = Key::from_w3c(part) {
                result.key = TriggerKey::Physical(key);
                continue 'outer;
            }

            // A single Unicode codepoint is a Unicode trigger.
            if let Some(cp) = single_codepoint(part) {
                result.key = TriggerKey::Unicode(cp);
                continue 'outer;
            }

            // Catch-all is checked near the end because it is unlikely.
            if part == "catch_all" {
                result.key = TriggerKey::CatchAll;
                continue 'outer;
            }

            // Backwards-compatible Ghostty 1.1.x names come last.
            if let Some(key) = TriggerKey::from_backwards_compatible(part) {
                result.key = key;
                continue 'outer;
            }

            return Err(Error::InvalidFormat);
        }

        Ok(result)
    }

    /// True if this trigger has no key set.
    pub const fn is_key_unset(&self) -> bool {
        matches!(self.key, TriggerKey::Physical(Key::Unidentified))
    }

    /// Exact equality, including all modifier bits.
    pub fn equal(&self, other: &Self) -> bool {
        self.mods == other.mods && self.key == other.key
    }

    /// Equality using folded Unicode codepoints. This is the equality used by
    /// [`Set`].
    pub fn folded_equal(&self, other: &Self) -> bool {
        if self.mods != other.mods {
            return false;
        }

        match (self.key, other.key) {
            (TriggerKey::Physical(a), TriggerKey::Physical(b)) => a == b,
            (TriggerKey::Unicode(a), TriggerKey::Unicode(b)) => {
                folded_codepoint(a) == folded_codepoint(b)
            }
            (TriggerKey::CatchAll, TriggerKey::CatchAll) => true,
            _ => false,
        }
    }
}

impl PartialEq for Trigger {
    fn eq(&self, other: &Self) -> bool {
        self.folded_equal(other)
    }
}

impl Eq for Trigger {}

impl Hash for Trigger {
    fn hash<H: Hasher>(&self, state: &mut H) {
        match self.key {
            TriggerKey::Physical(key) => {
                0u8.hash(state);
                (key as i32).hash(state);
            }
            TriggerKey::Unicode(cp) => {
                1u8.hash(state);
                folded_codepoint(cp).hash(state);
            }
            TriggerKey::CatchAll => {
                2u8.hash(state);
            }
        }

        // Upstream hashes only the binding-relevant modifiers.
        self.mods.binding().int().hash(state);
    }
}

impl fmt::Display for Trigger {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.mods.super_key {
            f.write_str("super+")?;
        }
        if self.mods.ctrl {
            f.write_str("ctrl+")?;
        }
        if self.mods.alt {
            f.write_str("alt+")?;
        }
        if self.mods.shift {
            f.write_str("shift+")?;
        }

        match self.key {
            TriggerKey::Physical(key) => f.write_str(key.w3c()),
            TriggerKey::Unicode(cp) => match char::from_u32(cp) {
                Some(ch) => write!(f, "{ch}"),
                None => write!(f, "U+{cp:X}"),
            },
            TriggerKey::CatchAll => f.write_str("catch_all"),
        }
    }
}

/// US-QWERTY codepoint for a physical letter or digit key.
///
/// Used when the platform does not report an unshifted codepoint, so bindings
/// written as `ctrl+shift+o` (unicode) still match a `KeyO` press.
const fn unicode_from_physical_key(key: Key) -> Option<u32> {
    let cp = match key {
        Key::KeyA => 'a',
        Key::KeyB => 'b',
        Key::KeyC => 'c',
        Key::KeyD => 'd',
        Key::KeyE => 'e',
        Key::KeyF => 'f',
        Key::KeyG => 'g',
        Key::KeyH => 'h',
        Key::KeyI => 'i',
        Key::KeyJ => 'j',
        Key::KeyK => 'k',
        Key::KeyL => 'l',
        Key::KeyM => 'm',
        Key::KeyN => 'n',
        Key::KeyO => 'o',
        Key::KeyP => 'p',
        Key::KeyQ => 'q',
        Key::KeyR => 'r',
        Key::KeyS => 's',
        Key::KeyT => 't',
        Key::KeyU => 'u',
        Key::KeyV => 'v',
        Key::KeyW => 'w',
        Key::KeyX => 'x',
        Key::KeyY => 'y',
        Key::KeyZ => 'z',
        Key::Digit0 => '0',
        Key::Digit1 => '1',
        Key::Digit2 => '2',
        Key::Digit3 => '3',
        Key::Digit4 => '4',
        Key::Digit5 => '5',
        Key::Digit6 => '6',
        Key::Digit7 => '7',
        Key::Digit8 => '8',
        Key::Digit9 => '9',
        _ => return None,
    };
    Some(cp as u32)
}

/// The codepoint(s) used for folded comparisons.
///
/// Case folding can produce more than one codepoint, but upstream falls back
/// to the original codepoint in that case, so one slot is sufficient here.
fn folded_codepoint(cp: u32) -> [u32; 1] {
    let Some(ch) = char::from_u32(cp) else {
        return [cp];
    };

    // ASCII fast path.
    if ch.is_ascii_alphabetic() {
        return [ch.to_ascii_lowercase() as u32];
    }

    if ch.is_ascii() {
        return [cp];
    }

    let mut lower = ch.to_lowercase();
    let first = lower.next();
    let second = lower.next();
    match (first, second) {
        (Some(ch), None) => [ch as u32],
        _ => [cp],
    }
}

fn single_codepoint(input: &str) -> Option<u32> {
    let mut chars = input.chars();
    let ch = chars.next()?;
    if chars.next().is_some() {
        return None;
    }
    Some(ch as u32)
}

fn modifier_slot<'a>(mods: &'a mut Mods, name: &str) -> Option<&'a mut bool> {
    match name {
        "shift" => Some(&mut mods.shift),
        "ctrl" => Some(&mut mods.ctrl),
        "alt" => Some(&mut mods.alt),
        "super" => Some(&mut mods.super_key),
        "caps_lock" => Some(&mut mods.caps_lock),
        "num_lock" => Some(&mut mods.num_lock),
        _ => None,
    }
}

/// A trigger and the action it performs.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Binding {
    pub trigger: Trigger,
    pub action: Action,
    pub flags: Flags,
}

/// Returns true if `lhs` should be sorted before `rhs`.
pub fn less_than(lhs: &Binding, rhs: &Binding) -> bool {
    compare(lhs, rhs) == Ordering::Less
}

/// Total ordering used by [`less_than`].
pub fn compare(lhs: &Binding, rhs: &Binding) -> Ordering {
    let count = |mods: Mods| -> usize {
        usize::from(mods.super_key)
            + usize::from(mods.ctrl)
            + usize::from(mods.shift)
            + usize::from(mods.alt)
    };

    let lhs_count = count(lhs.trigger.mods);
    let rhs_count = count(rhs.trigger.mods);
    if lhs_count != rhs_count {
        return rhs_count.cmp(&lhs_count);
    }

    if lhs.trigger.mods.int() != rhs.trigger.mods.int() {
        return rhs.trigger.mods.int().cmp(&lhs.trigger.mods.int());
    }

    key_order(lhs.trigger.key).cmp(&key_order(rhs.trigger.key))
}

fn key_order(key: TriggerKey) -> i64 {
    match key {
        TriggerKey::Physical(key) => i64::from(key as i32),
        TriggerKey::Unicode(cp) => i64::from(cp),
        // Upstream's switch does not cover catch_all; sorting it last is the
        // least surprising behavior.
        TriggerKey::CatchAll => i64::MAX,
    }
}

/// Full binding parser.
///
/// The parser is an iterator so multi-key sequences can be parsed without
/// allocating until an element is requested.
#[derive(Debug)]
pub struct Parser<'a> {
    trigger_it: SequenceIterator<'a>,
    action: Action,
    flags: Flags,
    chain: bool,
}

/// One element yielded by [`Parser`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Elem {
    /// A leader trigger in a sequence.
    Leader(Trigger),

    /// The final trigger and action in a sequence.
    Binding(Binding),

    /// A chained action (`chain=<action>`) to append to the previous binding.
    Chain(Action),
}

impl<'a> Parser<'a> {
    /// Initialize the parser for a binding string such as
    /// `ctrl+a>b=new_window`.
    pub fn init(raw_input: &'a str) -> Result<Self, Error> {
        let (flags, start_idx) = parse_flags(raw_input)?;
        let input = &raw_input[start_idx..];

        // Find the equal sign, ignoring ones that are part of the trigger
        // (`=+ctrl` or `==action`).
        let eql_idx = {
            let mut offset = 0;
            loop {
                let Some(offset_idx) = input[offset..].find('=') else {
                    return Err(Error::InvalidFormat);
                };

                let idx = offset + offset_idx;
                if idx + 1 < input.len()
                    && (input.as_bytes()[idx + 1] == b'+' || input.as_bytes()[idx + 1] == b'=')
                {
                    offset += offset_idx + 1;
                    continue;
                }

                break idx;
            }
        };

        // Chains must not have flags.
        let chain = &input[..eql_idx] == "chain";
        if chain && start_idx > 0 {
            return Err(Error::InvalidFormat);
        }

        Ok(Self {
            trigger_it: SequenceIterator {
                // Dummy trigger for chains; `next` returns the chain before
                // the dummy trigger matters.
                input: if chain { "a" } else { &input[..eql_idx] },
                i: 0,
            },
            action: Action::parse(&input[eql_idx + 1..])?,
            flags,
            chain,
        })
    }

    /// Get the next parsed element.
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Result<Option<Elem>, Error> {
        let trigger = match self.trigger_it.next()? {
            Some(trigger) => trigger,
            None => return Ok(None),
        };

        // If this is not the last trigger, it is a leader.
        if !self.trigger_it.done() {
            // Global/all bindings cannot be sequences.
            if self.flags.global || self.flags.all {
                return Err(Error::InvalidFormat);
            }
            return Ok(Some(Elem::Leader(trigger)));
        }

        // Chains are returned as-is.
        if self.chain {
            return Ok(Some(Elem::Chain(self.action.clone())));
        }

        Ok(Some(Elem::Binding(Binding {
            trigger,
            action: self.action.clone(),
            flags: self.flags,
        })))
    }

    /// Reset the parser to the beginning of the sequence.
    pub const fn reset(&mut self) {
        self.trigger_it.i = 0;
    }
}

fn parse_flags(raw_input: &str) -> Result<(Flags, usize), Error> {
    let mut flags = Flags::default();
    let mut start_idx = 0;
    let mut input = raw_input;

    while let Some(idx) = input.find(':') {
        let prefix = &input[..idx];

        match prefix {
            "all" => {
                if flags.all {
                    return Err(Error::InvalidFormat);
                }
                flags.all = true;
            }
            "global" => {
                if flags.global {
                    return Err(Error::InvalidFormat);
                }
                flags.global = true;
            }
            "unconsumed" => {
                if !flags.consumed {
                    return Err(Error::InvalidFormat);
                }
                flags.consumed = false;
            }
            "local" => {
                if flags.local {
                    return Err(Error::InvalidFormat);
                }
                flags.local = true;
            }
            "performable" => {
                if flags.performable {
                    return Err(Error::InvalidFormat);
                }
                flags.performable = true;
            }
            // Unknown prefixes fall through to trigger parsing.
            _ => break,
        }

        start_idx += idx + 1;
        input = &input[idx + 1..];
    }

    Ok((flags, start_idx))
}

/// Iterator over the triggers in a sequence such as `ctrl+a>ctrl+b`.
#[derive(Debug)]
struct SequenceIterator<'a> {
    input: &'a str,
    i: usize,
}

impl SequenceIterator<'_> {
    /// The next trigger in the sequence, if any.
    fn next(&mut self) -> Result<Option<Trigger>, Error> {
        if self.done() {
            return Ok(None);
        }

        let rem = &self.input[self.i..];
        let idx = rem.find('>').unwrap_or(rem.len());
        self.i += idx + 1;
        Trigger::parse(&rem[..idx]).map(Some)
    }

    /// True if there are no more triggers to parse.
    const fn done(&self) -> bool {
        self.i > self.input.len()
    }
}

/// Error from the test-oriented [`parse_single`] helper.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParseSingleError {
    InvalidFormat,
    InvalidAction,
    UnexpectedChain,
    UnexpectedSequence,
}

#[cfg(test)]
impl From<Error> for ParseSingleError {
    fn from(value: Error) -> Self {
        match value {
            Error::InvalidFormat => Self::InvalidFormat,
            Error::InvalidAction => Self::InvalidAction,
        }
    }
}

/// Parse a single, non-sequenced binding. Test helper only.
#[cfg(test)]
fn parse_single(raw_input: &str) -> Result<Binding, ParseSingleError> {
    let mut parser = Parser::init(raw_input)?;
    match parser.next()? {
        Some(Elem::Binding(binding)) => Ok(binding),
        Some(Elem::Leader(_)) => Err(ParseSingleError::UnexpectedSequence),
        Some(Elem::Chain(_)) => Err(ParseSingleError::UnexpectedChain),
        None => Err(ParseSingleError::InvalidFormat),
    }
}

/// A leaf binding: an action plus its flags.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Leaf {
    pub action: Action,
    pub flags: Flags,
}

impl Leaf {
    /// A generic view over this leaf.
    pub fn generic(&self) -> GenericLeaf<'_> {
        GenericLeaf {
            flags: self.flags,
            actions: GenericLeafActions::Single([self.action.clone()]),
        }
    }
}

/// A leaf binding that runs multiple actions in sequence.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LeafChained {
    pub actions: Vec<Action>,
    pub flags: Flags,
}

impl LeafChained {
    /// A generic view over this chained leaf.
    pub fn generic(&self) -> GenericLeaf<'_> {
        GenericLeaf {
            flags: self.flags,
            actions: GenericLeafActions::Many(&self.actions),
        }
    }
}

/// The action storage of a [`GenericLeaf`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GenericLeafActions<'a> {
    Single([Action; 1]),
    Many(&'a [Action]),
}

/// A unified view over [`Leaf`] and [`LeafChained`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GenericLeaf<'a> {
    pub flags: Flags,
    pub actions: GenericLeafActions<'a>,
}

impl GenericLeaf<'_> {
    /// The actions in this leaf.
    pub const fn actions_slice(&self) -> &[Action] {
        match &self.actions {
            GenericLeafActions::Single(actions) => actions,
            GenericLeafActions::Many(actions) => actions,
        }
    }
}

/// A value in a binding set.
#[derive(Debug, Clone)]
pub enum Value {
    /// A leader key in a sequence; follow the nested set.
    Leader(Box<Set>),

    /// A trigger that completes a binding.
    Leaf(Leaf),

    /// A trigger that completes a sequence of actions.
    LeafChained(LeafChained),
}

impl Value {
    /// The nested set if this is a leader.
    pub fn as_leader(&self) -> Option<&Set> {
        match self {
            Self::Leader(set) => Some(set),
            _ => None,
        }
    }

    /// The leaf if this is a single-action binding.
    pub const fn as_leaf(&self) -> Option<&Leaf> {
        match self {
            Self::Leaf(leaf) => Some(leaf),
            _ => None,
        }
    }

    /// The chained leaf if this is a multi-action binding.
    pub const fn as_leaf_chained(&self) -> Option<&LeafChained> {
        match self {
            Self::LeafChained(leaf) => Some(leaf),
            _ => None,
        }
    }

    /// True if this value is a single-action binding.
    pub const fn is_leaf(&self) -> bool {
        matches!(self, Self::Leaf(_))
    }

    /// True if this value is a chained binding.
    pub const fn is_leaf_chained(&self) -> bool {
        matches!(self, Self::LeafChained(_))
    }

    /// True if this value is a leader.
    pub const fn is_leader(&self) -> bool {
        matches!(self, Self::Leader(_))
    }
}

/// The location of the most recently added binding for `chain=`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChainParent {
    /// Leader triggers from the root set to the set containing the leaf.
    pub path: Vec<Trigger>,

    /// The final trigger of the leaf.
    pub trigger: Trigger,
}

/// The error returned when a chain cannot be appended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppendChainError {
    /// There is no prior binding to chain onto.
    NoChainParent,

    /// `unbind` is not a valid chain action.
    InvalidAction,
}

impl fmt::Display for AppendChainError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoChainParent => f.write_str("no chain parent"),
            Self::InvalidAction => f.write_str("invalid chain action"),
        }
    }
}

impl std::error::Error for AppendChainError {}

/// A set of bindings with fast lookup.
#[derive(Debug, Default)]
pub struct Set {
    /// Forward mapping from trigger to value.
    pub bindings: HashMap<Trigger, Value>,

    /// Reverse mapping from action to trigger.
    ///
    /// Multiple bindings can map to the same action; this keeps the most
    /// recently added non-performable, non-chained binding. Sequenced and
    /// performable triggers are intentionally absent.
    pub reverse: HashMap<Action, Trigger>,

    /// The binding that a following `chain=` should append to.
    pub chain_parent: Option<ChainParent>,
}

impl Clone for Set {
    fn clone(&self) -> Self {
        Self {
            bindings: self.bindings.clone(),
            reverse: self.reverse.clone(),
            // Upstream clones produce a set without a chain parent.
            chain_parent: None,
        }
    }
}

impl Set {
    /// Reset the set. There is no allocator, so this is equivalent to
    /// `deinit` in upstream.
    pub fn deinit(&mut self) {
        *self = Self::default();
    }

    /// Parse a user binding and add it to the set.
    ///
    /// The full input is validated before any set modifications are made.
    pub fn parse_and_put(&mut self, input: &str) -> Result<(), Error> {
        let mut parser = Parser::init(input)?;

        // Validate and materialize first. This preserves upstream's
        // "no modifications on parse errors" guarantee.
        let mut elems = Vec::new();
        while let Some(elem) = parser.next()? {
            elems.push(elem);
        }

        let mut path = Vec::new();
        for elem in elems {
            match elem {
                Elem::Leader(trigger) => path.push(trigger),
                Elem::Binding(binding) => {
                    if binding.action == Action::Unbind {
                        self.unbind_at(&path, binding.trigger);
                        self.chain_parent = None;
                        return Ok(());
                    }

                    self.put_at(&path, binding.trigger, binding.action, binding.flags);
                    self.chain_parent = Some(ChainParent {
                        path,
                        trigger: binding.trigger,
                    });
                    return Ok(());
                }
                Elem::Chain(action) => {
                    if action == Action::Unbind {
                        return Err(Error::InvalidFormat);
                    }
                    self.append_chain(action).map_err(|err| match err {
                        AppendChainError::NoChainParent | AppendChainError::InvalidAction => {
                            Error::InvalidFormat
                        }
                    })?;
                    return Ok(());
                }
            }
        }

        Err(Error::InvalidFormat)
    }

    /// Add a binding. If it already exists, overwrite it.
    pub fn put(&mut self, trigger: Trigger, action: Action) {
        self.put_flags(trigger, action, Flags::default());
    }

    /// Add a binding with explicit flags.
    pub fn put_flags(&mut self, trigger: Trigger, action: Action, flags: Flags) {
        self.put_flags_local(trigger, action, flags);
        self.chain_parent = Some(ChainParent {
            path: Vec::new(),
            trigger,
        });
    }

    /// Append a chained action to the most recent binding.
    pub fn append_chain(&mut self, action: Action) -> Result<(), AppendChainError> {
        if action == Action::Unbind {
            return Err(AppendChainError::InvalidAction);
        }

        let parent = self
            .chain_parent
            .as_ref()
            .cloned()
            .ok_or(AppendChainError::NoChainParent)?;

        let set = self
            .get_set_mut(&parent.path)
            .ok_or(AppendChainError::NoChainParent)?;

        match set.bindings.get_mut(&parent.trigger) {
            Some(Value::LeafChained(leaf)) => {
                leaf.actions.push(action);
                Ok(())
            }
            Some(Value::Leaf(_)) => {
                let (old_action, flags) = match set.bindings.get(&parent.trigger) {
                    Some(Value::Leaf(leaf)) => (leaf.action.clone(), leaf.flags),
                    _ => return Err(AppendChainError::NoChainParent),
                };

                let actions = vec![old_action.clone(), action];

                set.bindings.insert(
                    parent.trigger,
                    Value::LeafChained(LeafChained { actions, flags }),
                );

                // Chained actions are not in the reverse map, so restore or
                // remove the mapping for the old action.
                set.fixup_reverse_for_action(old_action, parent.trigger);
                Ok(())
            }
            Some(Value::Leader(_)) => {
                debug_assert!(false, "leader cannot be a chain parent");
                Err(AppendChainError::NoChainParent)
            }
            None => Err(AppendChainError::NoChainParent),
        }
    }

    /// Get the value for a trigger.
    pub fn get(&self, trigger: Trigger) -> Option<&Value> {
        self.bindings.get(&trigger)
    }

    /// Get a trigger for an action.
    pub fn get_trigger(&self, action: &Action) -> Option<Trigger> {
        self.reverse.get(action).copied()
    }

    /// Get the value for a key event.
    ///
    /// Lookup order matches upstream: physical key, one-codepoint UTF-8,
    /// unshifted codepoint, catch-all with modifiers, catch-all without
    /// modifiers.
    pub fn get_event(&self, event: &KeyEvent<'_>) -> Option<&Value> {
        let mut trigger = Trigger {
            mods: event.mods.binding(),
            key: TriggerKey::Physical(event.key),
        };
        if let Some(value) = self.get(trigger) {
            return Some(value);
        }

        if !event.utf8.is_empty()
            && let Some(cp) = single_codepoint(event.utf8)
        {
            trigger.key = TriggerKey::Unicode(cp);
            if let Some(value) = self.get(trigger) {
                return Some(value);
            }
        }

        if event.unshifted_codepoint > 0 {
            trigger.key = TriggerKey::Unicode(event.unshifted_codepoint);
            if let Some(value) = self.get(trigger) {
                return Some(value);
            }
        }

        // Ctrl/Alt often suppress `text` and the unshifted codepoint on
        // Windows. Map physical letter and digit keys to their US-QWERTY
        // codepoints so unicode triggers like `ctrl+shift+o` still match.
        if let Some(cp) = unicode_from_physical_key(event.key) {
            trigger.key = TriggerKey::Unicode(cp);
            if let Some(value) = self.get(trigger) {
                return Some(value);
            }
        }

        trigger.key = TriggerKey::CatchAll;
        if let Some(value) = self.get(trigger) {
            return Some(value);
        }

        if !trigger.mods.empty() {
            trigger.mods = Mods::default();
            if let Some(value) = self.get(trigger) {
                return Some(value);
            }
        }

        None
    }

    /// Remove a binding and clear the chain parent.
    pub fn remove(&mut self, trigger: Trigger) {
        self.chain_parent = None;
        self.remove_local(trigger);
    }

    fn put_flags_local(&mut self, trigger: Trigger, action: Action, flags: Flags) {
        debug_assert!(action != Action::Unbind);

        let track_reverse = !flags.performable;

        match self.bindings.get(&trigger) {
            Some(Value::Leader(_)) => {
                // Dropping the nested set is enough.
            }
            Some(Value::Leaf(_)) => {
                if track_reverse {
                    self.reverse.retain(|_, value| *value != trigger);
                }
            }
            Some(Value::LeafChained(_)) | None => {}
        }

        self.bindings.insert(
            trigger,
            Value::Leaf(Leaf {
                action: action.clone(),
                flags,
            }),
        );

        if track_reverse {
            self.reverse.insert(action, trigger);
        }
    }

    fn remove_local(&mut self, trigger: Trigger) {
        let Some(value) = self.bindings.remove(&trigger) else {
            return;
        };

        match value {
            Value::Leader(_) => {}
            Value::Leaf(leaf) => self.fixup_reverse_for_action(leaf.action, trigger),
            Value::LeafChained(_) => {}
        }
    }

    /// Remove a binding at a leader path. Returns true if the containing set
    /// became empty and the caller should remove the leader too.
    fn unbind_at(&mut self, path: &[Trigger], trigger: Trigger) -> bool {
        if path.is_empty() {
            self.remove_local(trigger);
            return true;
        }

        let child_empty = {
            let Some(Value::Leader(set)) = self.bindings.get_mut(&path[0]) else {
                return false;
            };
            set.unbind_at(&path[1..], trigger)
        };

        if !child_empty {
            return false;
        }

        let leader_empty = matches!(
            self.bindings.get(&path[0]),
            Some(Value::Leader(set)) if set.bindings.is_empty()
        );

        if leader_empty {
            self.remove_local(path[0]);
            true
        } else {
            false
        }
    }

    fn fixup_reverse_for_action(&mut self, action: Action, old: Trigger) {
        let Some(current) = self.reverse.get(&action).copied() else {
            return;
        };

        // The reverse map points somewhere else.
        if current != old {
            return;
        }

        let replacement = self
            .bindings
            .iter()
            .find_map(|(trigger, value)| match value {
                Value::Leaf(leaf) if leaf.action == action => Some(*trigger),
                _ => None,
            });

        match replacement {
            Some(trigger) => {
                self.reverse.insert(action, trigger);
            }
            None => {
                self.reverse.remove(&action);
            }
        }
    }

    fn put_at(&mut self, path: &[Trigger], trigger: Trigger, action: Action, flags: Flags) {
        let set = self.ensure_path(path);
        set.put_flags_local(trigger, action, flags);
    }

    fn ensure_path(&mut self, path: &[Trigger]) -> &mut Self {
        let mut set = self;
        for trigger in path {
            set = set.ensure_leader(*trigger);
        }
        set
    }

    fn ensure_leader(&mut self, trigger: Trigger) -> &mut Self {
        let replace = matches!(
            self.bindings.get(&trigger),
            Some(value) if !value.is_leader()
        );

        if replace {
            self.remove_local(trigger);
        }

        match self.bindings.entry(trigger) {
            Entry::Occupied(entry) => match entry.into_mut() {
                Value::Leader(set) => set,
                _ => unreachable!("leader entry was just ensured"),
            },
            Entry::Vacant(entry) => match entry.insert(Value::Leader(Box::default())) {
                Value::Leader(set) => set,
                _ => unreachable!("leader entry was just inserted"),
            },
        }
    }

    fn get_set_mut(&mut self, path: &[Trigger]) -> Option<&mut Self> {
        let mut set = self;
        for trigger in path {
            set = match set.bindings.get_mut(trigger) {
                Some(Value::Leader(nested)) => nested,
                _ => return None,
            };
        }
        Some(set)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn leaf(set: &Set, trigger: Trigger) -> &Leaf {
        set.get(trigger)
            .and_then(Value::as_leaf)
            .expect("expected leaf")
    }

    fn leader(set: &Set, trigger: Trigger) -> &Set {
        set.get(trigger)
            .and_then(Value::as_leader)
            .expect("expected leader")
    }

    fn chained(set: &Set, trigger: Trigger) -> &LeafChained {
        set.get(trigger)
            .and_then(Value::as_leaf_chained)
            .expect("expected chained leaf")
    }

    fn unicode(cp: u32) -> Trigger {
        Trigger {
            key: TriggerKey::Unicode(cp),
            mods: Mods::default(),
        }
    }

    fn unicode_mods(cp: u32, mods: Mods) -> Trigger {
        Trigger {
            key: TriggerKey::Unicode(cp),
            mods,
        }
    }

    fn physical(key: Key) -> Trigger {
        Trigger {
            key: TriggerKey::Physical(key),
            mods: Mods::default(),
        }
    }

    #[test]
    fn flags_cval() {
        assert_eq!(Flags::default().cval(), 0b0001);
        assert_eq!(
            Flags {
                consumed: false,
                ..Flags::default()
            }
            .cval(),
            0b0000
        );
        assert_eq!(
            Flags {
                all: true,
                ..Flags::default()
            }
            .cval(),
            0b0011
        );
        assert_eq!(
            Flags {
                global: true,
                ..Flags::default()
            }
            .cval(),
            0b0101
        );
        assert_eq!(
            Flags {
                performable: true,
                ..Flags::default()
            }
            .cval(),
            0b1001
        );
        assert_eq!(
            Flags {
                consumed: true,
                all: true,
                global: true,
                performable: true,
                local: false,
            }
            .cval(),
            0b1111
        );
    }

    #[test]
    fn split_focus_direction_parse() {
        assert_eq!(
            SplitFocusDirection::parse("previous").unwrap(),
            SplitFocusDirection::Previous
        );
        assert_eq!(
            SplitFocusDirection::parse("next").unwrap(),
            SplitFocusDirection::Next
        );

        assert_eq!(
            SplitFocusDirection::parse("up").unwrap(),
            SplitFocusDirection::Up
        );
        assert_eq!(
            SplitFocusDirection::parse("left").unwrap(),
            SplitFocusDirection::Left
        );
        assert_eq!(
            SplitFocusDirection::parse("down").unwrap(),
            SplitFocusDirection::Down
        );
        assert_eq!(
            SplitFocusDirection::parse("right").unwrap(),
            SplitFocusDirection::Right
        );

        assert_eq!(
            SplitFocusDirection::parse("top").unwrap(),
            SplitFocusDirection::Up
        );
        assert_eq!(
            SplitFocusDirection::parse("bottom").unwrap(),
            SplitFocusDirection::Down
        );

        assert_eq!(
            SplitFocusDirection::parse("").unwrap_err(),
            Error::InvalidFormat
        );
        assert_eq!(
            SplitFocusDirection::parse("green").unwrap_err(),
            Error::InvalidFormat
        );
    }

    #[test]
    fn parse_triggers() {
        // single character
        assert_eq!(
            parse_single("a=ignore").unwrap(),
            Binding {
                trigger: unicode('a' as u32),
                action: Action::Ignore,
                flags: Flags::default(),
            }
        );

        // single modifier
        assert_eq!(
            parse_single("shift+a=ignore").unwrap(),
            Binding {
                trigger: unicode_mods(
                    'a' as u32,
                    Mods {
                        shift: true,
                        ..Mods::default()
                    }
                ),
                action: Action::Ignore,
                flags: Flags::default(),
            }
        );
        assert_eq!(
            parse_single("ctrl+a=ignore").unwrap(),
            Binding {
                trigger: unicode_mods(
                    'a' as u32,
                    Mods {
                        ctrl: true,
                        ..Mods::default()
                    }
                ),
                action: Action::Ignore,
                flags: Flags::default(),
            }
        );

        // multiple modifiers
        assert_eq!(
            parse_single("shift+ctrl+a=ignore").unwrap(),
            Binding {
                trigger: unicode_mods(
                    'a' as u32,
                    Mods {
                        shift: true,
                        ctrl: true,
                        ..Mods::default()
                    }
                ),
                action: Action::Ignore,
                flags: Flags::default(),
            }
        );

        // key before modifier
        assert_eq!(
            parse_single("a+shift=ignore").unwrap(),
            Binding {
                trigger: unicode_mods(
                    'a' as u32,
                    Mods {
                        shift: true,
                        ..Mods::default()
                    }
                ),
                action: Action::Ignore,
                flags: Flags::default(),
            }
        );

        // physical keys
        assert_eq!(
            parse_single("shift+key_a=ignore").unwrap(),
            Binding {
                trigger: Trigger {
                    key: TriggerKey::Physical(Key::KeyA),
                    mods: Mods {
                        shift: true,
                        ..Mods::default()
                    },
                },
                action: Action::Ignore,
                flags: Flags::default(),
            }
        );

        // unicode keys
        assert_eq!(
            parse_single("shift+ö=ignore").unwrap(),
            Binding {
                trigger: unicode_mods(
                    'ö' as u32,
                    Mods {
                        shift: true,
                        ..Mods::default()
                    }
                ),
                action: Action::Ignore,
                flags: Flags::default(),
            }
        );

        // unconsumed keys
        assert_eq!(
            parse_single("unconsumed:shift+a=ignore").unwrap(),
            Binding {
                trigger: unicode_mods(
                    'a' as u32,
                    Mods {
                        shift: true,
                        ..Mods::default()
                    }
                ),
                action: Action::Ignore,
                flags: Flags {
                    consumed: false,
                    ..Flags::default()
                },
            }
        );

        // unconsumed physical keys
        assert_eq!(
            parse_single("unconsumed:key_a+shift=ignore").unwrap(),
            Binding {
                trigger: Trigger {
                    key: TriggerKey::Physical(Key::KeyA),
                    mods: Mods {
                        shift: true,
                        ..Mods::default()
                    },
                },
                action: Action::Ignore,
                flags: Flags {
                    consumed: false,
                    ..Flags::default()
                },
            }
        );

        // performable keys
        assert_eq!(
            parse_single("performable:shift+a=ignore").unwrap(),
            Binding {
                trigger: unicode_mods(
                    'a' as u32,
                    Mods {
                        shift: true,
                        ..Mods::default()
                    }
                ),
                action: Action::Ignore,
                flags: Flags {
                    performable: true,
                    ..Flags::default()
                },
            }
        );

        let local = parse_single("local:performable:ctrl+t=run_action:path-picker").unwrap();
        assert!(local.flags.local && local.flags.performable);
        assert_eq!(Flags::from_cval(local.flags.cval()), local.flags);
        assert!(parse_single("local:local:ctrl+t=ignore").is_err());

        // invalid key
        assert_eq!(
            parse_single("foo=ignore").unwrap_err(),
            ParseSingleError::InvalidFormat
        );

        // repeated control
        assert_eq!(
            parse_single("shift+shift+a=ignore").unwrap_err(),
            ParseSingleError::InvalidFormat
        );

        // multiple characters
        assert_eq!(
            parse_single("a+b=ignore").unwrap_err(),
            ParseSingleError::InvalidFormat
        );
    }

    #[test]
    fn parse_w3c_key_names() {
        assert_eq!(
            parse_single("KeyA=ignore").unwrap(),
            Binding {
                trigger: physical(Key::KeyA),
                action: Action::Ignore,
                flags: Flags::default(),
            }
        );

        // Case-sensitive.
        assert_eq!(
            parse_single("Keya=ignore").unwrap_err(),
            ParseSingleError::InvalidFormat
        );
    }

    #[test]
    fn parse_catch_all() {
        assert_eq!(
            parse_single("catch_all=ignore").unwrap(),
            Binding {
                trigger: Trigger {
                    key: TriggerKey::CatchAll,
                    mods: Mods::default(),
                },
                action: Action::Ignore,
                flags: Flags::default(),
            }
        );

        assert_eq!(
            parse_single("ctrl+catch_all=ignore").unwrap(),
            Binding {
                trigger: Trigger {
                    key: TriggerKey::CatchAll,
                    mods: Mods {
                        ctrl: true,
                        ..Mods::default()
                    },
                },
                action: Action::Ignore,
                flags: Flags::default(),
            }
        );
    }

    #[test]
    fn parse_plus_sign() {
        assert_eq!(
            parse_single("+=ignore").unwrap(),
            Binding {
                trigger: unicode('+' as u32),
                action: Action::Ignore,
                flags: Flags::default(),
            }
        );

        assert_eq!(
            parse_single("ctrl++=ignore").unwrap(),
            Binding {
                trigger: unicode_mods(
                    '+' as u32,
                    Mods {
                        ctrl: true,
                        ..Mods::default()
                    }
                ),
                action: Action::Ignore,
                flags: Flags::default(),
            }
        );

        assert_eq!(
            parse_single("++=ignore").unwrap_err(),
            ParseSingleError::InvalidFormat
        );
    }

    #[test]
    fn parse_equals_sign() {
        assert_eq!(
            parse_single("==ignore").unwrap(),
            Binding {
                trigger: unicode('=' as u32),
                action: Action::Ignore,
                flags: Flags::default(),
            }
        );

        assert_eq!(
            parse_single("ctrl+==ignore").unwrap(),
            Binding {
                trigger: unicode_mods(
                    '=' as u32,
                    Mods {
                        ctrl: true,
                        ..Mods::default()
                    }
                ),
                action: Action::Ignore,
                flags: Flags::default(),
            }
        );

        assert_eq!(
            parse_single("=ignore").unwrap_err(),
            ParseSingleError::InvalidFormat
        );
    }

    #[test]
    fn parse_text_action_equals_sign() {
        {
            let binding = parse_single("==text:=").unwrap();
            assert_eq!(binding.trigger, unicode('=' as u32));
            assert_eq!(binding.action, Action::Text("=".to_string()));
        }

        {
            let binding = parse_single("==text:=hello").unwrap();
            assert_eq!(binding.trigger, unicode('=' as u32));
            assert_eq!(binding.action, Action::Text("=hello".to_string()));
        }

        {
            let binding = parse_single("ctrl+==text:=hello").unwrap();
            assert_eq!(
                binding.trigger,
                unicode_mods(
                    '=' as u32,
                    Mods {
                        ctrl: true,
                        ..Mods::default()
                    }
                )
            );
            assert_eq!(binding.action, Action::Text("=hello".to_string()));
        }

        {
            let binding = parse_single("=+ctrl=text:=hello").unwrap();
            assert_eq!(
                binding.trigger,
                unicode_mods(
                    '=' as u32,
                    Mods {
                        ctrl: true,
                        ..Mods::default()
                    }
                )
            );
            assert_eq!(binding.action, Action::Text("=hello".to_string()));
        }
    }

    #[test]
    fn parse_backwards_compatibility() {
        // simple, for sanity
        assert_eq!(
            parse_single("zero=ignore").unwrap(),
            Binding {
                trigger: unicode('0' as u32),
                action: Action::Ignore,
                flags: Flags::default(),
            }
        );
        assert_eq!(
            parse_single("physical:zero=ignore").unwrap(),
            Binding {
                trigger: physical(Key::Digit0),
                action: Action::Ignore,
                flags: Flags::default(),
            }
        );

        // duplicates
        assert_eq!(
            parse_single("zero+one=ignore").unwrap_err(),
            ParseSingleError::InvalidFormat
        );

        // full map
        for (name, key) in BACKWARDS_COMPATIBLE_KEYS {
            let binding = parse_single(&format!("{name}=ignore")).unwrap();
            assert_eq!(binding.trigger.key, *key, "failed for {name}");
        }
    }

    #[test]
    fn parse_global_triggers() {
        assert_eq!(
            parse_single("global:shift+a=ignore").unwrap(),
            Binding {
                trigger: unicode_mods(
                    'a' as u32,
                    Mods {
                        shift: true,
                        ..Mods::default()
                    }
                ),
                action: Action::Ignore,
                flags: Flags {
                    global: true,
                    ..Flags::default()
                },
            }
        );

        assert_eq!(
            parse_single("global:key_a+shift=ignore").unwrap(),
            Binding {
                trigger: Trigger {
                    key: TriggerKey::Physical(Key::KeyA),
                    mods: Mods {
                        shift: true,
                        ..Mods::default()
                    },
                },
                action: Action::Ignore,
                flags: Flags {
                    global: true,
                    ..Flags::default()
                },
            }
        );

        assert_eq!(
            parse_single("unconsumed:global:a+shift=ignore").unwrap(),
            Binding {
                trigger: unicode_mods(
                    'a' as u32,
                    Mods {
                        shift: true,
                        ..Mods::default()
                    }
                ),
                action: Action::Ignore,
                flags: Flags {
                    global: true,
                    consumed: false,
                    ..Flags::default()
                },
            }
        );

        let mut parser = Parser::init("global:a>b=ignore").unwrap();
        assert_eq!(parser.next().unwrap_err(), Error::InvalidFormat);
    }

    #[test]
    fn parse_all_triggers() {
        assert_eq!(
            parse_single("all:shift+a=ignore").unwrap(),
            Binding {
                trigger: unicode_mods(
                    'a' as u32,
                    Mods {
                        shift: true,
                        ..Mods::default()
                    }
                ),
                action: Action::Ignore,
                flags: Flags {
                    all: true,
                    ..Flags::default()
                },
            }
        );

        assert_eq!(
            parse_single("all:key_a+shift=ignore").unwrap(),
            Binding {
                trigger: Trigger {
                    key: TriggerKey::Physical(Key::KeyA),
                    mods: Mods {
                        shift: true,
                        ..Mods::default()
                    },
                },
                action: Action::Ignore,
                flags: Flags {
                    all: true,
                    ..Flags::default()
                },
            }
        );

        assert_eq!(
            parse_single("unconsumed:all:a+shift=ignore").unwrap(),
            Binding {
                trigger: unicode_mods(
                    'a' as u32,
                    Mods {
                        shift: true,
                        ..Mods::default()
                    }
                ),
                action: Action::Ignore,
                flags: Flags {
                    all: true,
                    consumed: false,
                    ..Flags::default()
                },
            }
        );

        let mut parser = Parser::init("all:a>b=ignore").unwrap();
        assert_eq!(parser.next().unwrap_err(), Error::InvalidFormat);
    }

    #[test]
    fn trigger_equal() {
        // Equal physical keys
        {
            let t1 = Trigger {
                key: TriggerKey::Physical(Key::ArrowUp),
                mods: Mods {
                    ctrl: true,
                    ..Mods::default()
                },
            };
            let t2 = t1;
            assert!(t1.equal(&t2));
        }

        // Different physical keys
        {
            let t1 = Trigger {
                key: TriggerKey::Physical(Key::ArrowUp),
                mods: Mods {
                    ctrl: true,
                    ..Mods::default()
                },
            };
            let t2 = Trigger {
                key: TriggerKey::Physical(Key::ArrowDown),
                mods: Mods {
                    ctrl: true,
                    ..Mods::default()
                },
            };
            assert!(!t1.equal(&t2));
        }

        // Different mods
        {
            let t1 = Trigger {
                key: TriggerKey::Physical(Key::ArrowUp),
                mods: Mods {
                    ctrl: true,
                    ..Mods::default()
                },
            };
            let t2 = Trigger {
                key: TriggerKey::Physical(Key::ArrowUp),
                mods: Mods {
                    shift: true,
                    ..Mods::default()
                },
            };
            assert!(!t1.equal(&t2));
        }

        // Equal unicode keys
        {
            let t1 = unicode('a' as u32);
            let t2 = unicode('a' as u32);
            assert!(t1.equal(&t2));
        }

        // Different unicode keys
        {
            let t1 = unicode('a' as u32);
            let t2 = unicode('b' as u32);
            assert!(!t1.equal(&t2));
        }

        // Different key types
        {
            let t1 = unicode('a' as u32);
            let t2 = physical(Key::KeyA);
            assert!(!t1.equal(&t2));
        }

        // catch_all
        {
            let t1 = Trigger {
                key: TriggerKey::CatchAll,
                mods: Mods::default(),
            };
            let t2 = t1;
            assert!(t1.equal(&t2));
        }

        // catch_all with different mods
        {
            let t1 = Trigger {
                key: TriggerKey::CatchAll,
                mods: Mods::default(),
            };
            let t2 = Trigger {
                key: TriggerKey::CatchAll,
                mods: Mods {
                    alt: true,
                    ..Mods::default()
                },
            };
            assert!(!t1.equal(&t2));
        }
    }

    #[test]
    fn parse_modifier_aliases() {
        for alias in ["cmd", "command"] {
            assert_eq!(
                parse_single(&format!("{alias}+a=ignore")).unwrap(),
                Binding {
                    trigger: unicode_mods(
                        'a' as u32,
                        Mods {
                            super_key: true,
                            ..Mods::default()
                        }
                    ),
                    action: Action::Ignore,
                    flags: Flags::default(),
                }
            );
        }

        for alias in ["opt", "option"] {
            assert_eq!(
                parse_single(&format!("{alias}+a=ignore")).unwrap(),
                Binding {
                    trigger: unicode_mods(
                        'a' as u32,
                        Mods {
                            alt: true,
                            ..Mods::default()
                        }
                    ),
                    action: Action::Ignore,
                    flags: Flags::default(),
                }
            );
        }

        assert_eq!(
            parse_single("control+a=ignore").unwrap(),
            Binding {
                trigger: unicode_mods(
                    'a' as u32,
                    Mods {
                        ctrl: true,
                        ..Mods::default()
                    }
                ),
                action: Action::Ignore,
                flags: Flags::default(),
            }
        );
    }

    #[test]
    fn parse_action_invalid() {
        assert_eq!(
            parse_single("a=nopenopenope").unwrap_err(),
            ParseSingleError::InvalidAction
        );
    }

    #[test]
    fn parse_action_no_parameters() {
        assert_eq!(
            parse_single("a=ignore").unwrap(),
            Binding {
                trigger: unicode('a' as u32),
                action: Action::Ignore,
                flags: Flags::default(),
            }
        );
        assert_eq!(
            parse_single("a=ignore:A").unwrap_err(),
            ParseSingleError::InvalidFormat
        );
    }

    #[test]
    fn parse_window_actions() {
        for (text, action) in [
            (
                "window_move_next_monitor",
                Action::MoveWindowToMonitor(MonitorDirection::Next),
            ),
            (
                "window_move_prev_monitor",
                Action::MoveWindowToMonitor(MonitorDirection::Previous),
            ),
            ("window_maximize", Action::SetWindowMaximized(true)),
            ("window_restore", Action::SetWindowMaximized(false)),
        ] {
            let binding = parse_single(&format!("a={text}")).unwrap();
            assert_eq!(binding.action, action);
            assert_eq!(binding.action.to_string(), text);
            assert_eq!(
                parse_single(&format!("a={text}:1")).unwrap_err(),
                ParseSingleError::InvalidFormat
            );
        }
    }

    #[test]
    fn parse_action_with_string() {
        {
            let binding = parse_single("a=csi:A").unwrap();
            assert_eq!(binding.action, Action::Csi("A".to_string()));
        }
        {
            let binding = parse_single("a=esc:A").unwrap();
            assert_eq!(binding.action, Action::Esc("A".to_string()));
        }
        {
            let binding = parse_single("a=set_surface_title:surface").unwrap();
            assert_eq!(
                binding.action,
                Action::SetSurfaceTitle("surface".to_string())
            );
        }
        {
            let binding = parse_single("a=set_tab_title:tab").unwrap();
            assert_eq!(binding.action, Action::SetTabTitle("tab".to_string()));
        }
    }

    #[test]
    fn parse_action_with_enum() {
        let binding = parse_single("a=new_split:right").unwrap();
        assert_eq!(binding.action, Action::NewSplit(SplitDirection::Right));
    }

    #[test]
    fn parse_float_pane_actions() {
        assert_eq!(
            parse_single("a=toggle_float").unwrap().action,
            Action::ToggleFloat
        );
        assert_eq!(
            parse_single("a=new_floating_pane").unwrap().action,
            Action::NewFloatingPane
        );
        assert_eq!(
            parse_single("a=toggle_float_follow").unwrap().action,
            Action::ToggleFloatFollow
        );
    }

    #[test]
    fn parse_action_with_enum_with_default() {
        let binding = parse_single("a=new_split").unwrap();
        assert_eq!(binding.action, Action::NewSplit(SplitDirection::Auto));
    }

    #[test]
    fn parse_action_with_int() {
        {
            let binding = parse_single("a=jump_to_prompt:-1").unwrap();
            assert_eq!(binding.action, Action::JumpToPrompt(-1));
        }
        {
            let binding = parse_single("a=jump_to_prompt:10").unwrap();
            assert_eq!(binding.action, Action::JumpToPrompt(10));
        }
    }

    #[test]
    fn parse_action_with_float() {
        {
            let binding = parse_single("a=scroll_page_fractional:-0.5").unwrap();
            assert_eq!(
                binding.action,
                Action::ScrollPageFractional(ActionFloat(-0.5))
            );
        }
        {
            let binding = parse_single("a=scroll_page_fractional:+0.5").unwrap();
            assert_eq!(
                binding.action,
                Action::ScrollPageFractional(ActionFloat(0.5))
            );
        }
    }

    #[test]
    fn parse_action_with_a_tuple() {
        {
            let binding = parse_single("a=resize_split:up,10").unwrap();
            assert_eq!(
                binding.action,
                Action::ResizeSplit(SplitResizeParameter(SplitResizeDirection::Up, 10))
            );
        }

        assert_eq!(
            parse_single("a=resize_split:up").unwrap_err(),
            ParseSingleError::InvalidFormat
        );
        assert_eq!(
            parse_single("a=resize_split:up,10,12").unwrap_err(),
            ParseSingleError::InvalidFormat
        );
        assert_eq!(
            parse_single("a=resize_split:up,four").unwrap_err(),
            ParseSingleError::InvalidFormat
        );
    }

    #[test]
    fn parse_chain() {
        // Valid
        {
            let mut parser = Parser::init("chain=new_tab").unwrap();
            assert_eq!(parser.next().unwrap(), Some(Elem::Chain(Action::NewTab)));
            assert_eq!(parser.next().unwrap(), None);
        }

        // Chain can't have flags
        assert_eq!(
            Parser::init("global:chain=ignore").unwrap_err(),
            Error::InvalidFormat
        );

        // Chain can't be part of a sequence
        {
            let mut parser = Parser::init("a>chain=ignore").unwrap();
            assert!(matches!(parser.next().unwrap(), Some(Elem::Leader(_))));
            assert_eq!(parser.next().unwrap_err(), Error::InvalidFormat);
        }
    }

    #[test]
    fn sequence_iterator() {
        // single character
        {
            let mut it = SequenceIterator { input: "a", i: 0 };
            assert_eq!(it.next().unwrap(), Some(unicode('a' as u32)));
            assert_eq!(it.next().unwrap(), None);
        }

        // multi character
        {
            let mut it = SequenceIterator { input: "a>b", i: 0 };
            assert_eq!(it.next().unwrap(), Some(unicode('a' as u32)));
            assert_eq!(it.next().unwrap(), Some(unicode('b' as u32)));
            assert_eq!(it.next().unwrap(), None);
        }

        // empty
        {
            let mut it = SequenceIterator { input: "", i: 0 };
            assert_eq!(it.next().unwrap_err(), Error::InvalidFormat);
        }

        // empty starting sequence
        {
            let mut it = SequenceIterator { input: ">a", i: 0 };
            assert_eq!(it.next().unwrap_err(), Error::InvalidFormat);
        }

        // empty ending sequence
        {
            let mut it = SequenceIterator { input: "a>", i: 0 };
            assert_eq!(it.next().unwrap(), Some(unicode('a' as u32)));
            assert_eq!(it.next().unwrap_err(), Error::InvalidFormat);
        }
    }

    #[test]
    fn parse_sequences() {
        // single character
        {
            let mut parser = Parser::init("ctrl+a=ignore").unwrap();
            assert_eq!(
                parser.next().unwrap(),
                Some(Elem::Binding(Binding {
                    trigger: unicode_mods(
                        'a' as u32,
                        Mods {
                            ctrl: true,
                            ..Mods::default()
                        }
                    ),
                    action: Action::Ignore,
                    flags: Flags::default(),
                }))
            );
            assert_eq!(parser.next().unwrap(), None);
        }

        // sequence
        {
            let mut parser = Parser::init("a>b=ignore").unwrap();
            assert_eq!(
                parser.next().unwrap(),
                Some(Elem::Leader(unicode('a' as u32)))
            );
            assert_eq!(
                parser.next().unwrap(),
                Some(Elem::Binding(Binding {
                    trigger: unicode('b' as u32),
                    action: Action::Ignore,
                    flags: Flags::default(),
                }))
            );
            assert_eq!(parser.next().unwrap(), None);
        }
    }

    #[test]
    fn set_parse_and_put_typical_binding() {
        let mut set = Set::default();

        set.parse_and_put("a=new_window").unwrap();

        // Forward mapping
        {
            let action = leaf(&set, unicode('a' as u32));
            assert_eq!(action.action, Action::NewWindow);
            assert_eq!(action.flags, Flags::default());
        }

        // Reverse mapping
        assert_eq!(
            set.get_trigger(&Action::NewWindow),
            Some(unicode('a' as u32))
        );

        // Chain parent
        let parent = set.chain_parent.as_ref().unwrap();
        assert_eq!(parent.trigger.to_string(), "a");
    }

    #[test]
    fn set_parse_and_put_unconsumed_binding() {
        let mut set = Set::default();
        set.parse_and_put("unconsumed:a=new_window").unwrap();

        let action = leaf(&set, unicode('a' as u32));
        assert_eq!(action.action, Action::NewWindow);
        assert_eq!(
            action.flags,
            Flags {
                consumed: false,
                ..Flags::default()
            }
        );

        assert_eq!(
            set.get_trigger(&Action::NewWindow),
            Some(unicode('a' as u32))
        );
        assert_eq!(set.chain_parent.as_ref().unwrap().trigger.to_string(), "a");
    }

    #[test]
    fn set_parse_and_put_removed_binding() {
        let mut set = Set::default();
        set.parse_and_put("a=new_window").unwrap();
        set.parse_and_put("a=unbind").unwrap();

        assert!(set.get(unicode('a' as u32)).is_none());
        assert!(set.get_trigger(&Action::NewWindow).is_none());
        assert!(set.chain_parent.is_none());
    }

    #[test]
    fn set_put_sets_chain_parent() {
        let mut set = Set::default();
        set.put(unicode('a' as u32), Action::NewWindow);

        assert_eq!(set.chain_parent.as_ref().unwrap().trigger.to_string(), "a");
        assert!(set.get(unicode('a' as u32)).is_some_and(Value::is_leaf));
    }

    #[test]
    fn set_put_flags_sets_chain_parent() {
        let mut set = Set::default();
        set.put_flags(
            unicode('a' as u32),
            Action::NewWindow,
            Flags {
                consumed: false,
                ..Flags::default()
            },
        );

        assert_eq!(set.chain_parent.as_ref().unwrap().trigger.to_string(), "a");
        assert!(set.get(unicode('a' as u32)).is_some_and(Value::is_leaf));
        assert!(
            !set.get(unicode('a' as u32))
                .unwrap()
                .as_leaf()
                .unwrap()
                .flags
                .consumed
        );
    }

    #[test]
    fn set_sequence_sets_chain_parent_to_final_leaf() {
        let mut set = Set::default();
        set.parse_and_put("a>b=new_window").unwrap();

        assert_eq!(set.chain_parent.as_ref().unwrap().trigger.to_string(), "b");
        assert!(set.get(unicode('a' as u32)).is_some_and(Value::is_leader));
        let a = leader(&set, unicode('a' as u32));
        assert_eq!(leaf(a, unicode('b' as u32)).action, Action::NewWindow);
    }

    #[test]
    fn set_multiple_leaves_under_leader_updates_chain_parent() {
        let mut set = Set::default();
        set.parse_and_put("a>b=new_window").unwrap();

        assert_eq!(set.chain_parent.as_ref().unwrap().trigger.to_string(), "b");

        set.parse_and_put("a>c=new_tab").unwrap();

        assert_eq!(set.chain_parent.as_ref().unwrap().trigger.to_string(), "c");
        let a = leader(&set, unicode('a' as u32));
        assert_eq!(leaf(a, unicode('c' as u32)).action, Action::NewTab);
    }

    #[test]
    fn set_sequence_unbind_clears_chain_parent() {
        let mut set = Set::default();
        set.parse_and_put("a>b=new_window").unwrap();
        assert!(set.chain_parent.is_some());

        set.parse_and_put("a>b=unbind").unwrap();
        assert!(set.chain_parent.is_none());
    }

    #[test]
    fn set_sequence_unbind_with_remaining_leaves_clears_chain_parent() {
        let mut set = Set::default();
        set.parse_and_put("a>b=new_window").unwrap();
        set.parse_and_put("a>c=new_tab").unwrap();
        set.parse_and_put("a>b=unbind").unwrap();

        assert!(set.chain_parent.is_none());

        let a_entry = set.get(unicode('a' as u32)).unwrap();
        assert!(a_entry.is_leader());
        let inner = a_entry.as_leader().unwrap();
        assert!(inner.get(unicode('c' as u32)).is_some());
    }

    #[test]
    fn set_direct_remove_clears_chain_parent() {
        let mut set = Set::default();
        set.put(unicode('a' as u32), Action::NewWindow);
        assert!(set.chain_parent.is_some());

        set.remove(unicode('a' as u32));
        assert!(set.chain_parent.is_none());
    }

    #[test]
    fn set_invalid_format_preserves_chain_parent() {
        let mut set = Set::default();
        set.parse_and_put("a=new_window").unwrap();
        let before = set.chain_parent.clone();

        assert_eq!(
            set.parse_and_put("a=invalid_action_xyz").unwrap_err(),
            Error::InvalidAction
        );

        assert_eq!(set.chain_parent, before);
    }

    #[test]
    fn set_clone_produces_null_chain_parent() {
        let mut set = Set::default();
        set.parse_and_put("a=new_window").unwrap();
        assert!(set.chain_parent.is_some());

        let cloned = set.clone();

        assert!(cloned.chain_parent.is_none());
        assert!(cloned.get(unicode('a' as u32)).is_some());
    }

    #[test]
    fn set_clone_with_leaf_chained() {
        let mut set = Set::default();
        set.parse_and_put("a=new_window").unwrap();
        set.parse_and_put("chain=new_tab").unwrap();

        let entry = chained(&set, unicode('a' as u32));
        assert_eq!(entry.actions.len(), 2);

        let cloned = set.clone();
        let cloned_entry = chained(&cloned, unicode('a' as u32));
        assert_eq!(cloned_entry.actions.len(), 2);
        assert_eq!(cloned_entry.actions[0], Action::NewWindow);
        assert_eq!(cloned_entry.actions[1], Action::NewTab);
    }

    #[test]
    fn set_clone_with_leaf_chained_containing_allocated_data() {
        let mut set = Set::default();
        set.parse_and_put("a=text:hello").unwrap();
        set.parse_and_put("chain=text:world").unwrap();

        let entry = chained(&set, unicode('a' as u32));
        let cloned = set.clone();
        let cloned_entry = chained(&cloned, unicode('a' as u32));

        assert_eq!(entry.actions[0], Action::Text("hello".to_string()));
        assert_eq!(entry.actions[1], Action::Text("world".to_string()));
        assert_eq!(cloned_entry.actions[0], entry.actions[0]);
        assert_eq!(cloned_entry.actions[1], entry.actions[1]);

        let (Action::Text(original), Action::Text(copied)) =
            (&entry.actions[0], &cloned_entry.actions[0])
        else {
            panic!("expected text actions");
        };
        assert_ne!(original.as_ptr(), copied.as_ptr());
    }

    #[test]
    fn set_parse_and_put_sequence() {
        let mut set = Set::default();
        set.parse_and_put("a>b=new_window").unwrap();

        let a = leader(&set, unicode('a' as u32));
        let b = leaf(a, unicode('b' as u32));
        assert_eq!(b.action, Action::NewWindow);
        assert_eq!(b.flags, Flags::default());
    }

    #[test]
    fn set_parse_and_put_sequence_with_two_actions() {
        let mut set = Set::default();
        set.parse_and_put("a>b=new_window").unwrap();
        set.parse_and_put("a>c=new_tab").unwrap();

        let a = leader(&set, unicode('a' as u32));
        assert_eq!(leaf(a, unicode('b' as u32)).action, Action::NewWindow);
        assert_eq!(leaf(a, unicode('c' as u32)).action, Action::NewTab);
    }

    #[test]
    fn set_parse_and_put_overwrite_sequence() {
        let mut set = Set::default();
        set.parse_and_put("a>b=new_tab").unwrap();
        set.parse_and_put("a>b=new_window").unwrap();

        let a = leader(&set, unicode('a' as u32));
        assert_eq!(leaf(a, unicode('b' as u32)).action, Action::NewWindow);
    }

    #[test]
    fn set_parse_and_put_overwrite_leader() {
        let mut set = Set::default();
        set.parse_and_put("a=new_tab").unwrap();
        set.parse_and_put("a>b=new_window").unwrap();

        let a = leader(&set, unicode('a' as u32));
        assert_eq!(leaf(a, unicode('b' as u32)).action, Action::NewWindow);
    }

    #[test]
    fn set_parse_and_put_unbind_sequence_unbinds_leader() {
        let mut set = Set::default();
        set.parse_and_put("a>b=new_window").unwrap();
        set.parse_and_put("a>b=unbind").unwrap();

        assert!(set.get(unicode('a' as u32)).is_none());
    }

    #[test]
    fn set_parse_and_put_unbind_sequence_unbinds_leader_if_not_set() {
        let mut set = Set::default();
        set.parse_and_put("a>b=unbind").unwrap();

        assert!(set.get(unicode('a' as u32)).is_none());
    }

    #[test]
    fn set_parse_and_put_sequence_preserves_reverse_mapping() {
        let mut set = Set::default();
        set.parse_and_put("a=new_window").unwrap();
        set.parse_and_put("ctrl+a>b=new_window").unwrap();

        assert_eq!(
            set.get_trigger(&Action::NewWindow),
            Some(unicode('a' as u32))
        );
    }

    #[test]
    fn set_put_overwrites_sequence() {
        let mut set = Set::default();
        set.parse_and_put("ctrl+a>b=new_window").unwrap();
        set.put(
            unicode_mods(
                'a' as u32,
                Mods {
                    ctrl: true,
                    ..Mods::default()
                },
            ),
            Action::NewWindow,
        );

        assert_eq!(
            set.get_trigger(&Action::NewWindow),
            Some(unicode_mods(
                'a' as u32,
                Mods {
                    ctrl: true,
                    ..Mods::default()
                }
            ))
        );
    }

    #[test]
    fn set_maintains_reverse_mapping() {
        let mut set = Set::default();
        set.put(unicode('a' as u32), Action::NewWindow);
        assert_eq!(
            set.get_trigger(&Action::NewWindow),
            Some(unicode('a' as u32))
        );

        set.put(unicode('b' as u32), Action::NewWindow);
        assert_eq!(
            set.get_trigger(&Action::NewWindow),
            Some(unicode('b' as u32))
        );

        set.remove(unicode('b' as u32));
        assert_eq!(
            set.get_trigger(&Action::NewWindow),
            Some(unicode('a' as u32))
        );
    }

    #[test]
    fn set_performable_is_not_part_of_reverse_mappings() {
        let mut set = Set::default();
        set.put(unicode('a' as u32), Action::NewWindow);
        assert_eq!(
            set.get_trigger(&Action::NewWindow),
            Some(unicode('a' as u32))
        );

        set.put_flags(
            unicode('b' as u32),
            Action::NewWindow,
            Flags {
                performable: true,
                ..Flags::default()
            },
        );
        assert_eq!(
            set.get_trigger(&Action::NewWindow),
            Some(unicode('a' as u32))
        );

        set.remove(unicode('b' as u32));
        assert_eq!(
            set.get_trigger(&Action::NewWindow),
            Some(unicode('a' as u32))
        );
    }

    #[test]
    fn set_overriding_a_mapping_updates_reverse() {
        let mut set = Set::default();
        set.put(unicode('a' as u32), Action::NewWindow);
        assert_eq!(
            set.get_trigger(&Action::NewWindow),
            Some(unicode('a' as u32))
        );

        set.put(unicode('a' as u32), Action::NewTab);
        assert!(set.get_trigger(&Action::NewWindow).is_none());
    }

    #[test]
    fn set_consumed_state() {
        let mut set = Set::default();
        set.put(unicode('a' as u32), Action::NewWindow);
        assert!(leaf(&set, unicode('a' as u32)).flags.consumed);

        set.put_flags(
            unicode('a' as u32),
            Action::NewWindow,
            Flags {
                consumed: false,
                ..Flags::default()
            },
        );
        assert!(!leaf(&set, unicode('a' as u32)).flags.consumed);

        set.put(unicode('a' as u32), Action::NewWindow);
        assert!(leaf(&set, unicode('a' as u32)).flags.consumed);
    }

    #[test]
    fn set_parse_and_put_chain() {
        let mut set = Set::default();
        set.parse_and_put("a=new_window").unwrap();
        set.parse_and_put("chain=new_tab").unwrap();

        let entry = chained(&set, unicode('a' as u32));
        assert_eq!(entry.actions.len(), 2);
        assert_eq!(entry.actions[0], Action::NewWindow);
        assert_eq!(entry.actions[1], Action::NewTab);

        assert!(set.get_trigger(&Action::NewWindow).is_none());
    }

    #[test]
    fn set_parse_and_put_chain_without_parent_is_error() {
        let mut set = Set::default();
        assert_eq!(
            set.parse_and_put("chain=new_tab").unwrap_err(),
            Error::InvalidFormat
        );
    }

    #[test]
    fn set_parse_and_put_chain_multiple_times() {
        let mut set = Set::default();
        set.parse_and_put("a=new_window").unwrap();
        set.parse_and_put("chain=new_tab").unwrap();
        set.parse_and_put("chain=close_surface").unwrap();

        let entry = chained(&set, unicode('a' as u32));
        assert_eq!(entry.actions.len(), 3);
        assert_eq!(entry.actions[0], Action::NewWindow);
        assert_eq!(entry.actions[1], Action::NewTab);
        assert_eq!(entry.actions[2], Action::CloseSurface);
    }

    #[test]
    fn set_parse_and_put_chain_preserves_flags() {
        let mut set = Set::default();
        set.parse_and_put("unconsumed:a=new_window").unwrap();
        set.parse_and_put("chain=new_tab").unwrap();

        let entry = chained(&set, unicode('a' as u32));
        assert!(!entry.flags.consumed);
        assert_eq!(entry.actions.len(), 2);
    }

    #[test]
    fn set_parse_and_put_chain_after_unbind_is_error() {
        let mut set = Set::default();
        set.parse_and_put("a=new_window").unwrap();
        set.parse_and_put("a=unbind").unwrap();

        assert_eq!(
            set.parse_and_put("chain=new_tab").unwrap_err(),
            Error::InvalidFormat
        );
    }

    #[test]
    fn set_parse_and_put_chain_on_sequence() {
        let mut set = Set::default();
        set.parse_and_put("a>b=new_window").unwrap();
        set.parse_and_put("chain=new_tab").unwrap();

        let a = leader(&set, unicode('a' as u32));
        let entry = chained(a, unicode('b' as u32));
        assert_eq!(entry.actions.len(), 2);
        assert_eq!(entry.actions[0], Action::NewWindow);
        assert_eq!(entry.actions[1], Action::NewTab);
    }

    #[test]
    fn set_parse_and_put_chain_with_unbind_is_error() {
        let mut set = Set::default();
        set.parse_and_put("a=new_window").unwrap();

        assert_eq!(
            set.parse_and_put("chain=unbind").unwrap_err(),
            Error::InvalidFormat
        );

        assert_eq!(leaf(&set, unicode('a' as u32)).action, Action::NewWindow);
    }

    #[test]
    fn set_get_event_physical() {
        let mut set = Set::default();
        set.parse_and_put("ctrl+quote=new_window").unwrap();

        {
            let event = KeyEvent {
                key: Key::Quote,
                mods: Mods {
                    ctrl: true,
                    ..Mods::default()
                },
                ..KeyEvent::default()
            };
            let value = set.get_event(&event).unwrap();
            assert_eq!(value.as_leaf().unwrap().action, Action::NewWindow);
        }

        {
            let event = KeyEvent {
                key: Key::KeyA,
                mods: Mods {
                    ctrl: true,
                    ..Mods::default()
                },
                utf8: "'",
                unshifted_codepoint: '\'' as u32,
                ..KeyEvent::default()
            };
            assert!(set.get_event(&event).is_none());
        }
    }

    #[test]
    fn set_get_event_codepoint() {
        let mut set = Set::default();
        set.parse_and_put("ctrl+'=new_window").unwrap();

        {
            let event = KeyEvent {
                key: Key::KeyA,
                mods: Mods {
                    ctrl: true,
                    ..Mods::default()
                },
                utf8: "",
                unshifted_codepoint: '\'' as u32,
                ..KeyEvent::default()
            };
            assert_eq!(
                set.get_event(&event).unwrap().as_leaf().unwrap().action,
                Action::NewWindow
            );
        }

        {
            let event = KeyEvent {
                key: Key::KeyA,
                mods: Mods {
                    ctrl: true,
                    ..Mods::default()
                },
                utf8: "'",
                ..KeyEvent::default()
            };
            assert_eq!(
                set.get_event(&event).unwrap().as_leaf().unwrap().action,
                Action::NewWindow
            );
        }

        {
            let event = KeyEvent {
                key: Key::KeyA,
                mods: Mods {
                    ctrl: true,
                    ..Mods::default()
                },
                ..KeyEvent::default()
            };
            assert!(set.get_event(&event).is_none());
        }
    }

    #[test]
    fn set_get_event_codepoint_case_folding() {
        let mut set = Set::default();
        set.parse_and_put("ctrl+A=new_window").unwrap();

        {
            let event = KeyEvent {
                key: Key::KeyJ,
                mods: Mods {
                    ctrl: true,
                    ..Mods::default()
                },
                utf8: "",
                unshifted_codepoint: 'a' as u32,
                ..KeyEvent::default()
            };
            assert_eq!(
                set.get_event(&event).unwrap().as_leaf().unwrap().action,
                Action::NewWindow
            );
        }

        {
            let event = KeyEvent {
                key: Key::KeyA,
                mods: Mods {
                    ctrl: true,
                    ..Mods::default()
                },
                utf8: "",
                unshifted_codepoint: 'A' as u32,
                ..KeyEvent::default()
            };
            assert_eq!(
                set.get_event(&event).unwrap().as_leaf().unwrap().action,
                Action::NewWindow
            );
        }

        {
            let event = KeyEvent {
                key: Key::KeyJ,
                mods: Mods {
                    ctrl: true,
                    ..Mods::default()
                },
                ..KeyEvent::default()
            };
            assert!(set.get_event(&event).is_none());
        }
    }

    #[test]
    fn set_get_event_catch_all_fallback() {
        let mut set = Set::default();
        set.parse_and_put("catch_all=ignore").unwrap();

        {
            let event = KeyEvent {
                key: Key::KeyA,
                ..KeyEvent::default()
            };
            assert_eq!(
                set.get_event(&event).unwrap().as_leaf().unwrap().action,
                Action::Ignore
            );
        }

        {
            let event = KeyEvent {
                key: Key::KeyA,
                mods: Mods {
                    ctrl: true,
                    ..Mods::default()
                },
                ..KeyEvent::default()
            };
            assert_eq!(
                set.get_event(&event).unwrap().as_leaf().unwrap().action,
                Action::Ignore
            );
        }

        set.parse_and_put("ctrl+b=new_window").unwrap();
        {
            let event = KeyEvent {
                key: Key::KeyB,
                mods: Mods {
                    ctrl: true,
                    ..Mods::default()
                },
                unshifted_codepoint: 'b' as u32,
                ..KeyEvent::default()
            };
            assert_eq!(
                set.get_event(&event).unwrap().as_leaf().unwrap().action,
                Action::NewWindow
            );
        }
    }

    #[test]
    fn set_get_event_catch_all_with_modifiers() {
        let mut set = Set::default();
        set.parse_and_put("ctrl+catch_all=close_surface").unwrap();
        set.parse_and_put("catch_all=ignore").unwrap();

        {
            let event = KeyEvent {
                key: Key::KeyA,
                mods: Mods {
                    ctrl: true,
                    ..Mods::default()
                },
                ..KeyEvent::default()
            };
            assert_eq!(
                set.get_event(&event).unwrap().as_leaf().unwrap().action,
                Action::CloseSurface
            );
        }

        {
            let event = KeyEvent {
                key: Key::KeyA,
                ..KeyEvent::default()
            };
            assert_eq!(
                set.get_event(&event).unwrap().as_leaf().unwrap().action,
                Action::Ignore
            );
        }

        {
            let event = KeyEvent {
                key: Key::KeyA,
                mods: Mods {
                    alt: true,
                    ..Mods::default()
                },
                ..KeyEvent::default()
            };
            assert_eq!(
                set.get_event(&event).unwrap().as_leaf().unwrap().action,
                Action::Ignore
            );
        }
    }

    #[test]
    fn action_clone() {
        {
            let action = Action::Ignore;
            let cloned = action.clone();
            assert_eq!(cloned, Action::Ignore);
            assert_eq!(action, Action::Ignore);
        }

        {
            let action = Action::Text("foo".to_string());
            let cloned = action.clone();
            assert_eq!(cloned, Action::Text("foo".to_string()));
            assert_eq!(action, Action::Text("foo".to_string()));
        }
    }

    #[test]
    fn parse_increase_font_size() {
        let binding = parse_single("a=increase_font_size:1.5").unwrap();
        assert_eq!(binding.action, Action::IncreaseFontSize(ActionFloat(1.5)));
    }

    #[test]
    fn parse_decrease_font_size() {
        let binding = parse_single("a=decrease_font_size:2.5").unwrap();
        assert_eq!(binding.action, Action::DecreaseFontSize(ActionFloat(2.5)));
    }

    #[test]
    fn parse_reset_font_size() {
        let binding = parse_single("a=reset_font_size").unwrap();
        assert_eq!(binding.action, Action::ResetFontSize);
    }

    #[test]
    fn parse_set_font_size() {
        let binding = parse_single("a=set_font_size:13.5").unwrap();
        assert_eq!(binding.action, Action::SetFontSize(ActionFloat(13.5)));
    }

    #[test]
    fn parse_copy_to_clipboard_default() {
        let binding = parse_single("a=copy_to_clipboard").unwrap();
        assert_eq!(
            binding.action,
            Action::CopyToClipboard(CopyToClipboard::Mixed)
        );
    }

    #[test]
    fn parse_copy_to_clipboard_explicit() {
        let binding = parse_single("a=copy_to_clipboard:html").unwrap();
        assert_eq!(
            binding.action,
            Action::CopyToClipboard(CopyToClipboard::Html)
        );
    }

    #[test]
    fn parse_write_screen_file_no_format() {
        let binding = parse_single("a=write_screen_file:copy").unwrap();
        assert_eq!(binding.action, Action::WriteScreenFile(WriteScreen::COPY));
    }

    #[test]
    fn parse_write_screen_file_format() {
        let binding = parse_single("a=write_screen_file:copy,html").unwrap();
        assert_eq!(
            binding.action,
            Action::WriteScreenFile(WriteScreen {
                action: WriteScreenAction::Copy,
                emit: WriteScreenFormat::Html,
            })
        );
    }

    #[test]
    fn parse_write_screen_file_format_as_string() {
        let binding = parse_single("a=write_screen_file:copy,html").unwrap();
        assert_eq!(binding.action.to_string(), "write_screen_file:copy,html");
    }

    #[test]
    fn parse_write_screen_file_invalid() {
        for input in [
            "a=write_screen_file:",
            "a=write_screen_file:,",
            "a=write_screen_file:copy,",
            "a=write_screen_file:copy,html,extra",
        ] {
            assert_eq!(
                parse_single(input).unwrap_err(),
                ParseSingleError::InvalidFormat,
                "input: {input}"
            );
        }
    }

    #[test]
    fn action_format() {
        let action = Action::Text("👻Ghostty'\"".to_string());
        let formatted = action.to_string();
        let parsed = Action::parse(&formatted).unwrap();
        assert_eq!(action, parsed);
    }

    #[test]
    fn action_format_set_title() {
        let action = Action::SetTabTitle("foo bar".to_string());
        assert_eq!(action.to_string(), "set_tab_title:foo bar");
    }

    #[test]
    fn set_append_chain_with_no_parent_returns_error() {
        let mut set = Set::default();
        assert_eq!(
            set.append_chain(Action::NewTab).unwrap_err(),
            AppendChainError::NoChainParent
        );
    }

    #[test]
    fn set_append_chain_after_put_converts_to_leaf_chained() {
        let mut set = Set::default();
        set.put(unicode('a' as u32), Action::NewWindow);
        set.append_chain(Action::NewTab).unwrap();

        let entry = chained(&set, unicode('a' as u32));
        assert_eq!(entry.actions.len(), 2);
        assert_eq!(entry.actions[0], Action::NewWindow);
        assert_eq!(entry.actions[1], Action::NewTab);
    }

    #[test]
    fn set_append_chain_after_put_flags_preserves_flags() {
        let mut set = Set::default();
        set.put_flags(
            unicode('a' as u32),
            Action::NewWindow,
            Flags {
                consumed: false,
                ..Flags::default()
            },
        );
        set.append_chain(Action::NewTab).unwrap();

        let entry = chained(&set, unicode('a' as u32));
        assert!(!entry.flags.consumed);
        assert_eq!(entry.actions.len(), 2);
        assert_eq!(entry.actions[0], Action::NewWindow);
        assert_eq!(entry.actions[1], Action::NewTab);
    }

    #[test]
    fn set_append_chain_multiple_times() {
        let mut set = Set::default();
        set.put(unicode('a' as u32), Action::NewWindow);
        set.append_chain(Action::NewTab).unwrap();
        set.append_chain(Action::CloseSurface).unwrap();

        let entry = chained(&set, unicode('a' as u32));
        assert_eq!(entry.actions.len(), 3);
        assert_eq!(entry.actions[0], Action::NewWindow);
        assert_eq!(entry.actions[1], Action::NewTab);
        assert_eq!(entry.actions[2], Action::CloseSurface);
    }

    #[test]
    fn set_append_chain_removes_reverse_mapping() {
        let mut set = Set::default();
        set.put(unicode('a' as u32), Action::NewWindow);
        assert!(set.get_trigger(&Action::NewWindow).is_some());

        set.append_chain(Action::NewTab).unwrap();
        assert!(set.get_trigger(&Action::NewWindow).is_none());
    }

    #[test]
    fn set_append_chain_with_performable_does_not_affect_reverse_mapping() {
        let mut set = Set::default();
        set.put(unicode('b' as u32), Action::NewWindow);
        assert!(set.get_trigger(&Action::NewWindow).is_some());

        set.put_flags(
            unicode('a' as u32),
            Action::CloseSurface,
            Flags {
                performable: true,
                ..Flags::default()
            },
        );
        assert!(set.get_trigger(&Action::CloseSurface).is_none());

        set.append_chain(Action::NewTab).unwrap();
        assert!(set.get_trigger(&Action::NewWindow).is_some());
    }

    #[test]
    fn set_append_chain_restores_next_valid_reverse_mapping() {
        let mut set = Set::default();
        set.put(unicode('a' as u32), Action::NewWindow);
        set.put(unicode('b' as u32), Action::NewWindow);

        assert_eq!(
            set.get_trigger(&Action::NewWindow),
            Some(unicode('b' as u32))
        );

        set.append_chain(Action::NewTab).unwrap();

        assert_eq!(
            set.get_trigger(&Action::NewWindow),
            Some(unicode('a' as u32))
        );
    }
}
