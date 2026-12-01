//! Keyboard modifier bitmasks, macOS option-as-alt translation, and key
//! remapping.
//!
//! This is a port of `src/input/key_mods.zig`.
//!
//! # Divergence from Ghostty
//!
//! - `super` is a Rust keyword, so the modifier field on [`Mods`] and
//!   [`Sides`] is named `super_key`. [`Mod::Super`] itself is unchanged.
//! - [`Mods`] is a plain struct with public fields rather than Zig's packed
//!   struct. [`Mods::int`] and [`Mods::from_int`] use the exact same `u16` bit
//!   layout: shift/ctrl/alt/super in bits 0-3, caps/num lock in bits 4-5, the
//!   four sides in bits 6-9, and six padding bits in bits 10-15. The padding
//!   is exposed as [`Mods::padding`] so `int()`/`from_int()` round-trip every
//!   `u16`; it has no semantic meaning and defaults to zero.
//! - [`ModSide`] replaces the nested `Mod.Side` enum. [`Side`] is provided as
//!   an alias for callers that prefer the upstream spelling.
//! - [`OptionAsAlt`] is a local stand-in for the config type of the same name.
//!   It will be unified with the real config type once the config module is
//!   ported. Its numeric values match `src/input/config.zig`.
//! - [`RemapSet`] stores its mappings in a `Vec<(Mods, Mods)>` instead of an
//!   `AutoArrayHashMapUnmanaged`. Lookup is linear, but insertion order and
//!   "last write wins" behavior match the upstream array hash map, and no
//!   allocator or `deinit` is needed.
//! - [`RemapSet::finalize`] stably groups right-sided mappings before unsided
//!   and left-sided ones. This matches the intent of Ghostty's comparator
//!   (which returns a value based only on its left-hand argument and is not a
//!   strict weak ordering when both entries are right-sided).
//! - `RemapSet.formatEntry` and its formatter tests are omitted because
//!   they depend on the config formatter, which is not ported yet. The parser,
//!   `clone`, and `equal` behavior are ported.
//! - `parseCLI` becomes [`RemapSet::parse_cli`] and takes `Option<&str>`
//!   (`None` and `Some("")` both reset the set). Allocation failures cannot
//!   be reported, so [`ParseError`] only contains the syntax errors plus the
//!   CLI-level `InvalidValue` used by [`RemapSet::parse_cli`].
//! - [`Mask`] keeps the exact `u12` layout as three four-bit `u8` fields.
//!   `match` is renamed to [`Mask::matches`] because `match` is a Rust
//!   keyword.

use std::fmt;

/// Aliases for modifier names.
pub const ALIASES: &[(&str, Mod)] = &[
    ("cmd", Mod::Super),
    ("command", Mod::Super),
    ("opt", Mod::Alt),
    ("option", Mod::Alt),
    ("control", Mod::Ctrl),
];

/// Single modifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Mod {
    Shift,
    Ctrl,
    Alt,
    Super,
}

/// The side of a modifier key that is active.
///
/// This is `Mod.Side` in Ghostty. The numeric values are preserved.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ModSide {
    #[default]
    Left = 0,
    Right = 1,
}

/// Alias for [`ModSide`], matching the upstream `Mod.Side` spelling.
pub type Side = ModSide;

/// The active side for each standard modifier key.
///
/// Note that this doesn't confirm a modifier is pressed; you must check the
/// corresponding bool on [`Mods`] in addition to this.
///
/// Not all platforms support this, check the apprt for more info.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Sides {
    pub shift: ModSide,
    pub ctrl: ModSide,
    pub alt: ModSide,
    pub super_key: ModSide,
}

impl Sides {
    /// Integer value of the four side bits, in the same order as the packed
    /// struct in Ghostty.
    pub const fn int(self) -> u8 {
        (self.shift as u8)
            | ((self.ctrl as u8) << 1)
            | ((self.alt as u8) << 2)
            | ((self.super_key as u8) << 3)
    }

