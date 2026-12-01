//! tmux format string parsing.
//!
//! This is a port of `src/terminal/tmux/output.zig`.
//!
//! # Divergence from Ghostty
//!
//! Ghostty builds a struct type at comptime with `FormatStruct` and parses it
//! with a generic `parseFormatStruct`. Rust has no equivalent comptime struct
//! construction, so the concrete formats used by the viewer are explicit
//! structs ([`ListWindows`], [`ListPanes`], [`TmuxVersion`]) implementing
//! [`FormatStruct`]. The generic [`parse_format_struct`] keeps the same
//! field-order, delimiter, missing-entry and extra-entry rules.
//!
//! [`Variable::parse`] returns a [`Value`] instead of a comptime-selected
//! type. Error variants mirror Zig's `parseInt` / format errors:
//! [`VarError::InvalidCharacter`], [`VarError::Overflow`] and
//! [`VarError::FormatError`]. Text values are owned `String`s.

/// A failure parsing a tmux command output in a known format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParseError {
    /// The string had fewer fields than the format.
    MissingEntry,
    /// The string had more fields than the format.
    ExtraEntry,
    /// A field could not be parsed.
    FormatError,
}

/// A failure parsing one [`Variable`] value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VarError {
    /// A numeric field contained a non-digit, or an empty numeric field.
    InvalidCharacter,
    /// A numeric value did not fit in `usize`.
    Overflow,
    /// The value did not have the required prefix or shape.
    FormatError,
}

/// A parsed tmux format variable value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    /// A boolean flag.
    Bool(bool),
    /// A numeric id, position or dimension.
    Usize(usize),
    /// A textual value.
    Text(String),
}

/// Variables supported by this port.
///
/// tmux supports many more; only the subset relevant to control-mode terminal
/// emulation is implemented.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Variable {
    /// 1 if the pane is on the alternate screen.
    AlternateOn,
    /// Saved cursor X in the alternate screen.
    AlternateSavedX,
    /// Saved cursor Y in the alternate screen.
    AlternateSavedY,
    /// 1 if bracketed paste mode is enabled.
    BracketedPaste,
    /// 1 if the cursor is blinking.
    CursorBlinking,
    /// Cursor colour (named, `colour<N>`, `#RRGGBB`, or empty).
    CursorColour,
    /// Pane cursor flag.
    CursorFlag,
    /// Cursor shape (`block`, `underline`, `bar`, `default`).
    CursorShape,
    /// Cursor X position.
    CursorX,
    /// Cursor Y position.
    CursorY,
    /// 1 if focus reporting is enabled.
    FocusFlag,
    /// Pane insert flag.
    InsertFlag,
    /// Pane keypad cursor flag.
    KeypadCursorFlag,
    /// Pane keypad flag.
    KeypadFlag,
    /// Mouse all-motion flag.
    MouseAllFlag,
    /// Mouse button-event flag.
    MouseButtonFlag,
    /// Mouse SGR encoding flag.
    MouseSgrFlag,
    /// Mouse standard encoding flag.
    MouseStandardFlag,
    /// Mouse UTF-8 encoding flag.
    MouseUtf8Flag,
    /// Origin mode flag.
    OriginFlag,
    /// Pane id prefixed with `%`.
    PaneId,
    /// Comma-separated tab stop columns.
    PaneTabs,
    /// Bottom scroll-region row.
    ScrollRegionLower,
    /// Top scroll-region row.
    ScrollRegionUpper,
    /// Session id prefixed with `$`.
    SessionId,
    /// tmux server version.
    Version,
    /// Window id prefixed with `@`.
    WindowId,
    /// Window width.
    WindowWidth,
    /// Window height.
    WindowHeight,
    /// Window layout string (`<checksum>,<layout>`).
    WindowLayout,
    /// Pane wrap flag.
    WrapFlag,
}

