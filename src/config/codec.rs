//! TOML values for the types used by the application.
use super::{
    ScrollMultiplier, app, codepoint_map, color, cursor_trail, font, terminal, value, window,
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize, de::IntoDeserializer};
use std::fmt::Write;
use std::path::Path;
use toml_edit::Value;

use super::CursorStyle;
use super::app::{Command, WorkingDirectory};
use super::codepoint_map::{CodepointRange, CodepointReplacement};
use super::color::{BoldColor, BorderColor, Color, TerminalColor};
use super::font::{FontSyntheticStyle, MetricModifier};
use super::path::PathValue;
use super::platform::ColorList;
use super::quick_terminal::QuickTerminalSize;
use super::window::{
    BackgroundBlur, PaddingBalance, PaddingColor, WindowDecoration, WindowSaveState, WindowTheme,
};

pub(super) trait Field: Sized {
    fn read(value: &Value, base: &Path) -> Result<Self>;
    fn write(&self) -> Option<Value>;
}

macro_rules! native {
    ($($ty:ty),*) => {$(
        impl Field for $ty {
            fn read(v: &Value, _: &Path) -> Result<Self> {
                Ok(Self::deserialize(v.clone().into_deserializer())?)
            }
            fn write(&self) -> Option<Value> {
                Some(self.serialize(toml_edit::ser::ValueSerializer::new()).expect("TOML scalar"))
            }
        }
    )*};
}
native!(bool, String, u8, u32, i16);

impl Field for u64 {
    fn read(v: &Value, _: &Path) -> Result<Self> {
        match v.as_integer() {
            Some(i) => Ok(i.try_into()?),
            None => Ok(value::parse_u64(text(v)?)?),
        }
    }
    fn write(&self) -> Option<Value> {
        Some(
            i64::try_from(*self)
                .map(Value::from)
                .unwrap_or_else(|_| self.to_string().into()),
        )
    }
}

macro_rules! real {
    ($ty:ty) => {
        impl Field for $ty {
            fn read(v: &Value, _: &Path) -> Result<Self> {
                let n = v
                    .as_float()
                    .or_else(|| v.as_integer().map(|i| i as f64))
                    .context("expected a number")? as Self;
                ensure!(n.is_finite(), "expected a finite number");
                Ok(n)
            }
            fn write(&self) -> Option<Value> {
                if self.fract() == 0.0 && self.abs() < i64::MAX as Self {
                    Some((*self as i64).into())
                } else {
                    // Preserve f32's shortest decimal when widening to TOML's f64.
                    Some(
                        self.to_string()
                            .parse::<f64>()
                            .expect("finite number")
                            .into(),
                    )
                }
            }
        }
    };
}
real!(f32);
real!(f64);

impl<T: Field> Field for Option<T> {
    fn read(v: &Value, base: &Path) -> Result<Self> {
        Ok(Some(T::read(v, base)?))
    }
    fn write(&self) -> Option<Value> {
        self.as_ref()?.write()
    }
}

impl<T: Field> Field for Vec<T> {
    fn read(v: &Value, base: &Path) -> Result<Self> {
        if let Some(array) = v.as_array() {
            array.iter().map(|item| T::read(item, base)).collect()
        } else {
            Ok(vec![T::read(v, base)?])
        }
    }
    fn write(&self) -> Option<Value> {
        match self.as_slice() {
            [] => None,
            [one] => one.write(),
            _ => Some(Value::Array(self.iter().filter_map(Field::write).collect())),
        }
    }
}

fn text(v: &Value) -> Result<&str> {
    v.as_str().context("expected a string")
}

// Some option types accept booleans as well as named modes.
pub(super) fn mode(v: &Value) -> Result<&str> {
    match v.as_bool() {
        Some(true) => Ok("true"),
        Some(false) => Ok("false"),
        None => text(v),
    }
}
pub(super) fn named(s: &str) -> Value {
    match s {
        "true" => true.into(),
        "false" => false.into(),
        _ => s.into(),
    }
}

