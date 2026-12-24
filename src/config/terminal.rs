//! Terminal behavior configuration.
//!
//! This ports the terminal-facing fields of Ghostty's
//! `src/config/Config.zig`: scrollback, clipboard access, selection, mouse
//! click behavior, search colors, OSC reporting, and VT feature gates.
//!
//! # Divergence from Ghostty
//!
//! - `selection-word-chars` stores decoded codepoints directly. The Zig escape
//!   parser is reimplemented for the escapes the field documents.
//! - `scrollback-limit-bytes` keeps its upstream name rather than
//!   `scrollback-limit`, which is handled as a compatibility alias.
//! - Runtime behavior (actually trimming the clipboard, clearing selections,
//!   etc.) belongs to the terminal and app layers; this type only holds the
//!   configured values.

use super::color::{Color, TerminalColor};
use super::value::{Limit, ValueError, config_enum, flags_struct};

config_enum! {
    /// Whether a scrollbar is shown.
    ///
    /// Mirrors `Config.Scrollbar`.
    pub enum Scrollbar {
        /// Respect the system settings.
        #[default]
        System = "system",
        /// Never show a scrollbar.
        Never = "never",
    }
}

flags_struct! {
    /// When to scroll the terminal to the bottom.
    ///
    /// Mirrors `Config.ScrollToBottom`.
    pub struct ScrollToBottom {
        /// Scroll to the bottom when a keystroke is sent to the PTY.
        keystroke = "keystroke" : true,
        /// Scroll to the bottom when new output arrives.
        output = "output" : false,
    }
}

config_enum! {
    /// Modifier for opening the image under the pointer.
    pub enum ImageClick {
        #[default]
        Primary = "primary",
        Ctrl = "ctrl",
        Super = "super",
        CtrlShift = "ctrl-shift",
        Disabled = "disabled",
    }
}

config_enum! {
    /// Whether the running program can see the shift modifier with mouse
    /// events.
    ///
    /// Mirrors `Config.MouseShiftCapture`.
    pub enum MouseShiftCapture {
        /// Do not send shift; the program may override.
        #[default]
        False = "false",
        /// Send shift; the program may override.
        True = "true",
        /// Send shift; the program cannot override.
        Always = "always",
        /// Do not send shift; the program cannot override.
        Never = "never",
    }
}

config_enum! {
    /// Clipboard access for a program running in the terminal.
    ///
    /// Mirrors `Config.ClipboardAccess`.
    pub enum ClipboardAccess {
        /// Allow access.
        Allow = "allow",
        /// Deny access.
        #[default]
        Deny = "deny",
        /// Legacy spelling, treated like `deny`.
        Ask = "ask",
    }
}

config_enum! {
    /// Whether selected text is copied automatically.
    ///
    /// Mirrors `Config.CopyOnSelect`.
    pub enum CopyOnSelect {
        /// Do not copy automatically.
        #[default]
        None = "none",
        /// Copy to the selection clipboard.
        Primary = "primary",
        /// Copy to the system clipboard.
        Clipboard = "clipboard",
        /// Copy to both clipboards.
        Both = "both",
    }
}

config_enum! {
    /// The action performed by a right click.
    ///
    /// Mirrors `Config.RightClickAction`.
    pub enum RightClickAction {
        /// Do nothing.
        Ignore = "ignore",
        /// Paste the clipboard.
        Paste = "paste",
        /// Copy the selection.
        Copy = "copy",
        /// Copy the selection, or paste when nothing is selected.
        CopyOrPaste = "copy-or-paste",
        /// Show the context menu.
        #[default]
        ContextMenu = "context-menu",
    }
}

config_enum! {
    /// The action performed by a middle click.
    ///
    /// Mirrors `Config.MiddleClickAction`.
    pub enum MiddleClickAction {
        /// Paste the selection clipboard.
        #[default]
        PrimaryPaste = "primary-paste",
        /// Paste the system clipboard.
        ClipboardPaste = "clipboard-paste",
        /// Do nothing.
        Ignore = "ignore",
    }
}

config_enum! {
    /// The reporting format for OSC color queries.
    ///
    /// Mirrors `Config.OSCColorReportFormat`.
    pub enum OscColorReportFormat {
        /// Do not reply.
        None = "none",
        /// Reply with unscaled 8-bit components.
        EightBit = "8-bit",
        /// Reply with scaled 16-bit components.
        #[default]
        SixteenBit = "16-bit",
    }
}