impl Variable {
    /// The tmux format variable name (the text inside `#{...}`).
    pub const fn name(self) -> &'static str {
        match self {
            Self::AlternateOn => "alternate_on",
            Self::AlternateSavedX => "alternate_saved_x",
            Self::AlternateSavedY => "alternate_saved_y",
            Self::BracketedPaste => "bracketed_paste",
            Self::CursorBlinking => "cursor_blinking",
            Self::CursorColour => "cursor_colour",
            Self::CursorFlag => "cursor_flag",
            Self::CursorShape => "cursor_shape",
            Self::CursorX => "cursor_x",
            Self::CursorY => "cursor_y",
            Self::FocusFlag => "focus_flag",
            Self::InsertFlag => "insert_flag",
            Self::KeypadCursorFlag => "keypad_cursor_flag",
            Self::KeypadFlag => "keypad_flag",
            Self::MouseAllFlag => "mouse_all_flag",
            Self::MouseButtonFlag => "mouse_button_flag",
            Self::MouseSgrFlag => "mouse_sgr_flag",
            Self::MouseStandardFlag => "mouse_standard_flag",
            Self::MouseUtf8Flag => "mouse_utf8_flag",
            Self::OriginFlag => "origin_flag",
            Self::PaneId => "pane_id",
            Self::PaneTabs => "pane_tabs",
            Self::ScrollRegionLower => "scroll_region_lower",
            Self::ScrollRegionUpper => "scroll_region_upper",
            Self::SessionId => "session_id",
            Self::Version => "version",
            Self::WindowId => "window_id",
            Self::WindowWidth => "window_width",
            Self::WindowHeight => "window_height",
            Self::WindowLayout => "window_layout",
            Self::WrapFlag => "wrap_flag",
        }
    }

    /// Parse one field value for this variable.
    pub fn parse(self, value: &str) -> Result<Value, VarError> {
        Ok(match self {
            Self::AlternateOn
            | Self::BracketedPaste
            | Self::CursorBlinking
            | Self::CursorFlag
            | Self::FocusFlag
            | Self::InsertFlag
            | Self::KeypadCursorFlag
            | Self::KeypadFlag
            | Self::MouseAllFlag
            | Self::MouseButtonFlag
            | Self::MouseSgrFlag
            | Self::MouseStandardFlag
            | Self::MouseUtf8Flag
            | Self::OriginFlag
            | Self::WrapFlag => Value::Bool(value.as_bytes() == b"1"),

            Self::AlternateSavedX
            | Self::AlternateSavedY
            | Self::CursorX
            | Self::CursorY
            | Self::ScrollRegionLower
            | Self::ScrollRegionUpper
            | Self::WindowWidth
            | Self::WindowHeight => Value::Usize(parse_usize(value)?),

            Self::SessionId => Value::Usize(parse_prefixed_id(value, b'$')?),
            Self::WindowId => Value::Usize(parse_prefixed_id(value, b'@')?),
            Self::PaneId => Value::Usize(parse_prefixed_id(value, b'%')?),

            Self::CursorColour
            | Self::CursorShape
            | Self::PaneTabs
            | Self::Version
            | Self::WindowLayout => Value::Text(value.to_string()),
        })
    }
}

fn parse_prefixed_id(value: &str, prefix: u8) -> Result<usize, VarError> {
    let bytes = value.as_bytes();
    if bytes.len() < 2 || bytes[0] != prefix {
        return Err(VarError::FormatError);
    }
    parse_usize(&value[1..])
}

/// Parse an unsigned decimal the way Zig's `std.fmt.parseInt(usize, _, 10)`
/// does for this port: a leading `+` is accepted, a negative sign is an
/// overflow for an unsigned type, and non-digits are invalid characters.
fn parse_usize(value: &str) -> Result<usize, VarError> {
    let bytes = value.as_bytes();
    if bytes.is_empty() {
        return Err(VarError::InvalidCharacter);
    }

    let (negative, digits) = match bytes[0] {
        b'-' => (true, &bytes[1..]),
        b'+' => (false, &bytes[1..]),
        _ => (false, bytes),
    };
    if digits.is_empty() {
        return Err(VarError::InvalidCharacter);
    }

    let mut result: usize = 0;
    for &byte in digits {
        if !byte.is_ascii_digit() {
            return Err(VarError::InvalidCharacter);
        }
        result = result
            .checked_mul(10)
            .and_then(|v| v.checked_add(usize::from(byte - b'0')))
            .ok_or(VarError::Overflow)?;
    }

    if negative {
        return Err(VarError::Overflow);
    }
    Ok(result)
}

/// A concrete format struct that [`parse_format_struct`] can fill.
pub trait FormatStruct: Sized + Default {
    /// The number of fields, in parse order.
    const FIELD_COUNT: usize;

    /// Parse and assign the field at `index`.
    fn set_field(&mut self, index: usize, part: &str) -> Result<(), VarError>;
}

/// Parse command output matching a format struct.
///
/// The format struct fields are parsed in order. Each field is separated by a
/// single `delimiter`. Missing fields, extra fields, and field parse failures
/// are reported exactly like upstream.
pub fn parse_format_struct<T: FormatStruct>(str: &str, delimiter: u8) -> Result<T, ParseError> {
    let mut result = T::default();
    let mut parts = str.as_bytes().split(|&b| b == delimiter);

    for index in 0..T::FIELD_COUNT {
        let part = parts.next().ok_or(ParseError::MissingEntry)?;
        let part = std::str::from_utf8(part).map_err(|_| ParseError::FormatError)?;
        result
            .set_field(index, part)
            .map_err(|_| ParseError::FormatError)?;
    }

    if parts.next().is_some() {
        return Err(ParseError::ExtraEntry);
    }

    Ok(result)
}

/// Format variables into tmux's `#{variable}` syntax, separated by
/// `delimiter`.
pub fn format(vars: &[Variable], delimiter: u8) -> String {
    let mut result = String::new();
    for (i, variable) in vars.iter().enumerate() {
        if i != 0 {
            result.push(delimiter as char);
        }
        result.push_str("#{");
        result.push_str(variable.name());
        result.push('}');
    }
    result
}