    /// Build the sides from the low four bits of `value`.
    pub const fn from_int(value: u8) -> Self {
        Self {
            shift: side_from_bit(value, 0),
            ctrl: side_from_bit(value, 1),
            alt: side_from_bit(value, 2),
            super_key: side_from_bit(value, 3),
        }
    }
}

/// The standard modifier keys only. Does not include the lock keys, only
/// standard bindable keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Keys {
    pub shift: bool,
    pub ctrl: bool,
    pub alt: bool,
    pub super_key: bool,
}

impl Keys {
    /// Integer value of the four key bits, in the same order as the packed
    /// struct in Ghostty.
    pub fn int(self) -> u8 {
        u8::from(self.shift)
            | (u8::from(self.ctrl) << 1)
            | (u8::from(self.alt) << 2)
            | (u8::from(self.super_key) << 3)
    }

    /// Build the keys from the low four bits of `value`.
    pub const fn from_int(value: u8) -> Self {
        Self {
            shift: value & 0b0001 != 0,
            ctrl: value & 0b0010 != 0,
            alt: value & 0b0100 != 0,
            super_key: value & 0b1000 != 0,
        }
    }
}

/// A bitmask for all key modifiers.
///
/// The `int()` representation matches `ghostty_input_mods_e`/Zig's packed
/// struct backing integer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Mods {
    pub shift: bool,
    pub ctrl: bool,
    pub alt: bool,
    /// Named `super_key` because `super` is a Rust keyword.
    pub super_key: bool,
    pub caps_lock: bool,
    pub num_lock: bool,
    pub sides: Sides,
    /// The six padding bits (positions 10-15) of Ghostty's packed `u16`.
    ///
    /// These have no semantic meaning. They are kept so that [`Mods::int`] and
    /// [`Mods::from_int`] round-trip every possible `u16` value. Values built
    /// through the field API leave this at zero.
    pub padding: u8,
}

impl Mods {
    /// A copy of `self` with every side set to `Right`.
    pub const SIDE_MASK: Self = Self {
        shift: false,
        ctrl: false,
        alt: false,
        super_key: false,
        caps_lock: false,
        num_lock: false,
        sides: Sides {
            shift: ModSide::Right,
            ctrl: ModSide::Right,
            alt: ModSide::Right,
            super_key: ModSide::Right,
        },
        padding: 0,
    };

    /// Integer value of this struct.
    pub fn int(self) -> u16 {
        u16::from(self.shift)
            | (u16::from(self.ctrl) << 1)
            | (u16::from(self.alt) << 2)
            | (u16::from(self.super_key) << 3)
            | (u16::from(self.caps_lock) << 4)
            | (u16::from(self.num_lock) << 5)
            | (u16::from(self.sides.int()) << 6)
            | (u16::from(self.padding & 0x3F) << 10)
    }

    /// Build mods from the same `u16` layout used by [`Mods::int`].
    pub const fn from_int(value: u16) -> Self {
        Self {
            shift: value & (1 << 0) != 0,
            ctrl: value & (1 << 1) != 0,
            alt: value & (1 << 2) != 0,
            super_key: value & (1 << 3) != 0,
            caps_lock: value & (1 << 4) != 0,
            num_lock: value & (1 << 5) != 0,
            sides: Sides::from_int(((value >> 6) & 0x0F) as u8),
            padding: ((value >> 10) & 0x3F) as u8,
        }
    }

    /// Returns true if no modifiers are set.
    pub fn empty(self) -> bool {
        self.int() == 0
    }

    /// Returns true if two mods are equal.
    pub fn equal(self, other: Self) -> bool {
        self.int() == other.int()
    }

    /// Returns only the standard modifier keys.
    pub const fn keys(self) -> Keys {
        Keys {
            shift: self.shift,
            ctrl: self.ctrl,
            alt: self.alt,
            super_key: self.super_key,
        }
    }

    /// Return mods that are only relevant for bindings.
    pub fn binding(self) -> Self {
        Self {
            shift: self.shift,
            ctrl: self.ctrl,
            alt: self.alt,
            super_key: self.super_key,
            ..Self::default()
        }
    }

