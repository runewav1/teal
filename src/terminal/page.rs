//! Terminal page cell and row representations.
//!
//! This begins the port of `src/terminal/page.zig`. It currently contains the
//! fixed-layout [`Cell`] and [`Row`] types; the page arena, style/hyperlink
//! sets, and grapheme storage will follow.

use super::size::Offset;

/// A cell represents a single terminal grid cell.
///
/// The zero value must be a valid cell representing empty, since page backing
/// memory is zero-initialized.
///
/// This is `packed struct(u64)` in Ghostty:
///
/// | field | bits |
/// | --- | --- |
/// | `content_tag` | 0-1 |
/// | `content` | 2-25 |
/// | `style_id` | 26-41 |
/// | `wide` | 42-43 |
/// | `protected` | 44 |
/// | `hyperlink` | 45 |
/// | `semantic_content` | 46-47 |
/// | padding | 48-63 |
#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Cell(u64);

const CONTENT_TAG_SHIFT: u32 = 0;
const CONTENT_SHIFT: u32 = 2;
const STYLE_ID_SHIFT: u32 = 26;
const WIDE_SHIFT: u32 = 42;
const PROTECTED_SHIFT: u32 = 44;
const HYPERLINK_SHIFT: u32 = 45;
const SEMANTIC_SHIFT: u32 = 46;

const TAG_MASK: u64 = 0b11 << CONTENT_TAG_SHIFT;
const CONTENT_CODEPOINT_MASK: u64 = 0x1F_FFFF << CONTENT_SHIFT;
const CONTENT_PALETTE_MASK: u64 = 0xFF << CONTENT_SHIFT;
const STYLE_ID_MASK: u64 = 0xFFFF << STYLE_ID_SHIFT;
const WIDE_MASK: u64 = 0b11 << WIDE_SHIFT;
const PROTECTED_BIT: u64 = 1 << PROTECTED_SHIFT;
const HYPERLINK_BIT: u64 = 1 << HYPERLINK_SHIFT;
const SEMANTIC_MASK: u64 = 0b11 << SEMANTIC_SHIFT;

/// The content tag of a cell.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ContentTag {
    /// A single codepoint, which may be zero for an empty cell.
    #[default]
    Codepoint = 0,

    /// A codepoint that is part of a multi-codepoint grapheme cluster.
    CodepointGrapheme = 1,

    /// The cell has no text but only a palette background color.
    BgColorPalette = 2,

    /// The cell has no text but only an RGB background color.
    BgColorRgb = 3,
}

impl ContentTag {
    const fn from_u8(value: u64) -> Self {
        match value {
            0 => Self::Codepoint,
            1 => Self::CodepointGrapheme,
            2 => Self::BgColorPalette,
            _ => Self::BgColorRgb,
        }
    }
}

/// A cell's wide/spacer state.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Wide {
    /// Not a wide character; the cell is one column wide.
    #[default]
    Narrow = 0,

    /// Wide character; the cell takes two columns.
    Wide = 1,

    /// Spacer after a wide character. Do not render.
    SpacerTail = 2,

    /// Spacer at the end of a soft-wrapped line, indicating that a wide
    /// character continues on the next line.
    SpacerHead = 3,
}

impl Wide {
    const fn from_u8(value: u64) -> Self {
        match value {
            0 => Self::Narrow,
            1 => Self::Wide,
            2 => Self::SpacerTail,
            _ => Self::SpacerHead,
        }
    }
}

/// The semantic type of a cell's content.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SemanticContent {
    /// Regular output content, such as command output.
    #[default]
    Output = 0,

    /// Content that is part of user input.
    Input = 1,

    /// Content that is part of a prompt emitted by the application.
    Prompt = 2,
}

impl SemanticContent {
    const fn from_u8(value: u64) -> Self {
        match value {
            0 => Self::Output,
            1 => Self::Input,
            _ => Self::Prompt,
        }
    }
}