/// The variables used by the viewer's `list-windows` command.
pub const LIST_WINDOWS_VARS: &[Variable] = &[
    Variable::SessionId,
    Variable::WindowId,
    Variable::WindowWidth,
    Variable::WindowHeight,
    Variable::WindowLayout,
];

/// The delimiter used by the viewer's `list-windows` command.
pub const LIST_WINDOWS_DELIM: u8 = b' ';

/// The variables used by the viewer's `list-panes` command.
pub const LIST_PANES_VARS: &[Variable] = &[
    Variable::PaneId,
    // Cursor position and appearance
    Variable::CursorX,
    Variable::CursorY,
    Variable::CursorFlag,
    Variable::CursorShape,
    Variable::CursorColour,
    Variable::CursorBlinking,
    // Alternate screen
    Variable::AlternateOn,
    Variable::AlternateSavedX,
    Variable::AlternateSavedY,
    // Terminal modes
    Variable::InsertFlag,
    Variable::WrapFlag,
    Variable::KeypadFlag,
    Variable::KeypadCursorFlag,
    Variable::OriginFlag,
    // Mouse modes
    Variable::MouseAllFlag,
    Variable::MouseButtonFlag,
    Variable::MouseStandardFlag,
    Variable::MouseUtf8Flag,
    Variable::MouseSgrFlag,
    // Focus and special features
    Variable::FocusFlag,
    Variable::BracketedPaste,
    // Scroll region
    Variable::ScrollRegionUpper,
    Variable::ScrollRegionLower,
    // Tab stops
    Variable::PaneTabs,
];

/// The delimiter used by the viewer's `list-panes` command.
pub const LIST_PANES_DELIM: u8 = b';';

/// The variables used by the viewer's `display-message` version query.
pub const TMUX_VERSION_VARS: &[Variable] = &[Variable::Version];

/// The delimiter used by the viewer's version query.
pub const TMUX_VERSION_DELIM: u8 = b' ';

/// Parsed `list-windows -F` line.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ListWindows {
    pub session_id: usize,
    pub window_id: usize,
    pub window_width: usize,
    pub window_height: usize,
    pub window_layout: String,
}

impl FormatStruct for ListWindows {
    const FIELD_COUNT: usize = LIST_WINDOWS_VARS.len();

    fn set_field(&mut self, index: usize, part: &str) -> Result<(), VarError> {
        match index {
            0 => self.session_id = as_usize(Variable::SessionId.parse(part)?),
            1 => self.window_id = as_usize(Variable::WindowId.parse(part)?),
            2 => self.window_width = as_usize(Variable::WindowWidth.parse(part)?),
            3 => self.window_height = as_usize(Variable::WindowHeight.parse(part)?),
            4 => self.window_layout = as_text(Variable::WindowLayout.parse(part)?),
            _ => return Err(VarError::FormatError),
        }
        Ok(())
    }
}

/// Parsed `list-panes -F` line.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ListPanes {
    pub pane_id: usize,
    pub cursor_x: usize,
    pub cursor_y: usize,
    pub cursor_flag: bool,
    pub cursor_shape: String,
    pub cursor_colour: String,
    pub cursor_blinking: bool,
    pub alternate_on: bool,
    pub alternate_saved_x: usize,
    pub alternate_saved_y: usize,
    pub insert_flag: bool,
    pub wrap_flag: bool,
    pub keypad_flag: bool,
    pub keypad_cursor_flag: bool,
    pub origin_flag: bool,
    pub mouse_all_flag: bool,
    pub mouse_button_flag: bool,
    pub mouse_standard_flag: bool,
    pub mouse_utf8_flag: bool,
    pub mouse_sgr_flag: bool,
    pub focus_flag: bool,
    pub bracketed_paste: bool,
    pub scroll_region_upper: usize,
    pub scroll_region_lower: usize,
    pub pane_tabs: String,
}

impl FormatStruct for ListPanes {
    const FIELD_COUNT: usize = LIST_PANES_VARS.len();