flags_struct! {
    /// How DECRQCRA checksums are calculated.
    ///
    /// Mirrors `Config.XtChecksumExtension`.
    pub struct XtChecksumExtension {
        /// Report the negated sum.
        negate = "negate" : true,
        /// Include cell attributes.
        attributes = "attributes" : true,
        /// Omit plain spaces after the first cell.
        trim = "trim" : true,
        /// Count never-drawn cells as spaces.
        undrawn = "undrawn" : false,
        /// Use the full codepoint instead of the DEC 8-bit value.
        full = "full" : false,
    }
}

/// The default word boundary codepoints.
///
/// Mirrors `terminal.selection_codepoints.default_word_boundaries`. The null
/// codepoint is always included.
pub const DEFAULT_WORD_BOUNDARIES: [u32; 20] = [
    0,
    ' ' as u32,
    '\t' as u32,
    '\'' as u32,
    '"' as u32,
    0x2502,
    '`' as u32,
    '|' as u32,
    ':' as u32,
    ';' as u32,
    ',' as u32,
    '(' as u32,
    ')' as u32,
    '[' as u32,
    ']' as u32,
    '{' as u32,
    '}' as u32,
    '<' as u32,
    '>' as u32,
    '$' as u32,
];

/// Characters that end a word during selection.
///
/// Mirrors `Config.SelectionWordChars`. The null codepoint is always the first
/// entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectionWordChars {
    /// Boundary codepoints, including the leading null.
    pub codepoints: Vec<u32>,
}

impl Default for SelectionWordChars {
    fn default() -> Self {
        Self {
            codepoints: DEFAULT_WORD_BOUNDARIES.to_vec(),
        }
    }
}

impl SelectionWordChars {
    /// Parse a string literal into boundary codepoints.
    ///
    /// The value supports Zig string escapes for the characters that can
    /// appear in a configuration file, such as `\t`, `\\`, and `\u{2502}`.
    pub fn parse(&mut self, value: &str) -> Result<(), ValueError> {
        let mut codepoints = vec![0];
        codepoints.extend(CodepointIterator::new(value).collect::<Result<Vec<_>, _>>()?);
        self.codepoints = codepoints;
        Ok(())
    }
}

/// Iterate over a string literal, decoding Zig-style escapes.
struct CodepointIterator<'a> {
    bytes: &'a [u8],
    index: usize,
}

impl<'a> CodepointIterator<'a> {
    const fn new(input: &'a str) -> Self {
        Self {
            bytes: input.as_bytes(),
            index: 0,
        }
    }
}

impl Iterator for CodepointIterator<'_> {
    type Item = Result<u32, ValueError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.index >= self.bytes.len() {
            return None;
        }

        if self.bytes[self.index] != b'\\' {
            let rest = std::str::from_utf8(&self.bytes[self.index..]).ok()?;
            let ch = rest.chars().next()?;
            self.index += ch.len_utf8();
            return Some(Ok(ch as u32));
        }

        self.index += 1;
        if self.index >= self.bytes.len() {
            return Some(Err(ValueError::InvalidValue));
        }

        let byte = self.bytes[self.index];
        self.index += 1;
        match byte {
            b'n' => Some(Ok('\n' as u32)),
            b'r' => Some(Ok('\r' as u32)),
            b't' => Some(Ok('\t' as u32)),
            b'\\' => Some(Ok('\\' as u32)),
            b'\'' => Some(Ok('\'' as u32)),
            b'"' => Some(Ok('"' as u32)),
            b'x' => {
                let end = self.index.checked_add(2)?;
                let digits = self.bytes.get(self.index..end)?;
                let value = u8::from_str_radix(std::str::from_utf8(digits).ok()?, 16).ok()?;
                self.index = end;
                Some(Ok(u32::from(value)))
            }
            b'u' => {
                if self.bytes.get(self.index) != Some(&b'{') {
                    return Some(Err(ValueError::InvalidValue));
                }
                self.index += 1;
                let start = self.index;
                while self.bytes.get(self.index).is_some_and(|byte| *byte != b'}') {
                    self.index += 1;
                }
                if self.index >= self.bytes.len() {
                    return Some(Err(ValueError::InvalidValue));
                }
                let digits = std::str::from_utf8(&self.bytes[start..self.index]).ok()?;
                self.index += 1;
                match u32::from_str_radix(digits, 16) {
                    Ok(value) if value <= 0x10FFFF => Some(Ok(value)),
                    _ => Some(Err(ValueError::InvalidValue)),
                }
            }
            _ => Some(Err(ValueError::InvalidValue)),
        }
    }
}

