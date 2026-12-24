//! Named keybinding actions for command-line discovery.
//!
//! This is a port of `src/input/command.zig`.
//!
//! # Divergence from Ghostty
//!
//! - The `i18n` layer is not ported. Upstream command titles and descriptions
//!   are marked for translation with `i18n.N_`; here the English source
//!   strings are stored directly and [`Command::translated`] is an identity
//!   clone.
//! - The libghostty C ABI mirror (`Command.C`, `comptimeCval`, and `cval`) is
//!   omitted. There is no C API in Teal's input layer.
//! - Upstream builds `defaults` at comptime by iterating the action tag enum
//!   and calling a per-action switch. Rust has no equivalent reflection, so
//!   [`defaults`] is built once at runtime with [`std::sync::OnceLock`] from a
//!   flattened table containing the same entries, then sorted with the same
//!   case-insensitive title ordering. The table is still a process-wide
//!   `&'static [Command]`.
//! - `title` and `description` are plain `&'static str` rather than
//!   null-terminated slices. Actions and [`Command`] are owned values, so
//!   [`Command`] is `Clone` rather than allocator-aware.
//! - The upstream `command defaults` test is ported. The `defaultsC` length
//!   assertion is omitted with the C mirror.

use std::cmp::Ordering;
use std::sync::OnceLock;

use crate::input::binding::{
    Action, CloseTabMode, CopyToClipboard, GotoWindow, InspectorMode, NavigateSearch, OpenConfig,
    SplitDirection, SplitFocusDirection, WindowTheme, WriteScreen, WriteScreenAction,
    WriteScreenFormat,
};

/// A named binding action listed by the API action catalog.
///
/// Every command is associated with a normal binding action, so it can also be
/// mapped with a traditional `keybind` configuration entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Command {
    pub action: Action,
    pub title: &'static str,
    pub description: &'static str,
}

impl Command {
    /// Compare two commands for equality.
    pub fn equal(&self, other: &Self) -> bool {
        self == other
    }

    /// Return a translated command. Translation is not ported, so this is an
    /// identity operation.
    pub fn translated(&self) -> Self {
        self.clone()
    }

    /// Comparison function for sorting commands by title, ignoring ASCII
    /// case.
    pub fn less_than(lhs: &Self, rhs: &Self) -> bool {
        ascii_order_ignore_case(lhs.title, rhs.title) == Ordering::Less
    }

    /// Total ordering used by [`Command::less_than`].
    pub fn compare(lhs: &Self, rhs: &Self) -> Ordering {
        ascii_order_ignore_case(lhs.title, rhs.title)
    }
}

/// The default command table.
///
/// The table is sorted by title using [`Command::less_than`], matching the
/// order produced by upstream `std.mem.sortUnstable`.
pub fn defaults() -> &'static [Command] {
    static DEFAULTS: OnceLock<Vec<Command>> = OnceLock::new();
    DEFAULTS.get_or_init(build_defaults)
}