    /// Perform `self & !other` to remove the other mods from self.
    pub fn unset(self, other: Self) -> Self {
        Self::from_int(self.int() & !other.int())
    }

    /// Returns the mods without locks set.
    pub const fn without_locks(self) -> Self {
        let mut copy = self;
        copy.caps_lock = false;
        copy.num_lock = false;
        copy
    }

    /// Return the mods to use for key translation. This handles settings like
    /// macos-option-as-alt. The translation mods should be used for
    /// translation but never sent back in for the key callback.
    pub fn translation(self, option_as_alt: OptionAsAlt) -> Self {
        let mut result = self;

        // macos-option-as-alt for darwin.
        if cfg!(target_vendor = "apple") {
            // Alt has to be set only on the correct side.
            let unset_alt = match option_as_alt {
                OptionAsAlt::False => false,
                OptionAsAlt::True => true,
                OptionAsAlt::Left => self.sides.alt == ModSide::Left,
                OptionAsAlt::Right => self.sides.alt == ModSide::Right,
            };

            if unset_alt {
                result.alt = false;
            }
        }

        result
    }

    /// Checks to see if super is on (macOS) or ctrl.
    pub const fn ctrl_or_super(self) -> bool {
        if cfg!(target_vendor = "apple") {
            self.super_key
        } else {
            self.ctrl
        }
    }
}

/// Determines the macOS option key behavior.
///
/// This is a minimal local stand-in for `src/input/config.zig`'s
/// `OptionAsAlt`; it will be replaced by the config type when that module is
/// ported. The numeric values match the upstream enum.
#[repr(i32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum OptionAsAlt {
    #[default]
    False = 0,
    True = 1,
    Left = 2,
    Right = 3,
}

/// Errors produced while parsing a key remap.
///
/// `InvalidValue` is only returned by [`RemapSet::parse_cli`], matching
/// Ghostty's translation of the other two errors at the CLI/config layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ParseError {
    MissingAssignment,
    InvalidMod,
    InvalidValue,
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingAssignment => write!(f, "missing '=' in key remap"),
            Self::InvalidMod => write!(f, "invalid modifier in key remap"),
            Self::InvalidValue => write!(f, "invalid key remap value"),
        }
    }
}

impl std::error::Error for ParseError {}

/// Tracks which modifier keys and sides have remappings registered.
/// Used as a fast pre-check before doing expensive map lookups.
///
/// The mask uses separate tracking for left and right sides because remappings
/// can be side-specific (e.g., only remap left_ctrl).
///
/// Note: `left_sides` uses inverted logic where 1 means "left is remapped"
/// even though `ModSide::Left = 0`. This allows efficient bitwise matching
/// since we can AND directly with the side bits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Mask {
    /// Which modifier keys (shift/ctrl/alt/super) have any remapping.
    pub keys: u8,
    /// Which modifiers have left-side remappings (inverted: 1 = left remapped).
    pub left_sides: u8,
    /// Which modifiers have right-side remappings (1 = right remapped).
    pub right_sides: u8,
}

impl Mask {
    /// Integer value of the packed `u12` mask (keys in bits 0-3, left sides in
    /// bits 4-7, right sides in bits 8-11).
    pub fn int(self) -> u16 {
        u16::from(self.keys & 0x0F)
            | (u16::from(self.left_sides & 0x0F) << 4)
            | (u16::from(self.right_sides & 0x0F) << 8)
    }

    /// Build a mask from the packed `u12` layout.
    pub const fn from_int(value: u16) -> Self {
        Self {
            keys: (value & 0x0F) as u8,
            left_sides: ((value >> 4) & 0x0F) as u8,
            right_sides: ((value >> 8) & 0x0F) as u8,
        }
    }

    /// Adds a modifier to the mask, marking it as having a remapping.
    pub fn update(&mut self, mods: Mods) {
        let keys_int = mods.keys().int();

        // OR the new keys into our existing keys mask.
        self.keys |= keys_int;

        // Both Keys and Sides are four bits with matching bit positions. This
        // lets us use `keys_int` to select which side bits to update.
        let sides = mods.sides.int();

        // Update left_sides: set bit if this key is active AND side is left.
        // Since ModSide::Left = 0, we invert the sides so left becomes 1.
        self.left_sides |= keys_int & (!sides & 0x0F);

        // Update right_sides: set bit if this key is active AND side is right.
        self.right_sides |= keys_int & sides;
    }

