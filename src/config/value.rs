//! Scalar value parsing for configuration entries.
//!
//! This mirrors the subset of Ghostty's `src/cli/args.zig` value parsers that
//! the ported configuration keys need, plus `config/limit.zig`
//! ([`Limit`]) and `Config.Duration` ([`Duration`]).
//!
//! The `config_enum!` and `flags_struct!` macros generate the repetitive
//! parsing code for the many string-valued enums and packed flag structs in
//! `Config.zig`.
//!
//! # Divergence from Ghostty
//!
//! - Errors are a small [`ValueError`] enum instead of the full CLI error set.
//!   Diagnostics are produced by the config loader, not by these helpers.
//! - Whitespace trimming is the caller's responsibility, except where Ghostty
//!   itself trims (comma-separated lists and inline struct syntax).
//! - Float parsing uses Rust's `str::parse`, which accepts the same decimal
//!   and exponent syntax for the values Ghostty documents.
//! - [`Limit`] stores only the value; Ghostty's type carries its per-field
//!   default as a comptime parameter.

use std::fmt;

/// A configuration value that could not be parsed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValueError {
    /// The key needs a value but none was provided.
    ValueRequired,
    /// The value did not match any accepted form.
    InvalidValue,
}

impl fmt::Display for ValueError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::ValueRequired => "value required",
            Self::InvalidValue => "invalid value",
        })
    }
}

impl std::error::Error for ValueError {}

/// Require a value, mirroring `input orelse return error.ValueRequired`.
pub fn required(value: Option<&str>) -> Result<&str, ValueError> {
    value.ok_or(ValueError::ValueRequired)
}

/// Parse Ghostty's accepted boolean spellings.
///
/// This is `cli.args.parseBool`: `1`/`t`/`T`/`true` and
/// `0`/`f`/`F`/`false`.
pub fn parse_bool(value: &str) -> Result<bool, ValueError> {
    match value {
        "1" | "t" | "T" | "true" => Ok(true),
        "0" | "f" | "F" | "false" => Ok(false),
        _ => Err(ValueError::InvalidValue),
    }
}

/// Parse a boolean where a bare key means `true`.
///
/// This is how Ghostty's CLI parser handles non-optional booleans.
pub fn parse_bool_flag(value: Option<&str>) -> Result<bool, ValueError> {
    match value {
        None => Ok(true),
        Some(value) => parse_bool(value),
    }
}

/// Parse an unsigned integer, accepting `0x`, `0o`, and `0b` prefixes and
/// `_` digit separators like Zig's `std.fmt.parseInt`.
pub fn parse_u64(value: &str) -> Result<u64, ValueError> {
    let value = value.trim_matches([' ', '\t']);
    let (radix, digits) = if let Some(rest) = value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
    {
        (16, rest)
    } else if let Some(rest) = value
        .strip_prefix("0o")
        .or_else(|| value.strip_prefix("0O"))
    {
        (8, rest)
    } else if let Some(rest) = value
        .strip_prefix("0b")
        .or_else(|| value.strip_prefix("0B"))
    {
        (2, rest)
    } else {
        (10, value)
    };

    let digits: String = digits.chars().filter(|c| *c != '_').collect();
    if digits.is_empty() {
        return Err(ValueError::InvalidValue);
    }
    u64::from_str_radix(&digits, radix).map_err(|_| ValueError::InvalidValue)
}

/// Parse a `u32`.
pub fn parse_u32(value: &str) -> Result<u32, ValueError> {
    u32::try_from(parse_u64(value)?).map_err(|_| ValueError::InvalidValue)
}

/// Parse a `u8`.
pub fn parse_u8(value: &str) -> Result<u8, ValueError> {
    u8::try_from(parse_u64(value)?).map_err(|_| ValueError::InvalidValue)
}

