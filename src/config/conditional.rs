//! Conditional configuration state.
//!
//! This ports `src/config/conditional.zig`. Conditionals are evaluated against
//! a small typed state rather than an open key/value set, which keeps them
//! exhaustively checked.
//!
//! # Divergence from Ghostty
//!
//! - `Os` is an enum of the target families Mina builds for rather than Zig's
//!   full `std.Target.Os.Tag` list. Unknown targets map to [`Os::Other`].
//! - Only the `theme` key influences configuration loading today. `os` is
//!   recorded so future app state can use it.
//! - There is no user-facing conditional syntax in this Ghostty revision: the
//!   only producer is the light/dark theme pair. The configuration loader marks
//!   theme entries with a theme condition and can re-apply them through
//!   [`super::Config::change_conditional_state`].

use std::fmt;

/// The desktop appearance used for conditionals.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Theme {
    /// Light appearance.
    #[default]
    Light,
    /// Dark appearance.
    Dark,
}

impl Theme {
    /// Parse `light` or `dark`.
    pub fn parse(value: &str) -> Result<Self, super::value::ValueError> {
        match value {
            "light" => Ok(Self::Light),
            "dark" => Ok(Self::Dark),
            _ => Err(super::value::ValueError::InvalidValue),
        }
    }

    /// The upstream spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }

    /// Choose the theme from `MINA_THEME`.
    ///
    /// Mina has no system appearance integration yet, so anything other than
    /// `MINA_THEME=light` selects dark, preserving the previous behavior.
    pub fn from_env() -> Self {
        match std::env::var("MINA_THEME") {
            Ok(value) if value.eq_ignore_ascii_case("light") => Self::Light,
            _ => Self::Dark,
        }
    }
}

impl fmt::Display for Theme {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The target operating system family.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Os {
    /// Linux.
    #[default]
    Linux,
    /// macOS.
    Macos,
    /// Windows.
    Windows,
    /// FreeBSD.
    Freebsd,
    /// NetBSD.
    Netbsd,
    /// OpenBSD.
    Openbsd,
    /// DragonFly BSD.
    Dragonfly,
    /// Solaris.
    Solaris,
    /// illumos.
    Illumos,
    /// Haiku.
    Haiku,
    /// Any other target.
    Other,
}

impl Os {
    /// The current build target.
    pub const fn current() -> Self {
        if cfg!(target_os = "linux") {
            Self::Linux
        } else if cfg!(target_os = "macos") {
            Self::Macos
        } else if cfg!(target_os = "windows") {
            Self::Windows
        } else if cfg!(target_os = "freebsd") {
            Self::Freebsd
        } else if cfg!(target_os = "netbsd") {
            Self::Netbsd
        } else if cfg!(target_os = "openbsd") {
            Self::Openbsd
        } else if cfg!(target_os = "dragonfly") {
            Self::Dragonfly
        } else if cfg!(target_os = "solaris") {
            Self::Solaris
        } else if cfg!(target_os = "illumos") {
            Self::Illumos
        } else if cfg!(target_os = "haiku") {
            Self::Haiku
        } else {
            Self::Other
        }
    }

    /// The upstream spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Linux => "linux",
            Self::Macos => "macos",
            Self::Windows => "windows",
            Self::Freebsd => "freebsd",
            Self::Netbsd => "netbsd",
            Self::Openbsd => "openbsd",
            Self::Dragonfly => "dragonfly",
            Self::Solaris => "solaris",
            Self::Illumos => "illumos",
            Self::Haiku => "haiku",
            Self::Other => "other",
        }
    }
}

/// A configuration key a conditional can test.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    /// The desktop appearance.
    Theme,
    /// The build target.
    Os,
}

impl Key {
    /// All keys, for state-change relevance checks.
    pub const ALL: [Self; 2] = [Self::Theme, Self::Os];

    /// Parse the upstream key name.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "theme" => Some(Self::Theme),
            "os" => Some(Self::Os),
            _ => None,
        }
    }
}

/// The comparison used by a conditional.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    /// Equal.
    Eq,
    /// Not equal.
    Ne,
}

/// A single conditional that can be true or false.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conditional {
    /// The state key to test.
    pub key: Key,
    /// The comparison.
    pub op: Op,
    /// The expected value, in upstream spelling.
    pub value: String,
}

impl Conditional {
    /// Test this conditional against `state`.
    pub fn matches(&self, state: State) -> bool {
        let actual = match self.key {
            Key::Theme => state.theme.as_str(),
            Key::Os => state.os.as_str(),
        };
        let equal = actual == self.value;
        match self.op {
            Op::Eq => equal,
            Op::Ne => !equal,
        }
    }
}

/// The typed state used to evaluate conditionals.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct State {
    /// The desktop appearance.
    pub theme: Theme,
    /// The build target.
    pub os: Os,
}

impl Default for State {
    fn default() -> Self {
        Self {
            theme: Theme::Light,
            os: Os::current(),
        }
    }
}

impl State {
    /// Test a conditional.
    pub fn matches(self, conditional: &Conditional) -> bool {
        conditional.matches(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Mirrors `conditional.zig` "conditional enum match".
    #[test]
    fn conditional_enum_match() {
        let state = State {
            theme: Theme::Dark,
            ..State::default()
        };
        assert!(state.matches(&Conditional {
            key: Key::Theme,
            op: Op::Eq,
            value: "dark".to_owned(),
        }));
        assert!(!state.matches(&Conditional {
            key: Key::Theme,
            op: Op::Ne,
            value: "dark".to_owned(),
        }));
        assert!(state.matches(&Conditional {
            key: Key::Theme,
            op: Op::Ne,
            value: "light".to_owned(),
        }));
    }
}