macro_rules! string_field {
    ($ty:ty, |$s:ident| $read:expr, |$v:ident| $write:expr) => {
        impl Field for $ty {
            fn read(value: &Value, _: &Path) -> Result<Self> {
                let $s = mode(value)?;
                Ok($read)
            }
            fn write(&self) -> Option<Value> {
                let $v = self;
                Some(Value::from($write))
            }
        }
    };
}
string_field!(Color, |s| color::parse_color(s)?, |v| hex(*v));
string_field!(TerminalColor, |s| Self::parse(s)?, |v| terminal_color(*v));
string_field!(BorderColor, |s| Self::parse(s)?, |v| match v {
    BorderColor::Theme => "theme".to_owned(),
    BorderColor::Rgb(c) => hex(*c),
});
string_field!(BoldColor, |s| Self::parse(s)?, |v| match v {
    BoldColor::Bright => "bright".to_owned(),
    BoldColor::Rgb(c) => hex(*c),
});
string_field!(ColorList, |s| Self::parse(s)?, |v| color_list(v));
string_field!(
    color::Theme,
    |s| Self::parse(s)?,
    |v| if v.light == v.dark {
        v.light.clone()
    } else {
        format!("light:{},dark:{}", v.light, v.dark)
    }
);
string_field!(font::FontStyle, |s| Self::parse(Some(s))?, |v| v
    .to_string());
string_field!(font::FontVariation, |s| Self::parse(Some(s))?, |v| format!(
    "{}={}",
    variation_id(v.id),
    v.value
));
string_field!(
    FontSyntheticStyle,
    |s| Self::parse(s)?,
    |v| synthetic_style(*v)
);
string_field!(MetricModifier, |s| Self::parse(s)?, |v| metric(*v));
string_field!(PaddingBalance, |s| Self::parse(Some(s))?, |v| named(
    padding_balance(*v)
));
string_field!(PaddingColor, |s| Self::parse(Some(s))?, |v| padding_color(
    *v
));
string_field!(WindowDecoration, |s| Self::parse(Some(s))?, |v| decoration(
    *v
));
string_field!(window::WindowCorners, |s| Self::parse(Some(s))?, |v| v
    .as_str());
string_field!(WindowTheme, |s| Self::parse(Some(s))?, |v| window_theme(*v));
string_field!(WindowSaveState, |s| Self::parse(Some(s))?, |v| save_state(
    *v
));
string_field!(CursorStyle, |s| Self::parse(s)?, |v| cursor_style(*v));
string_field!(
    WorkingDirectory,
    |s| Self::parse(s)?,
    |v| working_directory(v)
);
string_field!(Command, |s| Self::parse(Some(s))?, |v| command_value(v));
impl Field for ScrollMultiplier {
    fn read(v: &Value, base: &Path) -> Result<Self> {
        let (precise, discrete) = if let Some(s) = v.as_str() {
            super::parse_scroll_multiplier(s, 1.0, 3.0)?
        } else {
            let both = f64::read(v, base)?;
            (both, both)
        };
        Ok(Self { precise, discrete })
    }
    fn write(&self) -> Option<Value> {
        Some(format!("precision:{},discrete:{}", self.precise, self.discrete).into())
    }
}
string_field!(
    terminal::SelectionWordChars,
    |s| {
        let mut chars = Self::default();
        chars.parse(s)?;
        chars
    },
    |v| string_literal(&v.codepoints)
);

impl Field for PathValue {
    fn read(v: &Value, base: &Path) -> Result<Self> {
        let mut path = Self::parse(text(v)?).context("invalid path")?;
        path.expand(base);
        Ok(path)
    }
    fn write(&self) -> Option<Value> {
        Some(path_value(self).into())
    }
}
impl Field for font::RepeatableString {
    fn read(v: &Value, base: &Path) -> Result<Self> {
        Ok(Self(Vec::read(v, base)?))
    }
    fn write(&self) -> Option<Value> {
        self.0.write()
    }
}

macro_rules! entries {
    ($ty:ty, |$v:ident| $values:expr) => {
        impl Field for $ty {
            fn read(v: &Value, base: &Path) -> Result<Self> {
                let mut result = Self::default();
                for entry in Vec::<String>::read(v, base)? {
                    result.parse(&entry)?;
                }
                Ok(result)
            }
            fn write(&self) -> Option<Value> {
                let $v = self;
                $values.collect::<Vec<String>>().write()
            }
        }
    };
}
entries!(app::RepeatableStringMap, |v| v
    .entries
    .iter()
    .map(|(key, val)| format!("{key}={val}")));
entries!(color::Palette, |v| v
    .colors
    .iter()
    .enumerate()
    .map(|(i, c)| format!("{i}={}", hex(*c))));
entries!(codepoint_map::FontCodepointMap, |v| v
    .entries
    .iter()
    .map(|e| format!("{}={}", codepoint_range(e.range), e.family)));