/// The RGB payload used by background-color cells.
///
/// This mirrors `Cell.RGB` in Ghostty, which is a packed 24-bit struct stored
/// directly in the cell's content bits.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct CellRgb {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl Cell {
    /// The bit mask covering the content tag.
    pub const MASK_CONTENT_TAG: u64 = TAG_MASK;

    /// The bit mask covering the style ID.
    pub const MASK_STYLE_ID: u64 = STYLE_ID_MASK;

    /// The bit mask covering the codepoint data bits of the content field,
    /// excluding the union padding next to it.
    pub const MASK_CODEPOINT: u64 = CONTENT_CODEPOINT_MASK;

    /// The bit mask covering the `wide` field.
    pub const MASK_WIDE: u64 = WIDE_MASK;

    /// Build a cell containing only the given codepoint.
    pub fn init(cp: u32) -> Self {
        debug_assert!(cp <= 0x1F_FFFF);
        Self((u64::from(cp) << CONTENT_SHIFT) & CONTENT_CODEPOINT_MASK)
    }

    /// The backing integer of this cell.
    pub const fn bits(self) -> u64 {
        self.0
    }

    /// Build a cell from raw bits.
    pub const fn from_bits(bits: u64) -> Self {
        Self(bits)
    }

    /// True if the cell's backing bits are all zero.
    pub const fn is_zero(self) -> bool {
        self.0 == 0
    }

    pub const fn content_tag(self) -> ContentTag {
        ContentTag::from_u8((self.0 & TAG_MASK) >> CONTENT_TAG_SHIFT)
    }

    pub fn set_content_tag(&mut self, tag: ContentTag) {
        self.0 = (self.0 & !TAG_MASK) | ((tag as u64) << CONTENT_TAG_SHIFT);
    }

    /// The codepoint in this cell.
    ///
    /// If [`Cell::has_grapheme`] is true this is the first codepoint of the
    /// grapheme cluster. Background-color cells return zero.
    pub const fn codepoint(self) -> u32 {
        match self.content_tag() {
            ContentTag::Codepoint | ContentTag::CodepointGrapheme => {
                ((self.0 & CONTENT_CODEPOINT_MASK) >> CONTENT_SHIFT) as u32
            }
            ContentTag::BgColorPalette | ContentTag::BgColorRgb => 0,
        }
    }

    pub fn set_codepoint(&mut self, cp: u32) {
        debug_assert!(cp <= 0x1F_FFFF);
        self.0 = (self.0 & !CONTENT_CODEPOINT_MASK)
            | ((u64::from(cp) << CONTENT_SHIFT) & CONTENT_CODEPOINT_MASK);
    }

    /// The palette index for a background-color-palette cell.
    pub const fn content_palette(self) -> u8 {
        ((self.0 & CONTENT_PALETTE_MASK) >> CONTENT_SHIFT) as u8
    }

    /// Make this a background-color-palette cell.
    pub fn set_content_palette(&mut self, idx: u8) {
        self.set_content_tag(ContentTag::BgColorPalette);
        self.0 = (self.0 & !CONTENT_PALETTE_MASK) | (u64::from(idx) << CONTENT_SHIFT);
    }

    /// The RGB value for a background-color-RGB cell.
    pub const fn content_rgb(self) -> CellRgb {
        let data = (self.0 & 0xFF_FFFF << CONTENT_SHIFT) >> CONTENT_SHIFT;
        CellRgb {
            r: data as u8,
            g: (data >> 8) as u8,
            b: (data >> 16) as u8,
        }
    }

    /// Make this a background-color-RGB cell.
    pub fn set_content_rgb(&mut self, rgb: CellRgb) {
        self.set_content_tag(ContentTag::BgColorRgb);
        let data = u64::from(rgb.r) | (u64::from(rgb.g) << 8) | (u64::from(rgb.b) << 16);
        self.0 = (self.0 & !(0xFF_FFFF << CONTENT_SHIFT)) | (data << CONTENT_SHIFT);
    }

    pub const fn style_id(self) -> u16 {
        ((self.0 & STYLE_ID_MASK) >> STYLE_ID_SHIFT) as u16
    }

    pub fn set_style_id(&mut self, id: u16) {
        self.0 = (self.0 & !STYLE_ID_MASK) | ((u64::from(id) << STYLE_ID_SHIFT) & STYLE_ID_MASK);
    }

    pub const fn wide(self) -> Wide {
        Wide::from_u8((self.0 & WIDE_MASK) >> WIDE_SHIFT)
    }

    pub fn set_wide(&mut self, wide: Wide) {
        self.0 = (self.0 & !WIDE_MASK) | ((wide as u64) << WIDE_SHIFT);
    }

    pub const fn is_protected(self) -> bool {
        self.0 & PROTECTED_BIT != 0
    }

    pub fn set_protected(&mut self, value: bool) {
        if value {
            self.0 |= PROTECTED_BIT;
        } else {
            self.0 &= !PROTECTED_BIT;
        }
    }

    pub const fn is_hyperlink(self) -> bool {
        self.0 & HYPERLINK_BIT != 0
    }

    pub fn set_hyperlink(&mut self, value: bool) {
        if value {
            self.0 |= HYPERLINK_BIT;
        } else {
            self.0 &= !HYPERLINK_BIT;
        }
    }

    pub const fn semantic_content(self) -> SemanticContent {
        SemanticContent::from_u8((self.0 & SEMANTIC_MASK) >> SEMANTIC_SHIFT)
    }

    pub fn set_semantic_content(&mut self, value: SemanticContent) {
        self.0 = (self.0 & !SEMANTIC_MASK) | ((value as u64) << SEMANTIC_SHIFT);
    }

    /// Returns true if this cell represents a cell with text to render.
    ///
    /// This is false for blank text, background-only cells, and Kitty
    /// graphics placeholders.
    pub const fn has_text(self) -> bool {
        match self.content_tag() {
            ContentTag::Codepoint | ContentTag::CodepointGrapheme => self.codepoint() != 0,
            ContentTag::BgColorPalette | ContentTag::BgColorRgb => false,
        }
    }

    /// The width in grid cells that this cell takes up.
    pub const fn grid_width(self) -> u8 {
        match self.wide() {
            Wide::Narrow | Wide::SpacerHead | Wide::SpacerTail => 1,
            Wide::Wide => 2,
        }
    }

    /// True if the cell has a non-default style.
    pub const fn has_styling(self) -> bool {
        self.style_id() != super::style::DEFAULT_ID
    }

    /// Returns true if the cell has no text or styling.
    pub const fn is_empty(self) -> bool {
        match self.content_tag() {
            // Textual cells are empty if they have no text and are narrow.
            // The "narrow" requirement is because wide spacers are
            // meaningful.
            ContentTag::Codepoint | ContentTag::CodepointGrapheme => {
                !self.has_text() && matches!(self.wide(), Wide::Narrow)
            }
            ContentTag::BgColorPalette | ContentTag::BgColorRgb => false,
        }
    }

    /// True if this cell is part of a multi-codepoint grapheme cluster.
    pub const fn has_grapheme(self) -> bool {
        matches!(self.content_tag(), ContentTag::CodepointGrapheme)
    }

    /// Returns true if the set of cells has text in it.
    pub fn has_text_any(cells: &[Cell]) -> bool {
        cells.iter().any(|cell| cell.has_text())
    }

    /// Returns true if every cell in the set is empty.
    pub fn is_empty_all(cells: &[Cell]) -> bool {
        cells.iter().all(|cell| cell.is_empty())
    }
}