/// Terminal behavior options.
#[derive(Debug, Clone, PartialEq)]
pub struct TerminalConfig {
    /// `scrollback-limit-bytes` (and the `scrollback-limit` alias).
    pub scrollback_limit_bytes: Limit,
    /// `scrollback-limit-lines`.
    pub scrollback_limit_lines: Limit,
    /// `scrollback-compression`.
    pub scrollback_compression: bool,
    /// `scrollbar`.
    pub scrollbar: Scrollbar,
    /// `scroll-to-bottom`.
    pub scroll_to_bottom: ScrollToBottom,
    /// `clipboard-read`.
    pub clipboard_read: ClipboardAccess,
    /// `clipboard-write`.
    pub clipboard_write: ClipboardAccess,
    /// `clipboard-write-limit-bytes`.
    pub clipboard_write_limit_bytes: Limit,
    /// `clipboard-trim-trailing-spaces`.
    pub clipboard_trim_trailing_spaces: bool,
    /// `clipboard-paste-protection`.
    pub clipboard_paste_protection: bool,
    /// `clipboard-paste-bracketed-safe`.
    pub clipboard_paste_bracketed_safe: bool,
    /// `copy-on-select`.
    pub copy_on_select: CopyOnSelect,
    /// `right-click-action`.
    pub right_click_action: RightClickAction,
    /// `middle-click-action`.
    pub middle_click_action: MiddleClickAction,
    /// `click-repeat-interval`, in milliseconds.
    pub click_repeat_interval: u32,
    /// `mouse-shift-capture`.
    pub mouse_shift_capture: MouseShiftCapture,
    /// `image-click`.
    pub image_click: ImageClick,
    /// `mouse-reporting`.
    pub mouse_reporting: bool,
    /// `selection-clear-on-typing`.
    pub selection_clear_on_typing: bool,
    /// `selection-clear-on-copy`.
    pub selection_clear_on_copy: bool,
    /// `selection-word-chars`.
    pub selection_word_chars: SelectionWordChars,
    /// `minimum-contrast`, clamped to `1.0..=21.0`.
    pub minimum_contrast: f64,
    /// `search-foreground`.
    pub search_foreground: TerminalColor,
    /// `search-background`.
    pub search_background: TerminalColor,
    /// `search-selected-foreground`.
    pub search_selected_foreground: TerminalColor,
    /// `search-selected-background`.
    pub search_selected_background: TerminalColor,
    /// `osc-color-report-format`.
    pub osc_color_report_format: OscColorReportFormat,
    /// `title-report`.
    pub title_report: bool,
    /// `image-storage-limit`, in bytes.
    pub image_storage_limit: u32,
    /// `abnormal-command-exit-runtime`, in milliseconds.
    pub abnormal_command_exit_runtime: u32,
    /// `wait-after-command`.
    pub wait_after_command: bool,
    /// `desktop-notifications`.
    pub desktop_notifications: bool,
    /// `progress-style`.
    pub progress_style: bool,
    /// `vt-kam-allowed`.
    pub vt_kam_allowed: bool,
    /// `vt-window-resize-allowed`.
    pub vt_window_resize_allowed: bool,
    /// `vt-xt-checksum-report`.
    pub vt_xt_checksum_report: bool,
    /// `vt-xt-checksum-extension`.
    pub vt_xt_checksum_extension: XtChecksumExtension,
    /// `term`, used for the `TERM` environment variable.
    pub term: String,
    /// `enquiry-response`, sent in reply to `ENQ`.
    pub enquiry_response: String,
}

impl Default for TerminalConfig {
    fn default() -> Self {
        Self {
            scrollback_limit_bytes: Limit::new(50_000_000),
            scrollback_limit_lines: Limit::unlimited(),
            scrollback_compression: true,
            scrollbar: Scrollbar::default(),
            scroll_to_bottom: ScrollToBottom::default(),
            clipboard_read: ClipboardAccess::Deny,
            clipboard_write: ClipboardAccess::Allow,
            clipboard_write_limit_bytes: Limit::new(64 * 1024 * 1024),
            clipboard_trim_trailing_spaces: true,
            clipboard_paste_protection: true,
            clipboard_paste_bracketed_safe: true,
            copy_on_select: if cfg!(any(
                target_os = "linux",
                target_os = "freebsd",
                target_os = "macos"
            )) {
                CopyOnSelect::Primary
            } else {
                CopyOnSelect::None
            },
            right_click_action: RightClickAction::ContextMenu,
            middle_click_action: MiddleClickAction::PrimaryPaste,
            click_repeat_interval: 0,
            mouse_shift_capture: MouseShiftCapture::False,
            image_click: ImageClick::Primary,
            mouse_reporting: true,
            selection_clear_on_typing: true,
            selection_clear_on_copy: false,
            selection_word_chars: SelectionWordChars::default(),
            minimum_contrast: 1.0,
            search_foreground: TerminalColor::Rgb(Color { r: 0, g: 0, b: 0 }),
            search_background: TerminalColor::Rgb(Color {
                r: 0xFF,
                g: 0xE0,
                b: 0x82,
            }),
            search_selected_foreground: TerminalColor::Rgb(Color { r: 0, g: 0, b: 0 }),
            search_selected_background: TerminalColor::Rgb(Color {
                r: 0xF2,
                g: 0xA5,
                b: 0x7E,
            }),
            osc_color_report_format: OscColorReportFormat::SixteenBit,
            title_report: false,
            image_storage_limit: 320 * 1000 * 1000,
            abnormal_command_exit_runtime: 250,
            wait_after_command: false,
            desktop_notifications: true,
            progress_style: true,
            vt_kam_allowed: false,
            vt_window_resize_allowed: false,
            vt_xt_checksum_report: false,
            vt_xt_checksum_extension: XtChecksumExtension::default(),
            term: crate::terminal::terminfo::DEFAULT_TERM.to_owned(),
            enquiry_response: String::new(),
        }
    }
}

