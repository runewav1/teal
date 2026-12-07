//! Kitty OSC 66 grid occupancy and glyph sizing.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextBlock {
    /// Width in unscaled cells.
    pub width: u8,
    /// Integer scale and occupied row count.
    pub scale: u8,
    pub fraction: Option<FractionalSize>,
}

impl TextBlock {
    pub fn columns(self) -> u16 {
        u16::from(self.width) * u16::from(self.scale)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum VAlign {
    Top,
    Bottom,
    Center,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum HAlign {
    Left,
    Right,
    Center,
}

/// OSC 66 scale and alignment for a single-row grapheme.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FractionalSize {
    numerator: u8,
    denominator: u8,
    pub valign: VAlign,
    pub halign: HAlign,
}

impl FractionalSize {
    pub(crate) fn new(
        numerator: u8,
        denominator: u8,
        valign: VAlign,
        halign: HAlign,
    ) -> Option<Self> {
        (numerator != 0 && numerator < denominator && denominator <= 15).then_some(Self {
            numerator,
            denominator,
            valign,
            halign,
        })
    }

    pub(crate) const fn bits(self) -> u16 {
        self.numerator as u16
            | ((self.denominator as u16) << 4)
            | ((self.valign as u16) << 8)
            | ((self.halign as u16) << 10)
    }

    pub(crate) fn from_bits(bits: u16) -> Option<Self> {
        if bits == 0 {
            return None;
        }
        let valign = match (bits >> 8) & 3 {
            0 => VAlign::Top,
            1 => VAlign::Bottom,
            2 => VAlign::Center,
            _ => return None,
        };
        let halign = match (bits >> 10) & 3 {
            0 => HAlign::Left,
            1 => HAlign::Right,
            2 => HAlign::Center,
            _ => return None,
        };
        Self::new((bits & 15) as u8, ((bits >> 4) & 15) as u8, valign, halign)
    }

    pub fn factor(self) -> f32 {
        f32::from(self.numerator) / f32::from(self.denominator)
    }
}