/// A row of cells in a page.
///
/// This is `packed struct(u64)` in Ghostty:
///
/// | field | bits |
/// | --- | --- |
/// | `cells` | 0-31 |
/// | `wrap` | 32 |
/// | `wrap_continuation` | 33 |
/// | `grapheme` | 34 |
/// | `styled` | 35 |
/// | `hyperlink` | 36 |
/// | `semantic_prompt` | 37-38 |
/// | `kitty_virtual_placeholder` | 39 |
/// | `dirty` | 40 |
/// | `blank` | 41 |
/// | padding | 42-63 |
#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Row(u64);

const ROW_CELLS_MASK: u64 = 0xFF_FFFFFF;
const ROW_WRAP_SHIFT: u32 = 32;
const ROW_WRAP_CONTINUATION_SHIFT: u32 = 33;
const ROW_GRAPHEME_SHIFT: u32 = 34;
const ROW_STYLED_SHIFT: u32 = 35;
const ROW_HYPERLINK_SHIFT: u32 = 36;
const ROW_SEMANTIC_PROMPT_SHIFT: u32 = 37;
const ROW_KITTY_PLACEHOLDER_SHIFT: u32 = 39;
const ROW_DIRTY_SHIFT: u32 = 40;
const ROW_BLANK_SHIFT: u32 = 41;