entries!(codepoint_map::ClipboardCodepointMap, |v| v
    .entries
    .iter()
    .map(|e| {
        let replacement = match &e.replacement {
            CodepointReplacement::Codepoint(c) => format!("U+{c:04X}"),
            CodepointReplacement::Text(s) => s.clone(),
        };
        format!("{}={replacement}", codepoint_range(e.range))
    }));

impl Field for QuickTerminalSize {
    fn read(v: &Value, _: &Path) -> Result<Self> {
        let mut size = Self::default();
        size.parse(text(v)?)?;
        Ok(size)
    }
    fn write(&self) -> Option<Value> {
        let mut size = self.primary?.to_string();
        if let Some(second) = self.secondary {
            write!(size, ",{second}").ok()?;
        }
        Some(size.into())
    }
}

impl Field for BackgroundBlur {
    fn read(v: &Value, _: &Path) -> Result<Self> {
        if let Some(i) = v.as_integer() {
            return Ok(Self::parse(Some(&i.to_string()))?);
        }
        Ok(Self::parse(Some(mode(v)?))?)
    }
    fn write(&self) -> Option<Value> {
        match self {
            Self::Radius(r) => Some(i64::from(*r).into()),
            _ => Some(named(&background_blur(*self))),
        }
    }
}
impl Field for value::Duration {
    fn read(v: &Value, _: &Path) -> Result<Self> {
        if v.as_integer() == Some(0) {
            return Ok(Self::default());
        }
        Ok(Self::parse(text(v)?)?)
    }
    fn write(&self) -> Option<Value> {
        Some(if self.duration == 0 {
            0.into()
        } else {
            self.to_string().into()
        })
    }
}
impl Field for value::Limit {
    fn read(v: &Value, base: &Path) -> Result<Self> {
        if let Some(s) = v.as_str() {
            return Ok(Self::parse(s)?);
        }
        Ok(Self::new(u64::read(v, base)?))
    }
    fn write(&self) -> Option<Value> {
        match self.optional() {
            Some(n) => n.write(),
            None => Some("unlimited".into()),
        }
    }
}
impl Field for window::WindowPadding {
    fn read(v: &Value, base: &Path) -> Result<Self> {
        let parts = Vec::<u32>::read(v, base)?;
        ensure!(
            (1..=2).contains(&parts.len()),
            "expected one or two padding values"
        );
        Ok(Self {
            top_left: parts[0],
            bottom_right: *parts.last().unwrap(),
        })
    }
    fn write(&self) -> Option<Value> {
        if self.top_left == self.bottom_right {
            self.top_left.write()
        } else {
            vec![self.top_left, self.bottom_right].write()
        }
    }
}
impl Field for (f32, f32) {
    fn read(v: &Value, base: &Path) -> Result<Self> {
        let pair = Vec::<f32>::read(v, base)?;
        let &[fast, slow] = pair.as_slice() else {
            anyhow::bail!("expected two decay times")
        };
        ensure!(
            fast >= 0.0 && slow >= 0.0,
            "expected nonnegative decay times"
        );
        Ok((fast, slow.max(fast)))
    }
    fn write(&self) -> Option<Value> {
        vec![self.0, self.1].write()
    }
}
impl Field for (u32, u32) {
    fn read(v: &Value, base: &Path) -> Result<Self> {
        match *Vec::<u32>::read(v, base)?.as_slice() {
            [n] => Ok((n, n)),
            [x, y] => Ok((x, y)),
            _ => anyhow::bail!("expected one or two cell counts"),
        }
    }
    fn write(&self) -> Option<Value> {
        vec![self.0, self.1].write()
    }
}
string_field!(
    Option<[u8; 3]>,
    |s| cursor_trail::parse_color(s).context("invalid cursor trail color")?,
    |v| v.map_or_else(|| "none".to_owned(), |[r, g, b]| hex(Color::new(r, g, b)))
);

fn hex(color: Color) -> String {
    format!("#{:02x}{:02x}{:02x}", color.r, color.g, color.b)
}

fn terminal_color(color: TerminalColor) -> String {
    match color {
        TerminalColor::Rgb(rgb) => hex(rgb),
        TerminalColor::CellForeground => "cell-foreground".to_owned(),
        TerminalColor::CellBackground => "cell-background".to_owned(),
    }
}

fn variation_id(id: [u8; 4]) -> String {
    String::from_utf8_lossy(&id).into_owned()
}

