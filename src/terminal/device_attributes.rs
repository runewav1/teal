//! Device attributes (DA) requests and responses.
//!
//! This is a port of `src/terminal/device_attributes.zig`.
//!
//! # Divergence from Ghostty
//!
//! Encoders append to a [`String`] instead of writing to a `std.Io.Writer`.
//! Writing to a `String` cannot fail, so the encoders are infallible.
//!
//! [`Feature`], [`ConformanceLevel`], and [`DeviceType`] are transparent
//! newtypes over `u16` with associated constants. Their Ghostty counterparts
//! are non-exhaustive enums, so the newtypes preserve encoding of unnamed
//! values.

use std::fmt::Write as _;

/// The device attribute request type (`CSI c`).
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Req {
    /// Blank (`CSI c`).
    Primary,

    /// `>` (`CSI > c`).
    Secondary,

    /// `=` (`CSI = c`).
    Tertiary,
}

/// Response data for all device attribute queries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Attributes<'a> {
    /// Reply to `CSI c` (DA1).
    pub primary: Primary<'a>,

    /// Reply to `CSI > c` (DA2).
    pub secondary: Secondary,

    /// Reply to `CSI = c` (DA3).
    pub tertiary: Tertiary,
}

impl Attributes<'_> {
    /// Encode the response for the given request type.
    pub fn encode(&self, req: Req, out: &mut String) {
        match req {
            Req::Primary => self.primary.encode(out),
            Req::Secondary => self.secondary.encode(out),
            Req::Tertiary => self.tertiary.encode(out),
        }
    }
}

/// Primary device attributes (DA1).
///
/// Response format: `CSI ? Pp ; Ps... c` where `Pp` is the conformance level
/// and `Ps` are feature flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Primary<'a> {
    /// Conformance level sent as the first parameter.
    pub conformance_level: ConformanceLevel,

    /// Optional feature attributes.
    pub features: &'a [Feature],
}

/// The default DA1 feature set: ANSI color.
const DEFAULT_FEATURES: &[Feature] = &[Feature::ANSI_COLOR];

impl Default for Primary<'_> {
    fn default() -> Self {
        Self {
            conformance_level: ConformanceLevel::VT220,
            features: DEFAULT_FEATURES,
        }
    }
}

impl Primary<'_> {
    /// Encode the primary DA response.
    pub fn encode(&self, out: &mut String) {
        write!(out, "\x1b[?{}", self.conformance_level.cval()).unwrap();
        for feature in self.features {
            write!(out, ";{}", feature.cval()).unwrap();
        }
        out.push('c');
    }
}

/// DA1 feature attribute codes.
#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Feature(pub u16);

impl Feature {
    pub const COLUMNS_132: Self = Self(1);
    pub const PRINTER: Self = Self(2);
    pub const REGIS: Self = Self(3);
    pub const SIXEL: Self = Self(4);
    pub const SELECTIVE_ERASE: Self = Self(6);
    pub const USER_DEFINED_KEYS: Self = Self(8);
    pub const NATIONAL_REPLACEMENT: Self = Self(9);
    pub const TECHNICAL_CHARACTERS: Self = Self(15);
    pub const LOCATOR: Self = Self(16);
    pub const TERMINAL_STATE: Self = Self(17);
    pub const WINDOWING: Self = Self(18);
    pub const HORIZONTAL_SCROLLING: Self = Self(21);
    pub const ANSI_COLOR: Self = Self(22);
    pub const RECTANGULAR_EDITING: Self = Self(28);
    pub const ANSI_TEXT_LOCATOR: Self = Self(29);
    pub const CLIPBOARD: Self = Self(52);

    /// Return the numeric code for this feature.
    pub const fn cval(self) -> u16 {
        self.0
    }
}

/// Secondary device attributes (DA2).
///
/// Response format: `CSI > Pp ; Pv ; Pc c`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Secondary {
    /// Terminal type identifier (`Pp` parameter from the secondary DA
    /// response).
    pub device_type: DeviceType,

    /// Firmware/patch version number.
    pub firmware_version: u16,

    /// ROM cartridge registration number. Always 0 for emulators.
    pub rom_cartridge: u16,
}

impl Default for Secondary {
    fn default() -> Self {
        Self {
            device_type: DeviceType::VT220,
            firmware_version: 0,
            rom_cartridge: 0,
        }
    }
}

impl Secondary {
    /// Encode the secondary DA response.
    pub fn encode(&self, out: &mut String) {
        write!(
            out,
            "\x1b[>{};{};{}c",
            self.device_type.cval(),
            self.firmware_version,
            self.rom_cartridge,
        )
        .unwrap();
    }
}