const ROW_SEMANTIC_PROMPT_MASK: u64 = 0b11 << ROW_SEMANTIC_PROMPT_SHIFT;

/// The semantic prompt state of a row.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SemanticPrompt {
    /// No prompt cells in this row.
    #[default]
    None = 0,

    /// Prompt cells exist in this row and this is a primary prompt line.
    Prompt = 1,

    /// Prompt cells exist in this row that had `k=c` set (continuation).
    PromptContinuation = 2,
}

impl SemanticPrompt {
    const fn from_u8(value: u64) -> Self {
        match value {
            0 => Self::None,
            1 => Self::Prompt,
            _ => Self::PromptContinuation,
        }
    }
}

impl Row {
    /// The backing integer of this row.
    pub const fn bits(self) -> u64 {
        self.0
    }

    /// Build a row from raw bits.
    pub const fn from_bits(bits: u64) -> Self {
        Self(bits)
    }

    /// The offset to this row's cells within the page.
    pub const fn cells(self) -> Offset<Cell> {
        Offset::new((self.0 & ROW_CELLS_MASK) as u32)
    }

    pub fn set_cells(&mut self, cells: Offset<Cell>) {
        let bits = (self.0 & !ROW_CELLS_MASK) | u64::from(cells.offset);
        self.0 = bits;
    }

    fn flag(&self, shift: u32) -> bool {
        self.0 & (1 << shift) != 0
    }

    fn set_flag(&mut self, shift: u32, value: bool) {
        if value {
            self.0 |= 1 << shift;
        } else {
            self.0 &= !(1 << shift);
        }
    }

    pub fn wrap(self) -> bool {
        self.flag(ROW_WRAP_SHIFT)
    }

    pub fn set_wrap(&mut self, value: bool) {
        self.set_flag(ROW_WRAP_SHIFT, value);
    }

    pub fn wrap_continuation(self) -> bool {
        self.flag(ROW_WRAP_CONTINUATION_SHIFT)
    }

    pub fn set_wrap_continuation(&mut self, value: bool) {
        self.set_flag(ROW_WRAP_CONTINUATION_SHIFT, value);
    }

    pub fn grapheme(self) -> bool {
        self.flag(ROW_GRAPHEME_SHIFT)
    }

    pub fn set_grapheme(&mut self, value: bool) {
        self.set_flag(ROW_GRAPHEME_SHIFT, value);
    }

    pub fn styled(self) -> bool {
        self.flag(ROW_STYLED_SHIFT)
    }

    pub fn set_styled(&mut self, value: bool) {
        self.set_flag(ROW_STYLED_SHIFT, value);
    }

    pub fn hyperlink(self) -> bool {
        self.flag(ROW_HYPERLINK_SHIFT)
    }