    /// Returns true if the given mods match any remapping in this mask.
    ///
    /// This is a fast check to avoid expensive map lookups when no remapping
    /// could possibly apply. It checks both that the modifier key is remapped
    /// and that the specific side (left/right) being pressed has a remapping.
    pub fn matches(&self, mods: Mods) -> bool {
        // Find which pressed keys have remappings registered.
        let active = mods.keys().int() & self.keys;
        if active == 0 {
            return false;
        }

        // Check if the pressed side matches a remapped side. For left
        // (side bit 0), `!sides` makes left active; for right, use the side
        // bits directly.
        let sides = mods.sides.int();
        let side_match = ((!sides & 0x0F) & self.left_sides) | (sides & self.right_sides);

        // Final check: is any active (pressed + remapped) key also
        // side-matched?
        (active & side_match) != 0
    }
}

/// Modifier remapping. See `key-remap` in Ghostty's config for detailed docs.
#[derive(Debug, Clone, Default)]
pub struct RemapSet {
    /// Available mappings, in insertion order.
    pub map: Vec<(Mods, Mods)>,

    /// The mask of remapped modifiers that can be used to quickly check if
    /// some input mods need remapping.
    pub mask: Mask,
}

impl RemapSet {
    /// An empty remap set.
    pub fn empty() -> Self {
        Self::default()
    }

    /// Number of mappings in the set.
    pub const fn len(&self) -> usize {
        self.map.len()
    }

    /// True if the set contains no mappings.
    pub const fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    /// Iterate over `(from, to)` mappings in insertion order.
    pub fn iter(&self) -> impl Iterator<Item = &(Mods, Mods)> {
        self.map.iter()
    }

    /// Get the target mapping for `from`, if one exists.
    pub fn get(&self, from: Mods) -> Option<Mods> {
        self.map
            .iter()
            .find(|(key, _)| *key == from)
            .map(|(_, value)| *value)
    }

    /// Parse from CLI input. Required by config.
    ///
    /// `None` and an empty string both reset the set. Syntax errors are
    /// reported as [`ParseError::InvalidValue`], matching Ghostty's config
    /// layer.
    pub fn parse_cli(&mut self, input: Option<&str>) -> Result<(), ParseError> {
        let value = input.unwrap_or("");

        // Empty value resets the set.
        if value.is_empty() {
            self.map.clear();
            self.mask = Mask::default();
            return Ok(());
        }

        self.parse(value).map_err(|err| match err {
            ParseError::MissingAssignment | ParseError::InvalidMod => ParseError::InvalidValue,
            ParseError::InvalidValue => ParseError::InvalidValue,
        })
    }

    /// Parse a modifier remap and add it to the set.
    pub fn parse(&mut self, input: &str) -> Result<(), ParseError> {
        // Find the assignment point ('=').
        let eql_idx = input.find('=').ok_or(ParseError::MissingAssignment)?;

        // The to side defaults to "left" if no explicit side is given. This is
        // because this is the default unsided value provided by the apprts in
        // the current Mods layout.
        let (to_mod, to_side) = parse_mod(&input[eql_idx + 1..])?;
        let to = init_mods(to_mod, to_side.unwrap_or(ModSide::Left));

        // The from side, if sided, is easy and we put it directly into the
        // map.
        let (from_mod, from_side) = parse_mod(&input[..eql_idx])?;
        if let Some(from_side) = from_side {
            let from = init_mods(from_mod, from_side);
            self.put(from, to);
            self.mask.update(from);
            return Ok(());
        }

        // We need to do some combinatorial explosion here for unsided from in
        // order to assign all possible sides.
        let from_left = init_mods(from_mod, ModSide::Left);
        let from_right = init_mods(from_mod, ModSide::Right);
        self.put(from_left, to);
        self.put(from_right, to);

        self.mask.update(from_left);
        self.mask.update(from_right);

        Ok(())
    }