    fn set_field(&mut self, index: usize, part: &str) -> Result<(), VarError> {
        match index {
            0 => self.pane_id = as_usize(Variable::PaneId.parse(part)?),
            1 => self.cursor_x = as_usize(Variable::CursorX.parse(part)?),
            2 => self.cursor_y = as_usize(Variable::CursorY.parse(part)?),
            3 => self.cursor_flag = as_bool(Variable::CursorFlag.parse(part)?),
            4 => self.cursor_shape = as_text(Variable::CursorShape.parse(part)?),
            5 => self.cursor_colour = as_text(Variable::CursorColour.parse(part)?),
            6 => self.cursor_blinking = as_bool(Variable::CursorBlinking.parse(part)?),
            7 => self.alternate_on = as_bool(Variable::AlternateOn.parse(part)?),
            8 => self.alternate_saved_x = as_usize(Variable::AlternateSavedX.parse(part)?),
            9 => self.alternate_saved_y = as_usize(Variable::AlternateSavedY.parse(part)?),
            10 => self.insert_flag = as_bool(Variable::InsertFlag.parse(part)?),
            11 => self.wrap_flag = as_bool(Variable::WrapFlag.parse(part)?),
            12 => self.keypad_flag = as_bool(Variable::KeypadFlag.parse(part)?),
            13 => self.keypad_cursor_flag = as_bool(Variable::KeypadCursorFlag.parse(part)?),
            14 => self.origin_flag = as_bool(Variable::OriginFlag.parse(part)?),
            15 => self.mouse_all_flag = as_bool(Variable::MouseAllFlag.parse(part)?),
            16 => self.mouse_button_flag = as_bool(Variable::MouseButtonFlag.parse(part)?),
            17 => self.mouse_standard_flag = as_bool(Variable::MouseStandardFlag.parse(part)?),
            18 => self.mouse_utf8_flag = as_bool(Variable::MouseUtf8Flag.parse(part)?),
            19 => self.mouse_sgr_flag = as_bool(Variable::MouseSgrFlag.parse(part)?),
            20 => self.focus_flag = as_bool(Variable::FocusFlag.parse(part)?),
            21 => self.bracketed_paste = as_bool(Variable::BracketedPaste.parse(part)?),
            22 => self.scroll_region_upper = as_usize(Variable::ScrollRegionUpper.parse(part)?),
            23 => self.scroll_region_lower = as_usize(Variable::ScrollRegionLower.parse(part)?),
            24 => self.pane_tabs = as_text(Variable::PaneTabs.parse(part)?),
            _ => return Err(VarError::FormatError),
        }
        Ok(())
    }
}

/// Parsed `display-message -p` version line.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TmuxVersion {
    pub version: String,
}

impl FormatStruct for TmuxVersion {
    const FIELD_COUNT: usize = TMUX_VERSION_VARS.len();

    fn set_field(&mut self, index: usize, part: &str) -> Result<(), VarError> {
        match index {
            0 => self.version = as_text(Variable::Version.parse(part)?),
            _ => return Err(VarError::FormatError),
        }
        Ok(())
    }
}

fn as_usize(value: Value) -> usize {
    match value {
        Value::Usize(value) => value,
        _ => unreachable!("variable type mismatch"),
    }
}

fn as_bool(value: Value) -> bool {
    match value {
        Value::Bool(value) => value,
        _ => unreachable!("variable type mismatch"),
    }
}

