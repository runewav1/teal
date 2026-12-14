//! Kitty OSC 66 grid occupancy and glyph sizing.

/// Marker stored at the start of a cell's grapheme tail when the cell carries
/// out-of-line text-block metadata.
///
/// OSC 66 payloads are validated as UTF-8, so no real codepoint can collide
/// with a value above [`char::MAX`]. This keeps the metadata in the existing
/// page grapheme storage, which preserves it across row copies, history, and
/// snapshots without growing a cell past eight bytes.
pub const TEXT_BLOCK_META_MARKER: u32 = 0x11_0000;

/// Number of metadata words prepended to the user grapheme tail.
pub const TEXT_BLOCK_META_WORDS: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextBlock {
    /// Width in unscaled cells.
    pub width: u8,
    /// Integer scale and occupied row count.
    pub scale: u8,
    pub fraction: Option<FractionalSize>,
    /// True when the width was calculated from the text instead of the `w`
    /// key. Natural cells may be widened by variation selectors and spacing
    /// marks; explicit cells may not.
    pub natural: bool,
}

impl TextBlock {
    pub fn columns(self) -> u16 {
        u16::from(self.width) * u16::from(self.scale)
    }

    /// Whether two layouts describe the same cells of one character.
    ///
    /// The natural-width flag is derived from how the width was chosen; it is
    /// not part of the protocol metadata that identifies cells of a character,
    /// so a part drawn explicitly over a natural block still matches it.
    pub fn same_cell_params(self, other: Self) -> bool {
        self.width == other.width && self.scale == other.scale && self.fraction == other.fraction
    }
}

/// The part of a text block that was actually drawn, from the `x`, `y`, `c`,
/// and `r` OSC 66 keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockPart {
    /// First block column and row drawn.
    pub x: u8,
    pub y: u8,
    /// Number of columns and rows drawn. Never zero after validation.
    pub columns: u8,
    pub rows: u8,
}

/// Per-cell geometry for a partial text block.
///
/// Unlike a complete block, a part can be redrawn on its own, and its cells
/// can be separated by scrolling or reflow. Each cell therefore stores its
/// complete position in the block, along with the position of the part it was
/// drawn with, so it remains self-describing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockCellMeta {
    /// Layout of the complete block.
    pub layout: TextBlock,
    /// This cell's column and row in the complete block.
    pub x: u8,
    pub y: u8,
    /// The part this cell was drawn with.
    pub part: BlockPart,
}

impl BlockCellMeta {
    /// Encode the cell position and layout into two words.
    pub fn encode(self) -> [u32; 2] {
        let fraction = self.layout.fraction.map_or(0, FractionalSize::bits);
        let first = u32::from(self.x)
            | (u32::from(self.y) << 6)
            | (u32::from(self.layout.width) << 9)
            | (u32::from(self.layout.scale) << 12)
            | (u32::from(self.layout.natural) << 15)
            | (u32::from(fraction) << 16);
        let second = u32::from(self.part.x)
            | (u32::from(self.part.y) << 6)
            | (u32::from(self.part.columns) << 9)
            | (u32::from(self.part.rows) << 15);
        [first, second]
    }

    /// Decode metadata words written by [`Self::encode`].
    pub fn decode(first: u32, second: u32) -> Option<Self> {
        let width = ((first >> 9) & 7) as u8;
        let scale = ((first >> 12) & 7) as u8;
        if width == 0 || scale == 0 {
            return None;
        }
        let fraction = FractionalSize::from_bits(((first >> 16) & 0xFFF) as u16);
        let part = BlockPart {
            x: (second & 63) as u8,
            y: ((second >> 6) & 7) as u8,
            columns: ((second >> 9) & 63) as u8,
            rows: ((second >> 15) & 7) as u8,
        };
        if part.columns == 0 || part.rows == 0 {
            return None;
        }
        Some(Self {
            layout: TextBlock {
                width,
                scale,
                fraction,
                natural: (first >> 15) & 1 != 0,
            },
            x: (first & 63) as u8,
            y: ((first >> 6) & 7) as u8,
            part,
        })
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