    pub fn set_hyperlink(&mut self, value: bool) {
        self.set_flag(ROW_HYPERLINK_SHIFT, value);
    }

    pub fn semantic_prompt(self) -> SemanticPrompt {
        SemanticPrompt::from_u8((self.0 & ROW_SEMANTIC_PROMPT_MASK) >> ROW_SEMANTIC_PROMPT_SHIFT)
    }

    pub fn set_semantic_prompt(&mut self, value: SemanticPrompt) {
        self.0 =
            (self.0 & !ROW_SEMANTIC_PROMPT_MASK) | ((value as u64) << ROW_SEMANTIC_PROMPT_SHIFT);
    }

    pub fn kitty_virtual_placeholder(self) -> bool {
        self.flag(ROW_KITTY_PLACEHOLDER_SHIFT)
    }

    pub fn set_kitty_virtual_placeholder(&mut self, value: bool) {
        self.set_flag(ROW_KITTY_PLACEHOLDER_SHIFT, value);
    }

    pub fn dirty(self) -> bool {
        self.flag(ROW_DIRTY_SHIFT)
    }

    pub fn set_dirty(&mut self, value: bool) {
        self.set_flag(ROW_DIRTY_SHIFT, value);
    }

    pub fn blank(self) -> bool {
        self.flag(ROW_BLANK_SHIFT)
    }

    pub fn set_blank(&mut self, value: bool) {
        self.set_flag(ROW_BLANK_SHIFT, value);
    }

    /// Mark the row dirty and not blank. Call this after writing cells.
    pub fn mark_written(&mut self) {
        self.0 = (self.0 | 1 << ROW_DIRTY_SHIFT) & !(1 << ROW_BLANK_SHIFT);
    }

    /// Mark a cleared row dirty and blank in one write.
    pub fn mark_cleared(&mut self) {
        self.0 |= (1 << ROW_DIRTY_SHIFT) | (1 << ROW_BLANK_SHIFT);
    }

    /// Returns true if this row has any managed memory outside of the row
    /// structure (graphemes, styles, hyperlinks).
    pub fn managed_memory(self) -> bool {
        self.styled() || self.hyperlink() || self.grapheme()
    }

    /// Reset all row metadata to the default state, preserving only the cells
    /// offset, and mark the row dirty.
    ///
    /// This asserts that the row has no managed memory: releasing that is the
    /// cell-clearing side's job.
    pub fn reset(&mut self) {
        debug_assert!(!self.managed_memory());
        self.0 = (self.0 & ROW_CELLS_MASK) | (1 << ROW_DIRTY_SHIFT);
    }
}

/// A value that is represented by a packed 64-bit backing integer.
pub trait PackedBits: Copy {
    /// Return the raw backing bits.
    fn bits(self) -> u64;

    /// Build a value from raw backing bits.
    fn from_bits(bits: u64) -> Self;
}

impl PackedBits for Cell {
    fn bits(self) -> u64 {
        self.0
    }

    fn from_bits(bits: u64) -> Self {
        Self(bits)
    }
}

impl PackedBits for Row {
    fn bits(self) -> u64 {
        self.0
    }

    fn from_bits(bits: u64) -> Self {
        Self(bits)
    }
}

/// A masked view of packed values, used to classify and compare rows and
/// cells in bulk.
///
/// In Ghostty the mask is computed at compile time from field paths. Here the
/// caller supplies the mask explicitly (`Cell::MASK_STYLE_ID`, a combination
/// of such constants, and so on).
///
/// The group operations process `GROUP` values at a time in Ghostty using
/// SIMD. This port keeps the same semantics with scalar loops; vectorization
/// is a later optimization.
#[derive(Debug, Clone, Copy)]
pub struct Mask<T, const GROUP: usize> {
    mask: u64,
    marker: std::marker::PhantomData<fn() -> T>,
}