impl TerminalConfig {
    /// Clamp values that Ghostty clamps during `Config.finalize`.
    pub fn finalize(&mut self) {
        self.minimum_contrast = self.minimum_contrast.clamp(1.0, 21.0);

        // Prevent setting TERM to an empty string.
        if self.term.is_empty() {
            self.term = crate::terminal::terminfo::DEFAULT_TERM.to_owned();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Mirrors `Config.SelectionWordChars` "parseCLI".
    #[test]
    fn parses_selection_word_chars() {
        let mut chars = SelectionWordChars::default();
        chars.parse(" \t;,").unwrap();

        assert_eq!(chars.codepoints.len(), 5);
        assert_eq!(chars.codepoints[0], 0);
        assert_eq!(chars.codepoints[1], ' ' as u32);
        assert_eq!(chars.codepoints[2], '\t' as u32);
        assert_eq!(chars.codepoints[3], ';' as u32);
        assert_eq!(chars.codepoints[4], ',' as u32);
    }

    // Mirrors "parseCLI escape sequences".
    #[test]
    fn parses_selection_word_char_escapes() {
        let mut chars = SelectionWordChars::default();
        chars.parse(" \\t;,").unwrap();

        assert_eq!(chars.codepoints.len(), 5);
        assert_eq!(chars.codepoints[0], 0);
        assert_eq!(chars.codepoints[1], ' ' as u32);
        assert_eq!(chars.codepoints[2], '\t' as u32);
        assert_eq!(chars.codepoints[3], ';' as u32);
        assert_eq!(chars.codepoints[4], ',' as u32);
    }

    // Mirrors "parseCLI backslash escape".
    #[test]
    fn parses_selection_word_char_backslash() {
        let mut chars = SelectionWordChars::default();
        chars.parse("\\\\;").unwrap();

        assert_eq!(chars.codepoints.len(), 3);
        assert_eq!(chars.codepoints[0], 0);
        assert_eq!(chars.codepoints[1], '\\' as u32);
        assert_eq!(chars.codepoints[2], ';' as u32);
    }

    // Mirrors "parseCLI unicode escape".
    #[test]
    fn parses_selection_word_char_unicode_escape() {
        let mut chars = SelectionWordChars::default();
        chars.parse("\\u{2502};").unwrap();

        assert_eq!(chars.codepoints.len(), 3);
        assert_eq!(chars.codepoints[0], 0);
        assert_eq!(chars.codepoints[1], 0x2502);
        assert_eq!(chars.codepoints[2], ';' as u32);
    }

    // Mirrors `Config.ScrollToBottom` defaults and flag parsing.
    #[test]
    fn parses_scroll_to_bottom() {
        assert_eq!(
            ScrollToBottom::default(),
            ScrollToBottom {
                keystroke: true,
                output: false
            }
        );
        assert_eq!(
            ScrollToBottom::parse("no-keystroke,output"),
            Ok(ScrollToBottom {
                keystroke: false,
                output: true
            })
        );
        assert_eq!(
            ScrollToBottom::parse("false"),
            Ok(ScrollToBottom {
                keystroke: false,
                output: false
            })
        );
        assert_eq!(
            ScrollToBottom::parse("bogus"),
            Err(ValueError::InvalidValue)
        );
    }

    // Mirrors `Config.XtChecksumExtension` defaults.
    #[test]
    fn parses_checksum_extension() {
        assert_eq!(
            XtChecksumExtension::parse("no-negate,no-attributes,no-trim,full"),
            Ok(XtChecksumExtension {
                negate: false,
                attributes: false,
                trim: false,
                undrawn: false,
                full: true,
            })
        );
    }
}