fn as_text(value: Value) -> String {
    match value {
        Value::Text(value) => value,
        _ => unreachable!("variable type mismatch"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(value: &str) -> Value {
        Value::Text(value.to_string())
    }

    #[test]
    fn parse_alternate_on() {
        assert_eq!(Ok(Value::Bool(true)), Variable::AlternateOn.parse("1"));
        assert_eq!(Ok(Value::Bool(false)), Variable::AlternateOn.parse("0"));
        assert_eq!(Ok(Value::Bool(false)), Variable::AlternateOn.parse(""));
        assert_eq!(Ok(Value::Bool(false)), Variable::AlternateOn.parse("true"));
        assert_eq!(Ok(Value::Bool(false)), Variable::AlternateOn.parse("yes"));
    }

    #[test]
    fn parse_alternate_saved_x() {
        assert_eq!(Ok(Value::Usize(0)), Variable::AlternateSavedX.parse("0"));
        assert_eq!(Ok(Value::Usize(42)), Variable::AlternateSavedX.parse("42"));
        assert_eq!(
            Err(VarError::InvalidCharacter),
            Variable::AlternateSavedX.parse("abc")
        );
    }

    #[test]
    fn parse_alternate_saved_y() {
        assert_eq!(Ok(Value::Usize(0)), Variable::AlternateSavedY.parse("0"));
        assert_eq!(Ok(Value::Usize(42)), Variable::AlternateSavedY.parse("42"));
        assert_eq!(
            Err(VarError::InvalidCharacter),
            Variable::AlternateSavedY.parse("abc")
        );
    }

    #[test]
    fn parse_cursor_x() {
        assert_eq!(Ok(Value::Usize(0)), Variable::CursorX.parse("0"));
        assert_eq!(Ok(Value::Usize(79)), Variable::CursorX.parse("79"));
        assert_eq!(
            Err(VarError::InvalidCharacter),
            Variable::CursorX.parse("abc")
        );
    }

    #[test]
    fn parse_cursor_y() {
        assert_eq!(Ok(Value::Usize(0)), Variable::CursorY.parse("0"));
        assert_eq!(Ok(Value::Usize(23)), Variable::CursorY.parse("23"));
        assert_eq!(
            Err(VarError::InvalidCharacter),
            Variable::CursorY.parse("abc")
        );
    }

    #[test]
    fn parse_scroll_region_upper() {
        assert_eq!(Ok(Value::Usize(0)), Variable::ScrollRegionUpper.parse("0"));
        assert_eq!(Ok(Value::Usize(5)), Variable::ScrollRegionUpper.parse("5"));
        assert_eq!(
            Err(VarError::InvalidCharacter),
            Variable::ScrollRegionUpper.parse("abc")
        );
    }

    #[test]
    fn parse_scroll_region_lower() {
        assert_eq!(Ok(Value::Usize(0)), Variable::ScrollRegionLower.parse("0"));
        assert_eq!(
            Ok(Value::Usize(23)),
            Variable::ScrollRegionLower.parse("23")
        );
        assert_eq!(
            Err(VarError::InvalidCharacter),
            Variable::ScrollRegionLower.parse("abc")
        );
    }

    #[test]
    fn parse_session_id() {
        assert_eq!(Ok(Value::Usize(42)), Variable::SessionId.parse("$42"));
        assert_eq!(Ok(Value::Usize(0)), Variable::SessionId.parse("$0"));
        assert_eq!(Err(VarError::FormatError), Variable::SessionId.parse("0"));
        assert_eq!(Err(VarError::FormatError), Variable::SessionId.parse("@0"));
        assert_eq!(Err(VarError::FormatError), Variable::SessionId.parse("$"));
        assert_eq!(Err(VarError::FormatError), Variable::SessionId.parse(""));
        assert_eq!(
            Err(VarError::InvalidCharacter),
            Variable::SessionId.parse("$abc")
        );
    }

    #[test]
    fn parse_window_id() {
        assert_eq!(Ok(Value::Usize(42)), Variable::WindowId.parse("@42"));
        assert_eq!(Ok(Value::Usize(0)), Variable::WindowId.parse("@0"));
        assert_eq!(Ok(Value::Usize(12345)), Variable::WindowId.parse("@12345"));
        assert_eq!(Err(VarError::FormatError), Variable::WindowId.parse("0"));
        assert_eq!(Err(VarError::FormatError), Variable::WindowId.parse("$0"));
        assert_eq!(Err(VarError::FormatError), Variable::WindowId.parse("@"));
        assert_eq!(Err(VarError::FormatError), Variable::WindowId.parse(""));
        assert_eq!(
            Err(VarError::InvalidCharacter),
            Variable::WindowId.parse("@abc")
        );
    }

    #[test]
    fn parse_window_width() {
        assert_eq!(Ok(Value::Usize(80)), Variable::WindowWidth.parse("80"));
        assert_eq!(Ok(Value::Usize(0)), Variable::WindowWidth.parse("0"));
        assert_eq!(
            Ok(Value::Usize(12345)),
            Variable::WindowWidth.parse("12345")
        );
        assert_eq!(
            Err(VarError::InvalidCharacter),
            Variable::WindowWidth.parse("abc")
        );
        assert_eq!(
            Err(VarError::InvalidCharacter),
            Variable::WindowWidth.parse("80px")
        );
        assert_eq!(Err(VarError::Overflow), Variable::WindowWidth.parse("-1"));
    }

    #[test]
    fn parse_window_height() {
        assert_eq!(Ok(Value::Usize(24)), Variable::WindowHeight.parse("24"));
        assert_eq!(Ok(Value::Usize(0)), Variable::WindowHeight.parse("0"));
        assert_eq!(
            Ok(Value::Usize(12345)),
            Variable::WindowHeight.parse("12345")
        );
        assert_eq!(
            Err(VarError::InvalidCharacter),
            Variable::WindowHeight.parse("abc")
        );
        assert_eq!(
            Err(VarError::InvalidCharacter),
            Variable::WindowHeight.parse("24px")
        );
        assert_eq!(Err(VarError::Overflow), Variable::WindowHeight.parse("-1"));
    }

    #[test]
    fn parse_window_layout() {
        assert_eq!(Ok(text("abc123")), Variable::WindowLayout.parse("abc123"));
        assert_eq!(Ok(text("")), Variable::WindowLayout.parse(""));
        assert_eq!(
            Ok(text("a]b,c{d}e(f)")),
            Variable::WindowLayout.parse("a]b,c{d}e(f)")
        );
    }

    #[test]
    fn parse_cursor_flag() {
        assert_eq!(Ok(Value::Bool(true)), Variable::CursorFlag.parse("1"));
        assert_eq!(Ok(Value::Bool(false)), Variable::CursorFlag.parse("0"));
        assert_eq!(Ok(Value::Bool(false)), Variable::CursorFlag.parse(""));
        assert_eq!(Ok(Value::Bool(false)), Variable::CursorFlag.parse("true"));
    }

    #[test]
    fn parse_insert_flag() {
        assert_eq!(Ok(Value::Bool(true)), Variable::InsertFlag.parse("1"));
        assert_eq!(Ok(Value::Bool(false)), Variable::InsertFlag.parse("0"));
        assert_eq!(Ok(Value::Bool(false)), Variable::InsertFlag.parse(""));
        assert_eq!(Ok(Value::Bool(false)), Variable::InsertFlag.parse("true"));
    }

    #[test]
    fn parse_keypad_cursor_flag() {
        assert_eq!(Ok(Value::Bool(true)), Variable::KeypadCursorFlag.parse("1"));
        assert_eq!(
            Ok(Value::Bool(false)),
            Variable::KeypadCursorFlag.parse("0")
        );
        assert_eq!(Ok(Value::Bool(false)), Variable::KeypadCursorFlag.parse(""));
        assert_eq!(
            Ok(Value::Bool(false)),
            Variable::KeypadCursorFlag.parse("true")
        );
    }

    #[test]
    fn parse_keypad_flag() {
        assert_eq!(Ok(Value::Bool(true)), Variable::KeypadFlag.parse("1"));
        assert_eq!(Ok(Value::Bool(false)), Variable::KeypadFlag.parse("0"));
        assert_eq!(Ok(Value::Bool(false)), Variable::KeypadFlag.parse(""));
        assert_eq!(Ok(Value::Bool(false)), Variable::KeypadFlag.parse("true"));
    }

    #[test]
    fn parse_mouse_button_flag() {
        assert_eq!(Ok(Value::Bool(true)), Variable::MouseButtonFlag.parse("1"));
        assert_eq!(Ok(Value::Bool(false)), Variable::MouseButtonFlag.parse("0"));
        assert_eq!(Ok(Value::Bool(false)), Variable::MouseButtonFlag.parse(""));
        assert_eq!(
            Ok(Value::Bool(false)),
            Variable::MouseButtonFlag.parse("true")
        );
    }

    #[test]
    fn parse_mouse_sgr_flag() {
        assert_eq!(Ok(Value::Bool(true)), Variable::MouseSgrFlag.parse("1"));
        assert_eq!(Ok(Value::Bool(false)), Variable::MouseSgrFlag.parse("0"));
        assert_eq!(Ok(Value::Bool(false)), Variable::MouseSgrFlag.parse(""));
        assert_eq!(Ok(Value::Bool(false)), Variable::MouseSgrFlag.parse("true"));
    }

    #[test]
    fn parse_mouse_standard_flag() {
        assert_eq!(
            Ok(Value::Bool(true)),
            Variable::MouseStandardFlag.parse("1")
        );
        assert_eq!(
            Ok(Value::Bool(false)),
            Variable::MouseStandardFlag.parse("0")
        );
        assert_eq!(
            Ok(Value::Bool(false)),
            Variable::MouseStandardFlag.parse("")
        );
        assert_eq!(
            Ok(Value::Bool(false)),
            Variable::MouseStandardFlag.parse("true")
        );
    }

    #[test]
    fn parse_mouse_utf8_flag() {
        assert_eq!(Ok(Value::Bool(true)), Variable::MouseUtf8Flag.parse("1"));
        assert_eq!(Ok(Value::Bool(false)), Variable::MouseUtf8Flag.parse("0"));
        assert_eq!(Ok(Value::Bool(false)), Variable::MouseUtf8Flag.parse(""));
        assert_eq!(
            Ok(Value::Bool(false)),
            Variable::MouseUtf8Flag.parse("true")
        );
    }

    #[test]
    fn parse_wrap_flag() {
        assert_eq!(Ok(Value::Bool(true)), Variable::WrapFlag.parse("1"));
        assert_eq!(Ok(Value::Bool(false)), Variable::WrapFlag.parse("0"));
        assert_eq!(Ok(Value::Bool(false)), Variable::WrapFlag.parse(""));
        assert_eq!(Ok(Value::Bool(false)), Variable::WrapFlag.parse("true"));
    }

    #[test]
    fn parse_bracketed_paste() {
        assert_eq!(Ok(Value::Bool(true)), Variable::BracketedPaste.parse("1"));
        assert_eq!(Ok(Value::Bool(false)), Variable::BracketedPaste.parse("0"));
        assert_eq!(Ok(Value::Bool(false)), Variable::BracketedPaste.parse(""));
        assert_eq!(
            Ok(Value::Bool(false)),
            Variable::BracketedPaste.parse("true")
        );
    }

    #[test]
    fn parse_cursor_blinking() {
        assert_eq!(Ok(Value::Bool(true)), Variable::CursorBlinking.parse("1"));
        assert_eq!(Ok(Value::Bool(false)), Variable::CursorBlinking.parse("0"));
        assert_eq!(Ok(Value::Bool(false)), Variable::CursorBlinking.parse(""));
        assert_eq!(
            Ok(Value::Bool(false)),
            Variable::CursorBlinking.parse("true")
        );
    }

    #[test]
    fn parse_focus_flag() {
        assert_eq!(Ok(Value::Bool(true)), Variable::FocusFlag.parse("1"));
        assert_eq!(Ok(Value::Bool(false)), Variable::FocusFlag.parse("0"));
        assert_eq!(Ok(Value::Bool(false)), Variable::FocusFlag.parse(""));
        assert_eq!(Ok(Value::Bool(false)), Variable::FocusFlag.parse("true"));
    }

    #[test]
    fn parse_mouse_all_flag() {
        assert_eq!(Ok(Value::Bool(true)), Variable::MouseAllFlag.parse("1"));
        assert_eq!(Ok(Value::Bool(false)), Variable::MouseAllFlag.parse("0"));
        assert_eq!(Ok(Value::Bool(false)), Variable::MouseAllFlag.parse(""));
        assert_eq!(Ok(Value::Bool(false)), Variable::MouseAllFlag.parse("true"));
    }

    #[test]
    fn parse_origin_flag() {
        assert_eq!(Ok(Value::Bool(true)), Variable::OriginFlag.parse("1"));
        assert_eq!(Ok(Value::Bool(false)), Variable::OriginFlag.parse("0"));
        assert_eq!(Ok(Value::Bool(false)), Variable::OriginFlag.parse(""));
        assert_eq!(Ok(Value::Bool(false)), Variable::OriginFlag.parse("true"));
    }

    #[test]
    fn parse_pane_id() {
        assert_eq!(Ok(Value::Usize(42)), Variable::PaneId.parse("%42"));
        assert_eq!(Ok(Value::Usize(0)), Variable::PaneId.parse("%0"));
        assert_eq!(Err(VarError::FormatError), Variable::PaneId.parse("0"));
        assert_eq!(Err(VarError::FormatError), Variable::PaneId.parse("@0"));
        assert_eq!(Err(VarError::FormatError), Variable::PaneId.parse("%"));
        assert_eq!(Err(VarError::FormatError), Variable::PaneId.parse(""));
        assert_eq!(
            Err(VarError::InvalidCharacter),
            Variable::PaneId.parse("%abc")
        );
    }

    #[test]
    fn parse_cursor_colour() {
        assert_eq!(Ok(text("red")), Variable::CursorColour.parse("red"));
        assert_eq!(Ok(text("#ff0000")), Variable::CursorColour.parse("#ff0000"));
        assert_eq!(Ok(text("")), Variable::CursorColour.parse(""));
    }

    #[test]
    fn parse_cursor_shape() {
        assert_eq!(Ok(text("block")), Variable::CursorShape.parse("block"));
        assert_eq!(
            Ok(text("underline")),
            Variable::CursorShape.parse("underline")
        );
        assert_eq!(Ok(text("bar")), Variable::CursorShape.parse("bar"));
        assert_eq!(Ok(text("")), Variable::CursorShape.parse(""));
    }

    #[test]
    fn parse_pane_tabs() {
        assert_eq!(Ok(text("0,8,16,24")), Variable::PaneTabs.parse("0,8,16,24"));
        assert_eq!(Ok(text("")), Variable::PaneTabs.parse(""));
        assert_eq!(Ok(text("0")), Variable::PaneTabs.parse("0"));
    }

    #[test]
    fn parse_version() {
        assert_eq!(Ok(text("3.5a")), Variable::Version.parse("3.5a"));
        assert_eq!(Ok(text("3.5")), Variable::Version.parse("3.5"));
        assert_eq!(Ok(text("next-3.5")), Variable::Version.parse("next-3.5"));
        assert_eq!(Ok(text("")), Variable::Version.parse(""));
    }

    #[derive(Default, Debug, PartialEq, Eq)]
    struct SessionOnly {
        session_id: usize,
    }

    impl FormatStruct for SessionOnly {
        const FIELD_COUNT: usize = 1;

        fn set_field(&mut self, index: usize, part: &str) -> Result<(), VarError> {
            match index {
                0 => self.session_id = as_usize(Variable::SessionId.parse(part)?),
                _ => return Err(VarError::FormatError),
            }
            Ok(())
        }
    }

    #[derive(Default, Debug, PartialEq, Eq)]
    struct SessionWindowSize {
        session_id: usize,
        window_id: usize,
        window_width: usize,
        window_height: usize,
    }

    impl FormatStruct for SessionWindowSize {
        const FIELD_COUNT: usize = 4;

        fn set_field(&mut self, index: usize, part: &str) -> Result<(), VarError> {
            match index {
                0 => self.session_id = as_usize(Variable::SessionId.parse(part)?),
                1 => self.window_id = as_usize(Variable::WindowId.parse(part)?),
                2 => self.window_width = as_usize(Variable::WindowWidth.parse(part)?),
                3 => self.window_height = as_usize(Variable::WindowHeight.parse(part)?),
                _ => return Err(VarError::FormatError),
            }
            Ok(())
        }
    }

    #[derive(Default, Debug, PartialEq, Eq)]
    struct WindowLayoutFields {
        window_id: usize,
        window_layout: String,
    }

    impl FormatStruct for WindowLayoutFields {
        const FIELD_COUNT: usize = 2;

        fn set_field(&mut self, index: usize, part: &str) -> Result<(), VarError> {
            match index {
                0 => self.window_id = as_usize(Variable::WindowId.parse(part)?),
                1 => self.window_layout = as_text(Variable::WindowLayout.parse(part)?),
                _ => return Err(VarError::FormatError),
            }
            Ok(())
        }
    }

    #[derive(Default, Debug, PartialEq, Eq)]
    struct SessionLayoutFields {
        session_id: usize,
        window_layout: String,
    }

    impl FormatStruct for SessionLayoutFields {
        const FIELD_COUNT: usize = 2;

        fn set_field(&mut self, index: usize, part: &str) -> Result<(), VarError> {
            match index {
                0 => self.session_id = as_usize(Variable::SessionId.parse(part)?),
                1 => self.window_layout = as_text(Variable::WindowLayout.parse(part)?),
                _ => return Err(VarError::FormatError),
            }
            Ok(())
        }
    }

    #[derive(Default, Debug, PartialEq, Eq)]
    struct WindowSize {
        window_width: usize,
        window_height: usize,
    }

    impl FormatStruct for WindowSize {
        const FIELD_COUNT: usize = 2;

        fn set_field(&mut self, index: usize, part: &str) -> Result<(), VarError> {
            match index {
                0 => self.window_width = as_usize(Variable::WindowWidth.parse(part)?),
                1 => self.window_height = as_usize(Variable::WindowHeight.parse(part)?),
                _ => return Err(VarError::FormatError),
            }
            Ok(())
        }
    }

    #[derive(Default, Debug, PartialEq, Eq)]
    struct SessionWindow {
        session_id: usize,
        window_id: usize,
    }

    impl FormatStruct for SessionWindow {
        const FIELD_COUNT: usize = 2;

        fn set_field(&mut self, index: usize, part: &str) -> Result<(), VarError> {
            match index {
                0 => self.session_id = as_usize(Variable::SessionId.parse(part)?),
                1 => self.window_id = as_usize(Variable::WindowId.parse(part)?),
                _ => return Err(VarError::FormatError),
            }
            Ok(())
        }
    }

    #[test]
    fn parse_format_struct_single_field() {
        let result: SessionOnly = parse_format_struct("$42", b' ').expect("parse");
        assert_eq!(42, result.session_id);
    }

    #[test]
    fn parse_format_struct_multiple_fields() {
        let result: SessionWindowSize = parse_format_struct("$1 @2 80 24", b' ').expect("parse");
        assert_eq!(1, result.session_id);
        assert_eq!(2, result.window_id);
        assert_eq!(80, result.window_width);
        assert_eq!(24, result.window_height);
    }

    #[test]
    fn parse_format_struct_with_string_field() {
        let result: WindowLayoutFields = parse_format_struct("@5,abc123", b',').expect("parse");
        assert_eq!(5, result.window_id);
        assert_eq!("abc123", result.window_layout);
    }

    #[test]
    fn parse_format_struct_different_delimiter() {
        let result: WindowSize = parse_format_struct("120\t40", b'\t').expect("parse");
        assert_eq!(120, result.window_width);
        assert_eq!(40, result.window_height);
    }

    #[test]
    fn parse_format_struct_missing_entry() {
        let result: Result<SessionWindow, _> = parse_format_struct("$1", b' ');
        assert_eq!(Err(ParseError::MissingEntry), result);
    }

    #[test]
    fn parse_format_struct_extra_entry() {
        let result: Result<SessionOnly, _> = parse_format_struct("$1 @2", b' ');
        assert_eq!(Err(ParseError::ExtraEntry), result);
    }

    #[test]
    fn parse_format_struct_format_error() {
        assert_eq!(
            Err(ParseError::FormatError),
            parse_format_struct::<SessionOnly>("42", b' ')
        );
        assert_eq!(
            Err(ParseError::FormatError),
            parse_format_struct::<SessionOnly>("@42", b' ')
        );
        assert_eq!(
            Err(ParseError::FormatError),
            parse_format_struct::<SessionOnly>("$abc", b' ')
        );
    }

    #[test]
    fn parse_format_struct_empty_string() {
        assert_eq!(
            Err(ParseError::FormatError),
            parse_format_struct::<SessionOnly>("", b' ')
        );
    }

    #[test]
    fn parse_format_struct_with_empty_layout_field() {
        let result: SessionLayoutFields = parse_format_struct("$1,", b',').expect("parse");
        assert_eq!(1, result.session_id);
        assert_eq!("", result.window_layout);
    }

    fn test_format(vars: &[Variable], delimiter: u8, expected: &str) {
        assert_eq!(expected, format(vars, delimiter));
    }

    #[test]
    fn format_single_variable() {
        test_format(&[Variable::SessionId], b' ', "#{session_id}");
    }

    #[test]
    fn format_multiple_variables() {
        test_format(
            &[
                Variable::SessionId,
                Variable::WindowId,
                Variable::WindowWidth,
                Variable::WindowHeight,
            ],
            b' ',
            "#{session_id} #{window_id} #{window_width} #{window_height}",
        );
    }

    #[test]
    fn format_with_comma_delimiter() {
        test_format(
            &[Variable::WindowId, Variable::WindowLayout],
            b',',
            "#{window_id},#{window_layout}",
        );
    }

    #[test]
    fn format_with_tab_delimiter() {
        test_format(
            &[Variable::WindowWidth, Variable::WindowHeight],
            b'\t',
            "#{window_width}\t#{window_height}",
        );
    }

    #[test]
    fn format_empty_variables() {
        test_format(&[], b' ', "");
    }

    #[test]
    fn format_all_variables() {
        test_format(
            &[
                Variable::SessionId,
                Variable::WindowId,
                Variable::WindowWidth,
                Variable::WindowHeight,
                Variable::WindowLayout,
            ],
            b' ',
            "#{session_id} #{window_id} #{window_width} #{window_height} #{window_layout}",
        );
    }
}