impl<T: PackedBits, const GROUP: usize> Mask<T, GROUP> {
    /// Create a mask covering the given bits.
    pub const fn new(mask: u64) -> Self {
        Self {
            mask,
            marker: std::marker::PhantomData,
        }
    }

    /// The number of values processed at once by group operations.
    pub const GROUP_LEN: usize = GROUP;

    /// Return the mask bits.
    pub const fn mask(&self) -> u64 {
        self.mask
    }

    /// Return the masked bits of a single value: the bits of the masked
    /// fields with all other fields zeroed.
    pub fn pattern(&self, value: T) -> u64 {
        value.bits() & self.mask
    }

    /// Return the backing bits of a single value with the masked fields
    /// zeroed.
    pub fn strip(&self, value: T) -> u64 {
        value.bits() & !self.mask
    }

    /// Return true if every value in the group starting at `i` has no masked
    /// bits set.
    pub fn matches(&self, values: &[T], i: usize) -> bool {
        assert!(i + GROUP <= values.len());
        values[i..i + GROUP]
            .iter()
            .fold(0u64, |acc, value| acc | value.bits())
            & self.mask
            == 0
    }

    /// Scalar variant of [`Mask::matches`] for a single value.
    pub fn match_scalar(&self, value: T) -> bool {
        value.bits() & self.mask == 0
    }

    /// Return true if the masked fields of every value in the group starting
    /// at `i` equal the expected pattern.
    pub fn eql(&self, values: &[T], i: usize, expected: u64) -> bool {
        assert!(expected & !self.mask == 0);
        assert!(i + GROUP <= values.len());

        values[i..i + GROUP]
            .iter()
            .fold(0u64, |acc, value| acc | (value.bits() ^ expected))
            & self.mask
            == 0
    }

    /// Scalar variant of [`Mask::eql`] for a single value.
    pub fn eql_scalar(&self, value: T, expected: u64) -> bool {
        self.pattern(value) == expected
    }

    /// Return true if any value in the group starting at `i` has masked
    /// fields equal to the expected pattern.
    pub fn eql_any(&self, values: &[T], i: usize, expected: u64) -> bool {
        assert!(i + GROUP <= values.len());
        values[i..i + GROUP]
            .iter()
            .any(|value| self.pattern(*value) == expected)
    }

    /// Return the number of leading values in the group starting at `i` whose
    /// masked fields equal the expected pattern, i.e. `GROUP` if the entire
    /// group matches.
    pub fn eql_prefix(&self, values: &[T], i: usize, expected: u64) -> usize {
        assert!(i + GROUP <= values.len());
        values[i..i + GROUP]
            .iter()
            .take_while(|value| self.pattern(**value) == expected)
            .count()
    }