fn build_defaults() -> Vec<Command> {
    let mut result = Vec::new();

    macro_rules! command {
        ($action:expr, $title:literal, $description:literal) => {
            result.push(Command {
                action: $action,
                title: $title,
                description: $description,
            });
        };
    }

    command!(
        Action::Reset,
        "Reset Terminal",
        "Reset the terminal to a clean state."
    );

    command!(
        Action::CopyToClipboard(CopyToClipboard::Mixed),
        "Copy to Clipboard",
        "Copy the selected text to the clipboard in both plain and styled formats."
    );
    command!(
        Action::CopyToClipboard(CopyToClipboard::Plain),
        "Copy Selection as Plain Text to Clipboard",
        "Copy the selected text as plain text to the clipboard."
    );
    command!(
        Action::CopyToClipboard(CopyToClipboard::Vt),
        "Copy Selection as ANSI Sequences to Clipboard",
        "Copy the selected text as ANSI escape sequences to the clipboard."
    );
    command!(
        Action::CopyToClipboard(CopyToClipboard::Html),
        "Copy Selection as HTML to Clipboard",
        "Copy the selected text as HTML to the clipboard."
    );

    command!(
        Action::CopyUrlToClipboard,
        "Copy Link Target to Clipboard",
        "Copy the URL or path under the pointer to the clipboard."
    );

    command!(
        Action::CopyTitleToClipboard,
        "Copy Terminal Title to Clipboard",
        "Copy the terminal title to the clipboard. If the terminal title is not set this has no effect."
    );

    command!(
        Action::PasteFromClipboard,
        "Paste from Clipboard",
        "Paste the contents of the main clipboard."
    );

    command!(
        Action::PasteFromSelection,
        "Paste from Selection",
        "Paste the contents of the selection clipboard."
    );

    command!(
        Action::PasteImagePath,
        "Paste Clipboard Image as Path",
        "Save the clipboard image as a temporary PNG and paste its local path."
    );

    command!(
        Action::StartSearch,
        "Start Search",
        "Start a search if one isn't already active."
    );

    command!(
        Action::SearchSelection,
        "Search Selection",
        "Start a search for the current text selection."
    );

    command!(
        Action::EndSearch,
        "End Search",
        "End the current search if any and hide any GUI elements."
    );

    command!(
        Action::NavigateSearch(NavigateSearch::Next),
        "Next Search Result",
        "Navigate to the next search result, if any."
    );
    command!(
        Action::NavigateSearch(NavigateSearch::Previous),
        "Previous Search Result",
        "Navigate to the previous search result, if any."
    );

    command!(
        Action::IncreaseFontSize(1.0.into()),
        "Increase Font Size",
        "Increase the font size by 1 logical pixel."
    );

    command!(
        Action::DecreaseFontSize(1.0.into()),
        "Decrease Font Size",
        "Decrease the font size by 1 logical pixel."
    );

    command!(
        Action::ResetFontSize,
        "Reset Font Size",
        "Reset the font size to the default."
    );

    command!(
        Action::ClearScreen,
        "Clear Screen",
        "Clear the screen and scrollback."
    );

    command!(
        Action::SelectAll,
        "Select All",
        "Select all text on the screen."
    );

    command!(
        Action::ScrollToTop,
        "Scroll to Top",
        "Scroll to the top of the screen."
    );

    command!(
        Action::ScrollToBottom,
        "Scroll to Bottom",
        "Scroll to the bottom of the screen."
    );

    command!(
        Action::ScrollToSelection,
        "Scroll to Selection",
        "Scroll to the selected text."
    );

    command!(
        Action::ScrollPageUp,
        "Scroll Page Up",
        "Scroll the screen up by a page."
    );

    command!(
        Action::ScrollPageDown,
        "Scroll Page Down",
        "Scroll the screen down by a page."
    );

    command!(
        Action::WriteScreenFile(WriteScreen::COPY),
        "Copy Screen to Temporary File and Copy Path",
        "Copy the screen contents to a temporary file and copy the path to the clipboard."
    );
    command!(
        Action::WriteScreenFile(WriteScreen::PASTE),
        "Copy Screen to Temporary File and Paste Path",
        "Copy the screen contents to a temporary file and paste the path to the file."
    );
    command!(
        Action::WriteScreenFile(WriteScreen::OPEN),
        "Copy Screen to Temporary File and Open",
        "Copy the screen contents to a temporary file and open it."
    );

    command!(
        Action::WriteScreenFile(WriteScreen {
            action: WriteScreenAction::Copy,
            emit: WriteScreenFormat::Html,
        }),
        "Copy Screen as HTML to Temporary File and Copy Path",
        "Copy the screen contents as HTML to a temporary file and copy the path to the clipboard."
    );
    command!(
        Action::WriteScreenFile(WriteScreen {
            action: WriteScreenAction::Paste,
            emit: WriteScreenFormat::Html,
        }),
        "Copy Screen as HTML to Temporary File and Paste Path",
        "Copy the screen contents as HTML to a temporary file and paste the path to the file."
    );
    command!(
        Action::WriteScreenFile(WriteScreen {
            action: WriteScreenAction::Open,
            emit: WriteScreenFormat::Html,
        }),
        "Copy Screen as HTML to Temporary File and Open",
        "Copy the screen contents as HTML to a temporary file and open it."
    );

    command!(
        Action::WriteScreenFile(WriteScreen {
            action: WriteScreenAction::Copy,
            emit: WriteScreenFormat::Vt,
        }),
        "Copy Screen as ANSI Sequences to Temporary File and Copy Path",
        "Copy the screen contents as ANSI escape sequences to a temporary file and copy the path to the clipboard."
    );
    command!(
        Action::WriteScreenFile(WriteScreen {
            action: WriteScreenAction::Paste,
            emit: WriteScreenFormat::Vt,
        }),
        "Copy Screen as ANSI Sequences to Temporary File and Paste Path",
        "Copy the screen contents as ANSI escape sequences to a temporary file and paste the path to the file."
    );
    command!(
        Action::WriteScreenFile(WriteScreen {
            action: WriteScreenAction::Open,
            emit: WriteScreenFormat::Vt,
        }),
        "Copy Screen as ANSI Sequences to Temporary File and Open",
        "Copy the screen contents as ANSI escape sequences to a temporary file and open it."
    );

    command!(
        Action::WriteSelectionFile(WriteScreen::COPY),
        "Copy Selection to Temporary File and Copy Path",
        "Copy the selection contents to a temporary file and copy the path to the clipboard."
    );
    command!(
        Action::WriteSelectionFile(WriteScreen::PASTE),
        "Copy Selection to Temporary File and Paste Path",
        "Copy the selection contents to a temporary file and paste the path to the file."
    );
    command!(
        Action::WriteSelectionFile(WriteScreen::OPEN),
        "Copy Selection to Temporary File and Open",
        "Copy the selection contents to a temporary file and open it."
    );

    command!(
        Action::WriteSelectionFile(WriteScreen {
            action: WriteScreenAction::Copy,
            emit: WriteScreenFormat::Html,
        }),
        "Copy Selection as HTML to Temporary File and Copy Path",
        "Copy the selection contents as HTML to a temporary file and copy the path to the clipboard."
    );
    command!(
        Action::WriteSelectionFile(WriteScreen {
            action: WriteScreenAction::Paste,
            emit: WriteScreenFormat::Html,
        }),
        "Copy Selection as HTML to Temporary File and Paste Path",
        "Copy the selection contents as HTML to a temporary file and paste the path to the file."
    );
    command!(
        Action::WriteSelectionFile(WriteScreen {
            action: WriteScreenAction::Open,
            emit: WriteScreenFormat::Html,
        }),
        "Copy Selection as HTML to Temporary File and Open",
        "Copy the selection contents as HTML to a temporary file and open it."
    );

    command!(
        Action::WriteSelectionFile(WriteScreen {
            action: WriteScreenAction::Copy,
            emit: WriteScreenFormat::Vt,
        }),
        "Copy Selection as ANSI Sequences to Temporary File and Copy Path",
        "Copy the selection contents as ANSI escape sequences to a temporary file and copy the path to the clipboard."
    );
    command!(
        Action::WriteSelectionFile(WriteScreen {
            action: WriteScreenAction::Paste,
            emit: WriteScreenFormat::Vt,
        }),
        "Copy Selection as ANSI Sequences to Temporary File and Paste Path",
        "Copy the selection contents as ANSI escape sequences to a temporary file and paste the path to the file."
    );
    command!(
        Action::WriteSelectionFile(WriteScreen {
            action: WriteScreenAction::Open,
            emit: WriteScreenFormat::Vt,
        }),
        "Copy Selection as ANSI Sequences to Temporary File and Open",
        "Copy the selection contents as ANSI escape sequences to a temporary file and open it."
    );

    command!(Action::NewWindow, "New Window", "Open a new window.");

    command!(Action::NewTab, "New Tab", "Open a new tab.");
    command!(
        Action::PreviousTab,
        "Previous Tab",
        "Activate the previous tab."
    );
    command!(Action::NextTab, "Next Tab", "Activate the next tab.");
    command!(
        Action::LastAccessedTab,
        "Last Accessed Tab",
        "Return to the most recently used tab."
    );

    command!(
        Action::MoveTab(-1),
        "Move Tab Left",
        "Move the current tab to the left."
    );
    command!(
        Action::MoveTab(1),
        "Move Tab Right",
        "Move the current tab to the right."
    );

    command!(
        Action::MoveTabToNewWindow,
        "Move Tab to New Window",
        "Move the current tab to a new window."
    );

    command!(
        Action::ToggleTabOverview,
        "Toggle Tab Overview",
        "Toggle the tab overview."
    );

    command!(
        Action::PromptSurfaceTitle,
        "Change Terminal Title…",
        "Prompt for a new title for the current terminal."
    );

    command!(
        Action::PromptTabTitle,
        "Change Tab Title…",
        "Prompt for a new title for the current tab."
    );

    command!(
        Action::PromptWindowTitle,
        "Change Window Title…",
        "Prompt for a new title for the current window."
    );

    command!(
        Action::NewSplit(SplitDirection::Left),
        "Split Left",
        "Split the terminal to the left."
    );
    command!(
        Action::NewSplit(SplitDirection::Right),
        "Split Right",
        "Split the terminal to the right."
    );
    command!(
        Action::NewSplit(SplitDirection::Up),
        "Split Up",
        "Split the terminal up."
    );
    command!(
        Action::NewSplit(SplitDirection::Down),
        "Split Down",
        "Split the terminal down."
    );

    command!(
        Action::NewFloatingPane,
        "New Floating Terminal",
        "Open a floating terminal. Use new_floating_pane_profile:ID to select a profile."
    );
    command!(
        Action::ToggleFloat,
        "Toggle Floating",
        "Move the focused terminal between the grid and floating layer."
    );
    command!(
        Action::ToggleFloatFollow,
        "Toggle Float Follow",
        "Show the floating terminal on all tabs or just its own."
    );

    command!(
        Action::GotoSplit(SplitFocusDirection::Previous),
        "Focus Split: Previous",
        "Focus the previous split, if any."
    );
    command!(
        Action::GotoSplit(SplitFocusDirection::Next),
        "Focus Split: Next",
        "Focus the next split, if any."
    );
    command!(
        Action::GotoSplit(SplitFocusDirection::Left),
        "Focus Split: Left",
        "Focus the split to the left, if it exists."
    );
    command!(
        Action::GotoSplit(SplitFocusDirection::Right),
        "Focus Split: Right",
        "Focus the split to the right, if it exists."
    );
    command!(
        Action::GotoSplit(SplitFocusDirection::Up),
        "Focus Split: Up",
        "Focus the split above, if it exists."
    );
    command!(
        Action::GotoSplit(SplitFocusDirection::Down),
        "Focus Split: Down",
        "Focus the split below, if it exists."
    );

    command!(
        Action::GotoWindow(GotoWindow::Previous),
        "Focus Window: Previous",
        "Focus the previous window, if any."
    );
    command!(
        Action::GotoWindow(GotoWindow::Next),
        "Focus Window: Next",
        "Focus the next window, if any."
    );

    command!(
        Action::ToggleSplitZoom,
        "Toggle Split Zoom",
        "Toggle the zoom state of the current split."
    );

    command!(
        Action::ToggleReadonly,
        "Toggle Read-Only Mode",
        "Toggle read-only mode for the current surface."
    );

    command!(
        Action::EqualizeSplits,
        "Equalize Splits",
        "Equalize the size of all splits."
    );

    command!(
        Action::ResetWindowSize,
        "Reset Window Size",
        "Reset the window size to the default."
    );

    command!(
        Action::Inspector(InspectorMode::Toggle),
        "Toggle Inspector",
        "Toggle the inspector."
    );

    command!(
        Action::ShowGtkInspector,
        "Show the GTK Inspector",
        "Show the GTK inspector."
    );

    command!(
        Action::ShowOnScreenKeyboard,
        "Show On-Screen Keyboard",
        "Show the on-screen keyboard if present."
    );

    command!(
        Action::EditSessions(None),
        "Edit Session Names",
        "Edit the focused host's session names in a local action terminal."
    );
    command!(
        Action::OpenConfig(OpenConfig::OsOpen),
        "Open Config Using OS editor",
        "Open the config file with the OS's default editor."
    );
    command!(
        Action::OpenConfig(OpenConfig::NewWindow),
        "Open Config in New Terminal Window",
        "Open the config file in a new window using $EDITOR or $VISUAL."
    );

    command!(
        Action::ReloadConfig,
        "Reload Config",
        "Reload the config file."
    );

    command!(
        Action::SetWindowTheme(WindowTheme::Config),
        "Switch to Configured Appearance",
        "Use the application appearance from the configuration."
    );
    command!(
        Action::SetWindowTheme(WindowTheme::System),
        "Switch to System Appearance",
        "Use the system application appearance for this session."
    );
    command!(
        Action::SetWindowTheme(WindowTheme::Light),
        "Switch to Light Appearance",
        "Use a light application appearance for this session."
    );
    command!(
        Action::SetWindowTheme(WindowTheme::Dark),
        "Switch to Dark Appearance",
        "Use a dark application appearance for this session."
    );

    command!(
        Action::CloseSurface,
        "Close Terminal",
        "Close the current terminal."
    );

    command!(
        Action::CloseTab(CloseTabMode::This),
        "Close Tab",
        "Close the current tab."
    );
    command!(
        Action::CloseTab(CloseTabMode::Other),
        "Close Other Tabs",
        "Close all tabs in this window except the current one."
    );
    command!(
        Action::CloseTab(CloseTabMode::Right),
        "Close Tabs to the Right",
        "Close all tabs to the right of the current one."
    );

    command!(
        Action::CloseWindow,
        "Close Window",
        "Close the current window."
    );

    command!(
        Action::CloseAllWindows,
        "Close All Windows",
        "Close all windows."
    );

    command!(
        Action::ToggleMaximize,
        "Toggle Maximize",
        "Toggle the maximized state of the current window."
    );

    command!(
        Action::ToggleFullscreen,
        "Toggle Fullscreen",
        "Toggle the fullscreen state of the current window."
    );

    command!(
        Action::ToggleWindowDecorations,
        "Toggle Window Decorations",
        "Toggle the window decorations."
    );

    command!(
        Action::ToggleWindowFloatOnTop,
        "Toggle Float on Top",
        "Toggle the float on top state of the current window."
    );

    command!(
        Action::ToggleSecureInput,
        "Toggle Secure Input",
        "Toggle secure input mode."
    );

    command!(
        Action::ToggleMouseReporting,
        "Toggle Mouse Reporting",
        "Toggle whether mouse events are reported to terminal applications."
    );

    command!(
        Action::ToggleBackgroundOpacity,
        "Toggle Background Opacity",
        "Toggle the background opacity of a window that started transparent."
    );

    command!(
        Action::CheckForUpdates,
        "Check for Updates",
        "Check for updates to the application."
    );

    command!(Action::Undo, "Undo", "Undo the last action.");

    command!(Action::Redo, "Redo", "Redo the last undone action.");

    command!(Action::Quit, "Quit", "Quit the application.");

    // The remaining upstream actions intentionally have no default command
    // entries:
    //
    // - parameterized actions without obvious values: csi, esc, text, cursor_key,
    //   set_font_size, set_surface_title, set_tab_title, set_window_title,
    //   search, scroll_to_row, scroll_page_fractional, scroll_page_lines,
    //   adjust_selection, jump_to_prompt, write_scrollback_file, goto_tab,
    //   resize_split, activate_key_table, activate_key_table_once,
    //   deactivate_key_table, deactivate_all_key_tables, end_key_sequence,
    //   crash
    // - actions omitted from the list: toggle_quick_terminal, toggle_visibility, last_tab
    // - ignore and unbind.

    result.sort_unstable_by(Command::compare);
    result
}

/// Compare two strings byte-by-byte, folding ASCII uppercase to lowercase.
///
/// This matches Zig's `std.ascii.orderIgnoreCase`, which leaves non-ASCII
/// bytes untouched.
fn ascii_order_ignore_case(a: &str, b: &str) -> Ordering {
    let mut a_bytes = a.as_bytes().iter();
    let mut b_bytes = b.as_bytes().iter();

    loop {
        match (a_bytes.next(), b_bytes.next()) {
            (Some(a), Some(b)) => {
                let a = a.to_ascii_lowercase();
                let b = b.to_ascii_lowercase();
                match a.cmp(&b) {
                    Ordering::Equal => continue,
                    other => return other,
                }
            }
            (Some(_), None) => return Ordering::Greater,
            (None, Some(_)) => return Ordering::Less,
            (None, None) => return Ordering::Equal,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_defaults() {
        // Ensures the defaults table is analyzed and works.
        assert!(!defaults().is_empty());
    }

    #[test]
    fn cli_ids_round_trip() {
        for command in defaults() {
            let id = command.action.to_string();
            assert_eq!(Action::parse(&id), Ok(command.action.clone()), "{id}");
        }
    }
}