/// Parse an `i32`, accepting a leading sign.
pub fn parse_i32(value: &str) -> Result<i32, ValueError> {
    let value = value.trim_matches([' ', '\t']);
    let (negative, digits) = match value.strip_prefix('-') {
        Some(digits) => (true, digits),
        None => (false, value.strip_prefix('+').unwrap_or(value)),
    };
    let magnitude = parse_u64(digits)?;
    let magnitude = i64::try_from(magnitude).map_err(|_| ValueError::InvalidValue)?;
    let value = if negative { -magnitude } else { magnitude };
    i32::try_from(value).map_err(|_| ValueError::InvalidValue)
}

/// Parse a finite `f32`.
pub fn parse_f32(value: &str) -> Result<f32, ValueError> {
    value
        .trim_matches([' ', '\t'])
        .parse::<f32>()
        .map_err(|_| ValueError::InvalidValue)
}

/// Parse a finite `f64`.
pub fn parse_f64(value: &str) -> Result<f64, ValueError> {
    value
        .trim_matches([' ', '\t'])
        .parse::<f64>()
        .map_err(|_| ValueError::InvalidValue)
}

/// Split a comma-separated value, honoring double-quoted sections.
///
/// Ghostty's `CommaSplitter` also decodes backslash escapes inside quoted
/// sections. The ported keys only need quote-aware splitting, and quoted
/// values keep their inner text as written.
pub fn split_comma(value: &str) -> Vec<&str> {
    let mut result = Vec::new();
    let mut start = 0;
    let mut in_quotes = false;
    let mut escaped = false;

    for (idx, ch) in value.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_quotes => escaped = true,
            '"' => in_quotes = !in_quotes,
            ',' if !in_quotes => {
                result.push(&value[start..idx]);
                start = idx + 1;
            }
            _ => {}
        }
    }
    result.push(&value[start..]);
    result
}

/// Strip one layer of surrounding double quotes.
pub fn unquote(value: &str) -> &str {
    if value.len() >= 2 && value.starts_with('"') && value.ends_with('"') {
        &value[1..value.len() - 1]
    } else {
        value
    }
}