    /// Must be called prior to any remappings so that the mapping is sorted
    /// properly. Otherwise, you will get invalid results.
    pub fn finalize(&mut self) {
        // Ghostty's comparator says a right-sided entry sorts first. Rust
        // requires a strict weak ordering, so use a stable partition instead:
        // any entry with a right side comes before entries with no right side.
        self.map
            .sort_by_key(|(from, _)| (from.int() & Mods::SIDE_MASK.int()) == 0);
    }

    /// Compare if two remap sets are equal. Required by config.
    pub fn equal(&self, other: &Self) -> bool {
        self == other
    }

    /// Returns true if the given mods need remapping.
    pub fn is_remapped(&self, mods: Mods) -> bool {
        self.mask.matches(mods)
    }

    /// Apply a remap to the given mods.
    pub fn apply(&self, mods: Mods) -> Mods {
        if !self.is_remapped(mods) {
            return mods;
        }

        let mods_binding = mods.keys().int();
        let mods_sides = mods.sides.int();

        for (from, to) in &self.map {
            let from_binding = from.keys().int();
            if mods_binding & from_binding != from_binding {
                continue;
            }

            let from_sides = from.sides.int();
            if (mods_sides ^ from_sides) & from_binding != 0 {
                continue;
            }

            let mut mods_int = mods.int();
            mods_int &= !from.int();
            mods_int |= to.int();
            return Mods::from_int(mods_int);
        }

        unreachable!("RemapSet mask matched but no remapping applied")
    }

    /// Insert or overwrite a mapping, preserving the position of an existing
    /// key just like `AutoArrayHashMapUnmanaged.put`.
    fn put(&mut self, from: Mods, to: Mods) {
        if let Some(entry) = self.map.iter_mut().find(|(key, _)| *key == from) {
            entry.1 = to;
        } else {
            self.map.push((from, to));
        }
    }
}

impl PartialEq for RemapSet {
    fn eq(&self, other: &Self) -> bool {
        if self.map.len() != other.map.len() {
            return false;
        }

        for (from, to) in &self.map {
            match other.get(*from) {
                Some(other_to) if other_to.equal(*to) => {}
                _ => return false,
            }
        }

        true
    }
}

impl Eq for RemapSet {}

/// Parses a single modifier in a single remapping string. E.g. `ctrl` or
/// `left_shift`.
fn parse_mod(input: &str) -> Result<(Mod, Option<ModSide>), ParseError> {
    let (side_str, mod_str) = if let Some(idx) = input.find('_') {
        (&input[..idx], &input[idx + 1..])
    } else {
        ("", input)
    };

    let modifier = match mod_str {
        "shift" => Mod::Shift,
        "ctrl" => Mod::Ctrl,
        "alt" => Mod::Alt,
        "super" => Mod::Super,
        _ => {
            let mut found = None;
            for (alias, modifier) in ALIASES {
                if *alias == mod_str {
                    found = Some(*modifier);
                    break;
                }
            }

            found.ok_or(ParseError::InvalidMod)?
        }
    };

    let side = if !side_str.is_empty() {
        Some(match side_str {
            "left" => ModSide::Left,
            "right" => ModSide::Right,
            _ => return Err(ParseError::InvalidMod),
        })
    } else {
        None
    };

    Ok((modifier, side))
}

/// Initialize mods with a single modifier set to the given side.
fn init_mods(modifier: Mod, side: ModSide) -> Mods {
    let mut mods = Mods::default();
    match modifier {
        Mod::Shift => {
            mods.shift = true;
            mods.sides.shift = side;
        }
        Mod::Ctrl => {
            mods.ctrl = true;
            mods.sides.ctrl = side;
        }
        Mod::Alt => {
            mods.alt = true;
            mods.sides.alt = side;
        }
        Mod::Super => {
            mods.super_key = true;
            mods.sides.super_key = side;
        }
    }
    mods
}