/// Tertiary device attributes (DA3).
///
/// Response format: `DCS ! | D...D ST` where `D...D` is the unit ID as hex
/// digits (DECRPTUI).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Tertiary {
    /// Unit ID (DECRPTUI), encoded as 8 uppercase hex digits.
    ///
    /// Meaningless for emulators nowadays. The actual DEC manuals appear to
    /// split this into two 16-bit fields, but there is no practical usage, so
    /// this simplifies it.
    pub unit_id: u32,
}

impl Tertiary {
    /// Encode the tertiary DA response.
    pub fn encode(&self, out: &mut String) {
        write!(out, "\x1bP!|{:08X}\x1b\\", self.unit_id).unwrap();
    }
}

/// Conformance level reported as the first parameter (`Pp`) in the primary
/// device attributes (DA1) response.
#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ConformanceLevel(pub u16);

impl ConformanceLevel {
    // VT100-series have per-model values.
    pub const VT100: Self = Self(1);
    pub const VT132: Self = Self(4);
    pub const VT102: Self = Self(6);
    pub const VT131: Self = Self(7);
    pub const VT125: Self = Self(12);

    // VT200+ use 60 + decTerminalID/100.
    /// Level 2 conformance (VT200 series, e.g. VT220, VT240).
    pub const LEVEL_2: Self = Self(62);
    /// Level 3 conformance (VT300 series, e.g. VT320, VT340).
    pub const LEVEL_3: Self = Self(63);
    /// Level 4 conformance (VT400 series, e.g. VT420).
    pub const LEVEL_4: Self = Self(64);
    /// Level 5 conformance (VT500 series, e.g. VT510, VT520, VT525).
    pub const LEVEL_5: Self = Self(65);

    pub const VT101: Self = Self::VT100;
    pub const VT220: Self = Self::LEVEL_2;
    pub const VT240: Self = Self::LEVEL_2;
    pub const VT320: Self = Self::LEVEL_3;
    pub const VT340: Self = Self::LEVEL_3;
    pub const VT420: Self = Self::LEVEL_4;
    pub const VT510: Self = Self::LEVEL_5;
    pub const VT520: Self = Self::LEVEL_5;
    pub const VT525: Self = Self::LEVEL_5;

    /// Return the numeric code for this conformance level.
    pub const fn cval(self) -> u16 {
        self.0
    }
}

/// Terminal type identifier reported as the `Pp` parameter in the secondary
/// device attributes (DA2) response.
///
/// Values correspond to the `decTerminalID` resource in xterm.
#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DeviceType(pub u16);

impl DeviceType {
    pub const VT100: Self = Self(0);
    pub const VT220: Self = Self(1);
    pub const VT240: Self = Self(2);
    pub const VT330: Self = Self(18);
    pub const VT340: Self = Self(19);
    pub const VT320: Self = Self(24);
    pub const VT382: Self = Self(32);
    pub const VT420: Self = Self(41);
    pub const VT510: Self = Self(61);
    pub const VT520: Self = Self(64);
    pub const VT525: Self = Self(65);

    /// Return the numeric code for this device type.
    pub const fn cval(self) -> u16 {
        self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn primary_default() {
        let mut buf = String::new();
        Primary::default().encode(&mut buf);
        assert_eq!(buf, "\x1b[?62;22c");
    }

    #[test]
    fn primary_with_clipboard() {
        let mut buf = String::new();
        Primary {
            features: &[Feature::ANSI_COLOR, Feature::CLIPBOARD],
            ..Default::default()
        }
        .encode(&mut buf);
        assert_eq!(buf, "\x1b[?62;22;52c");
    }

    #[test]
    fn primary_with_multiple_features() {
        let mut buf = String::new();
        Primary {
            conformance_level: ConformanceLevel::VT420,
            features: &[
                Feature::COLUMNS_132,
                Feature::SELECTIVE_ERASE,
                Feature::ANSI_COLOR,
            ],
        }
        .encode(&mut buf);
        assert_eq!(buf, "\x1b[?64;1;6;22c");
    }

    #[test]
    fn primary_no_features() {
        let mut buf = String::new();
        Primary {
            conformance_level: ConformanceLevel::VT100,
            features: &[],
        }
        .encode(&mut buf);
        assert_eq!(buf, "\x1b[?1c");
    }

    #[test]
    fn secondary_default() {
        let mut buf = String::new();
        Secondary::default().encode(&mut buf);
        assert_eq!(buf, "\x1b[>1;0;0c");
    }

    #[test]
    fn tertiary_default() {
        let mut buf = String::new();
        Tertiary::default().encode(&mut buf);
        assert_eq!(buf, "\x1bP!|00000000\x1b\\");
    }

    #[test]
    fn tertiary_custom_unit_id() {
        let mut buf = String::new();
        Tertiary {
            unit_id: 0xAABBCCDD,
        }
        .encode(&mut buf);
        assert_eq!(buf, "\x1bP!|AABBCCDD\x1b\\");
    }
}