    /// Return the index of the first value at or after `i` whose masked
    /// fields differ from the expected pattern, or `values.len()` if all
    /// remaining values match.
    pub fn eql_end(&self, values: &[T], i: usize, expected: u64) -> usize {
        let mut end = i;
        if end < values.len() && self.eql_scalar(values[end], expected) {
            // The first group starts at the value we just checked instead of
            // the one after it. This checks that value twice, but a run that
            // is a whole number of groups long then ends on a group boundary.
            while values.len() - end >= GROUP {
                if !self.eql(values, end, expected) {
                    break;
                }
                end += GROUP;
            }

            // If the first group didn't match we still know that the first
            // value did.
            end = end.max(i + 1);
            while end < values.len() && self.eql_scalar(values[end], expected) {
                end += 1;
            }
        }
        end
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cell_is_zero_by_default() {
        let cell = Cell::init(0);
        assert_eq!(0, cell.bits());

        // The zero value should be output type for semantic content. This is
        // very important for our assumptions elsewhere.
        assert_eq!(SemanticContent::Output, cell.semantic_content());
    }

    #[test]
    fn cell_has_text_any_and_is_empty_all_match_per_cell_checks() {
        // Build the same case set as the upstream test.
        let mut styled = Cell::default();
        styled.set_style_id(7);

        let mut wide_a = Cell::init('A' as u32);
        wide_a.set_wide(Wide::Wide);

        let mut grapheme_e = Cell::init('e' as u32);
        grapheme_e.set_content_tag(ContentTag::CodepointGrapheme);

        let mut grapheme_empty = Cell::default();
        grapheme_empty.set_content_tag(ContentTag::CodepointGrapheme);

        let mut spacer_tail = Cell::default();
        spacer_tail.set_wide(Wide::SpacerTail);

        let mut spacer_head = Cell::default();
        spacer_head.set_wide(Wide::SpacerHead);

        let mut bg_palette = Cell::default();
        bg_palette.set_content_tag(ContentTag::BgColorPalette);

        let mut bg_rgb = Cell::default();
        bg_rgb.set_content_rgb(CellRgb {
            r: 0xff,
            g: 0xff,
            b: 0xff,
        });

        let mut flags_only = Cell::default();
        flags_only.set_protected(true);
        flags_only.set_hyperlink(true);

        let cases = [
            Cell::default(),
            styled,
            Cell::init('A' as u32),
            wide_a,
            grapheme_e,
            grapheme_empty,
            spacer_tail,
            spacer_head,
            bg_palette,
            bg_rgb,
            flags_only,
        ];

        assert!(!Cell::has_text_any(&[]));
        assert!(Cell::is_empty_all(&[]));

        let mut row = [Cell::default(); 19];
        for len in 1..=row.len() {
            for i in 0..len {
                for j in 0..len {
                    for &a in &cases {
                        for &b in &cases {
                            row[..len].fill(Cell::default());
                            row[i] = a;
                            row[j] = b;

                            let mut text = false;
                            let mut empty = true;
                            for cell in &row[..len] {
                                text = text || cell.has_text();
                                empty = empty && cell.is_empty();
                            }
                            assert_eq!(text, Cell::has_text_any(&row[..len]));
                            assert_eq!(empty, Cell::is_empty_all(&row[..len]));
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn mask() {
        type M = Mask<Cell, 4>;
        let m = M::new(Cell::MASK_CONTENT_TAG | Cell::MASK_STYLE_ID);

        let plain = Cell::init('A' as u32);
        let mut styled = Cell::init('B' as u32);
        styled.set_style_id(5);
        let mut styled2 = Cell::init('C' as u32);
        styled2.set_style_id(5);
        let mut other = Cell::init('D' as u32);
        other.set_style_id(6);

        // match: plain cells only.
        {
            let mut cells = [plain, plain, plain, plain];
            assert!(m.matches(&cells, 0));
            assert!(m.match_scalar(plain));

            cells[2] = styled;
            assert!(!m.matches(&cells, 0));
            assert!(!m.match_scalar(styled));
        }

        // eql: runs of matching masked fields, other fields may vary.
        {
            let expected = m.pattern(styled);
            let mut cells = [styled, styled2, styled, styled2];
            assert!(m.eql(&cells, 0, expected));
            assert!(m.eql_scalar(styled2, expected));

            cells[1] = other;
            assert!(!m.eql(&cells, 0, expected));
            assert!(!m.eql_scalar(other, expected));
        }

        // eqlPrefix: count of leading values matching the pattern.
        {
            let expected = m.pattern(styled);
            let mut cells = [styled, styled2, other, styled];
            assert_eq!(2, m.eql_prefix(&cells, 0, expected));

            cells[2] = styled;
            assert_eq!(4, m.eql_prefix(&cells, 0, expected));
        }

        // eqlEnd: end of the run of matching values, across groups.
        {
            let expected = m.pattern(styled);
            let mut cells = [styled2; 11];
            assert_eq!(11, m.eql_end(&cells, 0, expected));
            assert_eq!(11, m.eql_end(&cells, 3, expected));
            assert_eq!(11, m.eql_end(&cells, 11, expected));

            // Ends within the second group, and in the scalar tail.
            cells[6] = other;
            assert_eq!(6, m.eql_end(&cells, 0, expected));
            assert_eq!(6, m.eql_end(&cells, 6, expected));
            cells[9] = plain;
            assert_eq!(9, m.eql_end(&cells, 7, expected));

            // Ends at the last value of a group that ends with the values.
            cells[6] = styled2;
            cells[9] = styled2;
            cells[10] = other;
            assert_eq!(10, m.eql_end(&cells, 3, expected));
        }

        // eqlEnd: every length, start index, and position of the first
        // non-matching value, for a style run and for a plain (zero) run.
        {
            struct Case {
                a: Cell,
                b: Cell,
                stop: Cell,
                expected: u64,
            }

            let cases = [
                Case {
                    a: styled,
                    b: styled2,
                    stop: other,
                    expected: m.pattern(styled),
                },
                Case {
                    a: styled,
                    b: styled2,
                    stop: plain,
                    expected: m.pattern(styled),
                },
                Case {
                    a: plain,
                    b: Cell::init('Z' as u32),
                    stop: styled,
                    expected: 0,
                },
            ];

            let mut buf = [Cell::default(); 3 * M::GROUP_LEN + 3];
            for case in &cases {
                for len in 0..=buf.len() {
                    // stop == len means every value matches.
                    for stop in 0..=len {
                        for i in 0..=len {
                            for (j, c) in buf[..len].iter_mut().enumerate() {
                                *c = if j == stop {
                                    case.stop
                                } else if j % 2 == 0 {
                                    case.a
                                } else {
                                    case.b
                                };
                            }

                            // Values before i are never looked at.
                            let want = if stop >= i { stop } else { len };
                            assert_eq!(want, m.eql_end(&buf[..len], i, case.expected));
                        }
                    }
                }
            }
        }

        // strip: compare values while ignoring the masked fields.
        {
            let mut styled_other = Cell::init('B' as u32);
            styled_other.set_style_id(6);
            assert_eq!(m.strip(styled), m.strip(styled_other));
            assert_ne!(m.strip(styled), m.strip(styled2));
        }

        // eqlAny: presence of a matching value anywhere in the group.
        {
            let expected = m.pattern(styled);
            let mut cells = [plain, plain, plain, plain];
            assert!(!m.eql_any(&cells, 0, expected));

            cells[2] = styled;
            assert!(m.eql_any(&cells, 0, expected));

            // Masked compare: same masked fields with a different codepoint
            // still matches.
            cells[2] = styled2;
            assert!(m.eql_any(&cells, 0, expected));
        }
    }

    #[test]
    fn mask_nested_field_path() {
        // Mask only the codepoint data bits of the content field, not the
        // padding next to it or any other field.
        let m = Mask::<Cell, 4>::new(Cell::MASK_CODEPOINT);

        let a = Cell::init('A' as u32);
        let mut b = Cell::init('A' as u32);
        b.set_style_id(5);
        b.set_wide(Wide::Wide);
        let c = Cell::init('C' as u32);

        // Same codepoint matches regardless of other fields.
        let expected = m.pattern(a);
        assert!(m.eql_scalar(b, expected));
        assert!(!m.eql_scalar(c, expected));

        // The mask must cover exactly the codepoint data bits.
        assert_eq!(0x1F_FFFFu64 << CONTENT_SHIFT, Cell::MASK_CODEPOINT);

        // Group variants.
        {
            let mut cells = [a, b, a, b];
            assert!(m.eql(&cells, 0, expected));
            assert!(m.eql_any(&cells, 0, expected));

            cells[1] = c;
            assert!(!m.eql(&cells, 0, expected));
            assert!(m.eql_any(&cells, 0, expected));

            let none = [c, c, c, c];
            assert!(!m.eql_any(&none, 0, expected));
        }
    }
}
