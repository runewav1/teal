//! Mouse input types.
//!
//! This is a port of `src/input/mouse.zig`.
//!
//! # Divergence from Ghostty
//!
//! The libghostty C ABI mirrors in `include/ghostty.h` are not part of this
//! port. [`Action`], [`ButtonState`], and [`Button`] keep their `c_int`
//! (`i32`) representation from upstream. [`Momentum`] and [`PressureStage`]
//! use `u8` because Rust has no `u3`/`u2` integer types; the numeric values
//! are unchanged.
//!
//! [`ScrollMods`] is a plain Rust struct with public fields rather than a
//! `packed struct(u8)`. [`ScrollMods::int`] and [`ScrollMods::from_int`]
//! preserve the packed bit layout: `precision` in bit 0, `momentum` in bits
//! 1-3, and four bits of padding.
//!
//! `Button.max` is ported as [`Button::MAX`], holding the numeric maximum
//! value rather than the enum member at that value.

/// The type of action associated with a mouse event. This is different
/// from [`ButtonState`] because button state is simply the current state
/// of a mouse button but an action is something that triggers via
/// a GUI event and supports more.
#[repr(i32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Action {
    #[default]
    Press = 0,
    Release = 1,
    Motion = 2,
}

/// The state of a mouse button.
///
/// This is backed by an `i32` so we can use this as-is for an embedding API.
#[repr(i32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ButtonState {
    Release = 0,
    Press = 1,
}

/// Possible mouse buttons. We only track up to 11 because that's the maximum
/// button input that terminal mouse tracking handles without becoming
/// ambiguous.
///
/// It's a bit silly to name numbers like this but given it's a restricted
/// set, it feels better than passing around raw numeric literals.
///
/// This is backed by an `i32` so we can use this as-is for an embedding API.
#[repr(i32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Button {
    Unknown = 0,
    Left = 1,
    Right = 2,
    Middle = 3,
    Four = 4,
    Five = 5,
    Six = 6,
    Seven = 7,
    Eight = 8,
    Nine = 9,
    Ten = 10,
    Eleven = 11,
}

impl Button {
    /// The maximum value in this enum. Since the values start at zero, a
    /// densely packed array indexed by this enum needs `MAX + 1` elements.
    pub const MAX: u8 = 11;
}

/// The "momentum" of a mouse scroll event. This matches the macOS events
/// because it is the only reliable source right now of momentum events.
/// This is used to handle "inertial scrolling" (i.e. flicking).
///
/// <https://developer.apple.com/documentation/appkit/nseventphase>
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Momentum {
    #[default]
    None = 0,
    Began = 1,
    Stationary = 2,
    Changed = 3,
    Ended = 4,
    Cancelled = 5,
    MayBegin = 6,
}

impl Momentum {
    /// Build a momentum value from its numeric representation.
    ///
    /// Unknown values map to [`Momentum::None`], mirroring the fact that the
    /// upstream packed field only has room for values 0 through 6.
    pub const fn from_int(value: u8) -> Self {
        match value {
            1 => Self::Began,
            2 => Self::Stationary,
            3 => Self::Changed,
            4 => Self::Ended,
            5 => Self::Cancelled,
            6 => Self::MayBegin,
            _ => Self::None,
        }
    }
}

/// The pressure stage of a pressure-sensitive input device.
///
/// This currently only supports the stages that macOS supports.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum PressureStage {
    /// The input device is unpressed.
    #[default]
    None = 0,

    /// The input device is pressed a normal amount. On macOS trackpads,
    /// this is after a "click".
    Normal = 1,

    /// The input device is pressed a deep amount. On macOS trackpads,
    /// this is after a "force click".
    Deep = 2,
}

/// The bitmask for mods for scroll events.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct ScrollMods {
    /// True if this is a high-precision scroll event. For example, Apple
    /// devices such as Magic Mouse, trackpads, etc. are high-precision
    /// and send very detailed scroll events.
    pub precision: bool,

    /// The momentum phase (if available, supported) of the scroll event.
    /// This is used to handle "inertial scrolling" (i.e. flicking).
    pub momentum: Momentum,
}

impl ScrollMods {
    /// The value as a bit field. Bit order matches the Zig packed struct.
    pub const fn int(self) -> u8 {
        (self.precision as u8) | ((self.momentum as u8) << 1)
    }

    /// Build scroll mods from the low four bits of `value`.
    ///
    /// The upper four bits are padding and are ignored.
    pub const fn from_int(value: u8) -> Self {
        Self {
            precision: value & 0b0000_0001 != 0,
            momentum: Momentum::from_int((value >> 1) & 0b0000_0111),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scroll_mods_bits() {
        assert_eq!(0, ScrollMods::default().int());
        assert_eq!(
            0b0000_0001,
            ScrollMods {
                precision: true,
                ..Default::default()
            }
            .int()
        );
    }
}