/// Define a string-valued configuration enum with its upstream spelling.
///
/// This mirrors the plain Zig enums in `Config.zig` (`WindowTheme`,
/// `ClipboardAccess`, ...). The macro generates `parse`, `as_str`, `Display`,
/// and the derives every configuration type needs. Mark one variant with
/// `#[default]` to choose the default value.
macro_rules! config_enum {
    (
        $(#[$outer:meta])*
        pub enum $name:ident {
            $( $(#[$vmeta:meta])* $variant:ident = $text:literal ),+ $(,)?
        }
    ) => {
        $(#[$outer])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
        pub enum $name {
            $( $(#[$vmeta])* $variant, )+
        }

        impl $name {
            /// Parse the upstream spelling of this value.
            pub fn parse(value: &str) -> Result<Self, $crate::config::value::ValueError> {
                match value {
                    $( $text => Ok(Self::$variant), )+
                    _ => Err($crate::config::value::ValueError::InvalidValue),
                }
            }

            /// The upstream spelling of this value.
            pub const fn as_str(self) -> &'static str {
                match self {
                    $( Self::$variant => $text, )+
                }
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(self.as_str())
            }
        }
        impl $crate::config::codec::Field for $name {
            fn read(v:&toml_edit::Value,_:&std::path::Path)->anyhow::Result<Self>{
                Ok(Self::parse($crate::config::codec::mode(v)?)?)
            }
            fn write(&self)->Option<toml_edit::Value>{Some($crate::config::codec::named(self.as_str()))}
        }
    };
}
pub(crate) use config_enum;

/// Define a boolean flag set parsed like Ghostty's `parsePackedStruct`.
///
/// A standalone boolean turns every flag on or off. Otherwise the value is a
/// comma-separated list of flag names, where a `no-` prefix clears a flag.
/// Flags not mentioned keep their default.
macro_rules! flags_struct {
    (
        $(#[$outer:meta])*
        pub struct $name:ident {
            $( $(#[$fmeta:meta])* $field:ident = $text:literal : $default:expr ),+ $(,)?
        }
    ) => {
        $(#[$outer])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub struct $name {
            $( $(#[$fmeta])* pub $field: bool, )+
        }

        impl Default for $name {
            fn default() -> Self {
                Self { $( $field: $default, )+ }
            }
        }

        impl $crate::config::codec::Field for $name {
            fn read(v:&toml_edit::Value,_:&std::path::Path)->anyhow::Result<Self>{
                Ok(Self::parse($crate::config::codec::mode(v)?)?)
            }
            fn write(&self)->Option<toml_edit::Value>{
                Some([$(if self.$field {$text} else {concat!("no-", $text)}),+].join(",").into())
            }
        }

        impl $name {
            /// Parse a boolean or a comma-separated flag list.
            pub fn parse(value: &str) -> Result<Self, $crate::config::value::ValueError> {
                if let Ok(all) = $crate::config::value::parse_bool(value) {
                    return Ok(Self { $( $field: all, )+ });
                }

                let mut result = Self::default();
                for part in value.split(',') {
                    let part = part.trim_matches([' ', '\t']);
                    let (name, enabled) = match part.strip_prefix("no-") {
                        Some(name) => (name, false),
                        None => (part, true),
                    };
                    match name {
                        $( $text => result.$field = enabled, )+
                        _ => return Err($crate::config::value::ValueError::InvalidValue),
                    }
                }
                Ok(result)
            }
        }
    };
}
pub(crate) use flags_struct;

/// A time duration with nanosecond precision.
///
/// Durations are written as one or more
/// `number`/`unit` pairs, such as `1h30m` or `750ms`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Duration {
    /// Duration in nanoseconds.
    pub duration: u64,
}

/// Units accepted by [`Duration::parse`], longest name first within a prefix so
/// `m` and `ms` stay distinguishable.
const DURATION_UNITS: [(&str, u64); 10] = [
    ("y", 365 * 24 * 60 * 60 * 1_000_000_000),
    ("w", 7 * 24 * 60 * 60 * 1_000_000_000),
    ("d", 24 * 60 * 60 * 1_000_000_000),
    ("h", 60 * 60 * 1_000_000_000),
    ("m", 60 * 1_000_000_000),
    ("s", 1_000_000_000),
    ("ms", 1_000_000),
    ("\u{b5}s", 1_000),
    ("us", 1_000),
    ("ns", 1),
];

impl Duration {
    /// Create a duration from nanoseconds.
    pub const fn from_nanos(duration: u64) -> Self {
        Self { duration }
    }

    /// Create a duration from milliseconds.
    pub const fn from_millis(millis: u64) -> Self {
        Self {
            duration: millis.saturating_mul(1_000_000),
        }
    }

    /// Create a duration from seconds.
    pub const fn from_secs(secs: u64) -> Self {
        Self {
            duration: secs.saturating_mul(1_000_000_000),
        }
    }

    /// The duration truncated to milliseconds.
    pub const fn as_millis(self) -> u64 {
        self.duration / 1_000_000
    }

    /// Parse a duration such as `1h30m`, `45s`, or `0`.
    ///
    /// A number without a unit is only valid when it is exactly zero, matching
    /// upstream.
    pub fn parse(input: &str) -> Result<Self, ValueError> {
        let mut remaining = input;
        let mut value: Option<u64> = None;

        while !remaining.is_empty() {
            remaining = remaining.trim_start_matches([' ', '\t']);

            // Trailing whitespace is fine.
            if remaining.is_empty() {
                break;
            }

            let Some((number, rest)) = take_longest_number(remaining) else {
                return Err(ValueError::InvalidValue);
            };
            remaining = rest;

            if remaining.is_empty() {
                if number == 0 {
                    value = Some(0);
                    break;
                }
                return Err(ValueError::InvalidValue);
            }

            let Some((factor, rest)) = take_longest_unit(remaining) else {
                return Err(ValueError::InvalidValue);
            };
            remaining = rest;

            let diff = number.saturating_mul(factor);
            value = Some(value.unwrap_or(0).saturating_add(diff));
        }

        value.map(Self::from_nanos).ok_or(ValueError::ValueRequired)
    }
}

/// Longest prefix of `input` that parses as an unsigned decimal integer.
fn take_longest_number(input: &str) -> Option<(u64, &str)> {
    let mut best = None;
    for end in 1..=input.len() {
        let Some(prefix) = input.get(..end) else {
            continue;
        };
        if let Ok(number) = prefix.parse::<u64>() {
            best = Some((number, &input[end..]));
        }
    }
    best
}

/// Longest prefix of `input` that is a known duration unit.
fn take_longest_unit(input: &str) -> Option<(u64, &str)> {
    let mut best = None;
    for end in 1..=input.len() {
        let Some(prefix) = input.get(..end) else {
            continue;
        };
        if let Some((_, factor)) = DURATION_UNITS.iter().find(|(name, _)| *name == prefix) {
            best = Some((*factor, &input[end..]));
        }
    }
    best
}

impl fmt::Display for Duration {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut value = self.duration;
        let mut written = false;
        for (name, factor) in DURATION_UNITS {
            if value < factor {
                continue;
            }
            if written {
                f.write_str(" ")?;
            }
            let remainder = value % factor;
            f.write_fmt(format_args!("{}{}", (value - remainder) / factor, name))?;
            value = remainder;
            written = true;
        }
        Ok(())
    }
}

/// An integer limit with an `unlimited` sentinel.
///
/// Callers construct the field default explicitly. `u64::MAX` is the
/// `unlimited` sentinel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limit {
    /// The configured limit in bytes (or lines), or [`u64::MAX`] for unlimited.
    pub value: u64,
}

impl Limit {
    /// A limit with an explicit value.
    pub const fn new(value: u64) -> Self {
        Self { value }
    }

    /// The `unlimited` sentinel.
    pub const fn unlimited() -> Self {
        Self { value: u64::MAX }
    }

    /// Parse an integer or the literal `unlimited`.
    pub fn parse(value: &str) -> Result<Self, ValueError> {
        if value == "unlimited" {
            return Ok(Self::unlimited());
        }
        Ok(Self::new(parse_u64(value)?))
    }

    /// The configured value, or `None` for unlimited.
    pub fn optional(self) -> Option<u64> {
        (self.value != u64::MAX).then_some(self.value)
    }
}

impl fmt::Display for Limit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.value == u64::MAX {
            f.write_str("unlimited")
        } else {
            f.write_fmt(format_args!("{}", self.value))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Mirrors `cli/args.zig` "parseBool".
    #[test]
    fn parses_booleans() {
        assert_eq!(parse_bool("1"), Ok(true));
        assert_eq!(parse_bool("t"), Ok(true));
        assert_eq!(parse_bool("T"), Ok(true));
        assert_eq!(parse_bool("true"), Ok(true));
        assert_eq!(parse_bool("0"), Ok(false));
        assert_eq!(parse_bool("f"), Ok(false));
        assert_eq!(parse_bool("F"), Ok(false));
        assert_eq!(parse_bool("false"), Ok(false));
        assert_eq!(parse_bool("yes"), Err(ValueError::InvalidValue));
    }

    #[test]
    fn parses_integers_in_any_base() {
        assert_eq!(parse_u32("255"), Ok(255));
        assert_eq!(parse_u32("0xFF"), Ok(255));
        assert_eq!(parse_u32("0o377"), Ok(255));
        assert_eq!(parse_u32("0b1111_1111"), Ok(255));
        assert_eq!(parse_u32(""), Err(ValueError::InvalidValue));
    }

    #[test]
    fn parses_signed_integers() {
        assert_eq!(parse_i32("-15"), Ok(-15));
        assert_eq!(parse_i32("+15"), Ok(15));
        assert_eq!(parse_i32("15"), Ok(15));
    }

    #[test]
    fn splits_quoted_commas() {
        assert_eq!(split_comma("a,b"), vec!["a", "b"]);
        assert_eq!(
            split_comma("light:\"a,b\",dark:c"),
            vec!["light:\"a,b\"", "dark:c"]
        );
    }

    #[test]
    fn unquotes_one_layer() {
        assert_eq!(unquote("\"hello\""), "hello");
        assert_eq!(unquote("hello"), "hello");
        assert_eq!(unquote("\"a"), "\"a");
    }

    // Mirrors `Config.Duration.parseCLI` tests.
    #[test]
    fn parses_durations() {
        assert_eq!(Duration::parse("0"), Ok(Duration::from_nanos(0)));
        assert_eq!(Duration::parse("100ns"), Ok(Duration::from_nanos(100)));
        assert_eq!(Duration::parse("1\u{b5}s"), Ok(Duration::from_nanos(1000)));
        assert_eq!(
            Duration::parse("1\u{b5}s1ns"),
            Ok(Duration::from_nanos(1001))
        );
        assert_eq!(
            Duration::parse("1\u{b5}s 1ns"),
            Ok(Duration::from_nanos(1001))
        );
        assert_eq!(
            Duration::parse(" 1\u{b5}s1ns"),
            Ok(Duration::from_nanos(1001))
        );
        assert_eq!(
            Duration::parse("1\u{b5}s1ns "),
            Ok(Duration::from_nanos(1001))
        );
        assert_eq!(Duration::parse("30s"), Ok(Duration::from_secs(30)));
        assert_eq!(
            Duration::parse("584y 49w 23h 34m 33s 709ms 551\u{b5}s 615ns"),
            Ok(Duration::from_nanos(u64::MAX))
        );
        assert_eq!(Duration::parse("600y"), Ok(Duration::from_nanos(u64::MAX)));
        assert_eq!(Duration::parse("100ns100ns"), Ok(Duration::from_nanos(200)));

        assert_eq!(Duration::parse(""), Err(ValueError::ValueRequired));
        assert_eq!(Duration::parse("1"), Err(ValueError::InvalidValue));
        assert_eq!(Duration::parse("s"), Err(ValueError::InvalidValue));
        assert_eq!(Duration::parse("1x"), Err(ValueError::InvalidValue));
        assert_eq!(Duration::parse("1 "), Err(ValueError::InvalidValue));
    }

    // Mirrors the `Duration.format` tests.
    #[test]
    fn formats_durations() {
        for (index, (name, factor)) in DURATION_UNITS.iter().enumerate() {
            let duration = Duration::from_nanos(*factor);
            let expected = if *name == "us" {
                "1\u{b5}s".to_owned()
            } else {
                format!("1{name}")
            };
            assert_eq!(duration.to_string(), expected, "unit index {index}");
        }

        assert_eq!(
            Duration::from_nanos(u64::MAX).to_string(),
            "584y 49w 23h 34m 33s 709ms 551\u{b5}s 615ns"
        );
    }

    // Mirrors `config/limit.zig` "Limit default and parsing" and "Limit
    // optional".
    #[test]
    fn parses_limits() {
        assert_eq!(Limit::new(42).value, 42);
        assert_eq!(Limit::parse("123"), Ok(Limit::new(123)));
        assert_eq!(Limit::parse("unlimited"), Ok(Limit::unlimited()));
        assert_eq!(Limit::parse("invalid"), Err(ValueError::InvalidValue));
        assert_eq!(Limit::new(42).optional(), Some(42));
        assert_eq!(Limit::unlimited().optional(), None);
        assert_eq!(Limit::new(123).to_string(), "123");
        assert_eq!(Limit::unlimited().to_string(), "unlimited");
    }
}