const fn side_from_bit(value: u8, bit: u8) -> ModSide {
    if value & (1 << bit) != 0 {
        ModSide::Right
    } else {
        ModSide::Left
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mods_int_layout() {
        assert_eq!(0, Mods::default().int());
        assert_eq!(
            0b0000_0001,
            Mods {
                shift: true,
                ..Mods::default()
            }
            .int()
        );
    }

    #[test]
    fn translation_macos_option_as_alt() {
        // Upstream skips this test on non-Darwin targets.
        if !cfg!(target_vendor = "apple") {
            return;
        }

        // Unset
        {
            let mods = Mods::default();
            let result = mods.translation(OptionAsAlt::True);
            assert_eq!(mods, result);
        }

        // Set
        {
            let mods = Mods {
                alt: true,
                ..Mods::default()
            };
            let result = mods.translation(OptionAsAlt::True);
            assert_eq!(Mods::default(), result);
        }

        // Set but disabled
        {
            let mods = Mods {
                alt: true,
                ..Mods::default()
            };
            let result = mods.translation(OptionAsAlt::False);
            assert_eq!(mods, result);
        }

        // Set wrong side
        {
            let mods = Mods {
                alt: true,
                sides: Sides {
                    alt: ModSide::Right,
                    ..Sides::default()
                },
                ..Mods::default()
            };
            let result = mods.translation(OptionAsAlt::Left);
            assert_eq!(mods, result);
        }
        {
            let mods = Mods {
                alt: true,
                sides: Sides {
                    alt: ModSide::Left,
                    ..Sides::default()
                },
                ..Mods::default()
            };
            let result = mods.translation(OptionAsAlt::Right);
            assert_eq!(mods, result);
        }

        // Set with other mods
        {
            let mods = Mods {
                alt: true,
                shift: true,
                ..Mods::default()
            };
            let result = mods.translation(OptionAsAlt::True);
            assert_eq!(
                Mods {
                    shift: true,
                    ..Mods::default()
                },
                result
            );
        }
    }

    #[test]
    fn remap_unsided_creates_both_left_and_right_mappings() {
        let mut set = RemapSet::empty();
        set.parse("ctrl=super").unwrap();
        set.finalize();

        assert_eq!(
            Mods {
                super_key: true,
                sides: Sides {
                    super_key: ModSide::Left,
                    ..Sides::default()
                },
                ..Mods::default()
            },
            set.apply(Mods {
                ctrl: true,
                sides: Sides {
                    ctrl: ModSide::Left,
                    ..Sides::default()
                },
                ..Mods::default()
            }),
        );
        assert_eq!(
            Mods {
                super_key: true,
                sides: Sides {
                    super_key: ModSide::Left,
                    ..Sides::default()
                },
                ..Mods::default()
            },
            set.apply(Mods {
                ctrl: true,
                sides: Sides {
                    ctrl: ModSide::Right,
                    ..Sides::default()
                },
                ..Mods::default()
            }),
        );
    }

    #[test]
    fn remap_sided_from_only_maps_that_side() {
        let mut set = RemapSet::empty();
        set.parse("left_alt=ctrl").unwrap();
        set.finalize();

        let left_alt = Mods {
            alt: true,
            sides: Sides {
                alt: ModSide::Left,
                ..Sides::default()
            },
            ..Mods::default()
        };
        let left_ctrl = Mods {
            ctrl: true,
            sides: Sides {
                ctrl: ModSide::Left,
                ..Sides::default()
            },
            ..Mods::default()
        };
        assert_eq!(left_ctrl, set.apply(left_alt));

        let right_alt = Mods {
            alt: true,
            sides: Sides {
                alt: ModSide::Right,
                ..Sides::default()
            },
            ..Mods::default()
        };
        assert_eq!(right_alt, set.apply(right_alt));
    }

    #[test]
    fn remap_sided_to() {
        let mut set = RemapSet::empty();
        set.parse("ctrl=right_super").unwrap();
        set.finalize();

        let left_ctrl = Mods {
            ctrl: true,
            sides: Sides {
                ctrl: ModSide::Left,
                ..Sides::default()
            },
            ..Mods::default()
        };
        let right_super = Mods {
            super_key: true,
            sides: Sides {
                super_key: ModSide::Right,
                ..Sides::default()
            },
            ..Mods::default()
        };
        assert_eq!(right_super, set.apply(left_ctrl));
    }

    #[test]
    fn remap_both_sides_specified() {
        let mut set = RemapSet::empty();
        set.parse("left_shift=right_ctrl").unwrap();
        set.finalize();

        let left_shift = Mods {
            shift: true,
            sides: Sides {
                shift: ModSide::Left,
                ..Sides::default()
            },
            ..Mods::default()
        };
        let right_ctrl = Mods {
            ctrl: true,
            sides: Sides {
                ctrl: ModSide::Right,
                ..Sides::default()
            },
            ..Mods::default()
        };
        assert_eq!(right_ctrl, set.apply(left_shift));
    }

    #[test]
    fn remap_multiple_parses_accumulate() {
        let mut set = RemapSet::empty();
        set.parse("left_ctrl=super").unwrap();
        set.parse("left_alt=ctrl").unwrap();
        set.finalize();

        let left_ctrl = Mods {
            ctrl: true,
            sides: Sides {
                ctrl: ModSide::Left,
                ..Sides::default()
            },
            ..Mods::default()
        };
        let left_super = Mods {
            super_key: true,
            sides: Sides {
                super_key: ModSide::Left,
                ..Sides::default()
            },
            ..Mods::default()
        };
        assert_eq!(left_super, set.apply(left_ctrl));

        let left_alt = Mods {
            alt: true,
            sides: Sides {
                alt: ModSide::Left,
                ..Sides::default()
            },
            ..Mods::default()
        };
        let left_ctrl_result = Mods {
            ctrl: true,
            sides: Sides {
                ctrl: ModSide::Left,
                ..Sides::default()
            },
            ..Mods::default()
        };
        assert_eq!(left_ctrl_result, set.apply(left_alt));
    }

    #[test]
    fn remap_error_on_missing_assignment() {
        let mut set = RemapSet::empty();
        assert_eq!(Err(ParseError::MissingAssignment), set.parse("ctrl"));
        assert_eq!(Err(ParseError::MissingAssignment), set.parse(""));
    }

    #[test]
    fn remap_error_on_invalid_modifier() {
        let mut set = RemapSet::empty();
        assert_eq!(Err(ParseError::InvalidMod), set.parse("invalid=ctrl"));
        assert_eq!(Err(ParseError::InvalidMod), set.parse("ctrl=invalid"));
        assert_eq!(Err(ParseError::InvalidMod), set.parse("middle_ctrl=super"));
    }

    #[test]
    fn remap_is_remapped_checks_mask() {
        let mut set = RemapSet::empty();
        set.parse("ctrl=super").unwrap();
        set.finalize();

        assert!(set.is_remapped(Mods {
            ctrl: true,
            ..Mods::default()
        }));
        assert!(!set.is_remapped(Mods {
            alt: true,
            ..Mods::default()
        }));
        assert!(!set.is_remapped(Mods {
            shift: true,
            ..Mods::default()
        }));
    }

    #[test]
    fn remap_clone_creates_independent_copy() {
        let mut set = RemapSet::empty();
        set.parse("ctrl=super").unwrap();
        set.finalize();

        let cloned = set.clone();

        assert!(set.equal(&cloned));
        assert!(cloned.is_remapped(Mods {
            ctrl: true,
            ..Mods::default()
        }));
    }

    #[test]
    fn remap_equal_compares_correctly() {
        let mut set1 = RemapSet::empty();
        let mut set2 = RemapSet::empty();

        assert!(set1.equal(&set2));

        set1.parse("ctrl=super").unwrap();
        assert!(!set1.equal(&set2));

        set2.parse("ctrl=super").unwrap();
        assert!(set1.equal(&set2));

        set1.parse("alt=shift").unwrap();
        assert!(!set1.equal(&set2));
    }

    #[test]
    fn remap_parse_cli_basic() {
        let mut set = RemapSet::empty();
        set.parse_cli(Some("ctrl=super")).unwrap();
        assert_eq!(2, set.len());
    }

    #[test]
    fn remap_parse_cli_empty_clears() {
        let mut set = RemapSet::empty();
        set.parse_cli(Some("ctrl=super")).unwrap();
        assert_eq!(2, set.len());

        set.parse_cli(Some("")).unwrap();
        assert_eq!(0, set.len());
    }

    #[test]
    fn remap_parse_cli_invalid() {
        let mut set = RemapSet::empty();
        assert_eq!(
            Err(ParseError::InvalidValue),
            set.parse_cli(Some("foo=bar"))
        );
        assert_eq!(Err(ParseError::InvalidValue), set.parse_cli(Some("ctrl")));
    }

    #[test]
    fn remap_parse_aliased_modifiers() {
        let mut set = RemapSet::empty();
        set.parse("cmd=ctrl").unwrap();
        set.finalize();

        let left_super = Mods {
            super_key: true,
            sides: Sides {
                super_key: ModSide::Left,
                ..Sides::default()
            },
            ..Mods::default()
        };
        let left_ctrl = Mods {
            ctrl: true,
            sides: Sides {
                ctrl: ModSide::Left,
                ..Sides::default()
            },
            ..Mods::default()
        };
        assert_eq!(left_ctrl, set.apply(left_super));
    }

    #[test]
    fn remap_parse_aliased_modifiers_command() {
        let mut set = RemapSet::empty();
        set.parse("command=alt").unwrap();
        set.finalize();

        let left_super = Mods {
            super_key: true,
            sides: Sides {
                super_key: ModSide::Left,
                ..Sides::default()
            },
            ..Mods::default()
        };
        let left_alt = Mods {
            alt: true,
            sides: Sides {
                alt: ModSide::Left,
                ..Sides::default()
            },
            ..Mods::default()
        };
        assert_eq!(left_alt, set.apply(left_super));
    }

    #[test]
    fn remap_parse_aliased_modifiers_opt_and_option() {
        let mut set = RemapSet::empty();
        set.parse("opt=super").unwrap();
        set.finalize();

        let left_alt = Mods {
            alt: true,
            sides: Sides {
                alt: ModSide::Left,
                ..Sides::default()
            },
            ..Mods::default()
        };
        let left_super = Mods {
            super_key: true,
            sides: Sides {
                super_key: ModSide::Left,
                ..Sides::default()
            },
            ..Mods::default()
        };
        assert_eq!(left_super, set.apply(left_alt));

        set = RemapSet::empty();

        set.parse("option=shift").unwrap();
        set.finalize();

        let left_shift = Mods {
            shift: true,
            sides: Sides {
                shift: ModSide::Left,
                ..Sides::default()
            },
            ..Mods::default()
        };
        assert_eq!(left_shift, set.apply(left_alt));
    }

    #[test]
    fn remap_parse_aliased_modifiers_control() {
        let mut set = RemapSet::empty();
        set.parse("control=super").unwrap();
        set.finalize();

        let left_ctrl = Mods {
            ctrl: true,
            sides: Sides {
                ctrl: ModSide::Left,
                ..Sides::default()
            },
            ..Mods::default()
        };
        let left_super = Mods {
            super_key: true,
            sides: Sides {
                super_key: ModSide::Left,
                ..Sides::default()
            },
            ..Mods::default()
        };
        assert_eq!(left_super, set.apply(left_ctrl));
    }

    #[test]
    fn remap_parse_aliased_modifiers_on_target_side() {
        let mut set = RemapSet::empty();
        set.parse("alt=cmd").unwrap();
        set.finalize();

        let left_alt = Mods {
            alt: true,
            sides: Sides {
                alt: ModSide::Left,
                ..Sides::default()
            },
            ..Mods::default()
        };
        let left_super = Mods {
            super_key: true,
            sides: Sides {
                super_key: ModSide::Left,
                ..Sides::default()
            },
            ..Mods::default()
        };
        assert_eq!(left_super, set.apply(left_alt));
    }
}