fn metric(modifier: MetricModifier) -> String {
    match modifier {
        MetricModifier::Absolute(value) => value.to_string(),
        MetricModifier::Percent(factor) => {
            // `Percent` stores the factor (1.2 for 20%), so reverse it and
            // round away the binary floating-point noise that would otherwise
            // print as `19.999999999999996`.
            let percent = ((factor - 1.0) * 100.0 * 1_000_000.0).round() / 1_000_000.0;
            format!("{percent}%")
        }
    }
}

fn flags(values: &[(&str, bool)]) -> String {
    let mut out = String::new();
    for (index, &(name, enabled)) in values.iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        if !enabled {
            out.push_str("no-");
        }
        out.push_str(name);
    }
    out
}

fn synthetic_style(style: FontSyntheticStyle) -> String {
    flags(&[
        ("bold", style.bold),
        ("italic", style.italic),
        ("bold-italic", style.bold_italic),
    ])
}

fn codepoint_range(range: CodepointRange) -> String {
    if range.start == range.end {
        format!("U+{:04X}", range.start)
    } else {
        format!("U+{:04X}-U+{:04X}", range.start, range.end)
    }
}

/// Encode codepoints the way `selection-word-chars` expects. The leading null
/// boundary is an implementation detail and is not written.
fn string_literal(codepoints: &[u32]) -> String {
    let mut out = String::new();
    for &codepoint in codepoints.iter().filter(|codepoint| **codepoint != 0) {
        match char::from_u32(codepoint) {
            Some('\\') => out.push_str("\\\\"),
            Some('"') => out.push_str("\\\""),
            Some('\n') => out.push_str("\\n"),
            Some('\r') => out.push_str("\\r"),
            Some('\t') => out.push_str("\\t"),
            Some(ch) if ch.is_control() => {
                write!(out, "\\u{{{codepoint:x}}}").ok();
            }
            Some(ch) => out.push(ch),
            None => {
                write!(out, "\\u{{{codepoint:x}}}").ok();
            }
        }
    }
    out
}

fn path_value(value: &PathValue) -> String {
    let prefix = if value.is_optional() { "?" } else { "" };
    format!("{prefix}{}", value.path().display())
}

fn working_directory(value: &WorkingDirectory) -> String {
    match value {
        WorkingDirectory::Home => "home".to_owned(),
        WorkingDirectory::Inherit => "inherit".to_owned(),
        WorkingDirectory::Path(path) => path.clone(),
    }
}

fn command_value(value: &Command) -> String {
    match value {
        Command::Direct(args) => format!("direct:{}", args.join(" ")),
        Command::Shell(command) => format!("shell:{command}"),
    }
}

fn color_list(value: &ColorList) -> String {
    let colors: Vec<String> = value.colors.iter().copied().map(hex).collect();
    colors.join(",")
}

const fn padding_balance(value: PaddingBalance) -> &'static str {
    match value {
        PaddingBalance::False => "false",
        PaddingBalance::True => "true",
        PaddingBalance::Equal => "equal",
    }
}

const fn padding_color(value: PaddingColor) -> &'static str {
    match value {
        PaddingColor::Background => "background",
        PaddingColor::Extend => "extend",
        PaddingColor::ExtendAlways => "extend-always",
    }
}

const fn decoration(value: WindowDecoration) -> &'static str {
    match value {
        WindowDecoration::None => "none",
        WindowDecoration::Auto => "auto",
        WindowDecoration::Client => "client",
        WindowDecoration::Server => "server",
    }
}

const fn window_theme(value: WindowTheme) -> &'static str {
    match value {
        WindowTheme::Auto => "auto",
        WindowTheme::System => "system",
        WindowTheme::Light => "light",
        WindowTheme::Dark => "dark",
        WindowTheme::Ghostty => "ghostty",
    }
}

const fn save_state(value: WindowSaveState) -> &'static str {
    match value {
        WindowSaveState::Default => "default",
        WindowSaveState::Never => "never",
        WindowSaveState::Always => "always",
    }
}

fn background_blur(value: BackgroundBlur) -> String {
    match value {
        BackgroundBlur::Disabled => "false".to_owned(),
        BackgroundBlur::Enabled => "true".to_owned(),
        BackgroundBlur::MacosGlassRegular => "macos-glass-regular".to_owned(),
        BackgroundBlur::MacosGlassClear => "macos-glass-clear".to_owned(),
        BackgroundBlur::Radius(radius) => radius.to_string(),
    }
}

const fn cursor_style(value: CursorStyle) -> &'static str {
    match value {
        CursorStyle::Block => "block",
        CursorStyle::Bar => "bar",
        CursorStyle::Underline => "underline",
        CursorStyle::BlockHollow => "block_hollow",
    }
}
